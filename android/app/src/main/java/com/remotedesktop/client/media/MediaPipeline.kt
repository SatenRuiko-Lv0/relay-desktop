package com.remotedesktop.client.media

import android.graphics.SurfaceTexture
import android.media.MediaCodec
import android.media.MediaFormat
import android.os.Build
import android.util.Log
import android.view.Surface
import android.view.SurfaceHolder
import android.view.TextureView
import uniffi.core_client_ffi.FfiIdrReason
import uniffi.core_client_ffi.FfiVideoCodec
import uniffi.core_client_ffi.FfiVideoConfig
import uniffi.core_client_ffi.FfiVideoFrame
import java.nio.ByteBuffer
import java.util.concurrent.LinkedBlockingDeque
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong
import kotlin.math.max

interface MediaFeedbackListener {
    fun requestIdr(reason: FfiIdrReason)
    fun sendMediaAck(lastDecodedSeq: UInt, decodeMs: UShort, recvQueueDepth: UShort)
}

internal sealed class OutputPollResult {
    object TryAgain : OutputPollResult()
    data class FormatChanged(val width: Int, val height: Int) : OutputPollResult()
    data class FrameReady(val index: Int, val size: Int) : OutputPollResult()
}

internal interface VideoCodecAdapter {
    fun dequeueInputBuffer(timeoutUs: Long): Int
    fun getInputBuffer(index: Int): ByteBuffer?
    fun queueInputBuffer(index: Int, offset: Int, size: Int, presentationTimeUs: Long, flags: Int)
    fun dequeueOutputBuffer(timeoutUs: Long): OutputPollResult
    fun releaseOutputBuffer(index: Int, render: Boolean)
    fun stopAndRelease()
}

internal fun interface VideoCodecFactory {
    fun createAndStart(config: FfiVideoConfig, surface: Surface): VideoCodecAdapter
}

private object AndroidMediaCodecFactory : VideoCodecFactory {
    override fun createAndStart(config: FfiVideoConfig, surface: Surface): VideoCodecAdapter {
        val mime = when (config.codec) {
            FfiVideoCodec.H264 -> MediaFormat.MIMETYPE_VIDEO_AVC
            FfiVideoCodec.HEVC -> MediaFormat.MIMETYPE_VIDEO_HEVC
            FfiVideoCodec.AV1 -> "video/av01"
        }
        val width = max(16, config.width.toInt())
        val height = max(16, config.height.toInt())
        val format = MediaFormat.createVideoFormat(mime, width, height)
        if (Build.VERSION.SDK_INT >= 30) {
            format.setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
        }
        format.setInteger(
            MediaFormat.KEY_MAX_INPUT_SIZE,
            max(width * height, 512 * 1024)
        )
        if (config.extradata.isNotEmpty()) {
            val spsPps = AnnexBParser.extractSpsPps(config.extradata)
            spsPps.sps?.let { format.setByteBuffer("csd-0", ByteBuffer.wrap(it)) }
            spsPps.pps?.let { format.setByteBuffer("csd-1", ByteBuffer.wrap(it)) }
        }

        val created = MediaCodec.createDecoderByType(mime)
        try {
            created.configure(format, surface, null, 0)
            created.setVideoScalingMode(MediaCodec.VIDEO_SCALING_MODE_SCALE_TO_FIT)
            created.start()
        } catch (t: Throwable) {
            try {
                created.release()
            } catch (_: Throwable) {
            }
            throw t
        }

        val bufferInfo = MediaCodec.BufferInfo()
        return object : VideoCodecAdapter {
            override fun dequeueInputBuffer(timeoutUs: Long): Int =
                created.dequeueInputBuffer(timeoutUs)

            override fun getInputBuffer(index: Int): ByteBuffer? =
                created.getInputBuffer(index)

            override fun queueInputBuffer(
                index: Int,
                offset: Int,
                size: Int,
                presentationTimeUs: Long,
                flags: Int,
            ) {
                created.queueInputBuffer(index, offset, size, presentationTimeUs, flags)
            }

            override fun dequeueOutputBuffer(timeoutUs: Long): OutputPollResult {
                val outIdx = created.dequeueOutputBuffer(bufferInfo, timeoutUs)
                return when {
                    outIdx >= 0 -> OutputPollResult.FrameReady(outIdx, bufferInfo.size)
                    outIdx == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED -> {
                        val fmt = created.outputFormat
                        val hasCrop = fmt.containsKey("crop-left") &&
                            fmt.containsKey("crop-right") &&
                            fmt.containsKey("crop-top") &&
                            fmt.containsKey("crop-bottom")
                        val w = if (hasCrop) {
                            fmt.getInteger("crop-right") - fmt.getInteger("crop-left") + 1
                        } else {
                            fmt.getInteger(MediaFormat.KEY_WIDTH)
                        }
                        val h = if (hasCrop) {
                            fmt.getInteger("crop-bottom") - fmt.getInteger("crop-top") + 1
                        } else {
                            fmt.getInteger(MediaFormat.KEY_HEIGHT)
                        }
                        OutputPollResult.FormatChanged(w.coerceAtLeast(1), h.coerceAtLeast(1))
                    }
                    else -> OutputPollResult.TryAgain
                }
            }

            override fun releaseOutputBuffer(index: Int, render: Boolean) {
                created.releaseOutputBuffer(index, render)
            }

            override fun stopAndRelease() {
                try {
                    created.stop()
                } catch (_: Throwable) {
                }
                try {
                    created.release()
                } catch (_: Throwable) {
                }
            }
        }
    }
}

