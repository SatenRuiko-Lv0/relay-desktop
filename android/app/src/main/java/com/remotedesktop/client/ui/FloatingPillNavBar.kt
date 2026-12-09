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
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.Immutable
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import kotlin.math.abs
import kotlin.math.roundToInt

@Immutable
data class PillNavTab(
    val label: String,
    val icon: ImageVector,
)

/**
 * Lightweight, dependency-free translucent floating capsule navigation bar backed directly by
 * [pagePosition] (`pagerState.currentPage + pagerState.currentPageOffsetFraction`).
 *
 * Tracking the pager fraction directly eliminates spring overshoot, tab-switch flicker, and
 * gesture conflicts with `HorizontalPager` while keeping zero AGSL/RenderNode backdrop overhead.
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
) {
    if (tabs.isEmpty()) return
    val count = tabs.size
    val clampedPos = if (pagePosition.isFinite()) {
        pagePosition.coerceIn(0f, (count - 1).toFloat())
    } else {
        selectedIndex.coerceIn(0, count - 1).toFloat()
    }
    val containerColor = if (isDark) {
        Color(0xF5181E29)
    } else {
        Color(0xF8FFFFFF)
    }
    val borderColor = if (isDark) {
        Color.White.copy(alpha = 0.16f)
    } else {
        Color.Black.copy(alpha = 0.09f)
    }
    val pillColor = if (isDark) {
        accentColor.copy(alpha = 0.25f)
    } else {
        accentColor.copy(alpha = 0.14f)
    }
    val inactiveColor = MaterialTheme.colorScheme.onSurfaceVariant

    Surface(
        modifier = modifier
            .widthIn(min = (count * 84).dp, max = 308.dp)
            .height(60.dp)
            .border(0.8.dp, borderColor, CircleShape),
        shape = CircleShape,
        color = containerColor,
        shadowElevation = if (isDark) 12.dp else 14.dp,
        tonalElevation = 0.dp,
    ) {
        BoxWithConstraints(
            modifier = Modifier
                .padding(4.dp)
                .defaultMinSize(minWidth = (count * 88).dp)
                .fillMaxHeight(),
        ) {
            val density = LocalDensity.current
            val innerWidthDp = maxWidth.coerceAtLeast((count * 76).dp)
            val slotWidthDp = innerWidthDp / count
            val indicatorOffsetPx = with(density) { (slotWidthDp * clampedPos).toPx().roundToInt() }

            Box(
                modifier = Modifier
                    .offset { IntOffset(indicatorOffsetPx, 0) }
                    .width(slotWidthDp)
                    .fillMaxHeight()
                    .clip(CircleShape)
                    .background(pillColor),
            )

            Row(
                modifier = Modifier
                    .width(innerWidthDp)
                    .fillMaxHeight(),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                tabs.forEachIndexed { index, tab ->
                    val proximity = (1f - abs(clampedPos - index)).coerceIn(0f, 1f)
                    val isSelected = selectedIndex == index
                    val tint = androidx.compose.ui.graphics.lerp(inactiveColor, accentColor, proximity)
                    Column(
                        modifier = Modifier
                            .width(slotWidthDp)
                            .fillMaxHeight()
                            .clip(CircleShape)
                            .semantics { selected = isSelected }
                            .clickable(
                                role = Role.Tab,
                                interactionSource = remember { MutableInteractionSource() },
                                indication = null,
                                onClick = { onSelectTab(index) },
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
            }
        }
    }
}
