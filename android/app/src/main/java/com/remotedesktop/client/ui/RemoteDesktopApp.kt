package com.remotedesktop.client.ui

import android.graphics.Matrix
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.view.Choreographer
import android.view.MotionEvent
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.TextureView
import android.view.View
import androidx.activity.compose.BackHandler
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.ime
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import com.kyant.capsule.ContinuousCapsule
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableLongStateOf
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
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.compose.ui.zIndex
import com.remotedesktop.client.bridge.RustBridge
import com.remotedesktop.client.cursor.CursorStateModel
import com.remotedesktop.client.cursor.LocalCursorOverlayView
import com.remotedesktop.client.input.InputMode
import com.remotedesktop.client.input.TouchEngine
import com.remotedesktop.client.input.TouchFeedbackEvent
import com.remotedesktop.client.input.TouchFeedbackType
import com.remotedesktop.client.input.TouchSettings
import com.remotedesktop.client.input.ViewportTransform
import com.remotedesktop.client.media.MediaPipeline
import com.remotedesktop.client.ui.icons.GlassIcons
import com.remotedesktop.client.ui.liquid.LiquidGlassActionButton
import com.remotedesktop.client.ui.liquid.LiquidGlassDialog
import com.remotedesktop.client.ui.theme.AppTheme
import com.remotedesktop.client.ui.theme.ThemeMode
import com.remotedesktop.client.ui.theme.isInDarkTheme
import kotlin.math.hypot
import kotlin.math.roundToInt
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.map
import uniffi.core_client_ffi.FfiDirectPathKind
import uniffi.core_client_ffi.FfiDisplayConfig
import uniffi.core_client_ffi.FfiHostLockState
import uniffi.core_client_ffi.FfiOnlineHost
import uniffi.core_client_ffi.FfiQualityConfig
import uniffi.core_client_ffi.FfiSessionState
import uniffi.core_client_ffi.FfiTransportMode
import uniffi.core_client_ffi.FfiVideoCodec
import uniffi.core_client_ffi.FfiVideoConfig

