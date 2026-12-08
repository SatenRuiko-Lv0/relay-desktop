package com.remotedesktop.client.ui

import android.graphics.Matrix
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.view.Choreographer
import android.view.MotionEvent
import android.view.TextureView
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.ExperimentalComposeUiApi
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clipToBounds
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.pointer.pointerInteropFilter
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import com.remotedesktop.client.bridge.RustBridge
import com.remotedesktop.client.cursor.CursorStateModel
import com.remotedesktop.client.cursor.LocalCursorOverlayView
import com.remotedesktop.client.input.InputMode
import com.remotedesktop.client.input.TouchEngine
import com.remotedesktop.client.input.TouchFeedbackEvent
import com.remotedesktop.client.input.TouchFeedbackType
import com.remotedesktop.client.input.TouchSettings
import com.remotedesktop.client.media.MediaPipeline
import com.remotedesktop.client.ui.theme.AppTheme
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.StateFlow
import uniffi.core_client_ffi.FfiIdrReason
import uniffi.core_client_ffi.FfiSessionState

@Composable
fun RemoteDesktopApp(
    rustBridge: RustBridge,
    mediaPipeline: MediaPipeline,
    cursorModel: CursorStateModel,
    touchEngine: TouchEngine,
    appPreferences: AppPreferences,
    touchFeedbackEvents: SharedFlow<TouchFeedbackEvent>,
    decodedVideoSizeFlow: StateFlow<Pair<Int, Int>?>,
    isLandscape: Boolean,
    onToggleOrientation: () -> Unit,
    onSessionActiveChanged: (active: Boolean, autoLandscape: Boolean) -> Unit,
    onPushClipboard: () -> Unit,
) {
    val sessionState by rustBridge.sessionState.collectAsState()
    val stats by rustBridge.stats.collectAsState()
    val deviceId by rustBridge.deviceId.collectAsState()
    val pairedHosts by rustBridge.pairedHosts.collectAsState()
    val onlineHosts by rustBridge.onlineHosts.collectAsState()
    val isDiscoveringHosts by rustBridge.isDiscoveringHosts.collectAsState()
    val savedRelayUri by rustBridge.savedRelayUri.collectAsState()
    val transportMode by rustBridge.transportMode.collectAsState()
    val importedRelayConfig by rustBridge.importedRelayConfig.collectAsState()
    val statusMessage by rustBridge.statusMessage.collectAsState()
    val lastError by rustBridge.lastError.collectAsState()
    val videoConfig by rustBridge.videoConfig.collectAsState()
    val decodedVideoSize by decodedVideoSizeFlow.collectAsState()
    val uiSettings by appPreferences.settings.collectAsState()
    val connectionHistory by appPreferences.history.collectAsState()

    val showStreamView = when (sessionState) {
        is FfiSessionState.Connecting,
        is FfiSessionState.WaitingForPeer,
        is FfiSessionState.Authenticating,
        is FfiSessionState.Pairing,
        is FfiSessionState.Connected,
        is FfiSessionState.Reconnecting -> true
        else -> false
    }

    LaunchedEffect(showStreamView, uiSettings.autoLandscape) {
        onSessionActiveChanged(showStreamView, uiSettings.autoLandscape)
    }

    LaunchedEffect(uiSettings.defaultInputMode, uiSettings.cursorSensitivity, uiSettings.scrollSpeed, uiSettings.naturalScroll, uiSettings.zoomFollowsCursor) {
        if (!showStreamView) {
            touchEngine.setInputMode(uiSettings.defaultInputMode)
            touchEngine.updateSettings(uiSettings.toTouchSettings())
        }
    }

    AppTheme(
        themeMode = uiSettings.themeMode,
        useMonet = uiSettings.useMonet,
        enableBlur = uiSettings.enableBlur,
        enableFloatingBottomBar = uiSettings.enableFloatingBottomBar,
        enableLiquidGlass = uiSettings.enableLiquidGlass,
        immersiveDarkStatus = showStreamView,
    ) {
        if (showStreamView) {
            RemoteSessionScreen(
                rustBridge = rustBridge,
                mediaPipeline = mediaPipeline,
                cursorModel = cursorModel,
                touchEngine = touchEngine,
                touchFeedbackEvents = touchFeedbackEvents,
                sessionState = sessionState,
                stats = stats,
                transportMode = transportMode,
                isLandscape = isLandscape,
                onToggleOrientation = onToggleOrientation,
                videoWidth = (decodedVideoSize?.first ?: videoConfig?.width?.toInt() ?: 1920).coerceAtLeast(1),
                videoHeight = (decodedVideoSize?.second ?: videoConfig?.height?.toInt() ?: 1080).coerceAtLeast(1),
                showConnectionHud = uiSettings.showConnectionHud,
                onToggleShowConnectionHud = { enabled ->
                    appPreferences.updateSettings { it.copy(showConnectionHud = enabled) }
                },
                onPushClipboard = onPushClipboard,
                onPersistTouchSettings = { mode, ts ->
                    appPreferences.updateSettings {
                        it.copy(
                            defaultInputMode = mode,
                            cursorSensitivity = ts.pointerSensitivity,
                            scrollSpeed = ts.scrollSpeed,
                            naturalScroll = ts.naturalScroll,
                            zoomFollowsCursor = ts.cursorFollowOnZoom,
                        )
                    }
                },
            )
        } else {
            MainShell(
                deviceId = deviceId,
                sessionState = sessionState,
                transportMode = transportMode,
                savedRelayUri = savedRelayUri,
                importedRelayConfig = importedRelayConfig,
                onlineHosts = onlineHosts,
                isDiscoveringHosts = isDiscoveringHosts,
                pairedHosts = pairedHosts,
                connectionHistory = connectionHistory,
                statusMessage = statusMessage,
                lastError = lastError,
                uiSettings = uiSettings,
                onUpdateUiSettings = { block -> appPreferences.updateSettings(block) },
                onSaveRelayUri = { uri -> rustBridge.saveRelayConfigUri(uri) },
                onClearRelayUri = { rustBridge.clearSavedRelayConfig() },
                onRefreshOnlineHosts = { rustBridge.refreshOnlineHosts() },
                onConnectOnlineHost = { host -> rustBridge.connectOnlineHost(host) },
                onConnectPairedHost = { roomId -> rustBridge.connect(roomId) },
                onRemovePairedHost = { roomId -> rustBridge.removePairedHost(roomId) },
                onImportLegacyUri = { uri -> rustBridge.importUri(uri) },
                onPairWithCode = { cfg, roomId, code, name ->
                    rustBridge.pairWithCodeAndConnect(cfg, roomId, code, name)
                },
                onSetTransportMode = { mode -> rustBridge.setTransportMode(mode) },
                onClearHistory = { appPreferences.clearHistory() },
                onDismissError = { rustBridge.clearError() },
            )
        }
    }
}

