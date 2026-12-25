package com.remotedesktop.client.ui

import android.graphics.Bitmap
import android.graphics.Matrix
import android.view.TextureView
import android.widget.Toast
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeOut
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.aspectRatio
import androidx.compose.foundation.layout.defaultMinSize
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.CircleShape
import com.kyant.capsule.ContinuousCapsule
import com.kyant.capsule.ContinuousRoundedRectangle
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.unit.Density
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.drawWithCache
import androidx.compose.ui.geometry.CornerRadius
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Rect
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.Outline
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.PathFillType
import androidx.compose.ui.graphics.Shape
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.text.PlatformTextStyle
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.text.style.LineHeightStyle
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import com.remotedesktop.client.bridge.HostPreviewUiState
import com.remotedesktop.client.media.MediaPipeline
import com.remotedesktop.client.ui.icons.GlassIcons
import com.remotedesktop.client.ui.liquid.LiquidGlassActionButton
import com.remotedesktop.client.ui.liquid.LiquidGlassDialog
import com.remotedesktop.client.ui.liquid.LiquidGlassSwitch
import com.remotedesktop.client.ui.liquid.LiquidGlassTextField
import com.remotedesktop.client.ui.liquid.liquidPressScale
import com.remotedesktop.client.ui.theme.LocalEnableLiquidGlass
import com.remotedesktop.client.ui.theme.appleAccentColor
import com.remotedesktop.client.ui.theme.isInDarkTheme
import uniffi.core_client_ffi.FfiHostScreenState
import uniffi.core_client_ffi.FfiOnlineHost
import uniffi.core_client_ffi.FfiPairedHost
import uniffi.core_client_ffi.FfiRelayConfig
import uniffi.core_client_ffi.FfiSessionState
import uniffi.core_client_ffi.FfiSystemAction

