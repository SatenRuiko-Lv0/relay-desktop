package com.remotedesktop.client.ui

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.spring
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.interaction.collectIsPressedAsState
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Key
import androidx.compose.material.icons.filled.LockOpen
import androidx.compose.material.icons.filled.Monitor
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.OutlinedTextFieldDefaults
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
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
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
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
import com.remotedesktop.client.ui.liquid.RemoteLiquidGlassSurface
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
    val directActive = isDirectPathActive(stats, activeTransport)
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
 * Persistent Liquid Glass monitor pill positioned at the bottom-left edge:
 * - Single monitor (`displays.size <= 1`): calm non-clickable status pill (`屏1/1`).
 * - Multiple monitors (`displays.size > 1`): interactive Q-elastic Liquid Glass switcher (`屏1/2`...).
 */
@Composable
fun LeftMonitorSwitchPill(
    displays: List<RemoteDisplayInfo>,
    activeMonitorIndex: Int,
    onCycleMonitor: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val total = displays.size.coerceAtLeast(1)
    val current = activeMonitorIndex.coerceIn(0, total - 1) + 1
    val canSwitch = total > 1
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
        alphaScale = if (canSwitch) 0.90f else 0.68f,
        accentTint = if (canSwitch) Color(0xFF2563EB) else null,
        modifier = modifier
            .width(46.dp)
            .graphicsLayer {
                scaleX = pressScale
                scaleY = pressScale
            }
            .testTag("LeftMonitorSwitchPill")
            .semantics {
                contentDescription = if (canSwitch) "切换显示器" else "当前单显示器 屏1/1"
            }
            .then(
                if (canSwitch) {
                    Modifier.clickable(
                        interactionSource = interactionSource,
                        indication = null,
                    ) {
                        haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                        onCycleMonitor()
                    }
                } else {
                    Modifier
                }
            ),
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .padding(vertical = 7.dp, horizontal = 3.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.spacedBy(2.dp),
        ) {
            Icon(
                imageVector = Icons.Default.Monitor,
                contentDescription = null,
                tint = if (canSwitch) Color(0xFF93C5FD) else Color(0xFF94A3B8),
                modifier = Modifier.size(16.dp),
            )
            Text(
                text = "屏$current/$total",
                color = if (canSwitch) Color.White else Color(0xFFCBD5E1),
                fontSize = 9.5.sp,
                fontWeight = FontWeight.SemiBold,
                maxLines = 1,
                overflow = TextOverflow.Clip,
            )
        }
    }
}

/**
 * Floating Liquid Glass Hero Pill shown automatically when the Windows host is on the Lock Screen
 * (`hostLockState.locked == true`). Disappears immediately the instant Windows unlocks!
 */
