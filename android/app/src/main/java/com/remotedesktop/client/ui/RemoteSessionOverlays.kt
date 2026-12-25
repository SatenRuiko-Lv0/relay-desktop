package com.remotedesktop.client.ui

import android.os.SystemClock
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.spring
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.detectHorizontalDragGestures
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.interaction.collectIsPressedAsState
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.Icon
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Shadow
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.PlatformTextStyle
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.kyant.capsule.ContinuousCapsule
import com.remotedesktop.client.input.InputMode
import com.remotedesktop.client.ui.icons.GlassIcons
import com.remotedesktop.client.ui.liquid.LiquidGlassActionButton
import com.remotedesktop.client.ui.liquid.LiquidGlassDialog
import com.remotedesktop.client.ui.liquid.LiquidGlassTextField
import com.remotedesktop.client.ui.liquid.RemoteLiquidGlassSurface
import com.remotedesktop.client.ui.liquid.liquidPressScale
import kotlinx.coroutines.delay
import uniffi.core_client_ffi.FfiDirectPathKind
import uniffi.core_client_ffi.FfiHostLockState
import uniffi.core_client_ffi.FfiSessionState
import uniffi.core_client_ffi.FfiSessionStats

private val TelemetryShadow = Shadow(color = Color.Black, offset = Offset(0.5f, 0.5f), blurRadius = 2f)

private val TelemetryMonoStyle = TextStyle(
    fontFamily = FontFamily.Monospace,
    fontSize = 8.5.sp,
    lineHeight = 11.sp,
    color = Color(0xE8F1F5F9),
    shadow = TelemetryShadow,
)

private val TelemetryMonoGreenBoldStyle = TelemetryMonoStyle.copy(
    color = Color(0xFF34D399),
    fontWeight = FontWeight.SemiBold,
)

private val TelemetryMonoCyanBoldStyle = TelemetryMonoStyle.copy(
    color = Color(0xFF22D3EE),
    fontWeight = FontWeight.SemiBold,
)

private val TelemetryMonoSkyStyle = TelemetryMonoStyle.copy(
    color = Color(0xFF60A5FA),
    fontWeight = FontWeight.Medium,
)

private val TelemetryMonoRedStyle = TelemetryMonoStyle.copy(color = Color(0xFFF87171))
private val TelemetryMonoGreenStyle = TelemetryMonoStyle.copy(color = Color(0xFF4ADE80))
private val TelemetryMonoAmberStyle = TelemetryMonoStyle.copy(color = Color(0xFFFBBF24))
private val TelemetryMonoNeutralStyle = TelemetryMonoStyle.copy(color = Color(0xFFE2E8F0))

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
    sessionConnectedAtElapsedMs: Long = 0L,
    modifier: Modifier = Modifier,
) {
    val activeTransport = resolveActiveTransport(sessionState, stats)
    val directActive = isDirectPathActive(stats, activeTransport)
    val isConnected = sessionState is FfiSessionState.Connected
    var elapsedSec by remember(sessionConnectedAtElapsedMs) {
        mutableLongStateOf(
            if (isConnected && sessionConnectedAtElapsedMs > 0L) {
                ((SystemClock.elapsedRealtime() - sessionConnectedAtElapsedMs) / 1000L).coerceAtLeast(0L)
            } else {
                0L
            },
        )
    }

    LaunchedEffect(isConnected, sessionConnectedAtElapsedMs) {
        if (isConnected) {
            val baseElapsedMs = if (sessionConnectedAtElapsedMs > 0L) {
                sessionConnectedAtElapsedMs
            } else {
                SystemClock.elapsedRealtime()
            }
            while (true) {
                elapsedSec = ((SystemClock.elapsedRealtime() - baseElapsedMs) / 1000L).coerceAtLeast(0L)
                delay(1000L)
            }
        } else {
            elapsedSec = 0L
        }
    }

    val rttMs = resolveDisplayRttMs(stats)
    val rttStyle = when {
        renderStalled || excessRttMs >= 150L || rttMs >= 500L -> TelemetryMonoRedStyle
        rttMs == 0L -> TelemetryMonoNeutralStyle
        directActive || rttMs <= 80L || excessRttMs < 60L -> TelemetryMonoGreenStyle
        else -> TelemetryMonoAmberStyle
    }
    val transportStyle = when (stats.directPath) {
        FfiDirectPathKind.LAN_DIRECT -> TelemetryMonoGreenBoldStyle
        FfiDirectPathKind.P2P_IPV6,
        FfiDirectPathKind.P2P_IPV4 -> TelemetryMonoCyanBoldStyle
        FfiDirectPathKind.NONE -> when {
            isLanDirectTransport(activeTransport) -> TelemetryMonoGreenBoldStyle
            activeTransport != null -> TelemetryMonoSkyStyle
            else -> TelemetryMonoStyle
        }
    }
    val displayFps = renderedFps ?: stats.rxFps

    RemoteLiquidGlassSurface(
        shape = OverlayGlassCardShape10,
        alphaScale = 0.72f,
        borderWidth = 0.75.dp,
        shadowElevation = 4.dp,
        modifier = modifier,
    ) {
        Column(
            modifier = Modifier.padding(horizontal = 5.dp, vertical = 3.5.dp),
            verticalArrangement = Arrangement.spacedBy(0.5.dp),
        ) {
            Text(text = formatDurationHms(elapsedSec), style = TelemetryMonoStyle, maxLines = 1, overflow = TextOverflow.Clip)
            Text(
                text = formatShortTransportLabel(activeTransport, stats.directPath),
                style = transportStyle,
                maxLines = 1,
                overflow = TextOverflow.Clip,
            )
            Text(text = "${"%.0f".format(displayFps)} fps", style = TelemetryMonoStyle, maxLines = 1)
            Text(text = formatBitrate(stats.rxBitrateKbps), style = TelemetryMonoStyle, maxLines = 1)
            Text(text = "${rttMs}ms", style = rttStyle, maxLines = 1)
            Text(text = "${videoHeight}P", style = TelemetryMonoStyle, maxLines = 1)
        }
    }
}

