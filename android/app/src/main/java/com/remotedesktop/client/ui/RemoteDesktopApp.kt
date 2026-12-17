package com.remotedesktop.client.ui

import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.view.Choreographer
import android.view.MotionEvent
import android.view.SurfaceView
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.widthIn
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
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
import androidx.compose.ui.platform.LocalContext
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
import com.remotedesktop.client.ui.theme.ThemeMode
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
    onPushClipboard: () -> Boolean,
    stickyModifierTracker: StickyModifierTracker? = null,
    pendingDeepLinkUri: String? = null,
    onDismissPendingDeepLink: () -> Unit = {},
) {
    val sessionState by rustBridge.sessionState.collectAsState()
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
    val context = LocalContext.current
    val unlockStore = remember(context) { SecureUnlockCredentialStore(context) }
    var unlockStoreVersion by remember { mutableIntStateOf(0) }
    val savedUnlockHostCount = remember(unlockStoreVersion) { unlockStore.savedHostCount() }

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
        themeMode = if (showStreamView) ThemeMode.DARK else uiSettings.themeMode,
        useMonet = if (showStreamView) false else uiSettings.useMonet,
        enableFloatingBottomBar = uiSettings.enableFloatingBottomBar,
        enableLiquidGlass = uiSettings.enableLiquidGlass,
        enableBlur = uiSettings.enableBlur,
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
                quickShortcutsJson = uiSettings.quickShortcutsJson,
                onUpdateQuickShortcutsJson = { json ->
                    appPreferences.updateSettings { it.copy(quickShortcutsJson = json) }
                },
                unlockStore = unlockStore,
                onUnlockStoreChanged = { unlockStoreVersion++ },
                onPushClipboard = onPushClipboard,
                stickyModifierTracker = stickyModifierTracker,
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
                savedUnlockHostCount = savedUnlockHostCount,
                onClearAllUnlockCredentials = {
                    unlockStore.clearAll()
                    unlockStoreVersion++
                },
            )
        }

        if (pendingDeepLinkUri != null) {
            val preview = remember(pendingDeepLinkUri) {
                runCatching { rustBridge.previewDeepLinkUri(pendingDeepLinkUri) }.getOrNull()
            }
            DeepLinkConfirmationDialog(
                uri = pendingDeepLinkUri,
                previewTitle = preview?.title,
                previewSummary = preview?.summary,
                previewKind = preview?.kind,
                onConfirm = {
                    val uriToApply = pendingDeepLinkUri
                    onDismissPendingDeepLink()
                    rustBridge.confirmAndProcessDeepLink(uriToApply)
                },
                onDismiss = onDismissPendingDeepLink,
            )
        }
    }
}

