package com.remotedesktop.client.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.defaultMinSize
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.Immutable
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.lerp
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.kyant.capsule.ContinuousCapsule
import com.remotedesktop.client.ui.liquid.RefractiveGlassContainer
import com.remotedesktop.client.ui.theme.LocalEnableLiquidGlass
import top.yukonga.miuix.kmp.blur.LayerBackdrop
import kotlin.math.abs
import kotlin.math.roundToInt

@Immutable
data class PillNavTab(
    val label: String,
    val icon: ImageVector,
)

/**
 * Compatibility overload accepting a plain [pagePosition] float.
 */
@Composable
fun FloatingPillNavBar(
    tabs: List<PillNavTab>,
    selectedIndex: Int,
    pagePosition: Float,
    accentColor: Color,
    isDark: Boolean,
    onSelectTab: (Int) -> Unit,
    modifier: Modifier = Modifier,
    backdrop: LayerBackdrop? = null,
) {
    FloatingPillNavBar(
        tabs = tabs,
        selectedIndex = selectedIndex,
        pagePositionProvider = { pagePosition },
        accentColor = accentColor,
        isDark = isDark,
        onSelectTab = onSelectTab,
        modifier = modifier,
        backdrop = backdrop,
    )
}

/**
 * Apple iOS 26 Liquid Glass Floating Capsule Navigation Bar backed by a sibling [LayerBackdrop]
 * (real AGSL blur + optical refraction lens + chromatic dispersion + gravity specular bloom)
 * while reading [pagePositionProvider] inside `Modifier.offset { ... }` so pager swipes avoid layout churn.
 */
@Composable
fun FloatingPillNavBar(
    tabs: List<PillNavTab>,
    selectedIndex: Int,
    pagePositionProvider: () -> Float,
    accentColor: Color,
    isDark: Boolean,
    onSelectTab: (Int) -> Unit,
    modifier: Modifier = Modifier,
    backdrop: LayerBackdrop? = null,
) {
    if (tabs.isEmpty()) return
    val count = tabs.size
    val liquid = LocalEnableLiquidGlass.current

    val pillBrush = remember(isDark, accentColor, liquid) {
        if (liquid) {
            if (isDark) {
                Brush.verticalGradient(
                    listOf(
                        accentColor.copy(alpha = 0.38f),
                        accentColor.copy(alpha = 0.20f),
                    ),
                )
            } else {
                Brush.verticalGradient(
                    listOf(
                        Color.White.copy(alpha = 0.86f),
                        accentColor.copy(alpha = 0.14f),
                    ),
                )
            }
        } else {
            val flat = accentColor.copy(alpha = if (isDark) 0.25f else 0.14f)
            Brush.verticalGradient(listOf(flat, flat))
        }
    }
    val pillRim = if (isDark) {
        Color.White.copy(alpha = if (liquid) 0.36f else 0.12f)
    } else {
        Color.White.copy(alpha = if (liquid) 0.95f else 0.30f)
    }
    val inactiveColor = MaterialTheme.colorScheme.onSurfaceVariant

    fun clampedPos(): Float {
        val raw = pagePositionProvider()
        return if (raw.isFinite()) {
            raw.coerceIn(0f, (count - 1).toFloat())
        } else {
            selectedIndex.coerceIn(0, count - 1).toFloat()
        }
    }

    RefractiveGlassContainer(
        backdrop = backdrop,
        shape = ContinuousCapsule,
        isDark = isDark,
        blurRadiusDp = 22.dp,
        refractionHeightDp = 14.dp,
        refractionAmountDp = 20.dp,
        modifier = modifier
            .widthIn(min = (count * 84).dp, max = 308.dp)
            .height(62.dp),
    ) {
        BoxWithConstraints(
            modifier = Modifier
                .padding(5.dp)
                .defaultMinSize(minWidth = (count * 88).dp)
                .fillMaxHeight(),
        ) {
            val density = LocalDensity.current
            val innerWidthDp = maxWidth.coerceAtLeast((count * 76).dp)
            val slotWidthDp = innerWidthDp / count
            val slotWidthPx = with(density) { slotWidthDp.toPx() }

            Box(
                modifier = Modifier
                    .offset { IntOffset((slotWidthPx * clampedPos()).roundToInt(), 0) }
                    .width(slotWidthDp)
                    .fillMaxHeight()
                    .clip(ContinuousCapsule)
                    .background(pillBrush)
                    .border(0.85.dp, pillRim, ContinuousCapsule),
            )

            Row(
                modifier = Modifier
                    .width(innerWidthDp)
                    .fillMaxHeight(),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                tabs.forEachIndexed { index, tab ->
                    PillNavTabItem(
                        tab = tab,
                        index = index,
                        isSelected = selectedIndex == index,
                        slotWidthDp = slotWidthDp,
                        inactiveColor = inactiveColor,
                        accentColor = accentColor,
                        clampedPosProvider = ::clampedPos,
                        onSelect = { onSelectTab(index) },
                    )
                }
            }
        }
    }
}

@Composable
private fun PillNavTabItem(
    tab: PillNavTab,
    index: Int,
    isSelected: Boolean,
    slotWidthDp: Dp,
    inactiveColor: Color,
    accentColor: Color,
    clampedPosProvider: () -> Float,
    onSelect: () -> Unit,
) {
    val proximity = (1f - abs(clampedPosProvider() - index)).coerceIn(0f, 1f)
    val tint = lerp(inactiveColor, accentColor, proximity)
    Column(
        modifier = Modifier
            .width(slotWidthDp)
            .fillMaxHeight()
            .clip(ContinuousCapsule)
            .semantics { selected = isSelected }
            .clickable(
                role = Role.Tab,
                interactionSource = remember { MutableInteractionSource() },
                indication = null,
                onClick = onSelect,
            ),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.Center,
    ) {
        Icon(
            imageVector = tab.icon,
            contentDescription = tab.label,
            tint = tint,
            modifier = Modifier.size(22.dp),
        )
        Text(
            text = tab.label,
            color = tint,
            fontSize = 11.sp,
            fontWeight = if (proximity > 0.5f) FontWeight.SemiBold else FontWeight.Medium,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
            modifier = Modifier.padding(top = 1.dp),
        )
    }
}
