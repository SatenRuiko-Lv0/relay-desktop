package com.remotedesktop.client.media

import android.graphics.SurfaceTexture
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Build
import android.os.SystemClock
import android.util.Log
import android.view.Surface
import android.view.SurfaceHolder
import android.view.TextureView
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import uniffi.core_client_ffi.FfiIdrReason
import uniffi.core_client_ffi.FfiVideoCodec
import uniffi.core_client_ffi.FfiVideoConfig
import uniffi.core_client_ffi.FfiVideoFrame
import java.nio.ByteBuffer
import java.util.concurrent.CountDownLatch
import java.util.concurrent.LinkedBlockingDeque
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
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
    fun releaseOutputBuffer(index: Int, renderTimestampNs: Long) {
        releaseOutputBuffer(index, true)
    }
    fun stopAndRelease()
}

internal fun interface VideoCodecFactory {
    fun createAndStart(config: FfiVideoConfig, surface: Surface): VideoCodecAdapter
}

private object AndroidMediaCodecFactory : VideoCodecFactory {
    private fun isSoftwareDecoder(info: MediaCodecInfo): Boolean {
        if (Build.VERSION.SDK_INT >= 29 && info.isSoftwareOnly) return true
        val lower = info.name.lowercase()
        return lower.startsWith("omx.google.") ||
            lower.startsWith("c2.android.") ||
            lower.contains(".sw.") ||
            lower.contains("software")
    }

    private fun selectHardwareDecoderName(mime: String): String? {
        return try {
            val list = MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos
            var genericHw: String? = null
            for (info in list) {
                if (info.isEncoder) continue
                if (Build.VERSION.SDK_INT >= 29 && info.isAlias) continue
                if (isSoftwareDecoder(info)) continue
                val supported = info.supportedTypes.any { it.equals(mime, ignoreCase = true) }
                if (!supported) continue
                val caps = runCatching { info.getCapabilitiesForType(mime) }.getOrNull()
                if (Build.VERSION.SDK_INT >= 30 &&
                    caps?.isFeatureSupported(MediaCodecInfo.CodecCapabilities.FEATURE_LowLatency) == true
                ) {
                    return info.name
                }
                if (genericHw == null) {
                    genericHw = info.name
                }
            }
            genericHw
        } catch (_: Throwable) {
            null
        }
    }

    private data class FormatHints(
        val includeColor: Boolean,
        val includeLowLatency: Boolean,
        val includeOperatingRate: Boolean,
        val includePriority: Boolean,
    )