/**
 * Persistent Liquid Glass monitor pill positioned at the top-left edge:
 * - Single monitor (`displays.size <= 1`): calm non-clickable status pill (`屏1/1`).
 * - Multiple monitors (`displays.size > 1`) while host is locked: locked/disabled pill invoking
 *   [onLockedBlocked] instead of switching away from the unlock screen.
 * - Multiple monitors (`displays.size > 1`) unlocked: interactive Q-elastic Liquid Glass switcher.
 */
@Composable
fun LeftMonitorSwitchPill(
    displays: List<RemoteDisplayInfo>,
    activeMonitorIndex: Int,
    onCycleMonitor: () -> Unit,
    modifier: Modifier = Modifier,
    isHostLocked: Boolean = false,
    onLockedBlocked: () -> Unit = {},
) {
    val total = displays.size.coerceAtLeast(1)
    val current = activeMonitorIndex.coerceIn(0, total - 1) + 1
    val canSwitch = total > 1 && !isHostLocked
    val isLockedBlocked = total > 1 && isHostLocked
    val hasTapAction = total > 1
    val haptic = LocalHapticFeedback.current
    val interactionSource = remember { MutableInteractionSource() }
    val pressed by interactionSource.collectIsPressedAsState()
    val pressScale by animateFloatAsState(
        targetValue = if (canSwitch && pressed) 0.92f else 1f,
        animationSpec = spring(dampingRatio = 0.42f, stiffness = 420f),
        label = "monitorPillBounce",
    )

    RemoteLiquidGlassSurface(
        shape = OverlayGlassCardShape15,
        alphaScale = when {
            canSwitch -> 0.88f
            isLockedBlocked -> 0.62f
            else -> 0.66f
        },
        modifier = modifier
            .width(54.dp)
            .graphicsLayer {
                scaleX = pressScale
                scaleY = pressScale
            }
            .testTag("LeftMonitorSwitchPill")
            .semantics {
                contentDescription = when {
                    isLockedBlocked -> "锁屏状态下仅支持在解锁屏操作"
                    canSwitch -> "切换显示器"
                    else -> "当前单显示器 屏1/1"
                }
            }
            .then(
                if (hasTapAction) {
                    Modifier.clickable(
                        interactionSource = interactionSource,
                        indication = null,
                    ) {
                        haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                        if (isLockedBlocked) {
                            onLockedBlocked()
                        } else {
                            onCycleMonitor()
                        }
                    }
                } else {
                    Modifier
                }
            ),
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .padding(vertical = 6.dp, horizontal = 3.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.spacedBy(2.dp),
        ) {
            Icon(
                imageVector = if (isLockedBlocked) GlassIcons.Lock else GlassIcons.DisplayMulti,
                contentDescription = null,
                tint = when {
                    canSwitch -> Color.White
                    isLockedBlocked -> Color(0xFFFBBF24)
                    else -> Color(0xFFA1A1AA)
                },
                modifier = Modifier.size(16.dp),
            )
            Text(
                text = "屏$current/$total",
                color = if (canSwitch) Color.White else Color(0xFFD4D4D8),
                fontSize = 9.sp,
                lineHeight = 11.sp,
                style = TextStyle(platformStyle = PlatformTextStyle(includeFontPadding = false)),
                fontWeight = FontWeight.SemiBold,
                maxLines = 1,
                overflow = TextOverflow.Clip,
            )
        }
    }
}

