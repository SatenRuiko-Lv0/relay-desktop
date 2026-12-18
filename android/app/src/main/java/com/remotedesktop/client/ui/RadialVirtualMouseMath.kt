package com.remotedesktop.client.ui

import android.os.Build
import android.view.MotionEvent
import androidx.compose.ui.geometry.Offset
import uniffi.core_client_ffi.FfiMouseButton
import kotlin.math.PI
import kotlin.math.atan2
import kotlin.math.hypot

/** Pure hit-testing zones for the Wujie-style (`无界趣连`) 5-zone Radial Virtual Mouse Wheel. */
internal enum class RadialMouseZone {
    CENTER_MOVE,
    SCROLL_TOP,
    LEFT_BUTTON,
    RIGHT_BUTTON,
    MIDDLE_BUTTON,
    OUTSIDE,
}

internal object RadialMouseHitTest {
    fun hitZone(
        dx: Float,
        dy: Float,
        centerRadiusPx: Float,
        outerRadiusPx: Float,
    ): RadialMouseZone {
        val dist = hypot(dx, dy)
        if (!dist.isFinite() || dist > outerRadiusPx) return RadialMouseZone.OUTSIDE
        if (dist <= centerRadiusPx) return RadialMouseZone.CENTER_MOVE

        var deg = (atan2(dy.toDouble(), dx.toDouble()) * 180.0 / PI).toFloat()
        if (deg < 0f) deg += 360f

        return when {
            deg in 225f..315f -> RadialMouseZone.SCROLL_TOP
            deg in 135f..225f -> RadialMouseZone.LEFT_BUTTON
            deg in 45f..135f -> RadialMouseZone.MIDDLE_BUTTON
            else -> RadialMouseZone.RIGHT_BUTTON
        }
    }

    fun isDraggableButtonZone(zone: RadialMouseZone): Boolean =
        zone == RadialMouseZone.LEFT_BUTTON ||
            zone == RadialMouseZone.RIGHT_BUTTON ||
            zone == RadialMouseZone.MIDDLE_BUTTON

    fun mouseButtonForZone(zone: RadialMouseZone): FfiMouseButton? = when (zone) {
        RadialMouseZone.LEFT_BUTTON -> FfiMouseButton.LEFT
        RadialMouseZone.RIGHT_BUTTON -> FfiMouseButton.RIGHT
        RadialMouseZone.MIDDLE_BUTTON -> FfiMouseButton.MIDDLE
        else -> null
    }

    /** True visual mid-radius Y inside the top `SCROLL_TOP` petal (`0 .. outerRadiusPx - centerRadiusPx`). */
    fun scrollTopMidLocalY(centerRadiusPx: Float, outerRadiusPx: Float): Float {
        if (!centerRadiusPx.isFinite() || !outerRadiusPx.isFinite()) return 0f
        return ((outerRadiusPx - centerRadiusPx).coerceAtLeast(0f)) * 0.5f
    }

    /** Returns `+notchDelta` (scroll up) for upper half tap and `-notchDelta` (scroll down) for lower half tap. */
    fun scrollTopTapDelta(
        localY: Float,
        centerRadiusPx: Float,
        outerRadiusPx: Float,
        notchDelta: Short = 120,
    ): Short {
        val midY = scrollTopMidLocalY(centerRadiusPx, outerRadiusPx)
        return if (localY < midY) notchDelta else (-notchDelta).toShort()
    }
}

/**
 * Tracks one active `pointerId` strictly in raw Android kernel screen pixel coordinates so
 * Compose placement passes (`Modifier.offset`) can never induce a 120Hz delta feedback loop.
 */
internal class RadialMouseRawDragTracker {
    var activePointerId: Int = MotionEvent.INVALID_POINTER_ID
        private set
    private var prevRawX: Float = 0f
    private var prevRawY: Float = 0f
    var totalMovedPx: Float = 0f
        private set

    fun isActive(): Boolean = activePointerId != MotionEvent.INVALID_POINTER_ID

    fun begin(pointerId: Int, rawX: Float, rawY: Float): Boolean {
        if (activePointerId != MotionEvent.INVALID_POINTER_ID) return false
        if (pointerId == MotionEvent.INVALID_POINTER_ID || !rawX.isFinite() || !rawY.isFinite()) {
            return false
        }
        activePointerId = pointerId
        prevRawX = rawX
        prevRawY = rawY
        totalMovedPx = 0f
        return true
    }

