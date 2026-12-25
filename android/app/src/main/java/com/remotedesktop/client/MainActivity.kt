package com.remotedesktop.client

import android.content.Context
import android.content.Intent
import android.content.pm.ActivityInfo
import android.content.res.Configuration
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.os.Build
import android.os.Bundle
import android.os.SystemClock
import android.util.Log
import android.view.KeyEvent
import android.view.ViewConfiguration
import android.view.WindowManager
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import androidx.lifecycle.lifecycleScope
import com.remotedesktop.client.bridge.AudioEventSink
import com.remotedesktop.client.bridge.CursorEventSink
import com.remotedesktop.client.bridge.NativeVideoPull
import com.remotedesktop.client.bridge.RustBridge
import com.remotedesktop.client.bridge.VideoEventSink
import com.remotedesktop.client.cursor.CursorStateModel
import com.remotedesktop.client.input.TouchEngine
import com.remotedesktop.client.input.TouchFeedbackEvent
import com.remotedesktop.client.input.TouchInputDispatcher
import com.remotedesktop.client.input.ViewportTransform
import com.remotedesktop.client.media.AudioPipeline
import com.remotedesktop.client.media.MediaFeedbackListener
import com.remotedesktop.client.media.MediaPipeline
import com.remotedesktop.client.ui.AndroidClipboardBridge
import com.remotedesktop.client.ui.AndroidKeyMapper
import com.remotedesktop.client.ui.AppPreferences
import com.remotedesktop.client.ui.KeyEventSender
import com.remotedesktop.client.ui.RemoteDesktopApp
import com.remotedesktop.client.ui.StickyModifierTracker
import com.remotedesktop.client.ui.formatHistoryTransportLabel
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asSharedFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.launch
import kotlin.math.roundToInt
import uniffi.core_client_ffi.FfiAudioConfig
import uniffi.core_client_ffi.FfiAudioFrame
import uniffi.core_client_ffi.FfiCursorImage
import uniffi.core_client_ffi.FfiCursorState
import uniffi.core_client_ffi.FfiDirectPathKind
import uniffi.core_client_ffi.FfiIdrReason
import uniffi.core_client_ffi.FfiMouseButton
import uniffi.core_client_ffi.FfiSessionState
import uniffi.core_client_ffi.FfiSessionStats
import uniffi.core_client_ffi.FfiTouchPoint
import uniffi.core_client_ffi.FfiTransportKind
import uniffi.core_client_ffi.FfiVideoCodec
import uniffi.core_client_ffi.FfiVideoConfig
import uniffi.core_client_ffi.FfiVideoFrame

internal class NetworkHandoverTracker {
    private val lock = Any()
    private var callbackRegisteredElapsedMs = 0L
    private var lastNetworkHandle: Long? = null
    private var lastLinkAddressesHash: Int? = null

    fun computeLinkAddressesHash(linkProperties: LinkProperties?): Int? {
        if (linkProperties == null) return null
        return linkProperties.linkAddresses.map { it.toString() }.sorted().hashCode()
    }

    fun onCallbackRegistered(
        nowElapsedMs: Long,
        newHandle: Long?,
        newHash: Int?,
    ): Boolean = synchronized(lock) {
        val prevHandle = lastNetworkHandle
        val prevHash = lastLinkAddressesHash
        callbackRegisteredElapsedMs = nowElapsedMs
        lastNetworkHandle = newHandle
        lastLinkAddressesHash = newHash
        prevHandle != null && (
            (newHandle != null && newHandle != prevHandle) ||
                (prevHash != null && newHash != null && prevHash != newHash)
            )
    }

    fun onCallbackEvent(
        nowElapsedMs: Long,
        handle: Long,
        linkHash: Int?,
    ): Boolean = synchronized(lock) {
        val prevHandle = lastNetworkHandle
        val prevHash = lastLinkAddressesHash
        lastNetworkHandle = handle
        if (linkHash != null) {
            lastLinkAddressesHash = linkHash
        } else if (prevHandle != handle) {
            lastLinkAddressesHash = null
        }
        val initialStickyWithoutActiveNet =
            prevHandle == null && (nowElapsedMs - callbackRegisteredElapsedMs) < 250L
        val handleChanged = prevHandle != null && prevHandle != handle
        val addrChanged = prevHandle == handle && prevHash != null && linkHash != null && prevHash != linkHash
        val becameOnlineAfterStartup = prevHandle == null && !initialStickyWithoutActiveNet
        handleChanged || addrChanged || becameOnlineAfterStartup
    }
}

