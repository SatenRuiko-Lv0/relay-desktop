package com.remotedesktop.client.ui

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.animateOffsetAsState
import androidx.compose.animation.core.spring
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.detectDragGestures
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.ContentPaste
import androidx.compose.material.icons.filled.Keyboard
import androidx.compose.material.icons.filled.Mouse
import androidx.compose.material.icons.filled.PowerSettingsNew
import androidx.compose.material.icons.filled.Refresh
import androidx.compose.material.icons.filled.ScreenRotation
import androidx.compose.material.icons.filled.Settings
import androidx.compose.material.icons.filled.TouchApp
import androidx.compose.material.icons.filled.Tune
import androidx.compose.material.icons.filled.ZoomOutMap
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Slider
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.kyant.capsule.ContinuousCapsule
import com.remotedesktop.client.input.InputMode
import com.remotedesktop.client.input.TouchSettings
import kotlinx.coroutines.delay
import uniffi.core_client_ffi.FfiDisplayConfig
import uniffi.core_client_ffi.FfiQualityConfig
import uniffi.core_client_ffi.FfiSessionState
import uniffi.core_client_ffi.FfiSessionStats
import uniffi.core_client_ffi.FfiTransportKind
import uniffi.core_client_ffi.FfiTransportMode
import uniffi.core_client_ffi.FfiVideoCodec
import kotlin.math.roundToInt

private fun resolveActiveTransport(
    sessionState: FfiSessionState,
    stats: FfiSessionStats,
): FfiTransportKind? =
    stats.activeTransport ?: (sessionState as? FfiSessionState.Connected)?.transport

private fun isLanDirectTransport(kind: FfiTransportKind?): Boolean =
    kind == FfiTransportKind.WSS_LAN_DIRECT || kind == FfiTransportKind.QUIC_LAN_DIRECT

private fun formatTransportLabel(kind: FfiTransportKind?): String = when (kind) {
    FfiTransportKind.WSS -> "中继 WSS"
    FfiTransportKind.QUIC -> "中继 QUIC"
    FfiTransportKind.WSS_LAN_DIRECT,
    FfiTransportKind.QUIC_LAN_DIRECT -> "局域网直连"
    FfiTransportKind.MOCK -> "MOCK"
    null -> "--"
}

