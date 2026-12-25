package com.remotedesktop.client.ui

import android.os.Build
import android.view.MotionEvent
import androidx.compose.ui.geometry.Offset
import com.remotedesktop.client.input.WheelScrollIntegrator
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

    /**
     * Returns `true` when `(dx, dy)` falls inside the transparent anti-miss guard halo just outside
     * the circular wheel rim (`outerRadiusPx < dist <= outerRadiusPx + haloPx`).
     */
    fun isInsideTouchHalo(
        dx: Float,
        dy: Float,
        outerRadiusPx: Float,
        haloPx: Float,
    ): Boolean {
        if (!dx.isFinite() || !dy.isFinite() || !outerRadiusPx.isFinite() || !haloPx.isFinite() || haloPx <= 0f) {
            return false
        }
        val dist = hypot(dx, dy)
        return dist.isFinite() && dist > outerRadiusPx && dist <= outerRadiusPx + haloPx
    }

    /**
     * Returns `true` when `(localX, localY)` inside the outer wheel box falls inside the 10:30
     * built-in arrow tip corner guard (`0..haloPx + 22dp` x `0..haloPx + 26dp`), absorbing rapid
     * taps near the arrow tip so they never leak through to `TouchEngine`.
     */
    fun isInsideArrowTipGuard(
        localX: Float,
        localY: Float,
        haloPx: Float,
        dpPx: Float,
    ): Boolean {
        if (!localX.isFinite() || !localY.isFinite() || !haloPx.isFinite() || !dpPx.isFinite()) {
            return false
        }
        val safeHalo = haloPx.coerceAtLeast(0f)
        val safeDp = dpPx.coerceAtLeast(0f)
        return localX in 0f..(safeHalo + 22f * safeDp) &&
            localY in 0f..(safeHalo + 26f * safeDp)
    }

    /**
     * Widens button drag slop (`1.65x`) on rapid repeat taps of the same petal within `320ms`
     * so quick double-clicks never accidentally turn into petal drags while single-press drags
     * remain responsive.
     */
    fun effectiveButtonDragSlopPx(
        baseSlopPx: Float,
        zone: RadialMouseZone,
        lastUpZone: RadialMouseZone,
        elapsedSinceUpMs: Long,
    ): Float {
        val safeBase = if (baseSlopPx.isFinite()) baseSlopPx.coerceAtLeast(0f) else 0f
        return if (isDraggableButtonZone(zone) && zone == lastUpZone && elapsedSinceUpMs in 0L..320L) {
            safeBase * 1.65f
        } else {
            safeBase
        }
    }

    /**
     * Accumulates vertical scroll drag on the `SCROLL_TOP` petal with consistent physical polarity:
     * - Drag DOWN (`dyPx > 0`) -> negative Windows wheel delta (scrolls page DOWN, matching lower-half tap `-120`).
     * - Drag UP (`dyPx < 0`) -> positive Windows wheel delta (scrolls page UP, matching upper-half tap `+120`).
     */
    fun accumulateScrollTopDrag(
        prevAccumPx: Float,
        dyPx: Float,
        stepPx: Float,
        scrollSpeed: Float = 1.0f,
        naturalScroll: Boolean = false,
    ): Pair<Short, Float> = WheelScrollIntegrator.accumulate(
        prevAccumPx = prevAccumPx,
        dyPx = dyPx,
        stepPx = stepPx,
        naturalScroll = naturalScroll,
        scrollSpeed = scrollSpeed,
    )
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
    const val DEFAULT_EDGE_PUSH_GAIN = 2.4f

    /**
     * Computes the concentric wheel center when expanding from [orbCenter], clamped strictly
     * inside the visible safe box `[minX + R .. maxX - R] × [minY + R .. maxY - R]` so zero
     * petals are clipped and initial edge shift starts cleanly at `Offset.Zero`.
     */
    fun computeConcentricExpandWheelCenter(
        orbCenter: Offset,
        wheelRadiusPx: Float,
        minX: Float,
        minY: Float,
        maxX: Float,
        maxY: Float,
    ): Offset {
        val safeR = if (wheelRadiusPx.isFinite()) wheelRadiusPx.coerceAtLeast(0f) else 0f
        val safeMinX = if (minX.isFinite()) minX else 0f
        val safeMinY = if (minY.isFinite()) minY else 0f
        val safeMaxX = if (maxX.isFinite()) maxX.coerceAtLeast(safeMinX) else safeMinX
        val safeMaxY = if (maxY.isFinite()) maxY.coerceAtLeast(safeMinY) else safeMinY

        val lowX = safeMinX + safeR
        val highX = safeMaxX - safeR
        val cx = if (orbCenter.x.isFinite()) orbCenter.x else (safeMinX + safeMaxX) * 0.5f
        val clampedX = if (lowX <= highX) cx.coerceIn(lowX, highX) else (safeMinX + safeMaxX) * 0.5f

        val lowY = safeMinY + safeR
        val highY = safeMaxY - safeR
        val cy = if (orbCenter.y.isFinite()) orbCenter.y else (safeMinY + safeMaxY) * 0.5f
        val clampedY = if (lowY <= highY) cy.coerceIn(lowY, highY) else (safeMinY + safeMaxY) * 0.5f

        return Offset(clampedX, clampedY)
    }

    /**
     * Maps the concentric expanded [wheelCenter] to its 10:30 cursor arrow tip screen coordinate:
     * `arrowTip = Offset(wheelCenter.x - R - leadX, wheelCenter.y - R - leadY)`.
     */
    fun computeExpandArrowTip(
        wheelCenter: Offset,
        wheelRadiusPx: Float,
        leadX: Float = 0f,
        leadY: Float = 0f,
    ): Offset {
        val cx = if (wheelCenter.x.isFinite()) wheelCenter.x else 0f
        val cy = if (wheelCenter.y.isFinite()) wheelCenter.y else 0f
        val r = if (wheelRadiusPx.isFinite()) wheelRadiusPx.coerceAtLeast(0f) else 0f
        val lx = if (leadX.isFinite()) leadX else 0f
        val ly = if (leadY.isFinite()) leadY else 0f
        return Offset(cx - r - lx, cy - r - ly)
    }

    /**
     * Stateful dead-zone camera ("屏幕让路" hysteresis) for the expanded Radial Virtual Mouse.
     *
     * - Keeps the desktop 100% stationary while the wheel moves inside `[minX..maxX] × [minY..maxY]`.
     * - Shifts the desktop only when the wheel crosses an outer safe boundary.
     * - While shifted, lifting or pulling inward freezes the camera in the dead-zone until the opposite
     *   wheel/cursor edge reaches the opposite boundary (preventing taskbar snap-back while aiming).
     * - Clamps strictly to exact desktop geometric bounds (`fitLeft..fitRight`, `fitTop..fitBottom`)
     *   so portrait viewports never clip at a hardcoded ratio and top/left edges never open black gaps.
     */
    fun stepStatefulEdgeShift(
        currentShift: Offset,
        cursorUnshiftedX: Float,
        cursorUnshiftedY: Float,
        leadX: Float,
        leadY: Float,
        wheelSizePx: Float,
        fitLeft: Float,
        fitTop: Float,
        fitRight: Float,
        fitBottom: Float,
        minX: Float,
        minY: Float,
        maxX: Float,
        maxY: Float,
        expanded: Boolean,
    ): Offset {
        if (!expanded ||
            !cursorUnshiftedX.isFinite() ||
            !cursorUnshiftedY.isFinite() ||
            !wheelSizePx.isFinite() ||
            wheelSizePx <= 0f ||
            !fitLeft.isFinite() ||
            !fitTop.isFinite() ||
            !fitRight.isFinite() ||
            !fitBottom.isFinite() ||
            !minX.isFinite() ||
            !minY.isFinite() ||
            !maxX.isFinite() ||
            !maxY.isFinite()
        ) {
            return Offset.Zero
        }
        val safeLeadX = if (leadX.isFinite()) leadX else 0f
        val safeLeadY = if (leadY.isFinite()) leadY else 0f
        var nextSx = if (currentShift.x.isFinite()) currentShift.x else 0f
        var nextSy = if (currentShift.y.isFinite()) currentShift.y else 0f

        val wheelLeft = cursorUnshiftedX + nextSx + safeLeadX
        val wheelRight = wheelLeft + wheelSizePx
        val leftEdge = minOf(wheelLeft, cursorUnshiftedX + nextSx)
        if (wheelRight > maxX) {
            nextSx -= (wheelRight - maxX)
        } else if (leftEdge < minX) {
            nextSx += (minX - leftEdge)
        }

        val wheelTop = cursorUnshiftedY + nextSy + safeLeadY
        val wheelBottom = wheelTop + wheelSizePx
        val topEdge = minOf(wheelTop, cursorUnshiftedY + nextSy)
        if (wheelBottom > maxY) {
            nextSy -= (wheelBottom - maxY)
        } else if (topEdge < minY) {
            nextSy += (minY - topEdge)
        }

        val upperShiftX = (minX - (fitLeft + minOf(0f, safeLeadX))).coerceAtLeast(0f)
        val lowerShiftX = (maxX - (fitRight + safeLeadX + wheelSizePx)).coerceAtMost(0f)
        val upperShiftY = (minY - (fitTop + minOf(0f, safeLeadY))).coerceAtLeast(0f)
        val lowerShiftY = (maxY - (fitBottom + safeLeadY + wheelSizePx)).coerceAtMost(0f)

        return Offset(
            x = nextSx.coerceIn(lowerShiftX, upperShiftX),
            y = nextSy.coerceIn(lowerShiftY, upperShiftY),
        )
    }

    /**
     * Single-axis edge-push reachability gain (`2.4×`): stays strictly `1:1` inside the screen,
     * and accelerates only the axis actively pushing into a parked safe boundary while the remote
     * cursor has not yet reached the desktop border.
     */
    fun computeEdgePushGain(
        delta: Offset,
        wheelLeft: Float,
        wheelTop: Float,
        wheelSizePx: Float,
        minX: Float,
        minY: Float,
        maxX: Float,
        maxY: Float,
        cursorNormX: Float,
        cursorNormY: Float,
        gain: Float = DEFAULT_EDGE_PUSH_GAIN,
    ): Offset {
        if (!delta.x.isFinite() || !delta.y.isFinite() ||
            !wheelLeft.isFinite() || !wheelTop.isFinite() || !wheelSizePx.isFinite()
        ) {
            return Offset.Zero
        }
        val safeGain = if (gain.isFinite() && gain >= 1f) gain else 1f
        val safeNormX = if (cursorNormX.isFinite()) cursorNormX.coerceIn(0f, 1f) else 0.5f
        val safeNormY = if (cursorNormY.isFinite()) cursorNormY.coerceIn(0f, 1f) else 0.5f
        val edgeTol = 2f
        val pushRight = (wheelLeft + wheelSizePx >= maxX - edgeTol) && delta.x > 0f && safeNormX < 0.999f
        val pushLeft = (wheelLeft <= minX + edgeTol) && delta.x < 0f && safeNormX > 0.001f
        val pushBottom = (wheelTop + wheelSizePx >= maxY - edgeTol) && delta.y > 0f && safeNormY < 0.999f
        val pushTop = (wheelTop <= minY + edgeTol) && delta.y < 0f && safeNormY > 0.001f
        return Offset(
            x = delta.x * if (pushRight || pushLeft) safeGain else 1f,
            y = delta.y * if (pushBottom || pushTop) safeGain else 1f,
        )
    }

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
        safeTopPx: Float = 0f,
        safeBottomPx: Float = 0f,
    ): Offset {
        val safeMargin = if (marginPx.isFinite()) marginPx.coerceAtLeast(0f) else 0f
        val safeLeft = if (leftBarWidthPx.isFinite()) leftBarWidthPx.coerceAtLeast(0f) else 0f
        val topInset = if (safeTopPx.isFinite()) safeTopPx.coerceAtLeast(0f) else 0f
        val bottomInset = if (safeBottomPx.isFinite()) safeBottomPx.coerceAtLeast(0f) else 0f
        val safeRight = (containerWidthPx - rightSidebarWidthPx.coerceAtLeast(0f))
            .coerceAtLeast(collapsedSizePx + safeMargin)
        val safeBottom = (containerHeightPx - bottomInset).coerceAtLeast(collapsedSizePx + safeMargin + topInset)
        val maxX = (safeRight - collapsedSizePx - safeMargin).coerceAtLeast(safeMargin)
        val minX = (safeLeft + safeMargin).coerceAtMost(maxX)
        val minY = topInset + safeMargin
        val maxY = (safeBottom - collapsedSizePx - safeMargin).coerceAtLeast(minY)
        return Offset(
            x = (if (pos.x.isFinite()) pos.x else minX).coerceIn(minX, maxX),
            y = (if (pos.y.isFinite()) pos.y else minY).coerceIn(minY, maxY),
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
        safeTopPx: Float = 0f,
        safeBottomPx: Float = 0f,
    ): Offset {
        val safeMargin = if (marginPx.isFinite()) marginPx.coerceAtLeast(0f) else 0f
        val safeLeft = if (leftBarWidthPx.isFinite()) leftBarWidthPx.coerceAtLeast(0f) else 0f
        val topInset = if (safeTopPx.isFinite()) safeTopPx.coerceAtLeast(0f) else 0f
        val bottomInset = if (safeBottomPx.isFinite()) safeBottomPx.coerceAtLeast(0f) else 0f
        val safeRight = (containerWidthPx - rightSidebarWidthPx.coerceAtLeast(0f))
            .coerceAtLeast(collapsedSizePx + safeMargin)
        val safeBottom = (containerHeightPx - bottomInset).coerceAtLeast(collapsedSizePx + safeMargin + topInset)
        val maxX = (safeRight - collapsedSizePx - safeMargin).coerceAtLeast(safeMargin)
        val minX = (safeLeft + safeMargin).coerceAtMost(maxX)
        val minY = topInset + safeMargin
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
        safeTopPx: Float = 0f,
        safeBottomPx: Float = 0f,
    ): Pair<Float, Float> {
        val safeMargin = if (marginPx.isFinite()) marginPx.coerceAtLeast(0f) else 0f
        val safeLeft = if (leftBarWidthPx.isFinite()) leftBarWidthPx.coerceAtLeast(0f) else 0f
        val topInset = if (safeTopPx.isFinite()) safeTopPx.coerceAtLeast(0f) else 0f
        val bottomInset = if (safeBottomPx.isFinite()) safeBottomPx.coerceAtLeast(0f) else 0f
        val safeRight = (containerWidthPx - rightSidebarWidthPx.coerceAtLeast(0f))
            .coerceAtLeast(collapsedSizePx + safeMargin)
        val safeBottom = (containerHeightPx - bottomInset).coerceAtLeast(collapsedSizePx + safeMargin + topInset)
        val maxX = (safeRight - collapsedSizePx - safeMargin).coerceAtLeast(safeMargin)
        val minX = (safeLeft + safeMargin).coerceAtMost(maxX)
        val minY = topInset + safeMargin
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
        safeTopPx: Float = 0f,
        safeBottomPx: Float = 0f,
    ): Offset {
        val safeMargin = if (marginPx.isFinite()) marginPx.coerceAtLeast(0f) else 0f
        val safeLeft = if (leftBarWidthPx.isFinite()) leftBarWidthPx.coerceAtLeast(0f) else 0f
        val topInset = if (safeTopPx.isFinite()) safeTopPx.coerceAtLeast(0f) else 0f
        val bottomInset = if (safeBottomPx.isFinite()) safeBottomPx.coerceAtLeast(0f) else 0f
        val safeRight = (containerWidthPx - rightSidebarWidthPx.coerceAtLeast(0f))
            .coerceAtLeast(collapsedSizePx + safeMargin)
        val safeBottom = (containerHeightPx - bottomInset).coerceAtLeast(collapsedSizePx + safeMargin + topInset)
        val maxX = (safeRight - collapsedSizePx - safeMargin).coerceAtLeast(safeMargin)
        val minX = (safeLeft + safeMargin).coerceAtMost(maxX)
        val minY = topInset + safeMargin
        val maxY = (safeBottom - collapsedSizePx - safeMargin).coerceAtLeast(minY)
        val nx = if (normX.isFinite()) normX.coerceIn(0f, 1f) else 1f
        val ny = if (normY.isFinite()) normY.coerceIn(0f, 1f) else 0.5f
        return Offset(
            x = minX + (maxX - minX) * nx,
            y = minY + (maxY - minY) * ny,
        )
    }

    /**
     * Computes the negative vertical canvas shift (`<= 0f`) needed to lift the active Windows
     * input target (`focusUnliftedY`) cleanly above the Android soft keyboard (`imeBottomPx`),
     * leaving the screen untouched (`0f`) when the target is already comfortably visible above IME.
     */
    fun computeImeCanvasLiftY(
        focusUnliftedY: Float,
        viewHeightPx: Float,
        imeBottomPx: Float,
        clearancePx: Float,
    ): Float {
        if (!focusUnliftedY.isFinite() ||
            !viewHeightPx.isFinite() ||
            !imeBottomPx.isFinite() ||
            !clearancePx.isFinite() ||
            viewHeightPx <= 0f ||
            imeBottomPx <= 0f
        ) {
            return 0f
        }
        val safeClearance = clearancePx.coerceAtLeast(0f)
        val visibleBottom = (viewHeightPx - imeBottomPx - safeClearance)
            .coerceAtLeast(safeClearance.coerceAtMost(viewHeightPx * 0.5f))
        if (focusUnliftedY <= visibleBottom) {
            return 0f
        }
        val neededLift = focusUnliftedY - visibleBottom
        return -neededLift.coerceIn(0f, imeBottomPx)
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