internal object DeepLinkIntentGuard {
    fun isSupportedDeepLink(uri: String?): Boolean {
        val trimmed = uri?.trim().orEmpty()
        return trimmed.startsWith("rp-pair://") ||
            trimmed.startsWith("rp-udp://") ||
            trimmed.startsWith("rp-cfg://")
    }

    /**
     * Captures a supported deep-link URI only on fresh launches (`isFreshCreation == true`)
     * and strips `intent.data = null` so Activity recreation can never replay an old URI.
     */
    fun consumeDeepLinkIntent(intent: Intent?, isFreshCreation: Boolean): String? {
        if (intent == null) return null
        val raw = intent.dataString?.trim()
        val supported = isSupportedDeepLink(raw)
        if (supported) {
            intent.data = null
        }
        return if (isFreshCreation && supported) raw else null
    }
}

/**
 * Decouples system-bar immersive hiding from initial session orientation locking so
 * `onWindowFocusChanged(true)` never overrides a user's manual `toggleScreenOrientation()`.
 */
internal class SessionOrientationController {
    var sessionActive: Boolean = false
        private set
    var userOverriddenOrientation: Int? = null
        private set
    var isMultiWindow: Boolean = false
        private set

    fun onSessionActiveChanged(
        active: Boolean,
        autoLandscape: Boolean,
        isMultiWindow: Boolean = this.isMultiWindow,
    ): Int? {
        this.isMultiWindow = isMultiWindow
        if (!active) {
            sessionActive = false
            userOverriddenOrientation = null
            return if (isMultiWindow) {
                ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED
            } else {
                ActivityInfo.SCREEN_ORIENTATION_PORTRAIT
            }
        }
        val wasActive = sessionActive
        sessionActive = true
        if (!wasActive) {
            userOverriddenOrientation = null
        }
        if (isMultiWindow) {
            return ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED
        }
        if (wasActive && userOverriddenOrientation != null) {
            return null
        }
        return if (autoLandscape) {
            ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE
        } else {
            ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED
        }
    }

    fun onMultiWindowModeChanged(inMultiWindow: Boolean, autoLandscape: Boolean): Int? {
        this.isMultiWindow = inMultiWindow
        if (inMultiWindow) {
            return ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED
        }
        if (!sessionActive) {
            return ActivityInfo.SCREEN_ORIENTATION_PORTRAIT
        }
        return userOverriddenOrientation
            ?: if (autoLandscape) {
                ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE
            } else {
                ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED
            }
    }

    fun onUserToggleOrientation(isCurrentlyLandscape: Boolean): Int {
        val next = if (isCurrentlyLandscape) {
            ActivityInfo.SCREEN_ORIENTATION_PORTRAIT
        } else {
            ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE
        }
        if (sessionActive) {
            userOverriddenOrientation = next
        }
        return next
    }

    fun shouldReapplyImmersiveSystemBarsOnFocus(): Boolean = sessionActive && !isMultiWindow
}

internal data class DisplayModeCandidate(
    val modeId: Int,
    val width: Int,
    val height: Int,
    val refreshRate: Float,
)

internal object DisplayRefreshRateHelper {
    fun detectMaxRefreshHz(supportedRefreshRates: List<Float>, fallbackHz: Float): Int {
        val bestSupported = supportedRefreshRates
            .filter { it.isFinite() && it > 0f }
            .maxOrNull()
        val best = bestSupported ?: if (fallbackHz.isFinite() && fallbackHz > 0f) fallbackHz else 60f
        return best.roundToInt().coerceIn(60, 240)
    }

    /**
     * Picks the best display mode matching `(currentWidth, currentHeight)` for `targetFps`:
     * prefers the lowest refresh rate `>= targetFps` that is a near-integer multiple of `targetFps`
     * (within `2.5 Hz`, e.g., 120Hz for 120fps, 90Hz for 90fps, 60Hz or 120Hz for 60fps), falling
     * back to the highest refresh rate mode at that resolution.
     */
    fun selectBestModeId(
        modes: List<DisplayModeCandidate>,
        currentWidth: Int,
        currentHeight: Int,
        targetFps: Int,
    ): Int? {
        if (modes.isEmpty() || targetFps <= 0) return null
        val sameRes = if (currentWidth > 0 && currentHeight > 0) {
            modes.filter { it.width == currentWidth && it.height == currentHeight }
                .ifEmpty { modes }
        } else {
            modes
        }
        val valid = sameRes.filter { it.refreshRate.isFinite() && it.refreshRate > 0f }
        if (valid.isEmpty()) return null
        val target = targetFps.toFloat()
        val exactOrMultiple = valid
            .filter { candidate ->
                val hz = candidate.refreshRate
                if (hz + 2.5f < target) return@filter false
                val ratio = hz / target
                kotlin.math.abs(ratio - ratio.roundToInt()) * target <= 2.5f
            }
            .minByOrNull { it.refreshRate }
        return (exactOrMultiple ?: valid.maxByOrNull { it.refreshRate })?.modeId
    }
}

