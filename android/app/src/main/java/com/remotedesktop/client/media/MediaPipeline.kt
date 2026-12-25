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
import com.remotedesktop.client.bridge.NativeVideoPull
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import uniffi.core_client_ffi.FfiIdrReason
import uniffi.core_client_ffi.FfiVideoCodec
import uniffi.core_client_ffi.FfiVideoConfig
import uniffi.core_client_ffi.FfiVideoFrame
import java.nio.ByteBuffer
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.ConcurrentHashMap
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
    fun setOutputSurface(surface: Surface): Boolean = false
    val supportsAdaptivePlayback: Boolean get() = false
    val adaptiveMaxWidth: Int get() = 0
    val adaptiveMaxHeight: Int get() = 0
    fun stopAndRelease()
}

internal fun interface VideoCodecFactory {
    fun createAndStart(config: FfiVideoConfig, surface: Surface): VideoCodecAdapter
}

fun interface DirectPollFn {
    fun poll(handle: Long, dst: ByteBuffer, metaOut: LongArray, timeoutMs: Int): Int
}

private object AndroidMediaCodecFactory : VideoCodecFactory {
    private data class CachedDecoderInfo(
        val name: String?,
        val supportsAdaptive: Boolean,
        val maxAdaptiveWidth: Int,
        val maxAdaptiveHeight: Int,
    )

    private val decoderCache = ConcurrentHashMap<String, CachedDecoderInfo>()
    private val winningTierCache = ConcurrentHashMap<String, FormatHints>()

    private fun isSoftwareDecoder(info: MediaCodecInfo): Boolean {
        if (Build.VERSION.SDK_INT >= 29 && info.isSoftwareOnly) return true
        val lower = info.name.lowercase()
        return lower.startsWith("omx.google.") ||
            lower.startsWith("c2.android.") ||
            lower.contains(".sw.") ||
            lower.contains("swvdec") ||
            lower.contains("ffmpeg") ||
            lower.contains("software")
    }

    private fun selectHardwareDecoder(mime: String): CachedDecoderInfo {
        decoderCache[mime]?.let { return it }
        val resolved = try {
            val list = MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos
            var bestScore = -1
            var bestInfo: CachedDecoderInfo? = null
            for (info in list) {
                if (info.isEncoder) continue
                if (Build.VERSION.SDK_INT >= 29 &&
                    (info.isAlias || !info.isHardwareAccelerated || info.isSoftwareOnly)
                ) {
                    continue
                }
                if (isSoftwareDecoder(info)) continue
                val supported = info.supportedTypes.any { it.equals(mime, ignoreCase = true) }
                if (!supported) continue
                val caps = runCatching { info.getCapabilitiesForType(mime) }.getOrNull()
                val hasLowLatency = Build.VERSION.SDK_INT >= 30 &&
                    caps?.isFeatureSupported(MediaCodecInfo.CodecCapabilities.FEATURE_LowLatency) == true
                val isCodec2 = info.name.lowercase().startsWith("c2.")
                val score = (if (hasLowLatency) 4 else 0) + (if (isCodec2) 2 else 1)
                if (score > bestScore) {
                    bestScore = score
                    val adaptive = caps?.isFeatureSupported(
                        MediaCodecInfo.CodecCapabilities.FEATURE_AdaptivePlayback,
                    ) == true
                    val vc = caps?.videoCapabilities
                    val maxW = vc?.supportedWidths?.upper?.coerceAtMost(4096) ?: 2560
                    val maxH = vc?.supportedHeights?.upper?.coerceAtMost(2560) ?: 1600
                    bestInfo = CachedDecoderInfo(
                        name = info.name,
                        supportsAdaptive = adaptive,
                        maxAdaptiveWidth = (maxW and 1.inv()).coerceAtLeast(16),
                        maxAdaptiveHeight = (maxH and 1.inv()).coerceAtLeast(16),
                    )
                }
            }
            bestInfo ?: CachedDecoderInfo(null, false, 0, 0)
        } catch (_: Throwable) {
            CachedDecoderInfo(null, false, 0, 0)
        }
        decoderCache.putIfAbsent(mime, resolved)
        return resolved
    }

    private data class FormatHints(
        val includeColor: Boolean,
        val includeLowLatency: Boolean,
        val includeOperatingRate: Boolean,
        val includeAdaptive: Boolean,
        val includePriority: Boolean,
    )

    private fun applyVendorLowLatencyKeys(format: MediaFormat, codecName: String) {
        val lower = codecName.lowercase()
        when {
            lower.contains("qti") || lower.contains("qcom") -> {
                format.setInteger("vendor.qti-ext-dec-low-latency.enable", 1)
            }
            lower.contains("mtk") -> {
                format.setInteger("vdec-lowlatency", 1)
            }
            lower.contains("exynos") -> {
                format.setInteger("vendor.rtc-ext-dec-low-latency.enable", 1)
            }
            lower.contains("hisi") -> {
                format.setInteger(
                    "vendor.hisi-ext-low-latency-video-dec.video-scene-for-low-latency-req",
                    1,
                )
                format.setInteger(
                    "vendor.hisi-ext-low-latency-video-dec.video-scene-for-low-latency-rdy",
                    -1,
                )
            }
            lower.contains("amlogic") -> {
                format.setInteger("vendor.low-latency.enable", 1)
            }
        }
    }

