package com.remotedesktop.client.ui

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInHorizontally
import androidx.compose.animation.slideOutHorizontally
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.kyant.capsule.ContinuousCapsule
import com.remotedesktop.client.input.InputMode
import com.remotedesktop.client.input.TouchSettings
import com.remotedesktop.client.ui.liquid.RemoteLiquidGlassSurface
import kotlin.math.roundToInt
import kotlinx.coroutines.flow.StateFlow
import uniffi.core_client_ffi.FfiDisplayConfig
import uniffi.core_client_ffi.FfiOnlineHost
import uniffi.core_client_ffi.FfiQualityConfig
import uniffi.core_client_ffi.FfiSessionState
import uniffi.core_client_ffi.FfiSessionStats
import uniffi.core_client_ffi.FfiTransportMode

/**
 * Combined UU Remote (`网易 UU 远程`) & Wujie (`无界趣连`) Landscape Control System:
 *
 * - **Right Black-Bar Sidebar**: 5 vertical controls (`操作 / 键盘 / 桌面 / 窗口 / 信号格`)
 *   sitting inside the right black pillarbox bar.
 * - **Right Slide-Over Glass Drawer**: Slides from the right edge (`UuRightControlDrawer`).
 * - **Bottom Transient Toast**: Brief 1.2s toast at bottom center (lifts automatically above lock overlay).
 */