/**
 * Matching Liquid Glass `更多` quick-actions pill stacked directly below [LeftMonitorSwitchPill].
 * Supports both tap and rightward swipe to slide out the 2-column quick-shortcut rail.
 */
@Composable
fun LeftMoreQuickPill(
    onOpenQuickRail: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val haptic = LocalHapticFeedback.current
    val density = LocalDensity.current
    val swipeOpenThresholdPx = with(density) { 20.dp.toPx() }
    val interactionSource = remember { MutableInteractionSource() }
    val pressed by interactionSource.collectIsPressedAsState()
    val pressScale by animateFloatAsState(
        targetValue = if (pressed) 0.92f else 1f,
        animationSpec = spring(dampingRatio = 0.42f, stiffness = 420f),
        label = "morePillBounce",
    )
    var dragAccumPx by remember { mutableFloatStateOf(0f) }

    RemoteLiquidGlassSurface(
        shape = OverlayGlassCardShape15,
        alphaScale = 0.88f,
        modifier = modifier
            .width(54.dp)
            .graphicsLayer {
                scaleX = pressScale
                scaleY = pressScale
            }
            .testTag("LeftMoreQuickPill")
            .semantics { contentDescription = "展开左侧快捷栏" }
            .clickable(
                interactionSource = interactionSource,
                indication = null,
            ) {
                haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                onOpenQuickRail()
            }
            .pointerInput(swipeOpenThresholdPx) {
                detectHorizontalDragGestures(
                    onDragStart = { dragAccumPx = 0f },
                    onHorizontalDrag = { _, dragAmount ->
                        dragAccumPx += dragAmount
                        if (dragAccumPx >= swipeOpenThresholdPx) {
                            dragAccumPx = 0f
                            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                            onOpenQuickRail()
                        }
                    },
                    onDragEnd = { dragAccumPx = 0f },
                    onDragCancel = { dragAccumPx = 0f },
                )
            },
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .padding(vertical = 6.dp, horizontal = 3.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.spacedBy(2.dp),
        ) {
            Icon(
                imageVector = GlassIcons.MoreHoriz,
                contentDescription = null,
                tint = Color.White,
                modifier = Modifier.size(16.dp),
            )
            Text(
                text = "更多",
                color = Color.White,
                fontSize = 9.sp,
                lineHeight = 11.sp,
                style = TextStyle(platformStyle = PlatformTextStyle(includeFontPadding = false)),
                fontWeight = FontWeight.SemiBold,
                maxLines = 1,
                overflow = TextOverflow.Clip,
            )
        }
    }
}

/**
 * Integrated Bottom-Center Liquid Glass Split Capsule (`[ 🔓 一键解锁电脑 | ⚙ ]`) shown automatically
 * when the Windows host is on the Lock Screen (`hostLockState.locked == true`). Disappears
 * immediately the instant Windows unlocks.
 */