    private fun buildFormat(
        config: FfiVideoConfig,
        mime: String,
        codecName: String?,
        hints: FormatHints,
        adaptiveW: Int,
        adaptiveH: Int,
    ): MediaFormat {
        val rawW = config.width.toInt()
        val rawH = config.height.toInt()
        if (rawW < 128 || rawH < 128) {
            Log.w("MediaPipeline", "Video size ${rawW}x${rawH} is below legacy OMX minSize (128x128); HW decode may fail")
        }
        val width = max(16, rawW)
        val height = max(16, rawH)
        val fps = max(1, config.fps.toInt())
        val format = MediaFormat.createVideoFormat(mime, width, height)
        if (hints.includePriority) {
            format.setInteger(MediaFormat.KEY_PRIORITY, 0)
        }
        if (hints.includeOperatingRate && Build.VERSION.SDK_INT >= 23) {
            format.setInteger(MediaFormat.KEY_OPERATING_RATE, max(fps * 2, 120))
        }
        if (hints.includeLowLatency) {
            if (Build.VERSION.SDK_INT >= 30) {
                format.setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
            }
            if (codecName != null) {
                applyVendorLowLatencyKeys(format, codecName)
            }
        }
        if (hints.includeAdaptive && adaptiveW >= width && adaptiveH >= height) {
            format.setInteger(MediaFormat.KEY_MAX_WIDTH, adaptiveW)
            format.setInteger(MediaFormat.KEY_MAX_HEIGHT, adaptiveH)
        }
        format.setInteger(MediaFormat.KEY_FRAME_RATE, fps)
        if (hints.includeColor) {
            format.setInteger(MediaFormat.KEY_COLOR_STANDARD, MediaFormat.COLOR_STANDARD_BT709)
            format.setInteger(MediaFormat.KEY_COLOR_RANGE, MediaFormat.COLOR_RANGE_LIMITED)
            format.setInteger(MediaFormat.KEY_COLOR_TRANSFER, MediaFormat.COLOR_TRANSFER_SDR_VIDEO)
        }
        val maxInputBytes = if (hints.includeAdaptive && adaptiveW >= width && adaptiveH >= height) {
            max(max(width * height, adaptiveW * adaptiveH), 512 * 1024)
        } else {
            max(width * height, 512 * 1024)
        }
        format.setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, maxInputBytes)
        if (config.extradata.isNotEmpty()) {
            when (config.codec) {
                FfiVideoCodec.HEVC -> {
                    val csd0 = AnnexBParser.extractHevcParameterSets(config.extradata) ?: config.extradata
                    format.setByteBuffer("csd-0", ByteBuffer.wrap(csd0))
                }
                FfiVideoCodec.AV1 -> {
                    // AV1 codec-specific data is raw Sequence Header OBUs, not Annex-B SPS/PPS
                    format.setByteBuffer("csd-0", ByteBuffer.wrap(config.extradata))
                }
                FfiVideoCodec.H264 -> {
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
        val preferred = selectHardwareDecoder(mime)
        val preferredName = preferred.name
        val reqW = max(16, config.width.toInt())
        val reqH = max(16, config.height.toInt())
        val adaptiveW = if (preferred.supportsAdaptive) {
            min(max(2560, reqW), max(preferred.maxAdaptiveWidth, reqW)) and 1.inv()
        } else {
            0
        }
        val adaptiveH = if (preferred.supportsAdaptive) {
            min(max(1600, reqH), max(preferred.maxAdaptiveHeight, reqH)) and 1.inv()
        } else {
            0
        }
        val tierKey = "${mime}|${preferredName ?: "default"}"
        val cachedHints = winningTierCache[tierKey]
        val baseAttempts = buildList {
            if (preferredName != null) {
                add(preferredName to FormatHints(includeColor = true, includeLowLatency = true, includeOperatingRate = true, includeAdaptive = true, includePriority = true))
                add(preferredName to FormatHints(includeColor = false, includeLowLatency = true, includeOperatingRate = true, includeAdaptive = true, includePriority = true))
                add(preferredName to FormatHints(includeColor = false, includeLowLatency = true, includeOperatingRate = false, includeAdaptive = true, includePriority = true))
                add(preferredName to FormatHints(includeColor = false, includeLowLatency = true, includeOperatingRate = false, includeAdaptive = false, includePriority = true))
                add(preferredName to FormatHints(includeColor = false, includeLowLatency = false, includeOperatingRate = true, includeAdaptive = false, includePriority = true))
                add(preferredName to FormatHints(includeColor = false, includeLowLatency = false, includeOperatingRate = false, includeAdaptive = false, includePriority = true))
            }
            add(null to FormatHints(includeColor = false, includeLowLatency = false, includeOperatingRate = false, includeAdaptive = false, includePriority = true))
            add(null to FormatHints(includeColor = false, includeLowLatency = false, includeOperatingRate = false, includeAdaptive = false, includePriority = false))
        }
        val attempts = if (cachedHints != null) {
            listOf(preferredName to cachedHints) + baseAttempts.filterNot { it.first == preferredName && it.second == cachedHints }
        } else {
            baseAttempts
        }
        var created: MediaCodec? = null
        var adaptiveActive = false
        var lastError: Throwable? = null
        for ((idx, attempt) in attempts.withIndex()) {
            val (codecName, hints) = attempt
            try {
                val fmt = buildFormat(config, mime, codecName, hints, adaptiveW, adaptiveH)
                created = openAndConfigure(codecName, mime, fmt, surface)
                adaptiveActive = hints.includeAdaptive && adaptiveW >= reqW && adaptiveH >= reqH
                if (codecName == preferredName) {
                    winningTierCache[tierKey] = hints
                }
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
            override val supportsAdaptivePlayback: Boolean = adaptiveActive
            override val adaptiveMaxWidth: Int = if (adaptiveActive) adaptiveW else 0
            override val adaptiveMaxHeight: Int = if (adaptiveActive) adaptiveH else 0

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

            override fun setOutputSurface(surface: Surface): Boolean {
                if (Build.VERSION.SDK_INT < Build.VERSION_CODES.M) return false
                return runCatching {
                    activeCodec.setOutputSurface(surface)
                    true
                }.getOrElse {
                    Log.w("MediaPipeline", "MediaCodec.setOutputSurface failed; falling back to reconfigure", it)
                    false
                }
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
    private val handoffDummySurfaceProvider: (() -> Surface?)? = null,
    private val surfaceFactory: (SurfaceTexture) -> Surface = { Surface(it) },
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
        internal const val DIRECT_POOL_SLOTS = 20
        internal const val INITIAL_DIRECT_BUFFER_BYTES = 512 * 1024
        internal const val MAX_RETURNED_DIRECT_BUFFER_BYTES = 2 * 1024 * 1024
        internal const val MAX_DIRECT_POOL_BYTES = 16 * 1024 * 1024
        internal const val MAX_DIRECT_BUFFER_BYTES = 16 * 1024 * 1024
        private const val QUEUE_CAPACITY = MAX_QUEUED_FRAMES * 2 + 32
        private const val VIDEO_DISCONTINUITY_SENTINEL_TS = ULong.MAX_VALUE
        private const val MEDIA_ACK_MIN_INTERVAL_MS = 40L
        private const val INPUT_TIMEOUT_US = 8_000L
        private const val INPUT_RETRY_BUDGET_MS = 100L
        private const val MAX_INPUT_RETRY_ATTEMPTS = 12
        private const val OUTPUT_TIMEOUT_IDLE_US = 3_000L
        private const val OUTPUT_RETRY_POLL_FAST_MS = 2L
        private const val OUTPUT_RETRY_POLL_MED_MS = 8L
        private const val OUTPUT_RETRY_POLL_SLOW_MS = 25L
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
        private const val IDLE_STALL_POLL_MS = 250L
        private const val IDLE_STATIC_POLL_MS = 500L
        private const val CONFIG_BACKOFF_INITIAL_MS = 100L
        private const val CONFIG_BACKOFF_MAX_MS = 1_500L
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
        data class Frame(
            val frame: FfiVideoFrame,
            val claimed: AtomicBoolean = AtomicBoolean(false),
        ) : DecodeItem()
        data class DirectFrame(
            val buffer: ByteBuffer,
            val length: Int,
            val seqId: UInt,
            val timestampUs: ULong,
            val isIdr: Boolean,
            val claimed: AtomicBoolean = AtomicBoolean(false),
        ) : DecodeItem()
        data class SurfaceChanged(
            val surface: Surface?,
            val surfaceToRelease: Surface? = null,
            val releaseLatch: CountDownLatch? = null,
        ) : DecodeItem()
        data class ReleaseSurface(val surface: Surface) : DecodeItem()
        object Reset : DecodeItem()
        object MarkAwaitingIdr : DecodeItem()
        object WakeWatchdog : DecodeItem()
        object Shutdown : DecodeItem()
    }

    private class DirectPullSession(
        val handle: Long,
        val cancelled: AtomicBoolean = AtomicBoolean(false),
        @Volatile var thread: Thread? = null,
    )

    private val stateLock = Any()
    private val queue = LinkedBlockingDeque<DecodeItem>(QUEUE_CAPACITY)
    private val queuedFrameCount = AtomicInteger(0)
    // Lazy-allocated direct buffer pool bounded by slot count and total pooled byte budget
    private val directBufferPool = ArrayBlockingQueue<ByteBuffer>(DIRECT_POOL_SLOTS)
    private val directPooledBytes = AtomicLong(0L)
    private val directLiveSlots = AtomicInteger(0)
    @Volatile
    private var directPullSession: DirectPullSession? = null
    private val running = AtomicBoolean(false)
    private val sessionConnected = AtomicBoolean(false)
    private val hasSurfaceEverBeenDestroyed = AtomicBoolean(false)
    private var awaitingRecoveryIdrOnEnqueue = false
    private val lastIdrRequestMs = AtomicLong(NO_TIMESTAMP_YET)
    private val lastAckSentMs = AtomicLong(NO_TIMESTAMP_YET)
    private val lastDecodeDurationMs = AtomicInteger(0)
    private val surfaceHandoffDeadlineMs = AtomicLong(0L)

    /** Arms a short window allowing codec survival across TextureView -> SurfaceView swap via setOutputSurface. */
    fun beginSurfaceHandoff(windowMs: Long = 1_500L) {
        surfaceHandoffDeadlineMs.set(clockMs() + windowMs.coerceIn(100L, 5_000L))
    }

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
    private var ownedSurfaceTexture: SurfaceTexture? = null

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
                if (isVideoFrameItem(item) ||
                    item is DecodeItem.Config ||
                    item is DecodeItem.Reset ||
                    item is DecodeItem.MarkAwaitingIdr
                ) {
                    it.remove()
                    if (isVideoFrameItem(item) && tryClaimVideoItem(item)) {
                        releaseDirectBufferOnly(item)
                    }
                }
            }
            if (running.get()) {
                enqueuePriorityLocked(DecodeItem.Reset)
            }
        }
    }

    fun stop() {
        detachDirectPull()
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
                    if (evicted != null && isVideoFrameItem(evicted) && tryClaimVideoItem(evicted)) {
                        releaseDirectBufferOnly(evicted)
                    }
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
        for (item in queue) {
            if (isVideoFrameItem(item) && tryClaimVideoItem(item)) {
                releaseDirectBufferOnly(item)
            }
        }
        queue.clear()
        queuedFrameCount.set(0)
    }

    /** Starts a zero-copy pull thread draining frames directly from Rust's `DirectVideoQueue`. */
    fun attachDirectPull(
        queueHandle: Long,
        pollFn: DirectPollFn,
        onFatalError: (() -> Unit)? = null,
    ) {
        if (queueHandle <= 0L) {
            detachDirectPull()
            return
        }
        val existing = directPullSession
        if (existing != null && !existing.cancelled.get() && existing.handle == queueHandle) return
        detachDirectPull()
        if (!running.get()) start()
        val session = DirectPullSession(queueHandle)
        val thread = Thread({ directPullLoop(session, pollFn, onFatalError) }, "DirectVideoPullThread").apply {
            isDaemon = true
            priority = Thread.MAX_PRIORITY - 1
        }
        session.thread = thread
        directPullSession = session
        thread.start()
    }

    /** Stops the zero-copy pull thread cleanly using a per-session cancel token. */
    fun detachDirectPull() {
        val session = directPullSession
        directPullSession = null
        if (session == null) return
        session.cancelled.set(true)
        val t = session.thread
        t?.interrupt()
        if (t != null && Thread.currentThread() !== t) {
            runCatching { t.join(250L) }
        }
    }

    private fun acquireDirectBuffer(): ByteBuffer? {
        directBufferPool.poll()?.let { buf ->
            directPooledBytes.addAndGet(-buf.capacity().toLong())
            return buf
        }
        if (directLiveSlots.get() < DIRECT_POOL_SLOTS) {
            val allocated = runCatching { ByteBuffer.allocateDirect(INITIAL_DIRECT_BUFFER_BYTES) }.getOrNull()
            if (allocated != null) {
                directLiveSlots.incrementAndGet()
                return allocated
            }
        }
        return directBufferPool.poll(50L, TimeUnit.MILLISECONDS)?.also { buf ->
            directPooledBytes.addAndGet(-buf.capacity().toLong())
        }
    }

    private fun directPullLoop(
        session: DirectPullSession,
        pollFn: DirectPollFn,
        onFatalError: (() -> Unit)?,
    ) {
        val queueHandle = session.handle
        val metaOut = LongArray(4)
        var heldBuf: ByteBuffer? = null
        try {
            while (!session.cancelled.get() && !Thread.currentThread().isInterrupted) {
                val buf = heldBuf ?: acquireDirectBuffer() ?: continue
                heldBuf = buf
                buf.clear()
                val status = try {
                    pollFn.poll(queueHandle, buf, metaOut, 100)
                } catch (t: Throwable) {
                    Log.w(TAG, "Direct video pull error", t)
                    if (t is UnsatisfiedLinkError) {
                        onFatalError?.invoke()
                        break
                    }
                    continue
                }
                if (session.cancelled.get()) {
                    returnDirectBuffer(buf)
                    heldBuf = null
                    break
                }
                when (status) {
                    NativeVideoPull.STATUS_TIMEOUT -> {
                        returnDirectBuffer(buf)
                        heldBuf = null
                    }
                    NativeVideoPull.STATUS_CLOSED -> {
                        returnDirectBuffer(buf)
                        heldBuf = null
                        break
                    }
                    NativeVideoPull.STATUS_DISCONTINUITY -> {
                        returnDirectBuffer(buf)
                        heldBuf = null
                        onDirectDiscontinuity()
                    }
                    NativeVideoPull.STATUS_BUFFER_TOO_SMALL -> {
                        val requiredLenLong = metaOut[3]
                        if (requiredLenLong in 1L..MAX_DIRECT_BUFFER_BYTES.toLong()) {
                            val requiredLen = requiredLenLong.toInt()
                            val grownCap = min(
                                MAX_DIRECT_BUFFER_BYTES,
                                max(buf.capacity() * 2, (requiredLen + 65535) and 65535.inv()),
                            )
                            val allocated = runCatching { ByteBuffer.allocateDirect(grownCap) }.getOrNull()
                            if (allocated != null) {
                                // Return the undersized buffer without leaking a live slot
                                returnDirectBuffer(buf)
                                directLiveSlots.incrementAndGet()
                                heldBuf = allocated
                            } else {
                                returnDirectBuffer(buf)
                                heldBuf = null
                                requestIdrThrottled(FfiIdrReason.RECOVERY)
                                Thread.sleep(100L)
                            }
                        } else {
                            returnDirectBuffer(buf)
                            heldBuf = null
                            requestIdrThrottled(FfiIdrReason.RECOVERY)
                            Thread.sleep(100L)
                        }
                    }
                    NativeVideoPull.STATUS_FRAME -> {
                        val seqId = metaOut[0].toUInt()
                        val timestampUs = metaOut[1].toULong()
                        val isIdr = metaOut[2] != 0L
                        val lenLong = metaOut[3]
                        if (lenLong < 0L || lenLong > buf.capacity().toLong()) {
                            returnDirectBuffer(buf)
                            heldBuf = null
                            requestIdrThrottled(FfiIdrReason.RECOVERY)
                        } else {
                            heldBuf = null
                            onDirectVideoFrame(buf, lenLong.toInt(), seqId, timestampUs, isIdr)
                        }
                    }
                    else -> {
                        returnDirectBuffer(buf)
                        heldBuf = null
                    }
                }
            }
        } catch (_: InterruptedException) {
            Thread.currentThread().interrupt()
        } finally {
            heldBuf?.let { returnDirectBuffer(it) }
            session.cancelled.set(true)
            if (directPullSession === session) {
                directPullSession = null
            }
        }
    }

    private fun onDirectDiscontinuity() {
        if (!running.get()) return
        synchronized(stateLock) {
            if (pendingPreSurfaceIdr != null) {
                droppedPFramesSincePreSurfaceIdr = true
            }
            pruneAllNonIdrFramesLocked()
            awaitingRecoveryIdrOnEnqueue = true
            enqueuePriorityLocked(DecodeItem.MarkAwaitingIdr)
        }
        requestIdrThrottled(FfiIdrReason.RECOVERY)
    }

    private fun onDirectVideoFrame(
        buffer: ByteBuffer,
        len: Int,
        seqId: UInt,
        timestampUs: ULong,
        isIdr: Boolean,
    ) {
        if (!running.get()) {
            returnDirectBuffer(buffer)
            return
        }
        var requestReason: FfiIdrReason? = null
        var enqueued = false
        synchronized(stateLock) {
            val cfg = currentConfig
            if (cfg == null) {
                requestReason = FfiIdrReason.INITIAL
                return@synchronized
            }
            if (currentSurface == null) {
                if (isIdr && len > 0) {
                    val copy = ByteArray(len)
                    val prevPos = buffer.position()
                    val prevLimit = buffer.limit()
                    buffer.position(0)
                    buffer.limit(len)
                    buffer.get(copy)
                    buffer.limit(prevLimit)
                    buffer.position(prevPos)
                    pendingPreSurfaceIdr = FfiVideoFrame(seqId, timestampUs, true, copy)
                    pendingPreSurfaceIdrConfig = cfg
                    droppedPFramesSincePreSurfaceIdr = false
                } else if (!isIdr && pendingPreSurfaceIdr != null) {
                    droppedPFramesSincePreSurfaceIdr = true
                }
                return@synchronized
            }
            val item = DecodeItem.DirectFrame(buffer, len, seqId, timestampUs, isIdr)
            if (isIdr) {
                if (queuedFrameCount.get() >= MAX_QUEUED_FRAMES) {
                    pruneAllNonIdrFramesLocked()
                }
                awaitingRecoveryIdrOnEnqueue = false
                enqueued = enqueueIdrItemLocked(item)
            } else {
                if (awaitingRecoveryIdrOnEnqueue) {
                    requestReason = FfiIdrReason.RECOVERY
                    return@synchronized
                }
                if (queuedFrameCount.get() >= MAX_QUEUED_FRAMES) {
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
                if (offerVideoItemLocked(item)) {
                    enqueued = true
                    return@synchronized
                }
                dropVideoBeforeNewestIdrLocked()
                if (offerVideoItemLocked(item)) {
                    enqueued = true
                } else {
                    val dropped = pruneAllNonIdrFramesLocked()
                    if (dropped > 0) {
                        awaitingRecoveryIdrOnEnqueue = true
                        enqueuePriorityLocked(DecodeItem.MarkAwaitingIdr)
                        requestReason = FfiIdrReason.RECOVERY
                    }
                }
            }
        }
        if (!enqueued) {
            returnDirectBuffer(buffer)
        }
        maybeSendReceiptAck(seqId, forceImmediate = isIdr)
        requestReason?.let { requestIdrThrottled(it) }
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
                // queued IDR intact) and require a fresh IDR so resolution/codec switches cut cleanly.
                pruneAllNonIdrFramesLocked()
                awaitingRecoveryIdrOnEnqueue = true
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
        val inHandoff = clockMs() < surfaceHandoffDeadlineMs.get()
        var releaseLatch: CountDownLatch? = null
        synchronized(stateLock) {
            if (currentSurface !== holder.surface) {
                return
            }
            if (!inHandoff) {
                hasSurfaceEverBeenDestroyed.set(true)
            }
            pendingPreSurfaceIdr = null
            pendingPreSurfaceIdrConfig = null
            droppedPFramesSincePreSurfaceIdr = false
            currentSurface = null
            awaitingRecoveryIdrOnEnqueue = true
            val it = queue.iterator()
            while (it.hasNext()) {
                val item = it.next()
                if (isVideoFrameItem(item)) {
                    it.remove()
                    if (tryClaimVideoItem(item)) {
                        releaseDirectBufferOnly(item)
                    }
                }
            }
            if (running.get()) {
                val latch = if (shouldWait) CountDownLatch(1) else null
                releaseLatch = latch
                enqueuePriorityLocked(DecodeItem.SurfaceChanged(null, releaseLatch = latch))
            }
        }
        val latchToAwait = releaseLatch
        if (latchToAwait != null && surfaceDestroySyncTimeoutMs > 0L) {
            try {
                latchToAwait.await(surfaceDestroySyncTimeoutMs, TimeUnit.MILLISECONDS)
            } catch (_: InterruptedException) {
                Thread.currentThread().interrupt()
            }
        }
    }

    override fun onSurfaceTextureAvailable(surfaceTexture: SurfaceTexture, width: Int, height: Int) {
        val surface = surfaceFactory(surfaceTexture)
        if (!running.get()) start()
        val idrReason: FfiIdrReason?
        synchronized(stateLock) {
            val prevOwned = ownedTextureSurface
            ownedSurfaceTexture = surfaceTexture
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
        if (ownedSurfaceTexture !== surfaceTexture) {
            onSurfaceTextureAvailable(surfaceTexture, width, height)
        }
    }

    override fun onSurfaceTextureDestroyed(surfaceTexture: SurfaceTexture): Boolean {
        val shouldWait = running.get() && Thread.currentThread() !== decoderThread
        val inHandoff = clockMs() < surfaceHandoffDeadlineMs.get()
        var releaseLatch: CountDownLatch? = null
        var releaseImmediately: Surface? = null
        synchronized(stateLock) {
            if (ownedSurfaceTexture !== surfaceTexture) {
                return true
            }
            ownedSurfaceTexture = null
            val prevOwned = ownedTextureSurface
            ownedTextureSurface = null
            if (currentSurface !== prevOwned) {
                // Defer Surface.release() onto MediaDecoderThread so it runs strictly after any
                // queued SurfaceChanged(newSurface) instead of abandoning an active MediaCodec surface.
                if (prevOwned != null) {
                    if (running.get()) {
                        enqueuePriorityLocked(DecodeItem.ReleaseSurface(prevOwned))
                    } else {
                        releaseImmediately = prevOwned
                    }
                }
            } else {
                if (!inHandoff) {
                    hasSurfaceEverBeenDestroyed.set(true)
                }
                pendingPreSurfaceIdr = null
                pendingPreSurfaceIdrConfig = null
                droppedPFramesSincePreSurfaceIdr = false
                currentSurface = null
                awaitingRecoveryIdrOnEnqueue = true
                val it = queue.iterator()
                while (it.hasNext()) {
                    val item = it.next()
                    if (isVideoFrameItem(item)) {
                        it.remove()
                        if (tryClaimVideoItem(item)) {
                            releaseDirectBufferOnly(item)
                        }
                    }
                }
                if (running.get()) {
                    val latch = if (shouldWait) CountDownLatch(1) else null
                    releaseLatch = latch
                    enqueuePriorityLocked(
                        DecodeItem.SurfaceChanged(null, surfaceToRelease = prevOwned, releaseLatch = latch)
                    )
                } else {
                    releaseImmediately = prevOwned
                }
            }
        }
        releaseImmediately?.let { runCatching { it.release() } }
        val latchToAwait = releaseLatch
        if (latchToAwait != null && surfaceDestroySyncTimeoutMs > 0L) {
            try {
                latchToAwait.await(surfaceDestroySyncTimeoutMs, TimeUnit.MILLISECONDS)
            } catch (_: InterruptedException) {
                Thread.currentThread().interrupt()
            }
        }
        return true
    }

    override fun onSurfaceTextureUpdated(surfaceTexture: SurfaceTexture) = Unit

    private fun decrementDirectLiveSlots() {
        while (true) {
            val cur = directLiveSlots.get()
            if (cur <= 0 || directLiveSlots.compareAndSet(cur, cur - 1)) return
        }
    }

    private fun returnDirectBuffer(buf: ByteBuffer) {
        val cap = buf.capacity()
        if (cap > MAX_RETURNED_DIRECT_BUFFER_BYTES ||
            directPooledBytes.get() + cap > MAX_DIRECT_POOL_BYTES
        ) {
            decrementDirectLiveSlots()
            return
        }
        buf.clear()
        if (directBufferPool.offer(buf)) {
            directPooledBytes.addAndGet(cap.toLong())
        } else {
            decrementDirectLiveSlots()
        }
    }

    private fun isVideoFrameItem(item: DecodeItem): Boolean =
        item is DecodeItem.Frame || item is DecodeItem.DirectFrame

    private fun isIdrFrameItem(item: DecodeItem): Boolean =
        (item is DecodeItem.Frame && item.frame.isIdr) ||
            (item is DecodeItem.DirectFrame && item.isIdr)

    private fun tryClaimVideoItem(item: DecodeItem): Boolean {
        val claimed = when (item) {
            is DecodeItem.Frame -> item.claimed.compareAndSet(false, true)
            is DecodeItem.DirectFrame -> item.claimed.compareAndSet(false, true)
            else -> false
        }
        if (claimed) {
            decrementQueuedFrames()
        }
        return claimed
    }

    private fun releaseDirectBufferOnly(item: DecodeItem) {
        if (item is DecodeItem.DirectFrame) {
            returnDirectBuffer(item.buffer)
        }
    }

    private fun offerVideoItemLocked(item: DecodeItem): Boolean {
        return if (queue.offerLast(item)) {
            queuedFrameCount.incrementAndGet()
            true
        } else {
            false
        }
    }

    private fun offerFrameLocked(frame: FfiVideoFrame): Boolean =
        offerVideoItemLocked(DecodeItem.Frame(frame))

    private fun decrementQueuedFrames() {
        while (true) {
            val cur = queuedFrameCount.get()
            if (cur <= 0 || queuedFrameCount.compareAndSet(cur, cur - 1)) return
        }
    }

    /** Drops all video frames strictly preceding the newest queued IDR. Returns true if an IDR remains. */
    private fun dropVideoBeforeNewestIdrLocked(): Boolean {
        var newestIdr: DecodeItem? = null
        for (item in queue) {
            if (isIdrFrameItem(item)) {
                newestIdr = item
            }
        }
        if (newestIdr == null) return false
        val it = queue.iterator()
        while (it.hasNext()) {
            val item = it.next()
            if (item === newestIdr) break
            if (isVideoFrameItem(item)) {
                it.remove()
                if (tryClaimVideoItem(item)) {
                    releaseDirectBufferOnly(item)
                }
            }
        }
        return true
    }

    private fun pruneAllNonIdrFramesLocked(): Int {
        var removed = 0
        val it = queue.iterator()
        while (it.hasNext()) {
            val item = it.next()
            if (isVideoFrameItem(item) && !isIdrFrameItem(item)) {
                it.remove()
                if (tryClaimVideoItem(item)) {
                    releaseDirectBufferOnly(item)
                    removed++
                }
            }
        }
        return removed
    }

    private fun evictOldestIdrFrameLocked(): Boolean {
        val it = queue.iterator()
        while (it.hasNext()) {
            val item = it.next()
            if (isIdrFrameItem(item)) {
                it.remove()
                if (tryClaimVideoItem(item)) {
                    releaseDirectBufferOnly(item)
                }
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
            if (isVideoFrameItem(evicted) && tryClaimVideoItem(evicted)) {
                releaseDirectBufferOnly(evicted)
            }
            if (evicted is DecodeItem.SurfaceChanged) {
                evicted.releaseLatch?.countDown()
                evicted.surfaceToRelease?.let { surf ->
                    if (surf !== currentSurface) {
                        runCatching { surf.release() }
                    }
                }
            } else if (evicted is DecodeItem.ReleaseSurface) {
                if (evicted.surface !== currentSurface) {
                    runCatching { evicted.surface.release() }
                }
            }
        }
        queue.offerLast(item)
    }

    private fun enqueueIdrItemLocked(item: DecodeItem): Boolean {
        if (offerVideoItemLocked(item)) return true
        pruneAllNonIdrFramesLocked()
        if (offerVideoItemLocked(item)) return true
        evictOldestIdrFrameLocked()
        return offerVideoItemLocked(item)
    }

    private fun enqueueIdrLocked(idr: FfiVideoFrame) {
        enqueueIdrItemLocked(DecodeItem.Frame(idr))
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
            } else if (item is DecodeItem.ReleaseSurface) {
                if (item.surface !== currentSurface) {
                    runCatching { item.surface.release() }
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
        runCatching {
            android.os.Process.setThreadPriority(android.os.Process.THREAD_PRIORITY_URGENT_DISPLAY)
        }
        var codec: VideoCodecAdapter? = null
        var codecConfig: FfiVideoConfig? = null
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
        var parkedOnDummy = false
        var dummyTexture: SurfaceTexture? = null
        var dummySurface: Surface? = null
        var dummyOwnedInternally = false
        var configFailureBackoffMs = 0L
        var nextConfigAttemptMs = NO_TIMESTAMP_YET

        fun getOrCreateDummySurface(): Surface? {
            dummySurface?.let { return it }
            handoffDummySurfaceProvider?.let { provider ->
                val supplied = runCatching { provider() }.getOrNull()
                if (supplied != null) {
                    dummySurface = supplied
                    dummyOwnedInternally = false
                    return supplied
                }
            }
            return runCatching {
                val tex = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                    SurfaceTexture(false)
                } else {
                    SurfaceTexture(0)
                }.apply { setDefaultBufferSize(1, 1) }
                val surf = Surface(tex)
                dummyTexture = tex
                dummySurface = surf
                dummyOwnedInternally = true
                surf
            }.getOrNull()
        }

        fun releaseDummySurface() {
            val surf = dummySurface
            val tex = dummyTexture
            val owned = dummyOwnedInternally
            dummySurface = null
            dummyTexture = null
            dummyOwnedInternally = false
            if (owned) {
                runCatching { surf?.release() }
                runCatching { tex?.release() }
            }
        }

        fun updateCachedParameterSets(cfg: FfiVideoConfig?) {
            if (cfg == null || cfg.extradata.isEmpty() || cfg.codec == FfiVideoCodec.AV1) {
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
            codecConfig = null
            parkedOnDummy = false
            unrenderedInputs = 0
            inputsSinceLastRender = 0
            lastInputQueuedMs = NO_TIMESTAMP_YET
            lastSubmittedPtsUs = -1L
            runCatching { c?.stopAndRelease() }
        }

        fun isCodecCompatible(
            c: VideoCodecAdapter,
            configured: FfiVideoConfig?,
            target: FfiVideoConfig?,
        ): Boolean {
            if (configured == null || target == null) return false
            if (configured.codec != target.codec) return false
            if (sameVideoConfig(configured, target)) return true
            return c.supportsAdaptivePlayback &&
                target.width.toInt() <= c.adaptiveMaxWidth &&
                target.height.toInt() <= c.adaptiveMaxHeight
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
            val waitingForRecovery = awaitingIdrAfterReset ||
                inputsSinceLastRender >= POST_FIRST_FRAME_WEDGE_MIN_INPUTS
            _renderStalled.value = sessionConnected.get() &&
                hasRenderedFrame &&
                waitingForRecovery &&
                lastRenderedMs != NO_TIMESTAMP_YET &&
                (nowMs - lastRenderedMs) >= RENDER_STALL_THRESHOLD_MS
        }

        fun applySurfaceFrameRateHint(surface: Surface?, fps: Float) {
            if (surface == null || !surfaceValidator(surface)) return
            // Skip low-fps live previews so 120 Hz LTPO panels stay responsive instead of clamping.
            val safeFps = if (fps.isFinite() && fps > 20f) fps.coerceIn(24f, 240f) else 0f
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

        fun ensureConfigured(config: FfiVideoConfig, surface: Surface, ignoreBackoff: Boolean = false): VideoCodecAdapter? {
            val now = clockMs()
            if (!ignoreBackoff && nextConfigAttemptMs != NO_TIMESTAMP_YET && now < nextConfigAttemptMs) {
                return null
            }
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
                codecConfig = config
                configFailureBackoffMs = 0L
                nextConfigAttemptMs = NO_TIMESTAMP_YET
                applySurfaceFrameRateHint(surface, config.fps.toFloat())
                Log.i(TAG, "MediaCodec configured: ${config.codec} ${config.width}x${config.height} @${config.fps}fps")
                created
            } catch (t: Throwable) {
                Log.e(TAG, "Failed to configure MediaCodec", t)
                releaseCodec()
                configFailureBackoffMs = if (configFailureBackoffMs == 0L) {
                    CONFIG_BACKOFF_INITIAL_MS
                } else {
                    (configFailureBackoffMs * 2L).coerceAtMost(CONFIG_BACKOFF_MAX_MS)
                }
                nextConfigAttemptMs = now + configFailureBackoffMs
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
            if (parkedOnDummy && now >= surfaceHandoffDeadlineMs.get()) {
                Log.w(TAG, "Surface handoff deadline expired with no target surface; releasing parked codec")
                releaseCodec()
                releaseDummySurface()
                awaitingIdrAfterReset = true
                return
            }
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

            val polled = if (parkedOnDummy) {
                val remaining = (surfaceHandoffDeadlineMs.get() - now).coerceAtLeast(1L)
                queue.poll(remaining, TimeUnit.MILLISECONDS)
            } else if (needOutputDrain) {
                val elapsed = (now - lastInputQueuedMs).coerceAtLeast(0L)
                val remaining = (outputDrainWindowMs - elapsed).coerceAtLeast(1L)
                val stepMs = when {
                    elapsed < 32L -> OUTPUT_RETRY_POLL_FAST_MS
                    elapsed < 120L -> OUTPUT_RETRY_POLL_MED_MS
                    else -> OUTPUT_RETRY_POLL_SLOW_MS
                }
                queue.poll(min(stepMs, remaining), TimeUnit.MILLISECONDS)
            } else if (needsWatchdog()) {
                if (watchdogStartMs == NO_TIMESTAMP_YET) {
                    watchdogStartMs = now
                }
                val targetDelay = effectiveWatchdogDelayMs(watchdogStage)
                val remaining = (targetDelay - (now - watchdogStartMs)).coerceAtLeast(1L)
                queue.poll(min(WATCHDOG_MAX_POLL_MS, remaining), TimeUnit.MILLISECONDS)
            } else if (sessionActive && unrenderedInputs > 0) {
                val pollMs = if (inputsSinceLastRender >= POST_FIRST_FRAME_WEDGE_MIN_INPUTS || !hasRenderedFrame) {
                    IDLE_STALL_POLL_MS
                } else {
                    IDLE_STATIC_POLL_MS
                }
                queue.poll(pollMs, TimeUnit.MILLISECONDS)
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
                        surfaceHandoffDeadlineMs.set(0L)
                        releaseCodec()
                        releaseDummySurface()
                        configFailureBackoffMs = 0L
                        nextConfigAttemptMs = NO_TIMESTAMP_YET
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

                    is DecodeItem.ReleaseSurface -> {
                        if (item.surface !== activeSurface) {
                            runCatching { item.surface.release() }
                        }
                    }

                    is DecodeItem.SurfaceChanged -> {
                        try {
                            val prevSurface = activeSurface
                            val nextSurface = item.surface
                            if (nextSurface == null) {
                                val liveCodec = codec
                                val canPark = liveCodec != null && clockMs() < surfaceHandoffDeadlineMs.get()
                                val dummy = if (canPark) getOrCreateDummySurface() else null
                                if (canPark && dummy != null && liveCodec.setOutputSurface(dummy)) {
                                    parkedOnDummy = true
                                    activeSurface = null
                                    hasRenderedFrame = false
                                    _firstFrameRendered.value = false
                                    _renderStalled.value = false
                                    awaitingIdrAfterReset = true
                                } else {
                                    activeSurface = null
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
                                }
                            } else {
                                surfaceHandoffDeadlineMs.set(0L)
                                val liveCodec = codec
                                if (liveCodec != null && (parkedOnDummy || prevSurface !== nextSurface)) {
                                    val targetCfg = activeConfig ?: currentConfig
                                    if (surfaceValidator(nextSurface) &&
                                        isCodecCompatible(liveCodec, codecConfig, targetCfg) &&
                                        liveCodec.setOutputSurface(nextSurface)
                                    ) {
                                        parkedOnDummy = false
                                        releaseDummySurface()
                                        activeSurface = nextSurface
                                        hasRenderedFrame = false
                                        _firstFrameRendered.value = false
                                        _renderStalled.value = false
                                        awaitingIdrAfterReset = true
                                        applySurfaceFrameRateHint(nextSurface, (targetCfg?.fps ?: 60u).toFloat())
                                        resetWatchdog()
                                    } else {
                                        parkedOnDummy = false
                                        releaseDummySurface()
                                        activeSurface = nextSurface
                                        hasRenderedFrame = false
                                        _firstFrameRendered.value = false
                                        _renderStalled.value = false
                                        resetWatchdog()
                                        val cfg = activeConfig ?: currentConfig
                                        if (cfg != null) {
                                            activeConfig = cfg
                                            ensureConfigured(cfg, nextSurface, ignoreBackoff = true)
                                        } else {
                                            releaseCodec()
                                            awaitingIdrAfterReset = true
                                        }
                                    }
                                } else if (liveCodec == null) {
                                    activeSurface = nextSurface
                                    hasRenderedFrame = false
                                    _firstFrameRendered.value = false
                                    _renderStalled.value = false
                                    resetWatchdog()
                                    val cfg = activeConfig ?: currentConfig
                                    if (cfg != null) {
                                        activeConfig = cfg
                                        ensureConfigured(cfg, nextSurface, ignoreBackoff = true)
                                    } else {
                                        releaseCodec()
                                        awaitingIdrAfterReset = true
                                    }
                                } else {
                                    activeSurface = nextSurface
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
                        val prevConfig = activeConfig
                        val sameConfig = sameVideoConfig(prevConfig, item.config)
                        activeConfig = item.config
                        updateCachedParameterSets(item.config)
                        val surf = activeSurface
                        val liveCodec = codec
                        if (surf == null) {
                            if (liveCodec != null && !isCodecCompatible(liveCodec, codecConfig, item.config)) {
                                releaseCodec()
                                releaseDummySurface()
                                awaitingIdrAfterReset = true
                            }
                        } else {
                            if (liveCodec == null) {
                                ensureConfigured(item.config, surf, ignoreBackoff = !sameConfig)
                            } else if (sameConfig) {
                                if (prevConfig?.fps != item.config.fps) {
                                    applySurfaceFrameRateHint(surf, item.config.fps.toFloat())
                                }
                            } else if (isCodecCompatible(liveCodec, codecConfig, item.config)) {
                                codecConfig = item.config
                                awaitingIdrAfterReset = true
                                applySurfaceFrameRateHint(surf, item.config.fps.toFloat())
                            } else {
                                ensureConfigured(item.config, surf, ignoreBackoff = true)
                            }
                        }
                    }

                    is DecodeItem.Frame, is DecodeItem.DirectFrame -> {
                        if (!tryClaimVideoItem(item)) continue
                        val directItem = item as? DecodeItem.DirectFrame
                        val frameIsIdr = directItem?.isIdr ?: (item as DecodeItem.Frame).frame.isIdr
                        val frameTimestampUs = directItem?.timestampUs ?: (item as DecodeItem.Frame).frame.timestampUs
                        val frameDataLen = directItem?.length ?: (item as DecodeItem.Frame).frame.data.size
                        try {
                            if (parkedOnDummy) {
                                if (clockMs() >= surfaceHandoffDeadlineMs.get()) {
                                    parkedOnDummy = false
                                    releaseCodec()
                                    awaitingIdrAfterReset = true
                                }
                                continue
                            }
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
                            if (awaitingIdrAfterReset && !frameIsIdr) {
                                requestIdrThrottled(FfiIdrReason.RECOVERY)
                                continue
                            }
                            var c = codec
                            if (c == null) {
                                c = ensureConfigured(cfg, surf) ?: continue
                            }
                            if (frameDataLen <= 0) {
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
                                        val writtenLen = if (directItem != null) {
                                            AnnexBParser.writeNormalizedFrame(
                                                frameBuf = directItem.buffer,
                                                frameLen = directItem.length,
                                                codec = cfg.codec,
                                                isIdr = directItem.isIdr,
                                                cachedSps = cachedSps,
                                                cachedPps = cachedPps,
                                                cachedVps = cachedVps,
                                                dst = inputBuf,
                                            )
                                        } else {
                                            AnnexBParser.writeNormalizedFrame(
                                                frameData = (item as DecodeItem.Frame).frame.data,
                                                codec = cfg.codec,
                                                isIdr = frameIsIdr,
                                                cachedSps = cachedSps,
                                                cachedPps = cachedPps,
                                                cachedVps = cachedVps,
                                                dst = inputBuf,
                                            )
                                        }
                                        if (writtenLen < 0) {
                                            c.queueInputBuffer(inIdx, 0, 0, 0L, 0)
                                            Log.w(
                                                TAG,
                                                "Dropping oversized frame ($frameDataLen bytes, isIdr=$frameIsIdr) exceeding MediaCodec input capacity (${inputBuf.capacity()})",
                                            )
                                            droppedOversized = true
                                            // Any oversized dropped frame (including mid-stream IDR)
                                            // breaks GOP reference integrity; always request recovery.
                                            if (c.supportsAdaptivePlayback) {
                                                releaseCodec()
                                            }
                                            awaitingIdrAfterReset = true
                                            requestIdrThrottled(
                                                if (frameIsIdr) FfiIdrReason.DECODE_ERROR else FfiIdrReason.RECOVERY,
                                            )
                                        } else if (writtenLen == 0) {
                                            c.queueInputBuffer(inIdx, 0, 0, 0L, 0)
                                            droppedOversized = true
                                        } else {
                                            val flags = if (frameIsIdr) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0
                                            val rawPtsUs = frameTimestampUs.toLong().coerceAtLeast(0L)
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
                                            if (frameIsIdr) {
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
                        } finally {
                            if (directItem != null) {
                                returnDirectBuffer(directItem.buffer)
                            }
                        }
                    }
                }
            }
        } finally {
            releaseCodec()
            releaseDummySurface()
            releasePendingLatchesInQueue()
            val lingering = ownedTextureSurface
            ownedTextureSurface = null
            runCatching { lingering?.release() }
        }
    }
}