class MainActivity : ComponentActivity() {

    private lateinit var rustBridge: RustBridge
    private lateinit var mediaPipeline: MediaPipeline
    private lateinit var audioPipeline: AudioPipeline
    private lateinit var cursorModel: CursorStateModel
    private lateinit var touchEngine: TouchEngine
    private lateinit var clipboardBridge: AndroidClipboardBridge
    private lateinit var appPreferences: AppPreferences
    private lateinit var stickyModifierTracker: StickyModifierTracker

    private val touchFeedbackFlow = MutableSharedFlow<TouchFeedbackEvent>(extraBufferCapacity = 16)
    private val decodedVideoSizeFlow = MutableStateFlow<Pair<Int, Int>?>(null)
    private var isLandscapeUi by mutableStateOf(false)
    private var isInMultiWindowModeUi by mutableStateOf(false)
    private var lastAutoLandscape: Boolean = true
    private var maxDisplayRefreshHz by mutableStateOf(60)
    private var desiredSessionFps: Int = 60
    private var isSessionActiveForRefresh: Boolean = false
    private var isActivityForeground: Boolean = false
    private var pendingDeepLinkUri by mutableStateOf<String?>(null)
    private var activeHistoryEntryId: Long? = null
    private var activeSessionStartElapsedMs: Long = 0L
    private val orientationController = SessionOrientationController()
    private var keepScreenOnTimeoutJob: Job? = null

    private val networkCallbackLock = Any()
    private var connectivityManager: ConnectivityManager? = null
    private var networkCallbackRegistered = false
    private val networkHandoverTracker = NetworkHandoverTracker()

