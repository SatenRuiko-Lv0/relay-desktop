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
import java.util.concurrent.CountDownLatch
import java.util.concurrent.LinkedBlockingDeque
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong
import kotlin.math.max
import kotlin.math.min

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
            when (config.codec) {
                FfiVideoCodec.HEVC -> {
                    val csd0 = AnnexBParser.extractHevcParameterSets(config.extradata) ?: config.extradata
                    format.setByteBuffer("csd-0", ByteBuffer.wrap(csd0))
                }
                else -> {
                    val spsPps = AnnexBParser.extractSpsPps(config.extradata)
                    spsPps.sps?.let { format.setByteBuffer("csd-0", ByteBuffer.wrap(it)) }
                    spsPps.pps?.let { format.setByteBuffer("csd-1", ByteBuffer.wrap(it)) }
                }
            }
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
 * Low-latency H.264 MediaCodec + zero-copy SurfaceView decoder pipeline.
 *
 * - Runs on a dedicated decoder thread so neither `rp-ffi-cb` nor the UI thread ever stalls.
 * - Keeps decoding queue tight (`MAX_QUEUED_FRAMES = 24`); prunes non-IDR frames under backlog
 *   while NEVER dropping `VideoConfig`, `SurfaceChanged`, `Reset`, or IDR keyframes, and re-arms
 *   `awaitingIdrAfterReset` + recovery IDR when dropping mid-GOP P-frames.
 * - Keeps polling `MediaCodec` output buffers up to 500ms while queued inputs are unrendered so
 *   static-desktop first IDRs taking 8–40ms on hardware decoders are NEVER stranded unrendered.
 * - Synchronizes `currentSurface`/`currentConfig`/`pendingPreSurfaceIdr` under [stateLock] to
 *   eliminate lost-IDR races across cold start and portrait↔landscape `SurfaceView` recreation.
 * - Waits up to 200ms in `surfaceDestroyed` for `MediaCodec.stopAndRelease()` before returning.
 * - Bypasses the RTT-aware IDR throttle cooldown (min 350ms, 1.5x EWMA RTT up to 1500ms) on
 *   `SURFACE_RECREATED` and runs a 0-frame recovery IDR watchdog (`600ms / 1500ms / 3000ms`) while
 *   connected with a valid `Surface`.
 * - Prepends Annex-B SPS/PPS from `activeConfig.extradata` inline before H.264 IDRs when absent.
 */
