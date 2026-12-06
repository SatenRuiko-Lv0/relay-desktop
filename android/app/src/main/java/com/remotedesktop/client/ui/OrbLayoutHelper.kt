package com.remotedesktop.client.ui

/**
 * Pure Kotlin helper for Floating Orb clamping and edge snapping across screen orientations.
 */
object OrbLayoutHelper {
    data class OrbPosition(val x: Float, val y: Float)

    fun clampToBounds(
        x: Float,
        y: Float,
        containerWidth: Float,
        containerHeight: Float,
        orbSizePx: Float,
        marginPx: Float = 0f,
    ): OrbPosition {
        val maxX = (containerWidth - orbSizePx - marginPx).coerceAtLeast(marginPx)
        val maxY = (containerHeight - orbSizePx - marginPx).coerceAtLeast(marginPx)
        val safeX = if (x.isFinite()) x.coerceIn(marginPx, maxX) else maxX
        val safeY = if (y.isFinite()) y.coerceIn(marginPx, maxY) else marginPx
        return OrbPosition(safeX, safeY)
    }

    fun snapToHorizontalEdge(
        x: Float,
        y: Float,
        containerWidth: Float,
        containerHeight: Float,
        orbSizePx: Float,
        marginPx: Float = 16f,
    ): OrbPosition {
        val clamped = clampToBounds(x, y, containerWidth, containerHeight, orbSizePx, marginPx)
        val center = clamped.x + orbSizePx * 0.5f
        val snapX = if (center < containerWidth * 0.5f) {
            marginPx
        } else {
            (containerWidth - orbSizePx - marginPx).coerceAtLeast(marginPx)
        }
        return OrbPosition(snapX, clamped.y)
    }
}