private fun formatShortTransportLabel(kind: FfiTransportKind?): String = when (kind) {
    FfiTransportKind.WSS -> "WSS"
    FfiTransportKind.QUIC -> "QUIC"
    FfiTransportKind.WSS_LAN_DIRECT,
    FfiTransportKind.QUIC_LAN_DIRECT -> "LAN"
    FfiTransportKind.MOCK -> "MOCK"
    null -> "--"
}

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
        is FfiSessionState.Connected -> "Connected"
    }
    Surface(
        modifier = modifier.border(0.75.dp, Color.White.copy(alpha = 0.20f), ContinuousCapsule),
        shape = ContinuousCapsule,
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
 * Ultra-minimal, 100% touch-transparent corner telemetry badge (off by default; when enabled in
 * settings, tucked cleanly in the TopStart corner—NEVER at TopCenter blocking Windows titlebars).
 */
@Composable
fun CornerTelemetryBadge(
    sessionState: FfiSessionState,
    stats: FfiSessionStats,
    inputMode: InputMode,
    modifier: Modifier = Modifier,
) {
    val activeTransport = resolveActiveTransport(sessionState, stats)
    val lanDirect = isLanDirectTransport(activeTransport)
    val transportShort = formatShortTransportLabel(activeTransport)
    val modeShort = when (inputMode) {
        InputMode.TRACKPAD -> "鼠标"
        InputMode.DIRECT_TOUCH -> "触控"
    }
    val dotColor = if (lanDirect) Color(0xFF34D399) else Color(0xFF60A5FA)

    Surface(
        modifier = modifier,
        shape = ContinuousCapsule,
        color = Color(0x7A0C1018),
    ) {
        Row(
            modifier = Modifier.padding(horizontal = 8.dp, vertical = 3.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(5.dp),
        ) {
            Box(
                modifier = Modifier
                    .size(6.dp)
                    .clip(CircleShape)
                    .background(dotColor),
            )
            Text(
                text = "$transportShort ${stats.lastRttMs}ms · ${"%.0f".format(stats.rxFps)}fps · $modeShort",
                color = if (lanDirect) Color(0xFFD1FAE5) else Color(0xFFE2E8F0),
                fontSize = 9.5.sp,
                fontWeight = FontWeight.Medium,
            )
        }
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
    val stateLabel = when (sessionState) {
        is FfiSessionState.Connected -> "Connected"
        is FfiSessionState.Connecting -> "Connecting"
        is FfiSessionState.WaitingForPeer -> "Waiting for Peer"
        is FfiSessionState.Authenticating -> "Authenticating"
        is FfiSessionState.Pairing -> "Pairing"
        is FfiSessionState.Reconnecting -> "Reconnecting (${sessionState.attempt})"
        is FfiSessionState.AuthRejected -> "Auth Rejected"
        is FfiSessionState.Replaced -> "Replaced"
        is FfiSessionState.Failed -> "Failed"
        is FfiSessionState.Disconnected -> "Disconnected"
    }
    val dotColor = when (sessionState) {
        is FfiSessionState.Connected -> Color(0xFF4CAF50)
        is FfiSessionState.Reconnecting,
        is FfiSessionState.Connecting,
        is FfiSessionState.WaitingForPeer,
        is FfiSessionState.Authenticating,
        is FfiSessionState.Pairing -> Color(0xFFFFC107)
        else -> Color(0xFFF44336)
    }
    val transportLabel = when (stats.activeTransport ?: (sessionState as? FfiSessionState.Connected)?.transport) {
        FfiTransportKind.WSS -> "WSS"
        FfiTransportKind.QUIC -> "QUIC"
        FfiTransportKind.WSS_LAN_DIRECT -> "LAN-WSS"
        FfiTransportKind.QUIC_LAN_DIRECT -> "LAN-QUIC"
        FfiTransportKind.MOCK -> "MOCK"
        null -> "--"
    }
    val modeLabel = when (inputMode) {
        InputMode.TRACKPAD -> "传统鼠标"
        InputMode.DIRECT_TOUCH -> "Win触控"
    }

    Row(
        modifier = modifier,
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        Surface(
            modifier = Modifier
                .border(0.75.dp, Color.White.copy(alpha = 0.20f), ContinuousCapsule)
                .pointerInput(Unit) {
                    awaitPointerEventScope {
                        while (true) {
                            val event = awaitPointerEvent()
                            event.changes.forEach { it.consume() }
                        }
                    }
                },
            shape = ContinuousCapsule,
            color = Color(0xBA0C1018),
            tonalElevation = 4.dp,
        ) {
            Row(
                modifier = Modifier.padding(horizontal = 10.dp, vertical = 5.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(7.dp),
            ) {
                Box(
                    modifier = Modifier
                        .size(7.dp)
                        .clip(CircleShape)
                        .background(dotColor)
                )
                // Keep exact "Connected" node text for UIAutomator verification
                Text(
                    text = stateLabel,
                    color = Color.White,
                    fontSize = 11.sp,
                    fontWeight = FontWeight.SemiBold,
                )
                Text(
                    text = "$transportLabel · ${stats.lastRttMs}ms · ${stats.rxBitrateKbps}kbps · ${"%.0f".format(stats.rxFps)}fps · $modeLabel",
                    color = Color(0xFFD0D8E8),
                    fontSize = 10.sp,
                )
            }
        }

        if (zoomScale > 1.05f) {
            ZoomResetChip(zoomScale = zoomScale, onResetZoom = onResetZoom)
        }
    }
}

@Composable
fun ZoomResetChip(
    zoomScale: Float,
    onResetZoom: () -> Unit,
    modifier: Modifier = Modifier,
) {
    Surface(
        shape = ContinuousCapsule,
        color = Color(0xDD0A84FF),
        modifier = modifier
            .border(0.75.dp, Color.White.copy(alpha = 0.28f), ContinuousCapsule)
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
    val selectedWidth: Int = 1920,
    val selectedHeight: Int = 1080,
    val selectedFps: Int = 60,
    val selectedMaxBitrate: UInt = 8000u,
    val selectedCodec: FfiVideoCodec = FfiVideoCodec.H264,
    val directCommitEnabled: Boolean = true,
)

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
    modifier: Modifier = Modifier,
) {
    // UU Remote-style 2-tier menu: Orb -> Compact Quick Capsule Bar -> Full Settings Drawer
    var quickBarExpanded by remember { mutableStateOf(false) }
    var settingsExpanded by remember { mutableStateOf(false) }
    var lastOrbInteractMs by remember { mutableLongStateOf(System.currentTimeMillis()) }
    var orbDimmed by remember { mutableStateOf(false) }
    val pressTracker = remember(keySender) { ShortcutPressTracker(keySender) }

    LaunchedEffect(lastOrbInteractMs, quickBarExpanded, settingsExpanded) {
        if (quickBarExpanded || settingsExpanded) {
            orbDimmed = false
        } else {
            orbDimmed = false
            delay(2000L)
            orbDimmed = true
        }
    }

    val orbAlpha by animateFloatAsState(
        targetValue = if (orbDimmed) 0.24f else 0.94f,
        label = "orb_alpha",
    )
    val activeTransport = resolveActiveTransport(sessionState, stats)
    val orbStatusDotColor = when {
        sessionState !is FfiSessionState.Connected -> Color(0xFFFFC107)
        isLanDirectTransport(activeTransport) -> Color(0xFF34D399)
        else -> Color(0xFF60A5FA)
    }

    DisposableEffect(settingsExpanded, keySender) {
        onDispose {
            pressTracker.releaseAll()
        }
    }

    BoxWithConstraints(modifier = modifier.fillMaxSize()) {
        val density = LocalDensity.current
        val containerW = with(density) { maxWidth.toPx() }
        val containerH = with(density) { maxHeight.toPx() }
        val orbSizeDp = 48.dp
        val orbSizePx = with(density) { orbSizeDp.toPx() }
        val marginPx = with(density) { 10.dp.toPx() }

        var rawOffset by remember {
            mutableStateOf(
                Offset(
                    x = (containerW - orbSizePx - marginPx).coerceAtLeast(marginPx),
                    y = (containerH * 0.42f).coerceAtLeast(marginPx),
                )
            )
        }
        var isDragging by remember { mutableStateOf(false) }

        LaunchedEffect(containerW, containerH) {
            val snapped = OrbLayoutHelper.snapToHorizontalEdge(
                x = rawOffset.x,
                y = rawOffset.y,
                containerWidth = containerW,
                containerHeight = containerH,
                orbSizePx = orbSizePx,
                marginPx = marginPx,
            )
            rawOffset = Offset(snapped.x, snapped.y)
        }

        val animatedOffset by animateOffsetAsState(
            targetValue = rawOffset,
            animationSpec = spring(stiffness = 600f),
            label = "orb_offset",
        )
        val displayOffset = if (isDragging) rawOffset else animatedOffset

        // Transient bottom toast (NEVER at TopCenter so Windows titlebars/tabs are never blocked!)
        AnimatedVisibility(
            visible = !bannerText.isNullOrEmpty() && !quickBarExpanded && !settingsExpanded,
            enter = fadeIn(),
            exit = fadeOut(),
            modifier = Modifier
                .align(Alignment.BottomCenter)
                .navigationBarsPadding()
                .padding(bottom = if (keyboardBarVisible) 104.dp else 18.dp),
        ) {
            Surface(
                shape = ContinuousCapsule,
                color = Color(0xCC0F172A),
                modifier = Modifier.border(0.75.dp, Color.White.copy(alpha = 0.22f), ContinuousCapsule),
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

        // Floating Quick Keyboard + Sticky Modifiers Bar
        if (keyboardBarVisible) {
            FloatingKeyboardBar(
                keySender = keySender,
                directCommitEnabled = panelUiState.directCommitEnabled,
                onClose = onToggleKeyboardBar,
                modifier = Modifier.align(Alignment.BottomCenter),
            )
        }

        // Compact Quick Capsule Bar (Wujie / UU Remote style: inline connection status + clean 2-mode switcher)
        AnimatedVisibility(
            visible = quickBarExpanded && !settingsExpanded,
            enter = fadeIn(),
            exit = fadeOut(),
            modifier = Modifier
                .align(Alignment.BottomCenter)
                .navigationBarsPadding()
                .padding(horizontal = 12.dp, vertical = if (keyboardBarVisible) 104.dp else 14.dp),
        ) {
            QuickCapsuleBar(
                sessionState = sessionState,
                stats = stats,
                inputMode = inputMode,
                keyboardBarVisible = keyboardBarVisible,
                isLandscape = isLandscape,
                zoomScale = zoomScale,
                onSelectMode = { mode ->
                    onToggleInputMode(mode)
                    quickBarExpanded = false
                },
                onToggleKeyboard = {
                    onToggleKeyboardBar()
                    quickBarExpanded = false
                },
                onToggleOrientation = {
                    onToggleOrientation()
                    quickBarExpanded = false
                },
                onResetZoom = {
                    onResetZoom()
                    quickBarExpanded = false
                },
                onOpenSettings = {
                    quickBarExpanded = false
                    settingsExpanded = true
                },
                onDisconnect = {
                    quickBarExpanded = false
                    settingsExpanded = false
                    pressTracker.releaseAll()
                    onDisconnect()
                },
                onClose = { quickBarExpanded = false },
            )
        }

        // Full Settings & Gesture Guide Drawer
        if (settingsExpanded) {
            ControlPanelOverlay(
                sessionState = sessionState,
                stats = stats,
                inputMode = inputMode,
                touchSettings = touchSettings,
                zoomScale = zoomScale,
                transportMode = transportMode,
                showConnectionHud = showConnectionHud,
                onToggleShowConnectionHud = onToggleShowConnectionHud,
                panelUiState = panelUiState,
                onPanelUiStateChange = onPanelUiStateChange,
                pressTracker = pressTracker,
                onToggleInputMode = onToggleInputMode,
                onUpdateTouchSettings = onUpdateTouchSettings,
                onResetZoom = onResetZoom,
                onSendQualityConfig = onSendQualityConfig,
                onSendDisplayConfig = onSendDisplayConfig,
                onSetTransportMode = onSetTransportMode,
                onPushClipboard = onPushClipboard,
                onRequestIdr = onRequestIdr,
                onDisconnect = {
                    settingsExpanded = false
                    quickBarExpanded = false
                    pressTracker.releaseAll()
                    onDisconnect()
                },
                onClose = {
                    pressTracker.releaseAll()
                    settingsExpanded = false
                },
                modifier = Modifier
                    .align(Alignment.BottomCenter)
                    .navigationBarsPadding()
                    .padding(12.dp),
            )
        }

        // Edge-snapping Auto-dimming Floating Orb
        Box(
            modifier = Modifier
                .offset { IntOffset(displayOffset.x.roundToInt(), displayOffset.y.roundToInt()) }
                .size(orbSizeDp)
                .alpha(orbAlpha)
                .clip(CircleShape)
                .background(if (quickBarExpanded || settingsExpanded) Color(0xE62563EB) else Color(0xCC1E293B))
                .border(1.5.dp, Color(0xBB60A5FA), CircleShape)
                .semantics { contentDescription = "FloatingOrb" }
                .pointerInput(containerW, containerH) {
                    detectTapGestures(
                        onTap = {
                            lastOrbInteractMs = System.currentTimeMillis()
                            if (settingsExpanded) {
                                pressTracker.releaseAll()
                                settingsExpanded = false
                            } else {
                                quickBarExpanded = !quickBarExpanded
                            }
                        }
                    )
                }
                .pointerInput(containerW, containerH) {
                    detectDragGestures(
                        onDragStart = {
                            isDragging = true
                            lastOrbInteractMs = System.currentTimeMillis()
                        },
                        onDragCancel = {
                            isDragging = false
                            lastOrbInteractMs = System.currentTimeMillis()
                            val snapped = OrbLayoutHelper.snapToHorizontalEdge(
                                rawOffset.x, rawOffset.y, containerW, containerH, orbSizePx, marginPx
                            )
                            rawOffset = Offset(snapped.x, snapped.y)
                        },
                        onDragEnd = {
                            isDragging = false
                            lastOrbInteractMs = System.currentTimeMillis()
                            val snapped = OrbLayoutHelper.snapToHorizontalEdge(
                                rawOffset.x, rawOffset.y, containerW, containerH, orbSizePx, marginPx
                            )
                            rawOffset = Offset(snapped.x, snapped.y)
                        },
                        onDrag = { change, dragAmount ->
                            change.consume()
                            val clamped = OrbLayoutHelper.clampToBounds(
                                x = rawOffset.x + dragAmount.x,
                                y = rawOffset.y + dragAmount.y,
                                containerWidth = containerW,
                                containerHeight = containerH,
                                orbSizePx = orbSizePx,
                                marginPx = marginPx,
                            )
                            rawOffset = Offset(clamped.x, clamped.y)
                        }
                    )
                },
            contentAlignment = Alignment.Center,
        ) {
            Icon(
                imageVector = if (quickBarExpanded || settingsExpanded) Icons.Default.Close else Icons.Default.Tune,
                contentDescription = null,
                tint = Color.White,
                modifier = Modifier.size(21.dp),
            )
            // Subtle connection status indicator dot (emerald = LAN direct, sky = relay, amber = reconnecting)
            Box(
                modifier = Modifier
                    .align(Alignment.TopEnd)
                    .padding(top = 7.dp, end = 7.dp)
                    .size(7.dp)
                    .clip(CircleShape)
                    .background(orbStatusDotColor),
            )
        }
    }
}

@Composable
private fun QuickCapsuleBar(
    sessionState: FfiSessionState,
    stats: FfiSessionStats,
    inputMode: InputMode,
    keyboardBarVisible: Boolean,
    isLandscape: Boolean,
    zoomScale: Float,
    onSelectMode: (InputMode) -> Unit,
    onToggleKeyboard: () -> Unit,
    onToggleOrientation: () -> Unit,
    onResetZoom: () -> Unit,
    onOpenSettings: () -> Unit,
    onDisconnect: () -> Unit,
    onClose: () -> Unit,
) {
    val activeTransport = resolveActiveTransport(sessionState, stats)
    val lanDirect = isLanDirectTransport(activeTransport)
    val transportLabel = formatTransportLabel(activeTransport)
    val statusDotColor = when {
        sessionState !is FfiSessionState.Connected -> Color(0xFFFFC107)
        lanDirect -> Color(0xFF34D399)
        else -> Color(0xFF60A5FA)
    }
    val bitrateText = if (stats.rxBitrateKbps >= 1000u) {
        "${"%.1f".format(stats.rxBitrateKbps.toFloat() / 1000f)}Mbps"
    } else {
        "${stats.rxBitrateKbps}kbps"
    }

    Column(
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        // Inline status summary pill shown ONLY when the user opens the floating ball menu
        Surface(
            shape = ContinuousCapsule,
            color = Color(0xD80C1018),
            modifier = Modifier.border(
                0.75.dp,
                if (lanDirect) Color(0x8034D399) else Color.White.copy(alpha = 0.20f),
                ContinuousCapsule,
            ),
        ) {
            Row(
                modifier = Modifier.padding(horizontal = 11.dp, vertical = 4.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                Box(
                    modifier = Modifier
                        .size(7.dp)
                        .clip(CircleShape)
                        .background(statusDotColor),
                )
                Text(
                    text = "$transportLabel · ${stats.lastRttMs}ms · ${"%.0f".format(stats.rxFps)}fps · $bitrateText",
                    color = if (lanDirect) Color(0xFFA7F3D0) else Color(0xFFE2E8F0),
                    fontSize = 10.5.sp,
                    fontWeight = FontWeight.Medium,
                )
            }
        }

        Surface(
            shape = ContinuousCapsule,
            color = Color(0xE00C1018),
            tonalElevation = 8.dp,
            modifier = Modifier
                .border(0.9.dp, Color.White.copy(alpha = 0.22f), ContinuousCapsule)
                .pointerInput(Unit) {
                    awaitPointerEventScope {
                        while (true) {
                            val ev = awaitPointerEvent()
                            ev.changes.forEach { it.consume() }
                        }
                    }
                },
        ) {
            Row(
                modifier = Modifier
                    .horizontalScroll(rememberScrollState())
                    .padding(horizontal = 8.dp, vertical = 6.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(4.dp),
            ) {
                QuickActionButton(
                    icon = Icons.Default.Mouse,
                    label = "传统鼠标",
                    active = inputMode == InputMode.TRACKPAD,
                    onClick = { onSelectMode(InputMode.TRACKPAD) },
                )
                QuickActionButton(
                    icon = Icons.Default.TouchApp,
                    label = "Win 触控",
                    active = inputMode == InputMode.DIRECT_TOUCH,
                    onClick = { onSelectMode(InputMode.DIRECT_TOUCH) },
                )
                QuickActionButton(
                    icon = Icons.Default.Keyboard,
                    label = "键盘",
                    active = keyboardBarVisible,
                    onClick = onToggleKeyboard,
                )
                QuickActionButton(
                    icon = Icons.Default.ScreenRotation,
                    label = if (isLandscape) "切竖屏" else "切横屏",
                    active = isLandscape,
                    onClick = onToggleOrientation,
                )
                if (zoomScale > 1.05f) {
                    QuickActionButton(
                        icon = Icons.Default.ZoomOutMap,
                        label = "1:1",
                        active = true,
                        onClick = onResetZoom,
                    )
                }
                QuickActionButton(
                    icon = Icons.Default.Settings,
                    label = "设置",
                    active = false,
                    onClick = onOpenSettings,
                )
                QuickActionButton(
                    icon = Icons.Default.PowerSettingsNew,
                    label = "断开",
                    active = false,
                    onClick = onDisconnect,
                )
                QuickActionButton(
                    icon = Icons.Default.Close,
                    label = "收起",
                    active = false,
                    onClick = onClose,
                )
            }
        }
    }
}

@Composable
private fun QuickActionButton(
    icon: ImageVector,
    label: String,
    active: Boolean,
    onClick: () -> Unit,
) {
    Column(
        modifier = Modifier
            .clip(RoundedCornerShape(14.dp))
            .background(if (active) Color(0xCC2563EB) else Color.Transparent)
            .clickable(onClick = onClick)
            .padding(horizontal = 10.dp, vertical = 6.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.spacedBy(2.dp),
    ) {
        Icon(
            imageVector = icon,
            contentDescription = label,
            tint = if (active) Color.White else Color(0xFFCBD5E1),
            modifier = Modifier.size(18.dp),
        )
        Text(
            text = label,
            color = if (active) Color.White else Color(0xFFCBD5E1),
            fontSize = 10.sp,
            fontWeight = if (active) FontWeight.SemiBold else FontWeight.Normal,
        )
    }
}

@Composable
private fun ControlPanelOverlay(
    sessionState: FfiSessionState,
    stats: FfiSessionStats,
    inputMode: InputMode,
    touchSettings: TouchSettings,
    zoomScale: Float,
    transportMode: FfiTransportMode,
    showConnectionHud: Boolean,
    onToggleShowConnectionHud: (Boolean) -> Unit,
    panelUiState: ControlPanelUiState,
    onPanelUiStateChange: (ControlPanelUiState) -> Unit,
    pressTracker: ShortcutPressTracker,
    onToggleInputMode: (InputMode) -> Unit,
    onUpdateTouchSettings: (TouchSettings) -> Unit,
    onResetZoom: () -> Unit,
    onSendQualityConfig: (FfiQualityConfig) -> Unit,
    onSendDisplayConfig: (FfiDisplayConfig) -> Unit,
    onSetTransportMode: (FfiTransportMode) -> Unit,
    onPushClipboard: () -> Unit,
    onRequestIdr: () -> Unit,
    onDisconnect: () -> Unit,
    onClose: () -> Unit,
    modifier: Modifier = Modifier,
) {
    Surface(
        modifier = modifier
            .widthIn(max = 560.dp)
            .fillMaxWidth()
            .pointerInput(Unit) {
                awaitPointerEventScope {
                    while (true) {
                        val event = awaitPointerEvent()
                        event.changes.forEach { it.consume() }
                    }
                }
            },
        shape = RoundedCornerShape(18.dp),
        color = Color(0xF0111827),
        tonalElevation = 8.dp,
    ) {
        Column(
            modifier = Modifier
                .padding(14.dp)
                .verticalScroll(rememberScrollState()),
            verticalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            // Header row + inline connection status summary (lives here & in QuickCapsuleBar, never blocking screen top!)
            val activeTransport = resolveActiveTransport(sessionState, stats)
            val lanDirect = isLanDirectTransport(activeTransport)
            val transportLabel = formatTransportLabel(activeTransport)
            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.SpaceBetween,
            ) {
                Column {
                    Text(
                        text = "远控设置中心",
                        color = Color.White,
                        fontSize = 15.sp,
                        fontWeight = FontWeight.Bold,
                    )
                    Text(
                        text = "$transportLabel · ${stats.lastRttMs}ms · ${stats.rxBitrateKbps}kbps · ${"%.0f".format(stats.rxFps)}fps",
                        color = if (lanDirect) Color(0xFF34D399) else Color(0xFF94A3B8),
                        fontSize = 11.sp,
                    )
                }
                Row(horizontalArrangement = Arrangement.spacedBy(6.dp), verticalAlignment = Alignment.CenterVertically) {
                    OutlinedButton(onClick = onResetZoom) {
                        Icon(Icons.Default.ZoomOutMap, contentDescription = null, modifier = Modifier.size(15.dp))
                        Spacer(Modifier.size(4.dp))
                        Text("${"%.1f".format(zoomScale)}x")
                    }
                    IconButton(onClick = onClose) {
                        Icon(Icons.Default.Close, contentDescription = "Close Panel", tint = Color.White)
                    }
                }
            }

            // 1. 操控模式 & 手势速查卡
            Text("控制方案", color = Color(0xFF9CA3AF), fontSize = 12.sp)
            Row(
                modifier = Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()),
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                FilterChip(
                    selected = inputMode == InputMode.TRACKPAD,
                    onClick = { onToggleInputMode(InputMode.TRACKPAD) },
                    label = { Text("传统鼠标") },
                    leadingIcon = { Icon(Icons.Default.Mouse, contentDescription = null, modifier = Modifier.size(16.dp)) },
                )
                FilterChip(
                    selected = inputMode == InputMode.DIRECT_TOUCH,
                    onClick = { onToggleInputMode(InputMode.DIRECT_TOUCH) },
                    label = { Text("Win 触控") },
                    leadingIcon = { Icon(Icons.Default.TouchApp, contentDescription = null, modifier = Modifier.size(16.dp)) },
                )
            }

            // Compact gesture cheat sheet for current mode
            Surface(
                shape = RoundedCornerShape(10.dp),
                color = Color(0xFF1E293B),
                modifier = Modifier.fillMaxWidth(),
            ) {
                val guideText = when (inputMode) {
                    InputMode.TRACKPAD ->
                        "单指滑移指针 · 单指轻点左键 · 双击按住/长按拖动左键拖拽\n" +
                            "长按松手 / 双指轻点右键 · 双指滑动滚轮 · 双指捏合缩放 · 三指轻点呼出键盘"
                    InputMode.DIRECT_TOUCH ->
                        "1:1 直通 Windows 原生多点触控：轻点、滑动滚动、长按右键、双指缩放均由 Windows 原生响应"
                }
                Text(
                    text = guideText,
                    color = Color(0xFFCBD5E1),
                    fontSize = 11.sp,
                    lineHeight = 16.sp,
                    modifier = Modifier.padding(10.dp),
                )
            }

            // 2. 操控手感参数（灵敏度 / 滚轮 / 放大自动跟指针）
            Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Text("指针灵敏度", color = Color.White, fontSize = 12.sp)
                    Text("${"%.1f".format(touchSettings.pointerSensitivity)}x", color = Color(0xFF60A5FA), fontSize = 12.sp)
                }
                Slider(
                    value = touchSettings.pointerSensitivity,
                    onValueChange = { onUpdateTouchSettings(touchSettings.copy(pointerSensitivity = it)) },
                    valueRange = 0.5f..2.5f,
                    modifier = Modifier.height(28.dp),
                )

                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Text("滚轮速度", color = Color.White, fontSize = 12.sp)
                    Text("${"%.1f".format(touchSettings.scrollSpeed)}x", color = Color(0xFF60A5FA), fontSize = 12.sp)
                }
                Slider(
                    value = touchSettings.scrollSpeed,
                    onValueChange = { onUpdateTouchSettings(touchSettings.copy(scrollSpeed = it)) },
                    valueRange = 0.5f..3.0f,
                    modifier = Modifier.height(28.dp),
                )

                Row(
                    modifier = Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()),
                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Text("自然滚动", color = Color.White, fontSize = 12.sp)
                        Spacer(Modifier.size(4.dp))
                        Switch(
                            checked = touchSettings.naturalScroll,
                            onCheckedChange = { onUpdateTouchSettings(touchSettings.copy(naturalScroll = it)) },
                        )
                    }
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Text("放大跟随光标", color = Color.White, fontSize = 12.sp)
                        Spacer(Modifier.size(4.dp))
                        Switch(
                            checked = touchSettings.cursorFollowOnZoom,
                            onCheckedChange = { onUpdateTouchSettings(touchSettings.copy(cursorFollowOnZoom = it)) },
                        )
                    }
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Text("左上角角标", color = Color.White, fontSize = 12.sp)
                        Spacer(Modifier.size(4.dp))
                        Switch(
                            checked = showConnectionHud,
                            onCheckedChange = onToggleShowConnectionHud,
                        )
                    }
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Text("中文自动上屏", color = Color.White, fontSize = 12.sp)
                        Spacer(Modifier.size(4.dp))
                        Switch(
                            checked = panelUiState.directCommitEnabled,
                            onCheckedChange = { onPanelUiStateChange(panelUiState.copy(directCommitEnabled = it)) },
                        )
                    }
                }
            }

            HorizontalDivider(color = Color(0xFF2D3748))

            // 3. 常用快捷键 + 剪贴板 / 刷新 / 断开
            Text("常用操作与快捷键", color = Color(0xFF9CA3AF), fontSize = 12.sp)
            Row(
                modifier = Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()),
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                ShortcutCatalog.defaultShortcuts.forEach { shortcut ->
                    Surface(
                        shape = RoundedCornerShape(10.dp),
                        color = Color(0xFF1F2937),
                        modifier = Modifier.pointerInput(shortcut.id) {
                            awaitPointerEventScope {
                                while (true) {
                                    val event = awaitPointerEvent()
                                    val anyPressed = event.changes.any { it.pressed }
                                    if (anyPressed) {
                                        pressTracker.onPress(shortcut)
                                    } else {
                                        pressTracker.onRelease(shortcut)
                                    }
                                }
                            }
                        },
                    ) {
                        Text(
                            text = shortcut.label,
                            color = Color.White,
                            fontSize = 12.sp,
                            modifier = Modifier.padding(horizontal = 12.dp, vertical = 8.dp),
                        )
                    }
                }
            }

            HorizontalDivider(color = Color(0xFF2D3748))

            // 4. 画质与传输通道
            Text("画质与网络通道", color = Color(0xFF9CA3AF), fontSize = 12.sp)
            Row(
                modifier = Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()),
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                listOf(
                    "1.5M" to 1500u,
                    "4M" to 4000u,
                    "8M" to 8000u,
                    "15M" to 15000u,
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
                        label = { Text(label) },
                    )
                }
                FfiTransportMode.entries.forEach { mode ->
                    FilterChip(
                        selected = transportMode == mode,
                        onClick = { onSetTransportMode(mode) },
                        label = {
                            Text(
                                when (mode) {
                                    FfiTransportMode.AUTO -> "智能"
                                    FfiTransportMode.FORCE_WSS -> "仅WSS"
                                    FfiTransportMode.FORCE_QUIC -> "仅QUIC"
                                }
                            )
                        },
                    )
                }
            }

            // 5. 分辨率 / 防窥 / 虚拟屏
            Text("显示与防窥", color = Color(0xFF9CA3AF), fontSize = 12.sp)
            Row(
                modifier = Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()),
                horizontalArrangement = Arrangement.spacedBy(6.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                listOf(
                    "原生" to (0 to 0),
                    "1080p" to (1920 to 1080),
                    "720p" to (1280 to 720),
                ).forEach { (label, dims) ->
                    FilterChip(
                        selected = panelUiState.selectedWidth == dims.first && panelUiState.selectedHeight == dims.second,
                        onClick = {
                            val updated = panelUiState.copy(
                                selectedWidth = dims.first,
                                selectedHeight = dims.second,
                            )
                            onPanelUiStateChange(updated)
                            onSendDisplayConfig(
                                FfiDisplayConfig(
                                    targetWidth = updated.selectedWidth.toUShort(),
                                    targetHeight = updated.selectedHeight.toUShort(),
                                    fps = updated.selectedFps.toUByte(),
                                    privacyScreen = updated.privacyScreen,
                                    virtualDisplay = updated.virtualDisplay,
                                )
                            )
                        },
                        label = { Text(label) },
                    )
                }
                Text("防窥黑屏", color = Color.White, fontSize = 12.sp)
                Switch(
                    checked = panelUiState.privacyScreen,
                    onCheckedChange = { enabled ->
                        val updated = panelUiState.copy(privacyScreen = enabled)
                        onPanelUiStateChange(updated)
                        onSendDisplayConfig(
                            FfiDisplayConfig(
                                targetWidth = updated.selectedWidth.toUShort(),
                                targetHeight = updated.selectedHeight.toUShort(),
                                fps = updated.selectedFps.toUByte(),
                                privacyScreen = enabled,
                                virtualDisplay = updated.virtualDisplay,
                            )
                        )
                    }
                )
                Text("虚拟屏", color = Color.White, fontSize = 12.sp)
                Switch(
                    checked = panelUiState.virtualDisplay,
                    onCheckedChange = { enabled ->
                        val updated = panelUiState.copy(virtualDisplay = enabled)
                        onPanelUiStateChange(updated)
                        onSendDisplayConfig(
                            FfiDisplayConfig(
                                targetWidth = updated.selectedWidth.toUShort(),
                                targetHeight = updated.selectedHeight.toUShort(),
                                fps = updated.selectedFps.toUByte(),
                                privacyScreen = updated.privacyScreen,
                                virtualDisplay = enabled,
                            )
                        )
                    }
                )
            }

            // 6. 工具与断开
            Row(
                modifier = Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()),
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                OutlinedButton(onClick = onPushClipboard) {
                    Icon(Icons.Default.ContentPaste, contentDescription = null, modifier = Modifier.size(16.dp))
                    Spacer(Modifier.size(4.dp))
                    Text("同步剪贴板")
                }
                OutlinedButton(onClick = onRequestIdr) {
                    Icon(Icons.Default.Refresh, contentDescription = null, modifier = Modifier.size(16.dp))
                    Spacer(Modifier.size(4.dp))
                    Text("刷新画面")
                }
                Button(
                    onClick = onDisconnect,
                    colors = ButtonDefaults.buttonColors(containerColor = Color(0xFFB91C1C)),
                ) {
                    Icon(Icons.Default.PowerSettingsNew, contentDescription = null, modifier = Modifier.size(16.dp))
                    Spacer(Modifier.size(4.dp))
                    Text("断开连接")
                }
            }
        }
    }
}