    /** Returns raw screen-space delta `(dx, dy)` for [pointerId], or `null` if it is not the active pointer. */
    fun move(pointerId: Int, rawX: Float, rawY: Float): Offset? {
        if (pointerId != activePointerId || !rawX.isFinite() || !rawY.isFinite()) return null
        val dx = rawX - prevRawX
        val dy = rawY - prevRawY
        prevRawX = rawX
        prevRawY = rawY
        if (dx == 0f && dy == 0f) return Offset.Zero
        totalMovedPx += hypot(dx, dy)
        return Offset(dx, dy)
    }

    /** Ends tracking if [pointerId] matches the active pointer, returning `true` when ended. */
    fun endIfMatches(pointerId: Int): Boolean {
        if (activePointerId == MotionEvent.INVALID_POINTER_ID || pointerId != activePointerId) {
            return false
        }
        reset()
        return true
    }

    fun reset() {
        activePointerId = MotionEvent.INVALID_POINTER_ID
        prevRawX = 0f
        prevRawY = 0f
        totalMovedPx = 0f
    }
}

/**
 * Ref-counted physical mouse button dispatcher so simultaneous left-bar `左键/右键` triggers and
 * right-thumb radial wheel petals never fight each other or leave stuck buttons on `ACTION_CANCEL`.
 */
internal class RadialMouseButtonRefCounter {
    private val heldSources = LinkedHashMap<String, FfiMouseButton>()

    fun setSource(
        source: String,
        button: FfiMouseButton?,
        dispatch: (FfiMouseButton, Boolean) -> Unit,
    ): Boolean {
        val prev = heldSources.remove(source)
        if (prev != null && !heldSources.values.contains(prev)) {
            dispatch(prev, false)
        }
        if (button != null) {
            val alreadyDown = heldSources.values.contains(button)
            heldSources[source] = button
            if (!alreadyDown) {
                dispatch(button, true)
            }
        }
        return heldSources.isNotEmpty()
    }

    fun releaseAll(dispatch: (FfiMouseButton, Boolean) -> Unit) {
        if (heldSources.isEmpty()) return
        val toRelease = heldSources.values.toSet()
        heldSources.clear()
        for (btn in toRelease) {
            dispatch(btn, false)
        }
    }

    fun isAnyPressed(): Boolean = heldSources.isNotEmpty()

    fun isButtonHeld(button: FfiMouseButton): Boolean = heldSources.values.contains(button)
}

/**
 * Pure 无界趣连 (`Wujie`) deterministic 2D edge-shift & rigid wheel-to-cursor layout math.
 */
internal object RadialMouseLayoutHelper {
    const val MAX_SHIFT_X_RATIO = 0.40f
    const val MAX_SHIFT_Y_RATIO = 0.58f

    fun computeEdgeShift(
        cursorUnshiftedX: Float,
        cursorUnshiftedY: Float,
        leadX: Float,
        leadY: Float,
        wheelSizePx: Float,
        containerWidthPx: Float,
        containerHeightPx: Float,
        rightSidebarWidthPx: Float,
        marginPx: Float,
        expanded: Boolean,
        leftSafePx: Float = 0f,
        topSafePx: Float = 0f,
        bottomSafePx: Float = 0f,
        wheelPadPx: Float = 0f,
    ): Offset {
        if (!expanded ||
            !cursorUnshiftedX.isFinite() ||
            !cursorUnshiftedY.isFinite() ||
            !wheelSizePx.isFinite() ||
            !containerWidthPx.isFinite() ||
            !containerHeightPx.isFinite() ||
            containerWidthPx <= 0f ||
            containerHeightPx <= 0f
        ) {
            return Offset.Zero
        }
        val safeMargin = if (marginPx.isFinite()) marginPx.coerceAtLeast(0f) else 0f
        val safePad = if (wheelPadPx.isFinite()) wheelPadPx.coerceAtLeast(0f) else 0f
        val safeLeft = if (leftSafePx.isFinite()) leftSafePx.coerceAtLeast(0f) else 0f
        val safeTop = if (topSafePx.isFinite()) topSafePx.coerceAtLeast(0f) else 0f
        val safeBottom = if (bottomSafePx.isFinite()) bottomSafePx.coerceAtLeast(0f) else 0f
        val safeRight = if (rightSidebarWidthPx.isFinite()) rightSidebarWidthPx.coerceAtLeast(0f) else 0f
        val safeLeadX = if (leadX.isFinite()) leadX else 0f
        val safeLeadY = if (leadY.isFinite()) leadY else 0f

        val rawWheelX = cursorUnshiftedX + safeLeadX
        val rawWheelY = cursorUnshiftedY + safeLeadY

        val minVisibleX = safeLeft + safeMargin + safePad
        val maxVisibleX = (containerWidthPx - safeRight - wheelSizePx - safeMargin - safePad).coerceAtLeast(minVisibleX)
        val minVisibleY = safeTop + safeMargin + safePad
        val maxVisibleY = (containerHeightPx - safeBottom - wheelSizePx - safeMargin - safePad).coerceAtLeast(minVisibleY)

        val rawShiftX = when {
            rawWheelX > maxVisibleX -> -(rawWheelX - maxVisibleX)
            rawWheelX < minVisibleX -> (minVisibleX - rawWheelX)
            else -> 0f
        }
        val rawShiftY = when {
            rawWheelY > maxVisibleY -> -(rawWheelY - maxVisibleY)
            rawWheelY < minVisibleY -> (minVisibleY - rawWheelY)
            else -> 0f
        }

        val maxShiftX = (containerWidthPx * MAX_SHIFT_X_RATIO).coerceAtLeast(0f)
        val maxShiftY = (containerHeightPx * MAX_SHIFT_Y_RATIO).coerceAtLeast(0f)
        return Offset(
            x = rawShiftX.coerceIn(-maxShiftX, maxShiftX),
            y = rawShiftY.coerceIn(-maxShiftY, maxShiftY),
        )
    }

