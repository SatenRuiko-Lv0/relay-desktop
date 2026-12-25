package com.remotedesktop.client.ui

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.os.Build
import android.widget.Toast
import androidx.compose.animation.core.animateDpAsState
import androidx.compose.animation.core.tween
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
import com.kyant.capsule.ContinuousCapsule
import com.kyant.capsule.ContinuousRoundedRectangle
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.blur
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Density
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.TextUnit
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.kyant.capsule.ContinuousCapsule
import com.remotedesktop.client.ui.icons.GlassIcons
import com.remotedesktop.client.ui.liquid.ColorBackdrop
import com.remotedesktop.client.ui.liquid.LiquidGlassActionButton
import com.remotedesktop.client.ui.liquid.LiquidGlassCard
import com.remotedesktop.client.ui.liquid.LiquidGlassDialog
import kotlinx.coroutines.delay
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
    size: Dp = 44.dp,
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
        size = size,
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
    initialAddr: String = "",
    initialKeyUri: String = "",
    onDismiss: () -> Unit,
    onSave: (String) -> Unit,
    onSaveAddrAndKey: ((String, String) -> Unit)? = null,
    onClear: () -> Unit,
) {
    val context = LocalContext.current
    val colors = MaterialTheme.colorScheme
    val isDark = isInDarkTheme()
    val defaultAddr = remember(initialAddr, initialUri) {
        if (initialAddr.isNotBlank()) {
            initialAddr
        } else if (initialUri.startsWith("rp-udp://v1/")) {
            initialUri.removePrefix("rp-udp://v1/").substringBefore('#')
        } else {
            ""
        }
    }
    val defaultKey = remember(initialKeyUri, initialUri) {
        when {
            initialKeyUri.isNotBlank() -> initialKeyUri
            initialUri.startsWith("rp-udp://v1/") && initialUri.contains('#') ->
                "rp-key://v1/${initialUri.substringAfter('#')}"
            initialUri.startsWith("rp-cfg://") -> initialUri
            else -> ""
        }
    }
    var addrText by remember(defaultAddr) { mutableStateOf(defaultAddr) }
    var keyText by remember(defaultKey) { mutableStateOf(defaultKey) }
    val hasSavedConfig = initialAddr.isNotBlank() || initialUri.isNotBlank()
    val canConfirm = addrText.replace(Regex("\\s+"), "").isNotBlank() &&
        (keyText.replace(Regex("\\s+"), "").isNotBlank() || hasSavedConfig) ||
        keyText.replace(Regex("\\s+"), "").let {
            it.startsWith("rp-udp://") || it.startsWith("rp-cfg://")
        }

    fun applySmartPaste(raw: String) {
        val compact = raw.replace(Regex("\\s+"), "")
        when {
            compact.startsWith("rp-udp://v1/") && compact.contains('#') -> {
                val body = compact.removePrefix("rp-udp://v1/")
                addrText = body.substringBefore('#')
                keyText = "rp-key://v1/${body.substringAfter('#')}"
            }
            compact.startsWith("rp-key://") || compact.startsWith("rp-cfg://") -> {
                keyText = compact
            }
            compact.isNotBlank() -> {
                addrText = compact
            }
        }
    }

    LiquidGlassDialog(
        onDismissRequest = onDismiss,
        title = "中继节点与认证密钥",
        darkSurface = isDark,
        confirmButton = {
            LiquidGlassActionButton(
                label = "保存并发现主机",
                enabled = canConfirm,
                primary = true,
                darkSurface = isDark,
                onClick = {
                    val a = addrText.replace(Regex("\\s+"), "")
                    val k = keyText.replace(Regex("\\s+"), "")
                    if (onSaveAddrAndKey != null) {
                        onSaveAddrAndKey(a, k)
                    } else if (k.startsWith("rp-udp://") || k.startsWith("rp-cfg://")) {
                        onSave(k)
                    } else if (a.startsWith("rp-udp://") || a.startsWith("rp-cfg://")) {
                        onSave(a)
                    } else {
                        onSave(k.ifBlank { a })
                    }
                },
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
            text = "域名/地址与密钥已解耦：换域名只需修改上方地址，下方保留密钥或留空沿用当前密钥。也可直接粘贴 rp-udp://v1/... 自动拆分（兼容旧版 rp-cfg://）。",
            fontSize = 12.sp,
            color = colors.onSurfaceVariant,
            lineHeight = 17.sp,
        )
        Text(
            text = "中继域名 / 地址",
            fontSize = 12.5.sp,
            fontWeight = FontWeight.Medium,
            color = colors.onSurface,
        )
        LiquidGlassTextField(
            value = addrText,
            onValueChange = { raw ->
                if (raw.trim().startsWith("rp-udp://v1/") && raw.contains('#')) {
                    applySmartPaste(raw)
                } else {
                    addrText = raw
                }
            },
            placeholder = "jp.example.com 或 域名:9444",
            singleLine = true,
            darkSurface = isDark,
            modifier = Modifier.fillMaxWidth(),
        )
        Text(
            text = "认证密钥 (rp-key://v1/...)",
            fontSize = 12.5.sp,
            fontWeight = FontWeight.Medium,
            color = colors.onSurface,
        )
        LiquidGlassTextField(
            value = keyText,
            onValueChange = { raw ->
                if (raw.trim().startsWith("rp-udp://v1/") && raw.contains('#')) {
                    applySmartPaste(raw)
                } else {
                    keyText = raw
                }
            },
            placeholder = if (hasSavedConfig) "rp-key://v1/... (修改域名时可留空)" else "rp-key://v1/...",
            singleLine = false,
            maxLines = 3,
            darkSurface = isDark,
            modifier = Modifier.fillMaxWidth(),
        )
        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            LiquidGlassActionButton(
                label = "从剪贴板智能粘贴",
                darkSurface = isDark,
                onClick = {
                    val clip = readClipboardText(context)?.trim().orEmpty()
                    if (clip.isNotBlank()) applySmartPaste(clip)
                },
            )
            if (hasSavedConfig) {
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

@Composable
internal fun BlurredSecretChip(
    secretText: String,
    modifier: Modifier = Modifier,
    prefixLabel: String? = null,
    revealDurationSec: Int = 5,
    accent: Color = MaterialTheme.colorScheme.primary,
    textColor: Color = MaterialTheme.colorScheme.onSurfaceVariant,
    fontSize: TextUnit = 12.sp,
    copyValueOnTapWhenRevealed: String? = null,
) {
    val context = LocalContext.current
    val isDark = isInDarkTheme()
    var remainingSec by remember(secretText) { mutableIntStateOf(0) }
    val revealed = remainingSec > 0

    LaunchedEffect(remainingSec) {
        if (remainingSec > 0) {
            delay(1_000L)
            remainingSec -= 1
        }
    }

    val targetBlur = if (revealed) 0.dp else 6.dp
    val blurRadius by animateDpAsState(
        targetValue = targetBlur,
        animationSpec = tween(durationMillis = 200),
        label = "secretIpBlur",
    )
    val supportsRealBlur = Build.VERSION.SDK_INT >= Build.VERSION_CODES.S
    val displayedText = if (revealed) secretText else "•••.•••.•••"

    Row(
        modifier = modifier
            .liquidPressScale(pressedScale = 0.96f)
            .clip(ContinuousRoundedRectangle(8.dp))
            .clickable {
                if (!revealed) {
                    remainingSec = revealDurationSec.coerceAtLeast(1)
                } else if (!copyValueOnTapWhenRevealed.isNullOrBlank()) {
                    copyToClipboard(context, "ID", copyValueOnTapWhenRevealed)
                    Toast.makeText(context, "已复制", Toast.LENGTH_SHORT).show()
                    remainingSec = 0
                } else {
                    remainingSec = 0
                }
            }
            .padding(vertical = 1.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(5.dp),
    ) {
        if (!prefixLabel.isNullOrEmpty()) {
            Text(
                text = prefixLabel,
                color = textColor,
                fontSize = fontSize,
                maxLines = 1,
                softWrap = false,
            )
        }
        Box(
            modifier = Modifier
                .weight(1f, fill = false)
                .clip(ContinuousRoundedRectangle(6.dp))
                .background(if (isDark) Color.White.copy(alpha = 0.08f) else Color.Black.copy(alpha = 0.055f))
                .padding(horizontal = 6.dp, vertical = 1.5.dp),
            contentAlignment = Alignment.Center,
        ) {
            Text(
                text = displayedText,
                color = if (revealed) MaterialTheme.colorScheme.onSurface else textColor,
                fontSize = fontSize,
                fontFamily = FontFamily.Monospace,
                fontWeight = if (revealed) FontWeight.SemiBold else FontWeight.Medium,
                maxLines = 1,
                softWrap = false,
                overflow = TextOverflow.Ellipsis,
                modifier = if (!revealed) {
                    Modifier
                        .clearAndSetSemantics { contentDescription = "已隐藏，点击显示" }
                        .then(if (supportsRealBlur && blurRadius > 0.dp) Modifier.blur(blurRadius) else Modifier)
                } else {
                    Modifier
                },
            )
        }
        if (revealed) {
            val baseDensity = LocalDensity.current
            CompositionLocalProvider(
                LocalDensity provides Density(
                    density = baseDensity.density,
                    fontScale = baseDensity.fontScale.coerceIn(0.90f, 1.05f),
                ),
            ) {
                Text(
                    text = "${remainingSec}s",
                    color = accent,
                    fontSize = 10.5.sp,
                    fontWeight = FontWeight.Bold,
                    maxLines = 1,
                    softWrap = false,
                    modifier = Modifier
                        .clip(ContinuousCapsule)
                        .background(accent.copy(alpha = if (isDark) 0.20f else 0.12f))
                        .padding(horizontal = 6.dp, vertical = 1.dp),
                )
            }
        } else {
            Icon(
                imageVector = GlassIcons.Eye,
                contentDescription = "点击显示",
                tint = textColor.copy(alpha = 0.72f),
                modifier = Modifier.size(13.dp),
            )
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
