package com.remotedesktop.client.ui

import androidx.compose.animation.AnimatedContent
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInHorizontally
import androidx.compose.animation.slideOutHorizontally
import androidx.compose.animation.togetherWith
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.ScrollState
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.defaultMinSize
import androidx.compose.foundation.layout.displayCutoutPadding
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Bolt
import androidx.compose.material.icons.filled.ChevronLeft
import androidx.compose.material.icons.filled.ChevronRight
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.ContentPaste
import androidx.compose.material.icons.filled.DesktopWindows
import androidx.compose.material.icons.filled.GridView
import androidx.compose.material.icons.filled.Keyboard
import androidx.compose.material.icons.filled.KeyboardArrowDown
import androidx.compose.material.icons.filled.KeyboardArrowUp
import androidx.compose.material.icons.filled.Monitor
import androidx.compose.material.icons.filled.Mouse
import androidx.compose.material.icons.filled.PowerSettingsNew
import androidx.compose.material.icons.filled.Refresh
import androidx.compose.material.icons.filled.ScreenRotation
import androidx.compose.material.icons.filled.Settings
import androidx.compose.material.icons.filled.Speed
import androidx.compose.material.icons.filled.TouchApp
import androidx.compose.material.icons.filled.Tune
import androidx.compose.material.icons.filled.VerticalAlignBottom
import androidx.compose.material.icons.filled.VerticalAlignTop
import androidx.compose.material.icons.filled.VisibilityOff
import androidx.compose.material.icons.filled.ZoomIn
import androidx.compose.material.icons.filled.ZoomOutMap
import androidx.compose.material3.FilterChip
import androidx.compose.material3.FilterChipDefaults
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.Slider
import androidx.compose.material3.SliderDefaults
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.SwitchDefaults
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.runtime.withFrameNanos
import androidx.compose.ui.Alignment
import androidx.compose.ui.BiasAlignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.CornerRadius
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Shadow
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.pointer.PointerEventPass
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import kotlin.math.abs
import kotlin.math.roundToInt
import kotlin.math.roundToLong
import com.remotedesktop.client.input.InputMode
import com.remotedesktop.client.input.TouchSettings
import com.remotedesktop.client.input.WheelScrollIntegrator
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import uniffi.core_client_ffi.FfiDisplayConfig
import uniffi.core_client_ffi.FfiOnlineHost
import uniffi.core_client_ffi.FfiQualityConfig
import uniffi.core_client_ffi.FfiSessionState
import uniffi.core_client_ffi.FfiSessionStats
import uniffi.core_client_ffi.FfiTransportKind
import uniffi.core_client_ffi.FfiTransportMode
import uniffi.core_client_ffi.FfiVideoCodec

val RIGHT_SIDEBAR_WIDTH_DP = 54.dp
val COLLAPSED_SIDEBAR_HANDLE_TOUCH_WIDTH_DP = 30.dp
val COLLAPSED_SIDEBAR_RESERVED_END_DP = 36.dp

/**
 * Right-edge horizontal clearance reserved for overlays (such as the collapsed Virtual Mouse orb)
 * so collapsing the sidebar never places the `VirtualMouseToggle` underneath the `FloatingOrb` handle.
 */
internal fun computeRightOverlayReservedEndDp(
    sidebarVisible: Boolean,
    safeEndDp: Dp,
): Dp = if (sidebarVisible) {
    RIGHT_SIDEBAR_WIDTH_DP + safeEndDp
} else {
    COLLAPSED_SIDEBAR_RESERVED_END_DP + safeEndDp
}

/** Pure JVM-testable helper for vertical right black-bar scrollbar thumb & wheel deltas. */
internal object RightBarScrollHelper {
    const val SCROLL_SLOP_DP = 12f
    const val DEFAULT_STEP_PX = 14f
    const val DEFAULT_NOTCH_DELTA = 90
    const val MAX_WHEEL_DELTA = 600

    /** Returns `true` when vertical displacement crosses [slopPx], cancelling sidebar tap for scroll. */
    fun shouldEnterScrollMode(dyFromDownPx: Float, slopPx: Float): Boolean {
        if (!dyFromDownPx.isFinite() || !slopPx.isFinite()) return false
        return abs(dyFromDownPx) >= slopPx.coerceAtLeast(1f)
    }

    /**
     * Converts vertical finger delta [dyPx] into Windows mouse wheel delta scaled by [scrollSpeed]
     * and signed by [naturalScroll]. Returns `(wheelDyToEmit, remainingAccumPx)`.
     */
    fun accumulateWheelDelta(
        prevAccumPx: Float,
        dyPx: Float,
        stepPx: Float = DEFAULT_STEP_PX,
        naturalScroll: Boolean = true,
        scrollSpeed: Float = 1.0f,
        notchDelta: Int = DEFAULT_NOTCH_DELTA,
    ): Pair<Short, Float> = WheelScrollIntegrator.accumulate(
        prevAccumPx = prevAccumPx,
        dyPx = dyPx,
        stepPx = stepPx,
        naturalScroll = naturalScroll,
        scrollSpeed = scrollSpeed,
        notchDelta = notchDelta,
    )

    /** Computes top Y pixel offset for the centered white capsule scrollbar thumb clamped inside the track. */
    fun computeThumbTopPx(
        fingerYPx: Float,
        trackHeightPx: Float,
        thumbHeightPx: Float,
        verticalPaddingPx: Float,
    ): Float {
        if (!trackHeightPx.isFinite() || trackHeightPx <= 0f) return 0f
        val safePad = if (verticalPaddingPx.isFinite()) verticalPaddingPx.coerceAtLeast(0f) else 0f
        val safeThumb = if (thumbHeightPx.isFinite()) thumbHeightPx.coerceAtLeast(0f) else 0f
        val minY = safePad
        val maxY = (trackHeightPx - safeThumb - safePad).coerceAtLeast(minY)
        val safeFinger = if (fingerYPx.isFinite()) fingerYPx else trackHeightPx * 0.5f
        return (safeFinger - safeThumb * 0.5f).coerceIn(minY, maxY)
    }
}

private fun resolveActiveTransport(
    sessionState: FfiSessionState,
    stats: FfiSessionStats,
): FfiTransportKind? =
    stats.activeTransport ?: (sessionState as? FfiSessionState.Connected)?.transport

internal fun resolveDisplayRttMs(stats: FfiSessionStats): Long {
    val ewma = stats.ewmaRttMs
    return if (ewma.isFinite() && ewma > 0.0) {
        ewma.roundToLong()
    } else {
        stats.lastRttMs.toLong()
    }
}

private fun isLanDirectTransport(kind: FfiTransportKind?): Boolean =
    kind == FfiTransportKind.WSS_LAN_DIRECT ||
        kind == FfiTransportKind.QUIC_LAN_DIRECT ||
        kind == FfiTransportKind.TCP_LAN_DIRECT

private fun formatTransportLabel(kind: FfiTransportKind?): String = when (kind) {
    FfiTransportKind.TCP_RELAY -> "极速 TCP"
    FfiTransportKind.WSS -> "中继 WSS"
    FfiTransportKind.QUIC -> "中继 QUIC"
    FfiTransportKind.TCP_LAN_DIRECT -> "P2P TCP"
    FfiTransportKind.WSS_LAN_DIRECT,
    FfiTransportKind.QUIC_LAN_DIRECT -> "P2P 直连"
    FfiTransportKind.MOCK -> "MOCK"
    null -> "--"
}

private fun formatShortTransportLabel(kind: FfiTransportKind?): String = when (kind) {
    FfiTransportKind.TCP_RELAY -> "极速 TCP"
    FfiTransportKind.WSS -> "WSS"
    FfiTransportKind.QUIC -> "QUIC"
    FfiTransportKind.TCP_LAN_DIRECT -> "P2P TCP"
    FfiTransportKind.WSS_LAN_DIRECT,
    FfiTransportKind.QUIC_LAN_DIRECT -> "P2P QUIC"
    FfiTransportKind.MOCK -> "MOCK"
    null -> "--"
}

private fun formatDurationHms(seconds: Long): String {
    val s = seconds.coerceAtLeast(0L)
    val h = s / 3600L
    val m = (s % 3600L) / 60L
    val sec = s % 60L
    return "%02d:%02d:%02d".format(h, m, sec)
}

private fun formatBytesMb(bytes: ULong): String {
    val mb = bytes.toDouble() / (1024.0 * 1024.0)
    return if (mb >= 100.0) "${"%.0f".format(mb)} MB" else "${"%.2f".format(mb)} MB"
}

private fun formatBitrate(kbps: UInt): String =
    if (kbps >= 1000u) "${"%.1f".format(kbps.toFloat() / 1000f)} Mbps" else "$kbps Kbps"

/**
 * Centered transient connection chip shown ONLY while connecting/reconnecting (vanishes completely
 * once `Connected` so the remote desktop canvas stays 100% clean).
 */
