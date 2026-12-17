package com.remotedesktop.client

import android.content.Intent
import android.content.pm.ActivityInfo
import android.content.res.Configuration
import android.os.Build
import android.os.Bundle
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
import com.remotedesktop.client.bridge.CursorEventSink
import com.remotedesktop.client.bridge.RustBridge
import com.remotedesktop.client.bridge.VideoEventSink
import com.remotedesktop.client.cursor.CursorStateModel
import com.remotedesktop.client.input.TouchEngine
import com.remotedesktop.client.input.TouchFeedbackEvent
import com.remotedesktop.client.input.TouchInputDispatcher
import com.remotedesktop.client.input.ViewportTransform
import com.remotedesktop.client.media.MediaFeedbackListener
import com.remotedesktop.client.media.MediaPipeline
import com.remotedesktop.client.ui.AndroidClipboardBridge
import com.remotedesktop.client.ui.AndroidKeyMapper
import com.remotedesktop.client.ui.AppPreferences
import com.remotedesktop.client.ui.KeyEventSender
import com.remotedesktop.client.ui.RemoteDesktopApp
import com.remotedesktop.client.ui.StickyModifierTracker
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asSharedFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch
import uniffi.core_client_ffi.FfiCursorImage
import uniffi.core_client_ffi.FfiCursorState
import uniffi.core_client_ffi.FfiIdrReason
import uniffi.core_client_ffi.FfiMouseButton
import uniffi.core_client_ffi.FfiSessionState
import uniffi.core_client_ffi.FfiSessionStats
import uniffi.core_client_ffi.FfiTouchPoint
import uniffi.core_client_ffi.FfiVideoCodec
import uniffi.core_client_ffi.FfiVideoConfig
import uniffi.core_client_ffi.FfiVideoFrame