/**
 * Low-latency H.264 MediaCodec + SurfaceView decoder pipeline.
 *
 * - Runs on a dedicated decoder thread so neither `rp-ffi-cb` nor the UI thread ever stalls.
 * - Drops non-IDR frames only under extreme backlog while preserving every IDR & VideoConfig.
 * - Enables `MediaFormat.KEY_LOW_LATENCY` on API 30+.
 * - Recovers cleanly from `CodecException`, missing `VideoConfig`, and `Surface` recreation via `requestIdr`.
 * - Emits `sendMediaAck` back to host `FlowController` only after a frame is successfully queued for decode.
 */
class MediaPipeline internal constructor(
    private val feedback: MediaFeedbackListener,
    private val codecFactory: VideoCodecFactory,
    private val surfaceValidator: (Surface) -> Boolean,
    private val clockMs: () -> Long = { System.currentTimeMillis() },
) : SurfaceHolder.Callback, TextureView.SurfaceTextureListener {

    constructor(feedback: MediaFeedbackListener) : this(
        feedback = feedback,
        codecFactory = AndroidMediaCodecFactory,
        surfaceValidator = { it.isValid },
        clockMs = { System.currentTimeMillis() },
    )

    companion object {
        private const val TAG = "MediaPipeline"
        private const val MAX_QUEUED_FRAMES = 64
        private const val INPUT_TIMEOUT_US = 8_000L
        private const val OUTPUT_TIMEOUT_US = 2_000L
        private const val IDR_REQUEST_COOLDOWN_MS = 350L
    }

    private sealed class DecodeItem {
        data class Config(val config: FfiVideoConfig) : DecodeItem()
        data class Frame(val frame: FfiVideoFrame) : DecodeItem()
        data class SurfaceChanged(
            val surface: Surface?,
            val surfaceToRelease: Surface? = null,
        ) : DecodeItem()
        object Shutdown : DecodeItem()
    }

    private val queue = LinkedBlockingDeque<DecodeItem>(MAX_QUEUED_FRAMES * 2)
    private val running = AtomicBoolean(false)
    private val hasSurfaceEverBeenDestroyed = AtomicBoolean(false)
    private val lastIdrRequestMs = AtomicLong(0L)

    @Volatile
    private var currentSurface: Surface? = null

    @Volatile
    private var ownedTextureSurface: Surface? = null

    @Volatile
    private var currentConfig: FfiVideoConfig? = null

    /** Caches an initial IDR that arrives before the very first `surfaceCreated` so first-frame paint is 0ms. */
    @Volatile
    private var pendingPreSurfaceIdr: FfiVideoFrame? = null

    @Volatile
    private var decoderThread: Thread? = null

    @Volatile
    private var onVideoSizeChanged: ((width: Int, height: Int) -> Unit)? = null

    fun setOnVideoSizeChangedListener(listener: ((width: Int, height: Int) -> Unit)?) {
        onVideoSizeChanged = listener
    }

    fun start() {
        if (!running.compareAndSet(false, true)) return
        val thread = Thread(::decodeLoop, "MediaDecoderThread").apply {
            priority = Thread.MAX_PRIORITY
            start()
        }
        decoderThread = thread
    }

    fun resetSession() {
        pendingPreSurfaceIdr = null
        currentConfig = null
        hasSurfaceEverBeenDestroyed.set(false)
        val it = queue.iterator()
        while (it.hasNext()) {
            val item = it.next()
            if (item is DecodeItem.Frame || item is DecodeItem.Config) {
                it.remove()
            }
        }
    }

    fun stop() {
        if (!running.compareAndSet(true, false)) return
        pendingPreSurfaceIdr = null
        queue.offerFirst(DecodeItem.Shutdown)
        decoderThread?.interrupt()
        try {
            decoderThread?.join(1_000L)
        } catch (_: InterruptedException) {
            Thread.currentThread().interrupt()
        }
        decoderThread = null
        queue.clear()
    }

    fun onVideoConfig(config: FfiVideoConfig) {
        currentConfig = config
        pendingPreSurfaceIdr = null
        onVideoSizeChanged?.invoke(config.width.toInt(), config.height.toInt())
        if (!running.get()) start()
        if (!queue.offerLast(DecodeItem.Config(config))) {
            pruneNonIdrFrames()
            queue.offerLast(DecodeItem.Config(config))
        }
    }

    fun onVideoFrame(frame: FfiVideoFrame) {
        if (!running.get()) return
        if (currentConfig == null) {
            // Drop pre-config frames and ask host for IDR + config
            requestIdrThrottled(FfiIdrReason.INITIAL)
            return
        }
        if (currentSurface == null) {
            // Cache initial cold-start IDR arriving before the very first surfaceCreated so we paint immediately
            if (frame.isIdr && frame.data.isNotEmpty() && !hasSurfaceEverBeenDestroyed.get()) {
                pendingPreSurfaceIdr = frame
            }
            return
        }
        if (queue.size >= MAX_QUEUED_FRAMES) {
            pruneNonIdrFrames()
        }
        if (!queue.offerLast(DecodeItem.Frame(frame)) && frame.isIdr) {
            pruneNonIdrFrames()
            queue.offerLast(DecodeItem.Frame(frame))
        }
    }

    override fun surfaceCreated(holder: SurfaceHolder) {
        val surface = holder.surface
        currentSurface = surface
        if (!running.get()) start()
        queue.offerLast(DecodeItem.SurfaceChanged(surface))
        val coldStartIdr = pendingPreSurfaceIdr
        pendingPreSurfaceIdr = null
        if (coldStartIdr != null) {
            queue.offerLast(DecodeItem.Frame(coldStartIdr))
        }
        if (hasSurfaceEverBeenDestroyed.compareAndSet(true, false) || (currentConfig != null && coldStartIdr == null)) {
            requestIdrThrottled(FfiIdrReason.SURFACE_RECREATED)
        }
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {
        val surface = holder.surface
        currentSurface = surface
        queue.offerLast(DecodeItem.SurfaceChanged(surface))
    }

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        hasSurfaceEverBeenDestroyed.set(true)
        pendingPreSurfaceIdr = null
        currentSurface = null
        val it = queue.iterator()
        while (it.hasNext()) {
            if (it.next() is DecodeItem.Frame) {
                it.remove()
            }
        }
        queue.offerLast(DecodeItem.SurfaceChanged(null))
    }

    override fun onSurfaceTextureAvailable(surfaceTexture: SurfaceTexture, width: Int, height: Int) {
        val prevOwned = ownedTextureSurface
        val surface = Surface(surfaceTexture)
        ownedTextureSurface = surface
        currentSurface = surface
        if (!running.get()) start()
        queue.offerLast(DecodeItem.SurfaceChanged(surface, surfaceToRelease = prevOwned))
        if (hasSurfaceEverBeenDestroyed.compareAndSet(true, false) || currentConfig != null) {
            requestIdrThrottled(FfiIdrReason.SURFACE_RECREATED)
        }
    }

    override fun onSurfaceTextureSizeChanged(surfaceTexture: SurfaceTexture, width: Int, height: Int) {
        // TextureView scales via GPU Matrix transform without needing to recreate MediaCodec.
        if (ownedTextureSurface == null) {
            onSurfaceTextureAvailable(surfaceTexture, width, height)
        }
    }

    override fun onSurfaceTextureDestroyed(surfaceTexture: SurfaceTexture): Boolean {
        hasSurfaceEverBeenDestroyed.set(true)
        val prevOwned = ownedTextureSurface
        ownedTextureSurface = null
        currentSurface = null
        val it = queue.iterator()
        while (it.hasNext()) {
            if (it.next() is DecodeItem.Frame) {
                it.remove()
            }
        }
        if (running.get()) {
            queue.offerLast(DecodeItem.SurfaceChanged(null, surfaceToRelease = prevOwned))
        } else {
            runCatching { prevOwned?.release() }
        }
        return true
    }

    override fun onSurfaceTextureUpdated(surfaceTexture: SurfaceTexture) = Unit

    private fun pruneNonIdrFrames() {
        val it = queue.iterator()
        while (it.hasNext() && queue.size >= MAX_QUEUED_FRAMES / 2) {
            val item = it.next()
            if (item is DecodeItem.Frame && !item.frame.isIdr) {
                it.remove()
            }
        }
    }

    private fun requestIdrThrottled(reason: FfiIdrReason) {
        val now = clockMs()
        val prev = lastIdrRequestMs.get()
        if (now - prev >= IDR_REQUEST_COOLDOWN_MS && lastIdrRequestMs.compareAndSet(prev, now)) {
            feedback.requestIdr(reason)
        }
    }

    private fun decodeLoop() {
        var codec: VideoCodecAdapter? = null
        var activeSurface: Surface? = currentSurface
        var activeConfig: FfiVideoConfig? = currentConfig
        var awaitingIdrAfterReset = true

        fun releaseCodec() {
            val c = codec
            codec = null
            c?.stopAndRelease()
        }

        fun ensureConfigured(config: FfiVideoConfig, surface: Surface): VideoCodecAdapter? {
            awaitingIdrAfterReset = true
            if (!surfaceValidator(surface)) return null
            releaseCodec()
            return try {
                val created = codecFactory.createAndStart(config, surface)
                codec = created
                Log.i(TAG, "MediaCodec configured: ${config.codec} ${config.width}x${config.height} @${config.fps}fps")
                created
            } catch (t: Throwable) {
                Log.e(TAG, "Failed to configure MediaCodec", t)
                releaseCodec()
                awaitingIdrAfterReset = true
                requestIdrThrottled(FfiIdrReason.DECODE_ERROR)
                null
            }
        }

        fun drainOutputBuffers(c: VideoCodecAdapter) {
            var drained = false
            while (true) {
                when (val out = c.dequeueOutputBuffer(if (drained) 0L else OUTPUT_TIMEOUT_US)) {
                    is OutputPollResult.FrameReady -> {
                        c.releaseOutputBuffer(out.index, out.size > 0)
                        drained = true
                    }
                    is OutputPollResult.FormatChanged -> {
                        onVideoSizeChanged?.invoke(out.width, out.height)
                    }
                    is OutputPollResult.TryAgain -> break
                }
            }
        }

        try {
            while (running.get()) {
                val item = try {
                    queue.take()
                } catch (_: InterruptedException) {
                    break
                }

                when (item) {
                    is DecodeItem.Shutdown -> break

                    is DecodeItem.SurfaceChanged -> {
                        val prevSurface = activeSurface
                        val nextSurface = item.surface
                        activeSurface = nextSurface
                        if (nextSurface == null) {
                            releaseCodec()
                        } else if (codec == null || prevSurface !== nextSurface) {
                            val cfg = activeConfig ?: currentConfig
                            if (cfg != null) {
                                activeConfig = cfg
                                ensureConfigured(cfg, nextSurface)
                            } else {
                                releaseCodec()
                            }
                        }
                        // Release any detached TextureView Surface strictly AFTER MediaCodec stopped
                        // referencing it so native BufferQueue never races with release().
                        item.surfaceToRelease?.let { oldSurf ->
                            if (oldSurf !== activeSurface) {
                                runCatching { oldSurf.release() }
                            }
                        }
                    }

                    is DecodeItem.Config -> {
                        val prevCfg = activeConfig
                        val sameConfig = prevCfg != null &&
                            prevCfg.codec == item.config.codec &&
                            prevCfg.width == item.config.width &&
                            prevCfg.height == item.config.height &&
                            prevCfg.extradata.contentEquals(item.config.extradata)
                        activeConfig = item.config
                        val surf = activeSurface
                        if (surf != null && (!sameConfig || codec == null)) {
                            ensureConfigured(item.config, surf)
                        }
                    }

                    is DecodeItem.Frame -> {
                        val surf = activeSurface
                        val cfg = activeConfig
                        if (surf == null || !surfaceValidator(surf)) {
                            releaseCodec()
                            continue
                        }
                        if (cfg == null) {
                            requestIdrThrottled(FfiIdrReason.INITIAL)
                            continue
                        }
                        if (awaitingIdrAfterReset && !item.frame.isIdr) {
                            // Self-heal: if we missed the initial IDR during rotation/surface creation,
                            // keep requesting a fresh IDR (throttled) so the stream never stays black!
                            requestIdrThrottled(FfiIdrReason.RECOVERY)
                            continue
                        }
                        var c = codec
                        if (c == null) {
                            c = ensureConfigured(cfg, surf) ?: continue
                        }
                        if (item.frame.data.isEmpty()) {
                            continue
                        }

                        val startNs = System.nanoTime()
                        try {
                            var inIdx = c.dequeueInputBuffer(INPUT_TIMEOUT_US)
                            if (inIdx < 0) {
                                drainOutputBuffers(c)
                                if (item.frame.isIdr) {
                                    inIdx = c.dequeueInputBuffer(INPUT_TIMEOUT_US)
                                }
                            }

                            var queued = false
                            if (inIdx >= 0) {
                                val inputBuf = c.getInputBuffer(inIdx)
                                if (inputBuf != null) {
                                    inputBuf.clear()
                                    val nalBytes = if (AnnexBParser.hasStartCode(item.frame.data)) {
                                        item.frame.data
                                    } else {
                                        byteArrayOf(0, 0, 0, 1) + item.frame.data
                                    }
                                    if (nalBytes.size > inputBuf.capacity()) {
                                        c.queueInputBuffer(inIdx, 0, 0, 0L, 0)
                                        throw IllegalStateException("Frame exceeds MediaCodec input buffer capacity")
                                    }
                                    inputBuf.put(nalBytes)
                                    val flags = if (item.frame.isIdr) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0
                                    c.queueInputBuffer(
                                        inIdx,
                                        0,
                                        nalBytes.size,
                                        item.frame.timestampUs.toLong(),
                                        flags
                                    )
                                    queued = true
                                    if (item.frame.isIdr) {
                                        awaitingIdrAfterReset = false
                                    }
                                }
                            }

                            drainOutputBuffers(c)

                            if (queued) {
                                val decodeMs = ((System.nanoTime() - startNs) / 1_000_000L)
                                    .coerceIn(0L, 65535L)
                                    .toUShort()
                                val depth = queue.size.coerceIn(0, 65535).toUShort()
                                feedback.sendMediaAck(item.frame.seqId, decodeMs, depth)
                            } else {
                                awaitingIdrAfterReset = true
                                requestIdrThrottled(FfiIdrReason.DECODE_ERROR)
                            }
                        } catch (ce: MediaCodec.CodecException) {
                            Log.e(TAG, "MediaCodec CodecException: recoverable=${ce.isRecoverable}", ce)
                            releaseCodec()
                            awaitingIdrAfterReset = true
                            requestIdrThrottled(FfiIdrReason.DECODE_ERROR)
                        } catch (t: Throwable) {
                            Log.e(TAG, "Decode error", t)
                            releaseCodec()
                            awaitingIdrAfterReset = true
                            requestIdrThrottled(FfiIdrReason.DECODE_ERROR)
                        }
                    }
                }
            }
        } finally {
            releaseCodec()
            val lingering = ownedTextureSurface
            ownedTextureSurface = null
            runCatching { lingering?.release() }
        }
    }
}
