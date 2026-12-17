package com.remotedesktop.client.ui

import android.os.Build
import android.os.SystemClock
import android.view.MotionEvent
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.FastOutSlowInEasing
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.animateOffsetAsState
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.scaleIn
import androidx.compose.animation.scaleOut
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.defaultMinSize
import androidx.compose.foundation.layout.displayCutoutPadding
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.Mouse
import androidx.compose.material.icons.filled.OpenWith
import androidx.compose.material3.Icon
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.ExperimentalComposeUiApi
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.shadow
import androidx.compose.ui.geometry.CornerRadius
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Rect
import androidx.compose.ui.geometry.RoundRect
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.graphics.drawscope.clipPath
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import com.remotedesktop.client.input.WheelScrollIntegrator
import androidx.compose.ui.input.pointer.pointerInteropFilter
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.onClick
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.remotedesktop.client.input.TouchSettings
import kotlinx.coroutines.delay
import uniffi.core_client_ffi.FfiMouseButton
import kotlin.math.PI
import kotlin.math.atan2
import kotlin.math.hypot
import kotlin.math.roundToInt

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
 *
 * Key invariant: whenever the radial wheel is expanded, its visual top-left is ALWAYS rigidly
 * locked to `visualCursor + (leadX, leadY)` with ZERO independent wheel clamping and ZERO spring
 * lag. Near any of the 4 screen edges (or corners), the entire canvas + cursor + wheel glide as
 * one rigid unit (`edgeShift`) so the wheel never clips off-screen or collides with the right
 * sidebar while the cursor arrow tip reaches every corner `(0..1, 0..1)` with pixel precision.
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

/**
 * Pure 无界趣连 (`Wujie`) 5-Zone Radial Virtual Mouse Overlay:
 *
 * - **Raw Android kernel screen coordinates** (`event.getRawX(idx)` / `getRawY(idx)` on API 29+,
 *   window-offset fallback on API 26–28) via `pointerInteropFilter` with per-`pointerId` tracking
 *   eliminate 120Hz placement-pass jitter on both the collapsed circular icon and the expanded wheel.
 * - **Zero teleporting on grab**: dragging `✛` (or any held button petal past `8.dp` slop) moves
 *   cursor and wheel strictly in `1:1` lockstep by applied delta without yanking `wheelTopLeft`.
 * - **Bottom canvas auto-lift**: reaching the Windows taskbar smoothly shifts the video canvas +
 *   local cursor upward (`<= 0f`, up to `wheelSizePx * 0.72f`) so the entire radial wheel stays
 *   comfortably visible under the user's thumb while the cursor tip reaches `y = 100%`.
 * - **Held-petal drag for ALL button petals** (`左键`, `右键`, `中键`): highlights the petal and
 *   turns the local cursor arrow sky-blue (`#3B82F6`), then drags past `8.dp` slop while held.
 * - **Dynamic left black-bar `右键` (top) & `左键` (bottom) triggers**: appear ONLY while actively
 *   dragging `✛` (remaining visible until a held left-bar trigger is released), keeping the left
 *   black bar unobstructed for the 3-zone edge drawers at idle.
 */