@Composable
fun ConnectingStatusChip(
    sessionState: FfiSessionState,
    modifier: Modifier = Modifier,
) {
    val label = when (sessionState) {
        is FfiSessionState.Connecting -> "正在连接主机..."
        is FfiSessionState.WaitingForPeer -> "等待主机上线..."
        is FfiSessionState.Authenticating -> "端到端密钥验证中..."
        is FfiSessionState.Pairing -> "正在安全配对..."
        is FfiSessionState.Reconnecting -> "网络波动，正在重连 (${sessionState.attempt})..."
        is FfiSessionState.AuthRejected -> "连接认证被拒绝"
        is FfiSessionState.Replaced -> "会话已在其他设备接管"
        is FfiSessionState.Failed -> "连接中断"
        is FfiSessionState.Disconnected -> "已断开连接"
        is FfiSessionState.Connected -> "等待首帧..."
    }
    Surface(
        modifier = modifier.border(0.75.dp, Color.White.copy(alpha = 0.20f), CircleShape),
        shape = CircleShape,
        color = Color(0xCC0C1018),
        tonalElevation = 6.dp,
    ) {
        Row(
            modifier = Modifier.padding(horizontal = 14.dp, vertical = 8.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Box(
                modifier = Modifier
                    .size(8.dp)
                    .clip(CircleShape)
                    .background(Color(0xFFFFC107)),
            )
            Text(
                text = label,
                color = Color.White,
                fontSize = 12.sp,
                fontWeight = FontWeight.Medium,
            )
        }
    }
}

/**
 * UU Remote (`网易 UU 远程`) style Left Black-Bar Vertical Monospace Telemetry Readout:
 * tucked cleanly inside the left pillarbox margin, 100% touch-transparent (never intercepts
 * touches and never covers the top center of the Windows desktop).
 */
@Composable
fun LeftTelemetryOverlay(
    sessionState: FfiSessionState,
    stats: FfiSessionStats,
    videoHeight: Int,
    renderedFps: Double? = null,
    excessRttMs: Long = 0L,
    renderStalled: Boolean = false,
    modifier: Modifier = Modifier,
) {
    val activeTransport = resolveActiveTransport(sessionState, stats)
    val lanDirect = isLanDirectTransport(activeTransport)
    var elapsedSec by remember { mutableLongStateOf(0L) }

    LaunchedEffect(sessionState is FfiSessionState.Connected) {
        if (sessionState is FfiSessionState.Connected) {
            while (true) {
                delay(1000L)
                elapsedSec += 1L
            }
        } else {
            elapsedSec = 0L
        }
    }

    val rttMs = resolveDisplayRttMs(stats)
    val rttColor = when {
        renderStalled || excessRttMs >= 150L || rttMs >= 500L -> Color(0xFFF87171)
        rttMs == 0L -> Color(0xFFE2E8F0)
        lanDirect || rttMs <= 80L || excessRttMs < 60L -> Color(0xFF4ADE80)
        else -> Color(0xFFFBBF24)
    }
    val displayFps = renderedFps ?: stats.rxFps

    val monoStyle = TextStyle(
        fontFamily = FontFamily.Monospace,
        fontSize = 10.5.sp,
        lineHeight = 15.sp,
        color = Color(0xD8E2E8F0),
        shadow = Shadow(color = Color.Black, offset = Offset(1f, 1f), blurRadius = 3f),
    )

    Column(
        modifier = modifier,
        verticalArrangement = Arrangement.spacedBy(1.dp),
    ) {
        Text(text = formatDurationHms(elapsedSec), style = monoStyle)
        Text(
            text = formatShortTransportLabel(activeTransport),
            style = monoStyle.copy(
                color = if (lanDirect) Color(0xFF4ADE80) else Color(0xD8E2E8F0),
                fontWeight = if (lanDirect) FontWeight.SemiBold else FontWeight.Normal,
            ),
        )
        Text(text = "${"%.0f".format(displayFps)} fps", style = monoStyle)
        Text(text = formatBitrate(stats.rxBitrateKbps), style = monoStyle)
        Text(text = "${rttMs}ms", style = monoStyle.copy(color = rttColor))
        Text(text = "${videoHeight}P", style = monoStyle)
    }
}

@Composable
fun TelemetryHud(
    sessionState: FfiSessionState,
    stats: FfiSessionStats,
    inputMode: InputMode,
    zoomScale: Float,
    onResetZoom: () -> Unit,
    modifier: Modifier = Modifier,
) {
    LeftTelemetryOverlay(
        sessionState = sessionState,
        stats = stats,
        videoHeight = 1080,
        modifier = modifier,
    )
}

@Composable
fun ZoomResetChip(
    zoomScale: Float,
    onResetZoom: () -> Unit,
    modifier: Modifier = Modifier,
) {
    Surface(
        shape = CircleShape,
        color = Color(0xDD0A84FF),
        modifier = modifier
            .border(0.75.dp, Color.White.copy(alpha = 0.28f), CircleShape)
            .clickable(onClick = onResetZoom),
    ) {
        Text(
            text = "${"%.1f".format(zoomScale)}x 还原",
            color = Color.White,
            fontSize = 10.sp,
            fontWeight = FontWeight.SemiBold,
            modifier = Modifier.padding(horizontal = 9.dp, vertical = 5.dp),
        )
    }
}

data class ControlPanelUiState(
    val privacyScreen: Boolean = false,
    val virtualDisplay: Boolean = false,
    val selectedWidth: Int = 0,
    val selectedHeight: Int = 0,
    val selectedFps: Int = 60,
    val selectedMaxBitrate: UInt = 8000u,
    val selectedCodec: FfiVideoCodec = FfiVideoCodec.H264,
    val directCommitEnabled: Boolean = true,
)

internal fun buildDisplayConfig(state: ControlPanelUiState): FfiDisplayConfig = FfiDisplayConfig(
    targetWidth = state.selectedWidth.coerceAtLeast(0).toUShort(),
    targetHeight = state.selectedHeight.coerceAtLeast(0).toUShort(),
    fps = state.selectedFps.coerceIn(1, 240).toUByte(),
    privacyScreen = state.privacyScreen,
    virtualDisplay = state.virtualDisplay,
)

internal fun formatDrawerResolutionSummary(
    panelUiState: ControlPanelUiState,
    streamWidth: Int,
    streamHeight: Int,
): String = when {
    panelUiState.selectedWidth > 0 && panelUiState.selectedHeight > 0 ->
        "${panelUiState.selectedWidth}×${panelUiState.selectedHeight}"
    streamWidth > 0 && streamHeight > 0 ->
        "跟随 (${streamWidth}×${streamHeight})"
    else -> "跟随"
}

/**
 * Combined UU Remote (`网易 UU 远程`) & Wujie (`无界趣连`) Landscape Control System:
 *
 * - **Right Black-Bar Sidebar**: 5 clean vertical controls (`操作 / 键盘 / 桌面 / 窗口 / 信号格`)
 *   sitting inside the right black pillarbox bar (collapsible via edge handle when needed).
 * - **Right Slide-Over Glass Drawer**: Slides cleanly from the right edge (`退出远控 / 旋转屏幕 /
 *   刷新画面 / 剪贴板 / 网络统计 / 防窥黑屏`, 2-tab `[屏幕触控 | 鼠标指针]` switcher, virtual
 *   mouse wheel toggle, sensitivity/scroll sliders, quality/display/transport & shortcuts).
 * - **Bottom Transient Toast**: Brief 1.2s toast at bottom center (NEVER blocking screen top!).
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
    showConnectionHud: Boolean,
    onToggleShowConnectionHud: (Boolean) -> Unit,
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

    val rightReservedEndDp = if (sidebarVisible) RIGHT_SIDEBAR_WIDTH_DP + safeInsets.end else 0.dp

    BoxWithConstraints(modifier = modifier.fillMaxSize()) {
        val drawerWidthDp = computeDrawerWidthDp(
            containerWidthDp = maxWidth,
            rightReservedDp = rightReservedEndDp,
            safeStartDp = safeInsets.start,
        )

        // Scrim behind the right slide-over drawer so tapping the desktop closes the drawer
        if (drawerExpanded) {
            Box(
                modifier = Modifier
                    .fillMaxSize()
                    .background(Color.Black.copy(alpha = 0.30f))
                    .clickable(
                        indication = null,
                        interactionSource = remember { androidx.compose.foundation.interaction.MutableInteractionSource() },
                    ) {
                        pressTracker.releaseAll()
                        setDrawerExpanded(false)
                    },
            )
        }

        // Transient bottom toast (NEVER at TopCenter so Windows titlebars/tabs are never blocked!)
        AnimatedVisibility(
            visible = !bannerText.isNullOrEmpty() && !drawerExpanded,
            enter = fadeIn(),
            exit = fadeOut(),
            modifier = Modifier
                .align(Alignment.BottomCenter)
                .padding(
                    start = safeInsets.start + 12.dp,
                    end = rightReservedEndDp + 12.dp,
                    bottom = safeInsets.bottom + if (keyboardBarVisible && !keyboardDockedTop) 98.dp else 18.dp,
                ),
        ) {
            Surface(
                shape = CircleShape,
                color = Color(0xCC0F172A),
                modifier = Modifier.border(0.75.dp, Color.White.copy(alpha = 0.22f), CircleShape),
            ) {
                Text(
                    text = bannerText.orEmpty(),
                    color = Color.White,
                    fontSize = 11.5.sp,
                    fontWeight = FontWeight.Medium,
                    modifier = Modifier.padding(horizontal = 13.dp, vertical = 5.dp),
                )
            }
        }

        // Floating Quick Keyboard + Sticky Modifiers Bar (mutually exclusive with right drawer)
        if (keyboardBarVisible && !drawerExpanded) {
            FloatingKeyboardBar(
                keySender = keySender,
                directCommitEnabled = panelUiState.directCommitEnabled,
                dockedTop = keyboardDockedTop,
                safeInsets = safeInsets,
                sidebarReservedEndDp = rightReservedEndDp,
                onToggleDockPosition = onToggleKeyboardDock,
                onClose = onToggleKeyboardBar,
                stickyModifierTracker = stickyModifierTracker,
                modifier = Modifier
                    .align(if (keyboardDockedTop) Alignment.TopCenter else Alignment.BottomCenter)
                    .padding(end = rightReservedEndDp),
            )
        }

        // Right Slide-Over Control Drawer (adjacent to the Right Sidebar, bounded <= 304.dp with >= 44.dp scrim)
        AnimatedVisibility(
            visible = drawerExpanded,
            enter = slideInHorizontally(initialOffsetX = { it }) + fadeIn(),
            exit = slideOutHorizontally(targetOffsetX = { it }) + fadeOut(),
            modifier = Modifier
                .align(Alignment.CenterEnd)
                .padding(end = rightReservedEndDp)
                .fillMaxHeight(),
        ) {
            UuRightControlDrawer(
                sessionState = sessionState,
                stats = stats,
                renderedFps = renderedFps,
                drawerWidthDp = drawerWidthDp,
                safeInsets = safeInsets,
                sidebarVisible = sidebarVisible,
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
                transportMode = transportMode,
                showConnectionHud = showConnectionHud,
                onToggleShowConnectionHud = onToggleShowConnectionHud,
                showVirtualMouseWheel = showVirtualMouseWheel,
                onToggleVirtualMouseWheel = onToggleVirtualMouseWheel,
                showLeftMouseButtons = showLeftMouseButtons,
                onToggleLeftMouseButtons = onToggleLeftMouseButtons,
                panelUiState = panelUiState,
                onPanelUiStateChange = onPanelUiStateChange,
                pressTracker = pressTracker,
                onToggleInputMode = onToggleInputMode,
                onUpdateTouchSettings = onUpdateTouchSettings,
                onToggleOrientation = {
                    setDrawerExpanded(false)
                    onToggleOrientation()
                },
                onSetZoomScale = onSetZoomScale,
                onResetZoom = onResetZoom,
                onSendQualityConfig = onSendQualityConfig,
                onSendDisplayConfig = onSendDisplayConfig,
                onSetTransportMode = onSetTransportMode,
                onPushClipboard = onPushClipboard,
                onRequestIdr = onRequestIdr,
                onToggleSidebarVisible = {
                    setDrawerExpanded(false)
                    onToggleSidebarVisible()
                },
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
            )
        }

        // Right Black-Bar Sidebar (background extends across right cutout; content always 54.dp wide)
        if (sidebarVisible) {
            RightRemoteSidebar(
                sessionState = sessionState,
                stats = stats,
                safeInsets = safeInsets,
                displays = displays,
                activeMonitorIndex = activeMonitorIndex,
                onCycleMonitor = onCycleMonitor,
                excessRttMs = excessRttMs,
                renderStalled = renderStalled,
                touchSettings = touchSettings,
                drawerExpanded = drawerExpanded,
                keyboardBarVisible = keyboardBarVisible,
                showConnectionHud = showConnectionHud,
                onSendMouseWheel = onSendMouseWheel,
                onScrollStripStateChanged = { scrolling, fingerY, trackH ->
                    rightBarScrolling = scrolling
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
                onCollapseSidebar = {
                    setDrawerExpanded(false)
                    onToggleSidebarVisible()
                },
                modifier = Modifier.align(Alignment.CenterEnd),
            )
        } else {
            // Minimal edge handle when user collapses the right sidebar: tight width keeps adjacent
            // VirtualMouseToggle (reserved clear of COLLAPSED_SIDEBAR_RESERVED_END_DP) 100% unobstructed.
            val edgeVerticalBias = (sidebarVerticalBias.coerceIn(0f, 1f) * 2f - 1f)
            Box(
                modifier = Modifier
                    .align(BiasAlignment(horizontalBias = 1f, verticalBias = edgeVerticalBias))
                    .padding(
                        top = safeInsets.top,
                        bottom = safeInsets.bottom,
                        end = safeInsets.end,
                    )
                    .size(width = COLLAPSED_SIDEBAR_HANDLE_TOUCH_WIDTH_DP, height = 56.dp)
                    .semantics { contentDescription = "FloatingOrb" }
                    .clickable { onToggleSidebarVisible() },
                contentAlignment = Alignment.CenterEnd,
            ) {
                Box(
                    modifier = Modifier
                        .width(22.dp)
                        .height(54.dp)
                        .clip(RoundedCornerShape(topStart = 12.dp, bottomStart = 12.dp))
                        .background(Color(0x99111827))
                        .border(
                            0.75.dp,
                            Color.White.copy(alpha = 0.22f),
                            RoundedCornerShape(topStart = 12.dp, bottomStart = 12.dp),
                        ),
                    contentAlignment = Alignment.Center,
                ) {
                    Icon(
                        imageVector = Icons.Default.ChevronLeft,
                        contentDescription = "展开侧边栏",
                        tint = Color.White.copy(alpha = 0.85f),
                        modifier = Modifier.size(16.dp),
                    )
                }
            }
        }

        // Transient white capsule scrollbar thumb & top-center `滚动` pill (strictly while sliding right bar!)
        if (sidebarVisible && rightBarScrolling && !drawerExpanded) {
            val thumbHeightDp = 64.dp
            val thumbHeightPx = with(density) { thumbHeightDp.toPx() }
            val thumbPadPx = with(density) { 18.dp.toPx() }
            val thumbTopPx = RightBarScrollHelper.computeThumbTopPx(
                fingerYPx = scrollThumbFingerYPx,
                trackHeightPx = scrollTrackHeightPx,
                thumbHeightPx = thumbHeightPx,
                verticalPaddingPx = thumbPadPx,
            )
            Box(
                modifier = Modifier
                    .align(Alignment.TopEnd)
                    .padding(
                        top = safeInsets.top,
                        bottom = safeInsets.bottom,
                        end = rightReservedEndDp - 3.dp,
                    )
                    .offset { IntOffset(0, thumbTopPx.roundToInt()) }
                    .size(width = 6.dp, height = thumbHeightDp)
                    .clip(RoundedCornerShape(3.dp))
                    .background(Color.White.copy(alpha = 0.94f))
                    .border(0.5.dp, Color(0x55000000), RoundedCornerShape(3.dp))
                    .semantics { contentDescription = "RightBarScrollThumb" },
            )

            Surface(
                shape = CircleShape,
                color = Color(0xB02B303A),
                modifier = Modifier
                    .align(Alignment.TopCenter)
                    .padding(top = safeInsets.top + 8.dp)
                    .border(0.6.dp, Color.White.copy(alpha = 0.22f), CircleShape)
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

/**
 * Clean vertical Right Sidebar inspired by UU Remote & Wujie (`操作 / 键盘 / 桌面 / 窗口 / 信号格`).
 * Sits squarely inside the right black letterbox bar on wide landscape phones so 0 desktop pixels
 * are obscured.
 */
@Composable
private fun RightRemoteSidebar(
    sessionState: FfiSessionState,
    stats: FfiSessionStats,
    safeInsets: SafeEdgeInsets,
    displays: List<RemoteDisplayInfo>,
    activeMonitorIndex: Int,
    onCycleMonitor: () -> Unit,
    excessRttMs: Long = 0L,
    renderStalled: Boolean = false,
    touchSettings: TouchSettings,
    drawerExpanded: Boolean,
    keyboardBarVisible: Boolean,
    showConnectionHud: Boolean,
    onSendMouseWheel: (Short, Short) -> Unit,
    onScrollStripStateChanged: (scrolling: Boolean, fingerYPx: Float, trackHeightPx: Float) -> Unit,
    onToggleDrawer: () -> Unit,
    onToggleKeyboard: () -> Unit,
    onShowDesktop: () -> Unit,
    onShowAllWindows: () -> Unit,
    onToggleTelemetry: () -> Unit,
    onCollapseSidebar: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val density = LocalDensity.current
    val coroutineScope = rememberCoroutineScope()
    val scrollSlopPx = with(density) { RightBarScrollHelper.SCROLL_SLOP_DP.dp.toPx() }
    val scrollStepPx = WheelScrollIntegrator.stepPxForDensity(density.density)
    val densityScale = density.density
    var trackHeightPx by remember { mutableFloatStateOf(0f) }

    val latestTouchSettings by rememberUpdatedState(touchSettings)
    val latestDrawerExpanded by rememberUpdatedState(drawerExpanded)
    val latestOnSendWheel by rememberUpdatedState(onSendMouseWheel)
    val latestOnScrollState by rememberUpdatedState(onScrollStripStateChanged)
    var inertiaJob by remember { mutableStateOf<Job?>(null) }

    DisposableEffect(Unit) {
        onDispose {
            inertiaJob?.cancel()
            latestOnScrollState(false, 0f, trackHeightPx)
        }
    }

    val activeTransport = resolveActiveTransport(sessionState, stats)
    val lanDirect = isLanDirectTransport(activeTransport)
    val rttMs = resolveDisplayRttMs(stats)
    val signalColor = when {
        sessionState !is FfiSessionState.Connected -> Color(0xFFFBBF24)
        renderStalled || excessRttMs >= 150L || rttMs >= 500L -> Color(0xFFEF4444)
        lanDirect || rttMs in 1L..80L || (rttMs > 0L && excessRttMs < 60L) -> Color(0xFF34D399)
        else -> Color(0xFFFBBF24)
    }
    val signalBars = when {
        sessionState !is FfiSessionState.Connected -> 1
        renderStalled || excessRttMs >= 150L || rttMs >= 500L -> 1
        lanDirect || rttMs in 1L..80L || (rttMs > 0L && excessRttMs < 40L) -> 4
        excessRttMs < 80L -> 3
        else -> 2
    }

    Column(
        modifier = modifier
            .testTag("RightRemoteSidebar")
            .width(RIGHT_SIDEBAR_WIDTH_DP + safeInsets.end)
            .fillMaxHeight()
            .background(Color(0xDC05070B))
            .padding(
                top = safeInsets.top,
                bottom = safeInsets.bottom,
                end = safeInsets.end,
            )
            .onSizeChanged { sz -> trackHeightPx = sz.height.toFloat() }
            .pointerInput(scrollSlopPx, scrollStepPx, densityScale) {
                // Initial pass disambiguates tap (<12dp -> child clickable fires) vs vertical scroll (>=12dp -> cancels tap!)
                awaitPointerEventScope {
                    while (true) {
                        val downEv = awaitPointerEvent(PointerEventPass.Initial)
                        val down = downEv.changes.firstOrNull { it.pressed } ?: continue
                        inertiaJob?.cancel()
                        val pointerId = down.id
                        val downY = down.position.y
                        var prevY = downY
                        var prevMoveMs = down.uptimeMillis
                        var lastNonZeroMoveMs = down.uptimeMillis
                        var lastEventMs = down.uptimeMillis
                        var velYPxPerSec = 0f
                        var scrolling = false
                        var scrollAccum = 0f
                        try {
                            while (true) {
                                val ev = awaitPointerEvent(PointerEventPass.Initial)
                                val ch = ev.changes.firstOrNull { it.id == pointerId } ?: break
                                lastEventMs = ch.uptimeMillis
                                if (!ch.pressed) {
                                    if (scrolling) {
                                        ch.consume()
                                    }
                                    break
                                }
                                val curY = ch.position.y
                                val dyFromDown = curY - downY
                                if (!scrolling &&
                                    !latestDrawerExpanded &&
                                    RightBarScrollHelper.shouldEnterScrollMode(dyFromDown, scrollSlopPx)
                                ) {
                                    scrolling = true
                                    prevY = curY
                                    prevMoveMs = ch.uptimeMillis
                                    lastNonZeroMoveMs = ch.uptimeMillis
                                    latestOnScrollState(true, curY, trackHeightPx)
                                    val ts = latestTouchSettings
                                    val (wheelDy, rem) = WheelScrollIntegrator.accumulate(
                                        prevAccumPx = scrollAccum,
                                        dyPx = dyFromDown,
                                        stepPx = scrollStepPx,
                                        naturalScroll = ts.naturalScroll,
                                        scrollSpeed = ts.scrollSpeed,
                                    )
                                    scrollAccum = rem
                                    if (wheelDy.toInt() != 0) {
                                        latestOnSendWheel(0, wheelDy)
                                    }
                                    ch.consume()
                                } else if (scrolling) {
                                    val dy = curY - prevY
                                    val dtMs = (ch.uptimeMillis - prevMoveMs).coerceIn(1L, 100L)
                                    prevY = curY
                                    prevMoveMs = ch.uptimeMillis
                                    latestOnScrollState(true, curY, trackHeightPx)
                                    if (abs(dy) > 0.25f) {
                                        lastNonZeroMoveMs = ch.uptimeMillis
                                        val instVel = dy / (dtMs / 1000f)
                                        velYPxPerSec = velYPxPerSec * 0.45f + instVel * 0.55f
                                        val ts = latestTouchSettings
                                        val (wheelDy, rem) = WheelScrollIntegrator.accumulate(
                                            prevAccumPx = scrollAccum,
                                            dyPx = dy,
                                            stepPx = scrollStepPx,
                                            naturalScroll = ts.naturalScroll,
                                            scrollSpeed = ts.scrollSpeed,
                                        )
                                        scrollAccum = rem
                                        if (wheelDy.toInt() != 0) {
                                            latestOnSendWheel(0, wheelDy)
                                        }
                                    }
                                    ch.consume()
                                }
                            }
                        } finally {
                            if (scrolling) {
                                latestOnScrollState(false, 0f, trackHeightPx)
                                val pauseMs = (lastEventMs - lastNonZeroMoveMs).coerceAtLeast(0L)
                                val maxVel = WheelScrollIntegrator.MAX_INERTIA_VEL_DP_PER_SEC * densityScale
                                val minStopVel = 22f * densityScale
                                if (!latestDrawerExpanded &&
                                    WheelScrollIntegrator.shouldLaunchInertia(velYPxPerSec, pauseMs, densityScale)
                                ) {
                                    inertiaJob = coroutineScope.launch {
                                        var v = velYPxPerSec.coerceIn(-maxVel, maxVel)
                                        var rem = scrollAccum
                                        var lastFrameNs = 0L
                                        while (abs(v) >= minStopVel && !latestDrawerExpanded) {
                                            withFrameNanos { ns ->
                                                val dtSec = if (lastFrameNs == 0L) 1f / 60f
                                                else ((ns - lastFrameNs) / 1_000_000_000f).coerceIn(0.002f, 0.04f)
                                                lastFrameNs = ns
                                                val ts = latestTouchSettings
                                                val (wheelDy, nextRem) = WheelScrollIntegrator.accumulate(
                                                    prevAccumPx = rem,
                                                    dyPx = v * dtSec,
                                                    stepPx = scrollStepPx,
                                                    naturalScroll = ts.naturalScroll,
                                                    scrollSpeed = ts.scrollSpeed,
                                                )
                                                rem = nextRem
                                                if (wheelDy.toInt() != 0) {
                                                    latestOnSendWheel(0, wheelDy)
                                                }
                                                v = WheelScrollIntegrator.decayVelocity(v, dtSec)
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            .pointerInput(Unit) {
                awaitPointerEventScope {
                    while (true) {
                        val ev = awaitPointerEvent()
                        ev.changes.forEach { it.consume() }
                    }
                }
            }
            .verticalScroll(rememberScrollState())
            .padding(vertical = 4.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.SpaceBetween,
    ) {
        // Top collapse chevron (>= 40.dp compact height so all 5-6 items fit comfortably in 360dp landscape)
        Box(
            modifier = Modifier
                .defaultMinSize(minWidth = 46.dp, minHeight = 36.dp)
                .clip(RoundedCornerShape(10.dp))
                .clickable(onClick = onCollapseSidebar),
            contentAlignment = Alignment.Center,
        ) {
            Icon(
                imageVector = Icons.Default.ChevronRight,
                contentDescription = "隐藏侧边栏",
                tint = Color(0xFF94A3B8),
                modifier = Modifier.size(18.dp),
            )
        }

        SidebarActionItem(
            icon = Icons.Default.Tune,
            label = "操作",
            active = drawerExpanded,
            contentDesc = "FloatingOrb",
            onClick = onToggleDrawer,
        )
        SidebarActionItem(
            icon = Icons.Default.Keyboard,
            label = "键盘",
            active = keyboardBarVisible,
            onClick = onToggleKeyboard,
        )
        if (displays.size > 1) {
            SidebarActionItem(
                icon = Icons.Default.Monitor,
                label = "屏${activeMonitorIndex + 1}/${displays.size}",
                active = false,
                contentDesc = "切换显示器",
                onClick = onCycleMonitor,
            )
        }
        SidebarActionItem(
            icon = Icons.Default.DesktopWindows,
            label = "桌面",
            active = false,
            onClick = onShowDesktop,
        )
        SidebarActionItem(
            icon = Icons.Default.GridView,
            label = "窗口",
            active = false,
            onClick = onShowAllWindows,
        )

        // Bottom signal bars indicator (tapping toggles UU-style left black-bar stats!)
        Column(
            modifier = Modifier
                .clip(RoundedCornerShape(10.dp))
                .background(if (showConnectionHud) Color(0x332563EB) else Color.Transparent)
                .clickable(onClick = onToggleTelemetry)
                .padding(horizontal = 6.dp, vertical = 6.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.spacedBy(3.dp),
        ) {
            SignalStrengthBars(
                activeBars = signalBars,
                activeColor = signalColor,
                modifier = Modifier.size(width = 20.dp, height = 14.dp),
            )
            Text(
                text = if (lanDirect) "LAN" else "${rttMs}ms",
                color = signalColor,
                fontSize = 9.sp,
                fontWeight = FontWeight.SemiBold,
                maxLines = 1,
                overflow = TextOverflow.Clip,
            )
        }
    }
}

@Composable
private fun SidebarActionItem(
    icon: ImageVector,
    label: String,
    active: Boolean,
    contentDesc: String = label,
    onClick: () -> Unit,
) {
    Column(
        modifier = Modifier
            .width(48.dp)
            .clip(RoundedCornerShape(10.dp))
            .background(if (active) Color(0xCC2563EB) else Color.Transparent)
            .semantics { contentDescription = contentDesc }
            .clickable(onClick = onClick)
            .padding(vertical = 5.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.spacedBy(2.dp),
    ) {
        Icon(
            imageVector = icon,
            contentDescription = null,
            tint = if (active) Color.White else Color(0xFFD5DCE6),
            modifier = Modifier.size(20.dp),
        )
        Text(
            text = label,
            color = if (active) Color.White else Color(0xFFB8C2D0),
            fontSize = 10.sp,
            fontWeight = if (active) FontWeight.SemiBold else FontWeight.Normal,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
    }
}

@Composable
private fun SignalStrengthBars(
    activeBars: Int,
    activeColor: Color,
    modifier: Modifier = Modifier,
) {
    Canvas(modifier = modifier) {
        val barCount = 4
        val gap = size.width * 0.12f
        val barW = (size.width - gap * (barCount - 1)) / barCount
        val inactiveColor = Color(0xFF334155)
        for (i in 0 until barCount) {
            val fraction = (i + 1) / barCount.toFloat()
            val barH = size.height * (0.28f + 0.72f * fraction)
            val left = i * (barW + gap)
            val top = size.height - barH
            drawRoundRect(
                color = if (i < activeBars) activeColor else inactiveColor,
                topLeft = Offset(left, top),
                size = Size(barW, barH),
                cornerRadius = CornerRadius(barW * 0.45f, barW * 0.45f),
            )
        }
    }
}

private enum class DrawerPage {
    HOME,
    DISPLAY,
    SHORTCUTS,
    CONTROL_NET,
}

/**
 * UU Remote (`网易 UU 远程`) & Wujie (`无界趣连`) style Right Slide-Over Multi-Page Control Drawer.
 *
 * - **HOME**: Live link telemetry & data usage, horizontal quick tile strip, crisp 2-tab
 *   `[屏幕触控 | 鼠标指针]` mode switcher, always-visible **虚拟鼠标** card (toggle +
 *   `[轮盘(无界) | 实体(UU)]` + `左侧黑边辅助左右键` switch — works in BOTH touch & pointer modes!),
 *   and 3 clean sub-page rows (`显示与画质 >`, `系统快捷操作 >`, `操控与网络 >`).
 * - **DISPLAY**: FPS (`30 / 60 / 90 / 120`), quality preset (`2M–25M`), resolution (`跟随 / 1080p / 720p`),
 *   `防窥黑屏` & `虚拟屏`.
 * - **SHORTCUTS**: 2-column grid of 14 one-tap Windows editing & system shortcuts (`剪切/复制/粘贴/全选/
 *   撤销/保存/任务管理器/区域截屏/锁定电脑/文件管理器/切换窗口/关闭窗口/开始菜单/Esc`).
 * - **CONTROL_NET**: Pointer sensitivity & scroll speed sliders, `自然滚动 / 放大跟随光标 / 中文自动上屏`,
 *   transport mode (`智能 / 仅WSS / 仅QUIC`), and right sidebar collapse action.
 */
@Composable
private fun UuRightControlDrawer(
    sessionState: FfiSessionState,
    stats: FfiSessionStats,
    renderedFps: Double?,
    drawerWidthDp: androidx.compose.ui.unit.Dp,
    safeInsets: SafeEdgeInsets,
    sidebarVisible: Boolean,
    displays: List<RemoteDisplayInfo>,
    activeMonitorIndex: Int,
    onSelectMonitor: (Int) -> Unit,
    onlineHosts: List<FfiOnlineHost>,
    activeRoomId: String?,
    onSwitchHost: (FfiOnlineHost) -> Unit,
    inputMode: InputMode,
    touchSettings: TouchSettings,
    zoomScale: Float,
    transportMode: FfiTransportMode,
    showConnectionHud: Boolean,
    onToggleShowConnectionHud: (Boolean) -> Unit,
    showVirtualMouseWheel: Boolean,
    onToggleVirtualMouseWheel: (Boolean) -> Unit,
    showLeftMouseButtons: Boolean,
    onToggleLeftMouseButtons: (Boolean) -> Unit,
    panelUiState: ControlPanelUiState,
    onPanelUiStateChange: (ControlPanelUiState) -> Unit,
    pressTracker: ShortcutPressTracker,
    onToggleInputMode: (InputMode) -> Unit,
    onUpdateTouchSettings: (TouchSettings) -> Unit,
    onToggleOrientation: () -> Unit,
    onSetZoomScale: (Float) -> Unit,
    onResetZoom: () -> Unit,
    onSendQualityConfig: (FfiQualityConfig) -> Unit,
    onSendDisplayConfig: (FfiDisplayConfig) -> Unit,
    onSetTransportMode: (FfiTransportMode) -> Unit,
    onPushClipboard: () -> Unit,
    onRequestIdr: () -> Unit,
    onToggleSidebarVisible: () -> Unit,
    onDisconnect: () -> Unit,
    onClose: () -> Unit,
    videoWidth: Int = 0,
    videoHeight: Int = 0,
) {
    val haptic = LocalHapticFeedback.current
    var currentPage by remember { mutableStateOf(DrawerPage.HOME) }
    val activeTransport = resolveActiveTransport(sessionState, stats)
    val lanDirect = isLanDirectTransport(activeTransport)
    val transportLabel = formatTransportLabel(activeTransport)
    val totalTrafficMb = formatBytesMb(stats.rxBytes + stats.txBytes)
    val displayRttMs = resolveDisplayRttMs(stats)
    val displayFps = renderedFps?.takeIf { it > 0.0 } ?: stats.rxFps
    val drawerChipColors = FilterChipDefaults.filterChipColors(
        containerColor = Color(0xFF232732),
        labelColor = Color(0xFFE2E8F0),
        iconColor = Color(0xFFCBD5E1),
        selectedContainerColor = Color(0xFF2563EB),
        selectedLabelColor = Color.White,
        selectedLeadingIconColor = Color.White,
    )
    val drawerSwitchColors = SwitchDefaults.colors(
        checkedThumbColor = Color.White,
        checkedTrackColor = Color(0xFF2563EB),
        uncheckedThumbColor = Color(0xFFCBD5E1),
        uncheckedTrackColor = Color(0xFF334155),
        uncheckedBorderColor = Color(0xFF475569),
    )
    val drawerSliderColors = SliderDefaults.colors(
        thumbColor = Color(0xFF60A5FA),
        activeTrackColor = Color(0xFF2563EB),
        inactiveTrackColor = Color(0xFF334155),
    )

    fun applyDisplayUpdate(updated: ControlPanelUiState) {
        onPanelUiStateChange(updated)
        onSendDisplayConfig(buildDisplayConfig(updated))
    }

    val drawerEndInset = if (sidebarVisible) 0.dp else safeInsets.end

    Surface(
        modifier = Modifier
            .width(drawerWidthDp + drawerEndInset)
            .fillMaxHeight()
            .testTag("RightControlDrawer")
            .pointerInput(Unit) {
                awaitPointerEventScope {
                    while (true) {
                        val ev = awaitPointerEvent(PointerEventPass.Main)
                        ev.changes.forEach { it.consume() }
                    }
                }
            },
        color = Color(0xF0171A21),
        tonalElevation = 8.dp,
    ) {
        AnimatedContent(
            targetState = currentPage,
            transitionSpec = {
                val forward = targetState.ordinal >= initialState.ordinal
                val enter = slideInHorizontally(tween(180)) { w -> if (forward) w / 4 else -w / 4 } + fadeIn(tween(150))
                val exit = slideOutHorizontally(tween(140)) { w -> if (forward) -w / 5 else w / 5 } + fadeOut(tween(110))
                enter togetherWith exit
            },
            label = "uu_drawer_page",
        ) { page ->
            val pageScrollState = remember(page) { ScrollState(0) }
            Column(
                modifier = Modifier
                    .fillMaxSize()
                    .padding(
                        top = safeInsets.top,
                        bottom = safeInsets.bottom,
                        end = drawerEndInset,
                    )
                    .verticalScroll(pageScrollState)
                    .padding(horizontal = 14.dp, vertical = 12.dp),
                verticalArrangement = Arrangement.spacedBy(11.dp),
            ) {
                when (page) {
                    DrawerPage.HOME -> {
                        // Top telemetry header (data usage + live LAN/Relay status)
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.SpaceBetween,
                        ) {
                            Column(verticalArrangement = Arrangement.spacedBy(2.dp), modifier = Modifier.weight(1f)) {
                                Row(
                                    verticalAlignment = Alignment.CenterVertically,
                                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                                ) {
                                    Box(
                                        modifier = Modifier
                                            .size(7.dp)
                                            .clip(CircleShape)
                                            .background(if (lanDirect) Color(0xFF34D399) else Color(0xFF60A5FA)),
                                    )
                                    Text(
                                        text = "$transportLabel · ${displayRttMs}ms · ${"%.0f".format(displayFps)}fps",
                                        color = if (lanDirect) Color(0xFF34D399) else Color.White,
                                        fontSize = 12.sp,
                                        fontWeight = FontWeight.SemiBold,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                }
                                Text(
                                    text = "本次连接已使用数据流量 $totalTrafficMb",
                                    color = Color(0xFF94A3B8),
                                    fontSize = 11.sp,
                                )
                            }
                            Box(
                                modifier = Modifier
                                    .defaultMinSize(minWidth = 48.dp, minHeight = 48.dp)
                                    .clip(CircleShape)
                                    .clickable(onClick = onClose),
                                contentAlignment = Alignment.Center,
                            ) {
                                Box(
                                    modifier = Modifier
                                        .size(30.dp)
                                        .clip(CircleShape)
                                        .background(Color(0xFF262B36)),
                                    contentAlignment = Alignment.Center,
                                ) {
                                    Icon(
                                        imageVector = Icons.Default.Close,
                                        contentDescription = "关闭抽屉",
                                        tint = Color(0xFFCBD5E1),
                                        modifier = Modifier.size(16.dp),
                                    )
                                }
                            }
                        }

                    // UU-style Horizontal Quick Tile Strip
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .horizontalScroll(rememberScrollState()),
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        UuQuickTile(
                            icon = Icons.Default.PowerSettingsNew,
                            label = "退出远控",
                            active = false,
                            tintOverride = Color(0xFFF87171),
                            onClick = onDisconnect,
                        )
                        UuQuickTile(
                            icon = Icons.Default.ScreenRotation,
                            label = "旋转屏幕",
                            active = false,
                            onClick = onToggleOrientation,
                        )
                        UuQuickTile(
                            icon = Icons.Default.Speed,
                            label = "网络统计",
                            active = showConnectionHud,
                            onClick = { onToggleShowConnectionHud(!showConnectionHud) },
                        )
                        UuQuickTile(
                            icon = Icons.Default.Refresh,
                            label = "刷新画面",
                            active = false,
                            onClick = onRequestIdr,
                        )
                        UuQuickTile(
                            icon = Icons.Default.ContentPaste,
                            label = "剪贴板",
                            active = false,
                            onClick = onPushClipboard,
                        )
                        UuQuickTile(
                            icon = Icons.Default.VisibilityOff,
                            label = "防窥黑屏",
                            active = panelUiState.privacyScreen,
                            onClick = {
                                applyDisplayUpdate(panelUiState.copy(privacyScreen = !panelUiState.privacyScreen))
                            },
                        )
                        UuQuickTile(
                            icon = Icons.Default.ZoomIn,
                            label = when {
                                zoomScale < 1.25f -> "放大1.5x"
                                zoomScale < 1.75f -> "放大2.0x"
                                else -> "还原1.0x"
                            },
                            active = zoomScale > 1.05f,
                            onClick = {
                                val nextScale = when {
                                    zoomScale < 1.25f -> 1.5f
                                    zoomScale < 1.75f -> 2.0f
                                    else -> 1.0f
                                }
                                onSetZoomScale(nextScale)
                            },
                        )
                        if (zoomScale > 1.05f) {
                            UuQuickTile(
                                icon = Icons.Default.ZoomOutMap,
                                label = "还原1:1",
                                active = true,
                                onClick = onResetZoom,
                            )
                        }
                    }

                    // `操作` — Crisp 2-Tab Mode Switcher (`屏幕触控` | `鼠标指针`)
                    Text("操作", color = Color(0xFF94A3B8), fontSize = 12.sp, fontWeight = FontWeight.Medium)
                    Column(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clip(RoundedCornerShape(14.dp))
                            .background(Color(0xFF232732)),
                    ) {
                        Row(modifier = Modifier.fillMaxWidth()) {
                            UuModeTab(
                                label = "屏幕触控",
                                icon = Icons.Default.TouchApp,
                                selected = inputMode == InputMode.DIRECT_TOUCH,
                                onClick = { onToggleInputMode(InputMode.DIRECT_TOUCH) },
                                modifier = Modifier.weight(1f),
                            )
                            UuModeTab(
                                label = "鼠标指针",
                                icon = Icons.Default.Mouse,
                                selected = inputMode == InputMode.TRACKPAD,
                                onClick = { onToggleInputMode(InputMode.TRACKPAD) },
                                modifier = Modifier.weight(1f),
                            )
                        }
                        Column(
                            modifier = Modifier
                                .fillMaxWidth()
                                .padding(horizontal = 12.dp, vertical = 10.dp),
                            verticalArrangement = Arrangement.spacedBy(3.dp),
                        ) {
                            Text(
                                text = if (inputMode == InputMode.DIRECT_TOUCH) "Win 原生多点触控" else "传统鼠标指针（触控板手感）",
                                color = Color.White,
                                fontSize = 12.5.sp,
                                fontWeight = FontWeight.SemiBold,
                            )
                            Text(
                                text = if (inputMode == InputMode.DIRECT_TOUCH) {
                                    "指哪点哪 1:1 直通 Windows 触控屏，支持滑动滚动、长按右键与双指缩放。"
                                } else {
                                    "单指相对滑移光标、轻点左键、双指轻点右键、双指滑动滚轮。"
                                },
                                color = Color(0xFF9CA3AF),
                                fontSize = 11.sp,
                                lineHeight = 15.sp,
                            )
                        }
                    }

                    // Always-visible `虚拟鼠标轮盘` Card (Wujie style — works in BOTH 屏幕触控 & 鼠标指针!)
                    Column(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clip(RoundedCornerShape(14.dp))
                            .background(Color(0xFF232732))
                            .padding(12.dp),
                        verticalArrangement = Arrangement.spacedBy(10.dp),
                    ) {
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.SpaceBetween,
                        ) {
                            Column(modifier = Modifier.weight(1f)) {
                                Text(
                                    text = "虚拟鼠标轮盘",
                                    color = Color.White,
                                    fontSize = 13.sp,
                                    fontWeight = FontWeight.SemiBold,
                                )
                                Text(
                                    text = "五区磨砂轮盘 · 触控与指针模式均可展开",
                                    color = Color(0xFF9CA3AF),
                                    fontSize = 10.5.sp,
                                )
                            }
                            Switch(
                                checked = showVirtualMouseWheel,
                                onCheckedChange = onToggleVirtualMouseWheel,
                                colors = drawerSwitchColors,
                            )
                        }

                        if (showVirtualMouseWheel) {
                            HorizontalDivider(color = Color(0xFF313746))

                            Row(
                                modifier = Modifier.fillMaxWidth(),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.SpaceBetween,
                            ) {
                                Column(modifier = Modifier.weight(1f)) {
                                    Text(
                                        text = "左侧黑边辅助左右键",
                                        color = Color(0xFFE2E8F0),
                                        fontSize = 12.sp,
                                        fontWeight = FontWeight.Medium,
                                    )
                                    Text(
                                        text = "拖动轮盘 ✛ 时在左侧黑边动态显示",
                                        color = Color(0xFF94A3B8),
                                        fontSize = 10.sp,
                                    )
                                }
                                Switch(
                                    checked = showLeftMouseButtons,
                                    onCheckedChange = onToggleLeftMouseButtons,
                                    colors = drawerSwitchColors,
                                )
                            }
                        }
                    }

                    // Optional compact Monitor / Host switcher when multiple targets exist
                    if (displays.size > 1 || onlineHosts.size > 1) {
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .horizontalScroll(rememberScrollState()),
                            horizontalArrangement = Arrangement.spacedBy(6.dp),
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            if (displays.size > 1) {
                                displays.forEach { disp ->
                                    val selected = disp.index == activeMonitorIndex
                                    Box(
                                        modifier = Modifier
                                            .clip(CircleShape)
                                            .background(if (selected) Color(0xFF2563EB) else Color(0xFF232732))
                                            .clickable {
                                                haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                                onSelectMonitor(disp.index)
                                            }
                                            .padding(horizontal = 10.dp, vertical = 6.dp),
                                    ) {
                                        Text(
                                            text = "屏 ${disp.index + 1}",
                                            color = if (selected) Color.White else Color(0xFFCBD5E1),
                                            fontSize = 11.5.sp,
                                            fontWeight = FontWeight.SemiBold,
                                        )
                                    }
                                }
                            }
                            if (onlineHosts.size > 1) {
                                onlineHosts.filter { it.roomId != activeRoomId }.forEach { host ->
                                    Box(
                                        modifier = Modifier
                                            .clip(CircleShape)
                                            .background(Color(0xFF232732))
                                            .border(0.75.dp, Color(0xFF384152), CircleShape)
                                            .clickable { onSwitchHost(host) }
                                            .padding(horizontal = 10.dp, vertical = 6.dp),
                                    ) {
                                        Text(
                                            text = host.hostName.take(12),
                                            color = Color(0xFF93C5FD),
                                            fontSize = 11.5.sp,
                                            fontWeight = FontWeight.Medium,
                                            maxLines = 1,
                                        )
                                    }
                                }
                            }
                        }
                    }

                    // 3 Clean Sub-Page Navigation Rows (matching UU Remote `显示 / 快捷操作 / 更多`)
                    Column(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clip(RoundedCornerShape(14.dp))
                            .background(Color(0xFF232732)),
                    ) {
                        val resSummary = formatDrawerResolutionSummary(panelUiState, videoWidth, videoHeight)
                        val brSummary = "${panelUiState.selectedMaxBitrate / 1000u}M"
                        UuDrawerNavRow(
                            icon = Icons.Default.Monitor,
                            title = "显示与画质",
                            subtitle = "$resSummary · ${panelUiState.selectedFps}帧 · $brSummary",
                            onClick = { currentPage = DrawerPage.DISPLAY },
                        )
                        HorizontalDivider(color = Color(0xFF313746), modifier = Modifier.padding(horizontal = 12.dp))
                        UuDrawerNavRow(
                            icon = Icons.Default.Bolt,
                            title = "系统快捷操作",
                            subtitle = "复制/粘贴/任务管理器/截屏",
                            onClick = { currentPage = DrawerPage.SHORTCUTS },
                        )
                        HorizontalDivider(color = Color(0xFF313746), modifier = Modifier.padding(horizontal = 12.dp))
                        UuDrawerNavRow(
                            icon = Icons.Default.Settings,
                            title = "操控与网络",
                            subtitle = when (transportMode) {
                                FfiTransportMode.TCP_RELAY -> "极速 TCP · 灵敏度 ${"%.1f".format(touchSettings.pointerSensitivity)}x"
                                FfiTransportMode.AUTO -> "智能通道 · 灵敏度 ${"%.1f".format(touchSettings.pointerSensitivity)}x"
                                FfiTransportMode.FORCE_WSS -> "WSS 中继 · 灵敏度 ${"%.1f".format(touchSettings.pointerSensitivity)}x"
                                FfiTransportMode.FORCE_QUIC -> "仅 QUIC · 灵敏度 ${"%.1f".format(touchSettings.pointerSensitivity)}x"
                            },
                            onClick = { currentPage = DrawerPage.CONTROL_NET },
                        )
                    }
                }

                DrawerPage.DISPLAY -> {
                    UuSubPageHeader(
                        title = "显示与画质",
                        onBack = { currentPage = DrawerPage.HOME },
                        onClose = onClose,
                    )

                    Text("目标帧率", color = Color(0xFF94A3B8), fontSize = 12.sp, fontWeight = FontWeight.Medium)
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .horizontalScroll(rememberScrollState()),
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        listOf(30, 60, 90, 120).forEach { fps ->
                            FilterChip(
                                selected = panelUiState.selectedFps == fps,
                                onClick = { applyDisplayUpdate(panelUiState.copy(selectedFps = fps)) },
                                label = { Text("${fps} 帧", fontSize = 11.5.sp) },
                                colors = drawerChipColors,
                            )
                        }
                    }

                    Text("画质与码率上限", color = Color(0xFF94A3B8), fontSize = 12.sp, fontWeight = FontWeight.Medium)
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .horizontalScroll(rememberScrollState()),
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        listOf(
                            "流畅 2M" to 2000u,
                            "标清 4M" to 4000u,
                            "高清 8M" to 8000u,
                            "超清 15M" to 15000u,
                            "原画 25M" to 25000u,
                            "极清 35M" to 35000u,
                        ).forEach { (label, kbps) ->
                            FilterChip(
                                selected = panelUiState.selectedMaxBitrate == kbps,
                                onClick = {
                                    val updated = panelUiState.copy(selectedMaxBitrate = kbps)
                                    onPanelUiStateChange(updated)
                                    onSendQualityConfig(
                                        FfiQualityConfig(
                                            maxBitrateKbps = kbps,
                                            minBitrateKbps = 500u,
                                            preferCodec = updated.selectedCodec,
                                        )
                                    )
                                },
                                label = { Text(label, fontSize = 11.5.sp) },
                                colors = drawerChipColors,
                            )
                        }
                    }

                    Text("视频编码", color = Color(0xFF94A3B8), fontSize = 12.sp, fontWeight = FontWeight.Medium)
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .horizontalScroll(rememberScrollState()),
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        listOf(
                            "H.264 极速兼容" to FfiVideoCodec.H264,
                        ).forEach { (label, codec) ->
                            FilterChip(
                                selected = panelUiState.selectedCodec == codec,
                                onClick = {
                                    val updated = panelUiState.copy(selectedCodec = codec)
                                    onPanelUiStateChange(updated)
                                    onSendQualityConfig(
                                        FfiQualityConfig(
                                            maxBitrateKbps = updated.selectedMaxBitrate,
                                            minBitrateKbps = 500u,
                                            preferCodec = codec,
                                        )
                                    )
                                },
                                label = { Text(label, fontSize = 11.5.sp) },
                                colors = drawerChipColors,
                            )
                        }
                    }

                    Text("分辨率", color = Color(0xFF94A3B8), fontSize = 12.sp, fontWeight = FontWeight.Medium)
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .horizontalScroll(rememberScrollState()),
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        listOf(
                            "跟随被控端" to (0 to 0),
                            "1080p" to (1920 to 1080),
                            "720p" to (1280 to 720),
                        ).forEach { (label, dims) ->
                            FilterChip(
                                selected = panelUiState.selectedWidth == dims.first && panelUiState.selectedHeight == dims.second,
                                onClick = {
                                    applyDisplayUpdate(
                                        panelUiState.copy(
                                            selectedWidth = dims.first,
                                            selectedHeight = dims.second,
                                        )
                                    )
                                },
                                label = { Text(label, fontSize = 11.5.sp) },
                                colors = drawerChipColors,
                            )
                        }
                    }

                    Column(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clip(RoundedCornerShape(14.dp))
                            .background(Color(0xFF232732))
                            .padding(horizontal = 12.dp, vertical = 8.dp),
                        verticalArrangement = Arrangement.spacedBy(4.dp),
                    ) {
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.SpaceBetween,
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Column(modifier = Modifier.weight(1f)) {
                                Text("防窥黑屏", color = Color(0xFFE2E8F0), fontSize = 12.5.sp)
                                Text("远控时隐藏被控电脑屏幕画面", color = Color(0xFF94A3B8), fontSize = 10.sp)
                            }
                            Switch(
                                checked = panelUiState.privacyScreen,
                                onCheckedChange = { applyDisplayUpdate(panelUiState.copy(privacyScreen = it)) },
                                colors = drawerSwitchColors,
                            )
                        }
                        HorizontalDivider(color = Color(0xFF313746))
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.SpaceBetween,
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Column(modifier = Modifier.weight(1f)) {
                                Text("虚拟显示器", color = Color(0xFFE2E8F0), fontSize = 12.5.sp)
                                Text("熄屏/无显示器主机启用虚拟屏", color = Color(0xFF94A3B8), fontSize = 10.sp)
                            }
                            Switch(
                                checked = panelUiState.virtualDisplay,
                                onCheckedChange = { applyDisplayUpdate(panelUiState.copy(virtualDisplay = it)) },
                                colors = drawerSwitchColors,
                            )
                        }
                    }
                }

                DrawerPage.SHORTCUTS -> {
                    UuSubPageHeader(
                        title = "系统快捷操作",
                        onBack = { currentPage = DrawerPage.HOME },
                        onClose = onClose,
                    )
                    Text(
                        text = "点按即向被控电脑发送组合键",
                        color = Color(0xFF94A3B8),
                        fontSize = 11.sp,
                    )
                    val rows = remember { ShortcutCatalog.systemQuickActions.chunked(2) }
                    Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                        rows.forEach { pair ->
                            Row(
                                modifier = Modifier.fillMaxWidth(),
                                horizontalArrangement = Arrangement.spacedBy(8.dp),
                            ) {
                                pair.forEach { shortcut ->
                                    Surface(
                                        shape = RoundedCornerShape(12.dp),
                                        color = Color(0xFF232732),
                                        modifier = Modifier
                                            .weight(1f)
                                            .height(44.dp)
                                            .border(0.6.dp, Color.White.copy(alpha = 0.08f), RoundedCornerShape(12.dp))
                                            .clickable {
                                                haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                                pressTracker.triggerTap(shortcut)
                                            },
                                    ) {
                                        Box(
                                            contentAlignment = Alignment.Center,
                                            modifier = Modifier.padding(horizontal = 8.dp),
                                        ) {
                                            Text(
                                                text = shortcut.label,
                                                color = Color(0xFFF1F5F9),
                                                fontSize = 12.sp,
                                                fontWeight = FontWeight.Medium,
                                                maxLines = 1,
                                                overflow = TextOverflow.Ellipsis,
                                            )
                                        }
                                    }
                                }
                                if (pair.size == 1) {
                                    Spacer(Modifier.weight(1f))
                                }
                            }
                        }
                    }
                }

                DrawerPage.CONTROL_NET -> {
                    UuSubPageHeader(
                        title = "操控与网络",
                        onBack = { currentPage = DrawerPage.HOME },
                        onClose = onClose,
                    )

                    Column(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clip(RoundedCornerShape(14.dp))
                            .background(Color(0xFF232732))
                            .padding(12.dp),
                        verticalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.SpaceBetween,
                        ) {
                            Text("指针灵敏度", color = Color(0xFFE2E8F0), fontSize = 12.sp)
                            Text(
                                "${"%.1f".format(touchSettings.pointerSensitivity)}x",
                                color = Color(0xFF60A5FA),
                                fontSize = 12.sp,
                                fontWeight = FontWeight.SemiBold,
                            )
                        }
                        Slider(
                            value = touchSettings.pointerSensitivity,
                            onValueChange = { onUpdateTouchSettings(touchSettings.copy(pointerSensitivity = it)) },
                            valueRange = 0.5f..2.5f,
                            colors = drawerSliderColors,
                            modifier = Modifier.height(26.dp),
                        )

                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.SpaceBetween,
                        ) {
                            Text("滚轮速度", color = Color(0xFFE2E8F0), fontSize = 12.sp)
                            Text(
                                "${"%.1f".format(touchSettings.scrollSpeed)}x",
                                color = Color(0xFF60A5FA),
                                fontSize = 12.sp,
                                fontWeight = FontWeight.SemiBold,
                            )
                        }
                        Slider(
                            value = touchSettings.scrollSpeed,
                            onValueChange = { onUpdateTouchSettings(touchSettings.copy(scrollSpeed = it)) },
                            valueRange = 0.5f..3.0f,
                            colors = drawerSliderColors,
                            modifier = Modifier.height(26.dp),
                        )

                        HorizontalDivider(color = Color(0xFF313746))

                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.SpaceBetween,
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Text("自然滚动", color = Color(0xFFE2E8F0), fontSize = 12.sp)
                            Switch(
                                checked = touchSettings.naturalScroll,
                                onCheckedChange = { onUpdateTouchSettings(touchSettings.copy(naturalScroll = it)) },
                                colors = drawerSwitchColors,
                            )
                        }
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.SpaceBetween,
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Text("放大跟随光标", color = Color(0xFFE2E8F0), fontSize = 12.sp)
                            Switch(
                                checked = touchSettings.cursorFollowOnZoom,
                                onCheckedChange = { onUpdateTouchSettings(touchSettings.copy(cursorFollowOnZoom = it)) },
                                colors = drawerSwitchColors,
                            )
                        }
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.SpaceBetween,
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Text("中文自动上屏", color = Color(0xFFE2E8F0), fontSize = 12.sp)
                            Switch(
                                checked = panelUiState.directCommitEnabled,
                                onCheckedChange = { onPanelUiStateChange(panelUiState.copy(directCommitEnabled = it)) },
                                colors = drawerSwitchColors,
                            )
                        }
                    }

                    Text("传输通道", color = Color(0xFF94A3B8), fontSize = 12.sp, fontWeight = FontWeight.Medium)
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .horizontalScroll(rememberScrollState()),
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        listOf(
                            FfiTransportMode.TCP_RELAY,
                            FfiTransportMode.AUTO,
                            FfiTransportMode.FORCE_WSS,
                            FfiTransportMode.FORCE_QUIC,
                        ).forEach { mode ->
                            FilterChip(
                                selected = transportMode == mode,
                                onClick = { onSetTransportMode(mode) },
                                colors = drawerChipColors,
                                label = {
                                    Text(
                                        when (mode) {
                                            FfiTransportMode.TCP_RELAY -> "极速TCP"
                                            FfiTransportMode.AUTO -> "智能"
                                            FfiTransportMode.FORCE_WSS -> "WSS"
                                            FfiTransportMode.FORCE_QUIC -> "QUIC"
                                        },
                                        fontSize = 11.sp,
                                    )
                                },
                            )
                        }
                    }

                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clip(RoundedCornerShape(12.dp))
                            .background(Color(0xFF232732))
                            .clickable(onClick = onToggleSidebarVisible)
                            .padding(horizontal = 12.dp, vertical = 12.dp),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Text("收起右侧操作栏", color = Color(0xFFE2E8F0), fontSize = 12.5.sp)
                        Text("隐藏到边缘", color = Color(0xFF93C5FD), fontSize = 11.5.sp)
                    }
                }
            }

            Spacer(Modifier.height(8.dp))
            }
        }
    }
}