@Composable
fun LockScreenUnlockOverlay(
    hostLockState: FfiHostLockState,
    hasSavedPassword: Boolean,
    isUnlocking: Boolean,
    onOneTapUnlock: () -> Unit,
    onEditPassword: () -> Unit,
    modifier: Modifier = Modifier,
) {
    AnimatedVisibility(
        visible = hostLockState.locked,
        enter = fadeIn(tween(180)),
        exit = fadeOut(tween(150)),
        modifier = modifier,
    ) {
        Column(
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.spacedBy(8.dp),
            modifier = Modifier
                .widthIn(max = 320.dp)
                .testTag("LockScreenUnlockOverlay"),
        ) {
            Row(
                horizontalArrangement = Arrangement.spacedBy(8.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                RemoteLiquidGlassSurface(
                    shape = ContinuousCapsule,
                    accentTint = if (hostLockState.serviceReady) Color(0xFF2563EB) else Color(0xFF475569),
                    alphaScale = 0.96f,
                    modifier = Modifier
                        .weight(1f, fill = false)
                        .testTag("UnlockComputerButton")
                        .clickable(enabled = !isUnlocking) {
                            if (hostLockState.serviceReady) {
                                onOneTapUnlock()
                            } else {
                                onEditPassword()
                            }
                        },
                ) {
                    Row(
                        modifier = Modifier.padding(horizontal = 20.dp, vertical = 12.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(9.dp),
                    ) {
                        if (isUnlocking) {
                            CircularProgressIndicator(
                                color = Color.White,
                                strokeWidth = 2.dp,
                                modifier = Modifier.size(18.dp),
                            )
                        } else {
                            Icon(
                                imageVector = Icons.Default.LockOpen,
                                contentDescription = "解锁电脑",
                                tint = Color.White,
                                modifier = Modifier.size(20.dp),
                            )
                        }
                        Text(
                            text = when {
                                isUnlocking -> "正在解锁电脑..."
                                !hostLockState.serviceReady -> "电脑已锁屏（需在电脑端开启系统增强服务）"
                                hasSavedPassword -> "一键解锁电脑"
                                else -> "设置密码并解锁电脑"
                            },
                            color = Color.White,
                            fontSize = 13.5.sp,
                            fontWeight = FontWeight.SemiBold,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                }

                if (hostLockState.serviceReady && hasSavedPassword && !isUnlocking) {
                    RemoteLiquidGlassSurface(
                        shape = CircleShape,
                        alphaScale = 0.88f,
                        modifier = Modifier
                            .size(44.dp)
                            .testTag("EditUnlockPasswordBtn")
                            .clickable(onClick = onEditPassword),
                    ) {
                        Box(modifier = Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
                            Icon(
                                imageVector = Icons.Default.Key,
                                contentDescription = "修改解锁密码",
                                tint = Color(0xFFBAE6FD),
                                modifier = Modifier.size(18.dp),
                            )
                        }
                    }
                }
            }

            val hint = hostLockState.statusHint
            if (!hint.isNullOrBlank()) {
                RemoteLiquidGlassSurface(
                    shape = ContinuousCapsule,
                    alphaScale = 0.85f,
                ) {
                    Text(
                        text = hint,
                        color = Color(0xFFFDE68A),
                        fontSize = 11.5.sp,
                        fontWeight = FontWeight.Medium,
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                        modifier = Modifier.padding(horizontal = 14.dp, vertical = 6.dp),
                    )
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
    AlertDialog(
        onDismissRequest = onDismiss,
        modifier = Modifier.imePadding(),
        containerColor = Color(0xF5141B2A),
        titleContentColor = Color.White,
        textContentColor = Color(0xFFCBD5E1),
        title = {
            Text(
                text = if (hasExisting) "更新本地解锁密码" else "设置 Windows 一键解锁密码",
                fontWeight = FontWeight.Bold,
                fontSize = 16.5.sp,
            )
        },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                Text(
                    text = "输入「$hostLabel」的 Windows 开机密码或 PIN。密码仅通过本机硬件 Android Keystore 加密存储，绝不上传任何服务器。",
                    fontSize = 12.5.sp,
                    lineHeight = 18.sp,
                    color = Color(0xFF94A3B8),
                )
                OutlinedTextField(
                    value = password,
                    onValueChange = { if (it.length <= 128) password = it },
                    placeholder = { Text("Windows 密码或 PIN", color = Color(0xFF64748B), fontSize = 13.sp) },
                    singleLine = true,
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
                    colors = OutlinedTextFieldDefaults.colors(
                        focusedTextColor = Color.White,
                        unfocusedTextColor = Color.White,
                        focusedBorderColor = Color(0xFF60A5FA),
                        unfocusedBorderColor = Color.White.copy(alpha = 0.24f),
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
        },
        confirmButton = {
            TextButton(
                enabled = password.isNotEmpty(),
                onClick = { onSaveAndMaybeUnlock(password) },
            ) {
                Text(
                    text = if (unlockImmediately) "保存并立即解锁" else "保存",
                    color = if (password.isNotEmpty()) Color(0xFF60A5FA) else Color(0xFF475569),
                    fontWeight = FontWeight.Bold,
                )
            }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) {
                Text("取消", color = Color(0xFF94A3B8))
            }
        },
    )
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
