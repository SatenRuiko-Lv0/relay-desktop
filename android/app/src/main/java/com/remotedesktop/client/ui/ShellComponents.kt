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
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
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
import com.remotedesktop.client.ui.liquid.LiquidGlassActionButton
import com.remotedesktop.client.ui.liquid.LiquidGlassCard
import com.remotedesktop.client.ui.liquid.LiquidGlassDialog
import com.remotedesktop.client.ui.liquid.LiquidGlassIconButton
import com.remotedesktop.client.ui.liquid.LiquidGlassSwitch
import com.remotedesktop.client.ui.liquid.LiquidGlassTextField
import com.remotedesktop.client.ui.liquid.LiquidSegmentedControl
import com.remotedesktop.client.ui.liquid.LiquidSteppedSlider
import com.remotedesktop.client.ui.liquid.liquidPressScale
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
        ColorBackdrop(if (isDark) Color(0xFF0A0B0E) else Color(0xFFF2F2F7))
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
        ColorBackdrop(if (isDark) Color(0xFF141518) else Color(0xFFF2F2F7))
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
        ColorBackdrop(if (isDark) Color(0xFF141518) else Color(0xFFF2F2F7))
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
    icon: ImageVector? = null,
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
        if (icon != null) {
            Icon(
                imageVector = icon,
                contentDescription = null,
                tint = colors.onSurfaceVariant,
                modifier = Modifier.size(20.dp),
            )
        }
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
    val isDark = isInDarkTheme()
    val pillFill = if (liquid) {
        if (isDark) Color.White.copy(alpha = 0.09f) else Color.White.copy(alpha = 0.78f)
    } else {
        color.copy(alpha = 0.12f)
    }
    val pillRim = if (liquid) {
        if (isDark) Color.White.copy(alpha = 0.22f) else Color.White.copy(alpha = 0.92f)
    } else {
        Color.Transparent
    }
    Box(
        modifier = Modifier
            .defaultMinSize(minWidth = 48.dp, minHeight = 44.dp)
            .liquidPressScale()
            .clip(ContinuousCapsule)
            .clickable(onClick = onClick),
        contentAlignment = Alignment.Center,
    ) {
        Box(
            modifier = Modifier
                .clip(ContinuousCapsule)
                .background(pillFill)
                .border(
                    width = if (liquid) 0.8.dp else 0.dp,
                    color = pillRim,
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
    val isDark = isInDarkTheme()
    val colors = MaterialTheme.colorScheme
    val fg = when {
        liquid -> colors.onSurface
        filled -> Color.White
        else -> accent
    }
    val bgBrush = remember(filled, liquid, accent, isDark) {
        if (liquid) {
            if (isDark) {
                Brush.verticalGradient(
                    listOf(
                        Color.White.copy(alpha = if (filled) 0.16f else 0.08f),
                        Color.White.copy(alpha = if (filled) 0.09f else 0.04f),
                    ),
                )
            } else {
                Brush.verticalGradient(
                    listOf(
                        Color.White.copy(alpha = if (filled) 0.90f else 0.68f),
                        Color.White.copy(alpha = if (filled) 0.76f else 0.50f),
                    ),
                )
            }
        } else if (filled) {
            Brush.verticalGradient(listOf(accent, accent))
        } else {
            Brush.verticalGradient(listOf(accent.copy(alpha = 0.14f), accent.copy(alpha = 0.10f)))
        }
    }
    val rim = when {
        liquid && isDark -> Color.White.copy(alpha = if (filled) 0.36f else 0.18f)
        liquid -> Color.White.copy(alpha = if (filled) 0.96f else 0.80f)
        filled -> Color.White.copy(alpha = 0.40f)
        else -> accent.copy(alpha = 0.32f)
    }
    Row(
        modifier = modifier
            .defaultMinSize(minHeight = 46.dp)
            .liquidPressScale()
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
            tint = if (liquid && filled) accent else fg,
            modifier = Modifier.size(17.dp),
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
    val isDark = isInDarkTheme()
    var text by remember(initialUri) { mutableStateOf(initialUri) }
    val canConfirm = text.trim().isNotBlank()

    LiquidGlassDialog(
        onDismissRequest = onDismiss,
        title = "个人 VPS 接入码",
        darkSurface = isDark,
        confirmButton = {
            LiquidGlassActionButton(
                label = "保存并发现主机",
                enabled = canConfirm,
                primary = true,
                darkSurface = isDark,
                onClick = { onSave(text.trim()) },
            )
        },
        dismissButton = {
            LiquidGlassActionButton(
                label = "取消",
                darkSurface = isDark,
                onClick = onDismiss,
            )
        },
    ) {
        Text(
            text = "输入 VPS 安装脚本输出的 rp-cfg://v1/... 接入码（长期有效，电脑与手机共用同一份即可自动发现彼此）。",
            fontSize = 12.5.sp,
            color = colors.onSurfaceVariant,
            lineHeight = 18.sp,
        )
        LiquidGlassTextField(
            value = text,
            onValueChange = { text = it },
            placeholder = "rp-cfg://v1/...",
            singleLine = false,
            maxLines = 4,
            darkSurface = isDark,
            modifier = Modifier.fillMaxWidth(),
        )
        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            LiquidGlassActionButton(
                label = "从剪贴板粘贴",
                darkSurface = isDark,
                onClick = {
                    val clip = readClipboardText(context)?.trim().orEmpty()
                    if (clip.isNotBlank()) text = clip
                },
            )
            if (initialUri.isNotBlank()) {
                LiquidGlassActionButton(
                    label = "清除节点",
                    destructive = true,
                    darkSurface = isDark,
                    onClick = onClear,
                )
            }
        }
    }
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
