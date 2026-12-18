package com.remotedesktop.client.ui

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.defaultMinSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.kyant.capsule.ContinuousCapsule
import com.remotedesktop.client.ui.liquid.ColorBackdrop
import com.remotedesktop.client.ui.liquid.LiquidGlassCard
import com.remotedesktop.client.ui.liquid.LiquidGlassIconButton
import com.remotedesktop.client.ui.liquid.LiquidGlassSwitch
import com.remotedesktop.client.ui.liquid.LiquidSegmentedControl
import com.remotedesktop.client.ui.liquid.LiquidSteppedSlider
import com.remotedesktop.client.ui.theme.LocalEnableLiquidGlass
import com.remotedesktop.client.ui.theme.isInDarkTheme

@Composable
internal fun ShellCard(
    modifier: Modifier = Modifier,
    cornerRadius: Dp = 22.dp,
    content: @Composable () -> Unit,
) {
    LiquidGlassCard(
        modifier = modifier.fillMaxWidth(),
        cornerRadius = cornerRadius,
    ) {
        content()
    }
}

@Composable
internal fun SectionHeader(text: String) {
    Text(
        text = text,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
        fontSize = 12.5.sp,
        fontWeight = FontWeight.SemiBold,
        modifier = Modifier.padding(horizontal = 6.dp, vertical = 2.dp),
    )
}

@Composable
internal fun HeaderIconButton(
    onClick: () -> Unit,
    contentDescription: String,
    content: @Composable () -> Unit,
) {
    val isDark = isInDarkTheme()
    val safeBackdrop = remember(isDark) {
        ColorBackdrop(if (isDark) Color(0xFF0E1523) else Color(0xFFEDF2FB))
    }
    LiquidGlassIconButton(
        onClick = onClick,
        backdrop = safeBackdrop,
        contentDescription = contentDescription,
        size = 44.dp,
        darkSurface = isDark,
    ) {
        content()
    }
}

@Composable
internal fun SegmentedOptionRow(
    options: List<String>,
    selectedIndex: Int,
    accent: Color,
    onSelect: (Int) -> Unit,
    modifier: Modifier = Modifier,
) {
    val isDark = isInDarkTheme()
    val safeBackdrop = remember(isDark) {
        ColorBackdrop(if (isDark) Color(0xFF172030) else Color(0xFFF3F6FC))
    }
    LiquidSegmentedControl(
        options = options,
        selectedIndex = selectedIndex,
        onSelect = onSelect,
        backdrop = safeBackdrop,
        modifier = modifier,
        darkSurface = isDark,
        accentColor = accent,
    )
}

@Composable
internal fun SteppedSliderRow(
    title: String,
    valueLabel: String,
    steps: List<Int>,
    selectedIndex: Int,
    accent: Color,
    stepLabel: (Int) -> String,
    trackTestTag: String,
    onStepSelected: (Int) -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    val isDark = isInDarkTheme()
    val safeBackdrop = remember(isDark) {
        ColorBackdrop(if (isDark) Color(0xFF1A2334) else Color(0xFFF7F9FD))
    }
    val selectedValue = steps.getOrElse(selectedIndex) { steps.firstOrNull() ?: 0 }
    Column(
        modifier = Modifier
            .fillMaxWidth()
            .padding(horizontal = 16.dp, vertical = 12.dp),
        verticalArrangement = Arrangement.spacedBy(4.dp),
    ) {
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                text = title,
                color = colors.onSurface,
                fontSize = 15.sp,
                fontWeight = FontWeight.Medium,
            )
            Text(
                text = valueLabel,
                color = accent,
                fontSize = 13.sp,
                fontWeight = FontWeight.Bold,
            )
        }
        LiquidSteppedSlider(
            steps = steps,
            selectedValue = selectedValue,
            onValueSelected = onStepSelected,
            backdrop = safeBackdrop,
            stepLabel = stepLabel,
            darkSurface = isDark,
            accentColor = accent,
            trackTestTag = trackTestTag,
        )
    }
}

@Composable
internal fun SettingSwitchRow(
    title: String,
    summary: String,
    checked: Boolean,
    accent: Color,
    onCheckedChange: (Boolean) -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .clickable { onCheckedChange(!checked) }
            .padding(horizontal = 16.dp, vertical = 13.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Column(modifier = Modifier.weight(1f)) {
            Text(
                text = title,
                color = colors.onSurface,
                fontSize = 15.sp,
                fontWeight = FontWeight.Medium,
            )
            Spacer(Modifier.height(2.dp))
            Text(
                text = summary,
                color = colors.onSurfaceVariant,
                fontSize = 12.sp,
                lineHeight = 16.sp,
            )
        }
        LiquidGlassSwitch(
            checked = checked,
            onCheckedChange = onCheckedChange,
            accentColor = accent,
        )
    }
}

