package com.remotedesktop.client.ui

import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.view.Choreographer
import android.view.MotionEvent
import android.view.SurfaceView
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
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
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.pointer.pointerInteropFilter
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.compose.ui.zIndex
import kotlin.math.roundToInt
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
import uniffi.core_client_ffi.FfiOnlineHost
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
    val activeHostName by rustBridge.activeHostName.collectAsState()
    val activeRoomId by rustBridge.activeRoomId.collectAsState()
    val reportedMonitors by rustBridge.monitors.collectAsState()
    val activeMonitorIndex by rustBridge.activeMonitorIndex.collectAsState()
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
                currentHostName = activeHostName ?: activeRoomId ?: "当前主机",
                activeRoomId = activeRoomId,
                reportedMonitors = reportedMonitors,
                activeMonitorIndex = activeMonitorIndex,
                onlineHosts = onlineHosts,
                showConnectionHud = uiSettings.showConnectionHud,
                onToggleShowConnectionHud = { enabled ->
                    appPreferences.updateSettings { it.copy(showConnectionHud = enabled) }
                },
                showVirtualMouseWheel = uiSettings.showVirtualMouseWheel,
                onToggleVirtualMouseWheel = { enabled ->
                    appPreferences.updateSettings { it.copy(showVirtualMouseWheel = enabled) }
                },
                showLeftMouseButtons = uiSettings.showLeftMouseButtons,
                onToggleLeftMouseButtons = { enabled ->
                    appPreferences.updateSettings { it.copy(showLeftMouseButtons = enabled) }
                },
                keyboardDockedTop = uiSettings.keyboardDockedTop,
                onToggleKeyboardDock = {
                    appPreferences.updateSettings { it.copy(keyboardDockedTop = !it.keyboardDockedTop) }
                },
                sidebarVerticalBias = uiSettings.sidebarVerticalBias,
                onAdjustVerticalBias = { bias ->
                    appPreferences.updateSettings {
                        it.copy(
                            sidebarVerticalBias = bias.coerceIn(0f, 1f),
                            radialMouseNormY = bias.coerceIn(0f, 1f),
                        )
                    }
                },
                radialMouseNormX = uiSettings.radialMouseNormX,
                radialMouseNormY = uiSettings.radialMouseNormY,
                onUpdateRadialMouseNormPos = { nx, ny ->
                    appPreferences.updateSettings {
                        it.copy(radialMouseNormX = nx, radialMouseNormY = ny)
                    }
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
    currentHostName: String,
    activeRoomId: String?,
    reportedMonitors: List<RemoteDisplayInfo>,
    activeMonitorIndex: Int,
    onlineHosts: List<FfiOnlineHost>,
    showConnectionHud: Boolean,
    onToggleShowConnectionHud: (Boolean) -> Unit,
    showVirtualMouseWheel: Boolean,
    onToggleVirtualMouseWheel: (Boolean) -> Unit,
    showLeftMouseButtons: Boolean,
    onToggleLeftMouseButtons: (Boolean) -> Unit,
    keyboardDockedTop: Boolean,
    onToggleKeyboardDock: () -> Unit,
    sidebarVerticalBias: Float,
    onAdjustVerticalBias: (Float) -> Unit,
    radialMouseNormX: Float,
    radialMouseNormY: Float,
    onUpdateRadialMouseNormPos: (Float, Float) -> Unit,
    onPushClipboard: () -> Unit,
    onPersistTouchSettings: (InputMode, TouchSettings) -> Unit,
) {
    val haptic = LocalHapticFeedback.current
    val hostView = LocalView.current
    var inputMode by remember { mutableStateOf(touchEngine.mode) }
    var touchSettings by remember { mutableStateOf(touchEngine.settings) }
    var viewportTransform by remember { mutableStateOf(touchEngine.viewportTransform) }
    var viewSizeW by remember { mutableStateOf(0f) }
    var viewSizeH by remember { mutableStateOf(0f) }
    val firstFrameRendered by mediaPipeline.firstFrameRenderedFlow.collectAsState()
    val renderedFps by mediaPipeline.renderedFpsFlow.collectAsState()
    val renderStalled by mediaPipeline.renderStalledFlow.collectAsState()
    val excessRttMs by rustBridge.excessRttMs.collectAsState()
    var panelUiState by remember { mutableStateOf(ControlPanelUiState()) }
    var keyboardBarVisible by remember { mutableStateOf(false) }
    var sidebarVisible by remember { mutableStateOf(true) }
    var virtualMouseExpanded by remember { mutableStateOf(false) }
    var virtualMouseBtnPressed by remember { mutableStateOf(false) }
    var virtualMousePointerDragging by remember { mutableStateOf(false) }
    var trackpadPointerDragging by remember { mutableStateOf(false) }
    var leftBarTriggersVisible by remember { mutableStateOf(false) }
    var activeLeftDrawer by remember { mutableStateOf<LeftEdgeZone?>(null) }
    var cursorUnshiftedPos by remember { mutableStateOf(touchEngine.currentCursorUnliftedScreenPos()) }
    var surfaceViewRef by remember { mutableStateOf<SurfaceView?>(null) }
    var cursorViewRef by remember { mutableStateOf<LocalCursorOverlayView?>(null) }
    var activeRipples by remember { mutableStateOf<List<TouchFeedbackEvent>>(emptyList()) }
    var bannerText by remember { mutableStateOf<String?>(null) }

    // Synchronous zero-lag transform propagation: updates SurfaceView, LocalCursorOverlayView,
    // and Compose state in the EXACT same frame so edge-shifting never drifts or jitters.
    fun syncTransformAndCursorImmediately() {
        val vp = touchEngine.viewportTransform
        viewportTransform = vp
        cursorUnshiftedPos = touchEngine.currentCursorUnliftedScreenPos()
        surfaceViewRef?.let { sv ->
            val svt = vp.surfaceViewTransform()
            val fit = vp.aspectFitRect()
            sv.pivotX = 0f
            sv.pivotY = 0f
            sv.scaleX = svt.scaleX
            sv.scaleY = svt.scaleY
            sv.translationX = svt.translationX - fit.left
            sv.translationY = svt.translationY - fit.top
        }
        cursorViewRef?.requestCursorRedraw()
    }

    fun applyEdgeShiftImmediately(shift: Offset) {
        val targetX = if (showVirtualMouseWheel && virtualMouseExpanded) shift.x else 0f
        val targetY = if (showVirtualMouseWheel && virtualMouseExpanded) shift.y else 0f
        touchEngine.setCanvasEdgeOffsets(targetX, targetY)
        syncTransformAndCursorImmediately()
    }

    LaunchedEffect(showVirtualMouseWheel, virtualMouseExpanded) {
        if (!showVirtualMouseWheel || !virtualMouseExpanded) {
            virtualMouseBtnPressed = false
            virtualMousePointerDragging = false
            leftBarTriggersVisible = false
            touchEngine.setCanvasEdgeOffsets(0f, 0f)
            syncTransformAndCursorImmediately()
        } else {
            syncTransformAndCursorImmediately()
        }
    }

    LaunchedEffect(sessionState is FfiSessionState.Connected) {
        if (sessionState !is FfiSessionState.Connected) {
            activeLeftDrawer = null
            trackpadPointerDragging = false
            virtualMousePointerDragging = false
            leftBarTriggersVisible = false
            touchEngine.setCanvasEdgeOffsets(0f, 0f)
            syncTransformAndCursorImmediately()
        }
    }

    DisposableEffect(Unit) {
        onDispose {
            touchEngine.setCanvasEdgeOffsets(0f, 0f)
        }
    }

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
            trackpadPointerDragging = touchEngine.isPointerDragActive()
            viewportTransform = touchEngine.viewportTransform
        }
    }
    val doubleTapHoldRunnable = remember(touchEngine) {
        Runnable {
            touchEngine.checkDoubleTapHold(SystemClock.uptimeMillis())
            trackpadPointerDragging = touchEngine.isPointerDragActive()
            viewportTransform = touchEngine.viewportTransform
        }
    }

    DisposableEffect(touchEngine) {
        onDispose {
            mainHandler.removeCallbacks(longPressRunnable)
            mainHandler.removeCallbacks(doubleTapHoldRunnable)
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
        syncTransformAndCursorImmediately()
        onDispose { }
    }

    val svTransform = viewportTransform.surfaceViewTransform()
    val fitRect = viewportTransform.aspectFitRect()
    val density = LocalDensity.current
    val svWidthDp = with(density) { fitRect.width.toDp() }
    val svHeightDp = with(density) { fitRect.height.toDp() }
    val leftStripWidthDp = WujieLeftEdgeHelper.computeLeftStripWidthDp(with(density) { fitRect.left.toDp().value }).dp
    val leftStripWidthPx = with(density) { leftStripWidthDp.toPx() }
    val rightSidebarWidthPx = if (sidebarVisible) with(density) { RIGHT_SIDEBAR_WIDTH_DP.toPx() } else 0f
    val effectiveDisplays = remember(reportedMonitors, videoWidth, videoHeight) {
        WujieLeftEdgeHelper.effectiveDisplays(reportedMonitors, videoWidth, videoHeight)
    }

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
                    syncTransformAndCursorImmediately()
                }
            },
    ) {
        // Zero-copy hardware MediaCodec SurfaceView laid out directly at aspectFitRect:
        // - Zero TextureView/HWUI black-screen risk on ColorOS/Adreno/MediaTek hardware decoders.
        // - Zero View.translationX at 1.0x zoom (real Android layout bounds == aspectFitRect).
        AndroidView(
            factory = { ctx ->
                SurfaceView(ctx).apply {
                    contentDescription = "RemoteSurfaceView"
                    importantForAccessibility = android.view.View.IMPORTANT_FOR_ACCESSIBILITY_YES
                    holder.addCallback(mediaPipeline)
                    surfaceViewRef = this
                }
            },
            update = { sv ->
                surfaceViewRef = sv
                sv.pivotX = 0f
                sv.pivotY = 0f
                sv.scaleX = svTransform.scaleX
                sv.scaleY = svTransform.scaleY
                sv.translationX = svTransform.translationX - fitRect.left
                sv.translationY = svTransform.translationY - fitRect.top
            },
            modifier = Modifier
                .offset { IntOffset(fitRect.left.roundToInt(), fitRect.top.roundToInt()) }
                .size(svWidthDp, svHeightDp),
        )

        // 120Hz local cursor overlay shown in Pointer mode OR whenever the Virtual Mouse is expanded
        // (matching UU Remote: Virtual Mouse works seamlessly even while in Direct Touch mode!).
        val showLocalCursor = inputMode == InputMode.TRACKPAD || (showVirtualMouseWheel && virtualMouseExpanded)
        if (showLocalCursor) {
            AndroidView(
                factory = { ctx ->
                    LocalCursorOverlayView(
                        context = ctx,
                        model = cursorModel,
                        viewportTransformProvider = { touchEngine.viewportTransform },
                    ).also { cursorViewRef = it }
                },
                update = { view ->
                    cursorViewRef = view
                    view.setButtonPressedHighlight(virtualMouseBtnPressed)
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
                    trackpadPointerDragging = touchEngine.isPointerDragActive()
                    syncTransformAndCursorImmediately()
                    mainHandler.removeCallbacks(longPressRunnable)
                    mainHandler.removeCallbacks(doubleTapHoldRunnable)
                    if (touchEngine.isWaitingForLongPress()) {
                        val remainingMs = (touchEngine.longPressDeadlineMs() - motionEvent.eventTime)
                            .coerceIn(16L, touchSettings.longPressMs)
                        mainHandler.postDelayed(longPressRunnable, remainingMs)
                    } else if (touchEngine.isWaitingForDoubleTapHold()) {
                        val remainingMs = (touchEngine.doubleTapHoldDeadlineMs() - motionEvent.eventTime)
                            .coerceIn(16L, 120L)
                        mainHandler.postDelayed(doubleTapHoldRunnable, remainingMs)
                    }
                    if (touchEngine.isInertialScrollActive()) {
                        startInertialTicker?.invoke()
                    }
                    handled
                },
        )

        // UU Remote & Wujie-style clean landscape overlays:
        // - ZERO persistent bar at TopCenter when Connected!
        // - Left black-bar vertical monospace stats when toggled on via Signal Bars / Drawer.
        val isConnected = sessionState is FfiSessionState.Connected
        if (!isConnected || !firstFrameRendered) {
            ConnectingStatusChip(
                sessionState = sessionState,
                modifier = Modifier.align(Alignment.Center),
            )
        }
        if (isConnected) {
            if (firstFrameRendered && renderStalled) {
                Surface(
                    modifier = Modifier
                        .align(Alignment.TopCenter)
                        .statusBarsPadding()
                        .padding(top = 10.dp),
                    shape = androidx.compose.foundation.shape.RoundedCornerShape(999.dp),
                    color = Color(0xCC0C1018),
                ) {
                    Text(
                        text = "画面同步中...",
                        color = Color(0xFFFBBF24),
                        fontSize = 11.5.sp,
                        fontWeight = FontWeight.Medium,
                        modifier = Modifier.padding(horizontal = 12.dp, vertical = 5.dp),
                    )
                }
            }
            if (showConnectionHud) {
                LeftTelemetryOverlay(
                    sessionState = sessionState,
                    stats = stats,
                    videoHeight = videoHeight,
                    renderedFps = renderedFps,
                    excessRttMs = excessRttMs,
                    renderStalled = renderStalled,
                    modifier = Modifier
                        .align(Alignment.TopStart)
                        .statusBarsPadding()
                        .padding(start = 10.dp, top = 16.dp),
                )
            }
            if (viewportTransform.scale > 1.05f) {
                ZoomResetChip(
                    zoomScale = viewportTransform.scale,
                    onResetZoom = {
                        touchEngine.resetZoom()
                        syncTransformAndCursorImmediately()
                        showBanner("已还原 1.0x 画面比例")
                    },
                    modifier = Modifier
                        .align(Alignment.TopEnd)
                        .statusBarsPadding()
                        .padding(
                            top = 8.dp,
                            end = if (sidebarVisible) RIGHT_SIDEBAR_WIDTH_DP + 10.dp else 12.dp,
                        ),
                )
            }
        }

        // Wujie-style 5-zone radial virtual mouse wheel + dynamic left black-bar dual-thumb triggers.
        // Available independently in BOTH Touch & Pointer modes!
        if (isConnected && showVirtualMouseWheel) {
            RadialVirtualMouseOverlay(
                containerWidthPx = viewSizeW,
                containerHeightPx = viewSizeH,
                leftBarWidthPx = leftStripWidthPx,
                rightSidebarWidthPx = rightSidebarWidthPx,
                showLeftMouseButtons = showLeftMouseButtons,
                showLeftTelemetry = showConnectionHud,
                touchSettings = touchSettings,
                expanded = virtualMouseExpanded,
                cursorUnshiftedScreenPos = cursorUnshiftedPos,
                hasActiveLeftDrawer = activeLeftDrawer != null,
                initialCollapsedNormX = radialMouseNormX,
                initialCollapsedNormY = radialMouseNormY,
                verticalBias = sidebarVerticalBias,
                onCollapsedPosNormChanged = onUpdateRadialMouseNormPos,
                onCanvasEdgeShiftChange = { shift -> applyEdgeShiftImmediately(shift) },
                onExpandedChange = { expanded ->
                    virtualMouseExpanded = expanded
                    if (expanded) {
                        if (showLeftMouseButtons) {
                            activeLeftDrawer = null
                        }
                        touchEngine.syncCursorForVirtualMouseOpen()
                        syncTransformAndCursorImmediately()
                    } else {
                        touchEngine.setCanvasEdgeOffsets(0f, 0f)
                        syncTransformAndCursorImmediately()
                    }
                },
                onAnyButtonPressedChange = { pressed -> virtualMouseBtnPressed = pressed },
                onPointerDragActiveChange = { dragging -> virtualMousePointerDragging = dragging },
                onLeftBarTriggersVisibleChange = { visible -> leftBarTriggersVisible = visible },
                getCursorUnliftedScreenPos = { touchEngine.currentCursorUnliftedScreenPos() },
                onMoveCursorByScreenDeltaApplied = { dx, dy ->
                    val applied = touchEngine.moveCursorDirectScreenDeltaApplied(dx, dy)
                    syncTransformAndCursorImmediately()
                    applied
                },
                onSendMouseButton = { btn, pressed ->
                    touchEngine.sendSyncedMouseButton(btn, pressed)
                },
                onSendMouseWheel = { dx, dy ->
                    touchEngine.sendSyncedMouseWheel(dx, dy)
                },
                modifier = Modifier
                    .fillMaxSize()
                    .zIndex(1.5f),
            )
        }

        // Pure 无界趣连 Left Black-Bar 3-Zone Edge Drawers + Vertical Monitor Swipe + `拖动` badge.
        // Idle strip stays at zIndex 0.5f (above desktop touch capture, below radial virtual mouse so
        // it can never trap the collapsed icon or steal `左键` petal taps); lifts to zIndex 2.5f
        // whenever a left drawer is open without remounting the active swipe gesture stream!
        if (isConnected) {
            WujieLeftEdgePanelsOverlay(
                stripWidthDp = leftStripWidthDp,
                suppressedByMouseTriggers = leftBarTriggersVisible,
                showLeftTelemetry = showConnectionHud,
                isPointerDragging = trackpadPointerDragging || virtualMousePointerDragging,
                activeDrawer = activeLeftDrawer,
                onActiveDrawerChange = { zone -> activeLeftDrawer = zone },
                currentHostName = currentHostName,
                activeRoomId = activeRoomId,
                displays = effectiveDisplays,
                activeMonitorIndex = activeMonitorIndex,
                onlineHosts = onlineHosts,
                keySender = keySender,
                onSelectMonitor = { targetIndex ->
                    if (effectiveDisplays.size <= 1) {
                        showBanner("当前主机仅 1 台显示器")
                    } else if (targetIndex != activeMonitorIndex) {
                        touchEngine.cancelAllActiveInputs()
                        trackpadPointerDragging = false
                        rustBridge.switchMonitor(targetIndex)
                        showBanner("已切换至显示器 ${targetIndex + 1}")
                    }
                },
                onSwitchMonitorByDelta = { delta ->
                    val outcome = WujieLeftEdgeHelper.computeNextMonitor(
                        displays = effectiveDisplays,
                        activeIndex = activeMonitorIndex,
                        delta = delta,
                    )
                    if (outcome.changed) {
                        touchEngine.cancelAllActiveInputs()
                        trackpadPointerDragging = false
                        rustBridge.switchMonitor(outcome.nextIndex)
                    }
                    if (outcome.toastMessage.isNotEmpty()) {
                        showBanner(outcome.toastMessage)
                    }
                },
                onSwitchHost = { host ->
                    mainHandler.removeCallbacks(longPressRunnable)
                    mainHandler.removeCallbacks(doubleTapHoldRunnable)
                    keyboardBarVisible = false
                    activeLeftDrawer = null
                    virtualMouseExpanded = false
                    virtualMouseBtnPressed = false
                    virtualMousePointerDragging = false
                    trackpadPointerDragging = false
                    leftBarTriggersVisible = false
                    touchEngine.setCanvasEdgeOffsets(0f, 0f)
                    syncTransformAndCursorImmediately()
                    touchEngine.cancelAllActiveInputs()
                    rustBridge.connectOnlineHost(host)
                },
                onShowBanner = { msg -> showBanner(msg) },
                modifier = Modifier
                    .fillMaxSize()
                    .zIndex(if (activeLeftDrawer != null) 2.5f else 0.5f),
            )
        }

        // UU Remote & Wujie Right Sidebar (+ vertical scroll strip), Slide-Over Drawer, Keyboard Bar & Toast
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
            showVirtualMouseWheel = showVirtualMouseWheel,
            onToggleVirtualMouseWheel = { enabled ->
                if (!enabled) {
                    virtualMouseExpanded = false
                    virtualMouseBtnPressed = false
                    virtualMousePointerDragging = false
                    leftBarTriggersVisible = false
                    touchEngine.setCanvasEdgeOffsets(0f, 0f)
                    syncTransformAndCursorImmediately()
                }
                onToggleVirtualMouseWheel(enabled)
            },
            showLeftMouseButtons = showLeftMouseButtons,
            onToggleLeftMouseButtons = onToggleLeftMouseButtons,
            sidebarVisible = sidebarVisible,
            onToggleSidebarVisible = { sidebarVisible = !sidebarVisible },
            keyboardBarVisible = keyboardBarVisible,
            bannerText = bannerText,
            panelUiState = panelUiState,
            onPanelUiStateChange = { panelUiState = it },
            keySender = keySender,
            onToggleInputMode = { newMode ->
                touchEngine.setInputMode(newMode)
                trackpadPointerDragging = false
                inputMode = touchEngine.mode
                onPersistTouchSettings(inputMode, touchSettings)
                showBanner(
                    when (newMode) {
                        InputMode.TRACKPAD -> "鼠标指针：滑移指针 · 点开虚拟鼠标轮盘可精控左/右/中键与滚轮"
                        InputMode.DIRECT_TOUCH -> "屏幕触控：直通 Windows 原生多点触控"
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
                syncTransformAndCursorImmediately()
                showBanner("已还原 1.0x 画面比例")
            },
            keyboardDockedTop = keyboardDockedTop,
            onToggleKeyboardDock = onToggleKeyboardDock,
            sidebarVerticalBias = sidebarVerticalBias,
            onAdjustVerticalBias = onAdjustVerticalBias,
            onSetZoomScale = { scale ->
                touchEngine.setZoomScale(scale)
                syncTransformAndCursorImmediately()
                showBanner(if (scale <= 1.05f) "已还原 1.0x 画面比例" else "已缩放至 ${"%.1f".format(scale)}x")
            },
            onSendQualityConfig = { cfg -> rustBridge.sendQualityConfig(cfg) },
            onSendDisplayConfig = { cfg -> rustBridge.sendDisplayConfig(cfg) },
            onSetTransportMode = { mode -> rustBridge.setTransportMode(mode) },
            onPushClipboard = {
                onPushClipboard()
                showBanner("已同步本机剪贴板到电脑")
            },
            onRequestIdr = {
                mediaPipeline.requestManualRefreshIdr()
                showBanner("已请求刷新关键帧")
            },
            onDisconnect = {
                mainHandler.removeCallbacks(longPressRunnable)
                mainHandler.removeCallbacks(doubleTapHoldRunnable)
                keyboardBarVisible = false
                activeLeftDrawer = null
                virtualMouseExpanded = false
                virtualMouseBtnPressed = false
                virtualMousePointerDragging = false
                trackpadPointerDragging = false
                leftBarTriggersVisible = false
                touchEngine.setCanvasEdgeOffsets(0f, 0f)
                syncTransformAndCursorImmediately()
                touchEngine.cancelAllActiveInputs()
                rustBridge.disconnect()
            },
            onSendMouseWheel = { dx, dy ->
                touchEngine.sendSyncedMouseWheel(dx, dy)
            },
            onRightDrawerExpandedChange = { expanded ->
                if (expanded) {
                    activeLeftDrawer = null
                }
            },
            excessRttMs = excessRttMs,
            renderStalled = renderStalled,
            modifier = Modifier
                .fillMaxSize()
                .zIndex(3.5f),
        )
    }
}
