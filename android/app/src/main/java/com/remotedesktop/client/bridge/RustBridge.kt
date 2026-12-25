package com.remotedesktop.client.bridge

import android.content.SharedPreferences
import android.graphics.BitmapFactory
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Build
import android.util.Log
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.asImageBitmap
import com.remotedesktop.client.ui.RemoteDisplayInfo
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.channels.BufferOverflow
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asSharedFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import uniffi.core_client_ffi.DirectoryWatcherListener
import uniffi.core_client_ffi.FfiAudioConfig
import uniffi.core_client_ffi.FfiAudioFrame
import uniffi.core_client_ffi.FfiAuthRejectCode
import uniffi.core_client_ffi.FfiClientCapabilities
import uniffi.core_client_ffi.FfiCursorImage
import uniffi.core_client_ffi.FfiCursorState
import uniffi.core_client_ffi.FfiDirectPathKind
import uniffi.core_client_ffi.FfiDisplayConfig
import uniffi.core_client_ffi.FfiException
import uniffi.core_client_ffi.FfiFecMode
import uniffi.core_client_ffi.FfiGeoPolicyMode
import uniffi.core_client_ffi.FfiHostLockState
import uniffi.core_client_ffi.FfiHostPreview
import uniffi.core_client_ffi.FfiHostScreenState
import uniffi.core_client_ffi.FfiIdrReason
import uniffi.core_client_ffi.FfiMonitorList
import uniffi.core_client_ffi.FfiMouseButton
import uniffi.core_client_ffi.FfiOnlineHost
import uniffi.core_client_ffi.FfiPairedHost
import uniffi.core_client_ffi.FfiPairingBundle
import uniffi.core_client_ffi.FfiQualityConfig
import uniffi.core_client_ffi.FfiRelayConfig
import uniffi.core_client_ffi.FfiRelayGeoPolicyStatus
import uniffi.core_client_ffi.FfiSessionMode
import uniffi.core_client_ffi.FfiSessionModeConfig
import uniffi.core_client_ffi.FfiSessionState
import uniffi.core_client_ffi.FfiSessionStats
import uniffi.core_client_ffi.FfiSystemAction
import uniffi.core_client_ffi.FfiTouchPhase
import uniffi.core_client_ffi.FfiTouchPoint
import uniffi.core_client_ffi.FfiTransportMode
import uniffi.core_client_ffi.FfiVideoCodec
import uniffi.core_client_ffi.FfiVideoConfig
import uniffi.core_client_ffi.FfiVideoFrame
import uniffi.core_client_ffi.SessionController
import uniffi.core_client_ffi.SessionControllerInterface
import uniffi.core_client_ffi.SessionListener
import uniffi.core_client_ffi.parsePairingBundle as ffiParsePairingBundle
import uniffi.core_client_ffi.parseRelayConfig as ffiParseRelayConfig
import uniffi.core_client_ffi.parseTransportMode as ffiParseTransportMode
import java.io.File
import java.net.URI
import java.util.EnumMap
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.Executor
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong
import java.util.concurrent.atomic.AtomicReference

fun interface SessionControllerFactory {
    fun create(storageDir: String, listener: SessionListener): SessionControllerInterface
}

interface UriParser {
    @Throws(FfiException::class)
    fun parseRelayConfig(uri: String): FfiRelayConfig

    @Throws(FfiException::class)
    fun parsePairingBundle(uri: String): FfiPairingBundle

    @Throws(FfiException::class)
    fun parseTransportMode(raw: Int): FfiTransportMode
}

object DefaultUriParser : UriParser {
    override fun parseRelayConfig(uri: String): FfiRelayConfig = ffiParseRelayConfig(uri)
    override fun parsePairingBundle(uri: String): FfiPairingBundle = ffiParsePairingBundle(uri)
    override fun parseTransportMode(raw: Int): FfiTransportMode = ffiParseTransportMode(raw)
}

interface VideoEventSink {
    fun onVideoConfig(config: FfiVideoConfig)
    fun onVideoFrame(frame: FfiVideoFrame)
    /** Synchronous session-state notification invoked directly on the listener callback (immune to StateFlow conflation). */
    fun onSessionStateTransition(state: FfiSessionState) {}
    /** Synchronous telemetry notification invoked on the listener thread so decoder cooldowns see fresh RTT immediately. */
    fun onStatsUpdated(stats: FfiSessionStats) {}
}

interface CursorEventSink {
    fun onCursorState(state: FfiCursorState)
    fun onCursorImage(image: FfiCursorImage)
}

interface AudioEventSink {
    fun onAudioConfig(config: FfiAudioConfig)
    fun onAudioFrame(frame: FfiAudioFrame)
}

data class ClipboardEvent(
    val seqHash: ULong,
    val text: String,
)

data class DeepLinkPreview(
    val kind: String,
    val title: String,
    val summary: String,
)

data class HostLockEvent(
    val seq: Long = 0L,
    val state: FfiHostLockState = FfiHostLockState(
        locked = false,
        serviceReady = false,
        statusHint = null,
        uipiBlockedSeq = 0u,
    ),
)

data class RelayGeoPolicyUiState(
    val loading: Boolean = false,
    val supported: Boolean = true,
    val status: FfiRelayGeoPolicyStatus? = null,
    val error: String? = null,
)

data class MonitorPreviewTile(
    val monitorIndex: Int,
    val isPrimary: Boolean,
    val width: Int,
    val height: Int,
    val bitmap: ImageBitmap,
)

internal data class RawMonitorPreviewEntry(
    val monitorIndex: Int,
    val isPrimary: Boolean,
    val width: Int,
    val height: Int,
    val jpegBytes: ByteArray,
)

internal fun describeBridgeError(t: Throwable, fallback: String): String {
    val raw = t.message?.trim().orEmpty()
    if (raw.isNotEmpty()) return raw
    return when (t) {
        is FfiException.ReplacedByNewSession -> "当前会话已被新连接替换，请重试"
        is FfiException.NotConnected -> "连接已断开，请重试"
        else -> fallback
    }
}

internal const val MAX_PREVIEW_PAYLOAD_BYTES = 262_144

internal fun parseHostPreviewContainer(
    bytes: ByteArray,
    fallbackWidth: Int = 0,
    fallbackHeight: Int = 0,
): List<RawMonitorPreviewEntry> {
    if (bytes.size >= 6 &&
        bytes[0] == 'R'.code.toByte() &&
        bytes[1] == 'D'.code.toByte() &&
        bytes[2] == 'M'.code.toByte() &&
        bytes[3] == 'P'.code.toByte() &&
        bytes[4] == 1.toByte()
    ) {
        val count = bytes[5].toInt() and 0xFF
        if (count !in 1..4) return emptyList()
        var cursor = 6
        val entries = ArrayList<RawMonitorPreviewEntry>(count)
        repeat(count) {
            if (cursor + 11 > bytes.size) return emptyList()
            val monIdx = bytes[cursor].toInt() and 0xFF
            val isPrimary = bytes[cursor + 1] != 0.toByte()
            val origW = ((bytes[cursor + 2].toInt() and 0xFF) shl 8) or (bytes[cursor + 3].toInt() and 0xFF)
            val origH = ((bytes[cursor + 4].toInt() and 0xFF) shl 8) or (bytes[cursor + 5].toInt() and 0xFF)
            val jpegLen = ((bytes[cursor + 7].toInt() and 0xFF) shl 24) or
                ((bytes[cursor + 8].toInt() and 0xFF) shl 16) or
                ((bytes[cursor + 9].toInt() and 0xFF) shl 8) or
                (bytes[cursor + 10].toInt() and 0xFF)
            cursor += 11
            if (jpegLen !in 2..MAX_PREVIEW_PAYLOAD_BYTES || cursor + jpegLen > bytes.size) return emptyList()
            val slice = bytes.copyOfRange(cursor, cursor + jpegLen)
            cursor += jpegLen
            entries.add(
                RawMonitorPreviewEntry(
                    monitorIndex = monIdx,
                    isPrimary = isPrimary,
                    width = origW,
                    height = origH,
                    jpegBytes = slice,
                )
            )
        }
        return if (cursor == bytes.size) entries else emptyList()
    }
    return if (bytes.size >= 2) {
        listOf(
            RawMonitorPreviewEntry(
                monitorIndex = 0,
                isPrimary = true,
                width = fallbackWidth,
                height = fallbackHeight,
                jpegBytes = bytes,
            )
        )
    } else {
        emptyList()
    }
}

data class HostPreviewUiState(
    val roomId: String,
    val screenState: FfiHostScreenState = FfiHostScreenState.UNKNOWN,
    val locked: Boolean = false,
    val width: Int = 0,
    val height: Int = 0,
    val capturedAtMs: Long = 0L,
    val bitmap: ImageBitmap? = null,
    val isCachedFallback: Boolean = false,
    val monitorPreviews: List<MonitorPreviewTile> = emptyList(),
)

/**
 * Single bridge between Android UI/Media/Input components and the Rust core (`uniffi.core_client_ffi`).
 *
 * Enforces R1 single-core rules:
 * - Zero custom protocol framing, crypto, or URI parsing in Kotlin.
 * - All blocking FFI calls are dispatched off the Android Main/UI thread onto [ioDispatcher].
 * - All [SessionListener] callbacks are guarded with try/catch so exceptions never unwind into `rp-ffi-cb`.
 */
