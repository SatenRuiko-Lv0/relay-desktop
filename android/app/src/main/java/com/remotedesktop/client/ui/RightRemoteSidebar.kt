package com.remotedesktop.client.ui

import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.spring
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.interaction.collectIsPressedAsState
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Icon
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.runtime.withFrameNanos
import kotlinx.coroutines.flow.StateFlow
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.input.pointer.PointerEventPass
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.PlatformTextStyle
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.remotedesktop.client.input.TouchSettings
import com.remotedesktop.client.input.WheelScrollIntegrator
import com.remotedesktop.client.ui.icons.GlassIcons
import com.remotedesktop.client.ui.liquid.RemoteGlassTileSurface
import com.remotedesktop.client.ui.liquid.RemoteLiquidGlassSurface
import kotlin.math.abs
import kotlinx.coroutines.Job
import kotlinx.coroutines.launch
import uniffi.core_client_ffi.FfiDirectPathKind
import uniffi.core_client_ffi.FfiSessionState
import uniffi.core_client_ffi.FfiSessionStats

/**
 * Clean vertical Right Sidebar inspired by UU Remote & Wujie (`操作 / 键盘 / 桌面 / 窗口 / 信号格`).
 * Sits squarely inside the right black letterbox bar on wide landscape phones so 0 desktop pixels
 * are obscured.
 */
@Composable
internal fun RightRemoteSidebar(
    sessionState: FfiSessionState,
    stats: FfiSessionStats,
    safeInsets: SafeEdgeInsets,
    excessRttMs: Long = 0L,
    renderStalled: Boolean = false,
    touchSettings: TouchSettings,
    drawerExpanded: Boolean,
    keyboardBarVisible: Boolean,
    showConnectionHud: Boolean,
    onSendMouseWheel: (Short, Short) -> Unit,
    onPrepareScrollTarget: () -> Unit = {},
    onScrollStripStateChanged: (scrolling: Boolean, fingerYPx: Float, trackHeightPx: Float) -> Unit,
    onToggleDrawer: () -> Unit,
    onToggleKeyboard: () -> Unit,
    onShowDesktop: () -> Unit,
    onShowAllWindows: () -> Unit,
    onToggleTelemetry: () -> Unit,
    modifier: Modifier = Modifier,
    rightBlackBarDp: Dp = 0.dp,
    liveStatsFlow: StateFlow<FfiSessionStats>? = null,
    liveExcessRttMsFlow: StateFlow<Long>? = null,
    liveRenderStalledFlow: StateFlow<Boolean>? = null,
) {
    val density = LocalDensity.current
    val coroutineScope = rememberCoroutineScope()
    val sidebarScrollState = rememberScrollState()
    val scrollSlopPx = with(density) { RightBarScrollHelper.SCROLL_SLOP_DP.dp.toPx() }
    val scrollStepPx = WheelScrollIntegrator.stepPxForDensity(density.density)
    val densityScale = density.density
    var trackHeightPx by remember { mutableFloatStateOf(0f) }

    val latestTouchSettings by rememberUpdatedState(touchSettings)
    val latestDrawerExpanded by rememberUpdatedState(drawerExpanded)
    val latestOnSendWheel by rememberUpdatedState(onSendMouseWheel)
    val latestOnPrepareScrollTarget by rememberUpdatedState(onPrepareScrollTarget)
    val latestOnScrollState by rememberUpdatedState(onScrollStripStateChanged)
    var inertiaJob by remember { mutableStateOf<Job?>(null) }

    DisposableEffect(Unit) {
        onDispose {
            inertiaJob?.cancel()
            latestOnScrollState(false, 0f, trackHeightPx)
        }
    }

    val dockWidthDp = computeRightSidebarDockWidthDp(rightBlackBarDp, safeInsets.end)

    Box(
        modifier = modifier
            .testTag("RightRemoteSidebar")
            .width(dockWidthDp)
            .fillMaxHeight(),
        contentAlignment = Alignment.CenterEnd,
    ) {
        RemoteLiquidGlassSurface(
            shape = OverlayRightFlushDockShape,
            alphaScale = 0.88f,
            modifier = Modifier
                .fillMaxSize()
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
                                        sidebarScrollState.maxValue == 0 &&
                                        RightBarScrollHelper.shouldEnterScrollMode(dyFromDown, scrollSlopPx)
                                    ) {
                                        scrolling = true
                                        prevY = curY
                                        prevMoveMs = ch.uptimeMillis
                                        lastNonZeroMoveMs = ch.uptimeMillis
                                        latestOnScrollState(true, curY, trackHeightPx)
                                        latestOnPrepareScrollTarget()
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
                },
        ) {
            Column(
                modifier = Modifier
                    .fillMaxSize()
                    .verticalScroll(sidebarScrollState)
                    .padding(
                        top = safeInsets.top + 10.dp,
                        bottom = safeInsets.bottom + 10.dp,
                        start = 3.dp,
                        end = (dockWidthDp - 55.dp).coerceAtLeast(3.dp),
                    ),
                horizontalAlignment = Alignment.CenterHorizontally,
                verticalArrangement = Arrangement.SpaceBetween,
            ) {
                SidebarActionItem(
                    icon = GlassIcons.Sliders,
                    label = "操作",
                    active = drawerExpanded,
                    contentDesc = "FloatingOrb",
                    onClick = onToggleDrawer,
                )
                SidebarActionItem(
                    icon = GlassIcons.Keyboard,
                    label = "键盘",
                    active = keyboardBarVisible,
                    onClick = onToggleKeyboard,
                )
                SidebarActionItem(
                    icon = GlassIcons.Desktop,
                    label = "桌面",
                    active = false,
                    onClick = onShowDesktop,
                )
                SidebarActionItem(
                    icon = GlassIcons.WindowsGrid,
                    label = "窗口",
                    active = false,
                    onClick = onShowAllWindows,
                )

                SidebarSignalIndicator(
                    sessionState = sessionState,
                    fallbackStats = stats,
                    fallbackExcessRttMs = excessRttMs,
                    fallbackRenderStalled = renderStalled,
                    liveStatsFlow = liveStatsFlow,
                    liveExcessRttMsFlow = liveExcessRttMsFlow,
                    liveRenderStalledFlow = liveRenderStalledFlow,
                    showConnectionHud = showConnectionHud,
                    onToggleTelemetry = onToggleTelemetry,
                )
            }
        }
    }
}