@Composable
internal fun DeepLinkConfirmationDialog(
    uri: String,
    previewTitle: String?,
    previewSummary: String?,
    previewKind: String?,
    onConfirm: () -> Unit,
    onDismiss: () -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    val isConfig = previewKind == "relay_cfg" || previewKind == "relay_config" || uri.startsWith("rp-cfg://")
    val hasValidPreview = !previewTitle.isNullOrBlank() && !previewSummary.isNullOrBlank()

    AlertDialog(
        onDismissRequest = onDismiss,
        title = {
            Text(
                text = if (hasValidPreview) previewTitle.orEmpty() else "无法识别的外部链接",
                fontWeight = FontWeight.Bold,
                color = colors.onSurface,
            )
        },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                if (hasValidPreview) {
                    Text(
                        text = previewSummary.orEmpty(),
                        color = colors.onSurface,
                        fontSize = 13.5.sp,
                        lineHeight = 19.sp,
                    )
                    Text(
                        text = if (isConfig) {
                            "确认后将保存并覆盖当前私有 VPS 接入码，请确认该链接来自可信来源。"
                        } else {
                            "确认后将配对并连接至该远程主机，同时开放输入控制与双向剪贴板同步。请仅确认可信来源的链接。"
                        },
                        color = colors.onSurfaceVariant,
                        fontSize = 12.sp,
                        lineHeight = 17.sp,
                    )
                } else {
                    Text(
                        text = "该外部链接格式无效或不受支持，已拒绝自动执行。",
                        color = colors.onSurfaceVariant,
                        fontSize = 13.sp,
                        lineHeight = 18.sp,
                    )
                }
            }
        },
        confirmButton = {
            if (hasValidPreview) {
                TextButton(onClick = onConfirm) {
                    Text(
                        text = if (isConfig) "确认应用配置" else "确认配对并连接",
                        fontWeight = FontWeight.Bold,
                    )
                }
            } else {
                TextButton(onClick = onDismiss) {
                    Text("关闭")
                }
            }
        },
        dismissButton = if (hasValidPreview) {
            {
                TextButton(onClick = onDismiss) {
                    Text("取消")
                }
            }
        } else {
            null
        },
    )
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
    quickShortcutsJson: String,
    onUpdateQuickShortcutsJson: (String) -> Unit,
    unlockStore: SecureUnlockCredentialStore,
    onUnlockStoreChanged: () -> Unit,
    onPushClipboard: () -> Boolean,
    stickyModifierTracker: StickyModifierTracker? = null,
    onPersistTouchSettings: (InputMode, TouchSettings) -> Unit,
) {
    val haptic = LocalHapticFeedback.current
    val hostView = LocalView.current
    val safeInsets = rememberSafeEdgeInsets()
    val stats by rustBridge.stats.collectAsState()
    val hostLockState by rustBridge.hostLockState.collectAsState()
    var inputMode by remember { mutableStateOf(touchEngine.mode) }
    var touchSettings by remember { mutableStateOf(touchEngine.settings) }
    var zoomEnabled by remember { mutableStateOf(touchEngine.zoomEnabled) }
    var viewportTransform by remember { mutableStateOf(touchEngine.viewportTransform) }
    var viewSizeW by remember { mutableStateOf(0f) }
    var viewSizeH by remember { mutableStateOf(0f) }
    val firstFrameRendered by mediaPipeline.firstFrameRenderedFlow.collectAsState()
    val renderedFps by mediaPipeline.renderedFpsFlow.collectAsState()
    val renderStalled by mediaPipeline.renderStalledFlow.collectAsState()
    val excessRttMs by rustBridge.excessRttMs.collectAsState()
    var panelUiState by remember { mutableStateOf(ControlPanelUiState()) }
    var drawerExpanded by remember { mutableStateOf(false) }
    var leftQuickRailExpanded by remember { mutableStateOf(false) }
    var keyboardBarVisible by remember { mutableStateOf(false) }
    var sidebarVisible by remember { mutableStateOf(true) }
    var virtualMouseExpanded by remember { mutableStateOf(false) }
    var virtualMouseBtnPressed by remember { mutableStateOf(false) }
    var leftMouseTriggersVisible by remember { mutableStateOf(false) }
    var lastBackPressMs by remember { mutableStateOf(0L) }
    var cursorUnshiftedPos by remember { mutableStateOf(touchEngine.currentCursorUnliftedScreenPos()) }
    var surfaceViewRef by remember { mutableStateOf<SurfaceView?>(null) }
    var cursorViewRef by remember { mutableStateOf<LocalCursorOverlayView?>(null) }
    var activeRipples by remember { mutableStateOf<List<TouchFeedbackEvent>>(emptyList()) }
    var bannerText by remember { mutableStateOf<String?>(null) }
    var isUnlocking by remember { mutableStateOf(false) }
    var showUnlockPasswordDialog by remember { mutableStateOf(false) }
    var unlockDialogShouldSubmit by remember { mutableStateOf(false) }
    var localCredVersion by remember { mutableIntStateOf(0) }
    var lastSeenUipiSeq by remember { mutableStateOf(0u) }
    val hostCredKey = activeRoomId?.takeIf { it.isNotBlank() } ?: currentHostName
    val hasSavedUnlockPassword = remember(hostCredKey, localCredVersion) {
        unlockStore.hasCredential(hostCredKey)
    }
    val quickShortcutItems = remember(quickShortcutsJson) {
        QuickShortcutDefaults.deserialize(quickShortcutsJson)
    }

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
            touchEngine.setCanvasEdgeOffsets(0f, 0f)
            syncTransformAndCursorImmediately()
        } else {
            syncTransformAndCursorImmediately()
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
    val ownedStickyTracker = remember(keySender) { StickyModifierTracker(keySender) }
    val effectiveStickyTracker = stickyModifierTracker ?: ownedStickyTracker

    fun showBanner(msg: String) {
        bannerText = msg
    }

    LaunchedEffect(activeRoomId) {
        panelUiState = ControlPanelUiState(directCommitEnabled = panelUiState.directCommitEnabled)
        zoomEnabled = false
        touchEngine.setZoomEnabled(false)
        syncTransformAndCursorImmediately()
        isUnlocking = false
        lastSeenUipiSeq = 0u
    }

    LaunchedEffect(hostLockState) {
        if (!hostLockState.locked || !hostLockState.statusHint.isNullOrBlank()) {
            isUnlocking = false
        }
        if (hostLockState.uipiBlockedSeq > lastSeenUipiSeq) {
            lastSeenUipiSeq = hostLockState.uipiBlockedSeq
            showBanner("该窗口为管理员权限，请在电脑端开启「系统增强服务」即可点击")
        }
    }

    LaunchedEffect(isUnlocking) {
        if (isUnlocking) {
            delay(5_000L)
            isUnlocking = false
        }
    }

    LaunchedEffect(sessionState is FfiSessionState.Connected) {
        if (sessionState !is FfiSessionState.Connected) {
            effectiveStickyTracker.releaseAll()
            drawerExpanded = false
            leftQuickRailExpanded = false
            keyboardBarVisible = false
            isUnlocking = false
            touchEngine.setCanvasEdgeOffsets(0f, 0f)
            syncTransformAndCursorImmediately()
        }
    }

    DisposableEffect(effectiveStickyTracker) {
        onDispose {
            effectiveStickyTracker.releaseAll()
            touchEngine.setCanvasEdgeOffsets(0f, 0f)
        }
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
                    val nextOpen = !keyboardBarVisible
                    if (nextOpen) drawerExpanded = false
                    keyboardBarVisible = nextOpen
                    showBanner(if (nextOpen) "三指轻点：已打开快捷键盘" else "三指轻点：已收起键盘")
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
    val doubleTapHoldRunnable = remember(touchEngine) {
        Runnable {
            touchEngine.checkDoubleTapHold(SystemClock.uptimeMillis())
            viewportTransform = touchEngine.viewportTransform
        }
    }

    DisposableEffect(cursorModel) {
        cursorModel.setHostJumpListener { _, _ ->
            mainHandler.post {
                cursorUnshiftedPos = touchEngine.currentCursorUnliftedScreenPos()
            }
        }
        onDispose {
            cursorModel.setHostJumpListener(null)
        }
    }

    fun performDisconnect() {
        mainHandler.removeCallbacks(longPressRunnable)
        mainHandler.removeCallbacks(doubleTapHoldRunnable)
        drawerExpanded = false
        keyboardBarVisible = false
        virtualMouseExpanded = false
        virtualMouseBtnPressed = false
        touchEngine.setCanvasEdgeOffsets(0f, 0f)
        syncTransformAndCursorImmediately()
        effectiveStickyTracker.releaseAll()
        touchEngine.cancelAllActiveInputs()
        rustBridge.disconnect()
    }

    // Priority back-gesture stack prevents Android edge-back swipe from abruptly dropping the session.
    BackHandler(enabled = true) {
        when {
            leftQuickRailExpanded -> leftQuickRailExpanded = false
            drawerExpanded -> drawerExpanded = false
            keyboardBarVisible -> keyboardBarVisible = false
            virtualMouseExpanded -> {
                virtualMouseExpanded = false
                touchEngine.setCanvasEdgeOffsets(0f, 0f)
                syncTransformAndCursorImmediately()
            }
            else -> {
                val now = SystemClock.elapsedRealtime()
                if (now - lastBackPressMs in 1L..2_000L) {
                    performDisconnect()
                } else {
                    lastBackPressMs = now
                    showBanner("再次返回退出远控")
                }
            }
        }
    }

    DisposableEffect(touchEngine) {
        onDispose {
            mainHandler.removeCallbacks(longPressRunnable)
            mainHandler.removeCallbacks(doubleTapHoldRunnable)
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
    val leftStripWidthDp = with(density) { fitRect.left.toDp().value.coerceIn(52f, 64f) }.dp
    val leftStripWidthPx = with(density) { leftStripWidthDp.toPx() }
    val rightReservedEndDp = computeRightOverlayReservedEndDp(sidebarVisible, safeInsets.end)
    val rightSidebarWidthPx = with(density) { rightReservedEndDp.toPx() }
    val effectiveDisplays = remember(reportedMonitors, videoWidth, videoHeight) {
        effectiveRemoteDisplays(reportedMonitors, videoWidth, videoHeight)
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
                .size(svWidthDp, svHeightDp)
                .zIndex(0f),
        )

        // 120Hz local cursor overlay rendered at z = 6f strictly ABOVE the radial virtual mouse (z = 5f)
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
                modifier = Modifier
                    .fillMaxSize()
                    .zIndex(6f),
            )
        }

        // 0ms visual touch ripples in mouse mode (Windows draws native touch feedback in Win Touch mode)
        if (inputMode == InputMode.TRACKPAD) {
            TouchFeedbackOverlay(
                feedbackEvents = activeRipples,
                onPruneExpired = { nowMs ->
                    activeRipples = activeRipples.filter { (nowMs - it.timestampMs) < 460L }
                },
                modifier = Modifier
                    .fillMaxSize()
                    .zIndex(1f),
            )
        }

        // Expose active RemoteSurfaceView node to accessibility/UIAutomator without occlusion by full-screen overlay
        Box(
            modifier = Modifier
                .size(1.dp)
                .semantics { contentDescription = "RemoteSurfaceView" },
        )

        // Dedicated sibling touch capture layer placed below chrome & virtual mouse in Z-order
        Box(
            modifier = Modifier
                .fillMaxSize()
                .zIndex(2f)
                .pointerInteropFilter { motionEvent ->
                    if (motionEvent.actionMasked == MotionEvent.ACTION_DOWN) {
                        hostView.requestUnbufferedDispatch(motionEvent)
                        // Cleanly dismiss native soft keyboard when tapping remote desktop outside IME
                        if (keyboardBarVisible) {
                            keyboardBarVisible = false
                        }
                    }
                    val handled = touchEngine.onAndroidMotionEvent(motionEvent)
                    syncTransformAndCursorImmediately()
                    mainHandler.removeCallbacks(longPressRunnable)
                    mainHandler.removeCallbacks(doubleTapHoldRunnable)
                    if (touchEngine.isWaitingForLongPress()) {
                        val remainingMs = (touchEngine.longPressDeadlineMs() - motionEvent.eventTime)
                            .coerceIn(16L, touchSettings.longPressMs)
                        mainHandler.postDelayed(longPressRunnable, remainingMs)
                    } else if (touchEngine.isWaitingForDoubleTapHold()) {
                        val remainingMs = (touchEngine.doubleTapHoldDeadlineMs() - motionEvent.eventTime)
                            .coerceIn(16L, 180L)
                        mainHandler.postDelayed(doubleTapHoldRunnable, remainingMs)
                    }
                    if (touchEngine.isInertialScrollActive()) {
                        startInertialTicker?.invoke()
                    }
                    handled
                },
        )

        val isConnected = sessionState is FfiSessionState.Connected
        if (!isConnected || !firstFrameRendered) {
            ConnectingStatusChip(
                sessionState = sessionState,
                modifier = Modifier
                    .align(Alignment.Center)
                    .zIndex(4f),
            )
        }
        if (isConnected) {
            if (firstFrameRendered && renderStalled) {
                Surface(
                    modifier = Modifier
                        .align(Alignment.TopCenter)
                        .zIndex(4f)
                        .padding(top = safeInsets.top + 10.dp),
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
            if (showConnectionHud && !leftQuickRailExpanded) {
                val leftBlackBarDp = with(density) { fitRect.left.toDp() }
                val maxHudWidthDp = (leftBlackBarDp - 12.dp).coerceIn(58.dp, 88.dp)
                LeftTelemetryOverlay(
                    sessionState = sessionState,
                    stats = stats,
                    videoHeight = videoHeight,
                    renderedFps = renderedFps,
                    excessRttMs = excessRttMs,
                    renderStalled = renderStalled,
                    modifier = Modifier
                        .align(Alignment.TopStart)
                        .zIndex(3f)
                        .padding(start = 8.dp, top = safeInsets.top + 8.dp)
                        .widthIn(max = maxHudWidthDp),
                )
            }
            if (effectiveDisplays.size > 1 && !leftMouseTriggersVisible && !leftQuickRailExpanded) {
                LeftMonitorSwitchPill(
                    displays = effectiveDisplays,
                    activeMonitorIndex = activeMonitorIndex,
                    onCycleMonitor = {
                        val next = (activeMonitorIndex + 1) % effectiveDisplays.size
                        effectiveStickyTracker.releaseAll()
                        touchEngine.cancelAllActiveInputs()
                        rustBridge.switchMonitor(next)
                        showBanner("已切换至显示器 ${next + 1}")
                    },
                    modifier = Modifier
                        .align(Alignment.BottomStart)
                        .zIndex(4f)
                        .padding(start = 8.dp, bottom = safeInsets.bottom + 18.dp),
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
                        .zIndex(3f)
                        .padding(
                            top = safeInsets.top + 8.dp,
                            end = rightReservedEndDp + 10.dp,
                        ),
                )
            }
        }

        // Rigid 5-zone radial virtual mouse wheel + left-edge dual-thumb triggers (z = 5f, below cursor z = 6f).
        // Hide the collapsed mouse ball while the translucent right control drawer is open so it never peeks through glass.
        if (isConnected && showVirtualMouseWheel && !(drawerExpanded && !virtualMouseExpanded)) {
            RadialVirtualMouseOverlay(
                containerWidthPx = viewSizeW,
                containerHeightPx = viewSizeH,
                leftBarWidthPx = leftStripWidthPx,
                rightSidebarWidthPx = rightSidebarWidthPx,
                safeInsets = safeInsets,
                showLeftMouseButtons = showLeftMouseButtons,
                showLeftTelemetry = showConnectionHud,
                touchSettings = touchSettings,
                expanded = virtualMouseExpanded,
                cursorUnshiftedScreenPos = cursorUnshiftedPos,
                initialCollapsedNormX = radialMouseNormX,
                initialCollapsedNormY = radialMouseNormY,
                verticalBias = sidebarVerticalBias,
                onCollapsedPosNormChanged = onUpdateRadialMouseNormPos,
                onCanvasEdgeShiftChange = { shift -> applyEdgeShiftImmediately(shift) },
                onExpandedChange = { expanded ->
                    virtualMouseExpanded = expanded
                    if (expanded) {
                        touchEngine.syncCursorForVirtualMouseOpen()
                        syncTransformAndCursorImmediately()
                    } else {
                        touchEngine.setCanvasEdgeOffsets(0f, 0f)
                        syncTransformAndCursorImmediately()
                    }
                },
                onAnyButtonPressedChange = { pressed -> virtualMouseBtnPressed = pressed },
                onPointerDragActiveChange = {},
                onLeftBarTriggersVisibleChange = { visible -> leftMouseTriggersVisible = visible },
                hasActiveLeftDrawer = leftQuickRailExpanded,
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
                    .zIndex(5f),
            )
        }

        // Right Sidebar (with conditional `屏1/2` button), Slide-Over Drawer, Keyboard Bar & Toast (z = 7f)
        FloatingOrbAndControls(
            sessionState = sessionState,
            stats = stats,
            safeInsets = safeInsets,
            displays = effectiveDisplays,
            activeMonitorIndex = activeMonitorIndex,
            onCycleMonitor = {
                if (effectiveDisplays.size > 1) {
                    val next = (activeMonitorIndex + 1) % effectiveDisplays.size
                    effectiveStickyTracker.releaseAll()
                    touchEngine.cancelAllActiveInputs()
                    rustBridge.switchMonitor(next)
                    showBanner("已切换至显示器 ${next + 1}")
                }
            },
            onSelectMonitor = { targetIndex ->
                if (effectiveDisplays.size > 1 && targetIndex != activeMonitorIndex) {
                    effectiveStickyTracker.releaseAll()
                    touchEngine.cancelAllActiveInputs()
                    rustBridge.switchMonitor(targetIndex)
                    showBanner("已切换至显示器 ${targetIndex + 1}")
                }
            },
            onlineHosts = onlineHosts,
            activeRoomId = activeRoomId,
            onSwitchHost = { host ->
                mainHandler.removeCallbacks(longPressRunnable)
                mainHandler.removeCallbacks(doubleTapHoldRunnable)
                drawerExpanded = false
                keyboardBarVisible = false
                virtualMouseExpanded = false
                virtualMouseBtnPressed = false
                panelUiState = ControlPanelUiState(directCommitEnabled = panelUiState.directCommitEnabled)
                touchEngine.setCanvasEdgeOffsets(0f, 0f)
                syncTransformAndCursorImmediately()
                effectiveStickyTracker.releaseAll()
                touchEngine.cancelAllActiveInputs()
                rustBridge.connectOnlineHost(host)
            },
            renderedFps = renderedFps,
            drawerExpandedOverride = drawerExpanded,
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
                val next = !keyboardBarVisible
                if (next) {
                    drawerExpanded = false
                    leftQuickRailExpanded = false
                }
                keyboardBarVisible = next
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
                val sent = onPushClipboard()
                showBanner(if (sent) "已同步本机剪贴板到电脑" else "剪贴板为空或内容无变化")
            },
            onRequestIdr = {
                mediaPipeline.requestManualRefreshIdr()
                showBanner("已请求刷新关键帧")
            },
            onDisconnect = ::performDisconnect,
            onSendMouseWheel = { dx, dy ->
                touchEngine.sendSyncedMouseWheel(dx, dy)
            },
            onRightDrawerExpandedChange = { expanded ->
                if (expanded) {
                    keyboardBarVisible = false
                    leftQuickRailExpanded = false
                }
                drawerExpanded = expanded
            },
            excessRttMs = excessRttMs,
            renderStalled = renderStalled,
            videoWidth = videoWidth,
            videoHeight = videoHeight,
            stickyModifierTracker = effectiveStickyTracker,
            zoomEnabled = zoomEnabled,
            onToggleZoomEnabled = { enabled ->
                zoomEnabled = enabled
                touchEngine.setZoomEnabled(enabled)
                syncTransformAndCursorImmediately()
                showBanner(if (enabled) "已开启双指画面放大" else "已关闭画面放大并还原 1.0x")
            },
            hasSavedUnlockPassword = hasSavedUnlockPassword,
            onOpenUnlockPasswordDialog = {
                drawerExpanded = false
                unlockDialogShouldSubmit = hostLockState.locked && hostLockState.serviceReady
                showUnlockPasswordDialog = true
            },
            modifier = Modifier
                .fillMaxSize()
                .zIndex(7f),
        )

        // Zero-clutter native Android soft keyboard host (directly pops system IME + fixes Backspace!)
        if (isConnected) {
            DirectRemoteImeBridge(
                visible = keyboardBarVisible && !drawerExpanded && !leftQuickRailExpanded,
                keySender = keySender,
                stickyModifierTracker = effectiveStickyTracker,
                onDismiss = { keyboardBarVisible = false },
                modifier = Modifier
                    .align(Alignment.BottomStart)
                    .zIndex(1f),
            )
        }

        // Upper-Left Edge Horizontal Swipe-Out Customizable Liquid Glass Shortcut Rail (z = 8f)
        if (isConnected) {
            val shortcutPressTracker = remember(keySender) { ShortcutPressTracker(keySender) }
            LeftQuickShortcutEdgeAndRail(
                expanded = leftQuickRailExpanded,
                items = quickShortcutItems,
                safeInsets = safeInsets,
                topHandleOffsetDp = if (showConnectionHud) safeInsets.top + 114.dp else safeInsets.top + 32.dp,
                onExpandedChange = { next ->
                    if (next) {
                        drawerExpanded = false
                        keyboardBarVisible = false
                    }
                    leftQuickRailExpanded = next
                },
                onFireShortcut = { item ->
                    val sk = ShortcutKey(
                        id = item.id,
                        label = item.label,
                        scancode = item.scancode.toUShort(),
                        vk = item.vk.toUShort(),
                        modifiers = item.modifiers.toUByte(),
                    )
                    shortcutPressTracker.onPress(sk)
                    shortcutPressTracker.onRelease(sk)
                    showBanner("已发送：${item.label}")
                },
                onLockHost = {
                    rustBridge.lockRemoteHost()
                    showBanner("已锁定电脑屏幕")
                },
                onRestartHost = {
                    rustBridge.restartRemoteHost()
                    showBanner("已发送重启指令")
                },
                onShutdownHost = {
                    rustBridge.shutdownRemoteHost()
                    showBanner("已发送关机指令")
                },
                onUpdateItems = { updated ->
                    onUpdateQuickShortcutsJson(QuickShortcutDefaults.serialize(updated))
                },
                modifier = Modifier
                    .fillMaxSize()
                    .zIndex(8f),
            )
        }

        // Floating Liquid Glass One-Tap Unlock Hero Pill when PC is locked (auto-vanishes on unlock!)
        if (isConnected) {
            LockScreenUnlockOverlay(
                hostLockState = hostLockState,
                hasSavedPassword = hasSavedUnlockPassword,
                isUnlocking = isUnlocking,
                onOneTapUnlock = {
                    val saved = unlockStore.loadCredential(hostCredKey)
                    if (!saved.isNullOrEmpty()) {
                        isUnlocking = true
                        rustBridge.unlockRemoteHost(saved)
                    } else {
                        unlockDialogShouldSubmit = true
                        showUnlockPasswordDialog = true
                    }
                },
                onEditPassword = {
                    unlockDialogShouldSubmit = hostLockState.locked && hostLockState.serviceReady
                    showUnlockPasswordDialog = true
                },
                modifier = Modifier
                    .align(Alignment.BottomCenter)
                    .padding(bottom = safeInsets.bottom + 24.dp, end = rightReservedEndDp)
                    .zIndex(9f),
            )
        }

        if (showUnlockPasswordDialog) {
            UnlockPasswordSetupDialog(
                hostLabel = currentHostName,
                hasExisting = hasSavedUnlockPassword,
                unlockImmediately = unlockDialogShouldSubmit,
                onDismiss = { showUnlockPasswordDialog = false },
                onSaveAndMaybeUnlock = { pwd ->
                    unlockStore.saveCredential(hostCredKey, pwd)
                    localCredVersion++
                    onUnlockStoreChanged()
                    showUnlockPasswordDialog = false
                    if (unlockDialogShouldSubmit && hostLockState.locked && hostLockState.serviceReady) {
                        isUnlocking = true
                        rustBridge.unlockRemoteHost(pwd)
                    } else {
                        showBanner("已在本机安全保存解锁密码")
                    }
                },
                onClear = {
                    unlockStore.clearCredential(hostCredKey)
                    localCredVersion++
                    onUnlockStoreChanged()
                    showUnlockPasswordDialog = false
                    showBanner("已清除本机解锁密码")
                },
            )
        }
    }
}