    private val defaultNetworkCallback = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) {
            handleNetworkCallbackChange(network.networkHandle, linkHash = null)
        }

        override fun onLinkPropertiesChanged(network: Network, linkProperties: LinkProperties) {
            val linkHash = networkHandoverTracker.computeLinkAddressesHash(linkProperties)
            handleNetworkCallbackChange(network.networkHandle, linkHash)
        }
    }

    private fun handleNetworkCallbackChange(handle: Long, linkHash: Int?) {
        if (networkHandoverTracker.onCallbackEvent(SystemClock.elapsedRealtime(), handle, linkHash)) {
            rustBridge.onNetworkChanged()
        }
    }

    private fun registerNetworkCallback() {
        val changedInBackground = synchronized(networkCallbackLock) {
            if (networkCallbackRegistered) return
            val cm = connectivityManager ?: (getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager)?.also {
                connectivityManager = it
            } ?: return
            val activeNet = runCatching { cm.activeNetwork }.getOrNull()
            val newHandle = activeNet?.networkHandle
            val newHash = activeNet?.let { net ->
                runCatching { networkHandoverTracker.computeLinkAddressesHash(cm.getLinkProperties(net)) }.getOrNull()
            }
            val changed = networkHandoverTracker.onCallbackRegistered(
                nowElapsedMs = SystemClock.elapsedRealtime(),
                newHandle = newHandle,
                newHash = newHash,
            )
            try {
                cm.registerDefaultNetworkCallback(defaultNetworkCallback)
                networkCallbackRegistered = true
            } catch (t: Throwable) {
                Log.w("MainActivity", "Failed to register network callback: ${t.message}")
            }
            changed
        }
        if (changedInBackground) {
            rustBridge.onNetworkChanged()
        }
    }

    private fun unregisterNetworkCallback() {
        synchronized(networkCallbackLock) {
            if (!networkCallbackRegistered) return
            try {
                connectivityManager?.unregisterNetworkCallback(defaultNetworkCallback)
            } catch (_: Throwable) {
            } finally {
                networkCallbackRegistered = false
            }
        }
    }

    private fun isInteractiveSessionConnected(): Boolean =
        rustBridge.sessionState.value is FfiSessionState.Connected &&
            !rustBridge.isPreviewSession.value &&
            !rustBridge.silentActionInProgress.value

    private fun syncAudioMuteState() {
        audioPipeline.setMuted(!isActivityForeground || !appPreferences.settings.value.enableRemoteAudio)
    }

    private val pendingClipboardPushRunnable = Runnable {
        if (!isDestroyed && hasWindowFocus() && isInteractiveSessionConnected() &&
            appPreferences.settings.value.autoClipboardSync
        ) {
            clipboardBridge.pushLocalClipboardIfChanged()
        }
    }

    private val keyEventSender by lazy {
        object : KeyEventSender {
            override fun sendKeyEvent(scancode: UShort, vk: UShort, pressed: Boolean, modifiers: UByte) {
                rustBridge.sendKeyEvent(scancode, vk, pressed, modifiers)
            }

            override fun sendUnicodeText(text: String) {
                rustBridge.sendUnicodeText(text)
            }
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
            window.attributes = window.attributes.apply {
                layoutInDisplayCutoutMode = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                    WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_ALWAYS
                } else {
                    WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES
                }
            }
        }
        isLandscapeUi = resources.configuration.orientation == Configuration.ORIENTATION_LANDSCAPE
        isInMultiWindowModeUi = isInMultiWindowMode

        rustBridge = RustBridge(
            prefs = getSharedPreferences("relay_desktop_core_prefs", Context.MODE_PRIVATE),
        )
        com.remotedesktop.client.host.AndroidHostManager.init(applicationContext)
        cursorModel = CursorStateModel()
        appPreferences = AppPreferences(this)
        stickyModifierTracker = StickyModifierTracker(keyEventSender)

        val dm = resources.displayMetrics
        val scaledTouchSlopPx = maxOf(
            ViewConfiguration.get(this).scaledTouchSlop * 1.25f,
            dm.density * 14f,
        )

        mediaPipeline = MediaPipeline(
            feedback = object : MediaFeedbackListener {
                override fun requestIdr(reason: FfiIdrReason) {
                    rustBridge.requestIdr(reason)
                }

                override fun sendMediaAck(lastDecodedSeq: UInt, decodeMs: UShort, recvQueueDepth: UShort) {
                    rustBridge.sendMediaAck(lastDecodedSeq, decodeMs, recvQueueDepth)
                }
            }
        )
        rustBridge.setDirectPullDetachHook { mediaPipeline.detachDirectPull() }
        audioPipeline = AudioPipeline().apply {
            setMuted(!appPreferences.settings.value.enableRemoteAudio)
        }

        touchEngine = TouchEngine(
            dispatcher = object : TouchInputDispatcher {
                override fun sendMouseMoveRel(dx: Int, dy: Int) {
                    rustBridge.sendMouseMoveRel(dx, dy)
                }

                override fun sendMouseMoveAbs(x: UShort, y: UShort) {
                    rustBridge.sendMouseMoveAbs(x, y)
                }

                override fun sendMouseButton(button: FfiMouseButton, pressed: Boolean) {
                    rustBridge.sendMouseButton(button, pressed)
                }

                override fun sendMouseClick(button: FfiMouseButton) {
                    rustBridge.sendMouseClick(button)
                }

                override fun sendMouseClickImmediate(button: FfiMouseButton) {
                    rustBridge.sendMouseClick(button, holdMs = 0L)
                }

                override fun sendMouseWheel(dx: Short, dy: Short) {
                    rustBridge.sendMouseWheel(dx, dy)
                }

                override fun sendTouchEvent(points: List<FfiTouchPoint>) {
                    rustBridge.sendTouchEvent(points)
                }

                override fun onLocalCursorDelta(dxNorm: Float, dyNorm: Float) {
                    cursorModel.applyLocalDelta(dxNorm, dyNorm)
                }

                override fun onLocalCursorAbs(normX: Float, normY: Float) {
                    cursorModel.applyLocalAbsolute(normX, normY)
                }

                override fun getLocalCursorNormalized(): Pair<Float, Float> {
                    return cursorModel.currentNormalizedPos()
                }

                override fun onViewportTransformChanged(transform: ViewportTransform) {
                    // Cursor overlay reads latest transform on Choreographer draw
                }

                override fun onTouchFeedback(event: TouchFeedbackEvent) {
                    touchFeedbackFlow.tryEmit(event)
                }
            },
            touchSlopPx = scaledTouchSlopPx,
            density = dm.density,
        )

        touchEngine.setInputMode(appPreferences.settings.value.defaultInputMode)
        touchEngine.updateSettings(appPreferences.settings.value.toTouchSettings())

        clipboardBridge = AndroidClipboardBridge(
            context = this,
            canSend = { !isDestroyed && hasWindowFocus() && isInteractiveSessionConnected() },
            canAutoSend = { appPreferences.settings.value.autoClipboardSync },
            sendClipboardChecked = { seqHash, text -> rustBridge.sendClipboard(seqHash, text) },
        )

        rustBridge.attachVideoSink(object : VideoEventSink {
            override fun onVideoConfig(config: FfiVideoConfig) {
                mediaPipeline.onVideoConfig(config)
            }

            override fun onVideoFrame(frame: FfiVideoFrame) {
                mediaPipeline.onVideoFrame(frame)
            }

            override fun onSessionStateTransition(state: FfiSessionState) {
                val connected = state is FfiSessionState.Connected
                mediaPipeline.setSessionConnected(connected)
                if (state is FfiSessionState.Connecting ||
                    state is FfiSessionState.Reconnecting ||
                    state is FfiSessionState.Disconnected ||
                    state is FfiSessionState.Failed ||
                    state is FfiSessionState.Replaced ||
                    state is FfiSessionState.AuthRejected
                ) {
                    mediaPipeline.resetSession()
                    audioPipeline.resetSession()
                    decodedVideoSizeFlow.value = null
                }
            }

            override fun onStatsUpdated(stats: FfiSessionStats) {
                mediaPipeline.updateEwmaRttMs(stats.ewmaRttMs)
                cursorModel.updateEwmaRttMs(stats.ewmaRttMs)
            }
        })

        rustBridge.attachAudioSink(object : AudioEventSink {
            override fun onAudioConfig(config: FfiAudioConfig) {
                audioPipeline.onAudioConfig(config)
            }

            override fun onAudioFrame(frame: FfiAudioFrame) {
                audioPipeline.onAudioFrame(frame)
            }
        })

        rustBridge.attachCursorSink(object : CursorEventSink {
            override fun onCursorState(state: FfiCursorState) {
                cursorModel.onCursorState(state)
            }

            override fun onCursorImage(image: FfiCursorImage) {
                cursorModel.onCursorImage(image)
            }
        })

        mediaPipeline.setOnVideoSizeChangedListener { w, h ->
            if (w > 0 && h > 0) {
                decodedVideoSizeFlow.value = w to h
            }
        }

        lifecycleScope.launch {
            rustBridge.inboundClipboard.collect { evt ->
                if (isInteractiveSessionConnected()) {
                    clipboardBridge.applyInboundFromHost(evt.seqHash, evt.text)
                }
            }
        }

        lifecycleScope.launch {
            combine(
                rustBridge.sessionState,
                rustBridge.isPreviewSession,
                rustBridge.silentActionInProgress,
            ) { state, isPreview, silentAction ->
                Triple(state, isPreview, silentAction)
            }.collect { (state, isPreview, silentAction) ->
                if (isPreview || silentAction) {
                    updateKeepScreenOn(FfiSessionState.Disconnected)
                    return@collect
                }
                updateKeepScreenOn(state)
                if (state is FfiSessionState.Connected) {
                    val room = rustBridge.activeRoomId.value.orEmpty()
                    val name = rustBridge.activeHostName.value ?: room
                    val txLabel = formatHistoryTransportLabel(state.transport, rustBridge.stats.value.directPath)
                    if (activeHistoryEntryId == null) {
                        if (room.isNotBlank()) {
                            val id = appPreferences.recordConnection(room, name, txLabel)
                            if (id > 0L) {
                                activeHistoryEntryId = id
                                activeSessionStartElapsedMs = SystemClock.elapsedRealtime()
                            }
                        }
                    } else if (txLabel.isNotBlank()) {
                        appPreferences.updateConnectionMetadata(
                            entryId = activeHistoryEntryId!!,
                            transportLabel = txLabel,
                        )
                    }
                    if (hasWindowFocus() && appPreferences.settings.value.autoClipboardSync) {
                        clipboardBridge.pushLocalClipboardIfChanged()
                    }
                } else if (state is FfiSessionState.Reconnecting ||
                    state is FfiSessionState.Disconnected ||
                    state is FfiSessionState.Failed ||
                    state is FfiSessionState.Replaced ||
                    state is FfiSessionState.AuthRejected
                ) {
                    cancelPendingClipboardPush()
                    stickyModifierTracker.releaseAll()
                    touchEngine.cancelAllActiveInputs()
                    if (state !is FfiSessionState.Reconnecting) {
                        finalizeActiveHistoryEntry()
                        decodedVideoSizeFlow.value = null
                        clipboardBridge.guard.reset()
                        cursorModel.resetForNewSession()
                    }
                }
            }
        }

        lifecycleScope.launch {
            rustBridge.stats.collect { st ->
                val entryId = activeHistoryEntryId ?: return@collect
                val activeState = rustBridge.sessionState.value as? FfiSessionState.Connected ?: return@collect
                val txLabel = formatHistoryTransportLabel(activeState.transport, st.directPath)
                if (txLabel.isNotBlank()) {
                    appPreferences.updateConnectionMetadata(entryId = entryId, transportLabel = txLabel)
                }
            }
        }

        val displayInfo = queryDisplayRefreshRates()
        maxDisplayRefreshHz = displayInfo.maxHz

        val caps = rustBridge.defaultCapabilities(
            width = dm.widthPixels,
            height = dm.heightPixels,
            refreshHz = maxDisplayRefreshHz,
            dpi = dm.densityDpi,
        )

        lifecycleScope.launch {
            appPreferences.settings.collect {
                syncAudioMuteState()
            }
        }

        lifecycleScope.launch {
            rustBridge.directVideoQueueHandle.collect { handle ->
                if (handle > 0L && NativeVideoPull.isAvailable) {
                    mediaPipeline.attachDirectPull(
                        queueHandle = handle,
                        pollFn = NativeVideoPull::nativePollFrame,
                        onFatalError = { rustBridge.enableDirectVideoPull(false) },
                    )
                } else {
                    mediaPipeline.detachDirectPull()
                }
            }
        }

        if (NativeVideoPull.isAvailable) {
            rustBridge.enableDirectVideoPull(true)
        }
        rustBridge.initialize(
            storageDir = filesDir.absolutePath,
            capabilities = caps,
            deviceName = "Android-${Build.MODEL ?: "Client"}",
        )
        mediaPipeline.start()

        captureViewIntent(intent, isFreshCreation = savedInstanceState == null)

        setContent {
            RemoteDesktopApp(
                rustBridge = rustBridge,
                mediaPipeline = mediaPipeline,
                cursorModel = cursorModel,
                touchEngine = touchEngine,
                appPreferences = appPreferences,
                touchFeedbackEvents = touchFeedbackFlow.asSharedFlow(),
                decodedVideoSizeFlow = decodedVideoSizeFlow.asStateFlow(),
                isLandscape = isLandscapeUi,
                isInMultiWindowMode = isInMultiWindowModeUi,
                maxDisplayRefreshHz = maxDisplayRefreshHz,
                onTargetFpsChanged = { fps ->
                    desiredSessionFps = fps.coerceIn(1, 240)
                    if (isSessionActiveForRefresh) {
                        applyPreferredDisplayRefreshRate(true, desiredSessionFps)
                    }
                },
                onToggleOrientation = { toggleScreenOrientation() },
                onSessionActiveChanged = { active, autoLandscape ->
                    applyImmersiveMode(active, autoLandscape)
                },
                onPushClipboard = { clipboardBridge.pushLocalClipboardIfChanged() },
                stickyModifierTracker = stickyModifierTracker,
                pendingDeepLinkUri = pendingDeepLinkUri,
                onDismissPendingDeepLink = { pendingDeepLinkUri = null },
            )
        }
    }

    private fun toggleScreenOrientation() {
        requestedOrientation = orientationController.onUserToggleOrientation(isLandscapeUi)
    }

    private fun cancelPendingClipboardPush() {
        window?.decorView?.removeCallbacks(pendingClipboardPushRunnable)
    }

    private fun updateKeepScreenOn(state: FfiSessionState) {
        when (state) {
            is FfiSessionState.Connected,
            is FfiSessionState.Connecting,
            is FfiSessionState.WaitingForPeer,
            is FfiSessionState.Authenticating,
            is FfiSessionState.Pairing -> {
                keepScreenOnTimeoutJob?.cancel()
                keepScreenOnTimeoutJob = null
                window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
            }

            is FfiSessionState.Reconnecting -> {
                if (keepScreenOnTimeoutJob?.isActive != true) {
                    window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
                    keepScreenOnTimeoutJob = lifecycleScope.launch {
                        delay(15_000L)
                        if (!isDestroyed && rustBridge.sessionState.value is FfiSessionState.Reconnecting) {
                            window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
                        }
                    }
                }
            }

            is FfiSessionState.Disconnected,
            is FfiSessionState.Failed,
            is FfiSessionState.Replaced,
            is FfiSessionState.AuthRejected -> {
                keepScreenOnTimeoutJob?.cancel()
                keepScreenOnTimeoutJob = null
                window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
            }
        }
    }

    private fun applySystemBarsImmersive(enabled: Boolean) {
        val controller = WindowCompat.getInsetsController(window, window.decorView)
        if (enabled) {
            controller.systemBarsBehavior =
                WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
            controller.hide(WindowInsetsCompat.Type.systemBars())
        } else {
            controller.show(WindowInsetsCompat.Type.systemBars())
        }
    }

    private data class DisplayRefreshSnapshot(
        val maxHz: Int,
        val currentWidth: Int,
        val currentHeight: Int,
        val modes: List<DisplayModeCandidate>,
    )

    private fun queryDisplayRefreshRates(): DisplayRefreshSnapshot {
        val activeDisplay = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            display
        } else {
            @Suppress("DEPRECATION")
            windowManager.defaultDisplay
        } ?: return DisplayRefreshSnapshot(60, 0, 0, emptyList())
        val fallbackHz = activeDisplay.refreshRate
        val supported = runCatching { activeDisplay.supportedModes }.getOrNull().orEmpty()
        val curMode = runCatching { activeDisplay.mode }.getOrNull()
        val curW = curMode?.physicalWidth ?: 0
        val curH = curMode?.physicalHeight ?: 0
        val candidates = supported.map {
            DisplayModeCandidate(
                modeId = it.modeId,
                width = it.physicalWidth,
                height = it.physicalHeight,
                refreshRate = it.refreshRate,
            )
        }
        val maxHz = DisplayRefreshRateHelper.detectMaxRefreshHz(
            supportedRefreshRates = candidates.map { it.refreshRate },
            fallbackHz = fallbackHz,
        )
        return DisplayRefreshSnapshot(maxHz, curW, curH, candidates)
    }

    private fun applyPreferredDisplayRefreshRate(active: Boolean, targetFps: Int) {
        val attrs = window.attributes
        if (!active) {
            if (attrs.preferredDisplayModeId != 0 || attrs.preferredRefreshRate != 0f) {
                attrs.preferredDisplayModeId = 0
                attrs.preferredRefreshRate = 0f
                window.attributes = attrs
            }
            return
        }
        val snap = queryDisplayRefreshRates()
        maxDisplayRefreshHz = snap.maxHz
        val clampedFps = targetFps.coerceIn(30, snap.maxHz)
        val bestModeId = DisplayRefreshRateHelper.selectBestModeId(
            modes = snap.modes,
            currentWidth = snap.currentWidth,
            currentHeight = snap.currentHeight,
            targetFps = clampedFps,
        ) ?: 0
        val targetRate = clampedFps.toFloat().coerceAtMost(snap.maxHz.toFloat())
        if (attrs.preferredDisplayModeId != bestModeId || attrs.preferredRefreshRate != targetRate) {
            attrs.preferredDisplayModeId = bestModeId
            attrs.preferredRefreshRate = targetRate
            window.attributes = attrs
        }
    }

    private fun refreshTouchEngineDisplayMetrics() {
        val dm = resources.displayMetrics
        val scaledTouchSlopPx = maxOf(
            ViewConfiguration.get(this).scaledTouchSlop * 1.25f,
            dm.density * 14f,
        )
        touchEngine.updateDisplayMetrics(density = dm.density, touchSlopPx = scaledTouchSlopPx)
    }

    private fun applyImmersiveMode(enabled: Boolean, autoLandscape: Boolean) {
        isSessionActiveForRefresh = enabled
        lastAutoLandscape = autoLandscape
        val activeFullScreen = enabled && !isInMultiWindowModeUi
        applySystemBarsImmersive(activeFullScreen)
        applyPreferredDisplayRefreshRate(activeFullScreen, desiredSessionFps)
        val targetOrientation = orientationController.onSessionActiveChanged(
            active = enabled,
            autoLandscape = autoLandscape,
            isMultiWindow = isInMultiWindowModeUi,
        )
        if (targetOrientation != null && requestedOrientation != targetOrientation) {
            requestedOrientation = targetOrientation
        }
    }

    override fun onMultiWindowModeChanged(isInMultiWindowMode: Boolean, newConfig: Configuration) {
        super.onMultiWindowModeChanged(isInMultiWindowMode, newConfig)
        isInMultiWindowModeUi = isInMultiWindowMode
        isLandscapeUi = newConfig.orientation == Configuration.ORIENTATION_LANDSCAPE
        if (::touchEngine.isInitialized) {
            refreshTouchEngineDisplayMetrics()
        }
        if (isInMultiWindowMode) {
            applySystemBarsImmersive(false)
            applyPreferredDisplayRefreshRate(false, desiredSessionFps)
        } else if (isSessionActiveForRefresh) {
            applySystemBarsImmersive(true)
            applyPreferredDisplayRefreshRate(true, desiredSessionFps)
        }
        val targetOrientation = orientationController.onMultiWindowModeChanged(
            inMultiWindow = isInMultiWindowMode,
            autoLandscape = lastAutoLandscape,
        )
        if (targetOrientation != null && requestedOrientation != targetOrientation) {
            requestedOrientation = targetOrientation
        }
    }

    override fun onStart() {
        super.onStart()
        isActivityForeground = true
        syncAudioMuteState()
        clipboardBridge.start()
        registerNetworkCallback()
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        captureViewIntent(intent, isFreshCreation = true)
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (hasFocus) {
            if (orientationController.shouldReapplyImmersiveSystemBarsOnFocus()) {
                applySystemBarsImmersive(enabled = true)
            }
            if (isInteractiveSessionConnected() && appPreferences.settings.value.autoClipboardSync) {
                // On Android 10+, clipboard access becomes valid right after gaining window focus.
                cancelPendingClipboardPush()
                window.decorView.postDelayed(pendingClipboardPushRunnable, 150L)
            }
        } else {
            cancelPendingClipboardPush()
            stickyModifierTracker.releaseAll()
            touchEngine.cancelAllActiveInputs()
        }
    }

    override fun onStop() {
        isActivityForeground = false
        syncAudioMuteState()
        cancelPendingClipboardPush()
        unregisterNetworkCallback()
        clipboardBridge.stop()
        stickyModifierTracker.releaseAll()
        touchEngine.cancelAllActiveInputs()
        super.onStop()
    }

    override fun onConfigurationChanged(newConfig: Configuration) {
        super.onConfigurationChanged(newConfig)
        isLandscapeUi = newConfig.orientation == Configuration.ORIENTATION_LANDSCAPE
        isInMultiWindowModeUi = isInMultiWindowMode
        if (::touchEngine.isInitialized) {
            refreshTouchEngineDisplayMetrics()
        }
        // Do NOT request SURFACE_RECREATED here: MediaPipeline.surfaceCreated() is the sole
        // authoritative owner when the underlying Surface is actually rebuilt; font-scale, dark
        // mode, and soft-keyboard changes keep MediaCodec's reference state intact.
    }

    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        if (super.dispatchKeyEvent(event)) {
            return true
        }
        if (isInteractiveSessionConnected()) {
            if (event.keyCode != KeyEvent.KEYCODE_BACK &&
                event.keyCode != KeyEvent.KEYCODE_HOME &&
                event.keyCode != KeyEvent.KEYCODE_VOLUME_UP &&
                event.keyCode != KeyEvent.KEYCODE_VOLUME_DOWN &&
                AndroidKeyMapper.dispatchKeyEvent(event, keyEventSender)
            ) {
                return true
            }
        }
        return false
    }

    private fun finalizeActiveHistoryEntry() {
        val entryId = activeHistoryEntryId ?: return
        activeHistoryEntryId = null
        val elapsedSec = ((SystemClock.elapsedRealtime() - activeSessionStartElapsedMs) / 1000L).coerceAtLeast(1L)
        appPreferences.updateConnectionMetadata(entryId = entryId, durationSec = elapsedSec)
    }

    override fun onDestroy() {
        finalizeActiveHistoryEntry()
        cancelPendingClipboardPush()
        unregisterNetworkCallback()
        keepScreenOnTimeoutJob?.cancel()
        keepScreenOnTimeoutJob = null
        stickyModifierTracker.releaseAll()
        touchEngine.cancelAllActiveInputs()
        clipboardBridge.stop()
        rustBridge.attachVideoSink(null)
        rustBridge.attachCursorSink(null)
        rustBridge.attachAudioSink(null)
        rustBridge.enableDirectVideoPull(false)
        mediaPipeline.detachDirectPull()
        mediaPipeline.stop()
        audioPipeline.stop()
        rustBridge.setDirectPullDetachHook(null)
        rustBridge.close()
        super.onDestroy()
    }

    private fun captureViewIntent(incoming: Intent?, isFreshCreation: Boolean) {
        val hadSupportedDeepLink = DeepLinkIntentGuard.isSupportedDeepLink(incoming?.dataString)
        val uri = DeepLinkIntentGuard.consumeDeepLinkIntent(incoming, isFreshCreation)
        if (incoming != null) {
            val cleaned = if (hadSupportedDeepLink) {
                Intent(incoming).apply { data = null }
            } else {
                incoming
            }
            setIntent(cleaned)
        }
        if (uri != null) {
            pendingDeepLinkUri = uri
        }
    }
}
