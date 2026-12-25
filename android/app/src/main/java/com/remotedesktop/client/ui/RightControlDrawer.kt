package com.remotedesktop.client.ui

import androidx.compose.animation.AnimatedContent
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInHorizontally
import androidx.compose.animation.slideOutHorizontally
import androidx.compose.animation.togetherWith
import androidx.compose.foundation.ScrollState
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.defaultMinSize
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import com.kyant.capsule.ContinuousCapsule
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.collectAsState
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
import androidx.compose.ui.input.pointer.pointerInput
import kotlinx.coroutines.flow.StateFlow
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Density
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.remotedesktop.client.input.InputMode
import com.remotedesktop.client.input.TouchSettings
import com.remotedesktop.client.ui.icons.GlassIcons
import com.remotedesktop.client.ui.liquid.ColorBackdrop
import com.remotedesktop.client.ui.liquid.LiquidGlassSwitch
import com.remotedesktop.client.ui.liquid.LiquidSlider
import com.remotedesktop.client.ui.liquid.RemoteGlassTileSurface
import com.remotedesktop.client.ui.liquid.RemoteLiquidGlassSurface
import com.remotedesktop.client.ui.liquid.liquidPressScale
import uniffi.core_client_ffi.FfiDisplayConfig
import uniffi.core_client_ffi.FfiOnlineHost
import uniffi.core_client_ffi.FfiQualityConfig
import uniffi.core_client_ffi.FfiSessionState
import uniffi.core_client_ffi.FfiSessionStats
import uniffi.core_client_ffi.FfiTransportMode
import uniffi.core_client_ffi.FfiVideoCodec

private enum class DrawerPage {
    HOME,
    DISPLAY,
    SHORTCUTS,
    CONTROL_NET,
}

/**
 * UU Remote (`网易 UU 远程`) & Wujie (`无界趣连`) style Right Slide-Over Multi-Page Control Drawer.
 */