class RustBridge internal constructor(
    private val controllerFactory: SessionControllerFactory,
    private val uriParser: UriParser,
    private val ioDispatcher: CoroutineDispatcher,
    private val cleanupExecutor: Executor,
    private val prefs: SharedPreferences? = null,
) : AutoCloseable {

    constructor(
        controllerFactory: SessionControllerFactory = SessionControllerFactory { dir, listener ->
            SessionController(dir, listener)
        },
        uriParser: UriParser = DefaultUriParser,
        ioDispatcher: CoroutineDispatcher = Dispatchers.IO,
        prefs: SharedPreferences? = null,
    ) : this(
        controllerFactory = controllerFactory,
        uriParser = uriParser,
        ioDispatcher = ioDispatcher,
        cleanupExecutor = defaultCleanupExecutor(ioDispatcher),
        prefs = prefs,
    )

    companion object {
        private const val TAG = "RustBridge"
        private const val KEY_P2P_ENABLED = "p2p_enabled"
        private const val KEY_FEC_MODE = "fec_mode"
        private const val KEY_RELAY_PROTOCOL_MODE = "relay_protocol_mode"
        private const val NETWORK_CHANGED_DEBOUNCE_MS = 400L
        private const val DROPPABLE_INPUT_QUEUE_CAPACITY = 64
        private const val DEEP_LINK_MAX_ATTEMPTS = 3
        private const val DEEP_LINK_RETRY_DELAY_MS = 400L
        private const val PREVIEW_FAILURE_BACKOFF_MS = 30_000L
        private const val MAX_PREVIEW_CACHE_ENTRIES = 32

        private fun isActiveSessionState(state: FfiSessionState): Boolean = when (state) {
            is FfiSessionState.Connecting,
            is FfiSessionState.WaitingForPeer,
            is FfiSessionState.Authenticating,
            is FfiSessionState.Pairing,
            is FfiSessionState.Connected,
            is FfiSessionState.Reconnecting -> true
            else -> false
        }

        internal fun isSupersededConnectError(t: Throwable): Boolean =
            t.message?.contains("connect superseded", ignoreCase = true) == true

        private fun isUnsupportedGeoPolicyError(t: Throwable): Boolean {
            val msg = t.message?.lowercase().orEmpty()
            return msg.contains("unknown action") ||
                msg.contains("unsupported") ||
                msg.contains("missing configured field") ||
                msg.contains("unimplemented")
        }

        private fun formatGeoPolicyEffectiveLabel(mode: FfiGeoPolicyMode): String = when (mode) {
            FfiGeoPolicyMode.AUTO -> "智能默认"
            FfiGeoPolicyMode.BLOCK_CN -> "拦截中国大陆 IP"
            FfiGeoPolicyMode.BLOCK_NON_CN -> "拦截海外 IP"
            FfiGeoPolicyMode.ALLOW_ALL -> "全部放行"
        }

        private fun sanitizeEndpointForPreview(wssUrl: String): String {
            val trimmed = wssUrl.trim()
            if (trimmed.isEmpty()) return "未知中继地址"
            return runCatching {
                val parsed = URI(trimmed)
                val host = parsed.host
                if (!host.isNullOrBlank()) {
                    val scheme = parsed.scheme?.takeIf { it.isNotBlank() }?.let { "$it://" } ?: ""
                    val port = if (parsed.port > 0) ":${parsed.port}" else ""
                    "$scheme$host$port"
                } else {
                    trimmed.substringBefore('?').substringBefore('#')
                }
            }.getOrElse {
                trimmed.substringBefore('?').substringBefore('#')
            }
        }

        private fun emptySessionStats(): FfiSessionStats = FfiSessionStats(
            ewmaRttMs = 0.0,
            lastRttMs = 0u,
            minRttMs = 0u,
            activeTransport = null,
            directPath = FfiDirectPathKind.NONE,
            directControlActive = false,
            rxBitrateKbps = 0u,
            rxFps = 0.0,
            rxVideoFrames = 0u,
            rxBytes = 0u,
            txBytes = 0u,
            reconnectCount = 0u,
        )

        private val sharedCleanupExecutor: ExecutorService = Executors.newSingleThreadExecutor { r ->
            Thread(r, "RustBridge-Cleanup").apply { isDaemon = true }
        }

        private fun defaultCleanupExecutor(ioDispatcher: CoroutineDispatcher): Executor =
            if (ioDispatcher === Dispatchers.IO) {
                sharedCleanupExecutor
            } else {
                Executor { task -> CoroutineScope(ioDispatcher).launch { task.run() } }
            }
    }

    private val scope = CoroutineScope(SupervisorJob() + ioDispatcher)
    private val lifecycleMutex = Mutex()
    private val controllerLifecycleLock = Any()
    private val sessionOpMutex = Mutex()
    private val deepLinkMutex = Mutex()
    private val sessionOpGen = AtomicLong(0L)

    private class SupersededDeepLinkException : Exception("connect superseded")

    private val controllerRef = AtomicReference<SessionControllerInterface?>(null)
    private val controller: SessionControllerInterface?
        get() = controllerRef.get()

    private val closed = AtomicBoolean(false)

    @Volatile
    private var videoSink: VideoEventSink? = null

    @Volatile
    private var cursorSink: CursorEventSink? = null

    @Volatile
    private var audioSink: AudioEventSink? = null

    private val directVideoPullEnabled = AtomicBoolean(false)
    private val _directVideoQueueHandle = MutableStateFlow(0L)
    val directVideoQueueHandle: StateFlow<Long> = _directVideoQueueHandle.asStateFlow()
    @Volatile
    private var directPullDetachHook: (() -> Unit)? = null

    /** Registers a synchronous detach hook invoked before disabling or closing the native queue. */
    fun setDirectPullDetachHook(hook: (() -> Unit)?) {
        directPullDetachHook = hook
    }

    private data class SequencedTask(
        val seq: Long,
        val action: () -> Unit,
    )

    private data class PendingClickUp(
        val id: Long,
        val job: Job,
    )

    // Dual-lane input scheduler: high-rate moves can drop oldest from `droppableInputQueue`,
    // while button DOWN/UP, key events, unicode, and touch DOWN/UP/CANCEL sit in unbounded
    // `reliableInputQueue` and are NEVER evicted. Sequence tags preserve relative order.
    private val inputQueueLock = Any()
    private val sessionTaskEpoch = AtomicLong(0L)
    private var nextInputSeq = 0L
    private var nextClickId = 0L
    private val pendingClickUps = EnumMap<FfiMouseButton, PendingClickUp>(FfiMouseButton::class.java)
    private val reliableInputQueue = ArrayDeque<SequencedTask>()
    private val droppableInputQueue = ArrayDeque<SequencedTask>(DROPPABLE_INPUT_QUEUE_CAPACITY)
    private val inputWakeChannel = Channel<Unit>(capacity = Channel.CONFLATED)

    // Dedicated urgent control lane: `requestIdr`, `DisplayConfig`, `QualityConfig`, and monitor
    // switching NEVER stall behind click holds, move bursts, or large clipboard payloads.
    private val urgentControlChannel = Channel<() -> Unit>(capacity = Channel.UNLIMITED)

    private val clipboardChannel = Channel<() -> Unit>(
        capacity = 8,
        onBufferOverflow = BufferOverflow.DROP_OLDEST,
    )

    private val ackChannel = Channel<() -> Unit>(capacity = Channel.CONFLATED)

    private val videoSinkLock = Any()
    private val audioSinkLock = Any()
    private val directPullLock = Any()
    private val rttWindow = ArrayDeque<Long>(20)
    private var baselineRttMs: Long = 0L

    private val _excessRttMs = MutableStateFlow(0L)
    val excessRttMs: StateFlow<Long> = _excessRttMs.asStateFlow()

    private val _sessionState = MutableStateFlow<FfiSessionState>(FfiSessionState.Disconnected)
    val sessionState: StateFlow<FfiSessionState> = _sessionState.asStateFlow()

    private val _stats = MutableStateFlow(emptySessionStats())
    val stats: StateFlow<FfiSessionStats> = _stats.asStateFlow()

    private val _pairedHosts = MutableStateFlow<List<FfiPairedHost>>(emptyList())
    val pairedHosts: StateFlow<List<FfiPairedHost>> = _pairedHosts.asStateFlow()

    private val _deviceId = MutableStateFlow("")
    val deviceId: StateFlow<String> = _deviceId.asStateFlow()

    private val _transportMode = MutableStateFlow(
        when (prefs?.getString(KEY_RELAY_PROTOCOL_MODE, "auto")?.lowercase()) {
            "udp" -> FfiTransportMode.NOISE_UDP
            else -> FfiTransportMode.AUTO
        },
    )
    val transportMode: StateFlow<FfiTransportMode> = _transportMode.asStateFlow()

    private val _p2pEnabled = MutableStateFlow(prefs?.getBoolean(KEY_P2P_ENABLED, true) ?: true)
    val p2pEnabled: StateFlow<Boolean> = _p2pEnabled.asStateFlow()

    private val _fecMode = MutableStateFlow(
        when (prefs?.getString(KEY_FEC_MODE, "auto")?.lowercase()) {
            "always" -> FfiFecMode.ALWAYS
            "off" -> FfiFecMode.OFF
            else -> FfiFecMode.AUTO
        },
    )
    val fecMode: StateFlow<FfiFecMode> = _fecMode.asStateFlow()

    private val _relayGeoPolicy = MutableStateFlow(RelayGeoPolicyUiState())
    val relayGeoPolicy: StateFlow<RelayGeoPolicyUiState> = _relayGeoPolicy.asStateFlow()

    private val _silentActionInProgress = MutableStateFlow(false)
    val silentActionInProgress: StateFlow<Boolean> = _silentActionInProgress.asStateFlow()

    private val _isPreviewSession = MutableStateFlow(false)
    val isPreviewSession: StateFlow<Boolean> = _isPreviewSession.asStateFlow()

    private val _previewRoomId = MutableStateFlow<String?>(null)
    val previewRoomId: StateFlow<String?> = _previewRoomId.asStateFlow()

    private val _videoDualAtlas = MutableStateFlow(false)
    val videoDualAtlas: StateFlow<Boolean> = _videoDualAtlas.asStateFlow()

    @Volatile
    private var activePreviewQuality: String? = null

    @Volatile
    private var activePreviewDualAtlas: Boolean? = null

    private fun clearPreviewSessionState() {
        _isPreviewSession.value = false
        _previewRoomId.value = null
        _videoDualAtlas.value = false
        activePreviewQuality = null
        activePreviewDualAtlas = null
    }

    private val previewBackoffUntilMs = ConcurrentHashMap<String, Long>()

    private val networkChangedLock = Any()
    private var networkChangedJob: Job? = null
    private val geoPolicyGen = AtomicLong(0L)
    private val desiredPreviewQuality = AtomicReference("hd")

    private val _videoConfig = MutableStateFlow<FfiVideoConfig?>(null)
    val videoConfig: StateFlow<FfiVideoConfig?> = _videoConfig.asStateFlow()

    private val _transitionSnapshot = MutableStateFlow<ImageBitmap?>(null)
    val transitionSnapshot: StateFlow<ImageBitmap?> = _transitionSnapshot.asStateFlow()

    private val previewCacheLock = Any()

    fun clearTransitionSnapshot() {
        _transitionSnapshot.value = null
    }

    fun setTransitionSnapshot(snapshot: ImageBitmap?) {
        _transitionSnapshot.value = snapshot
    }

    private fun sameVideoConfig(a: FfiVideoConfig?, b: FfiVideoConfig?): Boolean {
        if (a === b) return true
        if (a == null || b == null) return false
        return a.codec == b.codec &&
            a.width == b.width &&
            a.height == b.height &&
            a.fps == b.fps &&
            a.extradata.contentEquals(b.extradata)
    }

    private val _audioConfig = MutableStateFlow<FfiAudioConfig?>(null)
    val audioConfig: StateFlow<FfiAudioConfig?> = _audioConfig.asStateFlow()

    private val _importedRelayConfig = MutableStateFlow<FfiRelayConfig?>(null)
    val importedRelayConfig: StateFlow<FfiRelayConfig?> = _importedRelayConfig.asStateFlow()

    private val _savedRelayUri = MutableStateFlow<String?>(null)
    val savedRelayUri: StateFlow<String?> = _savedRelayUri.asStateFlow()

    private val _savedRelayAddr = MutableStateFlow<String?>(null)
    val savedRelayAddr: StateFlow<String?> = _savedRelayAddr.asStateFlow()

    private val _savedRelayKeyUri = MutableStateFlow<String?>(null)
    val savedRelayKeyUri: StateFlow<String?> = _savedRelayKeyUri.asStateFlow()

    private val _onlineHosts = MutableStateFlow<List<FfiOnlineHost>>(emptyList())
    val onlineHosts: StateFlow<List<FfiOnlineHost>> = _onlineHosts.asStateFlow()

    private val _hostPreviews = MutableStateFlow<Map<String, HostPreviewUiState>>(emptyMap())
    val hostPreviews: StateFlow<Map<String, HostPreviewUiState>> = _hostPreviews.asStateFlow()

    private val directoryWatchLock = Any()
    private val directoryWatchMutex = Mutex()
    private val directoryWatchGen = AtomicLong(0L)
    private var directoryWatchJob: Job? = null
    private var activeWatchRelayConfig: FfiRelayConfig? = null
    private val pendingPreviews = ConcurrentHashMap<String, FfiHostPreview>()
    private val previewDecodeActive = ConcurrentHashMap.newKeySet<String>()
    private var previewCacheDir: File? = null
    private val previewCacheLoaded = AtomicBoolean(false)

    private val _isDiscoveringHosts = MutableStateFlow(false)
    val isDiscoveringHosts: StateFlow<Boolean> = _isDiscoveringHosts.asStateFlow()

    private val _activeHostName = MutableStateFlow<String?>(null)
    val activeHostName: StateFlow<String?> = _activeHostName.asStateFlow()

    // Aligned 1:1 with locked UniFFI multi-monitor contract (`FfiMonitorInfo` / `FfiMonitorList` /
    // `onMonitorList` / `monitorList()` / `requestMonitorList()` / `switchMonitor(UInt)`).
    private val _monitors = MutableStateFlow<List<RemoteDisplayInfo>>(emptyList())
    val monitors: StateFlow<List<RemoteDisplayInfo>> = _monitors.asStateFlow()

    private val _knownHostMonitors = MutableStateFlow<Map<String, List<Pair<Int, Int>>>>(emptyMap())
    val knownHostMonitors: StateFlow<Map<String, List<Pair<Int, Int>>>> = _knownHostMonitors.asStateFlow()

    private fun recordKnownHostMonitors(roomId: String, sizes: List<Pair<Int, Int>>) {
        val valid = sizes.filter { (w, h) -> w > 0 && h > 0 }
        if (roomId.isBlank() || valid.isEmpty()) return
        _knownHostMonitors.update { current ->
            if (current[roomId] == valid) current else current + (roomId to valid)
        }
    }

    private val _activeMonitorIndex = MutableStateFlow(0)
    val activeMonitorIndex: StateFlow<Int> = _activeMonitorIndex.asStateFlow()
    private val pendingConnectMonitorIndex = AtomicReference<Int?>(null)

    private val hostLockLock = Any()
    private val hostLockEventSeq = AtomicLong(0L)
    private val _hostLockState = MutableStateFlow(
        FfiHostLockState(
            locked = false,
            serviceReady = false,
            statusHint = null,
            uipiBlockedSeq = 0u,
        )
    )
    val hostLockState: StateFlow<FfiHostLockState> = _hostLockState.asStateFlow()

    private val _hostLockEvent = MutableStateFlow(HostLockEvent())
    val hostLockEvent: StateFlow<HostLockEvent> = _hostLockEvent.asStateFlow()

    private fun emitHostLockState(state: FfiHostLockState) {
        if (state.locked) {
            pendingConnectMonitorIndex.set(null)
        }
        synchronized(hostLockLock) {
            _hostLockState.value = state
            _hostLockEvent.value = HostLockEvent(
                seq = hostLockEventSeq.incrementAndGet(),
                state = state,
            )
        }
    }

    private fun emitHostLockStatusHint(hint: String) {
        synchronized(hostLockLock) {
            val nextState = _hostLockState.value.copy(statusHint = hint)
            _hostLockState.value = nextState
            _hostLockEvent.value = HostLockEvent(
                seq = hostLockEventSeq.incrementAndGet(),
                state = nextState,
            )
        }
    }

    @Volatile
    private var lastAutoEnrollHost: FfiOnlineHost? = null

    @Volatile
    private var autoReEnrollAttemptedForRoom: String? = null

    private val _statusMessage = MutableStateFlow<String?>(null)
    val statusMessage: StateFlow<String?> = _statusMessage.asStateFlow()

    private val _lastError = MutableStateFlow<String?>(null)
    val lastError: StateFlow<String?> = _lastError.asStateFlow()

    private val _activeRoomId = MutableStateFlow<String?>(null)
    val activeRoomId: StateFlow<String?> = _activeRoomId.asStateFlow()

    private val _inboundClipboard = MutableSharedFlow<ClipboardEvent>(
        extraBufferCapacity = 16,
        onBufferOverflow = BufferOverflow.DROP_OLDEST,
    )
    val inboundClipboard: SharedFlow<ClipboardEvent> = _inboundClipboard.asSharedFlow()

    private var pendingDeepLinkUri: String? = null
    private var pendingDeepLinkDeviceName: String? = null
    private var pendingDeepLinkSessionGen: Long = 0L
    private var defaultDeviceName: String = "Android-${Build.MODEL ?: "Client"}"

    val listener: SessionListener = object : SessionListener {
        override fun onStateChanged(state: FfiSessionState) {
            safeCallback("onStateChanged") {
                val shouldClearMediaState = state is FfiSessionState.Disconnected ||
                    state is FfiSessionState.Failed ||
                    state is FfiSessionState.Replaced ||
                    state is FfiSessionState.AuthRejected ||
                    state is FfiSessionState.Reconnecting
                val sinkToNotify = synchronized(videoSinkLock) {
                    if (shouldClearMediaState) {
                        _videoConfig.value = null
                        synchronized(audioSinkLock) {
                            _audioConfig.value = null
                        }
                        _monitors.value = emptyList()
                        _activeMonitorIndex.value = 0
                        emitHostLockState(
                            FfiHostLockState(
                                locked = false,
                                serviceReady = false,
                                statusHint = null,
                                uipiBlockedSeq = 0u,
                            )
                        )
                        _stats.value = emptySessionStats()
                        rttWindow.clear()
                        baselineRttMs = 0L
                        _excessRttMs.value = 0L
                        cancelPendingClickUps()
                        clearQueuedInputsAndUrgentControls()
                    }
                    _sessionState.value = state
                    videoSink
                }
                sinkToNotify?.onSessionStateTransition(state)
                val wasPreview = _isPreviewSession.value
                if (wasPreview && (
                        state is FfiSessionState.Disconnected ||
                            state is FfiSessionState.Failed ||
                            state is FfiSessionState.Replaced ||
                            state is FfiSessionState.AuthRejected
                        )
                ) {
                    val prevRoom = _previewRoomId.value
                    clearPreviewSessionState()
                    if ((state is FfiSessionState.Failed || state is FfiSessionState.AuthRejected) &&
                        !prevRoom.isNullOrBlank()
                    ) {
                        previewBackoffUntilMs[prevRoom] = System.currentTimeMillis() + PREVIEW_FAILURE_BACKOFF_MS
                    }
                    return@safeCallback
                }
                if (state is FfiSessionState.Failed) {
                    if (!state.reason.contains("connect superseded", ignoreCase = true)) {
                        _lastError.value = state.reason
                    }
                } else if (state is FfiSessionState.AuthRejected) {
                    val capturedGen = sessionOpGen.get()
                    val hostToRetry = lastAutoEnrollHost
                    val activeRoom = _activeRoomId.value
                    if (state.code == FfiAuthRejectCode.UNKNOWN_DEVICE &&
                        hostToRetry != null &&
                        activeRoom != null &&
                        hostToRetry.roomId == activeRoom &&
                        autoReEnrollAttemptedForRoom != hostToRetry.roomId
                    ) {
                        autoReEnrollAttemptedForRoom = hostToRetry.roomId
                        retryAutoEnrollIfCurrentGen(hostToRetry, capturedGen)
                    } else {
                        _lastError.value = when (state.code) {
                            FfiAuthRejectCode.DEVICE_REVOKED -> "该设备已被主机拉黑，请在电脑端解除拉黑后再试"
                            else -> "认证被拒绝 (${state.code}): ${state.reason}"
                        }
                    }
                } else if (state is FfiSessionState.Connected) {
                    if (!wasPreview) {
                        autoReEnrollAttemptedForRoom = null
                        _lastError.value = null
                    }
                }
            }
        }

        override fun onVideoConfig(config: FfiVideoConfig) {
            safeCallback("onVideoConfig") {
                synchronized(videoSinkLock) {
                    _videoDualAtlas.value = runCatching { controller?.isVideoDualAtlas() == true }.getOrDefault(false)
                    if (!sameVideoConfig(_videoConfig.value, config)) {
                        _videoConfig.value = config
                    }
                    videoSink?.onVideoConfig(config)
                }
            }
        }

        override fun onVideoFrame(frame: FfiVideoFrame) {
            safeCallback("onVideoFrame") {
                videoSink?.onVideoFrame(frame)
            }
        }

        override fun onAudioConfig(config: FfiAudioConfig) {
            safeCallback("onAudioConfig") {
                val sink = synchronized(audioSinkLock) {
                    _audioConfig.value = config
                    if (!_isPreviewSession.value) audioSink else null
                }
                sink?.onAudioConfig(config)
            }
        }

        override fun onAudioFrame(frame: FfiAudioFrame) {
            safeCallback("onAudioFrame") {
                if (!_isPreviewSession.value) {
                    audioSink?.onAudioFrame(frame)
                }
            }
        }

        override fun onCursorState(state: FfiCursorState) {
            safeCallback("onCursorState") {
                cursorSink?.onCursorState(state)
            }
        }

        override fun onCursorImage(image: FfiCursorImage) {
            safeCallback("onCursorImage") {
                cursorSink?.onCursorImage(image)
            }
        }

        override fun onClipboard(seqHash: ULong, text: String) {
            safeCallback("onClipboard") {
                _inboundClipboard.tryEmit(ClipboardEvent(seqHash = seqHash, text = text))
            }
        }

        override fun onMonitorList(list: FfiMonitorList) {
            safeCallback("onMonitorList") {
                val mapped = list.monitors.map { m ->
                    RemoteDisplayInfo(
                        index = m.index.toInt(),
                        name = m.name,
                        left = m.left,
                        top = m.top,
                        width = m.width.toInt(),
                        height = m.height.toInt(),
                        isPrimary = m.isPrimary,
                    )
                }
                updateMonitorList(mapped, list.activeIndex.toInt())
                val activeRoom = _activeRoomId.value
                if (!activeRoom.isNullOrBlank() && !_hostLockState.value.locked && mapped.isNotEmpty()) {
                    recordKnownHostMonitors(activeRoom, mapped.map { it.width to it.height })
                }
                val wanted = pendingConnectMonitorIndex.getAndSet(null)
                if (wanted != null &&
                    !_hostLockState.value.locked &&
                    wanted != list.activeIndex.toInt() &&
                    mapped.any { it.index == wanted }
                ) {
                    switchMonitor(wanted)
                }
            }
        }

        override fun onHostLockState(state: FfiHostLockState) {
            safeCallback("onHostLockState") {
                emitHostLockState(state)
                if (_isPreviewSession.value && state.locked) {
                    _videoDualAtlas.value = false
                }
                val roomId = _previewRoomId.value ?: _activeRoomId.value
                if (!roomId.isNullOrBlank()) {
                    patchOnlineHostLockState(roomId, state.locked)
                }
            }
        }

        override fun onStats(stats: FfiSessionStats) {
            safeCallback("onStats") {
                val sampleMs = stats.lastRttMs.toLong().takeIf { it > 0L }
                    ?: stats.ewmaRttMs.toLong().takeIf { it > 0L }
                    ?: 0L
                val sink = synchronized(videoSinkLock) {
                    if (sampleMs > 0L) {
                        if (rttWindow.size >= 20) rttWindow.removeFirst()
                        rttWindow.addLast(sampleMs)
                        var minSample = sampleMs
                        for (i in 0 until rttWindow.size) {
                            val v = rttWindow[i]
                            if (v < minSample) minSample = v
                        }
                        baselineRttMs = when {
                            baselineRttMs == 0L || minSample < baselineRttMs -> minSample
                            minSample > baselineRttMs && rttWindow.size >= 10 -> {
                                val mid = rttWindow.size / 2
                                var olderSum = 0L
                                for (i in 0 until mid) {
                                    olderSum += rttWindow[i]
                                }
                                var recentSum = 0L
                                for (i in mid until rttWindow.size) {
                                    recentSum += rttWindow[i]
                                }
                                val olderAvg = olderSum / mid
                                val recentAvg = recentSum / (rttWindow.size - mid)
                                if (recentAvg <= olderAvg + 10L) {
                                    baselineRttMs + ((minSample - baselineRttMs) / 2L).coerceIn(1L, 50L)
                                } else {
                                    baselineRttMs
                                }
                            }
                            else -> baselineRttMs
                        }
                        _excessRttMs.value = (sampleMs - baselineRttMs).coerceAtLeast(0L)
                    }
                    videoSink
                }
                _stats.value = stats
                sink?.onStatsUpdated(stats)
            }
        }

        override fun onError(error: FfiException) {
            safeCallback("onError") {
                if (_isPreviewSession.value) {
                    _previewRoomId.value?.let { room ->
                        previewBackoffUntilMs[room] = System.currentTimeMillis() + PREVIEW_FAILURE_BACKOFF_MS
                    }
                    Log.d(TAG, "Suppressed preview session error: ${error.message}")
                    return@safeCallback
                }
                _lastError.value = error.message ?: error::class.simpleName
            }
        }
    }

    init {
        scope.launch {
            for (task in urgentControlChannel) {
                if (closed.get()) break
                try {
                    task()
                } catch (t: Throwable) {
                    if (t !is FfiException.NotConnected) {
                        Log.w(TAG, "Urgent control dispatch error: ${t.message}")
                    }
                }
            }
        }
        scope.launch {
            @Suppress("UNUSED_VARIABLE")
            for (signal in inputWakeChannel) {
                while (!closed.get()) {
                    val next = pollNextInputTask() ?: break
                    try {
                        next.action()
                    } catch (t: Throwable) {
                        if (t !is FfiException.NotConnected) {
                            Log.w(TAG, "Input dispatch error: ${t.message}")
                        }
                    }
                }
            }
        }
        scope.launch {
            for (task in clipboardChannel) {
                if (closed.get()) break
                try {
                    task()
                } catch (t: Throwable) {
                    if (t !is FfiException.NotConnected) {
                        Log.w(TAG, "Clipboard dispatch error: ${t.message}")
                    }
                }
            }
        }
        scope.launch {
            for (task in ackChannel) {
                if (closed.get()) break
                try {
                    task()
                } catch (t: Throwable) {
                    if (t !is FfiException.NotConnected) {
                        Log.d(TAG, "MediaAck dispatch error: ${t.message}")
                    }
                }
            }
        }
    }

    private fun clearQueuedInputsAndUrgentControls() {
        sessionTaskEpoch.incrementAndGet()
        synchronized(inputQueueLock) {
            reliableInputQueue.clear()
            droppableInputQueue.clear()
        }
    }

    private fun enqueueSessionUrgentControl(action: () -> Unit) {
        if (closed.get()) return
        val epoch = sessionTaskEpoch.get()
        urgentControlChannel.trySend {
            if (sessionTaskEpoch.get() == epoch) {
                action()
            }
        }
    }

    private fun enqueueReliableInput(action: () -> Unit) {
        if (closed.get()) return
        val epoch = sessionTaskEpoch.get()
        synchronized(inputQueueLock) {
            reliableInputQueue.addLast(
                SequencedTask(nextInputSeq++) {
                    if (sessionTaskEpoch.get() == epoch) action()
                },
            )
        }
        inputWakeChannel.trySend(Unit)
    }

    private fun enqueueDroppableInput(action: () -> Unit) {
        if (closed.get()) return
        val epoch = sessionTaskEpoch.get()
        synchronized(inputQueueLock) {
            while (droppableInputQueue.size >= DROPPABLE_INPUT_QUEUE_CAPACITY) {
                droppableInputQueue.removeFirst()
            }
            droppableInputQueue.addLast(
                SequencedTask(nextInputSeq++) {
                    if (sessionTaskEpoch.get() == epoch) action()
                },
            )
        }
        inputWakeChannel.trySend(Unit)
    }

    private fun pollNextInputTask(): SequencedTask? = synchronized(inputQueueLock) {
        val rel = reliableInputQueue.firstOrNull()
        val drop = droppableInputQueue.firstOrNull()
        when {
            rel == null && drop == null -> null
            drop == null -> reliableInputQueue.removeFirst()
            rel == null -> droppableInputQueue.removeFirst()
            rel.seq <= drop.seq -> reliableInputQueue.removeFirst()
            else -> droppableInputQueue.removeFirst()
        }
    }

    fun attachVideoSink(sink: VideoEventSink?) {
        synchronized(videoSinkLock) {
            videoSink = sink
            val cfg = _videoConfig.value
            if (sink != null && cfg != null) {
                safeCallback("attachVideoSink") {
                    sink.onVideoConfig(cfg)
                }
            }
        }
    }

    fun attachCursorSink(sink: CursorEventSink?) {
        cursorSink = sink
    }

    fun attachAudioSink(sink: AudioEventSink?) {
        val cfgToPush = synchronized(audioSinkLock) {
            audioSink = sink
            if (sink != null && !_isPreviewSession.value) _audioConfig.value else null
        }
        if (sink != null && cfgToPush != null) {
            safeCallback("attachAudioSink") {
                sink.onAudioConfig(cfgToPush)
            }
        }
    }

    fun enableDirectVideoPull(enabled: Boolean): Long {
        if (!enabled) {
            _directVideoQueueHandle.value = 0L
            runCatching { directPullDetachHook?.invoke() }
        }
        synchronized(directPullLock) {
            directVideoPullEnabled.set(enabled)
            if (closed.get()) {
                _directVideoQueueHandle.value = 0L
                return 0L
            }
            val ctrl = controller ?: run {
                if (!enabled) _directVideoQueueHandle.value = 0L
                return 0L
            }
            if (!enabled) {
                _directVideoQueueHandle.value = 0L
            }
            val handle = runCatching { ctrl.enableDirectVideoPull(enabled).toLong() }.getOrDefault(0L)
            val effective = if (enabled && !closed.get()) handle else 0L
            _directVideoQueueHandle.value = effective
            return effective
        }
    }

    fun initialize(
        storageDir: String,
        capabilities: FfiClientCapabilities = defaultCapabilities(),
        deviceName: String = defaultDeviceName,
    ) {
        defaultDeviceName = deviceName
        if (closed.get()) return
        previewCacheDir = File(storageDir, "host_previews")
        scope.launch {
            var pendingDeviceName: String? = null
            var pendingSessionGen = 0L
            val deepLinkToRun: String? = lifecycleMutex.withLock {
                if (closed.get()) return@withLock null
                if (controllerRef.get() == null) {
                    try {
                        val created = controllerFactory.create(storageDir, listener)
                        val initOk = synchronized(controllerLifecycleLock) {
                            if (closed.get() || !controllerRef.compareAndSet(null, created)) {
                                false
                            } else {
                                created.setCapabilities(capabilities)
                                runCatching { created.setP2pEnabled(_p2pEnabled.value) }
                                runCatching { created.setFecMode(_fecMode.value) }
                                runCatching { created.setPreviewQuality(desiredPreviewQuality.get()) }
                                synchronized(directPullLock) {
                                    if (!closed.get() && directVideoPullEnabled.get()) {
                                        val handle = runCatching { created.enableDirectVideoPull(true).toLong() }.getOrDefault(0L)
                                        if (!closed.get() && directVideoPullEnabled.get()) {
                                            _directVideoQueueHandle.value = handle
                                        }
                                    }
                                }
                                _deviceId.value = created.deviceId()
                                _pairedHosts.value = created.listPairedHosts()
                                val desiredMode = _transportMode.value
                                if (created.transportMode() != desiredMode) {
                                    runCatching { created.setTransportMode(desiredMode) }
                                }
                                _transportMode.value = desiredMode
                                _sessionState.value = created.state()
                                val saved = runCatching { created.loadSavedRelayConfig() }.getOrNull()
                                if (saved != null && (saved.uri.startsWith("rp-udp://") || saved.uri.startsWith("rp-cfg://"))) {
                                    _savedRelayUri.value = saved.uri
                                    _savedRelayAddr.value = saved.addr.takeIf { it.isNotBlank() }
                                    _savedRelayKeyUri.value = saved.keyUri
                                    _importedRelayConfig.value = saved.config
                                }
                                true
                            }
                        }
                        if (!initOk) {
                            cleanupControllerAsync(created)
                            return@withLock null
                        }
                    } catch (t: Throwable) {
                        if (!closed.get()) {
                            Log.e(TAG, "Failed to initialize SessionController", t)
                            _lastError.value = t.message ?: "Failed to initialize core"
                        }
                        return@withLock null
                    }
                }
                if (closed.get()) return@withLock null
                val uri = pendingDeepLinkUri
                pendingDeviceName = pendingDeepLinkDeviceName
                pendingSessionGen = pendingDeepLinkSessionGen
                pendingDeepLinkUri = null
                pendingDeepLinkDeviceName = null
                pendingDeepLinkSessionGen = 0L
                uri
            }
            if (!deepLinkToRun.isNullOrBlank() && !closed.get()) {
                processDeepLinkOnIo(deepLinkToRun, pendingDeviceName ?: deviceName, pendingSessionGen)
            } else if (_importedRelayConfig.value != null && !closed.get()) {
                refreshOnlineHosts()
            }
        }
    }

    /**
     * Parses a `rp-udp://`, `rp-cfg://` or `rp-pair://` URI into a secret-free user-facing preview without
     * persisting configuration, modifying state, or initiating any network connection.
     */
    fun previewDeepLinkUri(uri: String): DeepLinkPreview? {
        val trimmed = uri.trim()
        if (trimmed.isEmpty()) return null
        return try {
            when {
                trimmed.startsWith("rp-udp://") || trimmed.startsWith("rp-cfg://") -> {
                    val cfg = uriParser.parseRelayConfig(trimmed)
                    val isNoise = trimmed.startsWith("rp-udp://") || cfg.noisePub != null
                    val parts = buildList {
                        add("中继地址: ${sanitizeEndpointForPreview(cfg.wssUrl)}")
                        cfg.quicAddr?.trim()?.takeIf { it.isNotEmpty() }?.let {
                            add(if (isNoise) "UDP 0-RTT: $it" else "QUIC: $it")
                        }
                        if (cfg.allowInsecureLocal) add("注意: 允许本地非加密连接")
                    }
                    DeepLinkPreview(
                        kind = "relay_cfg",
                        title = if (isNoise) "导入 Noise-UDP 节点配置" else "导入 VPS 中继配置",
                        summary = parts.joinToString("\n"),
                    )
                }

                trimmed.startsWith("rp-pair://") -> {
                    val bundle = uriParser.parsePairingBundle(trimmed)
                    val parts = buildList {
                        add("目标房间: ${bundle.roomId}")
                        add("中继地址: ${sanitizeEndpointForPreview(bundle.relayConfig.wssUrl)}")
                        bundle.relayConfig.quicAddr?.trim()?.takeIf { it.isNotEmpty() }?.let { add("QUIC: $it") }
                        if (bundle.relayConfig.allowInsecureLocal) add("注意: 允许本地非加密连接")
                    }
                    DeepLinkPreview(
                        kind = "pairing",
                        title = "接受一次性配对连接",
                        summary = parts.joinToString("\n"),
                    )
                }

                else -> null
            }
        } catch (_: Throwable) {
            null
        }
    }

    /** Executes an explicitly user-confirmed deep link serialized through [sessionOpMutex]. */
    fun confirmAndProcessDeepLink(uri: String) {
        enqueueDeepLink(uri, defaultDeviceName)
    }

    /**
     * Enqueues a deep link for processing. Callers handling external BROWSABLE intents should
     * preview via [previewDeepLinkUri] and confirm via [confirmAndProcessDeepLink] first.
     */
    fun handleDeepLink(uriString: String?, deviceName: String = defaultDeviceName) {
        enqueueDeepLink(uriString, deviceName)
    }

    private fun enqueueDeepLink(uriString: String?, deviceName: String) {
        val trimmed = uriString?.trim().orEmpty()
        if (trimmed.isEmpty() || closed.get()) return
        val startSessionGen = sessionOpGen.get()
        scope.launch {
            val ready = lifecycleMutex.withLock {
                if (closed.get()) return@withLock false
                if (controllerRef.get() == null) {
                    pendingDeepLinkUri = trimmed
                    pendingDeepLinkDeviceName = deviceName
                    pendingDeepLinkSessionGen = startSessionGen
                    false
                } else {
                    true
                }
            }
            if (ready && !closed.get()) {
                processDeepLinkOnIo(trimmed, deviceName, startSessionGen)
            }
        }
    }

    internal fun isTransientDeepLinkError(t: Throwable): Boolean {
        if (isSupersededConnectError(t)) return false
        return t is FfiException.Timeout ||
            t is FfiException.PeerDisconnected ||
            t is FfiException.Transport
    }

    private suspend fun <T> runWithTransientRetry(
        actionLabel: String,
        block: suspend () -> T,
    ): T {
        var attempt = 1
        while (true) {
            if (closed.get()) throw CancellationException("RustBridge closed")
            try {
                return block()
            } catch (t: Throwable) {
                if (t is CancellationException) throw t
                if (!isTransientDeepLinkError(t) || attempt >= DEEP_LINK_MAX_ATTEMPTS || closed.get()) {
                    throw t
                }
                Log.w(
                    TAG,
                    "Transient $actionLabel error on attempt $attempt/$DEEP_LINK_MAX_ATTEMPTS: ${t.message}",
                )
                _statusMessage.value = "Retrying $actionLabel ($attempt/$DEEP_LINK_MAX_ATTEMPTS)..."
                attempt += 1
                delay(DEEP_LINK_RETRY_DELAY_MS)
            }
        }
    }

    private suspend fun processDeepLinkOnIo(
        uri: String,
        deviceName: String,
        startSessionGen: Long,
    ) {
        deepLinkMutex.withLock {
            if (closed.get()) return
            val ctrl = controller ?: return
            try {
                when {
                    uri.startsWith("rp-pair://") -> {
                        _statusMessage.value = "Pairing via deep link..."
                        _lastError.value = null
                        // Validate bundle via Rust core first
                        uriParser.parsePairingBundle(uri)
                        val host = runWithTransientRetry("pairing") {
                            if (sessionOpGen.get() != startSessionGen) {
                                throw SupersededDeepLinkException()
                            }
                            ctrl.pairWithBundle(uri, deviceName)
                        }
                        _pairedHosts.value = ctrl.listPairedHosts()
                        runWithTransientRetry("connect") {
                            sessionOpMutex.withLock {
                                if (closed.get() || sessionOpGen.get() != startSessionGen) {
                                    throw SupersededDeepLinkException()
                                }
                                lastAutoEnrollHost = null
                                autoReEnrollAttemptedForRoom = null
                                clearPreviewSessionState()
                                _importedRelayConfig.value = host.relayConfig
                                _activeRoomId.value = host.roomId
                                _statusMessage.value = "Paired ${host.roomId}, connecting..."
                                ctrl.connect(host.roomId)
                            }
                        }
                    }

                    uri.startsWith("rp-udp://") || uri.startsWith("rp-cfg://") -> {
                        val relayCfg = uriParser.parseRelayConfig(uri)
                        sessionOpMutex.withLock {
                            if (closed.get()) return@withLock
                            lastAutoEnrollHost = null
                            autoReEnrollAttemptedForRoom = null
                            runCatching { ctrl.saveRelayConfigUri(uri) }
                            val saved = runCatching { ctrl.loadSavedRelayConfig() }.getOrNull()
                            _savedRelayUri.value = saved?.uri?.takeIf { it.isNotBlank() } ?: uri
                            _savedRelayAddr.value = saved?.addr?.takeIf { it.isNotBlank() }
                                ?: relayCfg.quicAddr?.takeIf { it.isNotBlank() }
                            _savedRelayKeyUri.value = saved?.keyUri?.takeIf { it.isNotBlank() }
                            _importedRelayConfig.value = relayCfg
                            geoPolicyGen.incrementAndGet()
                            _relayGeoPolicy.value = RelayGeoPolicyUiState()
                            _statusMessage.value = "已保存个人 VPS 接入码"
                            _lastError.value = null
                        }
                        discoverOnlineHostsInternal(ctrl, relayCfg)
                    }

                    else -> {
                        _lastError.value = "Unsupported URI scheme: $uri"
                    }
                }
            } catch (_: SupersededDeepLinkException) {
                Log.d(TAG, "Deep link operation superseded by newer session action")
            } catch (t: CancellationException) {
                throw t
            } catch (t: Throwable) {
                if (isSupersededConnectError(t)) {
                    Log.d(TAG, "Deep link connect superseded: ${t.message}")
                } else {
                    Log.e(TAG, "Deep link handling failed", t)
                    _lastError.value = t.message ?: "Deep link failed"
                }
            }
        }
    }

    fun importUri(uri: String, deviceName: String = defaultDeviceName, autoConnectOnPair: Boolean = true) {
        val trimmed = uri.trim()
        if (trimmed.isEmpty()) {
            _lastError.value = "URI cannot be empty"
            return
        }
        val startSessionGen = sessionOpGen.get()
        scope.launch {
            if (closed.get()) return@launch
            val ctrl = controller
            if (ctrl == null) {
                _lastError.value = "Controller not initialized"
                return@launch
            }
            try {
                when {
                    trimmed.startsWith("rp-pair://") -> {
                        uriParser.parsePairingBundle(trimmed)
                        val host = ctrl.pairWithBundle(trimmed, deviceName)
                        _importedRelayConfig.value = host.relayConfig
                        _pairedHosts.value = ctrl.listPairedHosts()
                        _statusMessage.value = "Paired host ${host.roomId}"
                        _lastError.value = null
                        if (autoConnectOnPair) {
                            sessionOpMutex.withLock {
                                if (closed.get() || sessionOpGen.get() != startSessionGen) return@withLock
                                lastAutoEnrollHost = null
                                autoReEnrollAttemptedForRoom = null
                                clearPreviewSessionState()
                                _activeRoomId.value = host.roomId
                                ctrl.connect(host.roomId)
                            }
                        } else {
                            sessionOpMutex.withLock {
                                if (closed.get() || sessionOpGen.get() != startSessionGen) return@withLock
                                lastAutoEnrollHost = null
                                autoReEnrollAttemptedForRoom = null
                            }
                        }
                    }

                    trimmed.startsWith("rp-udp://") || trimmed.startsWith("rp-cfg://") -> {
                        val relayCfg = uriParser.parseRelayConfig(trimmed)
                        sessionOpMutex.withLock {
                            if (closed.get()) return@withLock
                            lastAutoEnrollHost = null
                            autoReEnrollAttemptedForRoom = null
                            ctrl.saveRelayConfigUri(trimmed)
                            val saved = runCatching { ctrl.loadSavedRelayConfig() }.getOrNull()
                            _savedRelayUri.value = saved?.uri?.takeIf { it.isNotBlank() } ?: trimmed
                            _savedRelayAddr.value = saved?.addr?.takeIf { it.isNotBlank() }
                                ?: relayCfg.quicAddr?.takeIf { it.isNotBlank() }
                            _savedRelayKeyUri.value = saved?.keyUri?.takeIf { it.isNotBlank() }
                            _importedRelayConfig.value = relayCfg
                            geoPolicyGen.incrementAndGet()
                            _relayGeoPolicy.value = RelayGeoPolicyUiState()
                            _statusMessage.value = "已保存个人 VPS 接入码，正在发现主机..."
                            _lastError.value = null
                        }
                        discoverOnlineHostsInternal(ctrl, relayCfg)
                    }

                    else -> {
                        _lastError.value = "Expected rp-udp://, rp-cfg:// or rp-pair:// URI"
                    }
                }
            } catch (t: CancellationException) {
                throw t
            } catch (t: Throwable) {
                if (!isSupersededConnectError(t)) {
                    _lastError.value = t.message ?: "Failed to import URI"
                }
            }
        }
    }

    fun saveRelayConfigUri(uri: String) {
        val trimmed = uri.trim()
        if (trimmed.isEmpty()) {
            _lastError.value = "请先粘贴 rp-udp://v1/... 或 rp-cfg://v1/... 接入码"
            return
        }
        scope.launch {
            val ctrl = controller
            if (ctrl == null) {
                _lastError.value = "核心服务尚未就绪"
                return@launch
            }
            try {
                val cfg = sessionOpMutex.withLock {
                    if (closed.get()) return@withLock null
                    lastAutoEnrollHost = null
                    autoReEnrollAttemptedForRoom = null
                    val savedCfg = ctrl.saveRelayConfigUri(trimmed)
                    val saved = runCatching { ctrl.loadSavedRelayConfig() }.getOrNull()
                    _savedRelayUri.value = saved?.uri?.takeIf { it.isNotBlank() } ?: trimmed
                    _savedRelayAddr.value = saved?.addr?.takeIf { it.isNotBlank() }
                        ?: savedCfg.quicAddr?.takeIf { it.isNotBlank() }
                    _savedRelayKeyUri.value = saved?.keyUri?.takeIf { it.isNotBlank() }
                    _importedRelayConfig.value = savedCfg
                    geoPolicyGen.incrementAndGet()
                    _relayGeoPolicy.value = RelayGeoPolicyUiState()
                    _lastError.value = null
                    _statusMessage.value = "已绑定 VPS 节点，正在扫描在线主机..."
                    savedCfg
                } ?: return@launch
                discoverOnlineHostsInternal(ctrl, cfg)
            } catch (t: CancellationException) {
                throw t
            } catch (t: Throwable) {
                _lastError.value = t.message ?: "无效的 VPS 接入码"
            }
        }
    }

    fun saveRelayAddrAndKey(addr: String, keyUri: String) {
        scope.launch {
            val ctrl = controller
            if (ctrl == null) {
                _lastError.value = "核心服务尚未就绪"
                return@launch
            }
            try {
                val cfg = sessionOpMutex.withLock {
                    if (closed.get()) return@withLock null
                    lastAutoEnrollHost = null
                    autoReEnrollAttemptedForRoom = null
                    val savedCfg = ctrl.saveRelayAddrAndKey(addr.trim(), keyUri.trim())
                    val saved = runCatching { ctrl.loadSavedRelayConfig() }.getOrNull()
                    _savedRelayUri.value = saved?.uri?.takeIf { it.isNotBlank() }
                    _savedRelayAddr.value = saved?.addr?.takeIf { it.isNotBlank() }
                        ?: savedCfg.quicAddr?.takeIf { it.isNotBlank() }
                    _savedRelayKeyUri.value = saved?.keyUri?.takeIf { it.isNotBlank() }
                    _importedRelayConfig.value = savedCfg
                    geoPolicyGen.incrementAndGet()
                    _relayGeoPolicy.value = RelayGeoPolicyUiState()
                    _lastError.value = null
                    _statusMessage.value = "已更新中继节点，正在扫描在线主机..."
                    savedCfg
                } ?: return@launch
                discoverOnlineHostsInternal(ctrl, cfg)
            } catch (t: CancellationException) {
                throw t
            } catch (t: Throwable) {
                _lastError.value = t.message ?: "无效的中继域名或密钥"
            }
        }
    }

    fun clearSavedRelayConfig() {
        sessionOpGen.incrementAndGet()
        scope.launch {
            sessionOpMutex.withLock {
                if (closed.get()) return@withLock
                val ctrl = controller ?: return@withLock
                try {
                    lastAutoEnrollHost = null
                    autoReEnrollAttemptedForRoom = null
                    stopDirectoryWatch()
                    ctrl.clearSavedRelayConfig()
                    _savedRelayUri.value = null
                    _savedRelayAddr.value = null
                    _savedRelayKeyUri.value = null
                    _importedRelayConfig.value = null
                    _onlineHosts.value = emptyList()
                    _hostPreviews.value = emptyMap()
                    previewCacheLoaded.set(false)
                    runCatching { previewCacheDir?.listFiles()?.forEach { it.delete() } }
                    geoPolicyGen.incrementAndGet()
                    _relayGeoPolicy.value = RelayGeoPolicyUiState(
                        loading = false,
                        supported = false,
                        status = null,
                        error = "尚未配置个人 VPS 密钥",
                    )
                    _statusMessage.value = "已清除 VPS 接入码"
                    _lastError.value = null
                } catch (t: CancellationException) {
                    throw t
                } catch (t: Throwable) {
                    _lastError.value = t.message ?: "清除失败"
                }
            }
        }
    }

    private fun safePreviewFile(roomId: String): File? {
        val dir = previewCacheDir ?: return null
        val safe = roomId.replace(Regex("[^A-Za-z0-9_-]"), "_").take(64)
        if (safe.isEmpty()) return null
        return File(dir, "$safe.jpg")
    }

    private fun loadCachedPreviewsIfNeeded() {
        if (!previewCacheLoaded.compareAndSet(false, true)) return
        val dir = previewCacheDir ?: return
        if (!dir.exists() || !dir.isDirectory) return
        val files = dir.listFiles { f ->
            f.isFile && f.name.endsWith(".jpg") && f.length() in 1L..MAX_PREVIEW_PAYLOAD_BYTES.toLong()
        }
            ?: return
        val loaded = mutableMapOf<String, HostPreviewUiState>()
        for (file in files) {
            val roomId = file.name.removeSuffix(".jpg")
            if (roomId in _hostPreviews.value) continue
            val bytes = runCatching { file.readBytes() }.getOrNull() ?: continue
            val entries = parseHostPreviewContainer(bytes)
            val tiles = entries.mapNotNull { entry ->
                val bmp = runCatching {
                    BitmapFactory.decodeByteArray(entry.jpegBytes, 0, entry.jpegBytes.size)?.asImageBitmap()
                }.getOrNull() ?: return@mapNotNull null
                MonitorPreviewTile(
                    monitorIndex = entry.monitorIndex,
                    isPrimary = entry.isPrimary,
                    width = if (entry.width > 0) entry.width else bmp.width,
                    height = if (entry.height > 0) entry.height else bmp.height,
                    bitmap = bmp,
                )
            }
            val firstTile = tiles.firstOrNull() ?: continue
            recordKnownHostMonitors(roomId, tiles.map { it.width to it.height })
            loaded[roomId] = HostPreviewUiState(
                roomId = roomId,
                screenState = FfiHostScreenState.UNKNOWN,
                locked = false,
                width = firstTile.width,
                height = firstTile.height,
                capturedAtMs = file.lastModified(),
                bitmap = firstTile.bitmap,
                isCachedFallback = true,
                monitorPreviews = tiles,
            )
        }
        if (loaded.isNotEmpty()) {
            _hostPreviews.update { current ->
                val merged = current.toMutableMap()
                for ((roomId, state) in loaded) {
                    if (roomId !in merged) {
                        merged[roomId] = state
                    }
                }
                merged
            }
        }
    }

    internal fun applyHostPreviewUpdate(preview: FfiHostPreview) {
        val clearsBitmap = preview.screenState == FfiHostScreenState.SCREEN_OFF ||
            preview.screenState == FfiHostScreenState.PRIVACY_BLACKOUT
        val incomingCapturedAt = preview.capturedAtMs.toLong()
        val prevSnapshot = _hostPreviews.value[preview.roomId]
        if (prevSnapshot != null &&
            !prevSnapshot.isCachedFallback &&
            incomingCapturedAt > 0L &&
            prevSnapshot.capturedAtMs > 0L &&
            incomingCapturedAt < prevSnapshot.capturedAtMs
        ) {
            return
        }
        val tiles: List<MonitorPreviewTile> = when {
            clearsBitmap -> emptyList()
            preview.jpegBytes.isNotEmpty() && preview.jpegBytes.size <= MAX_PREVIEW_PAYLOAD_BYTES -> {
                val parsedEntries = parseHostPreviewContainer(
                    bytes = preview.jpegBytes,
                    fallbackWidth = preview.width.toInt(),
                    fallbackHeight = preview.height.toInt(),
                )
                val decodedTiles = parsedEntries.mapNotNull { entry ->
                    val bmp = runCatching {
                        BitmapFactory.decodeByteArray(entry.jpegBytes, 0, entry.jpegBytes.size)?.asImageBitmap()
                    }.getOrNull() ?: return@mapNotNull null
                    MonitorPreviewTile(
                        monitorIndex = entry.monitorIndex,
                        isPrimary = entry.isPrimary,
                        width = if (entry.width > 0) entry.width else bmp.width,
                        height = if (entry.height > 0) entry.height else bmp.height,
                        bitmap = bmp,
                    )
                }.let { list ->
                    if (preview.locked || preview.screenState == FfiHostScreenState.LOCKED) {
                        val primaryOnly = list.filter { it.isPrimary }.ifEmpty { list.take(1) }
                        primaryOnly
                    } else {
                        list
                    }
                }
                if (decodedTiles.isNotEmpty() &&
                    (preview.screenState == FfiHostScreenState.ACTIVE ||
                        preview.screenState == FfiHostScreenState.LOCKED)
                ) {
                    runCatching {
                        synchronized(previewCacheLock) {
                            val target = safePreviewFile(preview.roomId)
                            if (target != null) {
                                target.parentFile?.mkdirs()
                                val tmp = File(target.parentFile, "${target.name}.tmp")
                                tmp.writeBytes(preview.jpegBytes)
                                if (!tmp.renameTo(target)) {
                                    target.writeBytes(preview.jpegBytes)
                                    tmp.delete()
                                }
                            }
                        }
                    }
                }
                decodedTiles.ifEmpty { prevSnapshot?.monitorPreviews.orEmpty() }
            }
            preview.screenState == FfiHostScreenState.LOCKED ->
                if (prevSnapshot?.screenState == FfiHostScreenState.LOCKED && !prevSnapshot.isCachedFallback) {
                    prevSnapshot.monitorPreviews.filter { it.isPrimary }.ifEmpty { prevSnapshot.monitorPreviews.take(1) }
                } else {
                    emptyList()
                }
            else -> prevSnapshot?.monitorPreviews.orEmpty()
        }
        if (!preview.locked && preview.screenState != FfiHostScreenState.LOCKED && tiles.isNotEmpty()) {
            recordKnownHostMonitors(preview.roomId, tiles.map { it.width to it.height })
        }
        _hostPreviews.update { current ->
            val prev = current[preview.roomId]
            if (prev != null &&
                !prev.isCachedFallback &&
                incomingCapturedAt > 0L &&
                prev.capturedAtMs > 0L &&
                incomingCapturedAt < prev.capturedAtMs
            ) {
                return@update current
            }
            val effectiveTiles = if (tiles.isNotEmpty() || clearsBitmap || preview.screenState == FfiHostScreenState.LOCKED) {
                tiles
            } else {
                prev?.monitorPreviews.orEmpty()
            }
            val decoded: ImageBitmap? = when {
                clearsBitmap -> null
                effectiveTiles.isNotEmpty() -> effectiveTiles.firstOrNull { it.isPrimary }?.bitmap ?: effectiveTiles.first().bitmap
                preview.screenState == FfiHostScreenState.LOCKED ->
                    if (prev?.screenState == FfiHostScreenState.LOCKED && !prev.isCachedFallback) prev.bitmap else null
                else -> prev?.bitmap
            }
            val next = HostPreviewUiState(
                roomId = preview.roomId,
                screenState = preview.screenState,
                locked = preview.locked,
                width = preview.width.toInt(),
                height = preview.height.toInt(),
                capturedAtMs = incomingCapturedAt,
                bitmap = decoded,
                isCachedFallback = false,
                monitorPreviews = effectiveTiles,
            )
            val updated = current + (preview.roomId to next)
            if (updated.size <= MAX_PREVIEW_CACHE_ENTRIES) {
                updated
            } else {
                val onlineIds = _onlineHosts.value.mapTo(HashSet()) { it.roomId }
                val victim = updated.entries
                    .filter { it.key != preview.roomId && it.key !in onlineIds }
                    .minByOrNull { it.value.capturedAtMs }
                    ?: updated.entries
                        .filter { it.key != preview.roomId }
                        .minByOrNull { it.value.capturedAtMs }
                if (victim != null) updated - victim.key else updated
            }
        }
    }

    private val directoryWatchListener = object : DirectoryWatcherListener {
        override fun onOnlineHosts(hosts: List<FfiOnlineHost>) {
            safeCallback("onOnlineHosts") {
                _onlineHosts.value = hosts
                _isDiscoveringHosts.value = false
            }
        }

        override fun onHostPreview(preview: FfiHostPreview) {
            safeCallback("onHostPreview") {
                pendingPreviews[preview.roomId] = preview
                if (previewDecodeActive.add(preview.roomId)) {
                    scope.launch {
                        try {
                            while (!closed.get()) {
                                val next = pendingPreviews.remove(preview.roomId) ?: break
                                applyHostPreviewUpdate(next)
                            }
                        } finally {
                            previewDecodeActive.remove(preview.roomId)
                            // Re-kick if a frame arrived right between remove() returning null and clearing active
                            if (!closed.get() && pendingPreviews.containsKey(preview.roomId) && previewDecodeActive.add(preview.roomId)) {
                                scope.launch {
                                    try {
                                        while (!closed.get()) {
                                            val late = pendingPreviews.remove(preview.roomId) ?: break
                                            applyHostPreviewUpdate(late)
                                        }
                                    } finally {
                                        previewDecodeActive.remove(preview.roomId)
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    fun setPreviewQuality(quality: String) {
        val norm = when (quality.trim().lowercase()) {
            "standard", "ultra" -> quality.trim().lowercase()
            else -> "hd"
        }
        desiredPreviewQuality.set(norm)
        scope.launch {
            if (closed.get()) return@launch
            val ctrl = controllerRef.get() ?: return@launch
            runCatching { ctrl.setPreviewQuality(norm) }
        }
    }

    fun startDirectoryWatch() {
        val gen = directoryWatchGen.incrementAndGet()
        val job = scope.launch {
            directoryWatchMutex.withLock {
                if (closed.get() || directoryWatchGen.get() != gen) return@withLock
                val ctrl = controller ?: return@withLock
                val cfg = _importedRelayConfig.value ?: return@withLock
                runCatching { ctrl.setPreviewQuality(desiredPreviewQuality.get()) }
                loadCachedPreviewsIfNeeded()
                val shouldStart = synchronized(directoryWatchLock) {
                    if (closed.get() || directoryWatchGen.get() != gen) {
                        false
                    } else if (activeWatchRelayConfig == cfg) {
                        false
                    } else {
                        activeWatchRelayConfig = cfg
                        true
                    }
                }
                if (!shouldStart) return@withLock
                try {
                    ctrl.startDirectoryWatch(cfg, directoryWatchListener)
                    // If stopDirectoryWatch()/close() raced during the FFI call, undo immediately
                    if (closed.get() || directoryWatchGen.get() != gen) {
                        synchronized(directoryWatchLock) {
                            if (activeWatchRelayConfig == cfg) activeWatchRelayConfig = null
                        }
                        runCatching { ctrl.stopDirectoryWatch() }
                    }
                } catch (t: Throwable) {
                    synchronized(directoryWatchLock) {
                        if (activeWatchRelayConfig == cfg) {
                            activeWatchRelayConfig = null
                        }
                    }
                    Log.w(TAG, "startDirectoryWatch failed: ${t.message}")
                }
            }
        }
        synchronized(directoryWatchLock) {
            if (directoryWatchGen.get() == gen && !closed.get()) {
                directoryWatchJob?.cancel()
                directoryWatchJob = job
            } else {
                job.cancel()
            }
        }
    }

    fun stopDirectoryWatch() {
        directoryWatchGen.incrementAndGet()
        val hadActive = synchronized(directoryWatchLock) {
            directoryWatchJob?.cancel()
            directoryWatchJob = null
            val prev = activeWatchRelayConfig != null
            activeWatchRelayConfig = null
            prev
        }
        if (!hadActive) return
        val ctrl = controllerRef.get() ?: return
        runCatching { ctrl.stopDirectoryWatch() }
    }

    fun refreshOnlineHosts() {
        scope.launch {
            val ctrl = controller ?: return@launch
            val cfg = _importedRelayConfig.value ?: return@launch
            discoverOnlineHostsInternal(ctrl, cfg)
        }
    }

    private fun discoverOnlineHostsInternal(ctrl: SessionControllerInterface, cfg: FfiRelayConfig) {
        if (closed.get()) return
        _isDiscoveringHosts.value = true
        try {
            val found = ctrl.discoverOnlineHosts(cfg)
            _onlineHosts.value = found
            _lastError.value = null
            _statusMessage.value = if (found.isEmpty()) {
                "当前暂无在线主机，请在电脑端打开 Relay Desktop 并填入同一份接入码"
            } else {
                "发现 ${found.size} 台在线电脑"
            }
        } catch (t: Throwable) {
            Log.w(TAG, "discoverOnlineHosts failed: ${t::class.simpleName} (${t.message})")
            if (t !is FfiException.NotConnected) {
                _lastError.value = describeBridgeError(t, "无法连接 VPS 主机目录")
            }
        } finally {
            _isDiscoveringHosts.value = false
        }
    }

    private fun executeConnectOnlineHostLocked(
        ctrl: SessionControllerInterface,
        cfg: FfiRelayConfig,
        host: FfiOnlineHost,
        deviceName: String,
        forceEnroll: Boolean,
    ) {
        try {
            stopDirectoryWatch()
            lastAutoEnrollHost = host
            if (!forceEnroll) {
                autoReEnrollAttemptedForRoom = null
            }
            _lastError.value = null
            _activeRoomId.value = host.roomId
            _activeHostName.value = host.hostName
            _statusMessage.value = "正在连接 ${host.hostName}..."
            ctrl.connectOnlineHost(
                relayConfig = cfg,
                roomId = host.roomId,
                hostIdPubHex = host.hostIdPubHex,
                deviceName = deviceName,
                forceEnroll = forceEnroll,
            )
            _pairedHosts.value = ctrl.listPairedHosts()
        } catch (t: CancellationException) {
            throw t
        } catch (t: Throwable) {
            if (!isSupersededConnectError(t)) {
                _lastError.value = describeBridgeError(t, "连接 ${host.hostName} 失败")
            }
        }
    }

    private fun retryAutoEnrollIfCurrentGen(
        host: FfiOnlineHost,
        expectedGen: Long,
        deviceName: String = defaultDeviceName,
    ) {
        scope.launch {
            sessionOpMutex.withLock {
                if (closed.get() || sessionOpGen.get() != expectedGen) {
                    Log.d(TAG, "Ignoring stale AuthRejected auto-re-enroll for ${host.roomId}")
                    return@withLock
                }
                val ctrl = controller
                val cfg = _importedRelayConfig.value
                if (ctrl == null ||
                    cfg == null ||
                    lastAutoEnrollHost?.roomId != host.roomId ||
                    _activeRoomId.value != host.roomId
                ) {
                    return@withLock
                }
                executeConnectOnlineHostLocked(ctrl, cfg, host, deviceName, forceEnroll = true)
            }
        }
    }

    private fun patchOnlineHostLockState(roomId: String, locked: Boolean) {
        _onlineHosts.update { current ->
            var changed = false
            val updated = current.map { h ->
                if (h.roomId == roomId) {
                    val targetState = if (locked) FfiHostScreenState.LOCKED else FfiHostScreenState.ACTIVE
                    if (h.locked != locked || h.screenState != targetState) {
                        changed = true
                        h.copy(locked = locked, screenState = targetState)
                    } else {
                        h
                    }
                } else {
                    h
                }
            }
            if (changed) updated else current
        }
    }

    fun executeOutOfSessionSystemAction(
        host: FfiOnlineHost,
        action: FfiSystemAction,
        onResult: (ok: Boolean, message: String) -> Unit,
    ) {
        if (closed.get()) {
            onResult(false, "客户端未就绪")
            return
        }
        if (_silentActionInProgress.value) {
            onResult(false, "正在执行上一条远程指令，请稍候")
            return
        }
        val actionLabel = when (action) {
            is FfiSystemAction.LockScreen -> "锁屏"
            is FfiSystemAction.UnlockScreen -> "解锁"
            is FfiSystemAction.Restart -> "重启"
            is FfiSystemAction.Shutdown -> "关机"
            else -> "指令"
        }
        val isLockAction = action is FfiSystemAction.LockScreen
        val isUnlockAction = action is FfiSystemAction.UnlockScreen
        _silentActionInProgress.value = true
        sessionOpGen.incrementAndGet()
        scope.launch {
            var ok = false
            var msg = "发送${actionLabel}指令失败，请稍后重试"
            var keptLivePreview = false
            try {
                sessionOpMutex.withLock {
                    if (closed.get()) return@withLock
                    val ctrl = controller
                    val cfg = _importedRelayConfig.value
                    if (ctrl == null || cfg == null) {
                        msg = "请先配置个人 VPS 接入码"
                        return@withLock
                    }
                    val canReuseActivePreview = _isPreviewSession.value &&
                        _previewRoomId.value == host.roomId &&
                        _sessionState.value is FfiSessionState.Connected
                    if (canReuseActivePreview && (isLockAction || isUnlockAction)) {
                        keptLivePreview = true
                        ctrl.sendSystemAction(action)
                        if (isLockAction) {
                            val ack = withTimeoutOrNull(1_800L) {
                                _hostLockState.first { it.locked || !it.statusHint.isNullOrBlank() }
                            }
                            if (ack?.statusHint.isNullOrBlank()) {
                                _videoDualAtlas.value = false
                                patchOnlineHostLockState(host.roomId, locked = true)
                                ok = true
                                msg = "已锁定「${host.hostName}」"
                            } else {
                                ok = false
                                msg = ack.statusHint!!
                            }
                        } else {
                            val ack = withTimeoutOrNull(8_000L) {
                                _hostLockState.first { !it.locked || !it.statusHint.isNullOrBlank() }
                            }
                            if (ack != null && !ack.locked && ack.statusHint.isNullOrBlank()) {
                                patchOnlineHostLockState(host.roomId, locked = false)
                                ok = true
                                msg = "已解锁「${host.hostName}」"
                            } else {
                                ok = false
                                msg = ack?.statusHint?.takeIf { it.isNotBlank() }
                                    ?: "解锁超时，请检查密码或主机服务"
                            }
                        }
                        return@withLock
                    }
                    if (canReuseActivePreview) {
                        val upgraded = runCatching {
                            ctrl.setSessionMode(
                                FfiSessionModeConfig(
                                    mode = FfiSessionMode.INTERACTIVE,
                                    maxBitrateKbps = 0u,
                                    targetFps = 0u.toUByte(),
                                    compositeDualMonitor = false,
                                    targetMonitorIndex = UInt.MAX_VALUE,
                                )
                            )
                        }.isSuccess
                        if (upgraded) {
                            delay(120L)
                        }
                        ctrl.sendSystemAction(action)
                        delay(450L)
                        ok = true
                        msg = "已向「${host.hostName}」发送${actionLabel}指令"
                    } else {
                        clearPreviewSessionState()
                        if (isActiveSessionState(_sessionState.value)) {
                            runCatching { ctrl.disconnect() }
                            withTimeoutOrNull(1_500L) {
                                _sessionState.first { !isActiveSessionState(it) }
                            }
                        }
                        executeConnectOnlineHostLocked(ctrl, cfg, host, defaultDeviceName, forceEnroll = false)
                        var sawHandshake = _sessionState.value !is FfiSessionState.Disconnected
                        val outcome = withTimeoutOrNull(8_000L) {
                            _sessionState.first { st ->
                                if (st !is FfiSessionState.Disconnected) {
                                    sawHandshake = true
                                }
                                st is FfiSessionState.Connected ||
                                    st is FfiSessionState.Failed ||
                                    st is FfiSessionState.AuthRejected ||
                                    (sawHandshake && st is FfiSessionState.Disconnected)
                            }
                        }
                        if (outcome is FfiSessionState.Connected) {
                            ctrl.sendSystemAction(action)
                            if (isLockAction) {
                                val ack = withTimeoutOrNull(1_800L) {
                                    _hostLockState.first { it.locked || !it.statusHint.isNullOrBlank() }
                                }
                                if (ack?.statusHint.isNullOrBlank()) {
                                    patchOnlineHostLockState(host.roomId, locked = true)
                                    ok = true
                                    msg = "已锁定「${host.hostName}」"
                                } else {
                                    msg = ack.statusHint!!
                                }
                            } else if (isUnlockAction) {
                                val ack = withTimeoutOrNull(8_000L) {
                                    _hostLockState.first { !it.locked || !it.statusHint.isNullOrBlank() }
                                }
                                if (ack != null && !ack.locked && ack.statusHint.isNullOrBlank()) {
                                    patchOnlineHostLockState(host.roomId, locked = false)
                                    ok = true
                                    msg = "已解锁「${host.hostName}」"
                                } else {
                                    msg = ack?.statusHint?.takeIf { it.isNotBlank() }
                                        ?: "解锁超时，请检查密码或主机服务"
                                }
                            } else {
                                delay(450L)
                                ok = true
                                msg = "已向「${host.hostName}」发送${actionLabel}指令"
                            }
                        } else if (outcome is FfiSessionState.AuthRejected) {
                            msg = "主机拒绝了本次请求，请先正常连接确认授权"
                        } else {
                            msg = "连接「${host.hostName}」超时，${actionLabel}未送达"
                        }
                    }
                    runCatching { ctrl.disconnect() }
                    clearPreviewSessionState()
                    _videoConfig.value = null
                    _transitionSnapshot.value = null
                    _monitors.value = emptyList()
                    _activeMonitorIndex.value = 0
                    if (ok) {
                        discoverOnlineHostsInternal(ctrl, cfg)
                    }
                }
            } catch (t: CancellationException) {
                throw t
            } catch (t: Throwable) {
                msg = t.message?.takeIf { it.isNotBlank() }?.let { "${actionLabel}失败：$it" }
                    ?: "发送${actionLabel}指令失败"
                if (!keptLivePreview) {
                    runCatching { controller?.disconnect() }
                }
            } finally {
                _silentActionInProgress.value = false
                if (!keptLivePreview && !closed.get() && _importedRelayConfig.value != null) {
                    startDirectoryWatch()
                }
                withContext(Dispatchers.Main) {
                    onResult(ok, msg)
                }
            }
        }
    }

    fun startLivePreviewStream(
        host: FfiOnlineHost,
        previewQuality: String,
        preferDualAtlas: Boolean,
    ) {
        if (closed.get() || _silentActionInProgress.value) return
        val now = System.currentTimeMillis()
        if (now < (previewBackoffUntilMs[host.roomId] ?: 0L)) return
        val (maxBitrateKbps, targetFps) = when (previewQuality.trim().lowercase()) {
            "standard" -> 600u to 10u.toUByte()
            "ultra" -> 1400u to 15u.toUByte()
            else -> 900u to 12u.toUByte()
        }
        val startGen = sessionOpGen.get()
        scope.launch {
            sessionOpMutex.withLock {
                if (closed.get() || _silentActionInProgress.value || sessionOpGen.get() != startGen) return@withLock
                if (System.currentTimeMillis() < (previewBackoffUntilMs[host.roomId] ?: 0L)) return@withLock
                val active = isActiveSessionState(_sessionState.value)
                if (!_isPreviewSession.value && active) return@withLock
                if (_isPreviewSession.value && _previewRoomId.value == host.roomId && active) {
                    val ctrl = controller ?: return@withLock
                    if (activePreviewQuality != previewQuality || activePreviewDualAtlas != preferDualAtlas) {
                        val updated = runCatching {
                            ctrl.setSessionMode(
                                FfiSessionModeConfig(
                                    mode = FfiSessionMode.PREVIEW,
                                    maxBitrateKbps = maxBitrateKbps,
                                    targetFps = targetFps,
                                    compositeDualMonitor = preferDualAtlas,
                                    targetMonitorIndex = UInt.MAX_VALUE,
                                )
                            )
                        }.isSuccess
                        if (updated) {
                            activePreviewQuality = previewQuality
                            activePreviewDualAtlas = preferDualAtlas
                        }
                    }
                    return@withLock
                }
                val ctrl = controller ?: return@withLock
                val cfg = _importedRelayConfig.value ?: return@withLock
                try {
                    synchronized(videoSinkLock) { videoSink }
                        ?.onSessionStateTransition(FfiSessionState.Disconnected)
                    _isPreviewSession.value = true
                    _previewRoomId.value = host.roomId
                    _activeRoomId.value = host.roomId
                    _activeHostName.value = host.hostName
                    _videoDualAtlas.value = false
                    activePreviewQuality = previewQuality
                    activePreviewDualAtlas = preferDualAtlas
                    ctrl.connectOnlineHostPreview(
                        relayConfig = cfg,
                        roomId = host.roomId,
                        hostIdPubHex = host.hostIdPubHex,
                        deviceName = defaultDeviceName,
                        modeConfig = FfiSessionModeConfig(
                            mode = FfiSessionMode.PREVIEW,
                            maxBitrateKbps = maxBitrateKbps,
                            targetFps = targetFps,
                            compositeDualMonitor = preferDualAtlas,
                            targetMonitorIndex = UInt.MAX_VALUE,
                        ),
                    )
                } catch (t: CancellationException) {
                    throw t
                } catch (t: Throwable) {
                    clearPreviewSessionState()
                    previewBackoffUntilMs[host.roomId] = System.currentTimeMillis() + PREVIEW_FAILURE_BACKOFF_MS
                    Log.d(
                        TAG,
                        "Live preview stream start skipped for ${host.roomId}: ${t::class.simpleName} (${t.message})",
                    )
                }
            }
        }
    }

    fun stopLivePreviewStream() {
        if (!_isPreviewSession.value) return
        scope.launch {
            sessionOpMutex.withLock {
                if (closed.get() || !_isPreviewSession.value) return@withLock
                clearPreviewSessionState()
                _videoConfig.value = null
                synchronized(audioSinkLock) {
                    _audioConfig.value = null
                }
                synchronized(videoSinkLock) { videoSink }
                    ?.onSessionStateTransition(FfiSessionState.Disconnected)
                runCatching { controller?.disconnect() }
            }
        }
    }

    fun connectOnlineHost(
        host: FfiOnlineHost,
        deviceName: String = defaultDeviceName,
        forceEnroll: Boolean = false,
        targetMonitorIndex: Int? = null,
    ) {
        if (_transitionSnapshot.value == null) {
            val previewEntry = _hostPreviews.value[host.roomId]
            val fallbackSnap = if (targetMonitorIndex != null) {
                previewEntry?.monitorPreviews?.firstOrNull { it.monitorIndex == targetMonitorIndex }?.bitmap
                    ?: previewEntry?.bitmap
            } else {
                previewEntry?.bitmap
            }
            if (fallbackSnap != null) {
                _transitionSnapshot.value = fallbackSnap
            }
        }
        pendingConnectMonitorIndex.set(targetMonitorIndex?.takeIf { it >= 0 })
        sessionOpGen.incrementAndGet()
        scope.launch {
            sessionOpMutex.withLock {
                if (closed.get()) return@withLock
                val ctrl = controller
                val cfg = _importedRelayConfig.value
                if (ctrl == null || cfg == null) {
                    pendingConnectMonitorIndex.set(null)
                    _lastError.value = "请先配置个人 VPS 接入码"
                    return@withLock
                }
                val canUpgradeInPlace = _isPreviewSession.value &&
                    _previewRoomId.value == host.roomId &&
                    _sessionState.value is FfiSessionState.Connected &&
                    !forceEnroll
                if (canUpgradeInPlace) {
                    clearPreviewSessionState()
                    _lastError.value = null
                    _activeRoomId.value = host.roomId
                    _activeHostName.value = host.hostName
                    lastAutoEnrollHost = host
                    autoReEnrollAttemptedForRoom = null
                    stopDirectoryWatch()
                    val targetIdx = targetMonitorIndex?.takeIf { it >= 0 }?.toUInt() ?: UInt.MAX_VALUE
                    val upgraded = runCatching {
                        ctrl.setSessionMode(
                            FfiSessionModeConfig(
                                mode = FfiSessionMode.INTERACTIVE,
                                maxBitrateKbps = 0u,
                                targetFps = 0u.toUByte(),
                                compositeDualMonitor = false,
                                targetMonitorIndex = targetIdx,
                            )
                        )
                    }.isSuccess
                    if (upgraded) {
                        pendingConnectMonitorIndex.set(null)
                        val (sinkToPush, cachedAudioCfg) = synchronized(audioSinkLock) {
                            audioSink to _audioConfig.value
                        }
                        if (sinkToPush != null && cachedAudioCfg != null) {
                            safeCallback("upgradePreviewAudioConfig") {
                                sinkToPush.onAudioConfig(cachedAudioCfg)
                            }
                        }
                        return@withLock
                    }
                } else {
                    clearPreviewSessionState()
                }
                executeConnectOnlineHostLocked(ctrl, cfg, host, deviceName, forceEnroll)
            }
        }
    }

    fun pairWithCodeAndConnect(
        relayConfig: FfiRelayConfig,
        roomId: String,
        pairingCode: String,
        deviceName: String = defaultDeviceName,
        hostIdPub: ByteArray? = null,
    ) {
        val startSessionGen = sessionOpGen.get()
        scope.launch {
            if (closed.get()) return@launch
            val ctrl = controller
            if (ctrl == null) {
                _lastError.value = "Controller not initialized"
                return@launch
            }
            try {
                _lastError.value = null
                _statusMessage.value = "Pairing with room $roomId..."
                val host = ctrl.pairWithCode(
                    relayConfig = relayConfig,
                    roomId = roomId.trim(),
                    pairingCode = pairingCode.trim(),
                    hostIdPub = hostIdPub,
                    deviceName = deviceName,
                )
                _pairedHosts.value = ctrl.listPairedHosts()
                sessionOpMutex.withLock {
                    if (closed.get() || sessionOpGen.get() != startSessionGen) return@withLock
                    stopDirectoryWatch()
                    lastAutoEnrollHost = null
                    autoReEnrollAttemptedForRoom = null
                    clearPreviewSessionState()
                    _activeRoomId.value = host.roomId
                    _statusMessage.value = "Paired ${host.roomId}, connecting..."
                    ctrl.connect(host.roomId)
                }
            } catch (t: CancellationException) {
                throw t
            } catch (t: Throwable) {
                if (!isSupersededConnectError(t)) {
                    _lastError.value = describeBridgeError(t, "Pairing failed")
                }
            }
        }
    }

    fun connect(roomId: String, overrideRelayConfig: FfiRelayConfig? = null) {
        pendingConnectMonitorIndex.set(null)
        _transitionSnapshot.value = _hostPreviews.value[roomId]?.bitmap
        sessionOpGen.incrementAndGet()
        scope.launch {
            sessionOpMutex.withLock {
                if (closed.get()) return@withLock
                val ctrl = controller
                if (ctrl == null) {
                    _lastError.value = "Controller not initialized"
                    return@withLock
                }
                try {
                    stopDirectoryWatch()
                    lastAutoEnrollHost = null
                    autoReEnrollAttemptedForRoom = null
                    clearPreviewSessionState()
                    _lastError.value = null
                    _activeRoomId.value = roomId
                    _statusMessage.value = "Connecting to $roomId..."
                    if (overrideRelayConfig != null) {
                        ctrl.connectWithRelayConfig(roomId, overrideRelayConfig)
                        _pairedHosts.value = ctrl.listPairedHosts()
                    } else {
                        ctrl.connect(roomId)
                    }
                } catch (t: CancellationException) {
                    throw t
                } catch (t: Throwable) {
                    if (!isSupersededConnectError(t)) {
                        _lastError.value = describeBridgeError(t, "Connect failed")
                    }
                }
            }
        }
    }

    fun reconnect() {
        sessionOpGen.incrementAndGet()
        scope.launch {
            sessionOpMutex.withLock {
                if (closed.get()) return@withLock
                val ctrl = controller ?: return@withLock
                try {
                    _lastError.value = null
                    runCatching { ctrl.clearRouteCache() }
                    ctrl.reconnect()
                } catch (t: CancellationException) {
                    throw t
                } catch (t: Throwable) {
                    if (!isSupersededConnectError(t)) {
                        _lastError.value = describeBridgeError(t, "Reconnect failed")
                    }
                }
            }
        }
    }

    fun disconnect() {
        pendingConnectMonitorIndex.set(null)
        sessionOpGen.incrementAndGet()
        scope.launch {
            sessionOpMutex.withLock {
                if (closed.get()) return@withLock
                try {
                    lastAutoEnrollHost = null
                    autoReEnrollAttemptedForRoom = null
                    clearPreviewSessionState()
                    _videoConfig.value = null
                    synchronized(audioSinkLock) {
                        _audioConfig.value = null
                    }
                    _transitionSnapshot.value = null
                    _monitors.value = emptyList()
                    _activeMonitorIndex.value = 0
                    emitHostLockState(
                        FfiHostLockState(
                            locked = false,
                            serviceReady = false,
                            statusHint = null,
                            uipiBlockedSeq = 0u,
                        )
                    )
                    controller?.disconnect()
                    _statusMessage.value = "Disconnected"
                } catch (t: CancellationException) {
                    throw t
                } catch (t: Throwable) {
                    Log.w(TAG, "Disconnect error: ${t.message}")
                }
            }
        }
    }

    fun removePairedHost(roomId: String) {
        scope.launch {
            val ctrl = controller ?: return@launch
            try {
                ctrl.removePairedHost(roomId)
                _pairedHosts.value = ctrl.listPairedHosts()
            } catch (t: Throwable) {
                _lastError.value = t.message ?: "Failed to remove host"
            }
        }
    }

    fun setTransportMode(mode: FfiTransportMode) {
        val persisted = if (mode == FfiTransportMode.NOISE_UDP) "udp" else "auto"
        _transportMode.value = mode
        prefs?.edit()?.putString(KEY_RELAY_PROTOCOL_MODE, persisted)?.apply()
        if (closed.get()) return
        scope.launch {
            val ctrl = controller ?: return@launch
            try {
                runCatching { ctrl.clearRouteCache() }
                ctrl.setTransportMode(mode)
                _transportMode.value = ctrl.transportMode()
                _lastError.value = null
            } catch (t: Throwable) {
                _lastError.value = t.message ?: "Failed to set transport mode"
            }
        }
    }

    fun setP2pEnabled(enabled: Boolean) {
        _p2pEnabled.value = enabled
        prefs?.edit()?.putBoolean(KEY_P2P_ENABLED, enabled)?.apply()
        if (closed.get()) return
        scope.launch {
            try {
                controller?.setP2pEnabled(enabled)
                _lastError.value = null
            } catch (t: Throwable) {
                Log.w(TAG, "setP2pEnabled($enabled) failed: ${t.message}")
                _lastError.value = t.message ?: "切换 P2P 直连失败"
            }
        }
    }

    fun setFecMode(mode: FfiFecMode) {
        _fecMode.value = mode
        val raw = when (mode) {
            FfiFecMode.AUTO -> "auto"
            FfiFecMode.ALWAYS -> "always"
            FfiFecMode.OFF -> "off"
        }
        prefs?.edit()?.putString(KEY_FEC_MODE, raw)?.apply()
        if (closed.get()) return
        scope.launch {
            try {
                controller?.setFecMode(mode)
                _lastError.value = null
            } catch (t: Throwable) {
                Log.w(TAG, "setFecMode($mode) failed: ${t.message}")
                _lastError.value = t.message ?: "切换 RS-FEC 模式失败"
            }
        }
    }

    fun selectSimplifiedNetworkMode(p2pDirect: Boolean) {
        _p2pEnabled.value = p2pDirect
        prefs?.edit()?.putBoolean(KEY_P2P_ENABLED, p2pDirect)?.apply()
        if (closed.get()) return
        scope.launch {
            val ctrl = controller ?: return@launch
            try {
                ctrl.setP2pEnabled(p2pDirect)
                _lastError.value = null
            } catch (t: Throwable) {
                Log.w(TAG, "selectSimplifiedNetworkMode($p2pDirect) failed: ${t.message}")
                _lastError.value = t.message ?: "切换网络模式失败"
            }
        }
    }

    fun onNetworkChanged() {
        if (closed.get()) return
        synchronized(networkChangedLock) {
            networkChangedJob?.cancel()
            networkChangedJob = scope.launch {
                delay(NETWORK_CHANGED_DEBOUNCE_MS)
                if (closed.get()) return@launch
                try {
                    controller?.notifyNetworkChanged()
                } catch (t: Throwable) {
                    if (t !is FfiException.NotConnected) {
                        Log.w(TAG, "notifyNetworkChanged failed: ${t.message}")
                    }
                }
            }
        }
    }

    fun refreshRelayGeoPolicy() {
        val cfg = _importedRelayConfig.value
        val ctrl = controller
        if (cfg == null) {
            geoPolicyGen.incrementAndGet()
            _relayGeoPolicy.value = RelayGeoPolicyUiState(
                loading = false,
                supported = false,
                status = null,
                error = "尚未配置个人 VPS 密钥",
            )
            return
        }
        if (ctrl == null || closed.get()) {
            _relayGeoPolicy.value = _relayGeoPolicy.value.copy(
                loading = false,
                error = "核心服务尚未就绪",
            )
            return
        }
        val gen = geoPolicyGen.incrementAndGet()
        _relayGeoPolicy.value = _relayGeoPolicy.value.copy(loading = true, error = null)
        scope.launch {
            try {
                val status = ctrl.fetchRelayGeoPolicy(cfg)
                if (geoPolicyGen.get() == gen && !closed.get()) {
                    _relayGeoPolicy.value = RelayGeoPolicyUiState(
                        loading = false,
                        supported = true,
                        status = status,
                        error = null,
                    )
                }
            } catch (t: CancellationException) {
                throw t
            } catch (t: Throwable) {
                if (geoPolicyGen.get() != gen || closed.get()) return@launch
                if (isUnsupportedGeoPolicyError(t)) {
                    _relayGeoPolicy.value = RelayGeoPolicyUiState(
                        loading = false,
                        supported = false,
                        status = null,
                        error = null,
                    )
                } else {
                    Log.w(TAG, "fetchRelayGeoPolicy failed: ${t.message}")
                    _relayGeoPolicy.value = _relayGeoPolicy.value.copy(
                        loading = false,
                        error = t.message ?: "当前中继暂不可达",
                    )
                }
            }
        }
    }

    fun updateRelayGeoPolicy(mode: FfiGeoPolicyMode) {
        val cfg = _importedRelayConfig.value
        val ctrl = controller
        if (cfg == null || ctrl == null || closed.get()) {
            geoPolicyGen.incrementAndGet()
            _relayGeoPolicy.value = RelayGeoPolicyUiState(
                loading = false,
                supported = false,
                status = null,
                error = "尚未配置个人 VPS 密钥",
            )
            return
        }
        val gen = geoPolicyGen.incrementAndGet()
        _relayGeoPolicy.value = _relayGeoPolicy.value.copy(loading = true, error = null)
        scope.launch {
            try {
                val updated = ctrl.setRelayGeoPolicy(cfg, mode)
                if (geoPolicyGen.get() == gen && !closed.get()) {
                    _relayGeoPolicy.value = RelayGeoPolicyUiState(
                        loading = false,
                        supported = true,
                        status = updated,
                        error = null,
                    )
                    _statusMessage.value = "已应用地域策略：${formatGeoPolicyEffectiveLabel(updated.effective)}"
                }
            } catch (t: CancellationException) {
                throw t
            } catch (t: Throwable) {
                if (geoPolicyGen.get() != gen || closed.get()) return@launch
                if (isUnsupportedGeoPolicyError(t)) {
                    _relayGeoPolicy.value = RelayGeoPolicyUiState(
                        loading = false,
                        supported = false,
                        status = null,
                        error = null,
                    )
                } else {
                    Log.w(TAG, "setRelayGeoPolicy($mode) failed: ${t.message}")
                    val errMsg = t.message ?: "更新地域策略失败"
                    _relayGeoPolicy.value = _relayGeoPolicy.value.copy(
                        loading = false,
                        error = errMsg,
                    )
                }
            }
        }
    }

    fun setTransportModeRaw(raw: Int) {
        scope.launch {
            val ctrl = controller ?: return@launch
            try {
                val parsed = uriParser.parseTransportMode(raw)
                ctrl.setTransportMode(parsed)
                _transportMode.value = ctrl.transportMode()
                _lastError.value = null
            } catch (t: Throwable) {
                _lastError.value = t.message ?: "Invalid transport mode"
            }
        }
    }

    fun setAllowInsecureLocal(allow: Boolean) {
        scope.launch {
            try {
                controller?.setAllowInsecureLocal(allow)
            } catch (t: Throwable) {
                _lastError.value = t.message
            }
        }
    }

    fun updateCapabilities(caps: FfiClientCapabilities) {
        scope.launch {
            try {
                controller?.setCapabilities(caps)
            } catch (t: Throwable) {
                Log.w(TAG, "setCapabilities failed: ${t.message}")
            }
        }
    }

    fun requestIdr(reason: FfiIdrReason) {
        enqueueSessionUrgentControl {
            controller?.requestIdr(reason)
        }
    }

    /** Clears cached transport route preferences (e.g. stale PreferWss after Wi-Fi/5G switch). */
    fun clearRouteCache() {
        if (closed.get()) return
        urgentControlChannel.trySend {
            controller?.clearRouteCache()
        }
    }

    /** Updates cached monitor state from UniFFI `SessionListener.onMonitorList(FfiMonitorList)`. */
    fun updateMonitorList(displays: List<RemoteDisplayInfo>, activeIndex: Int) {
        _monitors.value = displays
        _activeMonitorIndex.value = activeIndex.coerceAtLeast(0)
    }

    /** Queries remote monitors on the urgent control lane. */
    fun requestMonitorList() {
        enqueueSessionUrgentControl {
            controller?.requestMonitorList()
        }
    }

    /** Switches active capture monitor on the urgent control lane. */
    fun switchMonitor(monitorIndex: Int) {
        if (closed.get()) return
        val safeIndex = monitorIndex.coerceAtLeast(0)
        _activeMonitorIndex.value = safeIndex
        enqueueSessionUrgentControl {
            controller?.switchMonitor(safeIndex.toUInt())
        }
    }

    /** Sends an authenticated E2EE Windows system action (`LockScreen`, `Restart`, `Shutdown`, `UnlockScreen`). */
    fun sendSystemAction(action: FfiSystemAction) {
        enqueueSessionUrgentControl {
            try {
                val activeController = controller
                if (activeController == null) {
                    if (action is FfiSystemAction.UnlockScreen) {
                        emitHostLockStatusHint("发送解锁指令失败，请检查连接后重试")
                    }
                    return@enqueueSessionUrgentControl
                }
                activeController.sendSystemAction(action)
            } catch (t: Throwable) {
                if (action is FfiSystemAction.UnlockScreen) {
                    emitHostLockStatusHint("发送解锁指令失败，请检查连接后重试")
                }
                throw t
            }
        }
    }

    fun lockRemoteHost() = sendSystemAction(FfiSystemAction.LockScreen)

    fun restartRemoteHost() = sendSystemAction(FfiSystemAction.Restart)

    fun shutdownRemoteHost() = sendSystemAction(FfiSystemAction.Shutdown)

    fun queryHostLockState() = sendSystemAction(FfiSystemAction.QueryLockState)

    fun unlockRemoteHost(credential: String) {
        if (credential.isEmpty()) return
        if (credential.any { it == '\r' || it == '\n' || it == '\u0000' }) {
            emitHostLockStatusHint("解锁密码不能包含换行或非法控制字符")
            return
        }
        sendSystemAction(FfiSystemAction.UnlockScreen(credential))
    }

    fun sendMediaAck(lastDecodedSeq: UInt, decodeMs: UShort, recvQueueDepth: UShort) {
        ackChannel.trySend {
            controller?.sendMediaAck(lastDecodedSeq, decodeMs, recvQueueDepth)
        }
    }

    fun sendMouseMoveRel(dx: Int, dy: Int) {
        if (dx == 0 && dy == 0) return
        enqueueDroppableInput {
            controller?.sendMouseMoveRel(dx, dy)
        }
    }

    fun sendMouseMoveAbs(x: UShort, y: UShort) {
        enqueueDroppableInput {
            controller?.sendMouseMoveAbs(x, y)
        }
    }

    private fun cancelPendingClickUps() {
        synchronized(inputQueueLock) {
            for (pending in pendingClickUps.values) {
                pending.job.cancel()
            }
            pendingClickUps.clear()
        }
    }

    fun sendMouseButton(button: FfiMouseButton, pressed: Boolean) {
        if (closed.get()) return
        synchronized(inputQueueLock) {
            if (closed.get()) return
            val pending = pendingClickUps.remove(button)
            if (pending != null) {
                pending.job.cancel()
                if (pressed) {
                    reliableInputQueue.addLast(
                        SequencedTask(nextInputSeq++) {
                            controller?.sendMouseButton(button, false)
                        }
                    )
                }
            }
            reliableInputQueue.addLast(
                SequencedTask(nextInputSeq++) {
                    controller?.sendMouseButton(button, pressed)
                }
            )
        }
        inputWakeChannel.trySend(Unit)
    }

    /**
     * Emits a crisp non-blocking sequential button click (`DOWN` -> hold -> `UP`) using the
     * reliable input lane without stalling `requestIdr`, moves, or touches during the hold window.
     *
     * Any pending delayed `UP` for [button] is cancelled and flushed synchronously before issuing the
     * new `DOWN` so rapid double-clicks or presses never scramble `DOWN -> UP` ordering. Passing
     * [holdMs] <= 0 enqueues `DOWN -> UP` synchronously without spawning a delayed coroutine.
     */
    fun sendMouseClick(button: FfiMouseButton, holdMs: Long = 20L) {
        if (closed.get()) return
        var jobToStart: Job? = null
        synchronized(inputQueueLock) {
            if (closed.get()) return
            val pending = pendingClickUps.remove(button)
            if (pending != null) {
                pending.job.cancel()
                reliableInputQueue.addLast(
                    SequencedTask(nextInputSeq++) {
                        controller?.sendMouseButton(button, false)
                    }
                )
            }
            reliableInputQueue.addLast(
                SequencedTask(nextInputSeq++) {
                    controller?.sendMouseButton(button, true)
                }
            )
            if (holdMs <= 0L) {
                reliableInputQueue.addLast(
                    SequencedTask(nextInputSeq++) {
                        controller?.sendMouseButton(button, false)
                    }
                )
            } else {
                val clickId = nextClickId++
                val job = scope.launch(start = CoroutineStart.LAZY) {
                    delay(holdMs)
                    var shouldWake = false
                    synchronized(inputQueueLock) {
                        val current = pendingClickUps[button]
                        if (current != null && current.id == clickId) {
                            pendingClickUps.remove(button)
                            if (!closed.get()) {
                                reliableInputQueue.addLast(
                                    SequencedTask(nextInputSeq++) {
                                        controller?.sendMouseButton(button, false)
                                    }
                                )
                                shouldWake = true
                            }
                        }
                    }
                    if (shouldWake) {
                        inputWakeChannel.trySend(Unit)
                    }
                }
                pendingClickUps[button] = PendingClickUp(clickId, job)
                jobToStart = job
            }
        }
        inputWakeChannel.trySend(Unit)
        jobToStart?.start()
    }

    fun sendMouseWheel(dx: Short, dy: Short) {
        if (dx.toInt() == 0 && dy.toInt() == 0) return
        enqueueDroppableInput {
            controller?.sendMouseWheel(dx, dy)
        }
    }

    fun sendTouchEvent(points: List<FfiTouchPoint>) {
        if (points.isEmpty()) return
        val capped = if (points.size > 10) points.take(10) else points
        val hasLifecyclePhase = capped.any { it.phase != FfiTouchPhase.MOVE }
        if (hasLifecyclePhase) {
            enqueueReliableInput {
                controller?.sendTouchEvent(capped)
            }
        } else {
            enqueueDroppableInput {
                controller?.sendTouchEvent(capped)
            }
        }
    }

    fun sendKeyEvent(scancode: UShort, vk: UShort, pressed: Boolean, modifiers: UByte) {
        enqueueReliableInput {
            controller?.sendKeyEvent(scancode, vk, pressed, modifiers)
        }
    }

    fun sendUnicodeText(text: String) {
        if (text.isEmpty()) return
        enqueueReliableInput {
            controller?.sendUnicodeText(text)
        }
    }

    fun sendClipboard(seqHash: ULong, text: String): Boolean {
        if (closed.get() || _sessionState.value !is FfiSessionState.Connected) return false
        val ctrl = controller ?: return false
        return clipboardChannel.trySend {
            ctrl.sendClipboard(seqHash, text)
        }.isSuccess
    }

    fun sendDisplayConfig(config: FfiDisplayConfig) {
        enqueueSessionUrgentControl {
            controller?.sendDisplayConfig(config)
        }
    }

    fun sendQualityConfig(config: FfiQualityConfig) {
        enqueueSessionUrgentControl {
            controller?.sendQualityConfig(config)
        }
    }

    fun clearError() {
        _lastError.value = null
    }

    override fun close() {
        if (!closed.compareAndSet(false, true)) return
        // Detach DirectVideoPullThread before tearing down the native queue handle
        runCatching { directPullDetachHook?.invoke() }
        synchronized(directPullLock) {
            directVideoPullEnabled.set(false)
            _directVideoQueueHandle.value = 0L
        }
        stopDirectoryWatch()
        pendingPreviews.clear()
        synchronized(networkChangedLock) {
            networkChangedJob?.cancel()
            networkChangedJob = null
        }
        val ctrl = synchronized(controllerLifecycleLock) {
            controllerRef.getAndSet(null)
        }
        synchronized(inputQueueLock) {
            for (pending in pendingClickUps.values) {
                pending.job.cancel()
            }
            pendingClickUps.clear()
            reliableInputQueue.clear()
            droppableInputQueue.clear()
        }
        urgentControlChannel.close()
        clipboardChannel.close()
        inputWakeChannel.close()
        ackChannel.close()
        scope.cancel()
        if (ctrl != null) {
            cleanupControllerAsync(ctrl)
        }
    }

    private fun cleanupControllerAsync(ctrl: SessionControllerInterface) {
        cleanupExecutor.execute {
            try {
                ctrl.disconnect()
            } catch (_: Throwable) {
            }
            try {
                if (ctrl is AutoCloseable) {
                    ctrl.close()
                }
            } catch (t: Throwable) {
                Log.w(TAG, "Error closing SessionController: ${t.message}")
            }
        }
    }

    private inline fun safeCallback(name: String, block: () -> Unit) {
        try {
            block()
        } catch (t: Throwable) {
            Log.e(TAG, "Exception inside SessionListener.$name suppressed", t)
        }
    }

    fun detectHardwareHevcSupport(): Boolean = runCatching {
        val list = MediaCodecList(MediaCodecList.REGULAR_CODECS)
        list.codecInfos.any { info ->
            if (info.isEncoder) return@any false
            if (Build.VERSION.SDK_INT >= 29 &&
                (info.isAlias || !info.isHardwareAccelerated || info.isSoftwareOnly)
            ) {
                return@any false
            }
            val supportsHevc = info.supportedTypes.any {
                it.equals(MediaFormat.MIMETYPE_VIDEO_HEVC, ignoreCase = true)
            }
            if (!supportsHevc) return@any false
            if (Build.VERSION.SDK_INT < 29) {
                val lower = info.name.lowercase()
                if (lower.startsWith("omx.google.") ||
                    lower.startsWith("c2.android.") ||
                    lower.contains("swvdec") ||
                    lower.contains("ffmpeg")
                ) {
                    return@any false
                }
            }
            val caps = runCatching {
                info.getCapabilitiesForType(MediaFormat.MIMETYPE_VIDEO_HEVC)
            }.getOrNull() ?: return@any false
            val vc = caps.videoCapabilities ?: return@any false
            vc.areSizeAndRateSupported(1920, 1080, 60.0)
        }
    }.getOrDefault(false)

    fun defaultCapabilities(
        width: Int = 1920,
        height: Int = 1080,
        refreshHz: Int = 60,
        dpi: Int = 320,
        supportedCodecs: List<FfiVideoCodec>? = null,
    ): FfiClientCapabilities {
        val codecs = supportedCodecs ?: if (detectHardwareHevcSupport()) {
            listOf(FfiVideoCodec.HEVC, FfiVideoCodec.H264)
        } else {
            listOf(FfiVideoCodec.H264)
        }
        return FfiClientCapabilities(
            supportedCodecs = codecs,
            screenWidth = width.coerceIn(1, 65535).toUShort(),
            screenHeight = height.coerceIn(1, 65535).toUShort(),
            refreshHz = refreshHz.coerceIn(1, 255).toUByte(),
            dpi = dpi.coerceIn(1, 65535).toUShort(),
        )
    }
}