@Composable
internal fun SmallActionPill(
    label: String,
    color: Color,
    onClick: () -> Unit,
) {
    val liquid = LocalEnableLiquidGlass.current
    Box(
        modifier = Modifier
            .defaultMinSize(minWidth = 48.dp, minHeight = 44.dp)
            .clip(ContinuousCapsule)
            .clickable(onClick = onClick),
        contentAlignment = Alignment.Center,
    ) {
        Box(
            modifier = Modifier
                .clip(ContinuousCapsule)
                .background(color.copy(alpha = if (liquid) 0.16f else 0.14f))
                .border(
                    width = if (liquid) 0.8.dp else 0.dp,
                    color = if (liquid) color.copy(alpha = 0.35f) else Color.Transparent,
                    shape = ContinuousCapsule,
                )
                .padding(horizontal = 12.dp, vertical = 7.dp),
            contentAlignment = Alignment.Center,
        ) {
            Text(
                text = label,
                color = color,
                fontSize = 12.sp,
                fontWeight = FontWeight.SemiBold,
                maxLines = 1,
            )
        }
    }
}

@Composable
internal fun AccentPillButton(
    label: String,
    icon: ImageVector,
    accent: Color,
    filled: Boolean,
    modifier: Modifier = Modifier,
    onClick: () -> Unit,
) {
    val liquid = LocalEnableLiquidGlass.current
    val fg = if (filled) Color.White else accent
    val bgBrush = remember(filled, liquid, accent) {
        if (filled) {
            if (liquid) {
                Brush.verticalGradient(listOf(accent.copy(alpha = 0.96f), accent.copy(alpha = 0.80f)))
            } else {
                Brush.verticalGradient(listOf(accent, accent))
            }
        } else {
            Brush.verticalGradient(listOf(accent.copy(alpha = 0.16f), accent.copy(alpha = 0.10f)))
        }
    }
    val rim = if (filled) Color.White.copy(alpha = 0.42f) else accent.copy(alpha = 0.32f)
    Row(
        modifier = modifier
            .defaultMinSize(minHeight = 46.dp)
            .clip(ContinuousCapsule)
            .background(bgBrush)
            .border(if (liquid) 0.9.dp else 0.dp, rim, ContinuousCapsule)
            .clickable(onClick = onClick)
            .padding(horizontal = 16.dp, vertical = 12.dp),
        horizontalArrangement = Arrangement.Center,
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Icon(
            imageVector = icon,
            contentDescription = null,
            tint = fg,
            modifier = Modifier.size(18.dp),
        )
        Spacer(Modifier.width(7.dp))
        Text(
            text = label,
            color = fg,
            fontSize = 14.sp,
            fontWeight = FontWeight.SemiBold,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
    }
}

@Composable
internal fun VpsKeyConfigDialog(
    initialUri: String,
    onDismiss: () -> Unit,
    onSave: (String) -> Unit,
    onClear: () -> Unit,
) {
    val context = LocalContext.current
    val colors = MaterialTheme.colorScheme
    var text by remember(initialUri) { mutableStateOf(initialUri) }
    val canConfirm = text.trim().isNotBlank()

    AlertDialog(
        onDismissRequest = onDismiss,
        modifier = Modifier.imePadding(),
        title = {
            Text(
                text = "个人 VPS 接入码",
                fontSize = 18.sp,
                fontWeight = FontWeight.Bold,
                color = colors.onSurface,
            )
        },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                Text(
                    text = "输入 VPS 安装脚本输出的 rp-cfg://v1/... 接入码（长期有效，电脑与手机共用同一份即可自动发现彼此）。",
                    fontSize = 12.5.sp,
                    color = colors.onSurfaceVariant,
                    lineHeight = 18.sp,
                )
                OutlinedTextField(
                    value = text,
                    onValueChange = { text = it },
                    placeholder = { Text("rp-cfg://v1/...", fontSize = 12.sp) },
                    maxLines = 4,
                    modifier = Modifier.fillMaxWidth(),
                )
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    TextButton(
                        onClick = {
                            val clip = readClipboardText(context)?.trim().orEmpty()
                            if (clip.isNotBlank()) text = clip
                        },
                    ) {
                        Text("从剪贴板粘贴")
                    }
                    if (initialUri.isNotBlank()) {
                        TextButton(onClick = onClear) {
                            Text("清除节点", color = colors.error)
                        }
                    }
                }
            }
        },
        confirmButton = {
            TextButton(
                enabled = canConfirm,
                onClick = { onSave(text.trim()) },
            ) {
                Text("保存并发现主机", fontWeight = FontWeight.Bold)
            }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) {
                Text("取消")
            }
        },
    )
}

internal fun extractRelayHost(wssUrl: String): String {
    return runCatching {
        wssUrl.substringAfter("://").substringBefore("/")
    }.getOrDefault(wssUrl)
}

internal fun readClipboardText(context: Context): String? {
    val cm = context.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager ?: return null
    val clip = cm.primaryClip ?: return null
    if (clip.itemCount <= 0) return null
    return clip.getItemAt(0)?.coerceToText(context)?.toString()
}

internal fun copyToClipboard(context: Context, label: String, text: String) {
    val cm = context.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager ?: return
    cm.setPrimaryClip(ClipData.newPlainText(label, text))
}