@Composable
internal fun HostsTabScreen(
    topInset: Dp,
    startInset: Dp,
    endInset: Dp,
    bottomBarClearance: Dp,
    importedRelayConfig: FfiRelayConfig?,
    onlineHosts: List<FfiOnlineHost>,
    hostPreviews: Map<String, HostPreviewUiState> = emptyMap(),
    hostPrefs: Map<String, HostDevicePrefs> = emptyMap(),
    savedUnlockHostKeys: Set<String> = emptySet(),
    silentActionInProgress: Boolean = false,
    isDiscoveringHosts: Boolean,
    pairedHosts: List<FfiPairedHost>,
    sessionState: FfiSessionState,
    @Suppress("UNUSED_PARAMETER") statusMessage: String?,
    lastError: String?,
    onOpenVpsConfig: () -> Unit,
    onPasteVpsKey: (String) -> Unit,
    onRefreshOnlineHosts: () -> Unit,
    onConnectOnlineHost: (FfiOnlineHost) -> Unit,
    onConnectOnlineHostMonitor: (FfiOnlineHost, Int) -> Unit = { host, _ -> onConnectOnlineHost(host) },
    onConnectPairedHost: (String) -> Unit,
    onRemovePairedHost: (String) -> Unit,
    onUpdateHostPrefs: (String, (HostDevicePrefs) -> HostDevicePrefs) -> Unit = { _, _ -> },
    onSaveHostUnlockPassword: (String, String) -> Boolean = { _, _ -> false },
    onClearHostUnlockPassword: (String) -> Unit = {},
    onLoadHostUnlockPassword: (String) -> String? = { null },
    onExecuteHostPowerAction: (FfiOnlineHost, FfiSystemAction, (Boolean, String) -> Unit) -> Unit = { _, _, cb -> cb(false, "未就绪") },
    onDismissError: () -> Unit,
    mediaPipeline: MediaPipeline? = null,
    livePreviewRoomId: String? = null,
    livePreviewDualAtlas: Boolean = false,
    livePreviewFirstFrame: Boolean = false,
    livePreviewVideoSize: Pair<Int, Int>? = null,
    knownHostMonitors: Map<String, List<Pair<Int, Int>>> = emptyMap(),
    p2pEnabled: Boolean = true,
    livePreviewHostLocked: Boolean? = null,
    livePreviewIsDirect: Boolean? = null,
    localHostRoomId: String? = null,
    onPreparePreviewHandoff: (ImageBitmap?) -> Unit = {},
) {
    val context = LocalContext.current
    val accent = appleAccentColor()
    val isDark = isInDarkTheme()
    val okGreen = if (isDark) Color(0xFF30D158) else Color(0xFF16A34A)
    val warnAmber = if (isDark) Color(0xFFFF9F0A) else Color(0xFFD97706)
    val errRed = MaterialTheme.colorScheme.error
    val colors = MaterialTheme.colorScheme
    val baseDensity = LocalDensity.current
    var settingsTargetHost by remember { mutableStateOf<FfiOnlineHost?>(null) }
    var unlockTargetHost by remember { mutableStateOf<FfiOnlineHost?>(null) }
    var unlockPasswordInput by remember { mutableStateOf("") }

    val onlineRoomIds = remember(onlineHosts) { onlineHosts.map { it.roomId }.toSet() }
    val offlinePaired = remember(pairedHosts, onlineRoomIds) {
        pairedHosts.filterNot { it.roomId in onlineRoomIds }
    }

    LazyColumn(
        contentPadding = PaddingValues(
            start = startInset + 16.dp,
            end = endInset + 16.dp,
            top = topInset + 6.dp,
            bottom = bottomBarClearance + 16.dp,
        ),
        verticalArrangement = Arrangement.spacedBy(10.dp),
        modifier = Modifier.fillMaxSize(),
    ) {
        item {
            CompositionLocalProvider(
                LocalDensity provides Density(
                    density = baseDensity.density,
                    fontScale = baseDensity.fontScale.coerceIn(0.90f, 1.05f),
                ),
            ) {
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(horizontal = 2.dp, vertical = 2.dp),
                    verticalArrangement = Arrangement.spacedBy(4.dp),
                ) {
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.SpaceBetween,
                    ) {
                        Row(
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                            modifier = Modifier.weight(1f),
                        ) {
                            Text(
                                text = "我的电脑",
                                color = colors.onBackground,
                                fontSize = 22.sp,
                                fontWeight = FontWeight.Bold,
                                maxLines = 1,
                                softWrap = false,
                                overflow = TextOverflow.Ellipsis,
                            )
                            if (importedRelayConfig != null) {
                                val hasOnline = onlineHosts.isNotEmpty()
                                val badgeText = if (isDiscoveringHosts && !hasOnline) "扫描中" else "${onlineHosts.size} 在线"
                                val badgeBg = if (hasOnline) {
                                    okGreen.copy(alpha = if (isDark) 0.16f else 0.11f)
                                } else {
                                    if (isDark) Color.White.copy(alpha = 0.08f) else Color.Black.copy(alpha = 0.055f)
                                }
                                val badgeFg = if (hasOnline) okGreen else colors.onSurfaceVariant
                                val badgeBorder = if (hasOnline) {
                                    okGreen.copy(alpha = if (isDark) 0.28f else 0.22f)
                                } else {
                                    if (isDark) Color.White.copy(alpha = 0.14f) else Color.Black.copy(alpha = 0.08f)
                                }
                                Text(
                                    text = badgeText,
                                    color = badgeFg,
                                    fontSize = 10.5.sp,
                                    lineHeight = 13.sp,
                                    fontWeight = FontWeight.Medium,
                                    maxLines = 1,
                                    softWrap = false,
                                    modifier = Modifier
                                        .clip(ContinuousCapsule)
                                        .background(badgeBg)
                                        .border(0.6.dp, badgeBorder, ContinuousCapsule)
                                        .padding(horizontal = 7.dp, vertical = 2.dp),
                                )
                            }
                        }

                        Spacer(Modifier.width(8.dp))
                        Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                            if (importedRelayConfig != null) {
                                HeaderIconButton(
                                    onClick = onRefreshOnlineHosts,
                                    contentDescription = "刷新在线电脑",
                                    size = 36.dp,
                                ) {
                                    if (isDiscoveringHosts) {
                                        CircularProgressIndicator(
                                            modifier = Modifier.size(15.dp),
                                            strokeWidth = 1.8.dp,
                                            color = accent,
                                        )
                                    } else {
                                        Icon(
                                            imageVector = GlassIcons.Refresh,
                                            contentDescription = "刷新",
                                            tint = colors.onSurface,
                                            modifier = Modifier.size(16.dp),
                                        )
                                    }
                                }
                            }

                            HeaderIconButton(
                                onClick = onOpenVpsConfig,
                                contentDescription = "配置 VPS 接入码",
                                size = 36.dp,
                            ) {
                                Icon(
                                    imageVector = GlassIcons.Key,
                                    contentDescription = "VPS 接入码",
                                    tint = accent,
                                    modifier = Modifier.size(16.dp),
                                )
                            }
                        }
                    }

                    if (importedRelayConfig != null) {
                        val isDirect = livePreviewIsDirect ?: p2pEnabled
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(5.dp),
                        ) {
                            Box(
                                modifier = Modifier
                                    .size(6.dp)
                                    .clip(CircleShape)
                                    .background(if (isDirect) okGreen else warnAmber),
                            )
                            BlurredSecretChip(
                                prefixLabel = if (isDirect) "直连 ·" else "中继 ·",
                                secretText = extractRelayHost(importedRelayConfig.wssUrl),
                                revealDurationSec = 5,
                                accent = accent,
                                textColor = colors.onSurfaceVariant,
                                fontSize = 11.5.sp,
                                modifier = Modifier.weight(1f, fill = false),
                            )
                        }
                    } else {
                        Text(
                            text = "Relay Desktop · 端到端加密远控",
                            color = colors.onSurfaceVariant,
                            fontSize = 12.sp,
                            maxLines = 1,
                            softWrap = false,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                }
            }
        }

        if (!lastError.isNullOrBlank()) {
            item {
                val shape = ContinuousRoundedRectangle(16.dp)
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .clip(shape)
                        .background(errRed.copy(alpha = if (isDark) 0.18f else 0.10f))
                        .border(1.dp, errRed.copy(alpha = 0.28f), shape)
                        .padding(start = 14.dp, end = 4.dp, top = 6.dp, bottom = 6.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.SpaceBetween,
                ) {
                    Text(
                        text = lastError,
                        color = errRed,
                        fontSize = 13.sp,
                        fontWeight = FontWeight.Medium,
                        modifier = Modifier
                            .weight(1f)
                            .padding(vertical = 6.dp),
                    )
                    Box(
                        modifier = Modifier
                            .defaultMinSize(minWidth = 44.dp, minHeight = 44.dp)
                            .clip(CircleShape)
                            .clickable(onClick = onDismissError),
                        contentAlignment = Alignment.Center,
                    ) {
                        Icon(
                            imageVector = GlassIcons.Close,
                            contentDescription = "关闭提示",
                            tint = errRed,
                            modifier = Modifier.size(18.dp),
                        )
                    }
                }
            }
        }

        if (importedRelayConfig == null) {
            item {
                ShellCard(cornerRadius = 22.dp) {
                    Column(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(22.dp),
                        horizontalAlignment = Alignment.CenterHorizontally,
                        verticalArrangement = Arrangement.spacedBy(12.dp),
                    ) {
                        Box(
                            modifier = Modifier
                                .size(60.dp)
                                .clip(ContinuousRoundedRectangle(18.dp))
                                .background(
                                    Color.White.copy(alpha = if (isDark) 0.10f else 0.78f),
                                )
                                .border(
                                    0.9.dp,
                                    Color.White.copy(alpha = if (isDark) 0.24f else 0.92f),
                                    ContinuousRoundedRectangle(18.dp),
                                ),
                            contentAlignment = Alignment.Center,
                        ) {
                            Icon(
                                imageVector = GlassIcons.Display,
                                contentDescription = null,
                                tint = colors.onSurface,
                                modifier = Modifier.size(28.dp),
                            )
                        }
                        Text(
                            text = "绑定个人 VPS 接入码",
                            color = colors.onSurface,
                            fontSize = 19.sp,
                            fontWeight = FontWeight.Bold,
                        )
                        Text(
                            text = "电脑端和手机端输入同一份长期有效的 VPS 接入码，即可自动发现你的所有在线电脑，一键横屏直控，无需每次输入过期配对码。",
                            color = colors.onSurfaceVariant,
                            fontSize = 13.sp,
                            lineHeight = 19.sp,
                        )
                        Spacer(Modifier.height(2.dp))
                        AccentPillButton(
                            label = "从剪贴板一键粘贴接入码",
                            icon = GlassIcons.ClipboardPaste,
                            accent = accent,
                            filled = true,
                            modifier = Modifier.fillMaxWidth(),
                            onClick = {
                                val clip = readClipboardText(context)?.trim().orEmpty()
                                when {
                                    clip.startsWith("rp-udp://") || clip.startsWith("rp-cfg://") -> {
                                        onPasteVpsKey(clip)
                                    }
                                    clip.startsWith("rp-key://") -> {
                                        Toast.makeText(
                                            context,
                                            "已检测到 rp-key:// 密钥，请在弹窗中填写中继域名并粘贴密钥",
                                            Toast.LENGTH_SHORT,
                                        ).show()
                                        onOpenVpsConfig()
                                    }
                                    else -> {
                                        Toast.makeText(
                                            context,
                                            "剪贴板中没有检测到 rp-udp:// 或 rp-cfg:// 接入码，请手动输入",
                                            Toast.LENGTH_SHORT,
                                        ).show()
                                        onOpenVpsConfig()
                                    }
                                }
                            },
                        )
                        AccentPillButton(
                            label = "手动输入 VPS 接入码",
                            icon = GlassIcons.Key,
                            accent = accent,
                            filled = false,
                            modifier = Modifier.fillMaxWidth(),
                            onClick = onOpenVpsConfig,
                        )
                    }
                }
            }
        } else {
            if (onlineHosts.isEmpty()) {
                item {
                    ShellCard {
                        Column(
                            modifier = Modifier
                                .fillMaxWidth()
                                .padding(horizontal = 20.dp, vertical = 26.dp),
                            horizontalAlignment = Alignment.CenterHorizontally,
                            verticalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            Icon(
                                imageVector = GlassIcons.Display,
                                contentDescription = null,
                                tint = colors.onSurfaceVariant.copy(alpha = 0.65f),
                                modifier = Modifier.size(34.dp),
                            )
                            Text(
                                text = "暂无在线电脑",
                                color = colors.onSurface,
                                fontSize = 16.sp,
                                fontWeight = FontWeight.SemiBold,
                            )
                            Text(
                                text = "请在 Windows 电脑上打开 Relay Desktop 主机端，并填入同一份 VPS 接入码，上线后会自动出现在这里。",
                                color = colors.onSurfaceVariant,
                                fontSize = 12.5.sp,
                                lineHeight = 18.sp,
                            )
                            Spacer(Modifier.height(4.dp))
                            AccentPillButton(
                                label = "立即刷新",
                                icon = GlassIcons.Refresh,
                                accent = accent,
                                filled = false,
                                onClick = onRefreshOnlineHosts,
                            )
                        }
                    }
                }
            } else {
                items(onlineHosts, key = { it.roomId }) { host ->
                    val pref = hostPrefs[host.roomId] ?: HostDevicePrefs()
                    val isSelf = localHostRoomId != null && host.roomId == localHostRoomId
                    OnlineHostCard(
                        host = host,
                        preview = hostPreviews[host.roomId],
                        hostPref = pref,
                        accent = accent,
                        okGreen = okGreen,
                        warnAmber = warnAmber,
                        isDark = isDark,
                        isSelfHost = isSelf,
                        onConnect = {
                            if (isSelf) {
                                Toast.makeText(context, "这是当前设备自身的被控端，请从其他手机或电脑连接", Toast.LENGTH_SHORT).show()
                            } else {
                                onConnectOnlineHost(host)
                            }
                        },
                        onConnectMonitor = { monIdx ->
                            if (isSelf) {
                                Toast.makeText(context, "这是当前设备自身的被控端，请从其他手机或电脑连接", Toast.LENGTH_SHORT).show()
                            } else {
                                onConnectOnlineHostMonitor(host, monIdx)
                            }
                        },
                        onOpenSettings = { settingsTargetHost = host },
                        mediaPipeline = mediaPipeline,
                        livePreviewRoomId = livePreviewRoomId,
                        livePreviewDualAtlas = livePreviewDualAtlas,
                        livePreviewFirstFrame = livePreviewFirstFrame,
                        livePreviewVideoSize = livePreviewVideoSize,
                        knownMonitorSizes = knownHostMonitors[host.roomId].orEmpty(),
                        livePreviewHostLocked = livePreviewHostLocked,
                        silentActionInProgress = silentActionInProgress,
                        onQuickLock = if (isSelf) null else {
                            {
                                onExecuteHostPowerAction(host, FfiSystemAction.LockScreen) { _, msg ->
                                    Toast.makeText(context, msg, Toast.LENGTH_SHORT).show()
                                }
                            }
                        },
                        onQuickUnlock = if (isSelf) null else {
                            {
                                val savedPwd = onLoadHostUnlockPassword(host.roomId)
                                if (!savedPwd.isNullOrEmpty()) {
                                    onExecuteHostPowerAction(host, FfiSystemAction.UnlockScreen(savedPwd)) { _, msg ->
                                        Toast.makeText(context, msg, Toast.LENGTH_SHORT).show()
                                    }
                                } else {
                                    unlockPasswordInput = ""
                                    unlockTargetHost = host
                                }
                            }
                        },
                        onPreparePreviewHandoff = onPreparePreviewHandoff,
                    )
                }
            }
        }

        if (offlinePaired.isNotEmpty()) {
            item { SectionHeader("已保存主机 (${offlinePaired.size})") }
            items(offlinePaired, key = { it.roomId }) { paired ->
                ShellCard {
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(start = 16.dp, end = 6.dp, top = 10.dp, bottom = 10.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.SpaceBetween,
                    ) {
                        Column(modifier = Modifier.weight(1f)) {
                            Text(
                                text = hostPrefs[paired.roomId]?.alias?.ifBlank { paired.roomId } ?: paired.roomId,
                                color = colors.onSurface,
                                fontSize = 15.sp,
                                fontWeight = FontWeight.SemiBold,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                            BlurredSecretChip(
                                secretText = extractRelayHost(paired.relayConfig.wssUrl),
                                revealDurationSec = 5,
                                accent = accent,
                                textColor = colors.onSurfaceVariant,
                                fontSize = 11.5.sp,
                            )
                        }
                        Row(
                            horizontalArrangement = Arrangement.spacedBy(2.dp),
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            SmallActionPill(
                                label = "连接",
                                color = accent,
                                onClick = { onConnectPairedHost(paired.roomId) },
                            )
                            Box(
                                modifier = Modifier
                                    .defaultMinSize(minWidth = 44.dp, minHeight = 44.dp)
                                    .liquidPressScale()
                                    .clip(CircleShape)
                                    .clickable { onRemovePairedHost(paired.roomId) },
                                contentAlignment = Alignment.Center,
                            ) {
                                Icon(
                                    imageVector = GlassIcons.Trash,
                                    contentDescription = "移除主机",
                                    tint = colors.onSurfaceVariant,
                                    modifier = Modifier.size(19.dp),
                                )
                            }
                        }
                    }
                }
            }
        }

        if (!lastError.isNullOrBlank() &&
            (sessionState is FfiSessionState.AuthRejected || sessionState is FfiSessionState.Failed)
        ) {
            item {
                Text(
                    text = "状态: ${sessionState::class.simpleName}",
                    color = colors.onSurfaceVariant,
                    fontSize = 11.5.sp,
                    modifier = Modifier.padding(horizontal = 6.dp),
                )
            }
        }
    }

    val activeSettingsHost = settingsTargetHost
    if (activeSettingsHost != null) {
        val currentPref = hostPrefs[activeSettingsHost.roomId] ?: HostDevicePrefs()
        val hasSavedUnlock = activeSettingsHost.roomId in savedUnlockHostKeys
        val isPaired = pairedHosts.any { it.roomId == activeSettingsHost.roomId }
        val isSelfSettings = localHostRoomId != null && activeSettingsHost.roomId == localHostRoomId
        val settingsPreview = hostPreviews[activeSettingsHost.roomId]
        val settingsVisual = resolveHostCardVisualState(
            host = activeSettingsHost,
            preview = settingsPreview,
            okGreen = okGreen,
            warnAmber = warnAmber,
        )
        val settingsEffectiveLocked = if (
            livePreviewRoomId == activeSettingsHost.roomId && livePreviewHostLocked != null
        ) {
            livePreviewHostLocked
        } else {
            settingsVisual.isLocked
        }
        HostSettingsDialog(
            host = activeSettingsHost,
            pref = currentPref,
            hasSavedUnlockPassword = hasSavedUnlock,
            isPaired = isPaired,
            isSelfHost = isSelfSettings,
            effectiveLocked = settingsEffectiveLocked,
            silentActionInProgress = silentActionInProgress,
            accent = accent,
            okGreen = okGreen,
            warnAmber = warnAmber,
            isDark = isDark,
            onDismiss = { settingsTargetHost = null },
            onUpdatePref = { transform -> onUpdateHostPrefs(activeSettingsHost.roomId, transform) },
            onSaveUnlockPassword = { pwd ->
                onSaveHostUnlockPassword(activeSettingsHost.roomId, pwd)
            },
            onClearUnlockPassword = {
                onClearHostUnlockPassword(activeSettingsHost.roomId)
            },
            onPowerAction = { action ->
                onExecuteHostPowerAction(activeSettingsHost, action) { _, msg ->
                    Toast.makeText(context, msg, Toast.LENGTH_SHORT).show()
                }
            },
            onRemovePaired = {
                onRemovePairedHost(activeSettingsHost.roomId)
                settingsTargetHost = null
            },
            onRefreshPreview = onRefreshOnlineHosts,
        )
    }

    val activeUnlockHost = unlockTargetHost
    if (activeUnlockHost != null) {
        val unlockDisplayName = (hostPrefs[activeUnlockHost.roomId]?.alias).orEmpty().ifBlank { activeUnlockHost.hostName }
        LiquidGlassDialog(
            onDismissRequest = {
                unlockPasswordInput = ""
                unlockTargetHost = null
            },
            title = "单机解锁密码",
            darkSurface = isDark,
            maxWidthDp = 340.dp,
            confirmButton = {
                LiquidGlassActionButton(
                    label = "保存并解锁",
                    enabled = unlockPasswordInput.isNotEmpty() && !silentActionInProgress,
                    primary = true,
                    darkSurface = isDark,
                    onClick = {
                        val pwd = unlockPasswordInput
                        unlockPasswordInput = ""
                        unlockTargetHost = null
                        onSaveHostUnlockPassword(activeUnlockHost.roomId, pwd)
                        onExecuteHostPowerAction(activeUnlockHost, FfiSystemAction.UnlockScreen(pwd)) { _, msg ->
                            Toast.makeText(context, msg, Toast.LENGTH_SHORT).show()
                        }
                    },
                )
            },
            dismissButton = {
                LiquidGlassActionButton(
                    label = "取消",
                    darkSurface = isDark,
                    onClick = {
                        unlockPasswordInput = ""
                        unlockTargetHost = null
                    },
                )
            },
        ) {
            Text(
                text = "输入「$unlockDisplayName」的 Windows 密码或 PIN，将加密保存至本机 Keystore 并立即解锁。",
                color = colors.onSurfaceVariant,
                fontSize = 12.sp,
                lineHeight = 17.sp,
            )
            LiquidGlassTextField(
                value = unlockPasswordInput,
                onValueChange = { unlockPasswordInput = it.take(128) },
                placeholder = "Windows 密码或 PIN",
                singleLine = true,
                visualTransformation = PasswordVisualTransformation(),
                darkSurface = isDark,
                modifier = Modifier.fillMaxWidth(),
            )
        }
    }
}