internal fun isCompactFloatingSessionWindow(
    windowWidthDp: Dp,
    windowHeightDp: Dp,
    isMultiWindow: Boolean,
): Boolean {
    if (windowWidthDp <= 0.dp || windowHeightDp <= 0.dp) return isMultiWindow
    if (isMultiWindow && (windowWidthDp < 540.dp || windowHeightDp < 320.dp)) return true
    return windowWidthDp < 300.dp || windowHeightDp < 240.dp
}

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
    isInMultiWindowMode: Boolean = false,
    maxDisplayRefreshHz: Int = 60,
    onTargetFpsChanged: (Int) -> Unit = {},
    onToggleOrientation: () -> Unit,
    onSessionActiveChanged: (active: Boolean, autoLandscape: Boolean) -> Unit,
    onPushClipboard: () -> Boolean,
    stickyModifierTracker: StickyModifierTracker? = null,
    pendingDeepLinkUri: String? = null,
    onDismissPendingDeepLink: () -> Unit = {},
) {
    val sessionState by rustBridge.sessionState.collectAsState()
    val uiSettings by appPreferences.settings.collectAsState()
    val activeRoomId by rustBridge.activeRoomId.collectAsState()
    val silentActionInProgress by rustBridge.silentActionInProgress.collectAsState()
    val isPreviewSession by rustBridge.isPreviewSession.collectAsState()
    val context = LocalContext.current
    val unlockStore = remember(context) { SecureUnlockCredentialStore(context) }
    var unlockStoreVersion by remember { mutableIntStateOf(0) }

    val showStreamView = !silentActionInProgress && !isPreviewSession && when (sessionState) {
        is FfiSessionState.Connecting,
        is FfiSessionState.WaitingForPeer,
        is FfiSessionState.Authenticating,
        is FfiSessionState.Pairing,
        is FfiSessionState.Connected,
        is FfiSessionState.Reconnecting -> true
        else -> false
    }
    val activeHostIsAndroid by remember(rustBridge, activeRoomId) {
        rustBridge.onlineHosts
            .map { list ->
                val matched = list.firstOrNull { it.roomId == activeRoomId }
                matched?.platform?.equals("android", ignoreCase = true) == true ||
                    activeRoomId?.startsWith("mob-") == true
            }
            .distinctUntilChanged()
    }.collectAsState(initial = activeRoomId?.startsWith("mob-") == true)

    LaunchedEffect(showStreamView, uiSettings.autoLandscape, activeHostIsAndroid) {
        onSessionActiveChanged(showStreamView, uiSettings.autoLandscape && !activeHostIsAndroid)
    }

    LaunchedEffect(uiSettings.previewQuality) {
        rustBridge.setPreviewQuality(uiSettings.previewQuality)
    }

    LaunchedEffect(
        uiSettings.defaultInputMode,
        uiSettings.cursorSensitivity,
        uiSettings.scrollSpeed,
        uiSettings.naturalScroll,
        uiSettings.zoomFollowsCursor,
        showStreamView,
    ) {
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
            RemoteSessionHost(
                rustBridge = rustBridge,
                mediaPipeline = mediaPipeline,
                cursorModel = cursorModel,
                touchEngine = touchEngine,
                appPreferences = appPreferences,
                touchFeedbackEvents = touchFeedbackEvents,
                decodedVideoSizeFlow = decodedVideoSizeFlow,
                sessionState = sessionState,
                uiSettings = uiSettings,
                activeRoomId = activeRoomId,
                activeHostIsAndroid = activeHostIsAndroid,
                isLandscape = isLandscape,
                isInMultiWindowMode = isInMultiWindowMode,
                maxDisplayRefreshHz = maxDisplayRefreshHz,
                onTargetFpsChanged = onTargetFpsChanged,
                onToggleOrientation = onToggleOrientation,
                onPushClipboard = onPushClipboard,
                stickyModifierTracker = stickyModifierTracker,
                unlockStore = unlockStore,
                onUnlockStoreChanged = { unlockStoreVersion++ },
            )
        } else {
            MainShellHost(
                rustBridge = rustBridge,
                mediaPipeline = mediaPipeline,
                appPreferences = appPreferences,
                decodedVideoSizeFlow = decodedVideoSizeFlow,
                sessionState = sessionState,
                uiSettings = uiSettings,
                isPreviewSession = isPreviewSession,
                silentActionInProgress = silentActionInProgress,
                unlockStore = unlockStore,
                unlockStoreVersion = unlockStoreVersion,
                onUnlockStoreChanged = { unlockStoreVersion++ },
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
private fun RemoteSessionHost(
    rustBridge: RustBridge,
    mediaPipeline: MediaPipeline,
    cursorModel: CursorStateModel,
    touchEngine: TouchEngine,
    appPreferences: AppPreferences,
    touchFeedbackEvents: SharedFlow<TouchFeedbackEvent>,
    decodedVideoSizeFlow: StateFlow<Pair<Int, Int>?>,
    sessionState: FfiSessionState,
    uiSettings: AppUiSettings,
    activeRoomId: String?,
    activeHostIsAndroid: Boolean,
    isLandscape: Boolean,
    isInMultiWindowMode: Boolean,
    maxDisplayRefreshHz: Int,
    onTargetFpsChanged: (Int) -> Unit,
    onToggleOrientation: () -> Unit,
    onPushClipboard: () -> Boolean,
    stickyModifierTracker: StickyModifierTracker?,
    unlockStore: SecureUnlockCredentialStore,
    onUnlockStoreChanged: () -> Unit,
) {
    val onlineHosts by rustBridge.onlineHosts.collectAsState()
    val transportMode by rustBridge.transportMode.collectAsState()
    val videoConfig by rustBridge.videoConfig.collectAsState()
    val activeHostName by rustBridge.activeHostName.collectAsState()
    val reportedMonitors by rustBridge.monitors.collectAsState()
    val activeMonitorIndex by rustBridge.activeMonitorIndex.collectAsState()
    val decodedVideoSize by decodedVideoSizeFlow.collectAsState()
    val p2pEnabled by rustBridge.p2pEnabled.collectAsState()
    val hostPrefs by appPreferences.hostPrefs.collectAsState()

    RemoteSessionScreen(
        rustBridge = rustBridge,
        mediaPipeline = mediaPipeline,
        cursorModel = cursorModel,
        touchEngine = touchEngine,
        touchFeedbackEvents = touchFeedbackEvents,
        sessionState = sessionState,
        transportMode = transportMode,
        isLandscape = isLandscape,
        isInMultiWindowMode = isInMultiWindowMode,
        maxDisplayRefreshHz = maxDisplayRefreshHz,
        onTargetFpsChanged = onTargetFpsChanged,
        onToggleOrientation = onToggleOrientation,
        videoConfig = videoConfig,
        videoWidth = (decodedVideoSize?.first ?: videoConfig?.width?.toInt() ?: 1920).coerceAtLeast(1),
        videoHeight = (decodedVideoSize?.second ?: videoConfig?.height?.toInt() ?: 1080).coerceAtLeast(1),
        currentHostName = activeRoomId?.let { hostPrefs[it]?.alias?.takeIf(String::isNotBlank) }
            ?: activeHostName
            ?: activeRoomId
            ?: "当前主机",
        activeRoomId = activeRoomId,
        activeHostPref = activeRoomId?.let { hostPrefs[it] },
        defaultResolutionMode = uiSettings.defaultResolutionMode,
        defaultBitrateKbps = uiSettings.defaultBitrateKbps,
        reportedMonitors = reportedMonitors,
        activeMonitorIndex = activeMonitorIndex,
        onlineHosts = onlineHosts,
        showConnectionHud = uiSettings.showConnectionHud,
        onToggleShowConnectionHud = { enabled ->
            appPreferences.updateSettings { it.copy(showConnectionHud = enabled) }
        },
        remoteAudioEnabled = uiSettings.enableRemoteAudio,
        onToggleRemoteAudio = { enabled ->
            appPreferences.updateSettings { it.copy(enableRemoteAudio = enabled) }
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
        onUnlockStoreChanged = onUnlockStoreChanged,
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
        p2pEnabled = p2pEnabled,
        isAndroidHost = activeHostIsAndroid,
    )
}

@Composable
private fun MainShellHost(
    rustBridge: RustBridge,
    mediaPipeline: MediaPipeline,
    appPreferences: AppPreferences,
    decodedVideoSizeFlow: StateFlow<Pair<Int, Int>?>,
    sessionState: FfiSessionState,
    uiSettings: AppUiSettings,
    isPreviewSession: Boolean,
    silentActionInProgress: Boolean,
    unlockStore: SecureUnlockCredentialStore,
    unlockStoreVersion: Int,
    onUnlockStoreChanged: () -> Unit,
) {
    val deviceId by rustBridge.deviceId.collectAsState()
    val pairedHosts by rustBridge.pairedHosts.collectAsState()
    val onlineHosts by rustBridge.onlineHosts.collectAsState()
    val hostPreviews by rustBridge.hostPreviews.collectAsState()
    val isDiscoveringHosts by rustBridge.isDiscoveringHosts.collectAsState()
    val savedRelayUri by rustBridge.savedRelayUri.collectAsState()
    val savedRelayAddr by rustBridge.savedRelayAddr.collectAsState()
    val savedRelayKeyUri by rustBridge.savedRelayKeyUri.collectAsState()
    val fecMode by rustBridge.fecMode.collectAsState()
    val transportMode by rustBridge.transportMode.collectAsState()
    val importedRelayConfig by rustBridge.importedRelayConfig.collectAsState()
    val statusMessage by rustBridge.statusMessage.collectAsState()
    val lastError by rustBridge.lastError.collectAsState()
    val videoConfig by rustBridge.videoConfig.collectAsState()
    val knownHostMonitors by rustBridge.knownHostMonitors.collectAsState()
    val decodedVideoSize by decodedVideoSizeFlow.collectAsState()
    val p2pEnabled by rustBridge.p2pEnabled.collectAsState()
    val relayGeoPolicy by rustBridge.relayGeoPolicy.collectAsState()
    val connectionHistory by appPreferences.history.collectAsState()
    val hostPrefs by appPreferences.hostPrefs.collectAsState()
    val hostLockState by rustBridge.hostLockState.collectAsState()
    val previewRoomId by rustBridge.previewRoomId.collectAsState()
    val videoDualAtlas by rustBridge.videoDualAtlas.collectAsState()
    val firstFrameRendered by mediaPipeline.firstFrameRenderedFlow.collectAsState()
    val livePreviewIsDirect by remember(rustBridge, isPreviewSession, sessionState) {
        rustBridge.stats
            .map { st ->
                if (!isPreviewSession || sessionState !is FfiSessionState.Connected) {
                    null
                } else {
                    when {
                        st.directPath != FfiDirectPathKind.NONE || isLanDirectTransport(st.activeTransport) -> true
                        st.activeTransport != null -> false
                        else -> null
                    }
                }
            }
            .distinctUntilChanged()
    }.collectAsState(initial = null)
    val savedUnlockHostCount = remember(unlockStoreVersion) { unlockStore.savedHostCount() }
    val savedUnlockHostKeys = remember(unlockStoreVersion, onlineHosts, pairedHosts) {
        buildSet {
            onlineHosts.forEach { if (unlockStore.hasCredential(it.roomId)) add(it.roomId) }
            pairedHosts.forEach { if (unlockStore.hasCredential(it.roomId)) add(it.roomId) }
        }
    }

    MainShell(
        deviceId = deviceId,
        sessionState = sessionState,
        transportMode = transportMode,
        savedRelayUri = savedRelayUri,
        importedRelayConfig = importedRelayConfig,
        onlineHosts = onlineHosts,
        hostPreviews = hostPreviews,
        hostPrefs = hostPrefs,
        savedUnlockHostKeys = savedUnlockHostKeys,
        silentActionInProgress = silentActionInProgress,
        onUpdateHostPrefs = { roomId, block -> appPreferences.updateHostPrefs(roomId, block) },
        onSaveHostUnlockPassword = { roomId, pwd ->
            val ok = unlockStore.saveCredential(roomId, pwd)
            if (ok) onUnlockStoreChanged()
            ok
        },
        onClearHostUnlockPassword = { roomId ->
            unlockStore.clearCredential(roomId)
            onUnlockStoreChanged()
        },
        onLoadHostUnlockPassword = { roomId ->
            unlockStore.loadCredential(roomId)
        },
        onExecuteHostPowerAction = { host, action, cb ->
            rustBridge.executeOutOfSessionSystemAction(host, action, cb)
        },
        isDiscoveringHosts = isDiscoveringHosts,
        pairedHosts = pairedHosts,
        connectionHistory = connectionHistory,
        statusMessage = statusMessage,
        lastError = lastError,
        uiSettings = uiSettings,
        onUpdateUiSettings = { block -> appPreferences.updateSettings(block) },
        onSaveRelayUri = { uri -> rustBridge.saveRelayConfigUri(uri) },
        onClearRelayUri = { rustBridge.clearSavedRelayConfig() },
        savedRelayAddr = savedRelayAddr,
        savedRelayKeyUri = savedRelayKeyUri,
        onSaveRelayAddrAndKey = { addr, key -> rustBridge.saveRelayAddrAndKey(addr, key) },
        fecMode = fecMode,
        onSelectFecMode = { mode -> rustBridge.setFecMode(mode) },
        onRefreshOnlineHosts = { rustBridge.refreshOnlineHosts() },
        onStartDirectoryWatch = { rustBridge.startDirectoryWatch() },
        onStopDirectoryWatch = { rustBridge.stopDirectoryWatch() },
        onConnectOnlineHost = { host -> rustBridge.connectOnlineHost(host) },
        onConnectOnlineHostMonitor = { host, monitorIndex ->
            rustBridge.connectOnlineHost(host, targetMonitorIndex = monitorIndex)
        },
        onConnectPairedHost = { roomId -> rustBridge.connect(roomId) },
        onRemovePairedHost = { roomId ->
            rustBridge.removePairedHost(roomId)
            appPreferences.removeHostPrefs(roomId)
            unlockStore.clearCredential(roomId)
            onUnlockStoreChanged()
        },
        onImportLegacyUri = { uri -> rustBridge.importUri(uri) },
        onPairWithCode = { cfg, roomId, code, name ->
            rustBridge.pairWithCodeAndConnect(cfg, roomId, code, name)
        },
        onSetTransportMode = { mode -> rustBridge.setTransportMode(mode) },
        onClearHistory = { appPreferences.clearHistory() },
        onDeleteHistoryEntry = { entry -> appPreferences.removeHistoryEntry(entry.id, entry.connectedAtMs) },
        onDismissError = { rustBridge.clearError() },
        savedUnlockHostCount = savedUnlockHostCount,
        onClearAllUnlockCredentials = {
            unlockStore.clearAll()
            onUnlockStoreChanged()
        },
        p2pEnabled = p2pEnabled,
        onSelectNetworkMode = { p2pDirect -> rustBridge.selectSimplifiedNetworkMode(p2pDirect) },
        relayGeoPolicy = relayGeoPolicy,
        onRefreshRelayGeoPolicy = { rustBridge.refreshRelayGeoPolicy() },
        onUpdateRelayGeoPolicy = { mode -> rustBridge.updateRelayGeoPolicy(mode) },
        mediaPipeline = mediaPipeline,
        livePreviewRoomId = if (isPreviewSession) previewRoomId else null,
        livePreviewDualAtlas = isPreviewSession && videoDualAtlas,
        livePreviewFirstFrame = isPreviewSession && firstFrameRendered,
        livePreviewVideoSize = decodedVideoSize ?: videoConfig?.let { it.width.toInt() to it.height.toInt() },
        knownHostMonitors = knownHostMonitors,
        livePreviewHostLocked = if (isPreviewSession && sessionState is FfiSessionState.Connected) hostLockState.locked else null,
        livePreviewIsDirect = if (isPreviewSession && sessionState is FfiSessionState.Connected) livePreviewIsDirect else null,
        onStartLivePreviewStream = { host, quality, preferDual ->
            rustBridge.startLivePreviewStream(host, quality, preferDual)
        },
        onStopLivePreviewStream = {
            rustBridge.stopLivePreviewStream()
        },
        onPreparePreviewHandoff = { snapshot ->
            rustBridge.setTransitionSnapshot(snapshot)
            mediaPipeline.beginSurfaceHandoff(1_500L)
        },
    )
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
    val isConfig = previewKind == "relay_cfg" ||
        previewKind == "relay_config" ||
        uri.startsWith("rp-udp://") ||
        uri.startsWith("rp-cfg://")
    val hasValidPreview = !previewTitle.isNullOrBlank() && !previewSummary.isNullOrBlank()

    val darkSurface = isInDarkTheme()
    val primaryText = if (darkSurface) Color.White else colors.onSurface
    val secondaryText = if (darkSurface) Color(0xFFD4D4D8) else colors.onSurfaceVariant

    LiquidGlassDialog(
        onDismissRequest = onDismiss,
        title = if (hasValidPreview) previewTitle.orEmpty() else "无法识别的外部链接",
        darkSurface = darkSurface,
        confirmButton = {
            if (hasValidPreview) {
                LiquidGlassActionButton(
                    label = if (isConfig) "确认应用配置" else "确认配对并连接",
                    primary = true,
                    darkSurface = darkSurface,
                    onClick = onConfirm,
                )
            } else {
                LiquidGlassActionButton(
                    label = "关闭",
                    darkSurface = darkSurface,
                    onClick = onDismiss,
                )
            }
        },
        dismissButton = if (hasValidPreview) {
            {
                LiquidGlassActionButton(
                    label = "取消",
                    darkSurface = darkSurface,
                    onClick = onDismiss,
                )
            }
        } else {
            null
        },
    ) {
        if (hasValidPreview) {
            Text(
                text = previewSummary.orEmpty(),
                color = primaryText,
                fontSize = 13.5.sp,
                lineHeight = 19.sp,
            )
            Text(
                text = if (isConfig) {
                    "确认后将保存并覆盖当前私有 VPS 接入码，请确认该链接来自可信来源。"
                } else {
                    "确认后将配对并连接至该远程主机，同时开放输入控制与双向剪贴板同步。请仅确认可信来源的链接。"
                },
                color = secondaryText,
                fontSize = 12.sp,
                lineHeight = 17.sp,
            )
        } else {
            Text(
                text = "该外部链接格式无效或不受支持，已拒绝自动执行。",
                color = secondaryText,
                fontSize = 13.sp,
                lineHeight = 18.sp,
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
    transportMode: FfiTransportMode,
    isLandscape: Boolean,
    isInMultiWindowMode: Boolean = false,
    maxDisplayRefreshHz: Int = 60,
    onTargetFpsChanged: (Int) -> Unit = {},
    onToggleOrientation: () -> Unit,
    videoConfig: FfiVideoConfig? = null,
    videoWidth: Int,
    videoHeight: Int,
    currentHostName: String,
    activeRoomId: String?,
    activeHostPref: HostDevicePrefs? = null,
    defaultResolutionMode: String = "native",
    defaultBitrateKbps: Int = 15000,
    reportedMonitors: List<RemoteDisplayInfo>,
    activeMonitorIndex: Int,
    onlineHosts: List<FfiOnlineHost>,
    showConnectionHud: Boolean,
    onToggleShowConnectionHud: (Boolean) -> Unit,
    remoteAudioEnabled: Boolean = true,
    onToggleRemoteAudio: (Boolean) -> Unit = {},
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
    p2pEnabled: Boolean = true,
    isAndroidHost: Boolean = false,
) {
    val haptic = LocalHapticFeedback.current
    val hostView = LocalView.current
    val safeInsets = rememberSafeEdgeInsets()
    var inputMode by remember { mutableStateOf(touchEngine.mode) }
    var touchSettings by remember { mutableStateOf(touchEngine.settings) }
    var zoomEnabled by remember { mutableStateOf(touchEngine.zoomEnabled) }
    var reportedZoomScale by remember { mutableFloatStateOf(touchEngine.viewportTransform.scale) }
    var viewSizeW by remember { mutableFloatStateOf(0f) }
    var viewSizeH by remember { mutableFloatStateOf(0f) }
    val hevcSupported = remember { rustBridge.detectHardwareHevcSupport() }
    var panelUiState by remember {
        val (w, h) = resolveResolutionModeDims(defaultResolutionMode)
        mutableStateOf(
            ControlPanelUiState(
                selectedWidth = w,
                selectedHeight = h,
                selectedMaxBitrate = defaultBitrateKbps.coerceIn(2000, 35000).toUInt(),
                selectedCodec = if (hevcSupported) FfiVideoCodec.HEVC else FfiVideoCodec.H264,
            )
        )
    }
    var userPickedFps by remember { mutableStateOf(false) }
    var appliedHostPrefForRoom by remember { mutableStateOf<String?>(null) }
    var drawerExpanded by remember { mutableStateOf(false) }
    var leftQuickRailExpanded by remember { mutableStateOf(false) }
    var keyboardBarVisible by remember { mutableStateOf(false) }
    var sidebarVisible by remember { mutableStateOf(true) }
    var virtualMouseExpanded by remember { mutableStateOf(false) }
    var virtualMouseBtnPressed by remember { mutableStateOf(false) }
    var virtualMouseInteracting by remember { mutableStateOf(false) }
    var leftMouseTriggersVisible by remember { mutableStateOf(false) }
    var lastBackPressMs by remember { mutableLongStateOf(0L) }
    val cursorUnshiftedPosState = remember { mutableStateOf(touchEngine.currentCursorUnliftedScreenPos()) }
    var surfaceViewRef by remember { mutableStateOf<SurfaceView?>(null) }
    var sessionTextureViewRef by remember { mutableStateOf<TextureView?>(null) }
    val prevMultiWindowMode = remember { booleanArrayOf(isInMultiWindowMode) }
    LaunchedEffect(isInMultiWindowMode) {
        if (prevMultiWindowMode[0] != isInMultiWindowMode) {
            prevMultiWindowMode[0] = isInMultiWindowMode
            mediaPipeline.beginSurfaceHandoff(1_500L)
        }
    }
    var cursorViewRef by remember { mutableStateOf<LocalCursorOverlayView?>(null) }
    val textureTransformMatrix = remember { Matrix() }
    val surfaceLayoutListenerRef = remember { arrayOfNulls<View.OnLayoutChangeListener>(1) }
    val textureLayoutListenerRef = remember { arrayOfNulls<View.OnLayoutChangeListener>(1) }
    var wasReconnecting by remember { mutableStateOf(false) }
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

    fun applySurfaceViewTransform(sv: SurfaceView, vp: ViewportTransform) {
        val svt = vp.surfaceViewTransform()
        val fit = vp.aspectFitRect()
        sv.pivotX = 0f
        sv.pivotY = 0f
        sv.scaleX = svt.scaleX
        sv.scaleY = svt.scaleY
        sv.translationX = svt.translationX - fit.left.roundToInt()
        sv.translationY = svt.translationY - fit.top.roundToInt()
    }

    fun applySessionTextureViewTransform(tv: TextureView, vp: ViewportTransform) {
        if (tv.width <= 0 || tv.height <= 0) return
        val tvt = vp.textureViewTransform()
        textureTransformMatrix.setScale(tvt.scaleX, tvt.scaleY)
        textureTransformMatrix.postTranslate(tvt.translateX, tvt.translateY)
        tv.setTransform(textureTransformMatrix)
    }

    // Synchronous zero-lag transform propagation directly into SurfaceView/TextureView & CursorView:
    // avoids whole-screen Compose recompositions during 120Hz cursor/pan/zoom/drag updates.
    fun syncTransformAndCursorImmediately() {
        val vp = touchEngine.viewportTransform
        if (reportedZoomScale != vp.scale) {
            reportedZoomScale = vp.scale
        }
        if (virtualMouseExpanded) {
            val nextCursorPos = touchEngine.currentCursorUnliftedScreenPos()
            if (cursorUnshiftedPosState.value != nextCursorPos) {
                cursorUnshiftedPosState.value = nextCursorPos
            }
        }
        if (isInMultiWindowMode) {
            sessionTextureViewRef?.let { tv -> applySessionTextureViewTransform(tv, vp) }
        } else {
            surfaceViewRef?.let { sv -> applySurfaceViewTransform(sv, vp) }
        }
        cursorViewRef?.invalidateNow()
    }

    var virtualMouseShiftState by remember { mutableStateOf(Offset.Zero) }
    var imeLiftYState by remember { mutableFloatStateOf(0f) }

    fun applyCombinedCanvasShift() {
        val targetX = if (showVirtualMouseWheel) virtualMouseShiftState.x else 0f
        val wheelY = if (showVirtualMouseWheel) virtualMouseShiftState.y else 0f
        val targetY = minOf(wheelY, imeLiftYState)
        touchEngine.setCanvasEdgeOffsets(targetX, targetY)
        val vp = touchEngine.viewportTransform
        if (isInMultiWindowMode) {
            sessionTextureViewRef?.let { tv -> applySessionTextureViewTransform(tv, vp) }
        } else {
            surfaceViewRef?.let { sv -> applySurfaceViewTransform(sv, vp) }
        }
        cursorViewRef?.invalidateNow()
    }

    // Single-source atomic edge-shift propagation synchronized with Compose Choreographer frames.
    fun applyEdgeShiftImmediately(shift: Offset) {
        virtualMouseShiftState = shift
        applyCombinedCanvasShift()
    }

    fun resetVirtualMouseShift() {
        virtualMouseShiftState = Offset.Zero
        applyCombinedCanvasShift()
    }

    LaunchedEffect(virtualMouseExpanded) {
        cursorModel.setLocalPositionLocked(virtualMouseExpanded)
    }

    LaunchedEffect(showVirtualMouseWheel) {
        if (!showVirtualMouseWheel) {
            virtualMouseExpanded = false
            virtualMouseBtnPressed = false
            resetVirtualMouseShift()
        }
    }

    val imeDensity = LocalDensity.current
    val imeClearancePx = with(imeDensity) { 40.dp.toPx() }
    val sessionConnected = sessionState is FfiSessionState.Connected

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

    LaunchedEffect(activeRoomId, isAndroidHost) {
        val (w, h) = resolveResolutionModeDims(defaultResolutionMode)
        panelUiState = ControlPanelUiState(
            selectedWidth = w,
            selectedHeight = h,
            selectedMaxBitrate = defaultBitrateKbps.coerceIn(2000, 35000).toUInt(),
            selectedCodec = if (hevcSupported) FfiVideoCodec.HEVC else FfiVideoCodec.H264,
            directCommitEnabled = panelUiState.directCommitEnabled,
        )
        if (isAndroidHost && touchEngine.mode != InputMode.DIRECT_TOUCH) {
            touchEngine.setInputMode(InputMode.DIRECT_TOUCH)
            inputMode = InputMode.DIRECT_TOUCH
        }
        userPickedFps = false
        appliedHostPrefForRoom = null
        zoomEnabled = false
        touchEngine.setZoomEnabled(false)
        syncTransformAndCursorImmediately()
        isUnlocking = false
        lastSeenUipiSeq = 0u
        onTargetFpsChanged(panelUiState.selectedFps)
    }

    LaunchedEffect(
        sessionState is FfiSessionState.Connected,
        activeRoomId,
        activeHostPref,
        defaultResolutionMode,
        defaultBitrateKbps,
    ) {
        val room = activeRoomId ?: return@LaunchedEffect
        val connectedState = sessionState as? FfiSessionState.Connected ?: return@LaunchedEffect
        if (appliedHostPrefForRoom == room) return@LaunchedEffect
        appliedHostPrefForRoom = room
        val latestStats = rustBridge.stats.value
        val activeTx = resolveActiveTransport(connectedState, latestStats)
        val isLan = latestStats.directPath == FfiDirectPathKind.LAN_DIRECT || isLanDirectTransport(activeTx)
        val (resW, resH) = resolveResolutionModeDims(defaultResolutionMode)
        val targetBitrate = defaultBitrateKbps.coerceIn(2000, 35000).toUInt()
        var next = panelUiState.copy(
            selectedWidth = resW,
            selectedHeight = resH,
            selectedMaxBitrate = targetBitrate,
        )
        when (activeHostPref?.defaultFpsMode) {
            "60" -> { next = next.copy(selectedFps = 60, maxFpsMode = false); userPickedFps = true }
            "90" -> { next = next.copy(selectedFps = 90, maxFpsMode = false); userPickedFps = true }
            "120" -> { next = next.copy(selectedFps = 120, maxFpsMode = false); userPickedFps = true }
            "max" -> { next = next.copy(maxFpsMode = true); userPickedFps = true }
            else -> {
                next = next.copy(
                    maxFpsMode = isLan,
                    selectedFps = if (isLan) maxDisplayRefreshHz.coerceIn(60, 240) else 60,
                )
            }
        }
        if (activeHostPref?.autoPrivacyScreen == true) {
            next = next.copy(privacyScreen = true)
        }
        panelUiState = next
        onTargetFpsChanged(next.selectedFps)
        rustBridge.sendDisplayConfig(buildDisplayConfig(next))
        rustBridge.sendQualityConfig(
            FfiQualityConfig(
                maxBitrateKbps = next.selectedMaxBitrate,
                minBitrateKbps = computePresetMinBitrateKbps(next.selectedMaxBitrate),
                preferCodec = next.selectedCodec,
            )
        )
    }

    LaunchedEffect(sessionState, userPickedFps) {
        if (!userPickedFps && sessionState is FfiSessionState.Connected) {
            rustBridge.stats.collect { st ->
                val activeTx = resolveActiveTransport(sessionState, st)
                val isLan = st.directPath == FfiDirectPathKind.LAN_DIRECT || isLanDirectTransport(activeTx)
                if (panelUiState.maxFpsMode != isLan) {
                    panelUiState = panelUiState.copy(
                        maxFpsMode = isLan,
                        selectedFps = if (!isLan && panelUiState.maxFpsMode) 60 else panelUiState.selectedFps,
                    )
                }
            }
        }
    }

    LaunchedEffect(videoConfig?.fps) {
        val cfgFps = videoConfig?.fps?.toInt() ?: return@LaunchedEffect
        if (cfgFps in 15..240) {
            onTargetFpsChanged(cfgFps)
            if (panelUiState.maxFpsMode) {
                if (panelUiState.selectedFps != cfgFps) {
                    panelUiState = panelUiState.copy(selectedFps = cfgFps)
                }
            } else if (!userPickedFps && panelUiState.selectedFps != cfgFps && cfgFps in listOf(60, 90, 120)) {
                panelUiState = panelUiState.copy(selectedFps = cfgFps)
            }
        }
    }

    LaunchedEffect(sessionState) {
        when (sessionState) {
            is FfiSessionState.Connected -> {
                if (wasReconnecting) {
                    wasReconnecting = false
                    onTargetFpsChanged(panelUiState.selectedFps)
                    rustBridge.sendDisplayConfig(buildDisplayConfig(panelUiState))
                    rustBridge.sendQualityConfig(
                        FfiQualityConfig(
                            maxBitrateKbps = panelUiState.selectedMaxBitrate,
                            minBitrateKbps = computePresetMinBitrateKbps(panelUiState.selectedMaxBitrate),
                            preferCodec = panelUiState.selectedCodec,
                        )
                    )
                }
            }
            is FfiSessionState.Reconnecting -> {
                wasReconnecting = true
                effectiveStickyTracker.releaseAll()
                drawerExpanded = false
                leftQuickRailExpanded = false
                keyboardBarVisible = false
                virtualMouseExpanded = false
                virtualMouseBtnPressed = false
                virtualMouseInteracting = false
                leftMouseTriggersVisible = false
                isUnlocking = false
                cursorModel.setLocalPositionLocked(false)
                resetVirtualMouseShift()
                syncTransformAndCursorImmediately()
            }
            is FfiSessionState.Disconnected,
            is FfiSessionState.Failed,
            is FfiSessionState.Replaced,
            is FfiSessionState.AuthRejected -> {
                wasReconnecting = false
                appliedHostPrefForRoom = null
                panelUiState = ControlPanelUiState(
                    selectedCodec = if (hevcSupported) FfiVideoCodec.HEVC else FfiVideoCodec.H264,
                    directCommitEnabled = panelUiState.directCommitEnabled,
                )
                userPickedFps = false
                effectiveStickyTracker.releaseAll()
                drawerExpanded = false
                leftQuickRailExpanded = false
                keyboardBarVisible = false
                virtualMouseExpanded = false
                virtualMouseBtnPressed = false
                virtualMouseInteracting = false
                leftMouseTriggersVisible = false
                isUnlocking = false
                cursorModel.setLocalPositionLocked(false)
                resetVirtualMouseShift()
                syncTransformAndCursorImmediately()
            }
            else -> Unit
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

    // Collect touch feedback events for instant haptic + 3-finger keyboard toggle
    // (visual ripple list state is isolated inside TrackpadRippleLayer to avoid recomposing SurfaceView)
    LaunchedEffect(touchFeedbackEvents) {
        touchFeedbackEvents.collect { ev ->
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

    val mainHandler = remember { Handler(Looper.getMainLooper()) }
    val longPressRunnable = remember(touchEngine) {
        Runnable {
            touchEngine.checkLongPress(SystemClock.uptimeMillis())
            syncTransformAndCursorImmediately()
        }
    }
    val doubleTapHoldRunnable = remember(touchEngine) {
        Runnable {
            touchEngine.checkDoubleTapHold(SystemClock.uptimeMillis())
            syncTransformAndCursorImmediately()
        }
    }

    DisposableEffect(cursorModel) {
        cursorModel.setHostJumpListener { jx, jy ->
            mainHandler.post {
                if (virtualMouseExpanded && !virtualMouseInteracting) {
                    val vp = touchEngine.viewportTransform
                    val (prevSx, prevSy) = cursorUnshiftedPosState.value
                    val (nextSx, nextSy) = vp.normalizedToUnliftedScreen(jx, jy)
                    val rect = vp.aspectFitRect()
                    val denomW = (rect.width * vp.scale).coerceAtLeast(1f)
                    val denomH = (rect.height * vp.scale).coerceAtLeast(1f)
                    val normDist = hypot((nextSx - prevSx) / denomW, (nextSy - prevSy) / denomH)
                    // Suppress Windows u16 coordinate rounding micro-twitches while expanded
                    if (normDist > 0.018f) {
                        cursorUnshiftedPosState.value = nextSx to nextSy
                    }
                }
            }
        }
        onDispose {
            cursorModel.setHostJumpListener(null)
            cursorModel.setLocalPositionLocked(false)
        }
    }

    fun performDisconnect() {
        mainHandler.removeCallbacks(longPressRunnable)
        mainHandler.removeCallbacks(doubleTapHoldRunnable)
        drawerExpanded = false
        keyboardBarVisible = false
        virtualMouseExpanded = false
        virtualMouseBtnPressed = false
        virtualMouseInteracting = false
        leftMouseTriggersVisible = false
        cursorModel.setLocalPositionLocked(false)
        resetVirtualMouseShift()
        syncTransformAndCursorImmediately()
        effectiveStickyTracker.releaseAll()
        touchEngine.cancelAllActiveInputs()
        rustBridge.disconnect()
    }

    BackHandler(enabled = true) {
        when {
            leftQuickRailExpanded -> leftQuickRailExpanded = false
            drawerExpanded -> drawerExpanded = false
            keyboardBarVisible -> keyboardBarVisible = false
            virtualMouseExpanded -> {
                virtualMouseExpanded = false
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

    val density = LocalDensity.current
    val topLeftStartDp = maxOf(4.dp, safeInsets.topStart)
    val isLandscapeCanvas = viewSizeW > viewSizeH && viewSizeW > 0f
    val viewWidthDp = with(density) { viewSizeW.toDp() }
    val viewHeightDp = with(density) { viewSizeH.toDp() }
    val isCompactFloating = isCompactFloatingSessionWindow(
        windowWidthDp = viewWidthDp,
        windowHeightDp = viewHeightDp,
        isMultiWindow = isInMultiWindowMode,
    )
    val reserveLandscapeSidebars = isLandscapeCanvas && !isCompactFloating
    val contentInsetLeftDp = if (reserveLandscapeSidebars) {
        topLeftStartDp + (if (showConnectionHud) 60.dp else 56.dp) + 4.dp
    } else {
        0.dp
    }
    val contentInsetRightDp = if (reserveLandscapeSidebars) {
        if (sidebarVisible) 58.dp else (COLLAPSED_SIDEBAR_RESERVED_END_DP + safeInsets.end)
    } else {
        0.dp
    }
    val contentInsetLeftPx = with(density) { contentInsetLeftDp.toPx() }
    val contentInsetRightPx = with(density) { contentInsetRightDp.toPx() }

    LaunchedEffect(isCompactFloating) {
        if (isCompactFloating) {
            drawerExpanded = false
            leftQuickRailExpanded = false
            keyboardBarVisible = false
            virtualMouseExpanded = false
            virtualMouseBtnPressed = false
            resetVirtualMouseShift()
            touchEngine.resetZoom()
            syncTransformAndCursorImmediately()
        }
    }

    DisposableEffect(viewSizeW, viewSizeH, videoWidth, videoHeight, contentInsetLeftPx, contentInsetRightPx) {
        touchEngine.updateViewportAndVideo(
            viewWidth = viewSizeW,
            viewHeight = viewSizeH,
            videoWidth = videoWidth.toFloat(),
            videoHeight = videoHeight.toFloat(),
            contentInsetLeftPx = contentInsetLeftPx,
            contentInsetRightPx = contentInsetRightPx,
        )
        syncTransformAndCursorImmediately()
        onDispose { }
    }

    val fitRect = remember(viewSizeW, viewSizeH, videoWidth, videoHeight, contentInsetLeftPx, contentInsetRightPx) {
        ViewportTransform(
            viewWidth = viewSizeW,
            viewHeight = viewSizeH,
            videoWidth = videoWidth.toFloat(),
            videoHeight = videoHeight.toFloat(),
            contentInsetLeftPx = contentInsetLeftPx,
            contentInsetRightPx = contentInsetRightPx,
        ).aspectFitRect()
    }
    val svWidthDp = with(density) { fitRect.width.toDp() }
    val svHeightDp = with(density) { fitRect.height.toDp() }
    val leftStripWidthDp = with(density) { fitRect.left.toDp().value.coerceIn(52f, 64f) }.dp
    val leftStripWidthPx = with(density) { leftStripWidthDp.toPx() }
    val rightBlackBarDp = with(density) { (viewSizeW - (fitRect.left + fitRect.width)).coerceAtLeast(0f).toDp() }
    val rightReservedEndDp = computeRightOverlayReservedEndDp(sidebarVisible, safeInsets.end, rightBlackBarDp)
    val rightSidebarWidthPx = with(density) { rightReservedEndDp.toPx() }
    val effectiveDisplays = remember(reportedMonitors, videoWidth, videoHeight) {
        effectiveRemoteDisplays(reportedMonitors, videoWidth, videoHeight)
    }
    val isConnected = sessionState is FfiSessionState.Connected

    Box(
        modifier = Modifier
            .fillMaxSize()
            .background(Color.Black)
            .clipToBounds()
            .onSizeChanged { sz ->
                if (sz.width > 0 && sz.height > 0) {
                    viewSizeW = sz.width.toFloat()
                    viewSizeH = sz.height.toFloat()
                    val landNow = viewSizeW > viewSizeH
                    val compactNow = isCompactFloatingSessionWindow(
                        windowWidthDp = with(density) { sz.width.toDp() },
                        windowHeightDp = with(density) { sz.height.toDp() },
                        isMultiWindow = isInMultiWindowMode,
                    )
                    val reserveNow = landNow && !compactNow
                    val insL = if (reserveNow) with(density) { (topLeftStartDp + (if (showConnectionHud) 60.dp else 56.dp) + 4.dp).toPx() } else 0f
                    val insR = if (reserveNow) with(density) { (if (sidebarVisible) 58.dp else (COLLAPSED_SIDEBAR_RESERVED_END_DP + safeInsets.end)).toPx() } else 0f
                    touchEngine.updateViewportAndVideo(
                        viewWidth = viewSizeW,
                        viewHeight = viewSizeH,
                        videoWidth = videoWidth.toFloat(),
                        videoHeight = videoHeight.toFloat(),
                        contentInsetLeftPx = insL,
                        contentInsetRightPx = insR,
                    )
                    syncTransformAndCursorImmediately()
                }
            },
    ) {
        if (isInMultiWindowMode) {
            // Use TextureView in freeform/multi-window mode so OEM window-scaling matrices and
            // rounded corners scale the live video frame accurately without HWC child-layer drift.
            AndroidView(
                factory = { ctx ->
                    TextureView(ctx).apply {
                        contentDescription = "RemoteSurfaceView"
                        importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_YES
                        isOpaque = true
                        surfaceTextureListener = mediaPipeline
                        val listener = View.OnLayoutChangeListener { v, _, _, _, _, _, _, _, _ ->
                            applySessionTextureViewTransform(v as TextureView, touchEngine.viewportTransform)
                        }
                        textureLayoutListenerRef[0] = listener
                        addOnLayoutChangeListener(listener)
                        sessionTextureViewRef = this
                        surfaceViewRef = null
                    }
                },
                update = { tv ->
                    sessionTextureViewRef = tv
                    surfaceViewRef = null
                    if (tv.surfaceTextureListener !== mediaPipeline) {
                        tv.surfaceTextureListener = mediaPipeline
                    }
                    applySessionTextureViewTransform(tv, touchEngine.viewportTransform)
                },
                onRelease = { tv ->
                    textureLayoutListenerRef[0]?.let { tv.removeOnLayoutChangeListener(it) }
                    textureLayoutListenerRef[0] = null
                    detachTextureListenerAfterWindowDetach(tv, mediaPipeline)
                    if (sessionTextureViewRef === tv) {
                        sessionTextureViewRef = null
                    }
                },
                modifier = Modifier
                    .fillMaxSize()
                    .zIndex(0f),
            )
        } else {
            // Zero-copy hardware MediaCodec SurfaceView laid out directly at rounded aspectFitRect
            AndroidView(
                factory = { ctx ->
                    SurfaceView(ctx).apply {
                        contentDescription = "RemoteSurfaceView"
                        importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_YES
                        holder.addCallback(mediaPipeline)
                        val listener = View.OnLayoutChangeListener { v, _, _, _, _, _, _, _, _ ->
                            applySurfaceViewTransform(v as SurfaceView, touchEngine.viewportTransform)
                        }
                        surfaceLayoutListenerRef[0] = listener
                        addOnLayoutChangeListener(listener)
                        surfaceViewRef = this
                        sessionTextureViewRef = null
                    }
                },
                update = { sv ->
                    surfaceViewRef = sv
                    sessionTextureViewRef = null
                    applySurfaceViewTransform(sv, touchEngine.viewportTransform)
                },
                onRelease = { sv ->
                    surfaceLayoutListenerRef[0]?.let { sv.removeOnLayoutChangeListener(it) }
                    surfaceLayoutListenerRef[0] = null
                    detachSurfaceCallbackAfterWindowDetach(sv, mediaPipeline)
                    if (surfaceViewRef === sv) {
                        surfaceViewRef = null
                    }
                },
                modifier = Modifier
                    .offset { IntOffset(fitRect.left.roundToInt(), fitRect.top.roundToInt()) }
                    .size(svWidthDp, svHeightDp)
                    .zIndex(0f),
            )
        }

        SessionTransitionOverlay(
            rustBridge = rustBridge,
            mediaPipeline = mediaPipeline,
            modifier = Modifier
                .offset { IntOffset(fitRect.left.roundToInt(), fitRect.top.roundToInt()) }
                .size(svWidthDp, svHeightDp)
                .zIndex(0.5f),
        )

        // 120Hz local trackpad cursor overlay (hidden while radial virtual mouse renders its built-in 0-lag arrow)
        val showLocalCursor = inputMode == InputMode.TRACKPAD && !(showVirtualMouseWheel && virtualMouseExpanded)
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
                },
                onRelease = { view ->
                    if (cursorViewRef === view) {
                        cursorViewRef = null
                    }
                },
                modifier = Modifier
                    .fillMaxSize()
                    .zIndex(6f),
            )
        }

        // 0ms visual touch ripples in mouse mode (isolated state scope prevents SurfaceView recomposition)
        if (inputMode == InputMode.TRACKPAD) {
            TrackpadRippleLayer(
                touchFeedbackEvents = touchFeedbackEvents,
                modifier = Modifier
                    .fillMaxSize()
                    .zIndex(1f),
            )
        }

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

        SessionImeLiftObserver(
            viewSizeH = viewSizeH,
            imeClearancePx = imeClearancePx,
            sessionConnected = sessionConnected,
            showUnlockPasswordDialog = showUnlockPasswordDialog,
            virtualMouseExpanded = virtualMouseExpanded,
            keyboardBarVisible = keyboardBarVisible,
            touchEngine = touchEngine,
            onCollapseVirtualMouse = { virtualMouseExpanded = false },
            onDismissKeyboard = { keyboardBarVisible = false },
            onImeLiftChanged = { nextLift ->
                if (imeLiftYState != nextLift) {
                    imeLiftYState = nextLift
                    applyCombinedCanvasShift()
                }
            },
        )

        // Isolated status chips & telemetry HUD (1Hz stats & media flows recompose only these leaves)
        SessionStatusAndTelemetryLayer(
            rustBridge = rustBridge,
            mediaPipeline = mediaPipeline,
            sessionState = sessionState,
            isConnected = isConnected,
            isCompactFloating = isCompactFloating,
            videoHeight = videoHeight,
            fitLeftPx = fitRect.left,
            showConnectionHud = showConnectionHud,
            leftQuickRailExpanded = leftQuickRailExpanded,
            leftMouseTriggersVisible = leftMouseTriggersVisible,
            effectiveDisplays = effectiveDisplays,
            activeMonitorIndex = activeMonitorIndex,
            safeInsets = safeInsets,
            rightReservedEndDp = rightReservedEndDp,
            zoomScale = reportedZoomScale,
            onCycleMonitor = {
                if (rustBridge.hostLockState.value.locked) {
                    showBanner("锁屏状态下仅支持在解锁屏操作")
                    return@SessionStatusAndTelemetryLayer
                }
                val next = (activeMonitorIndex + 1) % effectiveDisplays.size
                effectiveStickyTracker.releaseAll()
                touchEngine.cancelAllActiveInputs()
                touchEngine.onMonitorSwitched()
                panelUiState = panelUiState.copy(selectedWidth = 0, selectedHeight = 0)
                rustBridge.switchMonitor(next)
                showBanner("已切换至显示器 ${next + 1}")
            },
            onOpenLeftQuickRail = {
                drawerExpanded = false
                keyboardBarVisible = false
                leftQuickRailExpanded = true
            },
            onShowBanner = ::showBanner,
            onResetZoom = {
                touchEngine.resetZoom()
                syncTransformAndCursorImmediately()
                showBanner("已还原 1.0x 画面比例")
            },
        )

        // Mode A Wujie 5-zone radial virtual mouse wheel at z = 7.5f (above RightRemoteSidebar at z = 7f,
        // below RightControlDrawer at z = 8f). Remains mounted so drawer open/close never tears down state.
        if (isConnected && showVirtualMouseWheel && !isCompactFloating) {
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
                hideCollapsedOrb = drawerExpanded && !virtualMouseExpanded,
                cursorUnshiftedScreenPosProvider = { cursorUnshiftedPosState.value },
                initialCollapsedNormX = radialMouseNormX,
                initialCollapsedNormY = radialMouseNormY,
                verticalBias = sidebarVerticalBias,
                onCollapsedPosNormChanged = onUpdateRadialMouseNormPos,
                onCanvasEdgeShiftChange = { shift -> applyEdgeShiftImmediately(shift) },
                onExpandAtArrowTipScreenPos = { arrowTip ->
                    keyboardBarVisible = false
                    if (imeLiftYState != 0f) {
                        imeLiftYState = 0f
                    }
                    resetVirtualMouseShift()
                    val norm = touchEngine.viewportTransform.screenToNormalized(arrowTip.x, arrowTip.y)
                    touchEngine.setCursorNormalizedForVirtualMouse(norm.normX, norm.normY)
                    cursorUnshiftedPosState.value = touchEngine.currentCursorUnliftedScreenPos()
                    syncTransformAndCursorImmediately()
                },
                onExpandedChange = { expanded ->
                    virtualMouseExpanded = expanded
                },
                onAnyButtonPressedChange = { pressed -> virtualMouseBtnPressed = pressed },
                onPointerDragActiveChange = {},
                onLeftBarTriggersVisibleChange = { visible -> leftMouseTriggersVisible = visible },
                onInteractingChange = { interacting -> virtualMouseInteracting = interacting },
                hasActiveLeftDrawer = leftQuickRailExpanded,
                getCursorUnliftedScreenPos = { touchEngine.currentCursorUnliftedScreenPos() },
                getCursorNormalizedPos = { touchEngine.currentCursorNormalized() },
                getDesktopUnshiftedBounds = {
                    val vp = touchEngine.viewportTransform
                    val (tlX, tlY) = vp.normalizedToUnliftedScreen(0f, 0f)
                    val (brX, brY) = vp.normalizedToUnliftedScreen(1f, 1f)
                    Offset(tlX, tlY) to Offset(brX, brY)
                },
                onPanZoomedViewport = { dx, dy ->
                    val panned = touchEngine.panViewportBy(dx, dy)
                    if (panned) {
                        syncTransformAndCursorImmediately()
                    }
                    panned
                },
                onMoveCursorByScreenDeltaApplied = { dx, dy ->
                    val applied = touchEngine.moveCursorDirectScreenDeltaApplied(dx, dy, autoPanZoom = false)
                    cursorUnshiftedPosState.value = touchEngine.currentCursorUnliftedScreenPos()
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
                    .zIndex(7.5f),
            )
        }

        // Right Sidebar, Slide-Over Drawer & Toast (z = 7f) in isolated telemetry scope
        if (!isCompactFloating) {
        SessionRightControlsLayer(
            rustBridge = rustBridge,
            mediaPipeline = mediaPipeline,
            sessionState = sessionState,
            inputMode = inputMode,
            touchSettings = touchSettings,
            zoomScale = reportedZoomScale,
            transportMode = transportMode,
            isLandscape = isLandscape,
            maxDisplayRefreshHz = maxDisplayRefreshHz,
            activeVideoFps = videoConfig?.fps?.toInt() ?: 0,
            onTargetFpsChanged = onTargetFpsChanged,
            showConnectionHud = showConnectionHud,
            onToggleShowConnectionHud = onToggleShowConnectionHud,
            remoteAudioEnabled = remoteAudioEnabled,
            onToggleRemoteAudio = onToggleRemoteAudio,
            showVirtualMouseWheel = showVirtualMouseWheel,
            onToggleVirtualMouseWheel = { enabled ->
                if (!enabled) {
                    virtualMouseExpanded = false
                    virtualMouseBtnPressed = false
                    resetVirtualMouseShift()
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
            onPanelUiStateChange = { updated ->
                if (updated.maxFpsMode != panelUiState.maxFpsMode || updated.selectedFps != panelUiState.selectedFps) {
                    userPickedFps = true
                }
                panelUiState = updated
            },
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
            onPreviewTouchSettings = { updated ->
                touchEngine.updateSettings(updated)
            },
            onToggleKeyboardBar = {
                val next = !keyboardBarVisible
                if (next) {
                    drawerExpanded = false
                    leftQuickRailExpanded = false
                }
                keyboardBarVisible = next
            },
            onToggleOrientation = onToggleOrientation,
            onResetZoom = {
                touchEngine.resetZoom()
                syncTransformAndCursorImmediately()
                showBanner("已还原 1.0x 画面比例")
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
            onSendMouseWheel = { dx, dy -> touchEngine.sendSyncedMouseWheel(dx, dy) },
            onPrepareScrollTarget = { touchEngine.syncCursorForExternalScroll() },
            onRightDrawerExpandedChange = { expanded ->
                if (expanded) {
                    keyboardBarVisible = false
                    leftQuickRailExpanded = false
                }
                drawerExpanded = expanded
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
            safeInsets = safeInsets,
            displays = effectiveDisplays,
            activeMonitorIndex = activeMonitorIndex,
            onCycleMonitor = {
                if (rustBridge.hostLockState.value.locked) {
                    showBanner("锁屏状态下仅支持在解锁屏操作")
                    return@SessionRightControlsLayer
                }
                if (effectiveDisplays.size > 1) {
                    val next = (activeMonitorIndex + 1) % effectiveDisplays.size
                    effectiveStickyTracker.releaseAll()
                    touchEngine.cancelAllActiveInputs()
                    touchEngine.onMonitorSwitched()
                    panelUiState = panelUiState.copy(selectedWidth = 0, selectedHeight = 0)
                    rustBridge.switchMonitor(next)
                    showBanner("已切换至显示器 ${next + 1}")
                }
            },
            onSelectMonitor = { targetIndex ->
                if (rustBridge.hostLockState.value.locked && targetIndex != 0) {
                    showBanner("锁屏状态下仅支持在解锁屏操作")
                    return@SessionRightControlsLayer
                }
                if (effectiveDisplays.size > 1 && targetIndex != activeMonitorIndex) {
                    effectiveStickyTracker.releaseAll()
                    touchEngine.cancelAllActiveInputs()
                    touchEngine.onMonitorSwitched()
                    panelUiState = panelUiState.copy(selectedWidth = 0, selectedHeight = 0)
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
                virtualMouseInteracting = false
                leftMouseTriggersVisible = false
                panelUiState = ControlPanelUiState(
                    selectedCodec = if (hevcSupported) FfiVideoCodec.HEVC else FfiVideoCodec.H264,
                    directCommitEnabled = panelUiState.directCommitEnabled,
                )
                cursorModel.setLocalPositionLocked(false)
                resetVirtualMouseShift()
                syncTransformAndCursorImmediately()
                effectiveStickyTracker.releaseAll()
                touchEngine.cancelAllActiveInputs()
                rustBridge.connectOnlineHost(host)
            },
            drawerExpandedOverride = drawerExpanded,
            videoWidth = videoWidth,
            videoHeight = videoHeight,
            stickyModifierTracker = effectiveStickyTracker,
            zoomEnabled = zoomEnabled,
            p2pEnabled = p2pEnabled,
            rightBlackBarDp = rightBlackBarDp,
            hevcSupported = hevcSupported,
            onSelectNetworkMode = { p2pDirect ->
                rustBridge.selectSimplifiedNetworkMode(p2pDirect)
                showBanner(if (p2pDirect) "已切换为智能直连（优先 LAN/P2P，失败无感回退 UDP 中继）" else "已切换为仅走 UDP 中继")
            },
            onToggleZoomEnabled = { enabled ->
                zoomEnabled = enabled
                touchEngine.setZoomEnabled(enabled)
                syncTransformAndCursorImmediately()
                showBanner(if (enabled) "已开启双指画面放大" else "已关闭画面放大并还原 1.0x")
            },
            hasSavedUnlockPassword = hasSavedUnlockPassword,
            onOpenUnlockPasswordDialog = { hostLockState ->
                drawerExpanded = false
                unlockDialogShouldSubmit = hostLockState.locked && hostLockState.serviceReady
                showUnlockPasswordDialog = true
            },
        )
        }

        if (isCompactFloating) {
            CompactFloatingSessionControls(
                isConnected = isConnected,
                keyboardBarVisible = keyboardBarVisible,
                bannerText = bannerText,
                safeInsets = safeInsets,
                onToggleKeyboard = { keyboardBarVisible = !keyboardBarVisible },
                onPushClipboard = {
                    val sent = onPushClipboard()
                    showBanner(if (sent) "已同步本机剪贴板到电脑" else "剪贴板为空、敏感或无变化")
                },
                onRequestIdr = {
                    mediaPipeline.requestManualRefreshIdr()
                    showBanner("已请求刷新关键帧")
                },
                onToggleOrientation = onToggleOrientation,
                onDisconnect = ::performDisconnect,
                modifier = Modifier
                    .fillMaxSize()
                    .zIndex(8f),
            )
        }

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

        // Upper-Left Edge Horizontal Swipe-Out Quick Shortcut Rail (hidden handle while left mouse triggers show)
        if (isConnected && !isCompactFloating) {
            val shortcutPressTracker = remember(keySender) { ShortcutPressTracker(keySender) }
            LeftQuickShortcutEdgeAndRail(
                expanded = leftQuickRailExpanded,
                items = quickShortcutItems,
                safeInsets = safeInsets,
                topHandleOffsetDp = if (showConnectionHud) safeInsets.top + 114.dp else safeInsets.top + 32.dp,
                leftMouseTriggersVisible = leftMouseTriggersVisible,
                showEdgeHandle = false,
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

        // Lock screen unlock overlay & UIPI notice in isolated state consumer
        if (isAndroidHost && isConnected && !isCompactFloating) {
            AndroidHostQuickNavBar(
                keySender = keySender,
                onLockHost = {
                    rustBridge.lockRemoteHost()
                    showBanner("已锁屏")
                },
                modifier = Modifier
                    .align(Alignment.BottomCenter)
                    .padding(bottom = safeInsets.bottom + 10.dp)
                    .zIndex(7.2f),
            )
        }

        SessionLockOverlayLayer(
            rustBridge = rustBridge,
            activeRoomId = activeRoomId,
            isConnected = isConnected,
            drawerExpanded = drawerExpanded,
            hasSavedUnlockPassword = hasSavedUnlockPassword,
            isUnlocking = isUnlocking,
            lastSeenUipiSeq = lastSeenUipiSeq,
            safeInsets = safeInsets,
            leftStripWidthDp = leftStripWidthDp,
            rightReservedEndDp = rightReservedEndDp,
            showUnlockPasswordDialog = showUnlockPasswordDialog,
            unlockDialogShouldSubmit = unlockDialogShouldSubmit,
            currentHostName = currentHostName,
            onUpdateLastSeenUipiSeq = { lastSeenUipiSeq = it },
            onShowBanner = ::showBanner,
            onSetUnlocking = { isUnlocking = it },
            onOpenUnlockDialog = { submit ->
                unlockDialogShouldSubmit = submit
                showUnlockPasswordDialog = true
            },
            onDismissUnlockDialog = { showUnlockPasswordDialog = false },
            onSavePassword = { pwd ->
                val saved = unlockStore.saveCredential(hostCredKey, pwd)
                if (saved) {
                    localCredVersion++
                    onUnlockStoreChanged()
                }
                saved
            },
            onLoadPassword = { unlockStore.loadCredential(hostCredKey) },
            onClearPassword = {
                unlockStore.clearCredential(hostCredKey)
                localCredVersion++
                onUnlockStoreChanged()
            },
        )
    }
}

@Composable
private fun SessionStatusAndTelemetryLayer(
    rustBridge: RustBridge,
    mediaPipeline: MediaPipeline,
    sessionState: FfiSessionState,
    isConnected: Boolean,
    isCompactFloating: Boolean = false,
    videoHeight: Int,
    fitLeftPx: Float,
    showConnectionHud: Boolean,
    leftQuickRailExpanded: Boolean,
    leftMouseTriggersVisible: Boolean,
    effectiveDisplays: List<RemoteDisplayInfo>,
    activeMonitorIndex: Int,
    safeInsets: SafeEdgeInsets,
    rightReservedEndDp: Dp,
    zoomScale: Float,
    onCycleMonitor: () -> Unit,
    onOpenLeftQuickRail: () -> Unit = {},
    onShowBanner: (String) -> Unit = {},
    onResetZoom: () -> Unit,
) {
    val firstFrameRendered by mediaPipeline.firstFrameRenderedFlow.collectAsState()
    val renderStalled by mediaPipeline.renderStalledFlow.collectAsState()
    val hostLockState by rustBridge.hostLockState.collectAsState()
    val density = LocalDensity.current
    var connectedAtElapsedMs by remember { mutableLongStateOf(0L) }
    LaunchedEffect(sessionState) {
        when (sessionState) {
            is FfiSessionState.Connected -> {
                if (connectedAtElapsedMs == 0L) {
                    connectedAtElapsedMs = SystemClock.elapsedRealtime()
                }
            }
            is FfiSessionState.Reconnecting -> Unit
            else -> {
                connectedAtElapsedMs = 0L
            }
        }
    }

    Box(modifier = Modifier.fillMaxSize().zIndex(3f)) {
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
                if (!hostLockState.locked) {
                    Surface(
                        modifier = Modifier
                            .align(Alignment.TopCenter)
                            .zIndex(4f)
                            .padding(top = safeInsets.top + 10.dp),
                        shape = ContinuousCapsule,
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
            }
            if (!isCompactFloating) {
            val leftBlackBarDp = with(density) { fitLeftPx.toDp() }
            val topLeftStartDp = maxOf(4.dp, safeInsets.topStart)
            val maxHudWidthDp = (leftBlackBarDp - topLeftStartDp - 4.dp).coerceIn(50.dp, 60.dp)
            AnimatedVisibility(
                visible = !leftQuickRailExpanded && !leftMouseTriggersVisible,
                enter = fadeIn(tween(140)),
                exit = fadeOut(tween(100)),
                modifier = Modifier
                    .align(Alignment.TopStart)
                    .zIndex(4f)
                    .padding(start = topLeftStartDp, top = safeInsets.top + 6.dp),
            ) {
                Column(
                    verticalArrangement = Arrangement.spacedBy(6.dp),
                    horizontalAlignment = Alignment.Start,
                ) {
                    if (showConnectionHud) {
                        val stats by rustBridge.stats.collectAsState()
                        val renderedFps by mediaPipeline.renderedFpsFlow.collectAsState()
                        val excessRttMs by rustBridge.excessRttMs.collectAsState()
                        LeftTelemetryOverlay(
                            sessionState = sessionState,
                            stats = stats,
                            videoHeight = videoHeight,
                            renderedFps = renderedFps,
                            excessRttMs = excessRttMs,
                            renderStalled = renderStalled,
                            sessionConnectedAtElapsedMs = connectedAtElapsedMs,
                            modifier = Modifier.widthIn(min = 50.dp, max = maxHudWidthDp),
                        )
                    }
                    LeftMonitorSwitchPill(
                        displays = effectiveDisplays,
                        activeMonitorIndex = activeMonitorIndex,
                        onCycleMonitor = onCycleMonitor,
                        isHostLocked = hostLockState.locked,
                        onLockedBlocked = { onShowBanner("锁屏状态下仅支持在解锁屏操作") },
                        modifier = Modifier.width(54.dp),
                    )
                    LeftMoreQuickPill(
                        onOpenQuickRail = onOpenLeftQuickRail,
                        modifier = Modifier.width(54.dp),
                    )
                }
            }
            if (zoomScale > 1.05f) {
                ZoomResetChip(
                    zoomScale = zoomScale,
                    onResetZoom = onResetZoom,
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
        }
    }
}

@Composable
private fun SessionRightControlsLayer(
    rustBridge: RustBridge,
    mediaPipeline: MediaPipeline,
    sessionState: FfiSessionState,
    inputMode: InputMode,
    touchSettings: TouchSettings,
    zoomScale: Float,
    transportMode: FfiTransportMode,
    isLandscape: Boolean,
    maxDisplayRefreshHz: Int = 60,
    activeVideoFps: Int = 0,
    onTargetFpsChanged: (Int) -> Unit = {},
    showConnectionHud: Boolean,
    onToggleShowConnectionHud: (Boolean) -> Unit,
    remoteAudioEnabled: Boolean = true,
    onToggleRemoteAudio: (Boolean) -> Unit = {},
    showVirtualMouseWheel: Boolean,
    onToggleVirtualMouseWheel: (Boolean) -> Unit,
    showLeftMouseButtons: Boolean,
    onToggleLeftMouseButtons: (Boolean) -> Unit,
    sidebarVisible: Boolean,
    onToggleSidebarVisible: () -> Unit,
    keyboardBarVisible: Boolean,
    bannerText: String?,
    panelUiState: ControlPanelUiState,
    onPanelUiStateChange: (ControlPanelUiState) -> Unit,
    keySender: KeyEventSender,
    onToggleInputMode: (InputMode) -> Unit,
    onUpdateTouchSettings: (TouchSettings) -> Unit,
    onPreviewTouchSettings: ((TouchSettings) -> Unit)? = null,
    onToggleKeyboardBar: () -> Unit,
    onToggleOrientation: () -> Unit,
    onResetZoom: () -> Unit,
    onSendQualityConfig: (FfiQualityConfig) -> Unit,
    onSendDisplayConfig: (FfiDisplayConfig) -> Unit,
    onSetTransportMode: (FfiTransportMode) -> Unit,
    onPushClipboard: () -> Unit,
    onRequestIdr: () -> Unit,
    onDisconnect: () -> Unit,
    onSendMouseWheel: (Short, Short) -> Unit,
    onPrepareScrollTarget: () -> Unit = {},
    onRightDrawerExpandedChange: (Boolean) -> Unit,
    keyboardDockedTop: Boolean,
    onToggleKeyboardDock: () -> Unit,
    sidebarVerticalBias: Float,
    onAdjustVerticalBias: (Float) -> Unit,
    onSetZoomScale: (Float) -> Unit,
    safeInsets: SafeEdgeInsets,
    displays: List<RemoteDisplayInfo>,
    activeMonitorIndex: Int,
    onCycleMonitor: () -> Unit,
    onSelectMonitor: (Int) -> Unit,
    onlineHosts: List<FfiOnlineHost>,
    activeRoomId: String?,
    onSwitchHost: (FfiOnlineHost) -> Unit,
    drawerExpandedOverride: Boolean,
    videoWidth: Int,
    videoHeight: Int,
    stickyModifierTracker: StickyModifierTracker,
    zoomEnabled: Boolean,
    p2pEnabled: Boolean,
    onSelectNetworkMode: (Boolean) -> Unit,
    rightBlackBarDp: Dp = 0.dp,
    hevcSupported: Boolean = false,
    onToggleZoomEnabled: (Boolean) -> Unit,
    hasSavedUnlockPassword: Boolean,
    onOpenUnlockPasswordDialog: (FfiHostLockState) -> Unit,
) {
    val hostLockState by rustBridge.hostLockState.collectAsState()
    val staticStats = remember(rustBridge) { rustBridge.stats.value }

    FloatingOrbAndControls(
        sessionState = sessionState,
        stats = staticStats,
        safeInsets = safeInsets,
        displays = displays,
        activeMonitorIndex = activeMonitorIndex,
        onCycleMonitor = onCycleMonitor,
        onSelectMonitor = onSelectMonitor,
        onlineHosts = onlineHosts,
        activeRoomId = activeRoomId,
        onSwitchHost = onSwitchHost,
        renderedFps = null,
        drawerExpandedOverride = drawerExpandedOverride,
        inputMode = inputMode,
        touchSettings = touchSettings,
        zoomScale = zoomScale,
        transportMode = transportMode,
        isLandscape = isLandscape,
        maxDisplayRefreshHz = maxDisplayRefreshHz,
        activeVideoFps = activeVideoFps,
        onTargetFpsChanged = onTargetFpsChanged,
        showConnectionHud = showConnectionHud,
        onToggleShowConnectionHud = onToggleShowConnectionHud,
        remoteAudioEnabled = remoteAudioEnabled,
        onToggleRemoteAudio = onToggleRemoteAudio,
        showVirtualMouseWheel = showVirtualMouseWheel,
        onToggleVirtualMouseWheel = onToggleVirtualMouseWheel,
        showLeftMouseButtons = showLeftMouseButtons,
        onToggleLeftMouseButtons = onToggleLeftMouseButtons,
        sidebarVisible = sidebarVisible,
        onToggleSidebarVisible = onToggleSidebarVisible,
        keyboardBarVisible = keyboardBarVisible,
        bannerText = bannerText,
        panelUiState = panelUiState,
        onPanelUiStateChange = onPanelUiStateChange,
        keySender = keySender,
        onToggleInputMode = onToggleInputMode,
        onUpdateTouchSettings = onUpdateTouchSettings,
        onPreviewTouchSettings = onPreviewTouchSettings,
        onToggleKeyboardBar = onToggleKeyboardBar,
        onToggleOrientation = onToggleOrientation,
        onResetZoom = onResetZoom,
        keyboardDockedTop = keyboardDockedTop,
        onToggleKeyboardDock = onToggleKeyboardDock,
        sidebarVerticalBias = sidebarVerticalBias,
        onAdjustVerticalBias = onAdjustVerticalBias,
        onSetZoomScale = onSetZoomScale,
        onSendQualityConfig = onSendQualityConfig,
        onSendDisplayConfig = onSendDisplayConfig,
        onSetTransportMode = onSetTransportMode,
        onPushClipboard = onPushClipboard,
        onRequestIdr = onRequestIdr,
        onDisconnect = onDisconnect,
        onSendMouseWheel = onSendMouseWheel,
        onPrepareScrollTarget = onPrepareScrollTarget,
        onRightDrawerExpandedChange = onRightDrawerExpandedChange,
        excessRttMs = 0L,
        renderStalled = false,
        videoWidth = videoWidth,
        videoHeight = videoHeight,
        stickyModifierTracker = stickyModifierTracker,
        zoomEnabled = zoomEnabled,
        onToggleZoomEnabled = onToggleZoomEnabled,
        hasSavedUnlockPassword = hasSavedUnlockPassword,
        onOpenUnlockPasswordDialog = { onOpenUnlockPasswordDialog(hostLockState) },
        isHostLocked = hostLockState.locked,
        p2pEnabled = p2pEnabled,
        onSelectNetworkMode = onSelectNetworkMode,
        rightBlackBarDp = rightBlackBarDp,
        hevcSupported = hevcSupported,
        liveStatsFlow = rustBridge.stats,
        liveRenderedFpsFlow = mediaPipeline.renderedFpsFlow,
        liveExcessRttMsFlow = rustBridge.excessRttMs,
        liveRenderStalledFlow = mediaPipeline.renderStalledFlow,
        modifier = Modifier
            .fillMaxSize()
            .zIndex(if (drawerExpandedOverride) 8f else 7f),
    )
}

@Composable
private fun SessionTransitionOverlay(
    rustBridge: RustBridge,
    mediaPipeline: MediaPipeline,
    modifier: Modifier = Modifier,
) {
    val snapshot by rustBridge.transitionSnapshot.collectAsState()
    val firstFrameRendered by mediaPipeline.firstFrameRenderedFlow.collectAsState()
    LaunchedEffect(firstFrameRendered) {
        if (firstFrameRendered) {
            delay(160L)
            rustBridge.clearTransitionSnapshot()
        }
    }
    AnimatedVisibility(
        visible = snapshot != null && !firstFrameRendered,
        enter = fadeIn(tween(0)),
        exit = fadeOut(tween(140)),
        modifier = modifier,
    ) {
        snapshot?.let { bmp ->
            Image(
                bitmap = bmp,
                contentDescription = null,
                contentScale = ContentScale.Fit,
                modifier = Modifier.fillMaxSize(),
            )
        }
    }
}

@Composable
private fun TrackpadRippleLayer(
    touchFeedbackEvents: SharedFlow<TouchFeedbackEvent>,
    modifier: Modifier = Modifier,
) {
    var activeRipples by remember { mutableStateOf<List<TouchFeedbackEvent>>(emptyList()) }
    LaunchedEffect(touchFeedbackEvents) {
        touchFeedbackEvents.collect { ev ->
            val uiEvent = ev.copy(timestampMs = SystemClock.elapsedRealtime())
            activeRipples = (activeRipples + uiEvent).takeLast(8)
        }
    }
    TouchFeedbackOverlay(
        feedbackEvents = activeRipples,
        onPruneExpired = { nowMs ->
            activeRipples = activeRipples.filter { (nowMs - it.timestampMs) < 460L }
        },
        modifier = modifier,
    )
}

@Composable
private fun SessionLockOverlayLayer(
    rustBridge: RustBridge,
    activeRoomId: String?,
    isConnected: Boolean,
    drawerExpanded: Boolean,
    hasSavedUnlockPassword: Boolean,
    isUnlocking: Boolean,
    lastSeenUipiSeq: UInt,
    safeInsets: SafeEdgeInsets,
    leftStripWidthDp: Dp,
    rightReservedEndDp: Dp,
    showUnlockPasswordDialog: Boolean,
    unlockDialogShouldSubmit: Boolean,
    currentHostName: String,
    onUpdateLastSeenUipiSeq: (UInt) -> Unit,
    onShowBanner: (String) -> Unit,
    onSetUnlocking: (Boolean) -> Unit,
    onOpenUnlockDialog: (submitImmediately: Boolean) -> Unit,
    onDismissUnlockDialog: () -> Unit,
    onSavePassword: (String) -> Boolean,
    onLoadPassword: () -> String?,
    onClearPassword: () -> Unit,
) {
    val hostLockEvent by rustBridge.hostLockEvent.collectAsState()
    val hostLockState = hostLockEvent.state
    var suppressStaleUnlockHint by remember(activeRoomId) { mutableStateOf(false) }
    var unlockAttemptAtSeq by remember(activeRoomId) { mutableLongStateOf(-1L) }

    LaunchedEffect(hostLockEvent.seq) {
        val state = hostLockEvent.state
        if (unlockAttemptAtSeq >= 0L && hostLockEvent.seq > unlockAttemptAtSeq) {
            suppressStaleUnlockHint = false
            unlockAttemptAtSeq = -1L
            if (!state.locked || !state.statusHint.isNullOrBlank()) {
                onSetUnlocking(false)
            }
        } else if (!state.locked) {
            onSetUnlocking(false)
        } else if (!state.statusHint.isNullOrBlank() && !suppressStaleUnlockHint) {
            onSetUnlocking(false)
        }
        if (state.uipiBlockedSeq > lastSeenUipiSeq) {
            onUpdateLastSeenUipiSeq(state.uipiBlockedSeq)
            onShowBanner("该窗口为管理员权限，请在电脑端开启「系统增强服务」即可点击")
        }
    }

    LaunchedEffect(isUnlocking, unlockAttemptAtSeq) {
        if (isUnlocking) {
            val attemptSeq = unlockAttemptAtSeq
            delay(17_500L)
            if (unlockAttemptAtSeq == attemptSeq) {
                suppressStaleUnlockHint = false
                unlockAttemptAtSeq = -1L
                onSetUnlocking(false)
                onShowBanner("等待主机响应超时，请确认电脑端服务运行后重试")
            }
        } else {
            suppressStaleUnlockHint = false
            unlockAttemptAtSeq = -1L
        }
    }

    if (isConnected && !drawerExpanded) {
        Box(modifier = Modifier.fillMaxSize().zIndex(9f)) {
            LockScreenUnlockOverlay(
                hostLockState = hostLockState,
                hasSavedPassword = hasSavedUnlockPassword,
                isUnlocking = isUnlocking,
                suppressStatusHint = suppressStaleUnlockHint,
                onOneTapUnlock = {
                    val saved = onLoadPassword()
                    if (!saved.isNullOrEmpty()) {
                        suppressStaleUnlockHint = true
                        unlockAttemptAtSeq = hostLockEvent.seq
                        onSetUnlocking(true)
                        rustBridge.unlockRemoteHost(saved)
                    } else {
                        if (hasSavedUnlockPassword) {
                            onShowBanner("本地保存的解锁密码已失效，请重新输入")
                        }
                        onOpenUnlockDialog(true)
                    }
                },
                onServiceNotReadyClick = {
                    onShowBanner("需在电脑端开启「系统增强服务」后才可使用一键解锁")
                },
                onEditPassword = {
                    onOpenUnlockDialog(hostLockState.locked && hostLockState.serviceReady)
                },
                modifier = Modifier
                    .align(Alignment.BottomCenter)
                    .padding(
                        bottom = safeInsets.bottom + 20.dp,
                        start = leftStripWidthDp,
                        end = rightReservedEndDp,
                    ),
            )
        }
    }

    if (showUnlockPasswordDialog) {
        UnlockPasswordSetupDialog(
            hostLabel = currentHostName,
            hasExisting = hasSavedUnlockPassword,
            unlockImmediately = unlockDialogShouldSubmit,
            onDismiss = onDismissUnlockDialog,
            onSaveAndMaybeUnlock = { pwd ->
                if (!onSavePassword(pwd)) {
                    onShowBanner("保存解锁密码失败（本机密钥库异常）")
                    return@UnlockPasswordSetupDialog
                }
                onDismissUnlockDialog()
                if (unlockDialogShouldSubmit && hostLockState.locked && hostLockState.serviceReady) {
                    suppressStaleUnlockHint = true
                    unlockAttemptAtSeq = hostLockEvent.seq
                    onSetUnlocking(true)
                    rustBridge.unlockRemoteHost(pwd)
                } else {
                    onShowBanner("已在本机安全保存解锁密码")
                }
            },
            onClear = {
                onClearPassword()
                onDismissUnlockDialog()
                onShowBanner("已清除本机解锁密码")
            },
        )
    }
}

@Composable
private fun AndroidHostQuickNavBar(
    keySender: KeyEventSender,
    onLockHost: () -> Unit,
    modifier: Modifier = Modifier,
) {
    var expanded by remember { mutableStateOf(true) }
    val tapKey: (Int) -> Unit = { vk ->
        keySender.sendKeyEvent(0u, vk.toUShort(), true, 0u)
        keySender.sendKeyEvent(0u, vk.toUShort(), false, 0u)
    }
    Row(
        modifier = modifier
            .background(Color(0xB8111827), ContinuousCapsule)
            .border(0.75.dp, Color.White.copy(alpha = 0.22f), ContinuousCapsule)
            .padding(horizontal = 8.dp, vertical = 5.dp),
        horizontalArrangement = Arrangement.spacedBy(4.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        if (expanded) {
            val items: List<Pair<String, () -> Unit>> = listOf(
                "返回" to { tapKey(0xA6) },
                "主页" to { tapKey(0xAC) },
                "任务" to { tapKey(0x7C) },
                "息屏" to { tapKey(0x5F) },
                "音-" to { tapKey(0xAE) },
                "音+" to { tapKey(0xAF) },
                "锁屏" to onLockHost,
            )
            items.forEach { (label, action) ->
                Text(
                    text = label,
                    color = Color.White,
                    fontSize = 11.5.sp,
                    fontWeight = FontWeight.Medium,
                    modifier = Modifier
                        .background(Color.White.copy(alpha = 0.12f), ContinuousCapsule)
                        .clickable(onClick = action)
                        .padding(horizontal = 8.dp, vertical = 5.dp),
                )
            }
        }
        Text(
            text = if (expanded) "收起" else "导航",
            color = Color(0xFF93C5FD),
            fontSize = 11.sp,
            fontWeight = FontWeight.SemiBold,
            modifier = Modifier
                .clickable { expanded = !expanded }
                .padding(horizontal = 6.dp, vertical = 5.dp),
        )
    }
}

@Composable
private fun SessionImeLiftObserver(
    viewSizeH: Float,
    imeClearancePx: Float,
    sessionConnected: Boolean,
    showUnlockPasswordDialog: Boolean,
    virtualMouseExpanded: Boolean,
    keyboardBarVisible: Boolean,
    touchEngine: TouchEngine,
    onCollapseVirtualMouse: () -> Unit,
    onDismissKeyboard: () -> Unit,
    onImeLiftChanged: (Float) -> Unit,
) {
    val density = LocalDensity.current
    val imeBottomPx = WindowInsets.ime.getBottom(density).toFloat()
    var prevImeBottomPx by remember { mutableFloatStateOf(0f) }
    var imeLockedFocusY by remember { mutableFloatStateOf(-1f) }

    LaunchedEffect(imeBottomPx, viewSizeH, sessionConnected, showUnlockPasswordDialog) {
        if (!sessionConnected || showUnlockPasswordDialog) {
            imeLockedFocusY = -1f
            onImeLiftChanged(0f)
            prevImeBottomPx = imeBottomPx
            return@LaunchedEffect
        }
        if (imeBottomPx > 0f && prevImeBottomPx <= 0f) {
            // Collapse expanded virtual mouse before capturing focus Y so the canvas lifts cleanly above IME
            val wasWheelOpen = virtualMouseExpanded
            if (wasWheelOpen) {
                onCollapseVirtualMouse()
            }
            imeLockedFocusY = touchEngine
                .lastInteractionUnliftedScreenPos(preferDirectTouch = !wasWheelOpen)
                .second
        } else if (imeBottomPx <= 0f && prevImeBottomPx > 0f) {
            imeLockedFocusY = -1f
            if (keyboardBarVisible) {
                onDismissKeyboard()
            }
        }
        prevImeBottomPx = imeBottomPx

        val focusY = if (imeLockedFocusY >= 0f) imeLockedFocusY else viewSizeH * 0.85f
        val nextLiftY = RadialMouseLayoutHelper.computeImeCanvasLiftY(
            focusUnliftedY = focusY,
            viewHeightPx = viewSizeH,
            imeBottomPx = imeBottomPx,
            clearancePx = imeClearancePx,
        )
        onImeLiftChanged(nextLiftY)
    }
}

internal fun detachSurfaceCallbackAfterWindowDetach(
    view: SurfaceView,
    callback: SurfaceHolder.Callback,
) {
    if (!view.isAttachedToWindow) {
        view.holder.removeCallback(callback)
        return
    }
    view.addOnAttachStateChangeListener(object : View.OnAttachStateChangeListener {
        override fun onViewAttachedToWindow(v: View) = Unit
        override fun onViewDetachedFromWindow(v: View) {
            v.removeOnAttachStateChangeListener(this)
            view.holder.removeCallback(callback)
        }
    })
}

internal fun detachTextureListenerAfterWindowDetach(
    view: TextureView,
    listener: TextureView.SurfaceTextureListener,
) {
    if (!view.isAttachedToWindow) {
        if (view.surfaceTextureListener === listener) {
            view.surfaceTextureListener = null
        }
        return
    }
    view.addOnAttachStateChangeListener(object : View.OnAttachStateChangeListener {
        override fun onViewAttachedToWindow(v: View) = Unit
        override fun onViewDetachedFromWindow(v: View) {
            v.removeOnAttachStateChangeListener(this)
            if (view.surfaceTextureListener === listener) {
                view.surfaceTextureListener = null
            }
        }
    })
}

@Composable
internal fun CompactFloatingSessionControls(
    isConnected: Boolean,
    keyboardBarVisible: Boolean,
    bannerText: String?,
    safeInsets: SafeEdgeInsets,
    onToggleKeyboard: () -> Unit,
    onPushClipboard: () -> Unit,
    onRequestIdr: () -> Unit,
    onToggleOrientation: () -> Unit,
    onDisconnect: () -> Unit,
    modifier: Modifier = Modifier,
) {
    var menuExpanded by remember { mutableStateOf(false) }
    Box(modifier = modifier) {
        Box(
            modifier = Modifier
                .align(Alignment.TopEnd)
                .padding(top = safeInsets.top + 8.dp, end = safeInsets.end + 8.dp),
        ) {
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(4.dp),
                modifier = Modifier
                    .background(Color(0xCC111827), ContinuousCapsule)
                    .border(0.75.dp, Color.White.copy(alpha = 0.28f), ContinuousCapsule)
                    .clickable { menuExpanded = true }
                    .padding(horizontal = 10.dp, vertical = 6.dp),
            ) {
                Icon(
                    imageVector = GlassIcons.MoreHoriz,
                    contentDescription = "小窗菜单",
                    tint = Color.White,
                    modifier = Modifier.size(16.dp),
                )
                Text(
                    text = "菜单",
                    color = Color.White,
                    fontSize = 11.5.sp,
                    fontWeight = FontWeight.SemiBold,
                )
            }
            DropdownMenu(
                expanded = menuExpanded,
                onDismissRequest = { menuExpanded = false },
            ) {
                if (isConnected) {
                    DropdownMenuItem(
                        text = { Text(if (keyboardBarVisible) "隐藏键盘" else "打开键盘") },
                        onClick = {
                            menuExpanded = false
                            onToggleKeyboard()
                        },
                    )
                    DropdownMenuItem(
                        text = { Text("同步剪贴板") },
                        onClick = {
                            menuExpanded = false
                            onPushClipboard()
                        },
                    )
                    DropdownMenuItem(
                        text = { Text("刷新画面") },
                        onClick = {
                            menuExpanded = false
                            onRequestIdr()
                        },
                    )
                }
                DropdownMenuItem(
                    text = { Text("旋转屏幕") },
                    onClick = {
                        menuExpanded = false
                        onToggleOrientation()
                    },
                )
                DropdownMenuItem(
                    text = { Text("断开连接", color = Color(0xFFEF4444)) },
                    onClick = {
                        menuExpanded = false
                        onDisconnect()
                    },
                )
            }
        }
        AnimatedVisibility(
            visible = !bannerText.isNullOrEmpty(),
            enter = fadeIn(tween(120)),
            exit = fadeOut(tween(140)),
            modifier = Modifier
                .align(Alignment.BottomCenter)
                .padding(bottom = safeInsets.bottom + 10.dp),
        ) {
            Surface(
                shape = ContinuousCapsule,
                color = Color(0xCC0C1018),
            ) {
                Text(
                    text = bannerText.orEmpty(),
                    color = Color.White,
                    fontSize = 11.sp,
                    fontWeight = FontWeight.Medium,
                    modifier = Modifier.padding(horizontal = 12.dp, vertical = 5.dp),
                )
            }
        }
    }
}