@Composable
private fun SidebarSignalIndicator(
    sessionState: FfiSessionState,
    fallbackStats: FfiSessionStats,
    fallbackExcessRttMs: Long,
    fallbackRenderStalled: Boolean,
    liveStatsFlow: StateFlow<FfiSessionStats>?,
    liveExcessRttMsFlow: StateFlow<Long>?,
    liveRenderStalledFlow: StateFlow<Boolean>?,
    showConnectionHud: Boolean,
    onToggleTelemetry: () -> Unit,
) {
    val stats = liveStatsFlow?.collectAsState()?.value ?: fallbackStats
    val excessRttMs = liveExcessRttMsFlow?.collectAsState()?.value ?: fallbackExcessRttMs
    val renderStalled = liveRenderStalledFlow?.collectAsState()?.value ?: fallbackRenderStalled
    val activeTransport = resolveActiveTransport(sessionState, stats)
    val directActive = isDirectPathActive(stats, activeTransport)
    val rttMs = resolveDisplayRttMs(stats)
    val signalColor = when {
        sessionState !is FfiSessionState.Connected -> Color(0xFFFBBF24)
        renderStalled || excessRttMs >= 150L || rttMs >= 500L -> Color(0xFFEF4444)
        directActive || rttMs in 1L..80L || (rttMs > 0L && excessRttMs < 60L) -> Color(0xFF34D399)
        else -> Color(0xFFFBBF24)
    }
    val signalBars = when {
        sessionState !is FfiSessionState.Connected -> 1
        renderStalled || excessRttMs >= 150L || rttMs >= 500L -> 1
        directActive || rttMs in 1L..80L || (rttMs > 0L && excessRttMs < 40L) -> 4
        excessRttMs < 80L -> 3
        else -> 2
    }
    val signalBottomText = when (stats.directPath) {
        FfiDirectPathKind.LAN_DIRECT -> "LAN"
        FfiDirectPathKind.P2P_IPV6 -> "P2P"
        FfiDirectPathKind.P2P_IPV4 -> "P2P"
        FfiDirectPathKind.NONE -> if (isLanDirectTransport(activeTransport)) "LAN" else "${rttMs}ms"
    }
    val signalInteraction = remember { MutableInteractionSource() }
    val signalPressed by signalInteraction.collectIsPressedAsState()
    val signalScale by animateFloatAsState(
        targetValue = if (signalPressed) 0.92f else 1f,
        animationSpec = spring(dampingRatio = 0.42f, stiffness = 420f),
        label = "sidebarSignalBounce",
    )
    RemoteGlassTileSurface(
        active = showConnectionHud,
        accentColor = Color.White,
        shape = OverlayGlassCardShape14,
        modifier = Modifier
            .width(52.dp)
            .graphicsLayer {
                scaleX = signalScale
                scaleY = signalScale
            }
            .clickable(
                interactionSource = signalInteraction,
                indication = null,
                onClick = onToggleTelemetry,
            )
            .padding(horizontal = 2.dp, vertical = 6.dp),
    ) {
        Column(
            modifier = Modifier.fillMaxWidth(),
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.spacedBy(3.dp),
        ) {
            SignalStrengthBars(
                activeBars = signalBars,
                activeColor = signalColor,
                modifier = Modifier.size(width = 21.dp, height = 14.dp),
            )
            Text(
                text = signalBottomText,
                color = signalColor,
                fontSize = 8.5.sp,
                letterSpacing = (-0.2).sp,
                fontWeight = FontWeight.SemiBold,
                maxLines = 1,
                softWrap = false,
                overflow = TextOverflow.Visible,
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
    val interactionSource = remember { MutableInteractionSource() }
    val pressed by interactionSource.collectIsPressedAsState()
    val scale by animateFloatAsState(
        targetValue = if (pressed) 0.92f else 1f,
        animationSpec = spring(dampingRatio = 0.42f, stiffness = 420f),
        label = "sidebarActionBounce",
    )
    // Shared glass bar: inactive items sit directly on the shared dock without opaque sub-boxes;
    // active or pressed items illuminate with a clean neutral crystal highlight.
    val highlightFill = when {
        active -> Color.White.copy(alpha = 0.16f)
        pressed -> Color.White.copy(alpha = 0.10f)
        else -> Color.Transparent
    }
    Box(
        modifier = Modifier
            .width(50.dp)
            .graphicsLayer {
                scaleX = scale
                scaleY = scale
            }
            .clip(OverlayGlassCardShape15)
            .background(highlightFill)
            .then(
                if (active) {
                    Modifier.border(0.75.dp, Color.White.copy(alpha = 0.36f), OverlayGlassCardShape15)
                } else {
                    Modifier
                }
            )
            .semantics { contentDescription = contentDesc }
            .clickable(
                interactionSource = interactionSource,
                indication = null,
                onClick = onClick,
            )
            .padding(vertical = 7.dp),
    ) {
        Column(
            modifier = Modifier.fillMaxWidth(),
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.spacedBy(3.dp),
        ) {
            Icon(
                imageVector = icon,
                contentDescription = null,
                tint = if (active) Color.White else Color(0xFFF3F4F6),
                modifier = Modifier.size(20.dp),
            )
            Text(
                text = label,
                color = if (active) Color.White else Color(0xFFD1D5DB),
                fontSize = 10.5.sp,
                lineHeight = 13.sp,
                style = TextStyle(platformStyle = PlatformTextStyle(includeFontPadding = false)),
                fontWeight = if (active) FontWeight.SemiBold else FontWeight.Medium,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
        }
    }
}