internal data class HostCardVisualState(
    val badgeLabel: String,
    val badgeDotColor: Color,
    val showLiveBitmap: Boolean,
    val fallbackHint: String?,
    val fallbackSubHint: String?,
    val isScreenOff: Boolean,
    val isLocked: Boolean,
    val isPrivacy: Boolean,
    val isCachedFallback: Boolean,
)

internal fun resolveHostCardVisualState(
    host: FfiOnlineHost,
    preview: HostPreviewUiState?,
    okGreen: Color = Color(0xFF30D158),
    warnAmber: Color = Color(0xFFFF9F0A),
    mutedSlate: Color = Color(0xFF94A3B8),
): HostCardVisualState {
    val effectiveState = preview?.screenState?.takeIf { it != FfiHostScreenState.UNKNOWN }
        ?: host.screenState
    val effectiveLocked = if (preview != null && preview.screenState != FfiHostScreenState.UNKNOWN) {
        preview.locked
    } else {
        host.locked
    }
    val hasBitmap = preview?.bitmap != null
    val isCached = preview?.isCachedFallback == true
    val sessionLabel = host.activeClientName
        ?.trim()
        ?.take(10)
        ?.takeIf { it.isNotEmpty() }
        ?.let { "控制中 · $it" }
        ?: "控制中"
    val dimsText = if (host.width.toInt() > 0 && host.height.toInt() > 0) {
        "${host.width}×${host.height} · ${host.fps}Hz"
    } else {
        "Windows 远程桌面"
    }

    return when (effectiveState) {
        FfiHostScreenState.PRIVACY_BLACKOUT -> HostCardVisualState(
            badgeLabel = "防窥黑屏",
            badgeDotColor = warnAmber,
            showLiveBitmap = false,
            fallbackHint = "防窥黑屏保护中",
            fallbackSubHint = "点击进入远程控制",
            isScreenOff = false,
            isLocked = effectiveLocked,
            isPrivacy = true,
            isCachedFallback = false,
        )
        FfiHostScreenState.SCREEN_OFF -> HostCardVisualState(
            badgeLabel = if (effectiveLocked) "息屏锁屏" else "已息屏",
            badgeDotColor = mutedSlate,
            showLiveBitmap = false,
            fallbackHint = if (effectiveLocked) "息屏已锁屏 · 点击唤醒解锁" else "息屏中 · 点击唤醒控制",
            fallbackSubHint = "$dimsText · 省电待机",
            isScreenOff = true,
            isLocked = effectiveLocked,
            isPrivacy = false,
            isCachedFallback = false,
        )
        FfiHostScreenState.LOCKED -> HostCardVisualState(
            badgeLabel = when {
                host.inSession -> sessionLabel
                hasBitmap && isCached -> "已锁屏 · 缓存"
                hasBitmap -> "已锁屏 · 实时"
                else -> "已锁屏"
            },
            badgeDotColor = warnAmber,
            showLiveBitmap = hasBitmap,
            fallbackHint = if (hasBitmap) null else "已锁屏 · 点击连接解锁",
            fallbackSubHint = if (hasBitmap) null else "等待安全桌面画面",
            isScreenOff = false,
            isLocked = true,
            isPrivacy = false,
            isCachedFallback = isCached && hasBitmap,
        )
        FfiHostScreenState.ACTIVE -> HostCardVisualState(
            badgeLabel = when {
                host.inSession -> sessionLabel
                hasBitmap && isCached -> "在线 · 缓存"
                hasBitmap -> "实时预览"
                else -> "在线可连接"
            },
            badgeDotColor = if (host.inSession) warnAmber else okGreen,
            showLiveBitmap = hasBitmap,
            fallbackHint = if (hasBitmap) null else "正在获取实时画面...",
            fallbackSubHint = if (hasBitmap) null else dimsText,
            isScreenOff = false,
            isLocked = false,
            isPrivacy = false,
            isCachedFallback = isCached && hasBitmap,
        )
        FfiHostScreenState.UNKNOWN -> HostCardVisualState(
            badgeLabel = when {
                host.inSession -> sessionLabel
                effectiveLocked -> "已锁屏"
                hasBitmap && isCached -> "在线 · 缓存"
                else -> "在线可连接"
            },
            badgeDotColor = if (host.inSession || effectiveLocked) warnAmber else okGreen,
            showLiveBitmap = hasBitmap,
            fallbackHint = if (hasBitmap) null else if (effectiveLocked) "已锁屏 · 点击连接解锁" else "正在获取实时画面...",
            fallbackSubHint = if (hasBitmap) null else dimsText,
            isScreenOff = false,
            isLocked = effectiveLocked,
            isPrivacy = false,
            isCachedFallback = isCached && hasBitmap,
        )
    }
}

@Composable
private fun HostPreviewFallbackWallpaper(
    isScreenOff: Boolean,
    isPrivacy: Boolean,
    modifier: Modifier = Modifier,
) {
    Canvas(modifier = modifier) {
        val w = size.width
        val h = size.height
        val bgColors = when {
            isPrivacy -> listOf(Color(0xFF141826), Color(0xFF1D2235), Color(0xFF0E111B))
            isScreenOff -> listOf(Color(0xFF0D4E5E), Color(0xFF1E7E86), Color(0xFF2FA599), Color(0xFF9AC5BC))
            else -> listOf(Color(0xFF0F3D5E), Color(0xFF1A6B8A), Color(0xFF2E95A0), Color(0xFF66B3BA))
        }
        drawRect(
            brush = Brush.linearGradient(
                colors = bgColors,
                start = Offset(0f, 0f),
                end = Offset(w, h),
            ),
        )
        // Soft ocean-foam / aurora highlights
        drawCircle(
            brush = Brush.radialGradient(
                colors = listOf(Color.White.copy(alpha = if (isPrivacy) 0.08f else 0.28f), Color.Transparent),
                center = Offset(w * 0.22f, h * 0.18f),
                radius = w * 0.55f,
            ),
            radius = w * 0.55f,
            center = Offset(w * 0.22f, h * 0.18f),
        )
        drawCircle(
            brush = Brush.radialGradient(
                colors = listOf(
                    (if (isPrivacy) Color(0xFF818CF8) else Color(0xFFE0F7F4)).copy(alpha = if (isPrivacy) 0.16f else 0.30f),
                    Color.Transparent,
                ),
                center = Offset(w * 0.78f, h * 0.65f),
                radius = w * 0.52f,
            ),
            radius = w * 0.52f,
            center = Offset(w * 0.78f, h * 0.65f),
        )
    }
}

@Composable
private fun WindowsLogoGlyph(
    modifier: Modifier = Modifier,
    color: Color = Color(0xFF38BDF8),
) {
    Canvas(modifier = modifier) {
        val gap = size.minDimension * 0.14f
        val cellW = (size.width - gap) / 2f
        val cellH = (size.height - gap) / 2f
        val r = CornerRadius(0.9.dp.toPx(), 0.9.dp.toPx())
        drawRoundRect(color, Offset(0f, 0f), Size(cellW, cellH), r)
        drawRoundRect(color, Offset(cellW + gap, 0f), Size(cellW, cellH), r)
        drawRoundRect(color, Offset(0f, cellH + gap), Size(cellW, cellH), r)
        drawRoundRect(color, Offset(cellW + gap, cellH + gap), Size(cellW, cellH), r)
    }
}