class MediaPipeline internal constructor(
    private val feedback: MediaFeedbackListener,
    private val codecFactory: VideoCodecFactory,
    private val surfaceValidator: (Surface) -> Boolean,
    private val clockMs: () -> Long = { System.currentTimeMillis() },
    private val watchdogDelaysMs: LongArray = DEFAULT_WATCHDOG_DELAYS_MS,
    private val outputDrainWindowMs: Long = DEFAULT_OUTPUT_DRAIN_WINDOW_MS,
    private val surfaceDestroySyncTimeoutMs: Long = DEFAULT_SURFACE_DESTROY_SYNC_TIMEOUT_MS,
) : SurfaceHolder.Callback, TextureView.SurfaceTextureListener {

    constructor(feedback: MediaFeedbackListener) : this(
        feedback = feedback,
        codecFactory = AndroidMediaCodecFactory,
        surfaceValidator = { it.isValid },
        clockMs = { System.currentTimeMillis() },
    )

    companion object {
        private const val TAG = "MediaPipeline"
        internal const val MAX_QUEUED_FRAMES = 12
        private const val QUEUE_CAPACITY = MAX_QUEUED_FRAMES * 4
        private const val MEDIA_ACK_MIN_INTERVAL_MS = 40L
        private const val INPUT_TIMEOUT_US = 8_000L
        private const val OUTPUT_TIMEOUT_US = 2_000L
        private const val OUTPUT_RETRY_POLL_MS = 10L
        private const val DEFAULT_OUTPUT_DRAIN_WINDOW_MS = 500L
        private const val DEFAULT_SURFACE_DESTROY_SYNC_TIMEOUT_MS = 200L
        private const val IDR_REQUEST_COOLDOWN_MS = 350L
        private const val IDR_REQUEST_MAX_COOLDOWN_MS = 1_500L
        private const val NO_IDR_REQUEST_YET = Long.MIN_VALUE
        private const val WATCHDOG_MAX_POLL_MS = 50L
        private val DEFAULT_WATCHDOG_DELAYS_MS = longArrayOf(600L, 1_500L, 3_000L)

        private fun sameVideoConfig(a: FfiVideoConfig?, b: FfiVideoConfig?): Boolean {
            if (a === b) return true
            if (a == null || b == null) return false
            return a.codec == b.codec &&
                a.width == b.width &&
                a.height == b.height &&
                a.extradata.contentEquals(b.extradata)
        }
    }

    private sealed class DecodeItem {
        data class Config(val config: FfiVideoConfig) : DecodeItem()
        data class Frame(val frame: FfiVideoFrame) : DecodeItem()
        data class SurfaceChanged(
            val surface: Surface?,
            val surfaceToRelease: Surface? = null,
            val releaseLatch: CountDownLatch? = null,
        ) : DecodeItem()
        object Reset : DecodeItem()
        object MarkAwaitingIdr : DecodeItem()
        object WakeWatchdog : DecodeItem()
        object Shutdown : DecodeItem()
    }

    private val stateLock = Any()
    private val queue = LinkedBlockingDeque<DecodeItem>(QUEUE_CAPACITY)
    private val running = AtomicBoolean(false)
    private val sessionConnected = AtomicBoolean(false)
    private val hasSurfaceEverBeenDestroyed = AtomicBoolean(false)
    private var awaitingRecoveryIdrOnEnqueue = false
    private val lastIdrRequestMs = AtomicLong(NO_IDR_REQUEST_YET)

    @Volatile
    private var ewmaRttMs: Double = 0.0

    @Volatile
    private var currentSurface: Surface? = null

    @Volatile
    private var ownedTextureSurface: Surface? = null

    @Volatile
    private var currentConfig: FfiVideoConfig? = null

    /** Caches the latest newly arriving IDR matching [currentConfig] whenever [currentSurface] is null. */
    private var pendingPreSurfaceIdr: FfiVideoFrame? = null
    private var pendingPreSurfaceIdrConfig: FfiVideoConfig? = null

    @Volatile
    private var decoderThread: Thread? = null

    @Volatile
    private var onVideoSizeChanged: ((width: Int, height: Int) -> Unit)? = null

    fun setOnVideoSizeChangedListener(listener: ((width: Int, height: Int) -> Unit)?) {
        onVideoSizeChanged = listener
    }

    /** Updates smoothed EWMA RTT (ms) so recovery/decode-error IDR cooldown scales with path RTT. */
    fun updateEwmaRttMs(rttMs: Double) {
        ewmaRttMs = if (rttMs.isFinite() && rttMs > 0.0) rttMs else 0.0
    }

    internal fun currentIdrCooldownMs(): Long {
        val rtt = ewmaRttMs
        if (!rtt.isFinite() || rtt <= 0.0) {
            return IDR_REQUEST_COOLDOWN_MS
        }
        return max(
            IDR_REQUEST_COOLDOWN_MS,
            (rtt * 1.5).toLong().coerceAtMost(IDR_REQUEST_MAX_COOLDOWN_MS),
        )
    }

    /** Notifies the 0-frame recovery watchdog whether the session is currently `Connected`. */
    fun setSessionConnected(connected: Boolean) {
        val prev = sessionConnected.getAndSet(connected)
        if (connected && !prev && running.get()) {
            queue.offerLast(DecodeItem.WakeWatchdog)
        }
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
        synchronized(stateLock) {
            pendingPreSurfaceIdr = null
            pendingPreSurfaceIdrConfig = null
            currentConfig = null
            hasSurfaceEverBeenDestroyed.set(false)
            awaitingRecoveryIdrOnEnqueue = false
            lastIdrRequestMs.set(NO_IDR_REQUEST_YET)
            ewmaRttMs = 0.0
            val it = queue.iterator()
            while (it.hasNext()) {
                val item = it.next()
                if (item is DecodeItem.Frame ||
                    item is DecodeItem.Config ||
                    item is DecodeItem.Reset ||
                    item is DecodeItem.MarkAwaitingIdr
                ) {
                    it.remove()
                }
            }
            if (running.get()) {
                enqueuePriorityLocked(DecodeItem.Reset)
            }
        }
    }

    fun stop() {
        if (!running.compareAndSet(true, false)) return
        sessionConnected.set(false)
        synchronized(stateLock) {
            pendingPreSurfaceIdr = null
            pendingPreSurfaceIdrConfig = null
            if (!queue.offerFirst(DecodeItem.Shutdown)) {
                pruneAllNonIdrFramesLocked()
                if (!queue.offerFirst(DecodeItem.Shutdown)) {
                    queue.pollLast()
                    queue.offerFirst(DecodeItem.Shutdown)
                }
            }
        }
        decoderThread?.interrupt()
        try {
            decoderThread?.join(1_000L)
        } catch (_: InterruptedException) {
            Thread.currentThread().interrupt()
        }
        decoderThread = null
        releasePendingLatchesInQueue()
        queue.clear()
    }

    fun onVideoConfig(config: FfiVideoConfig) {
        onVideoSizeChanged?.invoke(config.width.toInt(), config.height.toInt())
        if (!running.get()) start()
        synchronized(stateLock) {
            currentConfig = config
            pendingPreSurfaceIdr = null
            pendingPreSurfaceIdrConfig = null
            enqueuePriorityLocked(DecodeItem.Config(config))
        }
    }

    fun onVideoFrame(frame: FfiVideoFrame) {
        if (!running.get()) return
        var requestReason: FfiIdrReason? = null
        synchronized(stateLock) {
            val cfg = currentConfig
            if (cfg == null) {
                requestReason = FfiIdrReason.INITIAL
                return@synchronized
            }
            if (currentSurface == null) {
                // Cache the latest newly arriving IDR matching active VideoConfig across BOTH cold start
                // and rotation (surfaceDestroyed..surfaceCreated). Old IDRs are cleared on surfaceDestroyed/resetSession.
                if (frame.isIdr && frame.data.isNotEmpty()) {
                    pendingPreSurfaceIdr = frame
                    pendingPreSurfaceIdrConfig = cfg
                }
                return@synchronized
            }

            if (frame.isIdr) {
                if (countQueuedFramesLocked() >= MAX_QUEUED_FRAMES) {
                    pruneAllNonIdrFramesLocked()
                }
                awaitingRecoveryIdrOnEnqueue = false
                enqueueIdrLocked(frame)
            } else {
                if (awaitingRecoveryIdrOnEnqueue) {
                    // Drop remaining P-frames of the truncated GOP until a fresh IDR arrives
                    requestReason = FfiIdrReason.RECOVERY
                    return@synchronized
                }
                if (countQueuedFramesLocked() >= MAX_QUEUED_FRAMES) {
                    val dropped = pruneAllNonIdrFramesLocked()
                    if (dropped > 0) {
                        awaitingRecoveryIdrOnEnqueue = true
                        enqueuePriorityLocked(DecodeItem.MarkAwaitingIdr)
                        requestReason = FfiIdrReason.RECOVERY
                        return@synchronized
                    }
                    // Queue is full exclusively of IDRs; drop this P-frame and wait for the latest IDR
                    return@synchronized
                }
                if (!queue.offerLast(DecodeItem.Frame(frame))) {
                    val dropped = pruneAllNonIdrFramesLocked()
                    if (dropped > 0) {
                        awaitingRecoveryIdrOnEnqueue = true
                        enqueuePriorityLocked(DecodeItem.MarkAwaitingIdr)
                        requestReason = FfiIdrReason.RECOVERY
                    }
                }
            }
        }
        requestReason?.let { requestIdrThrottled(it) }
    }

    override fun surfaceCreated(holder: SurfaceHolder) {
        val surface = holder.surface
        if (!running.get()) start()
        val needIdr: Boolean
        synchronized(stateLock) {
            currentSurface = surface
            enqueuePriorityLocked(DecodeItem.SurfaceChanged(surface))
            val cachedIdr = pendingPreSurfaceIdr
            val cachedCfg = pendingPreSurfaceIdrConfig
            pendingPreSurfaceIdr = null
            pendingPreSurfaceIdrConfig = null
            val replayedCachedIdr = if (cachedIdr != null && sameVideoConfig(cachedCfg, currentConfig)) {
                enqueueIdrLocked(cachedIdr)
                true
            } else {
                false
            }
            val wasRecreated = hasSurfaceEverBeenDestroyed.compareAndSet(true, false)
            needIdr = wasRecreated || (currentConfig != null && !replayedCachedIdr)
        }
        if (needIdr) {
            // Bypass 350ms throttle cooldown so rotation / surface recreation NEVER stays black
            requestIdrThrottled(FfiIdrReason.SURFACE_RECREATED, bypassCooldown = true)
        }
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {
        val surface = holder.surface
        synchronized(stateLock) {
            currentSurface = surface
            if (running.get()) {
                enqueuePriorityLocked(DecodeItem.SurfaceChanged(surface))
            }
        }
    }

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        val shouldWait = running.get() && Thread.currentThread() !== decoderThread
        val releaseLatch = if (shouldWait) CountDownLatch(1) else null
        synchronized(stateLock) {
            hasSurfaceEverBeenDestroyed.set(true)
            pendingPreSurfaceIdr = null
            pendingPreSurfaceIdrConfig = null
            currentSurface = null
            val it = queue.iterator()
            while (it.hasNext()) {
                if (it.next() is DecodeItem.Frame) {
                    it.remove()
                }
            }
            if (running.get()) {
                enqueuePriorityLocked(DecodeItem.SurfaceChanged(null, releaseLatch = releaseLatch))
            } else {
                releaseLatch?.countDown()
            }
        }
        if (releaseLatch != null && surfaceDestroySyncTimeoutMs > 0L) {
            try {
                releaseLatch.await(surfaceDestroySyncTimeoutMs, TimeUnit.MILLISECONDS)
            } catch (_: InterruptedException) {
                Thread.currentThread().interrupt()
            }
        }
    }

    override fun onSurfaceTextureAvailable(surfaceTexture: SurfaceTexture, width: Int, height: Int) {
        val surface = Surface(surfaceTexture)
        if (!running.get()) start()
        val needIdr: Boolean
        synchronized(stateLock) {
            val prevOwned = ownedTextureSurface
            ownedTextureSurface = surface
            currentSurface = surface
            enqueuePriorityLocked(DecodeItem.SurfaceChanged(surface, surfaceToRelease = prevOwned))
            val cachedIdr = pendingPreSurfaceIdr
            val cachedCfg = pendingPreSurfaceIdrConfig
            pendingPreSurfaceIdr = null
            pendingPreSurfaceIdrConfig = null
            val replayedCachedIdr = if (cachedIdr != null && sameVideoConfig(cachedCfg, currentConfig)) {
                enqueueIdrLocked(cachedIdr)
                true
            } else {
                false
            }
            val wasRecreated = hasSurfaceEverBeenDestroyed.compareAndSet(true, false)
            needIdr = wasRecreated || (currentConfig != null && !replayedCachedIdr)
        }
        if (needIdr) {
            requestIdrThrottled(FfiIdrReason.SURFACE_RECREATED, bypassCooldown = true)
        }
    }

    override fun onSurfaceTextureSizeChanged(surfaceTexture: SurfaceTexture, width: Int, height: Int) {
        if (ownedTextureSurface == null) {
            onSurfaceTextureAvailable(surfaceTexture, width, height)
        }
    }

    override fun onSurfaceTextureDestroyed(surfaceTexture: SurfaceTexture): Boolean {
        val shouldWait = running.get() && Thread.currentThread() !== decoderThread
        val releaseLatch = if (shouldWait) CountDownLatch(1) else null
        var releaseImmediately: Surface? = null
        synchronized(stateLock) {
            hasSurfaceEverBeenDestroyed.set(true)
            pendingPreSurfaceIdr = null
            pendingPreSurfaceIdrConfig = null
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
                enqueuePriorityLocked(
                    DecodeItem.SurfaceChanged(null, surfaceToRelease = prevOwned, releaseLatch = releaseLatch)
                )
            } else {
                releaseImmediately = prevOwned
                releaseLatch?.countDown()
            }
        }
        releaseImmediately?.let { runCatching { it.release() } }
        if (releaseLatch != null && surfaceDestroySyncTimeoutMs > 0L) {
            try {
                releaseLatch.await(surfaceDestroySyncTimeoutMs, TimeUnit.MILLISECONDS)
            } catch (_: InterruptedException) {
                Thread.currentThread().interrupt()
            }
        }
        return true
    }

    override fun onSurfaceTextureUpdated(surfaceTexture: SurfaceTexture) = Unit

    private fun countQueuedFramesLocked(): Int {
        var count = 0
        for (item in queue) {
            if (item is DecodeItem.Frame) count++
        }
        return count
    }

    private fun pruneAllNonIdrFramesLocked(): Int {
        var removed = 0
        val it = queue.iterator()
        while (it.hasNext()) {
            val item = it.next()
            if (item is DecodeItem.Frame && !item.frame.isIdr) {
                it.remove()
                removed++
            }
        }
        return removed
    }

    private fun evictOldestIdrFrameLocked(): Boolean {
        val it = queue.iterator()
        while (it.hasNext()) {
            val item = it.next()
            if (item is DecodeItem.Frame && item.frame.isIdr) {
                it.remove()
                return true
            }
        }
        return false
    }

    /** Guarantees critical lifecycle items (`Config`, `SurfaceChanged`, `Reset`) are never dropped. */
    private fun enqueuePriorityLocked(item: DecodeItem) {
        if (queue.offerLast(item)) return
        val droppedNonIdr = pruneAllNonIdrFramesLocked()
        if (droppedNonIdr > 0 && item !is DecodeItem.Reset && item !is DecodeItem.MarkAwaitingIdr) {
            awaitingRecoveryIdrOnEnqueue = true
            queue.offerLast(DecodeItem.MarkAwaitingIdr)
        }
        if (queue.offerLast(item)) return
        evictOldestIdrFrameLocked()
        if (queue.offerLast(item)) return
        // Last resort: drop any superseded WakeWatchdog marker
        val it = queue.iterator()
        while (it.hasNext()) {
            if (it.next() is DecodeItem.WakeWatchdog) {
                it.remove()
                if (queue.offerLast(item)) return
            }
        }
        queue.pollFirst()?.let { evicted ->
            if (evicted is DecodeItem.SurfaceChanged) {
                evicted.releaseLatch?.countDown()
            }
        }
        queue.offerLast(item)
    }

    private fun enqueueIdrLocked(idr: FfiVideoFrame) {
        if (queue.offerLast(DecodeItem.Frame(idr))) return
        pruneAllNonIdrFramesLocked()
        if (queue.offerLast(DecodeItem.Frame(idr))) return
        evictOldestIdrFrameLocked()
        queue.offerLast(DecodeItem.Frame(idr))
    }

    private fun releasePendingLatchesInQueue() {
        for (item in queue) {
            if (item is DecodeItem.SurfaceChanged) {
                item.releaseLatch?.countDown()
            }
        }
    }

    private fun requestIdrThrottled(reason: FfiIdrReason, bypassCooldown: Boolean = false) {
        val now = clockMs()
        if (bypassCooldown || reason == FfiIdrReason.SURFACE_RECREATED) {
            lastIdrRequestMs.set(now)
            feedback.requestIdr(reason)
            return
        }
        val cooldownMs = currentIdrCooldownMs()
        val prev = lastIdrRequestMs.get()
        if ((prev == NO_IDR_REQUEST_YET || now - prev >= cooldownMs) &&
            lastIdrRequestMs.compareAndSet(prev, now)
        ) {
            feedback.requestIdr(reason)
        }
    }

    private fun decodeLoop() {
        var codec: VideoCodecAdapter? = null
        var activeSurface: Surface? = currentSurface
        var activeConfig: FfiVideoConfig? = currentConfig
        var awaitingIdrAfterReset = true
        var hasRenderedFrame = false
        var unrenderedInputs = 0
        var lastInputQueuedMs = 0L
        var lastAckSentMs = 0L
        var watchdogStartMs = 0L
        var watchdogStage = 0

        fun resetWatchdog() {
            watchdogStartMs = 0L
            watchdogStage = 0
        }

        fun releaseCodec() {
            val c = codec
            codec = null
            unrenderedInputs = 0
            runCatching { c?.stopAndRelease() }
        }

        fun ensureConfigured(config: FfiVideoConfig, surface: Surface): VideoCodecAdapter? {
            awaitingIdrAfterReset = true
            hasRenderedFrame = false
            resetWatchdog()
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
                        val render = out.size > 0
                        c.releaseOutputBuffer(out.index, render)
                        if (render) {
                            hasRenderedFrame = true
                            resetWatchdog()
                        }
                        if (unrenderedInputs > 0) {
                            unrenderedInputs--
                        }
                        drained = true
                    }
                    is OutputPollResult.FormatChanged -> {
                        onVideoSizeChanged?.invoke(out.width, out.height)
                    }
                    is OutputPollResult.TryAgain -> break
                }
            }
        }

        fun maybeTickWatchdog(now: Long) {
            if (!sessionConnected.get() || activeSurface == null || hasRenderedFrame) {
                if (hasRenderedFrame || !sessionConnected.get() || activeSurface == null) {
                    resetWatchdog()
                }
                return
            }
            if (watchdogStage >= watchdogDelaysMs.size) return
            if (watchdogStartMs == 0L) {
                watchdogStartMs = now
                return
            }
            val elapsed = now - watchdogStartMs
            if (elapsed >= watchdogDelaysMs[watchdogStage]) {
                watchdogStage++
                requestIdrThrottled(FfiIdrReason.RECOVERY, bypassCooldown = true)
            }
        }

        fun pollNextItem(): DecodeItem? {
            val now = clockMs()
            val c = codec
            val needOutputDrain = c != null &&
                activeSurface != null &&
                unrenderedInputs > 0 &&
                outputDrainWindowMs > 0L &&
                (now - lastInputQueuedMs) < outputDrainWindowMs

            if (needOutputDrain) {
                val remaining = (outputDrainWindowMs - (now - lastInputQueuedMs)).coerceAtLeast(1L)
                return queue.poll(min(OUTPUT_RETRY_POLL_MS, remaining), TimeUnit.MILLISECONDS)
            }

            if (sessionConnected.get() &&
                activeSurface != null &&
                !hasRenderedFrame &&
                watchdogStage < watchdogDelaysMs.size
            ) {
                if (watchdogStartMs == 0L) {
                    watchdogStartMs = now
                }
                val remaining = (watchdogDelaysMs[watchdogStage] - (now - watchdogStartMs)).coerceAtLeast(1L)
                return queue.poll(min(WATCHDOG_MAX_POLL_MS, remaining), TimeUnit.MILLISECONDS)
            }

            return queue.take()
        }

        try {
            while (running.get()) {
                val item = try {
                    pollNextItem()
                } catch (_: InterruptedException) {
                    break
                }

                if (item == null) {
                    val c = codec
                    if (c != null && activeSurface != null && unrenderedInputs > 0) {
                        try {
                            drainOutputBuffers(c)
                        } catch (ce: MediaCodec.CodecException) {
                            Log.e(TAG, "MediaCodec CodecException during output drain: recoverable=${ce.isRecoverable}", ce)
                            releaseCodec()
                            awaitingIdrAfterReset = true
                            requestIdrThrottled(FfiIdrReason.DECODE_ERROR)
                        } catch (t: Throwable) {
                            Log.e(TAG, "Output drain error", t)
                            releaseCodec()
                            awaitingIdrAfterReset = true
                            requestIdrThrottled(FfiIdrReason.DECODE_ERROR)
                        }
                    }
                    maybeTickWatchdog(clockMs())
                    continue
                }

                when (item) {
                    is DecodeItem.Shutdown -> break

                    is DecodeItem.WakeWatchdog -> {
                        maybeTickWatchdog(clockMs())
                    }

                    is DecodeItem.MarkAwaitingIdr -> {
                        awaitingIdrAfterReset = true
                    }

                    is DecodeItem.Reset -> {
                        releaseCodec()
                        activeConfig = null
                        awaitingIdrAfterReset = true
                        hasRenderedFrame = false
                        lastInputQueuedMs = 0L
                        lastAckSentMs = 0L
                        resetWatchdog()
                    }

                    is DecodeItem.SurfaceChanged -> {
                        try {
                            val prevSurface = activeSurface
                            val nextSurface = item.surface
                            activeSurface = nextSurface
                            if (nextSurface == null) {
                                releaseCodec()
                                hasRenderedFrame = false
                                awaitingIdrAfterReset = true
                                resetWatchdog()
                            } else if (codec == null || prevSurface !== nextSurface) {
                                hasRenderedFrame = false
                                resetWatchdog()
                                val cfg = activeConfig ?: currentConfig
                                if (cfg != null) {
                                    activeConfig = cfg
                                    ensureConfigured(cfg, nextSurface)
                                } else {
                                    releaseCodec()
                                    awaitingIdrAfterReset = true
                                }
                            }
                            // Release any detached TextureView Surface strictly AFTER MediaCodec stopped
                            // referencing it so native BufferQueue never races with release().
                            item.surfaceToRelease?.let { oldSurf ->
                                if (oldSurf !== activeSurface) {
                                    runCatching { oldSurf.release() }
                                }
                            }
                        } finally {
                            item.releaseLatch?.countDown()
                        }
                    }

                    is DecodeItem.Config -> {
                        val sameConfig = sameVideoConfig(activeConfig, item.config)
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
                                    val nalBytes = if (cfg.codec == FfiVideoCodec.H264 && item.frame.isIdr) {
                                        AnnexBParser.prependSpsPpsIfMissing(item.frame.data, cfg.extradata)
                                    } else if (cfg.codec == FfiVideoCodec.HEVC && item.frame.isIdr) {
                                        AnnexBParser.prependHevcParamsIfMissing(item.frame.data, cfg.extradata)
                                    } else if (AnnexBParser.hasStartCode(item.frame.data)) {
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
                                    unrenderedInputs++
                                    lastInputQueuedMs = clockMs()
                                    if (item.frame.isIdr) {
                                        awaitingIdrAfterReset = false
                                    }
                                }
                            }

                            drainOutputBuffers(c)

                            if (queued) {
                                val nowAckMs = clockMs()
                                val depth = queue.size.coerceIn(0, 65535).toUShort()
                                // Always ACK IDRs and queue-drained frames immediately; during 60fps
                                // P-frame bursts coalesce ACKs to 25Hz so Control stays free for touch/mouse!
                                if (item.frame.isIdr ||
                                    depth == 0.toUShort() ||
                                    (nowAckMs - lastAckSentMs) >= MEDIA_ACK_MIN_INTERVAL_MS
                                ) {
                                    lastAckSentMs = nowAckMs
                                    val decodeMs = ((System.nanoTime() - startNs) / 1_000_000L)
                                        .coerceIn(0L, 65535L)
                                        .toUShort()
                                    feedback.sendMediaAck(item.frame.seqId, decodeMs, depth)
                                }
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
            releasePendingLatchesInQueue()
            val lingering = ownedTextureSurface
            ownedTextureSurface = null
            runCatching { lingering?.release() }
        }
    }
}
