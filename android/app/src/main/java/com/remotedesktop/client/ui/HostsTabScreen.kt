package com.remotedesktop.client.ui

import android.widget.Toast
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
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.CornerRadius
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.remotedesktop.client.bridge.HostPreviewUiState
import com.remotedesktop.client.ui.icons.GlassIcons
import com.remotedesktop.client.ui.liquid.liquidPressScale
import com.remotedesktop.client.ui.theme.appleAccentColor
import com.remotedesktop.client.ui.theme.isInDarkTheme
import uniffi.core_client_ffi.FfiHostScreenState
import uniffi.core_client_ffi.FfiOnlineHost
import uniffi.core_client_ffi.FfiPairedHost
import uniffi.core_client_ffi.FfiRelayConfig
import uniffi.core_client_ffi.FfiSessionState

@Composable
internal fun HostsTabScreen(
    topInset: Dp,
    startInset: Dp,
    endInset: Dp,
    bottomBarClearance: Dp,
    importedRelayConfig: FfiRelayConfig?,
    onlineHosts: List<FfiOnlineHost>,
    hostPreviews: Map<String, HostPreviewUiState> = emptyMap(),
    isDiscoveringHosts: Boolean,
    pairedHosts: List<FfiPairedHost>,
    sessionState: FfiSessionState,
    statusMessage: String?,
    lastError: String?,
    onOpenVpsConfig: () -> Unit,
    onPasteVpsKey: (String) -> Unit,
    onRefreshOnlineHosts: () -> Unit,
    onConnectOnlineHost: (FfiOnlineHost) -> Unit,
    onConnectPairedHost: (String) -> Unit,
    onRemovePairedHost: (String) -> Unit,
    onDismissError: () -> Unit,
) {
    val context = LocalContext.current
    val accent = appleAccentColor()
    val isDark = isInDarkTheme()
    val okGreen = if (isDark) Color(0xFF30D158) else Color(0xFF16A34A)
    val warnAmber = if (isDark) Color(0xFFFF9F0A) else Color(0xFFD97706)
    val errRed = MaterialTheme.colorScheme.error
    val colors = MaterialTheme.colorScheme

    val onlineRoomIds = remember(onlineHosts) { onlineHosts.map { it.roomId }.toSet() }
    val offlinePaired = remember(pairedHosts, onlineRoomIds) {
        pairedHosts.filterNot { it.roomId in onlineRoomIds }
    }

    LazyColumn(
        contentPadding = PaddingValues(
            start = startInset + 16.dp,
            end = endInset + 16.dp,
            top = topInset + 12.dp,
            bottom = bottomBarClearance + 16.dp,
        ),
        verticalArrangement = Arrangement.spacedBy(14.dp),
        modifier = Modifier.fillMaxSize(),
    ) {
        item {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = 2.dp, vertical = 4.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.SpaceBetween,
            ) {
                Column(modifier = Modifier.weight(1f)) {
                    Text(
                        text = "我的电脑",
                        color = colors.onBackground,
                        fontSize = 28.sp,
                        fontWeight = FontWeight.Bold,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                    Text(
                        text = if (importedRelayConfig != null) {
                            "私有节点 · ${extractRelayHost(importedRelayConfig.wssUrl)}"
                        } else {
                            "Relay Desktop · 端到端加密远控"
                        },
                        color = colors.onSurfaceVariant,
                        fontSize = 12.5.sp,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }

                Spacer(Modifier.width(8.dp))
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    if (importedRelayConfig != null) {
                        HeaderIconButton(
                            onClick = onRefreshOnlineHosts,
                            contentDescription = "刷新在线电脑",
                        ) {
                            if (isDiscoveringHosts) {
                                CircularProgressIndicator(
                                    modifier = Modifier.size(18.dp),
                                    strokeWidth = 2.dp,
                                    color = accent,
                                )
                            } else {
                                Icon(
                                    imageVector = GlassIcons.Refresh,
                                    contentDescription = "刷新",
                                    tint = colors.onSurface,
                                    modifier = Modifier.size(19.dp),
                                )
                            }
                        }
                    }

                    HeaderIconButton(
                        onClick = onOpenVpsConfig,
                        contentDescription = "配置 VPS 接入码",
                    ) {
                        Icon(
                            imageVector = GlassIcons.Key,
                            contentDescription = "VPS 接入码",
                            tint = accent,
                            modifier = Modifier.size(19.dp),
                        )
                    }
                }
            }
        }

        if (!lastError.isNullOrBlank()) {
            item {
                val shape = RoundedCornerShape(16.dp)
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
                                .clip(RoundedCornerShape(18.dp))
                                .background(
                                    Color.White.copy(alpha = if (isDark) 0.10f else 0.78f),
                                )
                                .border(
                                    0.9.dp,
                                    Color.White.copy(alpha = if (isDark) 0.24f else 0.92f),
                                    RoundedCornerShape(18.dp),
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
                                if (clip.startsWith("rp-cfg://")) {
                                    onPasteVpsKey(clip)
                                } else {
                                    Toast.makeText(
                                        context,
                                        "剪贴板中没有检测到 rp-cfg:// 接入码，请手动输入",
                                        Toast.LENGTH_SHORT,
                                    ).show()
                                    onOpenVpsConfig()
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
            item {
                ShellCard {
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(start = 16.dp, end = 8.dp, top = 10.dp, bottom = 10.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.SpaceBetween,
                    ) {
                        Row(
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(10.dp),
                            modifier = Modifier.weight(1f),
                        ) {
                            Box(
                                modifier = Modifier
                                    .size(10.dp)
                                    .clip(CircleShape)
                                    .background(okGreen),
                            )
                            Column {
                                Text(
                                    text = "个人 VPS 已连接",
                                    color = colors.onSurface,
                                    fontSize = 14.sp,
                                    fontWeight = FontWeight.SemiBold,
                                )
                                Text(
                                    text = statusMessage ?: extractRelayHost(importedRelayConfig.wssUrl),
                                    color = colors.onSurfaceVariant,
                                    fontSize = 12.sp,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            }
                        }
                        SmallActionPill(
                            label = "切换节点",
                            color = accent,
                            onClick = onOpenVpsConfig,
                        )
                    }
                }
            }

            item {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(horizontal = 6.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.SpaceBetween,
                ) {
                    Text(
                        text = "在线电脑 (${onlineHosts.size})",
                        color = colors.onSurfaceVariant,
                        fontSize = 13.sp,
                        fontWeight = FontWeight.SemiBold,
                    )
                    if (isDiscoveringHosts) {
                        Text(text = "扫描中...", color = accent, fontSize = 12.sp)
                    }
                }
            }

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
                    OnlineHostCard(
                        host = host,
                        preview = hostPreviews[host.roomId],
                        accent = accent,
                        okGreen = okGreen,
                        warnAmber = warnAmber,
                        isDark = isDark,
                        onConnect = { onConnectOnlineHost(host) },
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
                                text = paired.roomId,
                                color = colors.onSurface,
                                fontSize = 15.sp,
                                fontWeight = FontWeight.SemiBold,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                            Text(
                                text = extractRelayHost(paired.relayConfig.wssUrl),
                                color = colors.onSurfaceVariant,
                                fontSize = 12.sp,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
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

        if (sessionState is FfiSessionState.AuthRejected || sessionState is FfiSessionState.Failed) {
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
private fun WindowsLogoGlyph(modifier: Modifier = Modifier) {
    Canvas(modifier = modifier) {
        val gap = size.minDimension * 0.12f
        val cellW = (size.width - gap) / 2f
        val cellH = (size.height - gap) / 2f
        val r = CornerRadius(1.dp.toPx(), 1.dp.toPx())
        val c = Color.White
        drawRoundRect(c, Offset(0f, 0f), Size(cellW, cellH), r)
        drawRoundRect(c, Offset(cellW + gap, 0f), Size(cellW, cellH), r)
        drawRoundRect(c, Offset(0f, cellH + gap), Size(cellW, cellH), r)
        drawRoundRect(c, Offset(cellW + gap, cellH + gap), Size(cellW, cellH), r)
    }
}

@Composable
internal fun OnlineHostCard(
    host: FfiOnlineHost,
    preview: HostPreviewUiState? = null,
    accent: Color,
    okGreen: Color,
    warnAmber: Color,
    isDark: Boolean,
    onConnect: () -> Unit,
) {
    val visual = resolveHostCardVisualState(
        host = host,
        preview = preview,
        okGreen = okGreen,
        warnAmber = warnAmber,
    )
    val cardShape = RoundedCornerShape(20.dp)
    val rimColor = if (isDark) Color.White.copy(alpha = 0.22f) else Color.White.copy(alpha = 0.78f)
    val subText = if (visual.isScreenOff) {
        "点击唤醒并进入 · E2EE"
    } else if (visual.isLocked) {
        "已锁屏 · 点击进入解锁 · E2EE"
    } else {
        buildString {
            if (host.width.toInt() > 0 && host.height.toInt() > 0) {
                append("${host.width}×${host.height} · ${host.fps}Hz")
            } else {
                append("Windows 远程桌面")
            }
            append(" · E2EE")
        }
    }

    Box(
        modifier = Modifier
            .fillMaxWidth()
            .aspectRatio(16f / 10f)
            .liquidPressScale()
            .clip(cardShape)
            .border(0.85.dp, rimColor, cardShape)
            .clickable(onClick = onConnect),
    ) {
        if (visual.showLiveBitmap && preview?.bitmap != null) {
            Image(
                bitmap = preview.bitmap,
                contentDescription = "${host.hostName} 实时预览",
                contentScale = ContentScale.Crop,
                modifier = Modifier.fillMaxSize(),
            )
            // Subtle top & bottom gradient scrims for crisp badge & title readability
            Box(
                modifier = Modifier
                    .fillMaxSize()
                    .background(
                        Brush.verticalGradient(
                            0f to Color.Black.copy(alpha = 0.34f),
                            0.28f to Color.Transparent,
                            0.62f to Color.Transparent,
                            1f to Color.Black.copy(alpha = 0.56f),
                        ),
                    ),
            )
        } else {
            HostPreviewFallbackWallpaper(
                isScreenOff = visual.isScreenOff,
                isPrivacy = visual.isPrivacy,
                modifier = Modifier.fillMaxSize(),
            )
            if (visual.fallbackHint != null) {
                Column(
                    modifier = Modifier
                        .align(Alignment.Center)
                        .padding(bottom = 26.dp)
                        .clip(RoundedCornerShape(16.dp))
                        .background(Color(0x660B1220))
                        .border(0.65.dp, Color.White.copy(alpha = 0.24f), RoundedCornerShape(16.dp))
                        .padding(horizontal = 14.dp, vertical = 8.dp),
                    horizontalAlignment = Alignment.CenterHorizontally,
                    verticalArrangement = Arrangement.spacedBy(2.dp),
                ) {
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        Icon(
                            imageVector = when {
                                visual.isPrivacy -> GlassIcons.EyeSlash
                                visual.isLocked -> GlassIcons.Lock
                                visual.isScreenOff -> GlassIcons.Power
                                else -> GlassIcons.Display
                            },
                            contentDescription = null,
                            tint = Color.White,
                            modifier = Modifier.size(14.dp),
                        )
                        Text(
                            text = visual.fallbackHint,
                            color = Color.White,
                            fontSize = 12.5.sp,
                            fontWeight = FontWeight.SemiBold,
                            maxLines = 1,
                        )
                    }
                    if (!visual.fallbackSubHint.isNullOrBlank()) {
                        Text(
                            text = visual.fallbackSubHint,
                            color = Color.White.copy(alpha = 0.78f),
                            fontSize = 10.5.sp,
                            maxLines = 1,
                        )
                    }
                }
            }
        }

        // Top overlay row: live status pill (left) + crisp Windows badge (right)
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .align(Alignment.TopCenter)
                .padding(10.dp),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Row(
                modifier = Modifier
                    .clip(CircleShape)
                    .background(Color(0x8A0B101B))
                    .border(0.6.dp, Color.White.copy(alpha = 0.22f), CircleShape)
                    .padding(horizontal = 9.dp, vertical = 4.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(5.dp),
            ) {
                Box(
                    modifier = Modifier
                        .size(6.5.dp)
                        .clip(CircleShape)
                        .background(visual.badgeDotColor),
                )
                Text(
                    text = visual.badgeLabel,
                    color = Color.White,
                    fontSize = 11.sp,
                    fontWeight = FontWeight.SemiBold,
                    maxLines = 1,
                )
            }

            Row(
                modifier = Modifier
                    .clip(RoundedCornerShape(8.dp))
                    .background(Color(0xE00078D4))
                    .border(0.5.dp, Color.White.copy(alpha = 0.30f), RoundedCornerShape(8.dp))
                    .padding(horizontal = 8.dp, vertical = 4.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(5.dp),
            ) {
                WindowsLogoGlyph(modifier = Modifier.size(11.dp))
                Text(
                    text = "Windows",
                    color = Color.White,
                    fontSize = 10.5.sp,
                    fontWeight = FontWeight.SemiBold,
                    maxLines = 1,
                )
            }
        }

        // Bottom frosted glass info & quick-connect bar
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .align(Alignment.BottomCenter)
                .background(Color(0xC2101521))
                .border(0.6.dp, Color.White.copy(alpha = 0.14f))
                .padding(horizontal = 14.dp, vertical = 10.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.SpaceBetween,
        ) {
            Column(modifier = Modifier.weight(1f)) {
                Text(
                    text = host.hostName,
                    color = Color.White,
                    fontSize = 15.5.sp,
                    fontWeight = FontWeight.Bold,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
                Text(
                    text = subText,
                    color = Color.White.copy(alpha = 0.78f),
                    fontSize = 11.sp,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
            Spacer(Modifier.width(10.dp))
            Box(
                modifier = Modifier
                    .size(36.dp)
                    .clip(CircleShape)
                    .background(accent.copy(alpha = 0.88f))
                    .border(0.75.dp, Color.White.copy(alpha = 0.36f), CircleShape),
                contentAlignment = Alignment.Center,
            ) {
                Icon(
                    imageVector = GlassIcons.Play,
                    contentDescription = "立即控制",
                    tint = Color.White,
                    modifier = Modifier.size(16.dp),
                )
            }
        }
    }
}