private class TextureFitTag(
    var vw: Int = 0,
    var vh: Int = 0,
    val matrix: Matrix = Matrix(),
    var layoutListener: android.view.View.OnLayoutChangeListener? = null,
)

private fun applyTextureAspectFit(
    tv: TextureView,
    viewW: Int,
    viewH: Int,
    videoW: Int,
    videoH: Int,
) {
    if (viewW <= 0 || viewH <= 0 || videoW <= 0 || videoH <= 0) return
    val viewRatio = viewW.toFloat() / viewH.toFloat()
    val videoRatio = videoW.toFloat() / videoH.toFloat()
    val scaleX: Float
    val scaleY: Float
    if (kotlin.math.abs(videoRatio - viewRatio) < 0.004f) {
        scaleX = 1f
        scaleY = 1f
    } else if (videoRatio > viewRatio) {
        // Video is wider than view: fit full width, shrink Y so zero pixels are cropped.
        scaleX = 1f
        scaleY = viewRatio / videoRatio
    } else {
        // Video is taller than view: fit full height, shrink X so zero pixels are cropped.
        scaleX = videoRatio / viewRatio
        scaleY = 1f
    }
    val fitTag = (tv.tag as? TextureFitTag) ?: TextureFitTag(videoW, videoH).also { tv.tag = it }
    fitTag.matrix.setScale(scaleX, scaleY, viewW / 2f, viewH / 2f)
    tv.setTransform(fitTag.matrix)
}

private fun captureTextureSnapshot(
    tv: TextureView?,
    dualAtlas: Boolean,
    monitorIndex: Int?,
    topEndFraction: Float = 0.5f,
    bottomStartFraction: Float = 0.5f,
): ImageBitmap? {
    val bmp = runCatching { tv?.bitmap }.getOrNull() ?: return null
    if (!dualAtlas || monitorIndex == null || bmp.height < 4) {
        return bmp.asImageBitmap()
    }
    val topEndY = (bmp.height * topEndFraction).toInt().coerceIn(1, bmp.height - 1)
    val botStartY = (bmp.height * bottomStartFraction).toInt().coerceIn(topEndY, bmp.height - 1)
    val topY = if (monitorIndex == 1) botStartY else 0
    val cropH = if (monitorIndex == 1) bmp.height - botStartY else topEndY
    val cropped = runCatching {
        Bitmap.createBitmap(bmp, 0, topY, bmp.width, cropH.coerceAtLeast(1))
    }.getOrNull() ?: return bmp.asImageBitmap()
    if (cropped !== bmp) {
        bmp.recycle()
    }
    return cropped.asImageBitmap()
}

private fun Outline.toComposePath(): Path = when (this) {
    is Outline.Generic -> path
    is Outline.Rounded -> Path().apply { addRoundRect(roundRect) }
    is Outline.Rectangle -> Path().apply { addRect(rect) }
}

@Composable
private fun DualAtlasG2MaskOverlay(
    shape: Shape,
    dualBounds: DualAtlasTileBounds,
    seamColor: Color,
    rimColor: Color,
    modifier: Modifier = Modifier,
) {
    Spacer(
        modifier = modifier.drawWithCache {
            val rawGapPx = (dualBounds.bottomStartFraction - dualBounds.topEndFraction) * size.height
            val minGapPx = 6.dp.toPx()
            val (topBottomPx, botTopPx) = if (rawGapPx >= minGapPx - 1f) {
                (dualBounds.topEndFraction * size.height) to (dualBounds.bottomStartFraction * size.height)
            } else {
                val centerY = dualBounds.topEndFraction * size.height
                (centerY - minGapPx * 0.5f) to (centerY + minGapPx * 0.5f)
            }
            val topH = topBottomPx.coerceIn(2f, (size.height - 4f).coerceAtLeast(2f))
            val botY = botTopPx.coerceIn(topH + 1f, (size.height - 2f).coerceAtLeast(topH + 1f))
            val botH = (size.height - botY).coerceAtLeast(1f)
            val topPath = shape.createOutline(Size(size.width, topH), layoutDirection, this).toComposePath()
            val botRawPath = shape.createOutline(Size(size.width, botH), layoutDirection, this).toComposePath()
            val placedBotPath = Path().apply { addPath(botRawPath, Offset(0f, botY)) }
            val maskPath = Path().apply {
                fillType = PathFillType.EvenOdd
                addRect(Rect(0f, 0f, size.width, size.height))
                addPath(topPath)
                addPath(placedBotPath)
            }
            val stroke = Stroke(width = 0.75.dp.toPx())
            onDrawBehind {
                drawPath(maskPath, color = seamColor)
                drawPath(topPath, color = rimColor, style = stroke)
                drawPath(placedBotPath, color = rimColor, style = stroke)
            }
        },
    )
}