    /**
     * Computes the exact visual top-left of the radial wheel rigidly locked to the cursor arrow tip:
     * `visualWheelTopLeft = (cursorUnshifted + edgeShift) + (leadX, leadY)`.
     */
    fun computeRigidWheelTopLeft(
        cursorUnshiftedX: Float,
        cursorUnshiftedY: Float,
        edgeShift: Offset,
        leadX: Float,
        leadY: Float,
    ): Offset {
        val cx = if (cursorUnshiftedX.isFinite()) cursorUnshiftedX else 0f
        val cy = if (cursorUnshiftedY.isFinite()) cursorUnshiftedY else 0f
        val sx = if (edgeShift.x.isFinite()) edgeShift.x else 0f
        val sy = if (edgeShift.y.isFinite()) edgeShift.y else 0f
        val lx = if (leadX.isFinite()) leadX else 0f
        val ly = if (leadY.isFinite()) leadY else 0f
        return Offset(
            x = cx + sx + lx,
            y = cy + sy + ly,
        )
    }

    fun clampCollapsedPos(
        pos: Offset,
        collapsedSizePx: Float,
        containerWidthPx: Float,
        containerHeightPx: Float,
        rightSidebarWidthPx: Float,
        marginPx: Float,
        leftBarWidthPx: Float = 0f,
    ): Offset {
        val safeMargin = if (marginPx.isFinite()) marginPx.coerceAtLeast(0f) else 0f
        val safeLeft = if (leftBarWidthPx.isFinite()) leftBarWidthPx.coerceAtLeast(0f) else 0f
        val safeRight = (containerWidthPx - rightSidebarWidthPx.coerceAtLeast(0f))
            .coerceAtLeast(collapsedSizePx + safeMargin)
        val safeBottom = containerHeightPx.coerceAtLeast(collapsedSizePx + safeMargin)
        val maxX = (safeRight - collapsedSizePx - 4f).coerceAtLeast(safeMargin)
        val minX = (safeLeft + safeMargin).coerceAtMost(maxX)
        return Offset(
            x = (if (pos.x.isFinite()) pos.x else minX).coerceIn(minX, maxX),
            y = (if (pos.y.isFinite()) pos.y else safeMargin).coerceIn(
                safeMargin,
                (safeBottom - collapsedSizePx - safeMargin).coerceAtLeast(safeMargin),
            ),
        )
    }