@Composable
private fun DrawerAdjustButton(
    icon: ImageVector,
    label: String,
    contentDesc: String,
    active: Boolean = false,
    onClick: () -> Unit,
    modifier: Modifier = Modifier,
) {
    Row(
        modifier = modifier
            .defaultMinSize(minWidth = 48.dp, minHeight = 48.dp)
            .clip(RoundedCornerShape(10.dp))
            .background(if (active) Color(0xFF1D4ED8) else Color(0xFF2D3342))
            .border(
                0.75.dp,
                if (active) Color(0xFF93C5FD) else Color.White.copy(alpha = 0.08f),
                RoundedCornerShape(10.dp),
            )
            .semantics { contentDescription = contentDesc }
            .clickable(onClick = onClick)
            .padding(horizontal = 10.dp, vertical = 10.dp),
        horizontalArrangement = Arrangement.Center,
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Icon(
            imageVector = icon,
            contentDescription = null,
            tint = Color.White,
            modifier = Modifier.size(16.dp),
        )
        Spacer(Modifier.width(4.dp))
        Text(
            text = label,
            color = Color.White,
            fontSize = 11.5.sp,
            fontWeight = FontWeight.Medium,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
    }
}

@Composable
private fun UuSubPageHeader(
    title: String,
    onBack: () -> Unit,
    onClose: () -> Unit,
) {
    Row(
        modifier = Modifier.fillMaxWidth(),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.SpaceBetween,
    ) {
        Row(
            modifier = Modifier
                .defaultMinSize(minWidth = 48.dp, minHeight = 48.dp)
                .clip(RoundedCornerShape(10.dp))
                .clickable(onClick = onBack)
                .padding(horizontal = 6.dp, vertical = 8.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(2.dp),
        ) {
            Icon(
                imageVector = Icons.Default.ChevronLeft,
                contentDescription = "返回",
                tint = Color(0xFFE2E8F0),
                modifier = Modifier.size(20.dp),
            )
            Text(
                text = title,
                color = Color.White,
                fontSize = 14.sp,
                fontWeight = FontWeight.SemiBold,
            )
        }
        Box(
            modifier = Modifier
                .defaultMinSize(minWidth = 48.dp, minHeight = 48.dp)
                .clip(CircleShape)
                .clickable(onClick = onClose),
            contentAlignment = Alignment.Center,
        ) {
            Box(
                modifier = Modifier
                    .size(30.dp)
                    .clip(CircleShape)
                    .background(Color(0xFF262B36)),
                contentAlignment = Alignment.Center,
            ) {
                Icon(
                    imageVector = Icons.Default.Close,
                    contentDescription = "关闭抽屉",
                    tint = Color(0xFFCBD5E1),
                    modifier = Modifier.size(16.dp),
                )
            }
        }
    }
}

@Composable
private fun UuDrawerNavRow(
    icon: ImageVector,
    title: String,
    subtitle: String,
    onClick: () -> Unit,
) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .clickable(onClick = onClick)
            .padding(horizontal = 12.dp, vertical = 11.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        Box(
            modifier = Modifier
                .size(30.dp)
                .clip(RoundedCornerShape(8.dp))
                .background(Color(0xFF2D3342)),
            contentAlignment = Alignment.Center,
        ) {
            Icon(
                imageVector = icon,
                contentDescription = null,
                tint = Color(0xFF93C5FD),
                modifier = Modifier.size(17.dp),
            )
        }
        Column(modifier = Modifier.weight(1f)) {
            Text(
                text = title,
                color = Color.White,
                fontSize = 12.5.sp,
                fontWeight = FontWeight.Medium,
            )
            Text(
                text = subtitle,
                color = Color(0xFF94A3B8),
                fontSize = 10.5.sp,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
        }
        Icon(
            imageVector = Icons.Default.ChevronRight,
            contentDescription = null,
            tint = Color(0xFF64748B),
            modifier = Modifier.size(18.dp),
        )
    }
}

@Composable
private fun UuQuickTile(
    icon: ImageVector,
    label: String,
    active: Boolean,
    tintOverride: Color? = null,
    onClick: () -> Unit,
) {
    val bgColor = if (active) Color(0xFF2563EB) else Color(0xFF262B36)
    val contentTint = tintOverride ?: if (active) Color.White else Color(0xFFE2E8F0)
    Column(
        modifier = Modifier
            .size(width = 62.dp, height = 62.dp)
            .clip(RoundedCornerShape(14.dp))
            .background(bgColor)
            .clickable(onClick = onClick)
            .padding(6.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.Center,
    ) {
        Icon(
            imageVector = icon,
            contentDescription = label,
            tint = contentTint,
            modifier = Modifier.size(22.dp),
        )
        Spacer(Modifier.height(4.dp))
        Text(
            text = label,
            color = contentTint,
            fontSize = 10.sp,
            fontWeight = if (active) FontWeight.SemiBold else FontWeight.Normal,
            maxLines = 1,
        )
    }
}

@Composable
private fun UuModeTab(
    label: String,
    icon: ImageVector,
    selected: Boolean,
    onClick: () -> Unit,
    modifier: Modifier = Modifier,
) {
    Row(
        modifier = modifier
            .height(42.dp)
            .background(if (selected) Color(0xFF2563EB) else Color(0xFF2B303C))
            .clickable(onClick = onClick)
            .padding(horizontal = 8.dp),
        horizontalArrangement = Arrangement.Center,
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Icon(
            imageVector = icon,
            contentDescription = null,
            tint = if (selected) Color.White else Color(0xFFCBD5E1),
            modifier = Modifier.size(16.dp),
        )
        Spacer(Modifier.width(5.dp))
        Text(
            text = label,
            color = if (selected) Color.White else Color(0xFFCBD5E1),
            fontSize = 13.sp,
            fontWeight = if (selected) FontWeight.SemiBold else FontWeight.Normal,
        )
    }
}