@Composable
private fun PreviewCornerPill(
    text: String,
    dotColor: Color? = null,
    showWindowsGlyph: Boolean = false,
    showAndroidGlyph: Boolean = false,
    modifier: Modifier = Modifier,
) {
    val baseDensity = LocalDensity.current
    CompositionLocalProvider(
        LocalDensity provides Density(
            density = baseDensity.density,
            fontScale = baseDensity.fontScale.coerceIn(0.85f, 1.0f),
        ),
    ) {
        Row(
            modifier = modifier
                .clip(ContinuousCapsule)
                .background(Color(0x66101624))
                .border(0.5.dp, Color.White.copy(alpha = 0.20f), ContinuousCapsule)
                .padding(horizontal = 5.5.dp, vertical = 1.5.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(3.5.dp),
        ) {
            if (dotColor != null) {
                Box(
                    modifier = Modifier
                        .size(4.dp)
                        .clip(CircleShape)
                        .background(dotColor),
                )
            } else if (showAndroidGlyph) {
                Icon(
                    imageVector = GlassIcons.Smartphone,
                    contentDescription = null,
                    tint = Color(0xFF34D399),
                    modifier = Modifier.size(9.dp),
                )
            } else if (showWindowsGlyph) {
                WindowsLogoGlyph(
                    color = Color(0xFF38BDF8),
                    modifier = Modifier.size(8.dp),
                )
            }
            Text(
                text = text,
                color = Color.White.copy(alpha = 0.94f),
                fontSize = 8.5.sp,
                lineHeight = 10.sp,
                fontWeight = FontWeight.Medium,
                maxLines = 1,
            )
        }
    }
}

@Composable
internal fun OnlineHostCard(
    host: FfiOnlineHost,
    preview: HostPreviewUiState? = null,
    hostPref: HostDevicePrefs = HostDevicePrefs(),
    accent: Color,
    okGreen: Color,
    warnAmber: Color,
    isDark: Boolean,
    isSelfHost: Boolean = false,
    onConnect: () -> Unit,
    onOpenSettings: () -> Unit = {},
    onConnectMonitor: (Int) -> Unit = { onConnect() },
    mediaPipeline: MediaPipeline? = null,
    livePreviewRoomId: String? = null,
    livePreviewDualAtlas: Boolean = false,
    livePreviewFirstFrame: Boolean = false,
    livePreviewVideoSize: Pair<Int, Int>? = null,
    knownMonitorSizes: List<Pair<Int, Int>> = emptyList(),
    livePreviewHostLocked: Boolean? = null,
    silentActionInProgress: Boolean = false,
    onQuickLock: (() -> Unit)? = null,
    onQuickUnlock: (() -> Unit)? = null,
    onPreparePreviewHandoff: (ImageBitmap?) -> Unit = {},
) {
    val visual = resolveHostCardVisualState(
        host = host,
        preview = preview,
        okGreen = okGreen,
        warnAmber = warnAmber,
    )
    val displayName = hostPref.alias.ifBlank { host.hostName }
    val isAndroidHost = host.platform.equals("android", ignoreCase = true)
    val platformLabel = when {
        isSelfHost -> "本机被控端"
        isAndroidHost -> "Android"
        else -> "Windows"
    }
    val liveBitmap = preview?.bitmap
    val showLive = visual.showLiveBitmap && hostPref.showLivePreview && liveBitmap != null
    val activeLivePipeline = if (
        mediaPipeline != null &&
        livePreviewRoomId == host.roomId &&
        hostPref.showLivePreview &&
        !visual.isScreenOff &&
        !visual.isPrivacy
    ) {
        mediaPipeline
    } else {
        null
    }
    val liveStreamForCard = activeLivePipeline != null
    val effectiveLocked = if (liveStreamForCard && livePreviewHostLocked != null) livePreviewHostLocked else visual.isLocked
    val liveDualStream = liveStreamForCard && livePreviewDualAtlas && !effectiveLocked
    var textureViewRef by remember(host.roomId) { mutableStateOf<TextureView?>(null) }
    val multiTiles = if (showLive && !effectiveLocked && hostPref.showLivePreview && preview.monitorPreviews.size >= 2) {
        preview.monitorPreviews
    } else {
        emptyList()
    }
    val effectiveMonitorSizes: List<Pair<Int, Int>> = when {
        multiTiles.size >= 2 -> multiTiles.take(2).map { tile ->
            (if (tile.width > 0) tile.width else tile.bitmap.width) to
                (if (tile.height > 0) tile.height else tile.bitmap.height)
        }
        knownMonitorSizes.size >= 2 -> knownMonitorSizes.take(2)
        else -> emptyList()
    }
    val expectDualWhileConnecting = !livePreviewFirstFrame && effectiveMonitorSizes.size >= 2
    val showDualLayout = !effectiveLocked && (liveDualStream || expectDualWhileConnecting)
    val predictedDualLayout = if (effectiveMonitorSizes.size >= 2) {
        computeDualAtlasLayout(
            effectiveMonitorSizes[0].first,
            effectiveMonitorSizes[0].second,
            effectiveMonitorSizes[1].first,
            effectiveMonitorSizes[1].second,
        )
    } else {
        null
    }
    val dualBounds = resolveDualAtlasBounds(
        videoSize = if (livePreviewFirstFrame && livePreviewDualAtlas) livePreviewVideoSize else null,
        monitorSizes = effectiveMonitorSizes,
        primaryHostSize = if (host.width.toInt() > 0 && host.height.toInt() > 0) {
            host.width.toInt() to host.height.toInt()
        } else {
            null
        },
    )
    val colors = MaterialTheme.colorScheme
    val baseDensity = LocalDensity.current
    val previewShape = remember { ContinuousRoundedRectangle(15.dp) }
    val previewRimColor = if (isDark) Color.White.copy(alpha = 0.14f) else Color.Black.copy(alpha = 0.08f)
    val cardSeamColor = if (!LocalEnableLiquidGlass.current) {
        if (isDark) Color(0xFF141518) else Color.White
    } else if (isDark) {
        Color(0xFF1B1B20)
    } else {
        Color(0xFFF6F7FA)
    }

    ShellCard(
        cornerRadius = 20.dp,
        modifier = if (multiTiles.isNotEmpty() || liveStreamForCard) {
            Modifier
        } else {
            Modifier
                .liquidPressScale()
                .clickable(onClick = onConnect)
        },
    ) {
        Column(modifier = Modifier.fillMaxWidth()) {
            if (activeLivePipeline != null) {
                val aspect = if (showDualLayout) {
                    if (livePreviewFirstFrame && livePreviewDualAtlas && livePreviewVideoSize != null) {
                        livePreviewVideoSize.first.toFloat() / livePreviewVideoSize.second.coerceAtLeast(1).toFloat()
                    } else {
                        predictedDualLayout?.aspectRatio ?: (832f / 1024f)
                    }
                } else {
                    when {
                        livePreviewFirstFrame && livePreviewVideoSize != null ->
                            computeMonitorPreviewAspect(livePreviewVideoSize.first, livePreviewVideoSize.second)
                        host.width.toInt() > 0 && host.height.toInt() > 0 ->
                            computeMonitorPreviewAspect(host.width.toInt(), host.height.toInt())
                        liveBitmap != null ->
                            computeMonitorPreviewAspect(liveBitmap.width, liveBitmap.height)
                        else -> 16f / 10f
                    }
                }
                val vSize = livePreviewVideoSize ?: (
                    if (showDualLayout) {
                        predictedDualLayout?.let { it.atlasW to it.atlasH } ?: (832 to 1024)
                    } else {
                        960 to 600
                    }
                )
                Box(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(start = 5.dp, end = 5.dp, top = 5.dp)
                        .then(if (isAndroidHost) Modifier.heightIn(max = 320.dp) else Modifier)
                        .aspectRatio(aspect)
                        .clip(previewShape)
                        .background(if (showDualLayout) cardSeamColor else Color(0xFF10141C))
                        .then(
                            if (showDualLayout) Modifier
                            else Modifier.border(0.75.dp, previewRimColor, previewShape),
                        ),
                ) {
                    AndroidView(
                        factory = { ctx ->
                            TextureView(ctx).apply {
                                isOpaque = true
                                surfaceTextureListener = activeLivePipeline
                                val fitTag = TextureFitTag(vSize.first, vSize.second)
                                val listener = android.view.View.OnLayoutChangeListener { v, left, top, right, bottom, _, _, _, _ ->
                                    val tv = v as TextureView
                                    val t = tv.tag as? TextureFitTag ?: return@OnLayoutChangeListener
                                    applyTextureAspectFit(tv, right - left, bottom - top, t.vw, t.vh)
                                }
                                fitTag.layoutListener = listener
                                tag = fitTag
                                addOnLayoutChangeListener(listener)
                                textureViewRef = this
                            }
                        },
                        update = { tv ->
                            textureViewRef = tv
                            val fitTag = (tv.tag as? TextureFitTag) ?: TextureFitTag().also { tv.tag = it }
                            fitTag.vw = vSize.first
                            fitTag.vh = vSize.second
                            if (tv.surfaceTextureListener !== activeLivePipeline) {
                                tv.surfaceTextureListener = activeLivePipeline
                            }
                            applyTextureAspectFit(tv, tv.width, tv.height, vSize.first, vSize.second)
                        },
                        onRelease = { tv ->
                            (tv.tag as? TextureFitTag)?.layoutListener?.let { tv.removeOnLayoutChangeListener(it) }
                            if (tv.surfaceTextureListener === activeLivePipeline) {
                                tv.surfaceTextureListener = null
                            }
                            if (textureViewRef === tv) {
                                textureViewRef = null
                            }
                        },
                        modifier = Modifier.fillMaxSize(),
                    )

                    androidx.compose.animation.AnimatedVisibility(
                        visible = !livePreviewFirstFrame,
                        exit = fadeOut(tween(140)),
                        modifier = Modifier.fillMaxSize(),
                    ) {
                        if (showDualLayout && multiTiles.size >= 2) {
                            Column(
                                modifier = Modifier
                                    .fillMaxSize()
                                    .background(cardSeamColor),
                                verticalArrangement = Arrangement.spacedBy(6.dp),
                            ) {
                                Image(
                                    bitmap = multiTiles[0].bitmap,
                                    contentDescription = null,
                                    contentScale = ContentScale.Fit,
                                    modifier = Modifier
                                        .weight(dualBounds.topEndFraction)
                                        .fillMaxWidth()
                                        .clip(previewShape)
                                        .background(Color(0xFF10141C))
                                        .border(0.75.dp, previewRimColor, previewShape),
                                )
                                Image(
                                    bitmap = multiTiles[1].bitmap,
                                    contentDescription = null,
                                    contentScale = ContentScale.Fit,
                                    modifier = Modifier
                                        .weight(dualBounds.bottomFraction)
                                        .fillMaxWidth()
                                        .clip(previewShape)
                                        .background(Color(0xFF10141C))
                                        .border(0.75.dp, previewRimColor, previewShape),
                                )
                            }
                        } else if (showDualLayout) {
                            Column(
                                modifier = Modifier
                                    .fillMaxSize()
                                    .background(cardSeamColor),
                                verticalArrangement = Arrangement.spacedBy(6.dp),
                            ) {
                                Box(
                                    modifier = Modifier
                                        .weight(dualBounds.topEndFraction)
                                        .fillMaxWidth()
                                        .clip(previewShape)
                                        .background(Color(0xFF10141C))
                                        .border(0.75.dp, previewRimColor, previewShape),
                                ) {
                                    if (liveBitmap != null) {
                                        Image(
                                            bitmap = liveBitmap,
                                            contentDescription = null,
                                            contentScale = ContentScale.Fit,
                                            modifier = Modifier.fillMaxSize(),
                                        )
                                    } else {
                                        HostPreviewFallbackWallpaper(
                                            isScreenOff = false,
                                            isPrivacy = false,
                                            modifier = Modifier.fillMaxSize(),
                                        )
                                    }
                                }
                                HostPreviewFallbackWallpaper(
                                    isScreenOff = false,
                                    isPrivacy = false,
                                    modifier = Modifier
                                        .weight(dualBounds.bottomFraction)
                                        .fillMaxWidth()
                                        .clip(previewShape)
                                        .border(0.75.dp, previewRimColor, previewShape),
                                )
                            }
                        } else if (liveBitmap != null) {
                            Image(
                                bitmap = liveBitmap,
                                contentDescription = null,
                                contentScale = ContentScale.Fit,
                                modifier = Modifier
                                    .fillMaxSize()
                                    .background(Color(0xFF10141C)),
                            )
                        } else {
                            HostPreviewFallbackWallpaper(
                                isScreenOff = false,
                                isPrivacy = false,
                                modifier = Modifier.fillMaxSize(),
                            )
                        }
                    }

                    if (showDualLayout && livePreviewFirstFrame) {
                        DualAtlasG2MaskOverlay(
                            shape = previewShape,
                            dualBounds = dualBounds,
                            seamColor = cardSeamColor,
                            rimColor = previewRimColor,
                            modifier = Modifier.fillMaxSize(),
                        )
                    }

                    if (showDualLayout) {
                        val useWeightedGap = dualBounds.gapFraction > 0.001f
                        Column(modifier = Modifier.fillMaxSize()) {
                            listOf(
                                Triple(0, "屏1", dualBounds.topEndFraction),
                                Triple(1, "屏2", dualBounds.bottomFraction),
                            ).forEachIndexed { idx, (monIdx, label, tileWeight) ->
                                if (idx > 0) {
                                    if (useWeightedGap) {
                                        Spacer(
                                            modifier = Modifier
                                                .fillMaxWidth()
                                                .weight(dualBounds.gapFraction),
                                        )
                                    } else {
                                        Spacer(
                                            modifier = Modifier
                                                .fillMaxWidth()
                                                .height(6.dp),
                                        )
                                    }
                                }
                                Box(
                                    modifier = Modifier
                                        .weight(tileWeight)
                                        .fillMaxWidth()
                                        .clip(previewShape)
                                        .testTag("HostPreviewMonitor_$monIdx")
                                        .clickable {
                                            onPreparePreviewHandoff(
                                                if (livePreviewFirstFrame) {
                                                    captureTextureSnapshot(
                                                        textureViewRef,
                                                        true,
                                                        monIdx,
                                                        dualBounds.topEndFraction,
                                                        dualBounds.bottomStartFraction,
                                                    )
                                                } else {
                                                    null
                                                },
                                            )
                                            onConnectMonitor(monIdx)
                                        },
                                ) {
                                    PreviewCornerPill(
                                        text = label,
                                        dotColor = if (monIdx == 0) okGreen else Color(0xFF38BDF8),
                                        modifier = Modifier
                                            .align(Alignment.TopStart)
                                            .padding(5.dp),
                                    )
                                }
                            }
                        }
                    } else {
                        Box(
                            modifier = Modifier
                                .fillMaxSize()
                                .clickable {
                                    onPreparePreviewHandoff(
                                        if (livePreviewFirstFrame) {
                                            captureTextureSnapshot(textureViewRef, false, null)
                                        } else {
                                            null
                                        },
                                    )
                                    onConnect()
                                },
                        ) {
                            Row(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .align(Alignment.TopCenter)
                                    .padding(5.dp),
                                horizontalArrangement = Arrangement.SpaceBetween,
                                verticalAlignment = Alignment.CenterVertically,
                            ) {
                                PreviewCornerPill(
                                    text = if (effectiveLocked) "已锁屏" else "实时",
                                    dotColor = if (effectiveLocked) warnAmber else okGreen,
                                )
                                PreviewCornerPill(
                                    text = platformLabel,
                                    showWindowsGlyph = !isAndroidHost,
                                    showAndroidGlyph = isAndroidHost,
                                )
                            }
                        }
                    }
                }
            } else if (multiTiles.isNotEmpty()) {
                // Unlocked dual/multi-monitor vertically stacked equal-width proportional viewports
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(start = 5.dp, end = 5.dp, top = 5.dp),
                    verticalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    multiTiles.forEach { tile ->
                        val tileW = if (tile.width > 0) tile.width else tile.bitmap.width
                        val tileH = if (tile.height > 0) tile.height else tile.bitmap.height
                        val monLabel = if (visual.isCachedFallback) {
                            "屏${tile.monitorIndex + 1} · 缓存"
                        } else {
                            "屏${tile.monitorIndex + 1}"
                        }
                        val rightLabel = if (tileW > 0 && tileH > 0) {
                            "${tileW}×${tileH}"
                        } else {
                            "Windows"
                        }
                        Box(
                            modifier = Modifier
                                .fillMaxWidth()
                                .aspectRatio(computeMonitorPreviewAspect(tileW, tileH))
                                .liquidPressScale(pressedScale = 0.985f)
                                .clip(previewShape)
                                .background(Color(0xFF10141C))
                                .border(0.75.dp, previewRimColor, previewShape)
                                .testTag("HostPreviewMonitor_${tile.monitorIndex}")
                                .clickable { onConnectMonitor(tile.monitorIndex) },
                        ) {
                            Image(
                                bitmap = tile.bitmap,
                                contentDescription = "$displayName $monLabel",
                                contentScale = ContentScale.Fit,
                                modifier = Modifier.fillMaxSize(),
                            )
                            Box(
                                modifier = Modifier
                                    .fillMaxSize()
                                    .background(
                                        Brush.verticalGradient(
                                            0f to Color.Black.copy(alpha = 0.22f),
                                            0.28f to Color.Transparent,
                                        ),
                                    ),
                            )
                            Row(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .align(Alignment.TopCenter)
                                    .padding(5.dp),
                                horizontalArrangement = Arrangement.SpaceBetween,
                                verticalAlignment = Alignment.CenterVertically,
                            ) {
                                PreviewCornerPill(
                                    text = monLabel,
                                    dotColor = if (tile.isPrimary) okGreen else Color(0xFF38BDF8),
                                )
                                PreviewCornerPill(
                                    text = rightLabel,
                                    showWindowsGlyph = true,
                                )
                            }
                        }
                    }
                }
            } else {
                // Single-monitor zero-crop aspect-fit viewport (tight 5.dp inset)
                val singleAspect = when {
                    liveBitmap != null -> computeMonitorPreviewAspect(liveBitmap.width, liveBitmap.height)
                    host.width.toInt() > 0 && host.height.toInt() > 0 ->
                        computeMonitorPreviewAspect(host.width.toInt(), host.height.toInt())
                    else -> 16f / 10f
                }
                Box(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(start = 5.dp, end = 5.dp, top = 5.dp)
                        .then(if (isAndroidHost) Modifier.heightIn(max = 320.dp) else Modifier)
                        .aspectRatio(singleAspect)
                        .clip(previewShape)
                        .background(Color(0xFF10141C))
                        .border(0.75.dp, previewRimColor, previewShape),
                ) {
                if (showLive) {
                    Image(
                        bitmap = liveBitmap,
                        contentDescription = "$displayName 实时预览",
                        contentScale = ContentScale.Fit,
                        modifier = Modifier.fillMaxSize(),
                    )
                    // Whisper-light top scrim solely for micro-pill legibility; zero bottom bar!
                    Box(
                        modifier = Modifier
                            .fillMaxSize()
                            .background(
                                Brush.verticalGradient(
                                    0f to Color.Black.copy(alpha = 0.22f),
                                    0.28f to Color.Transparent,
                                ),
                            ),
                    )
                } else {
                    HostPreviewFallbackWallpaper(
                        isScreenOff = visual.isScreenOff,
                        isPrivacy = visual.isPrivacy || !hostPref.showLivePreview,
                        modifier = Modifier.fillMaxSize(),
                    )
                    val hintTitle = if (!hostPref.showLivePreview) "已隐藏首页预览" else visual.fallbackHint
                    val hintSub = if (!hostPref.showLivePreview) "点击画面直接控制" else visual.fallbackSubHint
                    if (hintTitle != null) {
                        Column(
                            modifier = Modifier
                                .align(Alignment.Center)
                                .clip(ContinuousRoundedRectangle(14.dp))
                                .background(Color(0x660B1220))
                                .border(0.6.dp, Color.White.copy(alpha = 0.22f), ContinuousRoundedRectangle(14.dp))
                                .padding(horizontal = 13.dp, vertical = 7.dp),
                            horizontalAlignment = Alignment.CenterHorizontally,
                            verticalArrangement = Arrangement.spacedBy(2.dp),
                        ) {
                            Row(
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(6.dp),
                            ) {
                                Icon(
                                    imageVector = when {
                                        !hostPref.showLivePreview || visual.isPrivacy -> GlassIcons.EyeSlash
                                        visual.isLocked -> GlassIcons.Lock
                                        visual.isScreenOff -> GlassIcons.Power
                                        else -> GlassIcons.Display
                                    },
                                    contentDescription = null,
                                    tint = Color.White,
                                    modifier = Modifier.size(13.5.dp),
                                )
                                Text(
                                    text = hintTitle,
                                    color = Color.White,
                                    fontSize = 12.sp,
                                    fontWeight = FontWeight.SemiBold,
                                    maxLines = 1,
                                )
                            }
                            if (!hintSub.isNullOrBlank()) {
                                Text(
                                    text = hintSub,
                                    color = Color.White.copy(alpha = 0.78f),
                                    fontSize = 10.sp,
                                    maxLines = 1,
                                )
                            }
                        }
                    }
                }

                // Ultra-slim frosted micro-pills with clamped font scale
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .align(Alignment.TopCenter)
                        .padding(5.dp),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    PreviewCornerPill(
                        text = visual.badgeLabel,
                        dotColor = visual.badgeDotColor,
                    )
                    PreviewCornerPill(
                        text = platformLabel,
                        showWindowsGlyph = !isAndroidHost,
                        showAndroidGlyph = isAndroidHost,
                    )
                }
            }
            }

            // Slim Liquid Glass footer strip BELOW preview + centered quick lock/unlock pill + settings gear button
            val showQuickAction = !isSelfHost && !visual.isScreenOff && (onQuickLock != null || onQuickUnlock != null)
            CompositionLocalProvider(
                LocalDensity provides Density(
                    density = baseDensity.density,
                    fontScale = baseDensity.fontScale.coerceIn(0.90f, 1.05f),
                ),
            ) {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .then(
                            if (showDualLayout) {
                                Modifier.clickable {
                                    onPreparePreviewHandoff(
                                        if (livePreviewFirstFrame && liveDualStream) {
                                            captureTextureSnapshot(
                                                textureViewRef,
                                                true,
                                                0,
                                                dualBounds.topEndFraction,
                                                dualBounds.bottomStartFraction,
                                            )
                                        } else {
                                            null
                                        },
                                    )
                                    onConnectMonitor(0)
                                }
                            } else if (liveStreamForCard) {
                                Modifier.clickable {
                                    onPreparePreviewHandoff(
                                        if (livePreviewFirstFrame) {
                                            captureTextureSnapshot(textureViewRef, false, null)
                                        } else {
                                            null
                                        },
                                    )
                                    onConnect()
                                }
                            } else if (multiTiles.isNotEmpty()) {
                                Modifier.clickable { onConnectMonitor(0) }
                            } else {
                                Modifier
                            }
                        )
                        .padding(horizontal = 8.dp, vertical = 4.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    Box(
                        modifier = Modifier
                            .weight(1f)
                            .padding(start = 2.dp),
                        contentAlignment = Alignment.CenterStart,
                    ) {
                        Text(
                            text = displayName,
                            color = colors.onSurface,
                            fontSize = 13.5.sp,
                            fontWeight = FontWeight.SemiBold,
                            maxLines = 1,
                            softWrap = false,
                            overflow = TextOverflow.Ellipsis,
                            style = TextStyle(
                                lineHeight = 16.sp,
                                platformStyle = PlatformTextStyle(includeFontPadding = false),
                                lineHeightStyle = LineHeightStyle(
                                    alignment = LineHeightStyle.Alignment.Center,
                                    trim = LineHeightStyle.Trim.Both,
                                ),
                            ),
                        )
                    }
                    if (showQuickAction) {
                        val actionBg = if (effectiveLocked) {
                            accent.copy(alpha = if (isDark) 0.22f else 0.12f)
                        } else if (isDark) {
                            Color.White.copy(alpha = 0.09f)
                        } else {
                            Color.Black.copy(alpha = 0.05f)
                        }
                        val actionRim = if (effectiveLocked) {
                            accent.copy(alpha = if (isDark) 0.45f else 0.30f)
                        } else if (isDark) {
                            Color.White.copy(alpha = 0.18f)
                        } else {
                            Color.Black.copy(alpha = 0.08f)
                        }
                        val actionFg = if (effectiveLocked) accent else colors.onSurfaceVariant
                        val actionLabel = when {
                            silentActionInProgress && effectiveLocked -> "解锁中"
                            silentActionInProgress -> "锁屏中"
                            effectiveLocked -> "解锁"
                            else -> "锁屏"
                        }
                        Row(
                            modifier = Modifier
                                .height(28.dp)
                                .liquidPressScale(enabled = !silentActionInProgress, pressedScale = 0.94f)
                                .clip(ContinuousCapsule)
                                .background(actionBg)
                                .border(0.65.dp, actionRim, ContinuousCapsule)
                                .testTag("HostQuickLockButton_${host.roomId}")
                                .clickable(enabled = !silentActionInProgress) {
                                    if (effectiveLocked) {
                                        onQuickUnlock?.invoke()
                                    } else {
                                        onQuickLock?.invoke()
                                    }
                                }
                                .padding(horizontal = 11.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(4.dp, Alignment.CenterHorizontally),
                        ) {
                            if (silentActionInProgress) {
                                CircularProgressIndicator(
                                    modifier = Modifier.size(11.dp),
                                    strokeWidth = 1.5.dp,
                                    color = actionFg,
                                )
                            } else {
                                Icon(
                                    imageVector = if (effectiveLocked) GlassIcons.Unlock else GlassIcons.Lock,
                                    contentDescription = actionLabel,
                                    tint = actionFg,
                                    modifier = Modifier.size(12.dp),
                                )
                            }
                            Text(
                                text = actionLabel,
                                color = actionFg,
                                fontSize = 12.sp,
                                fontWeight = FontWeight.SemiBold,
                                maxLines = 1,
                                softWrap = false,
                                textAlign = TextAlign.Center,
                                style = TextStyle(
                                    lineHeight = 12.sp,
                                    platformStyle = PlatformTextStyle(includeFontPadding = false),
                                    lineHeightStyle = LineHeightStyle(
                                        alignment = LineHeightStyle.Alignment.Center,
                                        trim = LineHeightStyle.Trim.Both,
                                    ),
                                ),
                            )
                        }
                    }
                    val settingsButton: @Composable () -> Unit = {
                        Box(
                            modifier = Modifier
                                .size(32.dp)
                                .liquidPressScale(pressedScale = 0.90f)
                                .clip(CircleShape)
                                .clickable(onClick = onOpenSettings),
                            contentAlignment = Alignment.Center,
                        ) {
                            Box(
                                modifier = Modifier
                                    .size(26.dp)
                                    .clip(CircleShape)
                                    .background(if (isDark) Color.White.copy(alpha = 0.10f) else Color.Black.copy(alpha = 0.055f))
                                    .border(
                                        0.65.dp,
                                        if (isDark) Color.White.copy(alpha = 0.22f) else Color.Black.copy(alpha = 0.08f),
                                        CircleShape,
                                    ),
                                contentAlignment = Alignment.Center,
                            ) {
                                Icon(
                                    imageVector = GlassIcons.Settings,
                                    contentDescription = "单机设置",
                                    tint = colors.onSurfaceVariant,
                                    modifier = Modifier.size(13.5.dp),
                                )
                            }
                        }
                    }
                    if (showQuickAction) {
                        Box(
                            modifier = Modifier.weight(1f),
                            contentAlignment = Alignment.CenterEnd,
                        ) {
                            settingsButton()
                        }
                    } else {
                        settingsButton()
                    }
                }
            }
        }
    }
}

