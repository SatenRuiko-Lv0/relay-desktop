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
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Slider
import androidx.compose.material3.SliderDefaults
import androidx.compose.material3.Surface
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
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.kyant.capsule.ContinuousCapsule
import com.kyant.capsule.ContinuousRoundedRectangle
import com.remotedesktop.client.ui.liquid.LiquidGlassCard
import com.remotedesktop.client.ui.liquid.LiquidGlassSwitch
import com.remotedesktop.client.ui.theme.LocalEnableLiquidGlass
import com.remotedesktop.client.ui.theme.isInDarkTheme
import kotlin.math.roundToInt

private val SegmentedTrackShape = ContinuousRoundedRectangle(15.dp)
private val SegmentedThumbShape = ContinuousRoundedRectangle(12.dp)

private val HeaderBtnDarkFill = Brush.verticalGradient(listOf(Color(0xC2222C40), Color(0xA6141B29)))
private val HeaderBtnLightFill = Brush.verticalGradient(listOf(Color(0xE0FFFFFF), Color(0xBCF1F5FD)))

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
    val liquid = LocalEnableLiquidGlass.current
    val surfaceContainer = MaterialTheme.colorScheme.surfaceContainer
    val fill = remember(liquid, isDark, surfaceContainer) {
        if (liquid) {
            if (isDark) HeaderBtnDarkFill else HeaderBtnLightFill
        } else {
            Brush.verticalGradient(listOf(surfaceContainer, surfaceContainer))
        }
    }
    val rim = if (isDark) Color.White.copy(alpha = if (liquid) 0.28f else 0.10f)
    else Color.White.copy(alpha = if (liquid) 0.92f else 0.10f)
    Box(
        modifier = Modifier
            .size(48.dp)
            .clip(CircleShape)
            .semantics { this.contentDescription = contentDescription }
            .clickable(onClick = onClick),
        contentAlignment = Alignment.Center,
    ) {
        Box(
            modifier = Modifier
                .size(42.dp)
                .clip(CircleShape)
                .background(fill)
                .border(width = 0.9.dp, color = rim, shape = CircleShape),
            contentAlignment = Alignment.Center,
        ) {
            content()
        }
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
    val liquid = LocalEnableLiquidGlass.current
    val trackBg = if (liquid) {
        if (isDark) Color(0x99172030) else Color(0x88DCE6F7)
    } else {
        MaterialTheme.colorScheme.surfaceContainerHigh
    }
    val trackRim = if (isDark) Color.White.copy(alpha = 0.16f) else Color.White.copy(alpha = 0.78f)
    val selectedFill = if (liquid) {
        if (isDark) Color(0xD626344A) else Color(0xF5FFFFFF)
    } else {
        MaterialTheme.colorScheme.surfaceContainer
    }
    Row(
        modifier = modifier
            .fillMaxWidth()
            .clip(SegmentedTrackShape)
            .background(trackBg)
            .border(0.8.dp, trackRim, SegmentedTrackShape)
            .padding(3.5.dp),
        horizontalArrangement = Arrangement.spacedBy(3.dp),
    ) {
        options.forEachIndexed { idx, label ->
            val isSelected = idx == selectedIndex
            Surface(
                shape = SegmentedThumbShape,
                color = if (isSelected) selectedFill else Color.Transparent,
                shadowElevation = if (isSelected && !isDark) 2.dp else 0.dp,
                modifier = Modifier
                    .weight(1f)
                    .height(36.dp)
                    .then(
                        if (isSelected && liquid) {
                            Modifier.border(
                                0.8.dp,
                                Color.White.copy(alpha = if (isDark) 0.30f else 0.95f),
                                SegmentedThumbShape,
                            )
                        } else {
                            Modifier
                        }
                    )
                    .clip(SegmentedThumbShape)
                    .semantics { selected = isSelected }
                    .clickable(role = Role.Tab) { onSelect(idx) },
            ) {
                Box(
                    contentAlignment = Alignment.Center,
                    modifier = Modifier.padding(horizontal = 4.dp),
                ) {
                    Text(
                        text = label,
                        color = if (isSelected) accent else MaterialTheme.colorScheme.onSurfaceVariant,
                        fontSize = 12.5.sp,
                        fontWeight = if (isSelected) FontWeight.SemiBold else FontWeight.Medium,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
            }
        }
    }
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
    Column(
        modifier = Modifier
            .fillMaxWidth()
            .padding(horizontal = 16.dp, vertical = 12.dp),
        verticalArrangement = Arrangement.spacedBy(2.dp),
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
        Slider(
            value = selectedIndex.toFloat(),
            onValueChange = { raw ->
                val idx = raw.roundToInt().coerceIn(0, steps.lastIndex)
                if (idx != selectedIndex) {
                    onStepSelected(steps[idx])
                }
            },
            valueRange = 0f..steps.lastIndex.toFloat(),
            steps = (steps.size - 2).coerceAtLeast(0),
            colors = SliderDefaults.colors(
                thumbColor = accent,
                activeTrackColor = accent,
                inactiveTrackColor = colors.surfaceContainerHighest,
            ),
            modifier = Modifier
                .fillMaxWidth()
                .testTag(trackTestTag),
        )
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
        ) {
            steps.forEachIndexed { idx, value ->
                Box(
                    modifier = Modifier
                        .defaultMinSize(minWidth = 36.dp, minHeight = 32.dp)
                        .clip(ContinuousCapsule)
                        .clickable { onStepSelected(value) }
                        .padding(horizontal = 4.dp, vertical = 4.dp),
                    contentAlignment = Alignment.Center,
                ) {
                    Text(
                        text = stepLabel(value),
                        color = if (idx == selectedIndex) accent else colors.onSurfaceVariant,
                        fontSize = 11.sp,
                        fontWeight = if (idx == selectedIndex) FontWeight.SemiBold else FontWeight.Normal,
                    )
                }
            }
        }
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