@OptIn(ExperimentalComposeUiApi::class)
@Composable
fun RadialVirtualMouseOverlay(
    containerWidthPx: Float,
    containerHeightPx: Float,
    leftBarWidthPx: Float,
    rightSidebarWidthPx: Float,
    showLeftMouseButtons: Boolean,
    showLeftTelemetry: Boolean,
    touchSettings: TouchSettings,
    expanded: Boolean,
    cursorUnshiftedScreenPos: Pair<Float, Float>,
    onCanvasEdgeShiftChange: (Offset) -> Unit,
    onExpandedChange: (Boolean) -> Unit,
    onAnyButtonPressedChange: (Boolean) -> Unit,
    onPointerDragActiveChange: (Boolean) -> Unit,
    onLeftBarTriggersVisibleChange: (Boolean) -> Unit,
    getCursorUnliftedScreenPos: () -> Pair<Float, Float>,
    onMoveCursorByScreenDeltaApplied: (dxPx: Float, dyPx: Float) -> Pair<Float, Float>,
    onSendMouseButton: (FfiMouseButton, Boolean) -> Unit,
    onSendMouseWheel: (Short, Short) -> Unit,
    hasActiveLeftDrawer: Boolean = false,
    safeInsets: SafeEdgeInsets = SafeEdgeInsets(),
    initialCollapsedNormX: Float = -1f,
    initialCollapsedNormY: Float = -1f,
    verticalBias: Float = 0.5f,
    onCollapsedPosNormChanged: (Float, Float) -> Unit = { _, _ -> },
    modifier: Modifier = Modifier,
) {
    val density = LocalDensity.current
    val haptic = LocalHapticFeedback.current
    val hostView = LocalView.current

    val collapsedSizeDp = 46.dp
    val collapsedSizePx = with(density) { collapsedSizeDp.toPx() }
    val wheelSizeDp = 132.dp
    val wheelSizePx = with(density) { wheelSizeDp.toPx() }
    val wheelPadDp = 8.dp
    val wheelPadPx = with(density) { wheelPadDp.toPx() }
    val wheelContainerSizeDp = wheelSizeDp + wheelPadDp * 2
    val wheelRadiusPx = wheelSizePx * 0.5f
    val wheelCenterRadiusPx = with(density) { 23.dp.toPx() }

    val closeBtnVisibleSizeDp = 26.dp
    val closeBtnTouchSizeDp = 44.dp
    val marginPx = with(density) { 6.dp.toPx() }
    val tapSlopPx = with(density) { 8.dp.toPx() }
    val buttonDragSlopPx = with(density) { 8.dp.toPx() }
    val scrollStepPx = WheelScrollIntegrator.stepPxForDensity(density.density)
    val safeLeftPx = with(density) { 8.dp.toPx() }
    val safeTopPx = with(density) { safeInsets.top.toPx() }
    val safeBottomPx = with(density) { safeInsets.bottom.toPx() }

    // Places the arrow tip snug outside the circular wheel's 10:30 shoulder (~11 dp off the arc)
    // so targeting feels laser-sharp and the wheel footprint stays compact without premature edge shifts.
    val radialLeadX = with(density) { (-6).dp.toPx() }
    val radialLeadY = with(density) { (-6).dp.toPx() }

    val latestContainerW by rememberUpdatedState(containerWidthPx)
    val latestContainerH by rememberUpdatedState(containerHeightPx)
    val latestLeftBarW by rememberUpdatedState(leftBarWidthPx)
    val latestRightSidebarW by rememberUpdatedState(rightSidebarWidthPx)
    val latestTouchSettings by rememberUpdatedState(touchSettings)
    val latestGetCursorUnlifted by rememberUpdatedState(getCursorUnliftedScreenPos)
    val latestMoveCursorApplied by rememberUpdatedState(onMoveCursorByScreenDeltaApplied)
    val latestSendButton by rememberUpdatedState(onSendMouseButton)
    val latestSendWheel by rememberUpdatedState(onSendMouseWheel)
    val latestOnExpandedChange by rememberUpdatedState(onExpandedChange)
    val latestOnAnyButtonPressed by rememberUpdatedState(onAnyButtonPressedChange)
    val latestOnEdgeShiftChange by rememberUpdatedState(onCanvasEdgeShiftChange)
    val latestOnCollapsedNormChanged by rememberUpdatedState(onCollapsedPosNormChanged)

    var lastInteractMs by remember { mutableLongStateOf(SystemClock.elapsedRealtime()) }
    var dimmed by remember { mutableStateOf(false) }

    var activeRadialZone by remember { mutableStateOf(RadialMouseZone.OUTSIDE) }
    var isCenterDragging by remember { mutableStateOf(false) }
    var isPetalDragging by remember { mutableStateOf(false) }
    var leftBarLeftHeld by remember { mutableStateOf(false) }
    var leftBarRightHeld by remember { mutableStateOf(false) }

    val buttonRefCounter = remember { RadialMouseButtonRefCounter() }
    val collapsedDragTracker = remember { RadialMouseRawDragTracker() }
    val wheelDragTracker = remember { RadialMouseRawDragTracker() }
    val wheelGestureState = remember {
        object {
            var zone: RadialMouseZone = RadialMouseZone.OUTSIDE
            var downLocalY: Float = 0f
            var scrollAccum: Float = 0f
            var didScrollDrag: Boolean = false
        }
    }

    fun setSourceButton(source: String, button: FfiMouseButton?) {
        val anyHeld = buttonRefCounter.setSource(source, button) { btn, pressed ->
            latestSendButton(btn, pressed)
        }
        latestOnAnyButtonPressed(anyHeld)
    }

    fun endWheelGesture() {
        wheelDragTracker.reset()
        wheelGestureState.zone = RadialMouseZone.OUTSIDE
        wheelGestureState.scrollAccum = 0f
        wheelGestureState.didScrollDrag = false
        activeRadialZone = RadialMouseZone.OUTSIDE
        isCenterDragging = false
        isPetalDragging = false
        setSourceButton("widget", null)
    }

    fun releaseAllButtons() {
        buttonRefCounter.releaseAll { btn, pressed ->
            latestSendButton(btn, pressed)
        }
        collapsedDragTracker.reset()
        wheelDragTracker.reset()
        wheelGestureState.zone = RadialMouseZone.OUTSIDE
        wheelGestureState.scrollAccum = 0f
        wheelGestureState.didScrollDrag = false
        activeRadialZone = RadialMouseZone.OUTSIDE
        isCenterDragging = false
        isPetalDragging = false
        leftBarLeftHeld = false
        leftBarRightHeld = false
        latestOnAnyButtonPressed(false)
    }

    var hasInitializedPos by remember { mutableStateOf(containerWidthPx > 0f && containerHeightPx > 0f) }
    var savedNormX by remember { mutableFloatStateOf(initialCollapsedNormX) }
    var savedNormY by remember { mutableFloatStateOf(initialCollapsedNormY) }

    var collapsedPos by remember {
        mutableStateOf(
            if (containerWidthPx > 0f && containerHeightPx > 0f) {
                val initPos = if (initialCollapsedNormX in 0f..1f && initialCollapsedNormY in 0f..1f) {
                    RadialMouseLayoutHelper.fromNormalizedPos(
                        normX = initialCollapsedNormX,
                        normY = initialCollapsedNormY,
                        collapsedSizePx = collapsedSizePx,
                        containerWidthPx = containerWidthPx,
                        containerHeightPx = containerHeightPx,
                        rightSidebarWidthPx = rightSidebarWidthPx,
                        marginPx = marginPx,
                        leftBarWidthPx = leftBarWidthPx,
                    )
                } else {
                    RadialMouseLayoutHelper.defaultCollapsedPos(
                        collapsedSizePx = collapsedSizePx,
                        containerWidthPx = containerWidthPx,
                        containerHeightPx = containerHeightPx,
                        rightSidebarWidthPx = rightSidebarWidthPx,
                        marginPx = marginPx,
                        leftBarWidthPx = leftBarWidthPx,
                        verticalBias = verticalBias,
                    )
                }
                val (nx, ny) = RadialMouseLayoutHelper.toNormalizedPos(
                    pos = initPos,
                    collapsedSizePx = collapsedSizePx,
                    containerWidthPx = containerWidthPx,
                    containerHeightPx = containerHeightPx,
                    rightSidebarWidthPx = rightSidebarWidthPx,
                    marginPx = marginPx,
                    leftBarWidthPx = leftBarWidthPx,
                )
                savedNormX = nx
                savedNormY = ny
                initPos
            } else {
                Offset.Zero
            }
        )
    }

    // Left-edge dual-thumb triggers appear ONLY while actively dragging `✛` (or holding a trigger)
    // so merely expanding the wheel NEVER crowds the left bar or shoves the desktop sideways.
    val leftTriggersVisible = expanded &&
        showLeftMouseButtons &&
        !hasActiveLeftDrawer &&
        (isCenterDragging || leftBarLeftHeld || leftBarRightHeld)
    val triggerContentWidthDp = with(density) { leftBarWidthPx.coerceAtLeast(52.dp.toPx()).toDp() }
    val triggerLeftSafePx = safeLeftPx
    val latestTriggerLeftSafePx by rememberUpdatedState(triggerLeftSafePx)
    val latestSafeTopPx by rememberUpdatedState(safeTopPx)
    val latestSafeBottomPx by rememberUpdatedState(safeBottomPx)

    fun syncEdgeShiftImmediate(ux: Float, uy: Float, isExpanded: Boolean) {
        val shift = RadialMouseLayoutHelper.computeEdgeShift(
            cursorUnshiftedX = ux,
            cursorUnshiftedY = uy,
            leadX = radialLeadX,
            leadY = radialLeadY,
            wheelSizePx = wheelSizePx,
            containerWidthPx = latestContainerW,
            containerHeightPx = latestContainerH,
            rightSidebarWidthPx = latestRightSidebarW,
            marginPx = marginPx,
            expanded = isExpanded,
            leftSafePx = latestTriggerLeftSafePx,
            topSafePx = latestSafeTopPx,
            bottomSafePx = latestSafeBottomPx,
            wheelPadPx = wheelPadPx,
        )
        latestOnEdgeShiftChange(shift)
    }

    DisposableEffect(Unit) {
        onDispose {
            releaseAllButtons()
            onPointerDragActiveChange(false)
            onLeftBarTriggersVisibleChange(false)
            latestOnEdgeShiftChange(Offset.Zero)
        }
    }

    LaunchedEffect(expanded) {
        if (!expanded) {
            releaseAllButtons()
        }
    }

    LaunchedEffect(
        containerWidthPx,
        containerHeightPx,
        leftBarWidthPx,
        rightSidebarWidthPx,
        verticalBias,
        initialCollapsedNormX,
        initialCollapsedNormY,
    ) {
        if (containerWidthPx > 0f && containerHeightPx > 0f) {
            if (!hasInitializedPos) {
                val initPos = if (initialCollapsedNormX in 0f..1f && initialCollapsedNormY in 0f..1f) {
                    RadialMouseLayoutHelper.fromNormalizedPos(
                        normX = initialCollapsedNormX,
                        normY = initialCollapsedNormY,
                        collapsedSizePx = collapsedSizePx,
                        containerWidthPx = containerWidthPx,
                        containerHeightPx = containerHeightPx,
                        rightSidebarWidthPx = rightSidebarWidthPx,
                        marginPx = marginPx,
                        leftBarWidthPx = leftBarWidthPx,
                    )
                } else {
                    RadialMouseLayoutHelper.defaultCollapsedPos(
                        collapsedSizePx = collapsedSizePx,
                        containerWidthPx = containerWidthPx,
                        containerHeightPx = containerHeightPx,
                        rightSidebarWidthPx = rightSidebarWidthPx,
                        marginPx = marginPx,
                        leftBarWidthPx = leftBarWidthPx,
                        verticalBias = verticalBias,
                    )
                }
                collapsedPos = initPos
                val (nx, ny) = RadialMouseLayoutHelper.toNormalizedPos(
                    pos = initPos,
                    collapsedSizePx = collapsedSizePx,
                    containerWidthPx = containerWidthPx,
                    containerHeightPx = containerHeightPx,
                    rightSidebarWidthPx = rightSidebarWidthPx,
                    marginPx = marginPx,
                    leftBarWidthPx = leftBarWidthPx,
                )
                savedNormX = nx
                savedNormY = ny
                hasInitializedPos = true
            } else if (!collapsedDragTracker.isActive()) {
                val targetNormY = if (initialCollapsedNormY in 0f..1f) initialCollapsedNormY else verticalBias
                val targetNormX = if (savedNormX in 0f..1f) savedNormX else 1f
                savedNormY = if (initialCollapsedNormY in 0f..1f) initialCollapsedNormY else savedNormY
                collapsedPos = RadialMouseLayoutHelper.fromNormalizedPos(
                    normX = targetNormX,
                    normY = if (savedNormY in 0f..1f) savedNormY else targetNormY,
                    collapsedSizePx = collapsedSizePx,
                    containerWidthPx = containerWidthPx,
                    containerHeightPx = containerHeightPx,
                    rightSidebarWidthPx = rightSidebarWidthPx,
                    marginPx = marginPx,
                    leftBarWidthPx = leftBarWidthPx,
                )
            }
        }
    }

    // Smooth 170ms ease-out glide on expand/collapse (eliminates violent 1-frame desktop jump!),
    // while staying 100% rigid 0ms synchronous during active dragging (`isCenterDragging || isPetalDragging`).
    val targetEdgeShift = RadialMouseLayoutHelper.computeEdgeShift(
        cursorUnshiftedX = cursorUnshiftedScreenPos.first,
        cursorUnshiftedY = cursorUnshiftedScreenPos.second,
        leadX = radialLeadX,
        leadY = radialLeadY,
        wheelSizePx = wheelSizePx,
        containerWidthPx = containerWidthPx,
        containerHeightPx = containerHeightPx,
        rightSidebarWidthPx = rightSidebarWidthPx,
        marginPx = marginPx,
        expanded = expanded,
        leftSafePx = triggerLeftSafePx,
        topSafePx = safeTopPx,
        bottomSafePx = safeBottomPx,
        wheelPadPx = wheelPadPx,
    )
    val animatedEdgeShift by animateOffsetAsState(
        targetValue = targetEdgeShift,
        animationSpec = tween(durationMillis = 170, easing = FastOutSlowInEasing),
        label = "virtual_mouse_edge_shift",
    )
    val activeEdgeShift = if (isCenterDragging || isPetalDragging) targetEdgeShift else animatedEdgeShift

    var lastReportedShift by remember { mutableStateOf(Offset.Zero) }
    SideEffect {
        if (activeEdgeShift != lastReportedShift) {
            lastReportedShift = activeEdgeShift
            latestOnEdgeShiftChange(activeEdgeShift)
        }
    }

    LaunchedEffect(leftTriggersVisible) {
        onLeftBarTriggersVisibleChange(leftTriggersVisible)
    }

    val pointerDragActive = expanded && (isPetalDragging || (isCenterDragging && leftBarLeftHeld))
    LaunchedEffect(pointerDragActive) {
        onPointerDragActiveChange(pointerDragActive)
    }

    val isInteracting = activeRadialZone != RadialMouseZone.OUTSIDE ||
        leftBarLeftHeld ||
        leftBarRightHeld

    LaunchedEffect(lastInteractMs, expanded, isInteracting) {
        if (isInteracting) {
            dimmed = false
        } else {
            dimmed = false
            delay(2800L)
            dimmed = true
        }
    }

    val idleAlpha by animateFloatAsState(
        targetValue = when {
            isInteracting -> 0.98f
            expanded -> if (dimmed) 0.76f else 0.94f
            else -> if (dimmed) 0.56f else 0.92f
        },
        label = "virtual_mouse_alpha",
    )

    val visualWheelTopLeft = RadialMouseLayoutHelper.computeRigidWheelTopLeft(
        cursorUnshiftedX = cursorUnshiftedScreenPos.first,
        cursorUnshiftedY = cursorUnshiftedScreenPos.second,
        edgeShift = activeEdgeShift,
        leadX = radialLeadX,
        leadY = radialLeadY,
    )

    val topTriggerPaddingDp = if (showLeftTelemetry) 122.dp else 20.dp

    Box(modifier = modifier.fillMaxSize()) {
        // Left-edge dual-thumb `右键` (top) & `左键` (bottom) triggers while Virtual Mouse is expanded.
        // Outer width adds `safeInsets.start` so display cutouts never squeeze interactive touch width.
        AnimatedVisibility(
            visible = leftTriggersVisible,
            enter = fadeIn(animationSpec = tween(durationMillis = 120)),
            exit = fadeOut(animationSpec = tween(durationMillis = 140)),
            modifier = Modifier
                .align(Alignment.CenterStart)
                .fillMaxHeight()
                .width(triggerContentWidthDp + safeInsets.start),
        ) {
            Column(
                modifier = Modifier
                    .fillMaxSize()
                    .padding(
                        start = safeInsets.start,
                        top = safeInsets.top + topTriggerPaddingDp,
                        bottom = safeInsets.bottom + 20.dp,
                    ),
                horizontalAlignment = Alignment.CenterHorizontally,
                verticalArrangement = Arrangement.SpaceBetween,
            ) {
                LeftBarMouseTrigger(
                    label = "右键",
                    isRightButton = true,
                    pressed = leftBarRightHeld,
                    onPressedChange = { down ->
                        lastInteractMs = SystemClock.elapsedRealtime()
                        leftBarRightHeld = down
                        if (down) haptic.performHapticFeedback(HapticFeedbackType.LongPress)
                        setSourceButton("leftbar_right", if (down) FfiMouseButton.RIGHT else null)
                    },
                )
                LeftBarMouseTrigger(
                    label = "左键",
                    isRightButton = false,
                    pressed = leftBarLeftHeld,
                    onPressedChange = { down ->
                        lastInteractMs = SystemClock.elapsedRealtime()
                        leftBarLeftHeld = down
                        if (down) haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                        setSourceButton("leftbar_left", if (down) FfiMouseButton.LEFT else null)
                    },
                )
            }
        }

        AnimatedVisibility(
            visible = !expanded && hasInitializedPos,
            enter = scaleIn(initialScale = 0.78f, animationSpec = tween(140)) + fadeIn(tween(120)),
            exit = scaleOut(targetScale = 0.78f, animationSpec = tween(100)) + fadeOut(tween(90)),
            modifier = Modifier.offset { IntOffset(collapsedPos.x.roundToInt(), collapsedPos.y.roundToInt()) },
        ) {
            // Collapsed floating crystal Liquid Glass mouse orb — raw kernel screen coords (zero jitter!)
            Box(
                modifier = Modifier
                    .size(collapsedSizeDp)
                    .alpha(idleAlpha)
                    .shadow(10.dp, CircleShape)
                    .clip(CircleShape)
                    .background(
                        Brush.verticalGradient(
                            listOf(
                                Color(0xCC243147),
                                Color(0xBF131B2B),
                            ),
                        ),
                    )
                    .border(
                        1.1.dp,
                        Brush.linearGradient(
                            listOf(
                                Color.White.copy(alpha = 0.55f),
                                Color.White.copy(alpha = 0.14f),
                                Color(0xFF93C5FD).copy(alpha = 0.36f),
                            ),
                        ),
                        CircleShape,
                    )
                    .semantics {
                        contentDescription = "VirtualMouseToggle"
                        onClick {
                            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                            latestOnExpandedChange(true)
                            true
                        }
                    }
                    .pointerInteropFilter { event ->
                        when (event.actionMasked) {
                            MotionEvent.ACTION_DOWN,
                            MotionEvent.ACTION_POINTER_DOWN -> {
                                if (collapsedDragTracker.isActive()) {
                                    return@pointerInteropFilter true
                                }
                                val idx = event.actionIndex
                                if (event.actionMasked == MotionEvent.ACTION_DOWN) {
                                    hostView.requestUnbufferedDispatch(event)
                                }
                                val raw = extractRawScreenPos(event, idx)
                                val pid = event.getPointerId(idx)
                                if (collapsedDragTracker.begin(pid, raw.x, raw.y)) {
                                    lastInteractMs = System.currentTimeMillis()
                                    true
                                } else {
                                    false
                                }
                            }

                            MotionEvent.ACTION_MOVE -> {
                                val pid = collapsedDragTracker.activePointerId
                                if (pid == MotionEvent.INVALID_POINTER_ID) return@pointerInteropFilter false
                                val idx = event.findPointerIndex(pid)
                                if (idx < 0) {
                                    collapsedDragTracker.reset()
                                    return@pointerInteropFilter false
                                }
                                val raw = extractRawScreenPos(event, idx)
                                val delta = collapsedDragTracker.move(pid, raw.x, raw.y)
                                    ?: return@pointerInteropFilter true
                                if (delta != Offset.Zero && collapsedDragTracker.totalMovedPx > tapSlopPx) {
                                    lastInteractMs = System.currentTimeMillis()
                                    val nextPos = RadialMouseLayoutHelper.clampCollapsedPos(
                                        pos = collapsedPos + delta,
                                        collapsedSizePx = collapsedSizePx,
                                        containerWidthPx = latestContainerW,
                                        containerHeightPx = latestContainerH,
                                        rightSidebarWidthPx = latestRightSidebarW,
                                        marginPx = marginPx,
                                        leftBarWidthPx = latestLeftBarW,
                                    )
                                    collapsedPos = nextPos
                                    val (nx, ny) = RadialMouseLayoutHelper.toNormalizedPos(
                                        pos = nextPos,
                                        collapsedSizePx = collapsedSizePx,
                                        containerWidthPx = latestContainerW,
                                        containerHeightPx = latestContainerH,
                                        rightSidebarWidthPx = latestRightSidebarW,
                                        marginPx = marginPx,
                                        leftBarWidthPx = latestLeftBarW,
                                    )
                                    savedNormX = nx
                                    savedNormY = ny
                                }
                                true
                            }

                            MotionEvent.ACTION_POINTER_UP -> {
                                val pid = event.getPointerId(event.actionIndex)
                                val moved = collapsedDragTracker.totalMovedPx
                                if (collapsedDragTracker.endIfMatches(pid)) {
                                    if (moved <= tapSlopPx) {
                                        haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                        latestOnExpandedChange(true)
                                    } else {
                                        latestOnCollapsedNormChanged(savedNormX, savedNormY)
                                    }
                                }
                                true
                            }

                            MotionEvent.ACTION_UP -> {
                                val wasActive = collapsedDragTracker.isActive()
                                val moved = collapsedDragTracker.totalMovedPx
                                collapsedDragTracker.reset()
                                if (wasActive) {
                                    if (moved <= tapSlopPx) {
                                        haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                        latestOnExpandedChange(true)
                                    } else {
                                        latestOnCollapsedNormChanged(savedNormX, savedNormY)
                                    }
                                }
                                wasActive
                            }

                            MotionEvent.ACTION_CANCEL -> {
                                val wasActive = collapsedDragTracker.isActive()
                                collapsedDragTracker.reset()
                                wasActive
                            }

                            else -> collapsedDragTracker.isActive()
                        }
                    },
                contentAlignment = Alignment.Center,
            ) {
                Icon(
                    imageVector = Icons.Default.Mouse,
                    contentDescription = "虚拟鼠标",
                    tint = Color.White,
                    modifier = Modifier.size(22.dp),
                )
            }
        }

        AnimatedVisibility(
            visible = expanded,
            enter = scaleIn(initialScale = 0.72f, animationSpec = tween(150)) + fadeIn(tween(130)),
            exit = scaleOut(targetScale = 0.72f, animationSpec = tween(120)) + fadeOut(tween(100)),
            modifier = Modifier.offset {
                IntOffset(
                    (visualWheelTopLeft.x - wheelPadPx).roundToInt(),
                    (visualWheelTopLeft.y - wheelPadPx).roundToInt(),
                )
            },
        ) {
            // 无界趣连 Five-Zone Frosted Radial Mouse Wheel — raw kernel screen coords (zero jitter!)
            Box(
                modifier = Modifier
                    .size(wheelContainerSizeDp)
                    .alpha(idleAlpha)
                    .semantics { contentDescription = "RadialVirtualMouseWheel" },
            ) {
                Box(
                    modifier = Modifier
                        .align(Alignment.Center)
                        .size(wheelSizeDp),
                ) {
                    Canvas(
                        modifier = Modifier
                            .fillMaxSize()
                            .pointerInteropFilter { event ->
                            when (event.actionMasked) {
                                MotionEvent.ACTION_DOWN,
                                MotionEvent.ACTION_POINTER_DOWN -> {
                                    if (wheelDragTracker.isActive()) {
                                        return@pointerInteropFilter true
                                    }
                                    val idx = event.actionIndex
                                    val localX = event.getX(idx)
                                    val localY = event.getY(idx)
                                    val zone = RadialMouseHitTest.hitZone(
                                        dx = localX - wheelRadiusPx,
                                        dy = localY - wheelRadiusPx,
                                        centerRadiusPx = wheelCenterRadiusPx,
                                        outerRadiusPx = wheelRadiusPx,
                                    )
                                    if (zone == RadialMouseZone.OUTSIDE) {
                                        // Pass touches outside the circular wheel directly through to desktop
                                        return@pointerInteropFilter false
                                    }
                                    if (event.actionMasked == MotionEvent.ACTION_DOWN) {
                                        hostView.requestUnbufferedDispatch(event)
                                    }
                                    val raw = extractRawScreenPos(event, idx)
                                    val pid = event.getPointerId(idx)
                                    if (!wheelDragTracker.begin(pid, raw.x, raw.y)) {
                                        return@pointerInteropFilter false
                                    }

                                    lastInteractMs = System.currentTimeMillis()
                                    wheelGestureState.zone = zone
                                    wheelGestureState.downLocalY = localY
                                    wheelGestureState.scrollAccum = 0f
                                    wheelGestureState.didScrollDrag = false
                                    activeRadialZone = zone
                                    isCenterDragging = (zone == RadialMouseZone.CENTER_MOVE)
                                    isPetalDragging = false

                                    val btn = RadialMouseHitTest.mouseButtonForZone(zone)
                                    if (btn != null) {
                                        val feedback = if (btn == FfiMouseButton.RIGHT) {
                                            HapticFeedbackType.LongPress
                                        } else {
                                            HapticFeedbackType.TextHandleMove
                                        }
                                        haptic.performHapticFeedback(feedback)
                                        setSourceButton("widget", btn)
                                    }
                                    true
                                }

                                MotionEvent.ACTION_MOVE -> {
                                    val pid = wheelDragTracker.activePointerId
                                    if (pid == MotionEvent.INVALID_POINTER_ID) return@pointerInteropFilter false
                                    val idx = event.findPointerIndex(pid)
                                    if (idx < 0) {
                                        endWheelGesture()
                                        return@pointerInteropFilter false
                                    }
                                    val raw = extractRawScreenPos(event, idx)
                                    val delta = wheelDragTracker.move(pid, raw.x, raw.y)
                                        ?: return@pointerInteropFilter true
                                    if (delta != Offset.Zero) {
                                        lastInteractMs = System.currentTimeMillis()
                                        val zone = wheelGestureState.zone
                                        when {
                                            zone == RadialMouseZone.CENTER_MOVE -> {
                                                // Strict 1:1 cursor + rigid wheel + synchronous 2D edge shift
                                                latestMoveCursorApplied(delta.x, delta.y)
                                                val (nextUx, nextUy) = latestGetCursorUnlifted()
                                                syncEdgeShiftImmediate(nextUx, nextUy, isExpanded = true)
                                            }

                                            RadialMouseHitTest.isDraggableButtonZone(zone) -> {
                                                // Drag while holding ANY button petal (左键 / 右键 / 中键) past 8dp slop
                                                if (wheelDragTracker.totalMovedPx > buttonDragSlopPx) {
                                                    isPetalDragging = true
                                                    latestMoveCursorApplied(delta.x, delta.y)
                                                    val (nextUx, nextUy) = latestGetCursorUnlifted()
                                                    syncEdgeShiftImmediate(nextUx, nextUy, isExpanded = true)
                                                }
                                            }

                                            zone == RadialMouseZone.SCROLL_TOP -> {
                                                val ts = latestTouchSettings
                                                val (wheelDy, rem) = WheelScrollIntegrator.accumulate(
                                                    prevAccumPx = wheelGestureState.scrollAccum,
                                                    dyPx = delta.y,
                                                    stepPx = scrollStepPx,
                                                    naturalScroll = ts.naturalScroll,
                                                    scrollSpeed = ts.scrollSpeed,
                                                )
                                                wheelGestureState.scrollAccum = rem
                                                if (wheelDy.toInt() != 0) {
                                                    wheelGestureState.didScrollDrag = true
                                                    latestSendWheel(0, wheelDy)
                                                }
                                            }
                                        }
                                    }
                                    true
                                }

                                MotionEvent.ACTION_POINTER_UP -> {
                                    val pid = event.getPointerId(event.actionIndex)
                                    if (pid == wheelDragTracker.activePointerId) {
                                        if (wheelGestureState.zone == RadialMouseZone.SCROLL_TOP &&
                                            !wheelGestureState.didScrollDrag
                                        ) {
                                            val notch = RadialMouseHitTest.scrollTopTapDelta(
                                                localY = wheelGestureState.downLocalY,
                                                centerRadiusPx = wheelCenterRadiusPx,
                                                outerRadiusPx = wheelRadiusPx,
                                            )
                                            latestSendWheel(0, notch)
                                        }
                                        endWheelGesture()
                                    }
                                    true
                                }

                                MotionEvent.ACTION_UP -> {
                                    val wasActive = wheelDragTracker.isActive()
                                    if (wasActive) {
                                        if (wheelGestureState.zone == RadialMouseZone.SCROLL_TOP &&
                                            !wheelGestureState.didScrollDrag
                                        ) {
                                            val notch = RadialMouseHitTest.scrollTopTapDelta(
                                                localY = wheelGestureState.downLocalY,
                                                centerRadiusPx = wheelCenterRadiusPx,
                                                outerRadiusPx = wheelRadiusPx,
                                            )
                                            latestSendWheel(0, notch)
                                        }
                                        endWheelGesture()
                                    }
                                    wasActive
                                }

                                MotionEvent.ACTION_CANCEL -> {
                                    val wasActive = wheelDragTracker.isActive()
                                    endWheelGesture()
                                    wasActive
                                }

                                else -> wheelDragTracker.isActive()
                            }
                        },
                ) {
                    val strokeW = (wheelRadiusPx - wheelCenterRadiusPx) * 0.86f
                    val arcMidR = wheelCenterRadiusPx + strokeW * 0.56f
                    val topLeftArc = Offset(wheelRadiusPx - arcMidR, wheelRadiusPx - arcMidR)
                    val arcSize = Size(arcMidR * 2f, arcMidR * 2f)

                    val normalPetal = Color(0xBA1A2334)
                    val pressedPetal = Color(0xE83B82F6) // Luminous Liquid Glass sky-blue press highlight

                    drawArc(
                        color = if (activeRadialZone == RadialMouseZone.SCROLL_TOP) pressedPetal else normalPetal,
                        startAngle = 229f,
                        sweepAngle = 82f,
                        useCenter = false,
                        topLeft = topLeftArc,
                        size = arcSize,
                        style = Stroke(width = strokeW, cap = StrokeCap.Butt),
                    )
                    drawArc(
                        color = if (activeRadialZone == RadialMouseZone.RIGHT_BUTTON || leftBarRightHeld) pressedPetal else normalPetal,
                        startAngle = 319f,
                        sweepAngle = 82f,
                        useCenter = false,
                        topLeft = topLeftArc,
                        size = arcSize,
                        style = Stroke(width = strokeW, cap = StrokeCap.Butt),
                    )
                    drawArc(
                        color = if (activeRadialZone == RadialMouseZone.MIDDLE_BUTTON) pressedPetal else normalPetal,
                        startAngle = 49f,
                        sweepAngle = 82f,
                        useCenter = false,
                        topLeft = topLeftArc,
                        size = arcSize,
                        style = Stroke(width = strokeW, cap = StrokeCap.Butt),
                    )
                    drawArc(
                        color = if (activeRadialZone == RadialMouseZone.LEFT_BUTTON || leftBarLeftHeld) pressedPetal else normalPetal,
                        startAngle = 139f,
                        sweepAngle = 82f,
                        useCenter = false,
                        topLeft = topLeftArc,
                        size = arcSize,
                        style = Stroke(width = strokeW, cap = StrokeCap.Butt),
                    )
                    // Outer crystal Liquid Glass specular rim ring
                    drawCircle(
                        brush = Brush.linearGradient(
                            listOf(
                                Color.White.copy(alpha = 0.45f),
                                Color.White.copy(alpha = 0.12f),
                                Color(0xFF93C5FD).copy(alpha = 0.34f),
                            ),
                        ),
                        radius = wheelRadiusPx - 1.dp.toPx(),
                        center = Offset(wheelRadiusPx, wheelRadiusPx),
                        style = Stroke(width = 1.1.dp.toPx()),
                    )

                    // Center ✛ handle
                    drawCircle(
                        brush = if (activeRadialZone == RadialMouseZone.CENTER_MOVE) {
                            Brush.verticalGradient(listOf(Color(0xF060A5FA), Color(0xE82563EB)))
                        } else {
                            Brush.verticalGradient(listOf(Color(0xD82B3952), Color(0xCC161F30)))
                        },
                        radius = wheelCenterRadiusPx * 0.92f,
                        center = Offset(wheelRadiusPx, wheelRadiusPx),
                    )
                    drawCircle(
                        color = Color.White.copy(alpha = 0.42f),
                        radius = wheelCenterRadiusPx * 0.92f,
                        center = Offset(wheelRadiusPx, wheelRadiusPx),
                        style = Stroke(width = 1.dp.toPx()),
                    )
                }

                    // Crisp Chinese petal labels + subtle ▲/▼ indicators inside `SCROLL_TOP` (non-interactive overlay on Canvas)
                    Column(
                        modifier = Modifier
                            .align(Alignment.TopCenter)
                            .padding(top = 5.dp),
                        horizontalAlignment = Alignment.CenterHorizontally,
                    ) {
                        Text(
                            text = "▲",
                            color = Color.White.copy(alpha = 0.80f),
                            fontSize = 8.sp,
                            lineHeight = 9.sp,
                        )
                        Text(
                            text = "滚动",
                            color = Color.White,
                            fontSize = 11.sp,
                            lineHeight = 13.sp,
                            fontWeight = FontWeight.Medium,
                        )
                        Text(
                            text = "▼",
                            color = Color.White.copy(alpha = 0.80f),
                            fontSize = 8.sp,
                            lineHeight = 9.sp,
                        )
                    }
                    Text(
                        text = "中键",
                        color = Color.White,
                        fontSize = 10.5.sp,
                        fontWeight = FontWeight.Medium,
                        modifier = Modifier.align(Alignment.BottomCenter).offset(y = (-11).dp),
                    )
                    Text(
                        text = "左\n键",
                        color = Color.White,
                        fontSize = 10.sp,
                        lineHeight = 12.sp,
                        fontWeight = FontWeight.Medium,
                        modifier = Modifier.align(Alignment.CenterStart).offset(x = 13.dp),
                    )
                    Text(
                        text = "右\n键",
                        color = Color.White,
                        fontSize = 10.sp,
                        lineHeight = 12.sp,
                        fontWeight = FontWeight.Medium,
                        modifier = Modifier.align(Alignment.CenterEnd).offset(x = (-13).dp),
                    )
                    Icon(
                        imageVector = Icons.Default.OpenWith,
                        contentDescription = "拖动鼠标",
                        tint = Color.White,
                        modifier = Modifier.align(Alignment.Center).size(19.dp),
                    )
                }

                // Top-right `×` collapse button positioned cleanly outside petal hit sectors with >= 48.dp touch target
                Box(
                    modifier = Modifier
                        .align(Alignment.TopEnd)
                        .size(closeBtnTouchSizeDp)
                        .clickable {
                            releaseAllButtons()
                            latestOnExpandedChange(false)
                        },
                    contentAlignment = Alignment.Center,
                ) {
                    Box(
                        modifier = Modifier
                            .size(closeBtnVisibleSizeDp)
                            .clip(CircleShape)
                            .background(Color(0xD81E293B))
                            .border(1.dp, Color.White.copy(alpha = 0.42f), CircleShape),
                        contentAlignment = Alignment.Center,
                    ) {
                        Icon(
                            imageVector = Icons.Default.Close,
                            contentDescription = "收起虚拟鼠标",
                            tint = Color.White,
                            modifier = Modifier.size(15.dp),
                        )
                    }
                }
            }
        }
    }
}

