package com.remotedesktop.client.ui

import android.os.Build
import android.widget.Toast
import androidx.compose.animation.AnimatedVisibility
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
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.AddLink
import androidx.compose.material.icons.rounded.ContentCopy
import androidx.compose.material.icons.rounded.ExpandLess
import androidx.compose.material.icons.rounded.ExpandMore
import androidx.compose.material.icons.rounded.PlayArrow
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.remotedesktop.client.ui.theme.appleAccentColor
import com.remotedesktop.client.ui.theme.isInDarkTheme
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import uniffi.core_client_ffi.FfiPairedHost
import uniffi.core_client_ffi.FfiRelayConfig

@Composable
internal fun RecordsTabScreen(
    deviceId: String,
    importedRelayConfig: FfiRelayConfig?,
    connectionHistory: List<ConnectionHistoryEntry>,
    pairedHosts: List<FfiPairedHost>,
    topInset: Dp,
    startInset: Dp,
    endInset: Dp,
    bottomBarClearance: Dp,
    onConnectRoom: (String) -> Unit,
    onClearHistory: () -> Unit,
    onImportLegacyUri: (String) -> Unit,
    onPairWithCode: (FfiRelayConfig, String, String, String) -> Unit,
) {
    val context = LocalContext.current
    val accent = appleAccentColor()
    val isDark = isInDarkTheme()
    val colors = MaterialTheme.colorScheme
    var showLegacyPair by remember { mutableStateOf(false) }
    var legacyUriInput by remember { mutableStateOf("") }
    var legacyRoomId by remember { mutableStateOf("") }
    var legacyCode by remember { mutableStateOf("") }
    val timeFormat = remember { SimpleDateFormat("MM-dd HH:mm", Locale.getDefault()) }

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
            Text(
                text = "设备与记录",
                color = colors.onBackground,
                fontSize = 28.sp,
                fontWeight = FontWeight.Bold,
                modifier = Modifier.padding(horizontal = 2.dp, vertical = 4.dp),
            )
        }

        item {
            ShellCard {
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(16.dp),
                    verticalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Column(modifier = Modifier.weight(1f)) {
                            Text(
                                text = "本机安全标识 (Device ID)",
                                color = colors.onSurface,
                                fontSize = 15.sp,
                                fontWeight = FontWeight.SemiBold,
                            )
                            Spacer(Modifier.height(4.dp))
                            Text(
                                text = deviceId.ifBlank { "初始化中..." },
                                color = accent,
                                fontSize = 13.5.sp,
                                fontFamily = FontFamily.Monospace,
                                fontWeight = FontWeight.Bold,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                        }
                        Spacer(Modifier.width(8.dp))
                        Box(
                            modifier = Modifier
                                .defaultMinSize(minWidth = 48.dp, minHeight = 44.dp)
                                .clip(CircleShape)
                                .clickable {
                                    if (deviceId.isNotBlank()) {
                                        copyToClipboard(context, "Device ID", deviceId)
                                        Toast.makeText(context, "已复制本机 Device ID", Toast.LENGTH_SHORT).show()
                                    }
                                },
                            contentAlignment = Alignment.Center,
                        ) {
                            Row(
                                modifier = Modifier
                                    .clip(CircleShape)
                                    .background(if (isDark) Color.White.copy(alpha = 0.09f) else Color.Black.copy(alpha = 0.05f))
                                    .border(
                                        0.75.dp,
                                        if (isDark) Color.White.copy(alpha = 0.20f) else Color.White.copy(alpha = 0.85f),
                                        CircleShape,
                                    )
                                    .padding(horizontal = 12.dp, vertical = 7.dp),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(4.dp),
                            ) {
                                Icon(
                                    imageVector = Icons.Rounded.ContentCopy,
                                    contentDescription = "复制",
                                    tint = accent,
                                    modifier = Modifier.size(15.dp),
                                )
                                Text("复制", color = accent, fontSize = 12.sp, fontWeight = FontWeight.SemiBold)
                            }
                        }
                    }
                    Text(
                        text = "由本机 Ed25519 私钥唯一派生。在 Windows 主机端「设备与记录」中可实时审计本机连接次数，并随时拉黑或解封。",
                        color = colors.onSurfaceVariant,
                        fontSize = 12.sp,
                        lineHeight = 17.sp,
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
                    text = "最近连接记录",
                    color = colors.onSurfaceVariant,
                    fontSize = 13.sp,
                    fontWeight = FontWeight.SemiBold,
                )
                if (connectionHistory.isNotEmpty()) {
                    Box(
                        modifier = Modifier
                            .defaultMinSize(minWidth = 48.dp, minHeight = 36.dp)
                            .clip(CircleShape)
                            .clickable(onClick = onClearHistory)
                            .padding(horizontal = 8.dp, vertical = 4.dp),
                        contentAlignment = Alignment.Center,
                    ) {
                        Text(
                            text = "清空",
                            color = accent,
                            fontSize = 12.5.sp,
                            fontWeight = FontWeight.Medium,
                        )
                    }
                }
            }
        }

        item {
            ShellCard {
                if (connectionHistory.isEmpty()) {
                    Box(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(24.dp),
                        contentAlignment = Alignment.Center,
                    ) {
                        Text(
                            text = "暂无远控连接记录",
                            color = colors.onSurfaceVariant,
                            fontSize = 13.sp,
                        )
                    }
                } else {
                    Column(modifier = Modifier.fillMaxWidth()) {
                        val pairedRoomIds = remember(pairedHosts) { pairedHosts.map { it.roomId }.toSet() }
                        connectionHistory.forEachIndexed { idx, entry ->
                            Row(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .clickable(enabled = entry.roomId in pairedRoomIds) {
                                        onConnectRoom(entry.roomId)
                                    }
                                    .padding(horizontal = 16.dp, vertical = 13.dp),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.SpaceBetween,
                            ) {
                                Column(modifier = Modifier.weight(1f)) {
                                    Text(
                                        text = entry.hostName,
                                        color = colors.onSurface,
                                        fontSize = 15.sp,
                                        fontWeight = FontWeight.Medium,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                    Text(
                                        text = "Room: ${entry.roomId}",
                                        color = colors.onSurfaceVariant,
                                        fontSize = 11.5.sp,
                                        fontFamily = FontFamily.Monospace,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                }
                                Text(
                                    text = timeFormat.format(Date(entry.connectedAtMs)),
                                    color = colors.onSurfaceVariant,
                                    fontSize = 12.sp,
                                )
                            }
                            if (idx < connectionHistory.lastIndex) {
                                HorizontalDivider(
                                    color = colors.outlineVariant,
                                    modifier = Modifier.padding(horizontal = 16.dp),
                                )
                            }
                        }
                    }
                }
            }
        }

        item {
            ShellCard {
                Column(modifier = Modifier.fillMaxWidth()) {
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clickable { showLegacyPair = !showLegacyPair }
                            .padding(horizontal = 16.dp, vertical = 15.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.SpaceBetween,
                    ) {
                        Column(modifier = Modifier.weight(1f)) {
                            Text(
                                text = "传统一次性配对（备用）",
                                color = colors.onSurface,
                                fontSize = 15.sp,
                                fontWeight = FontWeight.Medium,
                            )
                            Text(
                                text = "当主机关闭「同 VPS 密钥免码直连」时使用",
                                color = colors.onSurfaceVariant,
                                fontSize = 12.sp,
                            )
                        }
                        Icon(
                            imageVector = if (showLegacyPair) Icons.Rounded.ExpandLess else Icons.Rounded.ExpandMore,
                            contentDescription = null,
                            tint = colors.onSurfaceVariant,
                        )
                    }
                    AnimatedVisibility(visible = showLegacyPair) {
                        Column(
                            modifier = Modifier
                                .fillMaxWidth()
                                .padding(start = 16.dp, end = 16.dp, bottom = 16.dp),
                            verticalArrangement = Arrangement.spacedBy(10.dp),
                        ) {
                            HorizontalDivider(color = colors.outlineVariant)
                            OutlinedTextField(
                                value = legacyUriInput,
                                onValueChange = { legacyUriInput = it },
                                label = { Text("粘贴 rp-pair://v1/... 配对链接", fontSize = 12.sp) },
                                singleLine = true,
                                modifier = Modifier.fillMaxWidth(),
                            )
                            AccentPillButton(
                                label = "导入配对链接并连接",
                                icon = Icons.Rounded.AddLink,
                                accent = accent,
                                filled = true,
                                modifier = Modifier.fillMaxWidth(),
                                onClick = {
                                    if (legacyUriInput.isNotBlank()) {
                                        onImportLegacyUri(legacyUriInput.trim())
                                    }
                                },
                            )
                            if (importedRelayConfig != null) {
                                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                                    OutlinedTextField(
                                        value = legacyRoomId,
                                        onValueChange = { legacyRoomId = it },
                                        label = { Text("Room ID", fontSize = 12.sp) },
                                        singleLine = true,
                                        modifier = Modifier.weight(1f),
                                    )
                                    OutlinedTextField(
                                        value = legacyCode,
                                        onValueChange = { legacyCode = it.uppercase() },
                                        label = { Text("配对码", fontSize = 12.sp) },
                                        singleLine = true,
                                        modifier = Modifier.weight(1f),
                                    )
                                }
                                AccentPillButton(
                                    label = "使用配对码连接",
                                    icon = Icons.Rounded.PlayArrow,
                                    accent = accent,
                                    filled = false,
                                    modifier = Modifier.fillMaxWidth(),
                                    onClick = {
                                        if (legacyRoomId.isNotBlank() && legacyCode.isNotBlank()) {
                                            onPairWithCode(
                                                importedRelayConfig,
                                                legacyRoomId.trim(),
                                                legacyCode.trim(),
                                                "Android-${Build.MODEL ?: "Client"}",
                                            )
                                        }
                                    },
                                )
                            }
                        }
                    }
                }
            }
        }
    }
}