@Composable
fun LockScreenUnlockOverlay(
    hostLockState: FfiHostLockState,
    hasSavedPassword: Boolean,
    isUnlocking: Boolean,
    onOneTapUnlock: () -> Unit,
    onEditPassword: () -> Unit,
    modifier: Modifier = Modifier,
    suppressStatusHint: Boolean = false,
    onServiceNotReadyClick: (() -> Unit)? = null,
) {
    AnimatedVisibility(
        visible = hostLockState.locked,
        enter = fadeIn(tween(180)),
        exit = fadeOut(tween(150)),
        modifier = modifier,
    ) {
        Column(
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.spacedBy(6.dp),
            modifier = Modifier
                .widthIn(max = 336.dp)
                .testTag("LockScreenUnlockOverlay"),
        ) {
            if (!hostLockState.serviceReady) {
                RemoteLiquidGlassSurface(
                    shape = ContinuousCapsule,
                    alphaScale = 0.84f,
                ) {
                    Text(
                        text = "需在电脑端开启系统增强服务以支持一键解锁",
                        color = Color(0xFFE2E8F0),
                        fontSize = 11.sp,
                        fontWeight = FontWeight.Medium,
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                        modifier = Modifier.padding(horizontal = 12.dp, vertical = 5.dp),
                    )
                }
            } else if (!suppressStatusHint && !hostLockState.statusHint.isNullOrBlank()) {
                RemoteLiquidGlassSurface(
                    shape = ContinuousCapsule,
                    alphaScale = 0.85f,
                ) {
                    Text(
                        text = hostLockState.statusHint.orEmpty(),
                        color = Color(0xFFFDE68A),
                        fontSize = 11.5.sp,
                        fontWeight = FontWeight.Medium,
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                        modifier = Modifier.padding(horizontal = 14.dp, vertical = 6.dp),
                    )
                }
            }

            RemoteLiquidGlassSurface(
                shape = ContinuousCapsule,
                alphaScale = 0.94f,
            ) {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Row(
                        modifier = Modifier
                            .weight(1f, fill = false)
                            .liquidPressScale(enabled = !isUnlocking)
                            .testTag("UnlockComputerButton")
                            .clickable(enabled = !isUnlocking) {
                                if (hostLockState.serviceReady) {
                                    onOneTapUnlock()
                                } else {
                                    onServiceNotReadyClick?.invoke()
                                }
                            }
                            .padding(start = 16.dp, end = 12.dp, top = 10.dp, bottom = 10.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        Icon(
                            imageVector = GlassIcons.Unlock,
                            contentDescription = "解锁电脑",
                            tint = if (isUnlocking) Color.White.copy(alpha = 0.65f) else Color.White,
                            modifier = Modifier.size(17.dp),
                        )
                        Text(
                            text = when {
                                isUnlocking -> "解锁中..."
                                !hostLockState.serviceReady -> "电脑已锁屏"
                                hasSavedPassword -> "一键解锁电脑"
                                else -> "设置密码并解锁"
                            },
                            color = if (isUnlocking) Color.White.copy(alpha = 0.82f) else Color.White,
                            fontSize = 13.sp,
                            fontWeight = FontWeight.SemiBold,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }

                    Box(
                        modifier = Modifier
                            .width(0.75.dp)
                            .height(18.dp)
                            .background(Color.White.copy(alpha = 0.24f)),
                    )

                    Box(
                        modifier = Modifier
                            .size(width = 42.dp, height = 38.dp)
                            .liquidPressScale(enabled = true)
                            .testTag("EditUnlockPasswordBtn")
                            .clickable(enabled = true, onClick = onEditPassword),
                        contentAlignment = Alignment.Center,
                    ) {
                        Icon(
                            imageVector = GlassIcons.Settings,
                            contentDescription = "设置解锁密码",
                            tint = Color(0xFFE5E7EB),
                            modifier = Modifier.size(17.dp),
                        )
                    }
                }
            }
        }
    }
}

@Composable
fun UnlockPasswordSetupDialog(
    hostLabel: String,
    hasExisting: Boolean,
    unlockImmediately: Boolean,
    onDismiss: () -> Unit,
    onSaveAndMaybeUnlock: (String) -> Unit,
    onClear: () -> Unit,
) {
    var password by remember { mutableStateOf("") }
    val isCompactLandscape = LocalConfiguration.current.screenHeightDp < 500
    if (isCompactLandscape) {
        LiquidGlassDialog(
            onDismissRequest = onDismiss,
            title = if (hasExisting) "更新本地解锁密码" else "设置解锁密码",
            darkSurface = true,
            compactTopAligned = true,
            maxWidthDp = 580.dp,
            headerTrailing = {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    Text(
                        text = "仅本机硬件加密存储",
                        fontSize = 11.sp,
                        color = Color(0xFFA1A1AA),
                    )
                    if (hasExisting) {
                        Text(
                            text = "清除密码",
                            color = Color(0xFFF87171),
                            fontSize = 12.sp,
                            fontWeight = FontWeight.Medium,
                            modifier = Modifier
                                .clip(ContinuousCapsule)
                                .clickable(onClick = onClear)
                                .padding(horizontal = 6.dp, vertical = 2.dp),
                        )
                    }
                }
            },
            confirmButton = null,
            dismissButton = null,
        ) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                LiquidGlassTextField(
                    value = password,
                    onValueChange = { if (it.length <= 128) password = it },
                    placeholder = "输入「$hostLabel」密码或 PIN",
                    singleLine = true,
                    darkSurface = true,
                    visualTransformation = PasswordVisualTransformation(),
                    keyboardOptions = KeyboardOptions(
                        keyboardType = KeyboardType.Password,
                        imeAction = ImeAction.Done,
                    ),
                    keyboardActions = KeyboardActions(
                        onDone = {
                            if (password.isNotEmpty()) {
                                onSaveAndMaybeUnlock(password)
                            }
                        },
                    ),
                    modifier = Modifier
                        .weight(1f)
                        .testTag("UnlockPasswordInput"),
                )
                LiquidGlassActionButton(
                    label = "取消",
                    darkSurface = true,
                    onClick = onDismiss,
                )
                LiquidGlassActionButton(
                    label = if (unlockImmediately) "保存并解锁" else "保存",
                    enabled = password.isNotEmpty(),
                    primary = true,
                    darkSurface = true,
                    onClick = { onSaveAndMaybeUnlock(password) },
                )
            }
        }
        return
    }

    LiquidGlassDialog(
        onDismissRequest = onDismiss,
        title = if (hasExisting) "更新本地解锁密码" else "设置 Windows 一键解锁密码",
        darkSurface = true,
        confirmButton = {
            LiquidGlassActionButton(
                label = if (unlockImmediately) "保存并立即解锁" else "保存",
                enabled = password.isNotEmpty(),
                primary = true,
                darkSurface = true,
                onClick = { onSaveAndMaybeUnlock(password) },
            )
        },
        dismissButton = {
            LiquidGlassActionButton(
                label = "取消",
                darkSurface = true,
                onClick = onDismiss,
            )
        },
    ) {
        Text(
            text = "输入「$hostLabel」的 Windows 开机密码或 PIN。密码仅通过本机硬件 Android Keystore 加密存储，绝不上传任何服务器。",
            fontSize = 12.5.sp,
            lineHeight = 18.sp,
            color = Color(0xFFA1A1AA),
        )
        LiquidGlassTextField(
            value = password,
            onValueChange = { if (it.length <= 128) password = it },
            placeholder = "Windows 密码或 PIN",
            singleLine = true,
            darkSurface = true,
            visualTransformation = PasswordVisualTransformation(),
            keyboardOptions = KeyboardOptions(
                keyboardType = KeyboardType.Password,
                imeAction = ImeAction.Done,
            ),
            keyboardActions = KeyboardActions(
                onDone = {
                    if (password.isNotEmpty()) {
                        onSaveAndMaybeUnlock(password)
                    }
                },
            ),
            modifier = Modifier
                .fillMaxWidth()
                .testTag("UnlockPasswordInput"),
        )
        if (hasExisting) {
            TextButton(onClick = onClear) {
                Text("清除已保存的密码", color = Color(0xFFF87171), fontSize = 12.sp)
            }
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
    RemoteLiquidGlassSurface(
        shape = ContinuousCapsule,
        alphaScale = 0.86f,
        modifier = modifier.clickable(onClick = onResetZoom),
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