internal object DeepLinkIntentGuard {
    fun isSupportedDeepLink(uri: String?): Boolean {
        val trimmed = uri?.trim().orEmpty()
        return trimmed.startsWith("rp-pair://") || trimmed.startsWith("rp-cfg://")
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

    fun onSessionActiveChanged(active: Boolean, autoLandscape: Boolean): Int? {
        if (!active) {
            sessionActive = false
            userOverriddenOrientation = null
            return ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED
        }
        val wasActive = sessionActive
        sessionActive = true
        if (!wasActive) {
            userOverriddenOrientation = null
            return if (autoLandscape) ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE else null
        }
        if (userOverriddenOrientation != null) {
            return null
        }
        return if (autoLandscape) ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE else null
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

    fun shouldReapplyImmersiveSystemBarsOnFocus(): Boolean = sessionActive
}

class MainActivity : ComponentActivity() {

    private lateinit var rustBridge: RustBridge
    private lateinit var mediaPipeline: MediaPipeline
    private lateinit var cursorModel: CursorStateModel
    private lateinit var touchEngine: TouchEngine
    private lateinit var clipboardBridge: AndroidClipboardBridge
    private lateinit var appPreferences: AppPreferences
    private lateinit var stickyModifierTracker: StickyModifierTracker

    private val touchFeedbackFlow = MutableSharedFlow<TouchFeedbackEvent>(extraBufferCapacity = 16)
    private val decodedVideoSizeFlow = MutableStateFlow<Pair<Int, Int>?>(null)
    private var isLandscapeUi by mutableStateOf(false)
    private var pendingDeepLinkUri by mutableStateOf<String?>(null)
    private val orientationController = SessionOrientationController()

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

        rustBridge = RustBridge()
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
            canSend = { rustBridge.sessionState.value is FfiSessionState.Connected },
        ) { seqHash, text ->
            rustBridge.sendClipboard(seqHash, text)
        }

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
                }
            }

            override fun onStatsUpdated(stats: FfiSessionStats) {
                mediaPipeline.updateEwmaRttMs(stats.ewmaRttMs)
                cursorModel.updateEwmaRttMs(stats.ewmaRttMs)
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
                clipboardBridge.applyInboundFromHost(evt.seqHash, evt.text)
            }
        }

        lifecycleScope.launch {
            rustBridge.sessionState.collect { state ->
                if (state is FfiSessionState.Connected) {
                    val room = rustBridge.activeRoomId.value.orEmpty()
                    val name = rustBridge.activeHostName.value ?: room
                    if (room.isNotBlank()) {
                        appPreferences.recordConnection(room, name)
                    }
                } else if (state is FfiSessionState.Reconnecting ||
                    state is FfiSessionState.Disconnected ||
                    state is FfiSessionState.Failed ||
                    state is FfiSessionState.Replaced ||
                    state is FfiSessionState.AuthRejected
                ) {
                    stickyModifierTracker.releaseAll()
                    touchEngine.cancelAllActiveInputs()
                    if (state !is FfiSessionState.Reconnecting) {
                        decodedVideoSizeFlow.value = null
                        clipboardBridge.guard.reset()
                        cursorModel.resetForNewSession()
                    }
                }
            }
        }

        val caps = rustBridge.defaultCapabilities(
            width = dm.widthPixels,
            height = dm.heightPixels,
            refreshHz = 60,
            dpi = dm.densityDpi,
        ).copy(supportedCodecs = listOf(FfiVideoCodec.H264))

        rustBridge.initialize(
            storageDir = filesDir.absolutePath,
            capabilities = caps,
            deviceName = "Android-${Build.MODEL ?: "Client"}",
        )
        mediaPipeline.start()
        clipboardBridge.start()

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

    private fun applySystemBarsImmersive(enabled: Boolean) {
        val controller = WindowCompat.getInsetsController(window, window.decorView)
        if (enabled) {
            window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
            controller.systemBarsBehavior =
                WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
            controller.hide(WindowInsetsCompat.Type.systemBars())
        } else {
            window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
            controller.show(WindowInsetsCompat.Type.systemBars())
        }
    }

    private fun applyImmersiveMode(enabled: Boolean, autoLandscape: Boolean) {
        applySystemBarsImmersive(enabled)
        val targetOrientation = orientationController.onSessionActiveChanged(enabled, autoLandscape)
        if (targetOrientation != null && requestedOrientation != targetOrientation) {
            requestedOrientation = targetOrientation
        }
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
            if (rustBridge.sessionState.value is FfiSessionState.Connected) {
                // On Android 10+, clipboard access becomes valid right after gaining window focus.
                window.decorView.postDelayed({
                    if (!isDestroyed && rustBridge.sessionState.value is FfiSessionState.Connected) {
                        clipboardBridge.pushLocalClipboardIfChanged()
                    }
                }, 150L)
            }
        } else {
            stickyModifierTracker.releaseAll()
            touchEngine.cancelAllActiveInputs()
        }
    }

    override fun onStop() {
        stickyModifierTracker.releaseAll()
        touchEngine.cancelAllActiveInputs()
        super.onStop()
    }

    override fun onConfigurationChanged(newConfig: Configuration) {
        super.onConfigurationChanged(newConfig)
        isLandscapeUi = newConfig.orientation == Configuration.ORIENTATION_LANDSCAPE
        // Do NOT request SURFACE_RECREATED here: MediaPipeline.surfaceCreated() is the sole
        // authoritative owner when the underlying Surface is actually rebuilt; font-scale, dark
        // mode, and soft-keyboard changes keep MediaCodec's reference state intact.
    }

    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        if (super.dispatchKeyEvent(event)) {
            return true
        }
        if (rustBridge.sessionState.value is FfiSessionState.Connected) {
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

    override fun onDestroy() {
        stickyModifierTracker.releaseAll()
        touchEngine.cancelAllActiveInputs()
        clipboardBridge.stop()
        rustBridge.attachVideoSink(null)
        rustBridge.attachCursorSink(null)
        mediaPipeline.stop()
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