@Composable
fun FloatingOrbAndControls(
    sessionState: FfiSessionState,
    stats: FfiSessionStats,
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
    onSendMouseWheel: (Short, Short) -> Unit = { _, _ -> },
    onPrepareScrollTarget: () -> Unit = {},
    onRightDrawerExpandedChange: (Boolean) -> Unit = {},
    keyboardDockedTop: Boolean = false,
    onToggleKeyboardDock: () -> Unit = {},
    sidebarVerticalBias: Float = 0.5f,
    onAdjustVerticalBias: (Float) -> Unit = {},
    onSetZoomScale: (Float) -> Unit = {},
    safeInsets: SafeEdgeInsets = SafeEdgeInsets(),
    displays: List<RemoteDisplayInfo> = emptyList(),
    activeMonitorIndex: Int = 0,
    onCycleMonitor: () -> Unit = {},
    onSelectMonitor: (Int) -> Unit = {},
    onlineHosts: List<FfiOnlineHost> = emptyList(),
    activeRoomId: String? = null,
    onSwitchHost: (FfiOnlineHost) -> Unit = {},
    renderedFps: Double? = null,
    drawerExpandedOverride: Boolean? = null,
    excessRttMs: Long = 0L,
    renderStalled: Boolean = false,
    videoWidth: Int = 0,
    videoHeight: Int = 0,
    stickyModifierTracker: StickyModifierTracker? = null,
    zoomEnabled: Boolean = false,
    onToggleZoomEnabled: (Boolean) -> Unit = {},
    hasSavedUnlockPassword: Boolean = false,
    onOpenUnlockPasswordDialog: () -> Unit = {},
    isHostLocked: Boolean = false,
    p2pEnabled: Boolean = true,
    onSelectNetworkMode: (Boolean) -> Unit = {},
    rightBlackBarDp: Dp = 0.dp,
    hevcSupported: Boolean = false,
    liveStatsFlow: StateFlow<FfiSessionStats>? = null,
    liveRenderedFpsFlow: StateFlow<Double?>? = null,
    liveExcessRttMsFlow: StateFlow<Long>? = null,
    liveRenderStalledFlow: StateFlow<Boolean>? = null,
    modifier: Modifier = Modifier,
) {
    val haptic = LocalHapticFeedback.current
    val density = LocalDensity.current
    var internalDrawerExpanded by remember { mutableStateOf(false) }
    val drawerExpanded = drawerExpandedOverride ?: internalDrawerExpanded
    fun setDrawerExpanded(next: Boolean) {
        if (drawerExpandedOverride == null) {
            internalDrawerExpanded = next
        }
        onRightDrawerExpandedChange(next)
    }
    var rightBarScrolling by remember { mutableStateOf(false) }
    var scrollThumbFingerYPx by remember { mutableFloatStateOf(0f) }
    var scrollTrackHeightPx by remember { mutableFloatStateOf(0f) }
    val pressTracker = remember(keySender) { ShortcutPressTracker(keySender) }

    LaunchedEffect(drawerExpanded) {
        if (drawerExpandedOverride == null) {
            onRightDrawerExpandedChange(drawerExpanded)
        }
        if (drawerExpanded) {
            rightBarScrolling = false
        }
    }

    LaunchedEffect(sidebarVisible) {
        if (!sidebarVisible) {
            rightBarScrolling = false
        }
    }

    val winDShortcut = remember {
        ShortcutKey("win_d", "桌面", scancode = 0x0020u, vk = 0x44u, modifiers = ShortcutCatalog.MOD_WIN)
    }
    val winTabShortcut = remember {
        ShortcutKey("win_tab", "窗口", scancode = 0x000Fu, vk = 0x09u, modifiers = ShortcutCatalog.MOD_WIN)
    }

    fun fireOneShotShortcut(shortcut: ShortcutKey) {
        haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
        pressTracker.onPress(shortcut)
        pressTracker.onRelease(shortcut)
    }

    DisposableEffect(drawerExpanded, keySender) {
        onDispose {
            pressTracker.releaseAll()
        }
    }

    val rightReservedEndDp = computeRightOverlayReservedEndDp(
        sidebarVisible = sidebarVisible,
        safeEndDp = safeInsets.end,
        rightBlackBarDp = rightBlackBarDp,
    )

    BoxWithConstraints(modifier = modifier.fillMaxSize()) {
        val drawerWidthDp = computeDrawerWidthDp(
            containerWidthDp = maxWidth,
            rightReservedDp = rightReservedEndDp + 4.dp,
            safeStartDp = safeInsets.start,
        )

        // Smooth scrim behind the right slide-over drawer so tapping the desktop closes the drawer
        AnimatedVisibility(
            visible = drawerExpanded,
            enter = fadeIn(tween(160)),
            exit = fadeOut(tween(130)),
        ) {
            Box(
                modifier = Modifier
                    .fillMaxSize()
                    .background(Color.Black.copy(alpha = 0.30f))
                    .clickable(
                        indication = null,
                        interactionSource = remember { MutableInteractionSource() },
                    ) {
                        pressTracker.releaseAll()
                        setDrawerExpanded(false)
                    },
            )
        }

        // Transient bottom Liquid Glass toast (elevated cleanly above BottomCenter unlock capsule when locked)
        AnimatedVisibility(
            visible = !bannerText.isNullOrEmpty() && !drawerExpanded,
            enter = fadeIn(),
            exit = fadeOut(),
            modifier = Modifier
                .align(Alignment.BottomCenter)
                .padding(
                    start = safeInsets.start + 12.dp,
                    end = rightReservedEndDp + 12.dp,
                    bottom = safeInsets.bottom + if (isHostLocked) 82.dp else 18.dp,
                ),
        ) {
            RemoteLiquidGlassSurface(
                shape = ContinuousCapsule,
                alphaScale = 0.90f,
            ) {
                Text(
                    text = bannerText.orEmpty(),
                    color = Color.White,
                    fontSize = 11.5.sp,
                    fontWeight = FontWeight.Medium,
                    modifier = Modifier.padding(horizontal = 14.dp, vertical = 6.dp),
                )
            }
        }

        // Right Slide-Over Liquid Glass Control Drawer (adjacent to the Right Sidebar)
        AnimatedVisibility(
            visible = drawerExpanded,
            enter = slideInHorizontally(initialOffsetX = { it }) + fadeIn(),
            exit = slideOutHorizontally(targetOffsetX = { it }) + fadeOut(),
            modifier = Modifier
                .align(Alignment.CenterEnd)
                .padding(end = rightReservedEndDp + 4.dp)
                .fillMaxHeight(),
        ) {
            UuRightControlDrawer(
                sessionState = sessionState,
                stats = stats,
                renderedFps = renderedFps,
                drawerWidthDp = drawerWidthDp,
                safeInsets = safeInsets,
                sidebarVisible = true,
                displays = displays,
                activeMonitorIndex = activeMonitorIndex,
                onSelectMonitor = onSelectMonitor,
                onlineHosts = onlineHosts,
                activeRoomId = activeRoomId,
                onSwitchHost = { host ->
                    setDrawerExpanded(false)
                    onSwitchHost(host)
                },
                inputMode = inputMode,
                touchSettings = touchSettings,
                zoomScale = zoomScale,
                zoomEnabled = zoomEnabled,
                onToggleZoomEnabled = onToggleZoomEnabled,
                hasSavedUnlockPassword = hasSavedUnlockPassword,
                onOpenUnlockPasswordDialog = onOpenUnlockPasswordDialog,
                transportMode = transportMode,
                showConnectionHud = showConnectionHud,
                onToggleShowConnectionHud = onToggleShowConnectionHud,
                remoteAudioEnabled = remoteAudioEnabled,
                onToggleRemoteAudio = onToggleRemoteAudio,
                showVirtualMouseWheel = showVirtualMouseWheel,
                onToggleVirtualMouseWheel = onToggleVirtualMouseWheel,
                showLeftMouseButtons = showLeftMouseButtons,
                onToggleLeftMouseButtons = onToggleLeftMouseButtons,
                panelUiState = panelUiState,
                onPanelUiStateChange = onPanelUiStateChange,
                pressTracker = pressTracker,
                onToggleInputMode = onToggleInputMode,
                onUpdateTouchSettings = onUpdateTouchSettings,
                onPreviewTouchSettings = onPreviewTouchSettings,
                onToggleOrientation = {
                    setDrawerExpanded(false)
                    onToggleOrientation()
                },
                maxDisplayRefreshHz = maxDisplayRefreshHz,
                activeVideoFps = activeVideoFps,
                onTargetFpsChanged = onTargetFpsChanged,
                onSendQualityConfig = onSendQualityConfig,
                onSendDisplayConfig = onSendDisplayConfig,
                onSetTransportMode = onSetTransportMode,
                p2pEnabled = p2pEnabled,
                onSelectNetworkMode = onSelectNetworkMode,
                onRequestIdr = onRequestIdr,
                onResetZoom = onResetZoom,
                onDisconnect = {
                    setDrawerExpanded(false)
                    pressTracker.releaseAll()
                    onDisconnect()
                },
                onClose = {
                    pressTracker.releaseAll()
                    setDrawerExpanded(false)
                },
                videoWidth = videoWidth,
                videoHeight = videoHeight,
                isHostLocked = isHostLocked,
                hevcSupported = hevcSupported,
                liveStatsFlow = liveStatsFlow,
                liveRenderedFpsFlow = liveRenderedFpsFlow,
            )
        }

        // Permanent Widened Liquid Glass Right Dock
        RightRemoteSidebar(
            sessionState = sessionState,
            stats = stats,
            safeInsets = safeInsets,
            excessRttMs = excessRttMs,
            renderStalled = renderStalled,
            touchSettings = touchSettings,
            drawerExpanded = drawerExpanded,
            keyboardBarVisible = keyboardBarVisible,
            showConnectionHud = showConnectionHud,
            onSendMouseWheel = onSendMouseWheel,
            onPrepareScrollTarget = onPrepareScrollTarget,
            onScrollStripStateChanged = { scrolling, fingerY, trackH ->
                if (rightBarScrolling != scrolling) {
                    rightBarScrolling = scrolling
                }
                if (scrolling) {
                    scrollThumbFingerYPx = fingerY
                    scrollTrackHeightPx = trackH
                }
            },
            onToggleDrawer = {
                if (drawerExpanded) {
                    pressTracker.releaseAll()
                    setDrawerExpanded(false)
                } else {
                    if (keyboardBarVisible) {
                        onToggleKeyboardBar()
                    }
                    setDrawerExpanded(true)
                }
            },
            onToggleKeyboard = {
                if (drawerExpanded) {
                    pressTracker.releaseAll()
                    setDrawerExpanded(false)
                }
                onToggleKeyboardBar()
            },
            onShowDesktop = { fireOneShotShortcut(winDShortcut) },
            onShowAllWindows = { fireOneShotShortcut(winTabShortcut) },
            onToggleTelemetry = { onToggleShowConnectionHud(!showConnectionHud) },
            rightBlackBarDp = rightBlackBarDp,
            liveStatsFlow = liveStatsFlow,
            liveExcessRttMsFlow = liveExcessRttMsFlow,
            liveRenderStalledFlow = liveRenderStalledFlow,
            modifier = Modifier.align(Alignment.CenterEnd),
        )

        // Transient white capsule scrollbar thumb & top-center `滚动` pill (aligned with RightRemoteSidebar track)
        AnimatedVisibility(
            visible = rightBarScrolling && !drawerExpanded,
            enter = fadeIn(tween(100)),
            exit = fadeOut(tween(150)),
            modifier = Modifier.fillMaxSize(),
        ) {
            Box(modifier = Modifier.fillMaxSize()) {
                val thumbHeightDp = 64.dp
                val thumbHeightPx = with(density) { thumbHeightDp.toPx() }
                val thumbPadPx = with(density) { 18.dp.toPx() }
                Box(
                    modifier = Modifier
                        .align(Alignment.TopEnd)
                        .padding(end = rightReservedEndDp - 2.dp)
                        .offset {
                            val topPx = RightBarScrollHelper.computeThumbTopPx(
                                fingerYPx = scrollThumbFingerYPx,
                                trackHeightPx = scrollTrackHeightPx,
                                thumbHeightPx = thumbHeightPx,
                                verticalPaddingPx = thumbPadPx,
                            )
                            IntOffset(0, topPx.roundToInt())
                        }
                        .size(width = 6.dp, height = thumbHeightDp)
                        .clip(ContinuousCapsule)
                        .background(Color.White.copy(alpha = 0.94f))
                        .border(0.5.dp, Color(0x55000000), ContinuousCapsule)
                        .semantics { contentDescription = "RightBarScrollThumb" },
                )

                Surface(
                    shape = ContinuousCapsule,
                    color = Color(0xB02B303A),
                    modifier = Modifier
                        .align(Alignment.TopCenter)
                        .padding(top = safeInsets.top + 8.dp)
                        .border(0.6.dp, Color.White.copy(alpha = 0.22f), ContinuousCapsule)
                        .semantics { contentDescription = "TransientScrollPill" },
                ) {
                    Text(
                        text = "滚动",
                        color = Color.White,
                        fontSize = 11.5.sp,
                        fontWeight = FontWeight.Medium,
                        modifier = Modifier.padding(horizontal = 12.dp, vertical = 4.dp),
                    )
                }
            }
        }
    }
}
