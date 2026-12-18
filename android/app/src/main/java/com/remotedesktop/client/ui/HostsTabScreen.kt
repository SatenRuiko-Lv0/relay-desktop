package com.remotedesktop.client.ui

import android.widget.Toast
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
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
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.Close
import androidx.compose.material.icons.rounded.Computer
import androidx.compose.material.icons.rounded.ContentPaste
import androidx.compose.material.icons.rounded.DeleteOutline
import androidx.compose.material.icons.rounded.PlayArrow
import androidx.compose.material.icons.rounded.Refresh
import androidx.compose.material.icons.rounded.VpnKey
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.remotedesktop.client.ui.theme.appleAccentColor
import com.remotedesktop.client.ui.theme.isInDarkTheme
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
                                    imageVector = Icons.Rounded.Refresh,
                                    contentDescription = "刷新",
                                    tint = colors.onSurface,
                                    modifier = Modifier.size(20.dp),
                                )
                            }
                        }
                    }

                    HeaderIconButton(
                        onClick = onOpenVpsConfig,
                        contentDescription = "配置 VPS 接入码",
                    ) {
                        Icon(
                            imageVector = Icons.Rounded.VpnKey,
                            contentDescription = "VPS 接入码",
                            tint = accent,
                            modifier = Modifier.size(20.dp),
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
                            imageVector = Icons.Rounded.Close,
                            contentDescription = "关闭提示",
                            tint = errRed,
                            modifier = Modifier.size(20.dp),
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
                                imageVector = Icons.Rounded.Computer,
                                contentDescription = null,
                                tint = colors.onSurface,
                                modifier = Modifier.size(30.dp),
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
                            icon = Icons.Rounded.ContentPaste,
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
                            icon = Icons.Rounded.VpnKey,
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
                                imageVector = Icons.Rounded.Computer,
                                contentDescription = null,
                                tint = colors.onSurfaceVariant.copy(alpha = 0.55f),
                                modifier = Modifier.size(38.dp),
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
                                icon = Icons.Rounded.Refresh,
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
                                    .clip(CircleShape)
                                    .clickable { onRemovePairedHost(paired.roomId) },
                                contentAlignment = Alignment.Center,
                            ) {
                                Icon(
                                    imageVector = Icons.Rounded.DeleteOutline,
                                    contentDescription = "移除主机",
                                    tint = colors.onSurfaceVariant,
                                    modifier = Modifier.size(22.dp),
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

@Composable
internal fun OnlineHostCard(
    host: FfiOnlineHost,
    accent: Color,
    okGreen: Color,
    warnAmber: Color,
    isDark: Boolean,
    onConnect: () -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    val badgeColor = if (host.inSession) warnAmber else okGreen
    val badgeLabel = if (host.inSession) {
        val by = host.activeClientName?.take(14)
        if (!by.isNullOrBlank()) "正在被 $by 控制" else "正在会话中"
    } else {
        "在线可连接"
    }
    val iconBg = if (isDark) Color.White.copy(alpha = 0.09f) else Color.Black.copy(alpha = 0.05f)
    val iconRim = if (isDark) Color.White.copy(alpha = 0.18f) else Color.White.copy(alpha = 0.85f)

    ShellCard {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(14.dp),
        ) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                Box(
                    modifier = Modifier
                        .size(46.dp)
                        .clip(RoundedCornerShape(14.dp))
                        .background(iconBg)
                        .border(0.75.dp, iconRim, RoundedCornerShape(14.dp)),
                    contentAlignment = Alignment.Center,
                ) {
                    Icon(
                        imageVector = Icons.Rounded.Computer,
                        contentDescription = null,
                        tint = colors.onSurface,
                        modifier = Modifier.size(24.dp),
                    )
                }

                Column(modifier = Modifier.weight(1f)) {
                    Text(
                        text = host.hostName,
                        color = colors.onSurface,
                        fontSize = 16.5.sp,
                        fontWeight = FontWeight.Bold,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                    Spacer(Modifier.height(2.dp))
                    Text(
                        text = buildString {
                            if (host.width.toInt() > 0 && host.height.toInt() > 0) {
                                append("${host.width}×${host.height} · ${host.fps}Hz")
                            } else {
                                append("Windows 远程桌面")
                            }
                            append(" · E2EE")
                        },
                        color = colors.onSurfaceVariant,
                        fontSize = 12.sp,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }

                Row(
                    modifier = Modifier
                        .clip(CircleShape)
                        .background(badgeColor.copy(alpha = 0.14f))
                        .padding(horizontal = 9.dp, vertical = 4.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(5.dp),
                ) {
                    Box(
                        modifier = Modifier
                            .size(6.dp)
                            .clip(CircleShape)
                            .background(badgeColor),
                    )
                    Text(
                        text = badgeLabel,
                        color = badgeColor,
                        fontSize = 11.sp,
                        fontWeight = FontWeight.SemiBold,
                        maxLines = 1,
                    )
                }
            }

            AccentPillButton(
                label = "立即控制",
                icon = Icons.Rounded.PlayArrow,
                accent = accent,
                filled = true,
                modifier = Modifier.fillMaxWidth(),
                onClick = onConnect,
            )
        }
    }
}