@OptIn(ExperimentalComposeUiApi::class)
@Composable
private fun RemoteSessionScreen(
    rustBridge: RustBridge,
    mediaPipeline: MediaPipeline,
    cursorModel: CursorStateModel,
    touchEngine: TouchEngine,
    touchFeedbackEvents: SharedFlow<TouchFeedbackEvent>,
    sessionState: FfiSessionState,
    stats: uniffi.core_client_ffi.FfiSessionStats,
    transportMode: uniffi.core_client_ffi.FfiTransportMode,
    isLandscape: Boolean,
    onToggleOrientation: () -> Unit,
    videoWidth: Int,
    videoHeight: Int,
    showConnectionHud: Boolean,
    onToggleShowConnectionHud: (Boolean) -> Unit,
    onPushClipboard: () -> Unit,
    onPersistTouchSettings: (InputMode, TouchSettings) -> Unit,
) {
    val haptic = LocalHapticFeedback.current
    val hostView = LocalView.current
    var inputMode by remember { mutableStateOf(touchEngine.mode) }
    var touchSettings by remember { mutableStateOf(touchEngine.settings) }
    var viewportTransform by remember { mutableStateOf(touchEngine.viewportTransform) }
    var viewSizeW by remember { mutableStateOf(1080f) }
    var viewSizeH by remember { mutableStateOf(1920f) }
    var panelUiState by remember { mutableStateOf(ControlPanelUiState()) }
    var keyboardBarVisible by remember { mutableStateOf(false) }
    var activeRipples by remember { mutableStateOf<List<TouchFeedbackEvent>>(emptyList()) }
    var bannerText by remember { mutableStateOf<String?>(null) }

    fun showBanner(msg: String) {
        bannerText = msg
    }

    LaunchedEffect(bannerText) {
        if (bannerText != null) {
            delay(1200L)
            bannerText = null
        }
    }

    // Collect touch feedback events for instant haptic + visual ripples + 3-finger keyboard toggle
    LaunchedEffect(touchFeedbackEvents) {
        touchFeedbackEvents.collect { ev ->
            val uiEvent = ev.copy(timestampMs = System.currentTimeMillis())
            activeRipples = (activeRipples + uiEvent).takeLast(8)
            when (ev.type) {
                TouchFeedbackType.LONG_PRESS_ARMED,
                TouchFeedbackType.RIGHT_CLICK -> {
                    haptic.performHapticFeedback(HapticFeedbackType.LongPress)
                }

                TouchFeedbackType.DRAG_START -> {
                    haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                }

                TouchFeedbackType.THREE_FINGER_KEYBOARD -> {
                    haptic.performHapticFeedback(HapticFeedbackType.LongPress)
                    keyboardBarVisible = !keyboardBarVisible
                    showBanner(if (keyboardBarVisible) "三指轻点：已打开快捷键盘" else "三指轻点：已收起键盘")
                }

                TouchFeedbackType.LEFT_CLICK -> Unit
            }
        }
    }

    // One-shot main-thread long-press timer so holding still immediately fires haptic + orange ring
    val mainHandler = remember { Handler(Looper.getMainLooper()) }
    val longPressRunnable = remember(touchEngine) {
        Runnable {
            touchEngine.checkLongPress(SystemClock.uptimeMillis())
            viewportTransform = touchEngine.viewportTransform
        }
    }

    DisposableEffect(touchEngine) {
        onDispose {
            mainHandler.removeCallbacks(longPressRunnable)
        }
    }

    val keySender = remember(rustBridge) {
        object : KeyEventSender {
            override fun sendKeyEvent(scancode: UShort, vk: UShort, pressed: Boolean, modifiers: UByte) {
                rustBridge.sendKeyEvent(scancode, vk, pressed, modifiers)
            }

            override fun sendUnicodeText(text: String) {
                rustBridge.sendUnicodeText(text)
            }
        }
    }

    var startInertialTicker by remember(touchEngine) { mutableStateOf<(() -> Unit)?>(null) }

    // Drive inertial scroll at display refresh rate strictly on demand while active
    DisposableEffect(touchEngine) {
        var active = true
        var scheduled = false
        var lastFrameNs = 0L
        val choreographer = Choreographer.getInstance()
        lateinit var callback: Choreographer.FrameCallback

        fun scheduleIfActive() {
            if (!active || scheduled || !touchEngine.isInertialScrollActive()) return
            scheduled = true
            lastFrameNs = 0L
            choreographer.postFrameCallback(callback)
        }

        callback = object : Choreographer.FrameCallback {
            override fun doFrame(frameTimeNanos: Long) {
                scheduled = false
                if (!active) return
                if (touchEngine.isInertialScrollActive()) {
                    val dtMs = if (lastFrameNs == 0L) 16L else ((frameTimeNanos - lastFrameNs) / 1_000_000L).coerceIn(1L, 50L)
                    lastFrameNs = frameTimeNanos
                    if (touchEngine.tickInertialScroll(dtMs)) {
                        scheduled = true
                        choreographer.postFrameCallback(this)
                    }
                }
            }
        }

        startInertialTicker = ::scheduleIfActive
        if (touchEngine.isInertialScrollActive()) {
            scheduleIfActive()
        }
        onDispose {
            active = false
            scheduled = false
            startInertialTicker = null
            choreographer.removeFrameCallback(callback)
        }
    }

    DisposableEffect(viewSizeW, viewSizeH, videoWidth, videoHeight) {
        touchEngine.updateViewportAndVideo(
            viewWidth = viewSizeW,
            viewHeight = viewSizeH,
            videoWidth = videoWidth.toFloat(),
            videoHeight = videoHeight.toFloat(),
        )
        viewportTransform = touchEngine.viewportTransform
        onDispose { }
    }

    val tvTransform = viewportTransform.textureViewTransform()

    Box(
        modifier = Modifier
            .fillMaxSize()
            .background(Color.Black)
            .clipToBounds()
            .onSizeChanged { sz ->
                if (sz.width > 0 && sz.height > 0) {
                    viewSizeW = sz.width.toFloat()
                    viewSizeH = sz.height.toFloat()
                    touchEngine.updateViewportAndVideo(
                        viewWidth = viewSizeW,
                        viewHeight = viewSizeH,
                        videoWidth = videoWidth.toFloat(),
                        videoHeight = videoHeight.toFloat(),
                    )
                    viewportTransform = touchEngine.viewportTransform
                }
            },
    ) {
        // Hardware-accelerated MediaCodec TextureView with exact GPU Matrix matching ViewportTransform 1:1
        // (avoids OEM SurfaceFlinger HWC translationX/scaleX misalignment on ColorOS/MIUI/OneUI).
        AndroidView(
            factory = { ctx ->
                TextureView(ctx).apply {
                    contentDescription = "RemoteSurfaceView"
                    importantForAccessibility = android.view.View.IMPORTANT_FOR_ACCESSIBILITY_YES
                    isOpaque = false
                    surfaceTextureListener = mediaPipeline
                }
            },
            update = { tv ->
                val matrix = Matrix().apply {
                    setScale(tvTransform.scaleX, tvTransform.scaleY)
                    postTranslate(tvTransform.translateX, tvTransform.translateY)
                }
                tv.setTransform(matrix)
                tv.invalidate()
            },
            modifier = Modifier.fillMaxSize(),
        )

        // 120Hz local cursor overlay shown only in Traditional Mouse mode (hidden in native Win Touch)
        if (inputMode == InputMode.TRACKPAD) {
            AndroidView(
                factory = { ctx ->
                    LocalCursorOverlayView(
                        context = ctx,
                        model = cursorModel,
                        viewportTransformProvider = { touchEngine.viewportTransform },
                    )
                },
                update = { view ->
                    view.requestCursorRedraw()
                },
                modifier = Modifier.fillMaxSize(),
            )
        }

        // 0ms visual touch ripples in mouse mode (Windows draws native touch feedback in Win Touch mode)
        if (inputMode == InputMode.TRACKPAD) {
            TouchFeedbackOverlay(
                feedbackEvents = activeRipples,
                onPruneExpired = { nowMs ->
                    activeRipples = activeRipples.filter { (nowMs - it.timestampMs) < 460L }
                },
                modifier = Modifier.fillMaxSize(),
            )
        }

        // Expose active RemoteSurfaceView node to accessibility/UIAutomator without occlusion by full-screen overlay
        Box(
            modifier = Modifier
                .size(1.dp)
                .semantics { contentDescription = "RemoteSurfaceView" },
        )

        // Dedicated sibling touch capture layer placed below TelemetryHud & FloatingOrbAndControls in Z-order
        Box(
            modifier = Modifier
                .fillMaxSize()
                .pointerInteropFilter { motionEvent ->
                    if (motionEvent.actionMasked == MotionEvent.ACTION_DOWN) {
                        hostView.requestUnbufferedDispatch(motionEvent)
                    }
                    val handled = touchEngine.onAndroidMotionEvent(motionEvent)
                    viewportTransform = touchEngine.viewportTransform
                    mainHandler.removeCallbacks(longPressRunnable)
                    if (touchEngine.isWaitingForLongPress()) {
                        val remainingMs = (touchEngine.longPressDeadlineMs() - motionEvent.eventTime)
                            .coerceIn(16L, touchSettings.longPressMs)
                        mainHandler.postDelayed(longPressRunnable, remainingMs)
                    }
                    if (touchEngine.isInertialScrollActive()) {
                        startInertialTicker?.invoke()
                    }
                    handled
                },
        )

        // Unobtrusive landscape HUD (modeled after Wujie / UU Remote):
        // - ZERO persistent bar at TopCenter when Connected (never blocks Windows titlebars/tabs!).
        // - While connecting/reconnecting, show a clean centered status chip that vanishes on Connected.
        // - If user explicitly enables the optional corner badge, place a tiny touch-transparent badge at TopStart.
        val isConnected = sessionState is FfiSessionState.Connected
        if (!isConnected) {
            ConnectingStatusChip(
                sessionState = sessionState,
                modifier = Modifier.align(Alignment.Center),
            )
        } else {
            if (showConnectionHud) {
                CornerTelemetryBadge(
                    sessionState = sessionState,
                    stats = stats,
                    inputMode = inputMode,
                    modifier = Modifier
                        .align(Alignment.TopStart)
                        .statusBarsPadding()
                        .padding(start = 10.dp, top = 6.dp),
                )
            }
            if (viewportTransform.scale > 1.05f) {
                ZoomResetChip(
                    zoomScale = viewportTransform.scale,
                    onResetZoom = {
                        touchEngine.resetZoom()
                        viewportTransform = touchEngine.viewportTransform
                        showBanner("已还原 1.0x 画面比例")
                    },
                    modifier = Modifier
                        .align(Alignment.TopEnd)
                        .statusBarsPadding()
                        .padding(top = 8.dp, end = 12.dp),
                )
            }
        }

        // Floating Orb, Quick Capsule Bar, Floating Keyboard Bar & Settings
        FloatingOrbAndControls(
            sessionState = sessionState,
            stats = stats,
            inputMode = inputMode,
            touchSettings = touchSettings,
            zoomScale = viewportTransform.scale,
            transportMode = transportMode,
            isLandscape = isLandscape,
            showConnectionHud = showConnectionHud,
            onToggleShowConnectionHud = onToggleShowConnectionHud,
            keyboardBarVisible = keyboardBarVisible,
            bannerText = bannerText,
            panelUiState = panelUiState,
            onPanelUiStateChange = { panelUiState = it },
            keySender = keySender,
            onToggleInputMode = { newMode ->
                touchEngine.setInputMode(newMode)
                inputMode = touchEngine.mode
                onPersistTouchSettings(inputMode, touchSettings)
                showBanner(
                    when (newMode) {
                        InputMode.TRACKPAD -> "传统鼠标：滑移指针 · 轻点左键 · 长按/双指右键 · 双指滚轮"
                        InputMode.DIRECT_TOUCH -> "Win 触控：直通 Windows 原生多点触控"
                    }
                )
            },
            onUpdateTouchSettings = { updated ->
                touchEngine.updateSettings(updated)
                touchSettings = touchEngine.settings
                onPersistTouchSettings(inputMode, touchSettings)
            },
            onToggleKeyboardBar = {
                keyboardBarVisible = !keyboardBarVisible
            },
            onToggleOrientation = {
                onToggleOrientation()
            },
            onResetZoom = {
                touchEngine.resetZoom()
                viewportTransform = touchEngine.viewportTransform
                showBanner("已还原 1.0x 画面比例")
            },
            onSendQualityConfig = { cfg -> rustBridge.sendQualityConfig(cfg) },
            onSendDisplayConfig = { cfg -> rustBridge.sendDisplayConfig(cfg) },
            onSetTransportMode = { mode -> rustBridge.setTransportMode(mode) },
            onPushClipboard = {
                onPushClipboard()
                showBanner("已同步本机剪贴板到电脑")
            },
            onRequestIdr = {
                rustBridge.requestIdr(FfiIdrReason.RECOVERY)
                showBanner("已请求刷新关键帧")
            },
            onDisconnect = {
                mainHandler.removeCallbacks(longPressRunnable)
                keyboardBarVisible = false
                touchEngine.cancelAllActiveInputs()
                rustBridge.disconnect()
            },
        )
    }
}