/**
 * Dedicated Left Black-Bar Mouse Click Button (exact Wujie `46.53s–50.66s` dual-thumb ergonomics).
 * Supports independent hold + simultaneous right-thumb cursor dragging with per-`pointerId` tracking.
 */
@OptIn(ExperimentalComposeUiApi::class)
@Composable
private fun LeftBarMouseTrigger(
    label: String,
    isRightButton: Boolean,
    pressed: Boolean,
    onPressedChange: (Boolean) -> Unit,
) {
    val latestOnPressedChange by rememberUpdatedState(onPressedChange)
    val pointerTracker = remember {
        object {
            var activeId: Int = MotionEvent.INVALID_POINTER_ID
        }
    }

    DisposableEffect(Unit) {
        onDispose {
            if (pointerTracker.activeId != MotionEvent.INVALID_POINTER_ID) {
                pointerTracker.activeId = MotionEvent.INVALID_POINTER_ID
                latestOnPressedChange(false)
            }
        }
    }

    Column(
        modifier = Modifier
            .defaultMinSize(minWidth = 48.dp, minHeight = 48.dp)
            .width(50.dp)
            .clip(RoundedCornerShape(14.dp))
            .background(
                if (pressed) {
                    Brush.verticalGradient(listOf(Color(0xE03B82F6), Color(0xCC2563EB)))
                } else {
                    Brush.verticalGradient(listOf(Color(0xCC1E293B), Color(0xB80F172A)))
                },
            )
            .border(
                0.9.dp,
                if (pressed) Color.White.copy(alpha = 0.55f) else Color.White.copy(alpha = 0.28f),
                RoundedCornerShape(14.dp),
            )
            .semantics {
                contentDescription = if (isRightButton) "VirtualMouseLeftBarRightClick" else "VirtualMouseLeftBarLeftClick"
                onClick {
                    latestOnPressedChange(true)
                    latestOnPressedChange(false)
                    true
                }
            }
            .pointerInteropFilter { event ->
                when (event.actionMasked) {
                    MotionEvent.ACTION_DOWN,
                    MotionEvent.ACTION_POINTER_DOWN -> {
                        if (pointerTracker.activeId == MotionEvent.INVALID_POINTER_ID) {
                            pointerTracker.activeId = event.getPointerId(event.actionIndex)
                            latestOnPressedChange(true)
                        }
                        true
                    }

                    MotionEvent.ACTION_POINTER_UP -> {
                        val pid = event.getPointerId(event.actionIndex)
                        if (pid == pointerTracker.activeId) {
                            pointerTracker.activeId = MotionEvent.INVALID_POINTER_ID
                            latestOnPressedChange(false)
                        }
                        true
                    }

                    MotionEvent.ACTION_UP,
                    MotionEvent.ACTION_CANCEL -> {
                        if (pointerTracker.activeId != MotionEvent.INVALID_POINTER_ID) {
                            pointerTracker.activeId = MotionEvent.INVALID_POINTER_ID
                            latestOnPressedChange(false)
                        }
                        true
                    }

                    else -> pointerTracker.activeId != MotionEvent.INVALID_POINTER_ID
                }
            }
            .padding(vertical = 8.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.spacedBy(4.dp),
    ) {
        // Mini silhouette mouse icon highlighting either Left or Right button (exact Wujie `47.0s`)
        Canvas(modifier = Modifier.size(width = 18.dp, height = 24.dp)) {
            val w = size.width
            val h = size.height
            val r = w * 0.48f
            val splitY = h * 0.48f
            val p = Path().apply {
                addRoundRect(RoundRect(Rect(0f, 0f, w, h), CornerRadius(r, r)))
            }
            val lit = if (pressed) Color.White else Color(0xFFE2E8F0)
            val dim = if (pressed) Color(0x88BFDBFE) else Color(0x4464748B)
            clipPath(p) {
                drawRect(if (!isRightButton) lit else dim, Offset.Zero, Size(w * 0.5f, splitY))
                drawRect(if (isRightButton) lit else dim, Offset(w * 0.5f, 0f), Size(w * 0.5f, splitY))
                drawRect(dim, Offset(0f, splitY), Size(w, h - splitY))
            }
            drawPath(p, color = lit, style = Stroke(width = 1.2.dp.toPx()))
            drawLine(Color(0xFF0F172A), Offset(w * 0.5f, 0f), Offset(w * 0.5f, splitY), strokeWidth = 1.dp.toPx())
            drawLine(Color(0xFF0F172A), Offset(0f, splitY), Offset(w, splitY), strokeWidth = 1.dp.toPx())
        }
        Text(
            text = label,
            color = if (pressed) Color.White else Color(0xFFCBD5E1),
            fontSize = 10.sp,
            fontWeight = if (pressed) FontWeight.SemiBold else FontWeight.Normal,
        )
    }
}