    fun defaultCollapsedPos(
        collapsedSizePx: Float,
        containerWidthPx: Float,
        containerHeightPx: Float,
        rightSidebarWidthPx: Float,
        marginPx: Float,
        leftBarWidthPx: Float = 0f,
        verticalBias: Float = 0.5f,
    ): Offset {
        val safeMargin = if (marginPx.isFinite()) marginPx.coerceAtLeast(0f) else 0f
        val safeLeft = if (leftBarWidthPx.isFinite()) leftBarWidthPx.coerceAtLeast(0f) else 0f
        val safeRight = (containerWidthPx - rightSidebarWidthPx.coerceAtLeast(0f))
            .coerceAtLeast(collapsedSizePx + safeMargin)
        val safeBottom = containerHeightPx.coerceAtLeast(collapsedSizePx + safeMargin)
        val maxX = (safeRight - collapsedSizePx - 4f).coerceAtLeast(safeMargin)
        val minX = (safeLeft + safeMargin).coerceAtMost(maxX)
        val minY = safeMargin
        val maxY = (safeBottom - collapsedSizePx - safeMargin).coerceAtLeast(minY)
        val safeBias = if (verticalBias.isFinite()) verticalBias.coerceIn(0f, 1f) else 0.5f
        return Offset(
            x = maxX.coerceAtLeast(minX),
            y = minY + (maxY - minY) * safeBias,
        )
    }

    fun toNormalizedPos(
        pos: Offset,
        collapsedSizePx: Float,
        containerWidthPx: Float,
        containerHeightPx: Float,
        rightSidebarWidthPx: Float,
        marginPx: Float,
        leftBarWidthPx: Float = 0f,
    ): Pair<Float, Float> {
        val safeMargin = if (marginPx.isFinite()) marginPx.coerceAtLeast(0f) else 0f
        val safeLeft = if (leftBarWidthPx.isFinite()) leftBarWidthPx.coerceAtLeast(0f) else 0f
        val safeRight = (containerWidthPx - rightSidebarWidthPx.coerceAtLeast(0f))
            .coerceAtLeast(collapsedSizePx + safeMargin)
        val safeBottom = containerHeightPx.coerceAtLeast(collapsedSizePx + safeMargin)
        val maxX = (safeRight - collapsedSizePx - 4f).coerceAtLeast(safeMargin)
        val minX = (safeLeft + safeMargin).coerceAtMost(maxX)
        val minY = safeMargin
        val maxY = (safeBottom - collapsedSizePx - safeMargin).coerceAtLeast(minY)
        val nx = if (maxX > minX) ((pos.x - minX) / (maxX - minX)).coerceIn(0f, 1f) else 1f
        val ny = if (maxY > minY) ((pos.y - minY) / (maxY - minY)).coerceIn(0f, 1f) else 0.5f
        return nx to ny
    }

    fun fromNormalizedPos(
        normX: Float,
        normY: Float,
        collapsedSizePx: Float,
        containerWidthPx: Float,
        containerHeightPx: Float,
        rightSidebarWidthPx: Float,
        marginPx: Float,
        leftBarWidthPx: Float = 0f,
    ): Offset {
        val safeMargin = if (marginPx.isFinite()) marginPx.coerceAtLeast(0f) else 0f
        val safeLeft = if (leftBarWidthPx.isFinite()) leftBarWidthPx.coerceAtLeast(0f) else 0f
        val safeRight = (containerWidthPx - rightSidebarWidthPx.coerceAtLeast(0f))
            .coerceAtLeast(collapsedSizePx + safeMargin)
        val safeBottom = containerHeightPx.coerceAtLeast(collapsedSizePx + safeMargin)
        val maxX = (safeRight - collapsedSizePx - 4f).coerceAtLeast(safeMargin)
        val minX = (safeLeft + safeMargin).coerceAtMost(maxX)
        val minY = safeMargin
        val maxY = (safeBottom - collapsedSizePx - safeMargin).coerceAtLeast(minY)
        val nx = if (normX.isFinite()) normX.coerceIn(0f, 1f) else 1f
        val ny = if (normY.isFinite()) normY.coerceIn(0f, 1f) else 0.5f
        return Offset(
            x = minX + (maxX - minX) * nx,
            y = minY + (maxY - minY) * ny,
        )
    }
}

/** Extracts Android kernel raw display coordinates for [pointerIndex] without Compose `localToRoot()`. */
internal fun extractRawScreenPos(event: MotionEvent, pointerIndex: Int): Offset {
    return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
        Offset(event.getRawX(pointerIndex), event.getRawY(pointerIndex))
    } else {
        val rootOffsetX = event.rawX - event.x
        val rootOffsetY = event.rawY - event.y
        Offset(event.getX(pointerIndex) + rootOffsetX, event.getY(pointerIndex) + rootOffsetY)
    }
}