@Composable
internal fun UuRightControlDrawer(
    sessionState: FfiSessionState,
    stats: FfiSessionStats,
    renderedFps: Double?,
    drawerWidthDp: Dp,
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
    zoomEnabled: Boolean = false,
    onToggleZoomEnabled: (Boolean) -> Unit = {},
    hasSavedUnlockPassword: Boolean = false,
    onOpenUnlockPasswordDialog: () -> Unit = {},
    transportMode: FfiTransportMode,
    showConnectionHud: Boolean,
    onToggleShowConnectionHud: (Boolean) -> Unit,
    remoteAudioEnabled: Boolean = true,
    onToggleRemoteAudio: (Boolean) -> Unit = {},
    showVirtualMouseWheel: Boolean,
    onToggleVirtualMouseWheel: (Boolean) -> Unit,
    showLeftMouseButtons: Boolean,
    onToggleLeftMouseButtons: (Boolean) -> Unit,
    panelUiState: ControlPanelUiState,
    onPanelUiStateChange: (ControlPanelUiState) -> Unit,
    pressTracker: ShortcutPressTracker,
    onToggleInputMode: (InputMode) -> Unit,
    onUpdateTouchSettings: (TouchSettings) -> Unit,
    onPreviewTouchSettings: ((TouchSettings) -> Unit)? = null,
    onToggleOrientation: () -> Unit,
    maxDisplayRefreshHz: Int = 60,
    activeVideoFps: Int = 0,
    onTargetFpsChanged: (Int) -> Unit = {},
    onSendQualityConfig: (FfiQualityConfig) -> Unit,
    onSendDisplayConfig: (FfiDisplayConfig) -> Unit,
    onSetTransportMode: (FfiTransportMode) -> Unit,
    p2pEnabled: Boolean = true,
    onSelectNetworkMode: (Boolean) -> Unit = {},
    onRequestIdr: () -> Unit,
    onResetZoom: () -> Unit,
    onDisconnect: () -> Unit,
    onClose: () -> Unit,
    videoWidth: Int = 0,
    videoHeight: Int = 0,
    isHostLocked: Boolean = false,
    hevcSupported: Boolean = false,
    liveStatsFlow: StateFlow<FfiSessionStats>? = null,
    liveRenderedFpsFlow: StateFlow<Double?>? = null,
) {
    val haptic = LocalHapticFeedback.current
    var currentPage by remember { mutableStateOf(DrawerPage.HOME) }
    val effStats = liveStatsFlow?.collectAsState()?.value ?: stats
    val effRenderedFps = if (liveRenderedFpsFlow != null) {
        liveRenderedFpsFlow.collectAsState().value
    } else {
        renderedFps
    }
    val activeTransport = resolveActiveTransport(sessionState, effStats)
    val directActive = isDirectPathActive(effStats, activeTransport)
    val transportColor = resolveTransportAccentColor(effStats, activeTransport)
    val transportLabel = formatTransportLabel(activeTransport, effStats.directPath)
    val totalTrafficMb = formatBytesMb(effStats.rxBytes + effStats.txBytes)
    val displayRttMs = resolveDisplayRttMs(effStats)
    val displayFps = effRenderedFps?.takeIf { it > 0.0 } ?: effStats.rxFps
    var draftPointerSensitivity by remember(touchSettings.pointerSensitivity) {
        mutableFloatStateOf(touchSettings.pointerSensitivity)
    }
    var draftScrollSpeed by remember(touchSettings.scrollSpeed) {
        mutableFloatStateOf(touchSettings.scrollSpeed)
    }
    val baseDensity = LocalDensity.current
    val drawerDensity = remember(baseDensity.density, baseDensity.fontScale) {
        Density(baseDensity.density, baseDensity.fontScale.coerceIn(0.90f, 1.05f))
    }
    val drawerControlBackdrop = remember { ColorBackdrop(Color(0xFF141518)) }

    fun applyDisplayUpdate(updated: ControlPanelUiState) {
        onPanelUiStateChange(updated)
        onSendDisplayConfig(buildDisplayConfig(updated))
    }

    val drawerEndInset = if (sidebarVisible) 0.dp else safeInsets.end

    // Floating Liquid Glass Control Drawer:
    // Sibling hit-test shield blocks touches from falling through to scrim/video behind it
    // without consuming child scroll events or merging child semantics.
    Box(
        modifier = Modifier
            .width(drawerWidthDp + drawerEndInset)
            .fillMaxHeight()
            .padding(
                top = safeInsets.top + 6.dp,
                bottom = safeInsets.bottom + 6.dp,
                end = drawerEndInset,
            )
            .testTag("RightControlDrawer"),
    ) {
        // Sibling background touch shield blocks unconsumed taps from leaking to the scrim behind
        // the drawer without intercepting or cancelling child button clicks on slight finger jitter.
        Box(
            modifier = Modifier
                .matchParentSize()
                .pointerInput(Unit) {
                    awaitPointerEventScope {
                        while (true) {
                            awaitPointerEvent().changes.forEach { it.consume() }
                        }
                    }
                },
        )
        RemoteLiquidGlassSurface(
            shape = OverlayGlassCardShape26,
            alphaScale = 1.15f,
            modifier = Modifier.fillMaxSize(),
        ) {
            Box(
                modifier = Modifier
                    .fillMaxSize()
                    .background(Color(0x960A0E17)),
            ) {
                CompositionLocalProvider(LocalDensity provides drawerDensity) {
            AnimatedContent(
                targetState = currentPage,
                transitionSpec = {
                    val forward = targetState.ordinal >= initialState.ordinal
                    val enter = slideInHorizontally(tween(170)) { w -> if (forward) w / 4 else -w / 4 } + fadeIn(tween(140))
                    val exit = slideOutHorizontally(tween(130)) { w -> if (forward) -w / 5 else w / 5 } + fadeOut(tween(100))
                    enter togetherWith exit
                },
                label = "uu_drawer_page",
            ) { page ->
                val pageScrollState = remember(page) { ScrollState(0) }
                Column(
                    modifier = Modifier
                        .fillMaxSize()
                        .verticalScroll(pageScrollState)
                        .padding(horizontal = 14.dp, vertical = 12.dp),
                    verticalArrangement = Arrangement.spacedBy(11.dp),
                ) {
                    when (page) {
                        DrawerPage.HOME -> {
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
                                                .background(transportColor),
                                        )
                                        Text(
                                            text = "$transportLabel · ${displayRttMs}ms · ${"%.0f".format(displayFps)}fps",
                                            color = if (directActive) transportColor else Color.White,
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
                                        .liquidPressScale()
                                        .clip(CircleShape)
                                        .clickable(onClick = onClose),
                                    contentAlignment = Alignment.Center,
                                ) {
                                    Box(
                                        modifier = Modifier
                                            .size(30.dp)
                                            .clip(CircleShape)
                                            .background(Color.White.copy(alpha = 0.10f)),
                                        contentAlignment = Alignment.Center,
                                    ) {
                                        Icon(
                                            imageVector = GlassIcons.Close,
                                            contentDescription = "关闭抽屉",
                                            tint = Color(0xFFE5E7EB),
                                            modifier = Modifier.size(15.dp),
                                        )
                                    }
                                }
                            }

                            Row(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .horizontalScroll(rememberScrollState()),
                                horizontalArrangement = Arrangement.spacedBy(8.dp),
                            ) {
                                UuQuickTile(
                                    icon = GlassIcons.Disconnect,
                                    label = "退出远控",
                                    active = false,
                                    tintOverride = Color(0xFFF87171),
                                    onClick = onDisconnect,
                                )
                                UuQuickTile(
                                    icon = GlassIcons.ScreenRotate,
                                    label = "旋转屏幕",
                                    active = false,
                                    onClick = onToggleOrientation,
                                )
                                UuQuickTile(
                                    icon = GlassIcons.Gauge,
                                    label = "网络统计",
                                    active = showConnectionHud,
                                    onClick = { onToggleShowConnectionHud(!showConnectionHud) },
                                )
                                UuQuickTile(
                                    icon = GlassIcons.Refresh,
                                    label = "刷新画面",
                                    active = false,
                                    onClick = onRequestIdr,
                                )
                                UuQuickTile(
                                    icon = GlassIcons.EyeSlash,
                                    label = "防窥黑屏",
                                    active = panelUiState.privacyScreen,
                                    onClick = {
                                        applyDisplayUpdate(panelUiState.copy(privacyScreen = !panelUiState.privacyScreen))
                                    },
                                )
                                UuQuickTile(
                                    icon = if (remoteAudioEnabled) GlassIcons.Volume else GlassIcons.VolumeMute,
                                    label = "远程声音",
                                    active = remoteAudioEnabled,
                                    onClick = {
                                        onToggleRemoteAudio(!remoteAudioEnabled)
                                    },
                                )
                                if (zoomScale > 1.05f) {
                                    UuQuickTile(
                                        icon = GlassIcons.Zoom,
                                        label = "还原1:1",
                                        active = true,
                                        onClick = onResetZoom,
                                    )
                                }
                            }

                            // Explicit `双指画面放大` Liquid Glass Toggle Card (default OFF -> zero accidental pinch-zoom)
                            RemoteGlassTileSurface(
                                active = false,
                                shape = OverlayGlassCardShape16,
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .testTag("PinchZoomToggleCard"),
                            ) {
                                Row(
                                    modifier = Modifier
                                        .fillMaxWidth()
                                        .padding(12.dp),
                                    verticalAlignment = Alignment.CenterVertically,
                                    horizontalArrangement = Arrangement.SpaceBetween,
                                ) {
                                    Column(modifier = Modifier.weight(1f)) {
                                        Text(
                                            text = "双指画面放大",
                                            color = Color.White,
                                            fontSize = 13.sp,
                                            fontWeight = FontWeight.SemiBold,
                                        )
                                        Text(
                                            text = if (zoomEnabled) {
                                                "已开启（当前 ${"%.1f".format(zoomScale)}x）· 双指捏合放大，关闭自动还原"
                                            } else {
                                                "默认关闭，防止双指误放大；打开后支持双指自由放大"
                                            },
                                            color = Color(0xFF94A3B8),
                                            fontSize = 10.5.sp,
                                        )
                                    }
                                    Spacer(Modifier.width(8.dp))
                                    LiquidGlassSwitch(
                                        checked = zoomEnabled,
                                        onCheckedChange = onToggleZoomEnabled,
                                        darkGlass = true,
                                    )
                                }
                            }

                            // Virtual Mouse Wheel toggle card
                            RemoteGlassTileSurface(
                                active = false,
                                shape = OverlayGlassCardShape16,
                                modifier = Modifier.fillMaxWidth(),
                            ) {
                                Column(
                                    modifier = Modifier
                                        .fillMaxWidth()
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
                                                text = "直触模式下随时点开精控鼠标、右键与滚轮",
                                                color = Color(0xFF94A3B8),
                                                fontSize = 10.5.sp,
                                            )
                                        }
                                        Spacer(Modifier.width(8.dp))
                                        LiquidGlassSwitch(
                                            checked = showVirtualMouseWheel,
                                            onCheckedChange = onToggleVirtualMouseWheel,
                                            darkGlass = true,
                                        )
                                    }

                                    if (showVirtualMouseWheel) {
                                        HorizontalDivider(color = Color.White.copy(alpha = 0.12f))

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
                                                    text = "仅拖动轮盘 ✛ 时在左侧动态显示",
                                                    color = Color(0xFF94A3B8),
                                                    fontSize = 10.sp,
                                                )
                                            }
                                            Spacer(Modifier.width(8.dp))
                                            LiquidGlassSwitch(
                                                checked = showLeftMouseButtons,
                                                onCheckedChange = onToggleLeftMouseButtons,
                                                darkGlass = true,
                                            )
                                        }
                                    }
                                }
                            }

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
                                            val lockedDisabled = isHostLocked && disp.index != 0
                                            Box(
                                                modifier = Modifier
                                                    .defaultMinSize(minHeight = 36.dp)
                                                    .clip(ContinuousCapsule)
                                                    .background(
                                                        when {
                                                            lockedDisabled -> Color.White.copy(alpha = 0.04f)
                                                            selected -> Color.White.copy(alpha = 0.22f)
                                                            else -> Color.White.copy(alpha = 0.08f)
                                                        },
                                                    )
                                                    .border(
                                                        0.75.dp,
                                                        when {
                                                            lockedDisabled -> Color.White.copy(alpha = 0.08f)
                                                            selected -> Color.White.copy(alpha = 0.48f)
                                                            else -> Color.White.copy(alpha = 0.14f)
                                                        },
                                                        ContinuousCapsule,
                                                    )
                                                    .clickable {
                                                        haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                                        onSelectMonitor(disp.index)
                                                    }
                                                    .padding(horizontal = 12.dp, vertical = 7.dp),
                                                contentAlignment = Alignment.Center,
                                            ) {
                                                Text(
                                                    text = if (lockedDisabled) "屏 ${disp.index + 1} · 锁" else "屏 ${disp.index + 1}",
                                                    color = when {
                                                        lockedDisabled -> Color(0xFF94A3B8).copy(alpha = 0.55f)
                                                        selected -> Color.White
                                                        else -> Color(0xFFD4D4D8)
                                                    },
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
                                                    .defaultMinSize(minHeight = 36.dp)
                                                    .clip(ContinuousCapsule)
                                                    .background(Color.White.copy(alpha = 0.08f))
                                                    .border(0.75.dp, Color.White.copy(alpha = 0.16f), ContinuousCapsule)
                                                    .clickable { onSwitchHost(host) }
                                                    .padding(horizontal = 12.dp, vertical = 7.dp),
                                                contentAlignment = Alignment.Center,
                                            ) {
                                                Text(
                                                    text = host.hostName.take(12),
                                                    color = Color(0xFFE5E7EB),
                                                    fontSize = 11.5.sp,
                                                    fontWeight = FontWeight.Medium,
                                                    maxLines = 1,
                                                )
                                            }
                                        }
                                    }
                                }
                            }

                            RemoteGlassTileSurface(
                                active = false,
                                shape = OverlayGlassCardShape16,
                                modifier = Modifier.fillMaxWidth(),
                            ) {
                                Column(modifier = Modifier.fillMaxWidth()) {
                                    val resSummary = formatDrawerResolutionSummary(panelUiState, videoWidth, videoHeight)
                                    val fpsSummary = formatDrawerFpsSummary(panelUiState, activeVideoFps)
                                    val brSummary = "${panelUiState.selectedMaxBitrate / 1000u}M"
                                    UuDrawerNavRow(
                                        icon = GlassIcons.Display,
                                        title = "显示与画质",
                                        subtitle = "$resSummary · $fpsSummary · $brSummary",
                                        onClick = { currentPage = DrawerPage.DISPLAY },
                                    )
                                    HorizontalDivider(
                                        color = Color.White.copy(alpha = 0.10f),
                                        modifier = Modifier.padding(horizontal = 12.dp),
                                    )
                                    UuDrawerNavRow(
                                        icon = GlassIcons.Sparkles,
                                        title = "系统快捷操作",
                                        subtitle = "复制/粘贴/任务管理器/截屏（也可从左侧横滑呼出）",
                                        onClick = { currentPage = DrawerPage.SHORTCUTS },
                                    )
                                    HorizontalDivider(
                                        color = Color.White.copy(alpha = 0.10f),
                                        modifier = Modifier.padding(horizontal = 12.dp),
                                    )
                                    UuDrawerNavRow(
                                        icon = GlassIcons.Settings,
                                        title = "操控、解锁与网络",
                                        subtitle = "${if (p2pEnabled) "智能直连" else "仅走中继"} · $transportLabel · 灵敏度 ${"%.1f".format(touchSettings.pointerSensitivity)}x",
                                        onClick = { currentPage = DrawerPage.CONTROL_NET },
                                    )
                                }
                            }
                        }

                        DrawerPage.DISPLAY -> {
                            UuSubPageHeader(
                                title = "显示与画质",
                                onBack = { currentPage = DrawerPage.HOME },
                                onClose = onClose,
                            )

                            Text(
                                text = if (activeVideoFps in 15..240) {
                                    "目标帧率 · 当前 ${activeVideoFps}fps · 本机最高 ${maxDisplayRefreshHz}Hz"
                                } else {
                                    "目标帧率 · 本机最高 ${maxDisplayRefreshHz}Hz"
                                },
                                color = Color(0xFFE2E8F0),
                                fontSize = 12.sp,
                                fontWeight = FontWeight.Medium,
                            )
                            Row(
                                modifier = Modifier.fillMaxWidth(),
                                horizontalArrangement = Arrangement.spacedBy(6.dp),
                            ) {
                                listOf(60, 90, 120).forEach { fps ->
                                    DrawerGlassOptionChip(
                                        label = "${fps} 帧",
                                        selected = !panelUiState.maxFpsMode && panelUiState.selectedFps == fps,
                                        onClick = {
                                            onTargetFpsChanged(fps)
                                            applyDisplayUpdate(
                                                panelUiState.copy(
                                                    selectedFps = fps,
                                                    maxFpsMode = false,
                                                )
                                            )
                                        },
                                        modifier = Modifier.weight(1f),
                                    )
                                }
                                DrawerGlassOptionChip(
                                    label = "Max",
                                    selected = panelUiState.maxFpsMode,
                                    onClick = {
                                        val targetRefresh = activeVideoFps.takeIf { it in 15..240 } ?: maxDisplayRefreshHz
                                        onTargetFpsChanged(targetRefresh)
                                        applyDisplayUpdate(panelUiState.copy(maxFpsMode = true))
                                    },
                                    modifier = Modifier.weight(1f),
                                )
                            }
                            Text(
                                text = "Max 取电脑当前屏与本机刷新率的较小值；局域网默认 Max，公网默认 60 帧",
                                color = Color(0xFFC2CFDF),
                                fontSize = 10.5.sp,
                                lineHeight = 14.sp,
                            )

                            Text("画质与码率上限", color = Color(0xFFE2E8F0), fontSize = 12.sp, fontWeight = FontWeight.Medium)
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
                                    DrawerGlassOptionChip(
                                        label = label,
                                        selected = panelUiState.selectedMaxBitrate == kbps,
                                        onClick = {
                                            val updated = panelUiState.copy(selectedMaxBitrate = kbps)
                                            onPanelUiStateChange(updated)
                                            onSendQualityConfig(
                                                FfiQualityConfig(
                                                    maxBitrateKbps = kbps,
                                                    minBitrateKbps = computePresetMinBitrateKbps(kbps),
                                                    preferCodec = updated.selectedCodec,
                                                )
                                            )
                                        },
                                        horizontalPadding = 10.dp,
                                    )
                                }
                            }

                            Text("视频编码", color = Color(0xFFE2E8F0), fontSize = 12.sp, fontWeight = FontWeight.Medium)
                            Row(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .horizontalScroll(rememberScrollState()),
                                horizontalArrangement = Arrangement.spacedBy(6.dp),
                            ) {
                                val codecOptions = if (hevcSupported) {
                                    listOf(
                                        "H.265 高效画质" to FfiVideoCodec.HEVC,
                                        "H.264 极速兼容" to FfiVideoCodec.H264,
                                    )
                                } else {
                                    listOf("H.264 极速兼容" to FfiVideoCodec.H264)
                                }
                                codecOptions.forEach { (label, codec) ->
                                    DrawerGlassOptionChip(
                                        label = label,
                                        selected = panelUiState.selectedCodec == codec,
                                        onClick = {
                                            val updated = panelUiState.copy(selectedCodec = codec)
                                            onPanelUiStateChange(updated)
                                            onSendQualityConfig(
                                                FfiQualityConfig(
                                                    maxBitrateKbps = updated.selectedMaxBitrate,
                                                    minBitrateKbps = computePresetMinBitrateKbps(updated.selectedMaxBitrate),
                                                    preferCodec = codec,
                                                )
                                            )
                                        },
                                        horizontalPadding = 10.dp,
                                    )
                                }
                            }

                            Text(
                                "分辨率（等比 GPU 缩放，不改变电脑桌面排版）",
                                color = Color(0xFFE2E8F0),
                                fontSize = 12.sp,
                                fontWeight = FontWeight.Medium,
                            )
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
                                    DrawerGlassOptionChip(
                                        label = label,
                                        selected = panelUiState.selectedWidth == dims.first && panelUiState.selectedHeight == dims.second,
                                        onClick = {
                                            applyDisplayUpdate(
                                                panelUiState.copy(
                                                    selectedWidth = dims.first,
                                                    selectedHeight = dims.second,
                                                )
                                            )
                                        },
                                        horizontalPadding = 10.dp,
                                    )
                                }
                            }

                            RemoteGlassTileSurface(
                                active = false,
                                shape = OverlayGlassCardShape14,
                                modifier = Modifier.fillMaxWidth(),
                            ) {
                                Column(
                                    modifier = Modifier
                                        .fillMaxWidth()
                                        .padding(horizontal = 12.dp, vertical = 10.dp),
                                    verticalArrangement = Arrangement.spacedBy(8.dp),
                                ) {
                                    Row(
                                        modifier = Modifier
                                            .fillMaxWidth()
                                            .clickable {
                                                applyDisplayUpdate(panelUiState.copy(privacyScreen = !panelUiState.privacyScreen))
                                            }
                                            .padding(vertical = 2.dp),
                                        horizontalArrangement = Arrangement.SpaceBetween,
                                        verticalAlignment = Alignment.CenterVertically,
                                    ) {
                                        Column(modifier = Modifier.weight(1f)) {
                                            Text("防窥黑屏", color = Color(0xFFE2E8F0), fontSize = 12.5.sp)
                                            Text("远控时隐藏被控电脑屏幕画面", color = Color(0xFF94A3B8), fontSize = 10.sp)
                                        }
                                        Spacer(Modifier.width(8.dp))
                                        LiquidGlassSwitch(
                                            checked = panelUiState.privacyScreen,
                                            onCheckedChange = { applyDisplayUpdate(panelUiState.copy(privacyScreen = it)) },
                                            darkGlass = true,
                                        )
                                    }
                                    HorizontalDivider(color = Color.White.copy(alpha = 0.12f))
                                    Row(
                                        modifier = Modifier
                                            .fillMaxWidth()
                                            .clickable { onToggleRemoteAudio(!remoteAudioEnabled) }
                                            .padding(vertical = 2.dp),
                                        horizontalArrangement = Arrangement.SpaceBetween,
                                        verticalAlignment = Alignment.CenterVertically,
                                    ) {
                                        Column(modifier = Modifier.weight(1f)) {
                                            Text("远程声音", color = Color(0xFFE2E8F0), fontSize = 12.5.sp)
                                            Text("同步播放被控电脑系统声音（Opus 低延迟）", color = Color(0xFF94A3B8), fontSize = 10.sp)
                                        }
                                        Spacer(Modifier.width(8.dp))
                                        LiquidGlassSwitch(
                                            checked = remoteAudioEnabled,
                                            onCheckedChange = onToggleRemoteAudio,
                                            darkGlass = true,
                                        )
                                    }
                                    HorizontalDivider(color = Color.White.copy(alpha = 0.12f))
                                    Row(
                                        modifier = Modifier
                                            .fillMaxWidth()
                                            .clickable {
                                                applyDisplayUpdate(panelUiState.copy(virtualDisplay = !panelUiState.virtualDisplay))
                                            }
                                            .padding(vertical = 2.dp),
                                        horizontalArrangement = Arrangement.SpaceBetween,
                                        verticalAlignment = Alignment.CenterVertically,
                                    ) {
                                        Column(modifier = Modifier.weight(1f)) {
                                            Text("虚拟显示器", color = Color(0xFFE2E8F0), fontSize = 12.5.sp)
                                            Text("熄屏/无显示器主机启用虚拟屏", color = Color(0xFF94A3B8), fontSize = 10.sp)
                                        }
                                        Spacer(Modifier.width(8.dp))
                                        LiquidGlassSwitch(
                                            checked = panelUiState.virtualDisplay,
                                            onCheckedChange = { applyDisplayUpdate(panelUiState.copy(virtualDisplay = it)) },
                                            darkGlass = true,
                                        )
                                    }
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
                                                shape = OverlayGlassCardShape12,
                                                color = Color.White.copy(alpha = 0.08f),
                                                modifier = Modifier
                                                    .weight(1f)
                                                    .height(44.dp)
                                                    .border(0.7.dp, Color.White.copy(alpha = 0.16f), OverlayGlassCardShape12)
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
                                    .clip(OverlayGlassCardShape14)
                                    .background(Color.White.copy(alpha = 0.07f))
                                    .border(0.75.dp, Color.White.copy(alpha = 0.14f), OverlayGlassCardShape14)
                                    .padding(12.dp),
                                verticalArrangement = Arrangement.spacedBy(8.dp),
                            ) {
                                Row(
                                    modifier = Modifier.fillMaxWidth(),
                                    horizontalArrangement = Arrangement.SpaceBetween,
                                ) {
                                    Text("指针灵敏度", color = Color(0xFFE5E7EB), fontSize = 12.sp)
                                    Text(
                                        "${"%.1f".format(draftPointerSensitivity)}x",
                                        color = Color.White,
                                        fontSize = 12.sp,
                                        fontWeight = FontWeight.SemiBold,
                                    )
                                }
                                LiquidSlider(
                                    value = draftPointerSensitivity,
                                    onValueChange = { next ->
                                        draftPointerSensitivity = next
                                        onPreviewTouchSettings?.invoke(touchSettings.copy(pointerSensitivity = next))
                                    },
                                    onValueChangeFinished = { final ->
                                        draftPointerSensitivity = final
                                        onUpdateTouchSettings(touchSettings.copy(pointerSensitivity = final))
                                    },
                                    valueRange = 0.5f..2.5f,
                                    backdrop = drawerControlBackdrop,
                                    darkSurface = true,
                                    glassFill = true,
                                    contentDescription = "指针灵敏度",
                                )

                                Row(
                                    modifier = Modifier.fillMaxWidth(),
                                    horizontalArrangement = Arrangement.SpaceBetween,
                                ) {
                                    Text("滚轮速度", color = Color(0xFFE5E7EB), fontSize = 12.sp)
                                    Text(
                                        "${"%.1f".format(draftScrollSpeed)}x",
                                        color = Color.White,
                                        fontSize = 12.sp,
                                        fontWeight = FontWeight.SemiBold,
                                    )
                                }
                                LiquidSlider(
                                    value = draftScrollSpeed,
                                    onValueChange = { next ->
                                        draftScrollSpeed = next
                                        onPreviewTouchSettings?.invoke(touchSettings.copy(scrollSpeed = next))
                                    },
                                    onValueChangeFinished = { final ->
                                        draftScrollSpeed = final
                                        onUpdateTouchSettings(touchSettings.copy(scrollSpeed = final))
                                    },
                                    valueRange = 0.5f..3.0f,
                                    backdrop = drawerControlBackdrop,
                                    darkSurface = true,
                                    glassFill = true,
                                    contentDescription = "滚轮速度",
                                )

                                HorizontalDivider(color = Color.White.copy(alpha = 0.12f))

                                Row(
                                    modifier = Modifier.fillMaxWidth(),
                                    horizontalArrangement = Arrangement.SpaceBetween,
                                    verticalAlignment = Alignment.CenterVertically,
                                ) {
                                    Text("自然滚动", color = Color(0xFFE2E8F0), fontSize = 12.sp)
                                    LiquidGlassSwitch(
                                        checked = touchSettings.naturalScroll,
                                        onCheckedChange = { onUpdateTouchSettings(touchSettings.copy(naturalScroll = it)) },
                                        darkGlass = true,
                                    )
                                }
                                Row(
                                    modifier = Modifier.fillMaxWidth(),
                                    horizontalArrangement = Arrangement.SpaceBetween,
                                    verticalAlignment = Alignment.CenterVertically,
                                ) {
                                    Text("放大跟随光标", color = Color(0xFFE2E8F0), fontSize = 12.sp)
                                    LiquidGlassSwitch(
                                        checked = touchSettings.cursorFollowOnZoom,
                                        onCheckedChange = { onUpdateTouchSettings(touchSettings.copy(cursorFollowOnZoom = it)) },
                                        darkGlass = true,
                                    )
                                }
                                Row(
                                    modifier = Modifier.fillMaxWidth(),
                                    horizontalArrangement = Arrangement.SpaceBetween,
                                    verticalAlignment = Alignment.CenterVertically,
                                ) {
                                    Column(modifier = Modifier.weight(1f)) {
                                        Text("传统触控板指针模式", color = Color(0xFFE2E8F0), fontSize = 12.sp)
                                        Text(
                                            "默认使用直触平板模式；仅需纯触控板时开启",
                                            color = Color(0xFF94A3B8),
                                            fontSize = 10.sp,
                                        )
                                    }
                                    Spacer(Modifier.width(8.dp))
                                    LiquidGlassSwitch(
                                        checked = inputMode == InputMode.TRACKPAD,
                                        onCheckedChange = { on ->
                                            onToggleInputMode(if (on) InputMode.TRACKPAD else InputMode.DIRECT_TOUCH)
                                        },
                                        darkGlass = true,
                                    )
                                }
                            }

                            RemoteGlassTileSurface(
                                active = false,
                                shape = OverlayGlassCardShape14,
                                modifier = Modifier.fillMaxWidth(),
                            ) {
                                Row(
                                    modifier = Modifier
                                        .fillMaxWidth()
                                        .padding(horizontal = 12.dp, vertical = 10.dp),
                                    horizontalArrangement = Arrangement.SpaceBetween,
                                    verticalAlignment = Alignment.CenterVertically,
                                ) {
                                    Row(
                                        verticalAlignment = Alignment.CenterVertically,
                                        horizontalArrangement = Arrangement.spacedBy(7.dp),
                                        modifier = Modifier.weight(1f),
                                    ) {
                                        Box(
                                            modifier = Modifier
                                                .size(8.dp)
                                                .clip(CircleShape)
                                                .background(transportColor),
                                        )
                                        Text(
                                            text = "当前链路：$transportLabel",
                                            color = Color.White,
                                            fontSize = 12.sp,
                                            fontWeight = FontWeight.SemiBold,
                                            maxLines = 1,
                                            overflow = TextOverflow.Ellipsis,
                                        )
                                    }
                                    if (effStats.directControlActive) {
                                        Box(
                                            modifier = Modifier
                                                .clip(ContinuousCapsule)
                                                .background(Color(0xFF10B981).copy(alpha = 0.22f))
                                                .border(0.6.dp, Color(0xFF34D399).copy(alpha = 0.55f), ContinuousCapsule)
                                                .padding(horizontal = 8.dp, vertical = 3.dp),
                                        ) {
                                            Text(
                                                text = "双通道直连",
                                                color = Color(0xFF34D399),
                                                fontSize = 10.sp,
                                                fontWeight = FontWeight.SemiBold,
                                                maxLines = 1,
                                            )
                                        }
                                    }
                                }
                            }

                            Text("连接模式（免断线即时切换）", color = Color(0xFFA1A1AA), fontSize = 12.sp, fontWeight = FontWeight.Medium)
                            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                                RemoteGlassTileSurface(
                                    active = p2pEnabled,
                                    accentColor = Color.White,
                                    shape = OverlayGlassCardShape14,
                                    modifier = Modifier
                                        .fillMaxWidth()
                                        .heightIn(min = 50.dp)
                                        .testTag("DrawerNetworkModeDirect")
                                        .clickable {
                                            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                            onSelectNetworkMode(true)
                                        },
                                ) {
                                    Row(
                                        modifier = Modifier
                                            .fillMaxWidth()
                                            .padding(horizontal = 12.dp, vertical = 10.dp),
                                        verticalAlignment = Alignment.CenterVertically,
                                        horizontalArrangement = Arrangement.SpaceBetween,
                                    ) {
                                        Column(modifier = Modifier.weight(1f)) {
                                            Text(
                                                text = "智能直连 (推荐)",
                                                color = Color.White,
                                                fontSize = 12.5.sp,
                                                fontWeight = FontWeight.SemiBold,
                                            )
                                            Text(
                                                text = "自动探测局域网 / IPv6 / IPv4 直连，失败无感回退中继",
                                                color = if (p2pEnabled) Color(0xFFE5E7EB) else Color(0xFFA1A1AA),
                                                fontSize = 10.sp,
                                            )
                                        }
                                    }
                                }
                                RemoteGlassTileSurface(
                                    active = !p2pEnabled,
                                    accentColor = Color.White,
                                    shape = OverlayGlassCardShape14,
                                    modifier = Modifier
                                        .fillMaxWidth()
                                        .heightIn(min = 50.dp)
                                        .testTag("DrawerNetworkModeRelay")
                                        .clickable {
                                            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                            onSelectNetworkMode(false)
                                        },
                                ) {
                                    Row(
                                        modifier = Modifier
                                            .fillMaxWidth()
                                            .padding(horizontal = 12.dp, vertical = 10.dp),
                                        verticalAlignment = Alignment.CenterVertically,
                                        horizontalArrangement = Arrangement.SpaceBetween,
                                    ) {
                                        Column(modifier = Modifier.weight(1f)) {
                                            Text(
                                                text = "仅走中继",
                                                color = Color.White,
                                                fontSize = 12.5.sp,
                                                fontWeight = FontWeight.SemiBold,
                                            )
                                            Text(
                                                text = "跳过 P2P 探测，全程走零证书 0-RTT 中继（即时生效）",
                                                color = if (!p2pEnabled) Color(0xFFE5E7EB) else Color(0xFFA1A1AA),
                                                fontSize = 10.sp,
                                            )
                                        }
                                    }
                                }
                            }

                            Text("中继协议", color = Color(0xFFA1A1AA), fontSize = 12.sp, fontWeight = FontWeight.Medium)
                            Row(
                                modifier = Modifier.fillMaxWidth(),
                                horizontalArrangement = Arrangement.spacedBy(8.dp),
                            ) {
                                val isUdpMode = transportMode == FfiTransportMode.NOISE_UDP
                                RemoteGlassTileSurface(
                                    active = !isUdpMode,
                                    accentColor = Color.White,
                                    shape = OverlayGlassCardShape14,
                                    modifier = Modifier
                                        .weight(1f)
                                        .heightIn(min = 38.dp)
                                        .testTag("DrawerRelayProtoTcp")
                                        .clickable {
                                            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                            onSetTransportMode(FfiTransportMode.AUTO)
                                        },
                                ) {
                                    Box(
                                        modifier = Modifier.fillMaxWidth().padding(vertical = 9.dp),
                                        contentAlignment = Alignment.Center,
                                    ) {
                                        Text(
                                            text = "0-RTT TCP",
                                            color = Color.White,
                                            fontSize = 12.sp,
                                            fontWeight = FontWeight.SemiBold,
                                        )
                                    }
                                }
                                RemoteGlassTileSurface(
                                    active = isUdpMode,
                                    accentColor = Color.White,
                                    shape = OverlayGlassCardShape14,
                                    modifier = Modifier
                                        .weight(1f)
                                        .heightIn(min = 38.dp)
                                        .testTag("DrawerRelayProtoUdp")
                                        .clickable {
                                            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                            onSetTransportMode(FfiTransportMode.NOISE_UDP)
                                        },
                                ) {
                                    Box(
                                        modifier = Modifier.fillMaxWidth().padding(vertical = 9.dp),
                                        contentAlignment = Alignment.Center,
                                    ) {
                                        Text(
                                            text = "0-RTT UDP",
                                            color = Color.White,
                                            fontSize = 12.sp,
                                            fontWeight = FontWeight.SemiBold,
                                        )
                                    }
                                }
                            }

                            RemoteGlassTileSurface(
                                active = false,
                                shape = OverlayGlassCardShape14,
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .clickable(onClick = onOpenUnlockPasswordDialog),
                            ) {
                                Row(
                                    modifier = Modifier
                                        .fillMaxWidth()
                                        .padding(horizontal = 12.dp, vertical = 12.dp),
                                    horizontalArrangement = Arrangement.SpaceBetween,
                                    verticalAlignment = Alignment.CenterVertically,
                                ) {
                                    Column(modifier = Modifier.weight(1f)) {
                                        Text("锁屏一键解锁密码", color = Color.White, fontSize = 12.5.sp, fontWeight = FontWeight.Medium)
                                        Text(
                                            if (hasSavedUnlockPassword) "已在本机硬件加密保存 · 点击可修改或清除" else "设置后遇到 Windows 锁屏可一键自动解锁",
                                            color = Color(0xFFA1A1AA),
                                            fontSize = 10.sp,
                                        )
                                    }
                                    Text(
                                        if (hasSavedUnlockPassword) "修改" else "设置",
                                        color = Color(0xFFE5E7EB),
                                        fontSize = 11.5.sp,
                                        fontWeight = FontWeight.SemiBold,
                                    )
                                }
                            }
                        }
                    }

                    Spacer(Modifier.height(8.dp))
                }
            }
                }
            }
        }
    }
}

@Composable
private fun DrawerGlassOptionChip(
    label: String,
    selected: Boolean,
    onClick: () -> Unit,
    modifier: Modifier = Modifier,
    horizontalPadding: Dp = 6.dp,
) {
    val shape = OverlayGlassCardShape10
    val bg = if (selected) Color.White.copy(alpha = 0.24f) else Color.White.copy(alpha = 0.08f)
    val border = if (selected) Color.White.copy(alpha = 0.62f) else Color.White.copy(alpha = 0.22f)
    val borderWidth = if (selected) 1.dp else 0.75.dp
    val textColor = if (selected) Color.White else Color(0xFFE5E7EB)
    Box(
        modifier = modifier
            .height(34.dp)
            .liquidPressScale()
            .clip(shape)
            .background(bg)
            .border(borderWidth, border, shape)
            .clickable(onClick = onClick)
            .padding(horizontal = horizontalPadding),
        contentAlignment = Alignment.Center,
    ) {
        Text(
            text = label,
            color = textColor,
            fontSize = 11.5.sp,
            fontWeight = if (selected) FontWeight.SemiBold else FontWeight.Medium,
            maxLines = 1,
            softWrap = false,
            overflow = TextOverflow.Ellipsis,
        )
    }
}