@Composable
private fun HostSettingsDialog(
    host: FfiOnlineHost,
    pref: HostDevicePrefs,
    hasSavedUnlockPassword: Boolean,
    isPaired: Boolean,
    silentActionInProgress: Boolean,
    accent: Color,
    okGreen: Color,
    warnAmber: Color,
    isDark: Boolean,
    onDismiss: () -> Unit,
    onUpdatePref: ((HostDevicePrefs) -> HostDevicePrefs) -> Unit,
    onSaveUnlockPassword: (String) -> Boolean,
    onClearUnlockPassword: () -> Unit,
    onPowerAction: (FfiSystemAction) -> Unit,
    onRemovePaired: () -> Unit,
    onRefreshPreview: () -> Unit,
    isSelfHost: Boolean = false,
    effectiveLocked: Boolean = host.locked,
) {
    val context = LocalContext.current
    val colors = MaterialTheme.colorScheme
    val displayName = pref.alias.ifBlank { host.hostName }
    val errRed = colors.error
    val baseDensity = LocalDensity.current

    var pendingPowerConfirm by remember { mutableStateOf<String?>(null) } // "reboot" | "shutdown"
    var confirmRemove by remember { mutableStateOf(false) }
    var editingAlias by remember { mutableStateOf(false) }
    var aliasInput by remember(pref.alias, host.hostName) { mutableStateOf(pref.alias.ifBlank { host.hostName }) }
    var showPasswordEditor by remember { mutableStateOf(false) }
    var passwordInput by remember { mutableStateOf("") }

    val rowBg = if (isDark) Color.White.copy(alpha = 0.06f) else Color.Black.copy(alpha = 0.035f)
    val rowRim = if (isDark) Color.White.copy(alpha = 0.14f) else Color.Black.copy(alpha = 0.06f)

    LiquidGlassDialog(
        onDismissRequest = onDismiss,
        title = displayName,
        darkSurface = isDark,
        maxWidthDp = 360.dp,
        headerTrailing = {
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(5.dp),
            ) {
                Box(
                    modifier = Modifier
                        .size(7.dp)
                        .clip(CircleShape)
                        .background(if (effectiveLocked) warnAmber else okGreen),
                )
                Text(
                    text = if (effectiveLocked) "锁屏" else "在线",
                    color = colors.onSurfaceVariant,
                    fontSize = 11.5.sp,
                    fontWeight = FontWeight.Medium,
                )
            }
        },
        dismissButton = {
            LiquidGlassActionButton(
                label = "关闭",
                darkSurface = isDark,
                onClick = onDismiss,
                modifier = Modifier
                    .fillMaxWidth()
                    .defaultMinSize(minHeight = 44.dp),
            )
        },
    ) {
        CompositionLocalProvider(
            LocalDensity provides Density(
                density = baseDensity.density,
                fontScale = baseDensity.fontScale.coerceIn(0.90f, 1.05f),
            ),
        ) {
            Column(
                modifier = Modifier.fillMaxWidth(),
                verticalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                Text(
                    text = if (host.width.toInt() > 0 && host.height.toInt() > 0) {
                        "${host.width}×${host.height} · ${host.fps}Hz · E2EE 端到端加密"
                    } else if (host.platform.equals("android", ignoreCase = true)) {
                        "Android 被控端 · E2EE 端到端加密"
                    } else {
                        "Windows 远程主机 · E2EE 端到端加密"
                    },
                    color = colors.onSurfaceVariant,
                    fontSize = 11.5.sp,
                )

                // Tier B: Out-of-session quick power controls (disabled for self-host)
                if (!isSelfHost) {
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .clip(ContinuousRoundedRectangle(14.dp))
                        .background(rowBg)
                        .border(0.65.dp, rowRim, ContinuousRoundedRectangle(14.dp))
                        .padding(10.dp),
                    verticalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Text(
                            text = "场外快捷电源",
                            color = colors.onSurfaceVariant,
                            fontSize = 11.5.sp,
                            fontWeight = FontWeight.SemiBold,
                        )
                        if (silentActionInProgress) {
                            Row(
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(5.dp),
                            ) {
                                CircularProgressIndicator(
                                    modifier = Modifier.size(11.dp),
                                    strokeWidth = 1.6.dp,
                                    color = accent,
                                )
                                Text("发送中...", color = accent, fontSize = 10.5.sp)
                            }
                        }
                    }
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        PowerActionTile(
                            label = "锁屏",
                            icon = GlassIcons.Lock,
                            tint = colors.onSurface,
                            bg = if (isDark) Color.White.copy(alpha = 0.08f) else Color.White.copy(alpha = 0.72f),
                            rim = rowRim,
                            enabled = !silentActionInProgress,
                            modifier = Modifier.weight(1f),
                            onClick = {
                                pendingPowerConfirm = null
                                onPowerAction(FfiSystemAction.LockScreen)
                            },
                        )
                        PowerActionTile(
                            label = "重启",
                            icon = GlassIcons.Restart,
                            tint = warnAmber,
                            bg = warnAmber.copy(alpha = if (isDark) 0.16f else 0.10f),
                            rim = warnAmber.copy(alpha = 0.30f),
                            enabled = !silentActionInProgress,
                            modifier = Modifier.weight(1f),
                            onClick = { pendingPowerConfirm = "reboot" },
                        )
                        PowerActionTile(
                            label = "关机",
                            icon = GlassIcons.Power,
                            tint = errRed,
                            bg = errRed.copy(alpha = if (isDark) 0.16f else 0.10f),
                            rim = errRed.copy(alpha = 0.30f),
                            enabled = !silentActionInProgress,
                            modifier = Modifier.weight(1f),
                            onClick = { pendingPowerConfirm = "shutdown" },
                        )
                    }

                    val confirmAct = pendingPowerConfirm
                    if (confirmAct != null) {
                        val isShutdown = confirmAct == "shutdown"
                        val tone = if (isShutdown) errRed else warnAmber
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .clip(ContinuousRoundedRectangle(10.dp))
                                .background(tone.copy(alpha = if (isDark) 0.18f else 0.10f))
                                .border(0.75.dp, tone.copy(alpha = 0.36f), ContinuousRoundedRectangle(10.dp))
                                .padding(horizontal = 10.dp, vertical = 7.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.SpaceBetween,
                        ) {
                            Text(
                                text = "确认${if (isShutdown) "关机" else "重启"}？",
                                color = colors.onSurface,
                                fontSize = 12.sp,
                                fontWeight = FontWeight.SemiBold,
                            )
                            Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                                SmallActionPill(
                                    label = "取消",
                                    color = colors.onSurfaceVariant,
                                    onClick = { pendingPowerConfirm = null },
                                )
                                SmallActionPill(
                                    label = "确认",
                                    color = tone,
                                    onClick = {
                                        pendingPowerConfirm = null
                                        onPowerAction(
                                            if (isShutdown) FfiSystemAction.Shutdown
                                            else FfiSystemAction.Restart,
                                        )
                                    },
                                )
                            }
                        }
                    }
                }
                }

                // Tier A: Per-host preferences & security
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .clip(ContinuousRoundedRectangle(14.dp))
                        .background(rowBg)
                        .border(0.65.dp, rowRim, ContinuousRoundedRectangle(14.dp))
                        .padding(horizontal = 12.dp, vertical = 10.dp),
                    verticalArrangement = Arrangement.spacedBy(9.dp),
                ) {
                    // 1. Per-host unlock credential
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.SpaceBetween,
                    ) {
                        Column(modifier = Modifier.weight(1f)) {
                            Row(
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(6.dp),
                            ) {
                                Text(
                                    text = "解锁密码",
                                    color = colors.onSurface,
                                    fontSize = 13.sp,
                                    fontWeight = FontWeight.SemiBold,
                                )
                                Text(
                                    text = if (hasSavedUnlockPassword) "已加密" else "未设置",
                                    color = if (hasSavedUnlockPassword) okGreen else colors.onSurfaceVariant,
                                    fontSize = 10.sp,
                                    fontWeight = FontWeight.SemiBold,
                                    modifier = Modifier
                                        .clip(ContinuousCapsule)
                                        .background(
                                            (if (hasSavedUnlockPassword) okGreen else colors.onSurfaceVariant)
                                                .copy(alpha = 0.14f),
                                        )
                                        .padding(horizontal = 6.dp, vertical = 1.dp),
                                )
                            }
                            Text(
                                text = "仅本机 Keystore 存储",
                                color = colors.onSurfaceVariant,
                                fontSize = 10.5.sp,
                            )
                        }
                        Row(horizontalArrangement = Arrangement.spacedBy(2.dp)) {
                            SmallActionPill(
                                label = if (hasSavedUnlockPassword) "修改" else "录入",
                                color = accent,
                                onClick = {
                                    passwordInput = ""
                                    showPasswordEditor = true
                                },
                            )
                            if (hasSavedUnlockPassword) {
                                SmallActionPill(
                                    label = "清除",
                                    color = errRed,
                                    onClick = {
                                        onClearUnlockPassword()
                                        Toast.makeText(context, "已清除此主机解锁密码", Toast.LENGTH_SHORT).show()
                                    },
                                )
                            }
                        }
                    }

                    HorizontalDivider(color = colors.outlineVariant.copy(alpha = 0.55f))

                    // 2. Local alias
                    if (!editingAlias) {
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .clickable {
                                    aliasInput = pref.alias.ifBlank { host.hostName }
                                    editingAlias = true
                                }
                                .padding(vertical = 2.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.SpaceBetween,
                        ) {
                            Text(
                                text = "本地备注名",
                                color = colors.onSurface,
                                fontSize = 13.sp,
                                fontWeight = FontWeight.Medium,
                            )
                            Row(
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(2.dp),
                            ) {
                                Text(
                                    text = displayName,
                                    color = colors.onSurfaceVariant,
                                    fontSize = 12.sp,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                                Icon(
                                    imageVector = GlassIcons.ChevronRight,
                                    contentDescription = null,
                                    tint = colors.onSurfaceVariant,
                                    modifier = Modifier.size(14.dp),
                                )
                            }
                        }
                    } else {
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(6.dp),
                        ) {
                            LiquidGlassTextField(
                                value = aliasInput,
                                onValueChange = { aliasInput = it.take(32) },
                                placeholder = host.hostName,
                                singleLine = true,
                                darkSurface = isDark,
                                modifier = Modifier.weight(1f),
                            )
                            SmallActionPill(
                                label = "保存",
                                color = accent,
                                onClick = {
                                    val cleaned = aliasInput.trim()
                                    val savedAlias = if (cleaned == host.hostName) "" else cleaned
                                    onUpdatePref { it.copy(alias = savedAlias) }
                                    editingAlias = false
                                },
                            )
                        }
                    }

                    HorizontalDivider(color = colors.outlineVariant.copy(alpha = 0.55f))

                    // 3. Default FPS
                    Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                        Text(
                            text = "默认启动帧率",
                            color = colors.onSurface,
                            fontSize = 13.sp,
                            fontWeight = FontWeight.Medium,
                        )
                        val fpsChoices = listOf(
                            "global" to "全局",
                            "60" to "60",
                            "90" to "90",
                            "120" to "120",
                            "max" to "Max",
                        )
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.spacedBy(5.dp),
                        ) {
                            fpsChoices.forEach { (key, label) ->
                                val selected = pref.defaultFpsMode == key
                                Box(
                                    modifier = Modifier
                                        .weight(1f)
                                        .clip(ContinuousRoundedRectangle(9.dp))
                                        .background(
                                            if (selected) accent.copy(alpha = if (isDark) 0.24f else 0.14f)
                                            else (if (isDark) Color.White.copy(alpha = 0.06f) else Color.Black.copy(alpha = 0.04f)),
                                        )
                                        .border(
                                            0.7.dp,
                                            if (selected) accent.copy(alpha = 0.45f) else Color.Transparent,
                                            ContinuousRoundedRectangle(9.dp),
                                        )
                                        .clickable { onUpdatePref { it.copy(defaultFpsMode = key) } }
                                        .padding(vertical = 6.dp),
                                    contentAlignment = Alignment.Center,
                                ) {
                                    Text(
                                        text = label,
                                        color = if (selected) accent else colors.onSurfaceVariant,
                                        fontSize = 11.5.sp,
                                        fontWeight = if (selected) FontWeight.SemiBold else FontWeight.Medium,
                                        maxLines = 1,
                                    )
                                }
                            }
                        }
                    }

                    HorizontalDivider(color = colors.outlineVariant.copy(alpha = 0.55f))

                    // 4. Auto privacy screen
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clickable { onUpdatePref { it.copy(autoPrivacyScreen = !it.autoPrivacyScreen) } },
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.SpaceBetween,
                    ) {
                        Text(
                            text = "连入自动防窥黑屏",
                            color = colors.onSurface,
                            fontSize = 13.sp,
                            fontWeight = FontWeight.Medium,
                        )
                        LiquidGlassSwitch(
                            checked = pref.autoPrivacyScreen,
                            onCheckedChange = { on -> onUpdatePref { it.copy(autoPrivacyScreen = on) } },
                            accentColor = accent,
                        )
                    }

                    HorizontalDivider(color = colors.outlineVariant.copy(alpha = 0.55f))

                    // 5. Home preview toggle + refresh
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clickable { onUpdatePref { it.copy(showLivePreview = !it.showLivePreview) } },
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.SpaceBetween,
                    ) {
                        Column(modifier = Modifier.weight(1f)) {
                            Text(
                                text = "首页实时缩略预览",
                                color = colors.onSurface,
                                fontSize = 13.sp,
                                fontWeight = FontWeight.Medium,
                            )
                            Text(
                                text = "关闭后仅显示磨砂壁纸",
                                color = colors.onSurfaceVariant,
                                fontSize = 10.5.sp,
                            )
                        }
                        LiquidGlassSwitch(
                            checked = pref.showLivePreview,
                            onCheckedChange = { on ->
                                onUpdatePref { it.copy(showLivePreview = on) }
                                if (on) onRefreshPreview()
                            },
                            accentColor = accent,
                        )
                    }
                }

                // Bottom metadata row: blurred Room ID + optional remove pairing
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(horizontal = 2.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.SpaceBetween,
                ) {
                    BlurredSecretChip(
                        prefixLabel = "ID ",
                        secretText = abbreviateDeviceId(host.roomId),
                        revealDurationSec = 5,
                        accent = accent,
                        textColor = colors.onSurfaceVariant,
                        fontSize = 11.sp,
                        copyValueOnTapWhenRevealed = host.roomId,
                    )
                    if (isPaired) {
                        if (!confirmRemove) {
                            Text(
                                text = "移除配对",
                                color = errRed,
                                fontSize = 12.sp,
                                fontWeight = FontWeight.SemiBold,
                                modifier = Modifier
                                    .clip(ContinuousCapsule)
                                    .clickable { confirmRemove = true }
                                    .padding(horizontal = 8.dp, vertical = 4.dp),
                            )
                        } else {
                            Row(horizontalArrangement = Arrangement.spacedBy(4.dp)) {
                                SmallActionPill(
                                    label = "取消",
                                    color = colors.onSurfaceVariant,
                                    onClick = { confirmRemove = false },
                                )
                                SmallActionPill(
                                    label = "确认移除",
                                    color = errRed,
                                    onClick = onRemovePaired,
                                )
                            }
                        }
                    }
                }
            }
        }
    }

    if (showPasswordEditor) {
        LiquidGlassDialog(
            onDismissRequest = { showPasswordEditor = false },
            title = "单机解锁密码",
            darkSurface = isDark,
            maxWidthDp = 340.dp,
            confirmButton = {
                LiquidGlassActionButton(
                    label = "加密保存",
                    enabled = passwordInput.isNotEmpty(),
                    primary = true,
                    darkSurface = isDark,
                    onClick = {
                        val ok = onSaveUnlockPassword(passwordInput)
                        passwordInput = ""
                        showPasswordEditor = false
                        Toast.makeText(
                            context,
                            if (ok) "已在本机 Keystore 加密保存" else "保存失败，请重试",
                            Toast.LENGTH_SHORT,
                        ).show()
                    },
                )
            },
            dismissButton = {
                LiquidGlassActionButton(
                    label = "取消",
                    darkSurface = isDark,
                    onClick = {
                        passwordInput = ""
                        showPasswordEditor = false
                    },
                )
            },
        ) {
            Text(
                text = "输入「$displayName」的 Windows 密码或 PIN，仅在本机硬件 Keystore 加密存储，绝不上传服务器。",
                color = colors.onSurfaceVariant,
                fontSize = 12.sp,
                lineHeight = 17.sp,
            )
            LiquidGlassTextField(
                value = passwordInput,
                onValueChange = { passwordInput = it.take(128) },
                placeholder = "Windows 密码或 PIN",
                singleLine = true,
                visualTransformation = PasswordVisualTransformation(),
                darkSurface = isDark,
                modifier = Modifier.fillMaxWidth(),
            )
        }
    }
}

