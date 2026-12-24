package com.remotedesktop.client.ui

import android.os.Build
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.displayCutout
import androidx.compose.foundation.layout.systemBars
import androidx.compose.foundation.layout.union
import androidx.compose.runtime.Composable
import androidx.compose.runtime.Immutable
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalLayoutDirection
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp

/**
 * Single source of truth for display-cutout + system-bar edge clearances computed once at the
 * session root. Edge chrome expands its opaque/translucent background across these insets while
 * keeping interactive content strictly inside the safe region so cutouts never compress controls.
 *
 * [topStart] checks actual display cutout bounding rects inside the top-left overlay band so
 * center-left landscape punch-hole cameras never waste dead pillarbox space at the top-left corner.
 */
@Immutable
data class SafeEdgeInsets(
    val start: Dp = 0.dp,
    val top: Dp = 0.dp,
    val end: Dp = 0.dp,
    val bottom: Dp = 0.dp,
    val topStart: Dp = start,
)

internal data class CutoutRectPx(
    val left: Int,
    val top: Int,
    val right: Int,
    val bottom: Int,
)

internal fun computeTopLeftOverlayStartPx(
    cutoutRects: List<CutoutRectPx>,
    systemBarLeftPx: Int,
    viewWidthPx: Int,
    topBandHeightPx: Int,
): Int {
    var needed = systemBarLeftPx.coerceAtLeast(0)
    if (viewWidthPx <= 0 || topBandHeightPx <= 0) return needed
    val halfW = viewWidthPx / 2
    for (r in cutoutRects) {
        val isOnLeftHalf = r.left < halfW && r.right > 0
        val overlapsTopBand = r.top < topBandHeightPx && r.bottom > 0
        if (isOnLeftHalf && overlapsTopBand) {
            needed = maxOf(needed, r.right)
        }
    }
    return needed
}

@Composable
fun rememberSafeEdgeInsets(): SafeEdgeInsets {
    val density = LocalDensity.current
    val layoutDirection = LocalLayoutDirection.current
    val view = LocalView.current
    val config = LocalConfiguration.current
    val isInMultiWindow = (view.context as? android.app.Activity)?.isInMultiWindowMode == true
    val sysBars = WindowInsets.systemBars
    val combined = if (isInMultiWindow) sysBars else WindowInsets.displayCutout.union(sysBars)
    return with(density) {
        val startDp = combined.getLeft(this, layoutDirection).toDp().coerceAtLeast(0.dp)
        val topDp = combined.getTop(this).toDp().coerceAtLeast(0.dp)
        val endDp = combined.getRight(this, layoutDirection).toDp().coerceAtLeast(0.dp)
        val bottomDp = combined.getBottom(this).toDp().coerceAtLeast(0.dp)
        val topStartDp = if (!isInMultiWindow && Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
            val rects = view.rootWindowInsets?.displayCutout?.boundingRects.orEmpty().map {
                CutoutRectPx(it.left, it.top, it.right, it.bottom)
            }
            val viewW = view.width.takeIf { it > 0 } ?: config.screenWidthDp.dp.roundToPx()
            val topBandPx = 156.dp.roundToPx()
            val sysLeftPx = sysBars.getLeft(this, layoutDirection)
            computeTopLeftOverlayStartPx(
                cutoutRects = rects,
                systemBarLeftPx = sysLeftPx,
                viewWidthPx = viewW,
                topBandHeightPx = topBandPx,
            ).toDp().coerceAtLeast(0.dp)
        } else {
            startDp
        }
        SafeEdgeInsets(
            start = startDp,
            top = topDp,
            end = endDp,
            bottom = bottomDp,
            topStart = topStartDp,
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
