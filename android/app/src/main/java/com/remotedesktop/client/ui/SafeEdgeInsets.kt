package com.remotedesktop.client.ui

import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.displayCutout
import androidx.compose.foundation.layout.systemBars
import androidx.compose.foundation.layout.union
import androidx.compose.runtime.Composable
import androidx.compose.runtime.Immutable
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalLayoutDirection
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp

/**
 * Single source of truth for display-cutout + system-bar edge clearances computed once at the
 * session root. Edge chrome expands its opaque/translucent background across these insets while
 * keeping interactive content strictly inside the safe region so cutouts never compress controls.
 */
@Immutable
data class SafeEdgeInsets(
    val start: Dp = 0.dp,
    val top: Dp = 0.dp,
    val end: Dp = 0.dp,
    val bottom: Dp = 0.dp,
)

@Composable
fun rememberSafeEdgeInsets(): SafeEdgeInsets {
    val density = LocalDensity.current
    val layoutDirection = LocalLayoutDirection.current
    val combined = WindowInsets.displayCutout.union(WindowInsets.systemBars)
    return with(density) {
        SafeEdgeInsets(
            start = combined.getLeft(this, layoutDirection).toDp().coerceAtLeast(0.dp),
            top = combined.getTop(this).toDp().coerceAtLeast(0.dp),
            end = combined.getRight(this, layoutDirection).toDp().coerceAtLeast(0.dp),
            bottom = combined.getBottom(this).toDp().coerceAtLeast(0.dp),
        )
    }
}

/**
 * Computes the slide-over control drawer width bounded to `<= 304.dp` while preserving at least
 * `44.dp` of tappable dismiss scrim beyond [safeStartDp] so narrow `360 dp` portrait viewports
 * never overflow horizontally.
 */
fun computeDrawerWidthDp(
    containerWidthDp: Dp,
    rightReservedDp: Dp,
    safeStartDp: Dp,
    maxDrawerWidthDp: Dp = 304.dp,
    minScrimDp: Dp = 44.dp,
): Dp {
    val available = (containerWidthDp - rightReservedDp - safeStartDp - minScrimDp)
        .coerceAtLeast(180.dp)
    return available.coerceAtMost(maxDrawerWidthDp)
}

/**
 * Decoupled Android UI model for remote host monitors (`index`, `name`, `left`, `top`, `width`,
 * `height`, `isPrimary`).
 */
@Immutable
data class RemoteDisplayInfo(
    val index: Int,
    val name: String,
    val left: Int = 0,
    val top: Int = 0,
    val width: Int,
    val height: Int,
    val isPrimary: Boolean = false,
)

internal fun effectiveRemoteDisplays(
    reported: List<RemoteDisplayInfo>,
    fallbackWidth: Int,
    fallbackHeight: Int,
): List<RemoteDisplayInfo> {
    if (reported.isNotEmpty()) return reported
    return listOf(
        RemoteDisplayInfo(
            index = 0,
            name = "主显示器",
            width = fallbackWidth.coerceAtLeast(1),
            height = fallbackHeight.coerceAtLeast(1),
            isPrimary = true,
        )
    )
}