@Composable
private fun PowerActionTile(
    label: String,
    icon: androidx.compose.ui.graphics.vector.ImageVector,
    tint: Color,
    bg: Color,
    rim: Color,
    enabled: Boolean,
    modifier: Modifier = Modifier,
    onClick: () -> Unit,
) {
    Column(
        modifier = modifier
            .liquidPressScale(enabled = enabled, pressedScale = 0.94f)
            .clip(ContinuousRoundedRectangle(12.dp))
            .background(bg)
            .border(0.7.dp, rim, ContinuousRoundedRectangle(12.dp))
            .clickable(enabled = enabled, onClick = onClick)
            .padding(vertical = 9.dp, horizontal = 4.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.spacedBy(3.dp),
    ) {
        Icon(
            imageVector = icon,
            contentDescription = label,
            tint = if (enabled) tint else tint.copy(alpha = 0.45f),
            modifier = Modifier.size(17.dp),
        )
        Text(
            text = label,
            color = if (enabled) tint else tint.copy(alpha = 0.45f),
            fontSize = 11.5.sp,
            fontWeight = FontWeight.SemiBold,
            maxLines = 1,
            textAlign = TextAlign.Center,
            style = TextStyle(
                lineHeight = 13.sp,
                platformStyle = PlatformTextStyle(includeFontPadding = false),
                lineHeightStyle = LineHeightStyle(
                    alignment = LineHeightStyle.Alignment.Center,
                    trim = LineHeightStyle.Trim.Both,
                ),
            ),
        )
    }
}