    private fun buildFormat(config: FfiVideoConfig, mime: String, hints: FormatHints): MediaFormat {
        val width = max(16, config.width.toInt())
        val height = max(16, config.height.toInt())
        val format = MediaFormat.createVideoFormat(mime, width, height)
        if (hints.includePriority) {
            format.setInteger(MediaFormat.KEY_PRIORITY, 0)
        }
        if (hints.includeOperatingRate && Build.VERSION.SDK_INT >= 23) {
            format.setInteger(MediaFormat.KEY_OPERATING_RATE, Short.MAX_VALUE.toInt())
        }
        if (hints.includeLowLatency && Build.VERSION.SDK_INT >= 30) {
            format.setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
        }
        format.setInteger(MediaFormat.KEY_FRAME_RATE, max(1, config.fps.toInt()))
        if (hints.includeColor) {
            format.setInteger(MediaFormat.KEY_COLOR_STANDARD, MediaFormat.COLOR_STANDARD_BT709)
            format.setInteger(MediaFormat.KEY_COLOR_RANGE, MediaFormat.COLOR_RANGE_LIMITED)
            format.setInteger(MediaFormat.KEY_COLOR_TRANSFER, MediaFormat.COLOR_TRANSFER_SDR_VIDEO)
        }
        format.setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, max(width * height, 512 * 1024))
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
        return format
    }

    private fun openAndConfigure(codecName: String?, mime: String, format: MediaFormat, surface: Surface): MediaCodec {
        val codec = if (codecName != null) {
            MediaCodec.createByCodecName(codecName)
        } else {
            MediaCodec.createDecoderByType(mime)
        }
        try {
            codec.configure(format, surface, null, 0)
            codec.setVideoScalingMode(MediaCodec.VIDEO_SCALING_MODE_SCALE_TO_FIT)
            codec.start()
            return codec
        } catch (t: Throwable) {
            runCatching { codec.release() }
            throw t
        }
    }

    override fun createAndStart(config: FfiVideoConfig, surface: Surface): VideoCodecAdapter {
        val mime = when (config.codec) {
            FfiVideoCodec.H264 -> MediaFormat.MIMETYPE_VIDEO_AVC
            FfiVideoCodec.HEVC -> MediaFormat.MIMETYPE_VIDEO_HEVC
            FfiVideoCodec.AV1 -> "video/av01"
        }
        val preferredName = selectHardwareDecoderName(mime)
        val attempts = buildList {
            if (preferredName != null) {
                add(preferredName to FormatHints(includeColor = true, includeLowLatency = true, includeOperatingRate = true, includePriority = true))
                add(preferredName to FormatHints(includeColor = false, includeLowLatency = true, includeOperatingRate = true, includePriority = true))
                add(preferredName to FormatHints(includeColor = false, includeLowLatency = false, includeOperatingRate = true, includePriority = true))
                add(preferredName to FormatHints(includeColor = false, includeLowLatency = false, includeOperatingRate = false, includePriority = true))
            }
            add(null to FormatHints(includeColor = false, includeLowLatency = false, includeOperatingRate = false, includePriority = true))
            add(null to FormatHints(includeColor = false, includeLowLatency = false, includeOperatingRate = false, includePriority = false))
        }
        var created: MediaCodec? = null
        var lastError: Throwable? = null
        for ((idx, attempt) in attempts.withIndex()) {
            val (codecName, hints) = attempt
            try {
                val fmt = buildFormat(config, mime, hints)
                created = openAndConfigure(codecName, mime, fmt, surface)
                break
            } catch (t: Throwable) {
                lastError = t
                if (idx == 0) {
                    Log.w("MediaPipeline", "MediaCodec tier 0 configure failed ($codecName); trying progressive fallback", t)
                }
            }
        }
        val activeCodec = created ?: throw (lastError ?: IllegalStateException("Failed to configure MediaCodec for $mime"))

        val bufferInfo = MediaCodec.BufferInfo()
        return object : VideoCodecAdapter {
            override fun dequeueInputBuffer(timeoutUs: Long): Int =
                activeCodec.dequeueInputBuffer(timeoutUs)

            override fun getInputBuffer(index: Int): ByteBuffer? =
                activeCodec.getInputBuffer(index)

            override fun queueInputBuffer(
                index: Int,
                offset: Int,
                size: Int,
                presentationTimeUs: Long,
                flags: Int,
            ) {
                activeCodec.queueInputBuffer(index, offset, size, presentationTimeUs, flags)
            }

            override fun dequeueOutputBuffer(timeoutUs: Long): OutputPollResult {
                val outIdx = activeCodec.dequeueOutputBuffer(bufferInfo, timeoutUs)
                return when {
                    outIdx >= 0 -> OutputPollResult.FrameReady(outIdx, bufferInfo.size)
                    outIdx == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED -> {
                        val fmt = activeCodec.outputFormat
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
                activeCodec.releaseOutputBuffer(index, render)
            }

            override fun releaseOutputBuffer(index: Int, renderTimestampNs: Long) {
                activeCodec.releaseOutputBuffer(index, renderTimestampNs)
            }

            override fun stopAndRelease() {
                runCatching { activeCodec.stop() }
                runCatching { activeCodec.release() }
            }
        }
    }
}

/**
 * Low-latency H.264/HEVC MediaCodec + zero-copy SurfaceView decoder pipeline.
 *
 * Clean-room synthesis of Moonlight/scrcpy Surface decode-all/render-latest and RustDesk deep
 * burst runway:
 * - Bounded `MAX_QUEUED_FRAMES = 180` (`O(1)` counter) absorbs 300–500 ms cross-border TCP burst
 *   releases without flushing mid-GOP P-frames; overflow jumps to the newest queued IDR if present
 *   or flushes atomically once with an RTT-scaled cooldown (`>= max(5000 ms, 3 * RTT)`).
 * - Decodes every queued frame (symmetric P-frame/IDR input-dequeue retry interleaved with output
 *   drain) and drains all ready outputs releasing superseded frames with `render = false`, stamping
 *   only the newest ready frame via `releaseOutputBuffer(lastIdx, System.nanoTime())`.
 * - Sends strict 25 Hz coalesced transport-receipt `MediaAck`s on arrival (even when awaiting IDR
 *   or without a `Surface`, with no `depth == 0` 60 Hz bypass) so host excess-delay probes measure
 *   true forward-Media latency without starving.
 * - Uses monotonic `SystemClock.elapsedRealtime()`, caches parsed SPS/PPS per `VideoConfig`, clamps
 *   presentation timestamps monotonically, and exposes true rendered FPS / first-frame / stall flows.
 */
class MediaPipeline internal constructor(
    private val feedback: MediaFeedbackListener,
    private val codecFactory: VideoCodecFactory,
    private val surfaceValidator: (Surface) -> Boolean,
    private val clockMs: () -> Long = { SystemClock.elapsedRealtime() },
    private val watchdogDelaysMs: LongArray = DEFAULT_WATCHDOG_DELAYS_MS,
    private val outputDrainWindowMs: Long = DEFAULT_OUTPUT_DRAIN_WINDOW_MS,
    private val surfaceDestroySyncTimeoutMs: Long = DEFAULT_SURFACE_DESTROY_SYNC_TIMEOUT_MS,
) : SurfaceHolder.Callback, TextureView.SurfaceTextureListener {

    constructor(feedback: MediaFeedbackListener) : this(
        feedback = feedback,
        codecFactory = AndroidMediaCodecFactory,
        surfaceValidator = { it.isValid },
        clockMs = { SystemClock.elapsedRealtime() },
    )

    companion object {
        private const val TAG = "MediaPipeline"
        internal const val MAX_QUEUED_FRAMES = 180
        private const val QUEUE_CAPACITY = MAX_QUEUED_FRAMES * 2 + 32
        private const val VIDEO_DISCONTINUITY_SENTINEL_TS = ULong.MAX_VALUE
        private const val MEDIA_ACK_MIN_INTERVAL_MS = 40L
        private const val INPUT_TIMEOUT_US = 8_000L
        private const val INPUT_RETRY_BUDGET_MS = 100L
        private const val MAX_INPUT_RETRY_ATTEMPTS = 12
        private const val OUTPUT_TIMEOUT_IDLE_US = 3_000L
        private const val OUTPUT_RETRY_POLL_MS = 2L
        private const val DEFAULT_OUTPUT_DRAIN_WINDOW_MS = 500L
        private const val DEFAULT_SURFACE_DESTROY_SYNC_TIMEOUT_MS = 200L
        private const val IDR_REQUEST_MIN_COOLDOWN_MS = 5_000L
        private const val IDR_REQUEST_MAX_COOLDOWN_MS = 12_000L
        private const val WATCHDOG_REPEAT_MS = 6_000L
        private const val RENDER_STALL_THRESHOLD_MS = 1_500L
        private const val POST_FIRST_FRAME_WEDGE_MIN_INPUTS = 3
        private const val NO_TIMESTAMP_YET = Long.MIN_VALUE
        private const val WATCHDOG_MAX_POLL_MS = 250L
        private const val IDLE_FPS_POLL_MS = 250L
        private const val IDLE_STALL_POLL_MS = 100L
        private val DEFAULT_WATCHDOG_DELAYS_MS = longArrayOf(1_500L, 3_500L, 7_000L)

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
    private val queuedFrameCount = AtomicInteger(0)
    private val running = AtomicBoolean(false)
    private val sessionConnected = AtomicBoolean(false)
    private val hasSurfaceEverBeenDestroyed = AtomicBoolean(false)
    private var awaitingRecoveryIdrOnEnqueue = false
    private val lastIdrRequestMs = AtomicLong(NO_TIMESTAMP_YET)
    private val lastAckSentMs = AtomicLong(NO_TIMESTAMP_YET)
    private val lastDecodeDurationMs = AtomicInteger(0)

    private val _firstFrameRendered = MutableStateFlow(false)
    val firstFrameRenderedFlow: StateFlow<Boolean> = _firstFrameRendered.asStateFlow()

    private val _renderedFps = MutableStateFlow(0.0)
    val renderedFpsFlow: StateFlow<Double> = _renderedFps.asStateFlow()

    private val _renderStalled = MutableStateFlow(false)
    val renderStalledFlow: StateFlow<Boolean> = _renderStalled.asStateFlow()

    @Volatile
    private var ewmaRttMs: Double = 0.0

    @Volatile
    private var currentSurface: Surface? = null

    @Volatile
    private var ownedTextureSurface: Surface? = null

    @Volatile
    private var currentConfig: FfiVideoConfig? = null

    private var pendingPreSurfaceIdr: FfiVideoFrame? = null
    private var pendingPreSurfaceIdrConfig: FfiVideoConfig? = null
    private var droppedPFramesSincePreSurfaceIdr: Boolean = false

    @Volatile
    private var decoderThread: Thread? = null

    @Volatile
    private var onVideoSizeChanged: ((width: Int, height: Int) -> Unit)? = null

    private val usesDefaultWatchdog: Boolean = watchdogDelaysMs === DEFAULT_WATCHDOG_DELAYS_MS

    fun setOnVideoSizeChangedListener(listener: ((width: Int, height: Int) -> Unit)?) {
        onVideoSizeChanged = listener
    }

    /** Updates smoothed RTT (ms) so recovery IDR cooldown and watchdog scale with path RTT. */
    fun updateEwmaRttMs(rttMs: Double) {
        ewmaRttMs = if (rttMs.isFinite() && rttMs > 0.0) rttMs else 0.0
    }

    internal fun currentIdrCooldownMs(): Long {
        val rtt = ewmaRttMs
        if (!rtt.isFinite() || rtt <= 0.0) {
            return IDR_REQUEST_MIN_COOLDOWN_MS
        }
        return max(
            IDR_REQUEST_MIN_COOLDOWN_MS,
            (rtt * 3.0).toLong().coerceAtMost(IDR_REQUEST_MAX_COOLDOWN_MS),
        )
    }

    /** Manual user-triggered refresh — the sole recovery path permitted to bypass IDR cooldown. */
    fun requestManualRefreshIdr() {
        requestIdrThrottled(FfiIdrReason.RECOVERY, bypassCooldown = true)
    }

    /** Notifies the recovery watchdog whether the session is currently `Connected`. */
    fun setSessionConnected(connected: Boolean) {
        val prev = sessionConnected.getAndSet(connected)
        if (!connected) {
            _renderStalled.value = false
        } else if (!prev && running.get()) {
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
            droppedPFramesSincePreSurfaceIdr = false
            currentConfig = null
            hasSurfaceEverBeenDestroyed.set(false)
            awaitingRecoveryIdrOnEnqueue = false
            lastIdrRequestMs.set(NO_TIMESTAMP_YET)
            lastAckSentMs.set(NO_TIMESTAMP_YET)
            lastDecodeDurationMs.set(0)
            ewmaRttMs = 0.0
            _firstFrameRendered.value = false
            _renderedFps.value = 0.0
            _renderStalled.value = false
            val it = queue.iterator()
            while (it.hasNext()) {
                val item = it.next()
                if (item is DecodeItem.Frame ||
                    item is DecodeItem.Config ||
                    item is DecodeItem.Reset ||
                    item is DecodeItem.MarkAwaitingIdr
                ) {
                    if (item is DecodeItem.Frame) decrementQueuedFrames()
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
            droppedPFramesSincePreSurfaceIdr = false
            if (!queue.offerFirst(DecodeItem.Shutdown)) {
                pruneAllNonIdrFramesLocked()
                if (!queue.offerFirst(DecodeItem.Shutdown)) {
                    val evicted = queue.pollLast()
                    if (evicted is DecodeItem.Frame) decrementQueuedFrames()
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
        queuedFrameCount.set(0)
    }

    fun onVideoConfig(config: FfiVideoConfig) {
        onVideoSizeChanged?.invoke(config.width.toInt(), config.height.toInt())
        if (!running.get()) start()
        synchronized(stateLock) {
            val sameConfig = sameVideoConfig(currentConfig, config)
            currentConfig = config
            if (!sameConfig) {
                pendingPreSurfaceIdr = null
                pendingPreSurfaceIdrConfig = null
                droppedPFramesSincePreSurfaceIdr = false
                // Prune obsolete pre-switch P-frames ahead of the new VideoConfig (keeping any
                // queued IDR intact) so resolution/FPS/bitrate switches cut cleanly without backlog.
                pruneAllNonIdrFramesLocked()
            }
            enqueuePriorityLocked(DecodeItem.Config(config))
        }
    }

    private fun maybeSendReceiptAck(seqId: UInt, forceImmediate: Boolean) {
        if (seqId == 0u) return
        val now = clockMs()
        val prev = lastAckSentMs.get()
        val due = forceImmediate || prev == NO_TIMESTAMP_YET || (now - prev) >= MEDIA_ACK_MIN_INTERVAL_MS
        if (due && lastAckSentMs.compareAndSet(prev, now)) {
            val depth = queuedFrameCount.get().coerceIn(0, 65535).toUShort()
            val decodeMs = lastDecodeDurationMs.get().coerceIn(0, 65535).toUShort()
            feedback.sendMediaAck(seqId, decodeMs, depth)
        }
    }

    fun onVideoFrame(frame: FfiVideoFrame) {
        if (!running.get()) return
        val isDiscontinuitySentinel =
            !frame.isIdr && frame.data.isEmpty() && frame.timestampUs == VIDEO_DISCONTINUITY_SENTINEL_TS
        var requestReason: FfiIdrReason? = null
        synchronized(stateLock) {
            if (isDiscontinuitySentinel) {
                // MED-02: The discontinuity occurred strictly after every frame already in queue
                // (including any older pre-gap IDR). Unconditionally arm recovery, append a tail
                // MarkAwaitingIdr barrier, and request a fresh post-gap IDR.
                if (pendingPreSurfaceIdr != null) {
                    droppedPFramesSincePreSurfaceIdr = true
                }
                pruneAllNonIdrFramesLocked()
                awaitingRecoveryIdrOnEnqueue = true
                enqueuePriorityLocked(DecodeItem.MarkAwaitingIdr)
                requestReason = FfiIdrReason.RECOVERY
                return@synchronized
            }
            val cfg = currentConfig
            if (cfg == null) {
                requestReason = FfiIdrReason.INITIAL
                return@synchronized
            }
            if (currentSurface == null) {
                if (frame.isIdr && frame.data.isNotEmpty()) {
                    pendingPreSurfaceIdr = frame
                    pendingPreSurfaceIdrConfig = cfg
                    droppedPFramesSincePreSurfaceIdr = false
                } else if (!frame.isIdr && pendingPreSurfaceIdr != null) {
                    // MED-03: Dropping any P-frame after caching a pre-surface IDR breaks the GOP chain.
                    droppedPFramesSincePreSurfaceIdr = true
                }
                return@synchronized
            }

            if (frame.isIdr) {
                if (queuedFrameCount.get() >= MAX_QUEUED_FRAMES) {
                    pruneAllNonIdrFramesLocked()
                }
                awaitingRecoveryIdrOnEnqueue = false
                enqueueIdrLocked(frame)
            } else {
                if (awaitingRecoveryIdrOnEnqueue) {
                    requestReason = FfiIdrReason.RECOVERY
                    return@synchronized
                }
                if (queuedFrameCount.get() >= MAX_QUEUED_FRAMES) {
                    // Jump cleanly to the newest queued IDR when available to avoid requesting another IDR.
                    dropVideoBeforeNewestIdrLocked()
                    if (queuedFrameCount.get() >= MAX_QUEUED_FRAMES) {
                        val dropped = pruneAllNonIdrFramesLocked()
                        if (dropped > 0) {
                            awaitingRecoveryIdrOnEnqueue = true
                            enqueuePriorityLocked(DecodeItem.MarkAwaitingIdr)
                            requestReason = FfiIdrReason.RECOVERY
                        }
                        return@synchronized
                    }
                }
                if (offerFrameLocked(frame)) return@synchronized
                dropVideoBeforeNewestIdrLocked()
                if (!offerFrameLocked(frame)) {
                    val dropped = pruneAllNonIdrFramesLocked()
                    if (dropped > 0) {
                        awaitingRecoveryIdrOnEnqueue = true
                        enqueuePriorityLocked(DecodeItem.MarkAwaitingIdr)
                        requestReason = FfiIdrReason.RECOVERY
                    }
                }
            }
        }
        // Always emit coalesced transport-receipt ACK for real video frames (even when awaiting IDR
        // or no Surface yet) so host forward-Media excess-delay probes stay live and never stall.
        if (!isDiscontinuitySentinel) {
            maybeSendReceiptAck(frame.seqId, forceImmediate = frame.isIdr)
        }
        requestReason?.let { requestIdrThrottled(it) }
    }

    private fun replayPendingPreSurfaceIdrAndDecideIdrLocked(): FfiIdrReason? {
        val cachedIdr = pendingPreSurfaceIdr
        val cachedCfg = pendingPreSurfaceIdrConfig
        val droppedSinceCachedIdr = droppedPFramesSincePreSurfaceIdr
        pendingPreSurfaceIdr = null
        pendingPreSurfaceIdrConfig = null
        droppedPFramesSincePreSurfaceIdr = false
        val replayedCachedIdr = if (cachedIdr != null && sameVideoConfig(cachedCfg, currentConfig)) {
            enqueueIdrLocked(cachedIdr)
            if (droppedSinceCachedIdr) {
                // MED-03: Keep instant first-frame replay of the intra-coded IDR, but block all
                // subsequent reference-broken P-frames until a fresh post-gap IDR arrives.
                awaitingRecoveryIdrOnEnqueue = true
                enqueuePriorityLocked(DecodeItem.MarkAwaitingIdr)
            } else {
                awaitingRecoveryIdrOnEnqueue = false
            }
            true
        } else {
            false
        }
        val wasRecreated = hasSurfaceEverBeenDestroyed.compareAndSet(true, false)
        return when {
            wasRecreated -> FfiIdrReason.SURFACE_RECREATED
            replayedCachedIdr && droppedSinceCachedIdr -> FfiIdrReason.RECOVERY
            currentConfig != null && !replayedCachedIdr -> FfiIdrReason.SURFACE_RECREATED
            else -> null
        }
    }

    override fun surfaceCreated(holder: SurfaceHolder) {
        val surface = holder.surface
        if (!running.get()) start()
        val idrReason: FfiIdrReason?
        synchronized(stateLock) {
            currentSurface = surface
            enqueuePriorityLocked(DecodeItem.SurfaceChanged(surface))
            idrReason = replayPendingPreSurfaceIdrAndDecideIdrLocked()
        }
        idrReason?.let { reason ->
            requestIdrThrottled(reason, bypassCooldown = true)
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
            droppedPFramesSincePreSurfaceIdr = false
            currentSurface = null
            val it = queue.iterator()
            while (it.hasNext()) {
                if (it.next() is DecodeItem.Frame) {
                    decrementQueuedFrames()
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
        val idrReason: FfiIdrReason?
        synchronized(stateLock) {
            val prevOwned = ownedTextureSurface
            ownedTextureSurface = surface
            currentSurface = surface
            enqueuePriorityLocked(DecodeItem.SurfaceChanged(surface, surfaceToRelease = prevOwned))
            idrReason = replayPendingPreSurfaceIdrAndDecideIdrLocked()
        }
        idrReason?.let { reason ->
            requestIdrThrottled(reason, bypassCooldown = true)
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
            droppedPFramesSincePreSurfaceIdr = false
            val prevOwned = ownedTextureSurface
            ownedTextureSurface = null
            currentSurface = null
            val it = queue.iterator()
            while (it.hasNext()) {
                if (it.next() is DecodeItem.Frame) {
                    decrementQueuedFrames()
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

    private fun offerFrameLocked(frame: FfiVideoFrame): Boolean {
        return if (queue.offerLast(DecodeItem.Frame(frame))) {
            queuedFrameCount.incrementAndGet()
            true
        } else {
            false
        }
    }

    private fun decrementQueuedFrames() {
        while (true) {
            val cur = queuedFrameCount.get()
            if (cur <= 0 || queuedFrameCount.compareAndSet(cur, cur - 1)) return
        }
    }

    /** Drops all video frames strictly preceding the newest queued IDR. Returns true if an IDR remains. */
    private fun dropVideoBeforeNewestIdrLocked(): Boolean {
        var newestIdr: DecodeItem.Frame? = null
        for (item in queue) {
            if (item is DecodeItem.Frame && item.frame.isIdr) {
                newestIdr = item
            }
        }
        if (newestIdr == null) return false
        val it = queue.iterator()
        while (it.hasNext()) {
            val item = it.next()
            if (item === newestIdr) break
            if (item is DecodeItem.Frame) {
                decrementQueuedFrames()
                it.remove()
            }
        }
        return true
    }

    private fun pruneAllNonIdrFramesLocked(): Int {
        var removed = 0
        val it = queue.iterator()
        while (it.hasNext()) {
            val item = it.next()
            if (item is DecodeItem.Frame && !item.frame.isIdr) {
                decrementQueuedFrames()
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
                decrementQueuedFrames()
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
        val it = queue.iterator()
        while (it.hasNext()) {
            if (it.next() is DecodeItem.WakeWatchdog) {
                it.remove()
                if (queue.offerLast(item)) return
            }
        }
        queue.pollFirst()?.let { evicted ->
            if (evicted is DecodeItem.Frame) decrementQueuedFrames()
            if (evicted is DecodeItem.SurfaceChanged) {
                evicted.releaseLatch?.countDown()
                evicted.surfaceToRelease?.let { surf ->
                    if (surf !== currentSurface) {
                        runCatching { surf.release() }
                    }
                }
            }
        }
        queue.offerLast(item)
    }

    private fun enqueueIdrLocked(idr: FfiVideoFrame) {
        if (offerFrameLocked(idr)) return
        pruneAllNonIdrFramesLocked()
        if (offerFrameLocked(idr)) return
        evictOldestIdrFrameLocked()
        offerFrameLocked(idr)
    }

    private fun releasePendingLatchesInQueue() {
        for (item in queue) {
            if (item is DecodeItem.SurfaceChanged) {
                item.releaseLatch?.countDown()
                item.surfaceToRelease?.let { surf ->
                    if (surf !== currentSurface) {
                        runCatching { surf.release() }
                    }
                }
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
        if ((prev == NO_TIMESTAMP_YET || now - prev >= cooldownMs) &&
            lastIdrRequestMs.compareAndSet(prev, now)
        ) {
            feedback.requestIdr(reason)
        }
    }

    private fun effectiveWatchdogDelayMs(stage: Int): Long {
        if (!usesDefaultWatchdog) {
            return if (stage < watchdogDelaysMs.size) {
                watchdogDelaysMs[stage]
            } else {
                WATCHDOG_REPEAT_MS
            }
        }
        val rtt = ewmaRttMs.takeIf { it.isFinite() && it > 0.0 }?.toLong() ?: 0L
        return when (stage) {
            0 -> max(1_500L, rtt * 3L)
            1 -> max(3_500L, rtt * 5L)
            2 -> max(7_000L, rtt * 8L)
            else -> max(7_000L, rtt * 8L) + (stage - 2) * WATCHDOG_REPEAT_MS
        }
    }

    private fun decodeLoop() {
        var codec: VideoCodecAdapter? = null
        var activeSurface: Surface? = currentSurface
        var activeConfig: FfiVideoConfig? = currentConfig
        var cachedH264Sets = AnnexBParser.SpsPps(null, null)
        var cachedHevcSets = AnnexBParser.HevcSets(null, null, null, null)
        var awaitingIdrAfterReset = true
        var hasRenderedFrame = false
        var unrenderedInputs = 0
        var inputsSinceLastRender = 0
        var lastInputQueuedMs = NO_TIMESTAMP_YET
        var lastSubmittedPtsUs = -1L
        var lastRenderedMs = NO_TIMESTAMP_YET
        var fpsWindowStartMs = NO_TIMESTAMP_YET
        var fpsWindowCount = 0
        var watchdogStartMs = NO_TIMESTAMP_YET
        var watchdogStage = 0

        fun updateCachedParameterSets(cfg: FfiVideoConfig?) {
            if (cfg == null || cfg.extradata.isEmpty()) {
                cachedH264Sets = AnnexBParser.SpsPps(null, null)
                cachedHevcSets = AnnexBParser.HevcSets(null, null, null, null)
            } else if (cfg.codec == FfiVideoCodec.HEVC) {
                cachedH264Sets = AnnexBParser.SpsPps(null, null)
                cachedHevcSets = AnnexBParser.extractHevcSets(cfg.extradata)
            } else {
                cachedH264Sets = AnnexBParser.extractSpsPps(cfg.extradata)
                cachedHevcSets = AnnexBParser.HevcSets(null, null, null, null)
            }
        }

        fun resetWatchdog() {
            watchdogStartMs = NO_TIMESTAMP_YET
            watchdogStage = 0
        }

        fun releaseCodec() {
            val c = codec
            codec = null
            unrenderedInputs = 0
            inputsSinceLastRender = 0
            lastInputQueuedMs = NO_TIMESTAMP_YET
            lastSubmittedPtsUs = -1L
            runCatching { c?.stopAndRelease() }
        }

        fun recordRenderedFrame(nowMs: Long) {
            hasRenderedFrame = true
            inputsSinceLastRender = 0
            lastRenderedMs = nowMs
            if (!_firstFrameRendered.value) _firstFrameRendered.value = true
            if (_renderStalled.value) _renderStalled.value = false
            resetWatchdog()
            if (fpsWindowStartMs == NO_TIMESTAMP_YET) {
                fpsWindowStartMs = nowMs
                fpsWindowCount = 1
            } else {
                fpsWindowCount++
                val elapsed = nowMs - fpsWindowStartMs
                if (elapsed >= 500L) {
                    _renderedFps.value = (fpsWindowCount * 1_000.0) / elapsed.toDouble()
                    fpsWindowStartMs = nowMs
                    fpsWindowCount = 0
                }
            }
        }

        fun refreshIdleFpsAndStall(nowMs: Long) {
            if (fpsWindowStartMs != NO_TIMESTAMP_YET && (nowMs - fpsWindowStartMs) >= 1_000L) {
                val elapsed = nowMs - fpsWindowStartMs
                if (fpsWindowCount == 0) {
                    _renderedFps.value = 0.0
                    fpsWindowStartMs = NO_TIMESTAMP_YET
                } else {
                    _renderedFps.value = (fpsWindowCount * 1_000.0) / elapsed.toDouble()
                    fpsWindowStartMs = nowMs
                    fpsWindowCount = 0
                }
            } else if (fpsWindowStartMs == NO_TIMESTAMP_YET && _renderedFps.value > 0.0) {
                _renderedFps.value = 0.0
            }
            val waitingForRecovery = awaitingIdrAfterReset || unrenderedInputs > 0
            _renderStalled.value = sessionConnected.get() &&
                hasRenderedFrame &&
                waitingForRecovery &&
                lastRenderedMs != NO_TIMESTAMP_YET &&
                (nowMs - lastRenderedMs) >= RENDER_STALL_THRESHOLD_MS
        }

        fun applySurfaceFrameRateHint(surface: Surface?, fps: Float) {
            if (surface == null || !surfaceValidator(surface)) return
            val safeFps = if (fps.isFinite() && fps > 0f) fps.coerceIn(1f, 240f) else 0f
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                runCatching {
                    surface.setFrameRate(
                        safeFps,
                        Surface.FRAME_RATE_COMPATIBILITY_DEFAULT,
                        Surface.CHANGE_FRAME_RATE_ONLY_IF_SEAMLESS,
                    )
                }
            } else if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                runCatching {
                    surface.setFrameRate(
                        safeFps,
                        Surface.FRAME_RATE_COMPATIBILITY_DEFAULT,
                    )
                }
            }
        }

        fun ensureConfigured(config: FfiVideoConfig, surface: Surface): VideoCodecAdapter? {
            awaitingIdrAfterReset = true
            hasRenderedFrame = false
            _firstFrameRendered.value = false
            _renderStalled.value = false
            resetWatchdog()
            updateCachedParameterSets(config)
            releaseCodec()
            if (!surfaceValidator(surface)) return null
            return try {
                val created = codecFactory.createAndStart(config, surface)
                codec = created
                applySurfaceFrameRateHint(surface, config.fps.toFloat())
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

        /**
         * Drains every immediately ready output buffer, discarding superseded frames with
         * `render = false` and presenting only the newest frame via `releaseOutputBuffer(idx, nanoTime)`.
         */
        fun drainOutputBuffers(c: VideoCodecAdapter, immediate: Boolean): Int {
            var drainedCount = 0
            var latestRenderIdx = -1
            while (true) {
                val timeoutUs = if (immediate || drainedCount > 0) 0L else OUTPUT_TIMEOUT_IDLE_US
                when (val out = c.dequeueOutputBuffer(timeoutUs)) {
                    is OutputPollResult.FrameReady -> {
                        if (out.size > 0) {
                            if (latestRenderIdx >= 0) {
                                c.releaseOutputBuffer(latestRenderIdx, false)
                            }
                            latestRenderIdx = out.index
                        } else {
                            c.releaseOutputBuffer(out.index, false)
                        }
                        if (unrenderedInputs > 0) {
                            unrenderedInputs--
                        }
                        drainedCount++
                    }
                    is OutputPollResult.FormatChanged -> {
                        onVideoSizeChanged?.invoke(out.width, out.height)
                    }
                    is OutputPollResult.TryAgain -> break
                }
            }
            if (latestRenderIdx >= 0) {
                c.releaseOutputBuffer(latestRenderIdx, System.nanoTime())
                recordRenderedFrame(clockMs())
            }
            return drainedCount
        }

        fun isWithinOutputDrainWindow(now: Long): Boolean =
            unrenderedInputs > 0 &&
                outputDrainWindowMs > 0L &&
                lastInputQueuedMs != NO_TIMESTAMP_YET &&
                (now - lastInputQueuedMs) < outputDrainWindowMs

        fun needsWatchdog(): Boolean {
            if (!sessionConnected.get() || activeSurface == null) return false
            if (!usesDefaultWatchdog && watchdogStage >= watchdogDelaysMs.size) return false
            return !hasRenderedFrame || awaitingIdrAfterReset
        }

        fun maybeTickWatchdog(now: Long) {
            refreshIdleFpsAndStall(now)
            // MED-01 / v1.0.4: Distinguish genuine MediaCodec wedging from a healthy 1-frame
            // internal HW decoder pipeline resting on a static desktop!
            // - Pre-first-frame (`!hasRenderedFrame`): release wedged codec once `outputDrainWindowMs`
            //   expires with zero rendered output so cold-start black screens recover promptly.
            // - Post-first-frame (`hasRenderedFrame`): only tear down the codec when >= 3 inputs
            //   have piled up without producing any rendered output (never destroy a healthy codec
            //   holding 1-2 pipelined frames during a static desktop pause).
            if (sessionConnected.get() && activeSurface != null && unrenderedInputs > 0) {
                if (isWithinOutputDrainWindow(now)) {
                    return
                }
                if (hasRenderedFrame && inputsSinceLastRender < POST_FIRST_FRAME_WEDGE_MIN_INPUTS) {
                    return
                }
                Log.w(
                    TAG,
                    "MediaCodec wedged ($inputsSinceLastRender inputs since last render, $unrenderedInputs unrendered after ${outputDrainWindowMs}ms drain window); releasing codec and requesting RECOVERY IDR",
                )
                releaseCodec()
                awaitingIdrAfterReset = true
                watchdogStartMs = now
                watchdogStage++
                requestIdrThrottled(
                    FfiIdrReason.RECOVERY,
                    bypassCooldown = !usesDefaultWatchdog || !hasRenderedFrame,
                )
                return
            }
            if (!needsWatchdog()) {
                resetWatchdog()
                return
            }
            if (watchdogStartMs == NO_TIMESTAMP_YET) {
                watchdogStartMs = now
                return
            }
            val elapsed = now - watchdogStartMs
            val targetDelay = effectiveWatchdogDelayMs(watchdogStage)
            if (elapsed >= targetDelay) {
                watchdogStage++
                requestIdrThrottled(
                    FfiIdrReason.RECOVERY,
                    bypassCooldown = !usesDefaultWatchdog || !hasRenderedFrame,
                )
            }
        }

        fun pollNextItem(): DecodeItem? {
            val now = clockMs()
            val c = codec
            val needOutputDrain = c != null &&
                activeSurface != null &&
                isWithinOutputDrainWindow(now)
            val needsIdleFpsDecay = fpsWindowStartMs != NO_TIMESTAMP_YET || _renderedFps.value > 0.0
            val sessionActive = sessionConnected.get() || (c != null && activeSurface != null)

            val polled = if (needOutputDrain) {
                val remaining = (outputDrainWindowMs - (now - lastInputQueuedMs)).coerceAtLeast(1L)
                queue.poll(min(OUTPUT_RETRY_POLL_MS, remaining), TimeUnit.MILLISECONDS)
            } else if (needsWatchdog()) {
                if (watchdogStartMs == NO_TIMESTAMP_YET) {
                    watchdogStartMs = now
                }
                val targetDelay = effectiveWatchdogDelayMs(watchdogStage)
                val remaining = (targetDelay - (now - watchdogStartMs)).coerceAtLeast(1L)
                queue.poll(min(WATCHDOG_MAX_POLL_MS, remaining), TimeUnit.MILLISECONDS)
            } else if (sessionActive && unrenderedInputs > 0) {
                // MED-07: Continue polling for slow post-drain-window outputs and 1500ms stall detection.
                queue.poll(IDLE_STALL_POLL_MS, TimeUnit.MILLISECONDS)
            } else if (sessionActive && needsIdleFpsDecay) {
                // MED-07: Allow static-screen FPS to decay smoothly to 0.0 instead of blocking in take().
                val pollMs = if (fpsWindowStartMs != NO_TIMESTAMP_YET) {
                    val remaining = (1_000L - (now - fpsWindowStartMs)).coerceAtLeast(1L)
                    min(IDLE_FPS_POLL_MS, remaining)
                } else {
                    IDLE_FPS_POLL_MS
                }
                queue.poll(pollMs, TimeUnit.MILLISECONDS)
            } else {
                queue.take()
            }
            if (polled is DecodeItem.Frame) {
                decrementQueuedFrames()
            }
            return polled
        }

        updateCachedParameterSets(activeConfig)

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
                            drainOutputBuffers(c, immediate = true)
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
                        applySurfaceFrameRateHint(activeSurface, 0f)
                        releaseCodec()
                        activeConfig = null
                        updateCachedParameterSets(null)
                        awaitingIdrAfterReset = true
                        hasRenderedFrame = false
                        lastInputQueuedMs = NO_TIMESTAMP_YET
                        lastRenderedMs = NO_TIMESTAMP_YET
                        fpsWindowStartMs = NO_TIMESTAMP_YET
                        fpsWindowCount = 0
                        _firstFrameRendered.value = false
                        _renderedFps.value = 0.0
                        _renderStalled.value = false
                        resetWatchdog()
                    }

                    is DecodeItem.SurfaceChanged -> {
                        try {
                            val prevSurface = activeSurface
                            val nextSurface = item.surface
                            activeSurface = nextSurface
                            if (nextSurface == null) {
                                applySurfaceFrameRateHint(prevSurface, 0f)
                                releaseCodec()
                                hasRenderedFrame = false
                                fpsWindowStartMs = NO_TIMESTAMP_YET
                                fpsWindowCount = 0
                                _firstFrameRendered.value = false
                                _renderedFps.value = 0.0
                                _renderStalled.value = false
                                awaitingIdrAfterReset = true
                                resetWatchdog()
                            } else if (codec == null || prevSurface !== nextSurface) {
                                hasRenderedFrame = false
                                _firstFrameRendered.value = false
                                _renderStalled.value = false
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
                        updateCachedParameterSets(item.config)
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
                        val inputDeadlineMs = clockMs() + INPUT_RETRY_BUDGET_MS
                        try {
                            if (unrenderedInputs > 0) {
                                drainOutputBuffers(c, immediate = true)
                            }
                            // Symmetric retry loop for BOTH P-frames and IDRs so a momentarily full
                            // MediaCodec input queue drains output instead of truncating the GOP.
                            var inIdx = c.dequeueInputBuffer(0L)
                            var retryAttempts = 0
                            while (inIdx < 0 && running.get() && retryAttempts < MAX_INPUT_RETRY_ATTEMPTS && clockMs() < inputDeadlineMs) {
                                retryAttempts++
                                drainOutputBuffers(c, immediate = true)
                                inIdx = c.dequeueInputBuffer(INPUT_TIMEOUT_US)
                            }

                            var queued = false
                            var droppedOversized = false
                            if (inIdx >= 0) {
                                val inputBuf = c.getInputBuffer(inIdx)
                                if (inputBuf != null) {
                                    inputBuf.clear()
                                    val cachedSps = if (cfg.codec == FfiVideoCodec.HEVC) cachedHevcSets.sps else cachedH264Sets.sps
                                    val cachedPps = if (cfg.codec == FfiVideoCodec.HEVC) cachedHevcSets.pps else cachedH264Sets.pps
                                    val cachedVps = if (cfg.codec == FfiVideoCodec.HEVC) cachedHevcSets.vps else null
                                    val writtenLen = AnnexBParser.writeNormalizedFrame(
                                        frameData = item.frame.data,
                                        codec = cfg.codec,
                                        isIdr = item.frame.isIdr,
                                        cachedSps = cachedSps,
                                        cachedPps = cachedPps,
                                        cachedVps = cachedVps,
                                        dst = inputBuf,
                                    )
                                    if (writtenLen < 0) {
                                        c.queueInputBuffer(inIdx, 0, 0, 0L, 0)
                                        Log.w(
                                            TAG,
                                            "Dropping oversized frame (${item.frame.data.size} bytes, isIdr=${item.frame.isIdr}) exceeding MediaCodec input capacity (${inputBuf.capacity()})",
                                        )
                                        droppedOversized = true
                                        // Any oversized dropped frame (including mid-stream IDR)
                                        // breaks GOP reference integrity; always request recovery.
                                        awaitingIdrAfterReset = true
                                        requestIdrThrottled(
                                            if (item.frame.isIdr) FfiIdrReason.DECODE_ERROR else FfiIdrReason.RECOVERY,
                                        )
                                    } else if (writtenLen == 0) {
                                        c.queueInputBuffer(inIdx, 0, 0, 0L, 0)
                                        droppedOversized = true
                                    } else {
                                        val flags = if (item.frame.isIdr) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0
                                        val rawPtsUs = item.frame.timestampUs.toLong().coerceAtLeast(0L)
                                        val ptsUs = if (rawPtsUs <= lastSubmittedPtsUs) {
                                            lastSubmittedPtsUs + 1L
                                        } else {
                                            rawPtsUs
                                        }
                                        lastSubmittedPtsUs = ptsUs
                                        c.queueInputBuffer(inIdx, 0, writtenLen, ptsUs, flags)
                                        queued = true
                                        unrenderedInputs++
                                        inputsSinceLastRender++
                                        lastInputQueuedMs = clockMs()
                                        if (item.frame.isIdr) {
                                            awaitingIdrAfterReset = false
                                        }
                                    }
                                }
                            }

                            if (queued) {
                                drainOutputBuffers(c, immediate = queuedFrameCount.get() > 0)
                                val elapsedDecodeMs = ((System.nanoTime() - startNs) / 1_000_000L)
                                    .coerceIn(0L, 65535L)
                                    .toInt()
                                lastDecodeDurationMs.set(elapsedDecodeMs)
                            } else if (!droppedOversized) {
                                // MED-01: Release wedged codec when input acquisition fails or returns
                                // a null ByteBuffer so we neither leak buffer indices nor deadlock recovery.
                                Log.w(
                                    TAG,
                                    "MediaCodec input buffer unavailable (inIdx=$inIdx, retries=$retryAttempts); releasing codec",
                                )
                                releaseCodec()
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
