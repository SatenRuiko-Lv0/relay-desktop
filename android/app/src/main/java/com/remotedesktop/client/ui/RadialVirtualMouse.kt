package com.remotedesktop.client.ui

import android.os.Build
import android.view.MotionEvent
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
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
import androidx.compose.runtime.getValue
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
import androidx.compose.ui.geometry.CornerRadius
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Rect
import androidx.compose.ui.geometry.RoundRect
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.graphics.drawscope.clipPath
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.pointer.pointerInteropFilter
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.semantics.contentDescription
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
import kotlin.math.min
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

/** Pure coordinate clamping, zero-teleport drag stepping, and bottom canvas auto-lift math. */
internal object RadialMouseLayoutHelper {
    const val MAX_LIFT_WHEEL_RATIO = 0.72f
    const val MAX_LIFT_VIEWPORT_RATIO = 0.42f

    fun computeMaxLiftPx(wheelSizePx: Float, containerHeightPx: Float): Float {
        if (!wheelSizePx.isFinite() || !containerHeightPx.isFinite()) return 0f
        if (wheelSizePx <= 0f || containerHeightPx <= 0f) return 0f
        return min(wheelSizePx * MAX_LIFT_WHEEL_RATIO, containerHeightPx * MAX_LIFT_VIEWPORT_RATIO)
            .coerceAtLeast(0f)
    }

    fun clampWheelX(
        x: Float,
        wheelSizePx: Float,
        containerWidthPx: Float,
        rightSidebarWidthPx: Float,
        marginPx: Float,
        leftBarWidthPx: Float = 0f,
    ): Float {
        val safeW = if (containerWidthPx.isFinite() && containerWidthPx > 0f) containerWidthPx else wheelSizePx
        val safeLeft = if (leftBarWidthPx.isFinite()) leftBarWidthPx.coerceAtLeast(0f) else 0f
        val safeMargin = if (marginPx.isFinite()) marginPx.coerceAtLeast(0f) else 0f
        val safeRight = (safeW - rightSidebarWidthPx.coerceAtLeast(0f)).coerceAtLeast(wheelSizePx * 0.5f)
        val rawMaxX = (safeRight - wheelSizePx * 0.72f).coerceAtLeast(safeMargin)
        val minX = (safeLeft + safeMargin).coerceAtMost(rawMaxX)
        return (if (x.isFinite()) x else minX).coerceIn(minX, rawMaxX)
    }

    fun clampUnliftedWheelY(
        y: Float,
        wheelSizePx: Float,
        containerHeightPx: Float,
        marginPx: Float,
        maxLiftPx: Float,
    ): Float {
        val safeH = if (containerHeightPx.isFinite() && containerHeightPx > 0f) containerHeightPx else wheelSizePx
        val minY = marginPx.coerceAtLeast(0f) * 0.5f
        val safeLift = if (maxLiftPx.isFinite()) maxLiftPx.coerceAtLeast(0f) else 0f
        val maxUnliftedY = (safeH + safeLift - wheelSizePx - marginPx).coerceAtLeast(minY)
        return (if (y.isFinite()) y else minY).coerceIn(minY, maxUnliftedY)
    }

    fun computeInitialWheelTopLeft(
        cursorUnliftedX: Float,
        cursorUnliftedY: Float,
        leadX: Float,
        leadY: Float,
        wheelSizePx: Float,
        containerWidthPx: Float,
        containerHeightPx: Float,
        rightSidebarWidthPx: Float,
        marginPx: Float,
        maxLiftPx: Float,
        leftBarWidthPx: Float = 0f,
    ): Offset {
        val rawX = if (cursorUnliftedX.isFinite()) cursorUnliftedX + leadX else leftBarWidthPx + marginPx
        val rawY = if (cursorUnliftedY.isFinite()) cursorUnliftedY + leadY else marginPx
        return Offset(
            x = clampWheelX(rawX, wheelSizePx, containerWidthPx, rightSidebarWidthPx, marginPx, leftBarWidthPx),
            y = clampUnliftedWheelY(rawY, wheelSizePx, containerHeightPx, marginPx, maxLiftPx),
        )
    }

    /**
     * Advances the expanded wheel strictly by the applied cursor delta `(appliedDx, appliedDy)`,
     * preserving the exact rigid visual offset on grab with zero teleporting back to `cursor + lead`.
     */
    fun applyWheelDragDelta(
        prevUnliftedWheelTopLeft: Offset,
        appliedCursorDx: Float,
        appliedCursorDy: Float,
        wheelSizePx: Float,
        containerWidthPx: Float,
        containerHeightPx: Float,
        rightSidebarWidthPx: Float,
        marginPx: Float,
        maxLiftPx: Float,
        leftBarWidthPx: Float = 0f,
    ): Offset {
        val dx = if (appliedCursorDx.isFinite()) appliedCursorDx else 0f
        val dy = if (appliedCursorDy.isFinite()) appliedCursorDy else 0f
        return Offset(
            x = clampWheelX(
                x = prevUnliftedWheelTopLeft.x + dx,
                wheelSizePx = wheelSizePx,
                containerWidthPx = containerWidthPx,
                rightSidebarWidthPx = rightSidebarWidthPx,
                marginPx = marginPx,
                leftBarWidthPx = leftBarWidthPx,
            ),
            y = clampUnliftedWheelY(prevUnliftedWheelTopLeft.y + dy, wheelSizePx, containerHeightPx, marginPx, maxLiftPx),
        )
    }

    /**
     * Computes temporary upward canvas lift (`<= 0f`) when dragging the wheel near the bottom edge
     * so the entire radial wheel remains inside the screen while the cursor tip reaches the
     * very bottom pixel (`y = 1.0f`) of the Windows taskbar.
     */
    fun computeCanvasLiftY(
        unliftedWheelTopY: Float,
        wheelSizePx: Float,
        containerHeightPx: Float,
        bottomMarginPx: Float,
        maxLiftPx: Float,
        expanded: Boolean,
    ): Float {
        if (!expanded ||
            !unliftedWheelTopY.isFinite() ||
            !wheelSizePx.isFinite() ||
            !containerHeightPx.isFinite() ||
            containerHeightPx <= 0f
        ) {
            return 0f
        }
        val safeMaxLift = if (maxLiftPx.isFinite()) maxLiftPx.coerceAtLeast(0f) else 0f
        if (safeMaxLift <= 0f) return 0f
        val overflow = (unliftedWheelTopY + wheelSizePx + bottomMarginPx - containerHeightPx).coerceAtLeast(0f)
        return -overflow.coerceIn(0f, safeMaxLift)
    }

    fun computeVisualWheelTopLeft(
        unliftedWheelTopLeft: Offset,
        effectiveLiftY: Float,
        wheelSizePx: Float,
        containerWidthPx: Float,
        containerHeightPx: Float,
        rightSidebarWidthPx: Float,
        marginPx: Float,
        leftBarWidthPx: Float = 0f,
    ): Offset {
        val safeLift = if (effectiveLiftY.isFinite()) effectiveLiftY else 0f
        val minY = marginPx.coerceAtLeast(0f) * 0.5f
        val maxVisualY = (containerHeightPx - wheelSizePx - marginPx).coerceAtLeast(minY)
        return Offset(
            x = clampWheelX(unliftedWheelTopLeft.x, wheelSizePx, containerWidthPx, rightSidebarWidthPx, marginPx, leftBarWidthPx),
            y = (unliftedWheelTopLeft.y + safeLift).coerceIn(minY, maxVisualY),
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
    effectiveCanvasLiftY: Float,
    onTargetCanvasLiftYChange: (Float) -> Unit,
    onExpandedChange: (Boolean) -> Unit,
    onAnyButtonPressedChange: (Boolean) -> Unit,
    onPointerDragActiveChange: (Boolean) -> Unit,
    onLeftBarTriggersVisibleChange: (Boolean) -> Unit,
    getCursorUnliftedScreenPos: () -> Pair<Float, Float>,
    onMoveCursorByScreenDeltaApplied: (dxPx: Float, dyPx: Float) -> Pair<Float, Float>,
    onSendMouseButton: (FfiMouseButton, Boolean) -> Unit,
    onSendMouseWheel: (Short, Short) -> Unit,
    modifier: Modifier = Modifier,
) {
    val density = LocalDensity.current
    val haptic = LocalHapticFeedback.current
    val hostView = LocalView.current

    val collapsedSizeDp = 46.dp
    val collapsedSizePx = with(density) { collapsedSizeDp.toPx() }
    val wheelSizeDp = 172.dp
    val wheelSizePx = with(density) { wheelSizeDp.toPx() }
    val wheelRadiusPx = wheelSizePx * 0.5f
    val wheelCenterRadiusPx = with(density) { 29.dp.toPx() }

    val closeBtnSizeDp = 26.dp
    val marginPx = with(density) { 8.dp.toPx() }
    val tapSlopPx = with(density) { 8.dp.toPx() }
    val buttonDragSlopPx = with(density) { 8.dp.toPx() }
    val scrollStepPx = with(density) { 14.dp.toPx() }

    // Places the arrow tip cleanly outside the wheel's top-left outer shoulder with zero overlap
    // across the full vertical range [0%, 100%], even at maximum bottom taskbar auto-lift.
    val radialLeadX = with(density) { 6.dp.toPx() }
    val radialLeadY = with(density) { (-6).dp.toPx() }

    val maxLiftPx = RadialMouseLayoutHelper.computeMaxLiftPx(wheelSizePx, containerHeightPx)

    val latestContainerW by rememberUpdatedState(containerWidthPx)
    val latestContainerH by rememberUpdatedState(containerHeightPx)
    val latestLeftBarW by rememberUpdatedState(leftBarWidthPx)
    val latestRightSidebarW by rememberUpdatedState(rightSidebarWidthPx)
    val latestMaxLiftPx by rememberUpdatedState(maxLiftPx)
    val latestTouchSettings by rememberUpdatedState(touchSettings)
    val latestGetCursorUnlifted by rememberUpdatedState(getCursorUnliftedScreenPos)
    val latestMoveCursorApplied by rememberUpdatedState(onMoveCursorByScreenDeltaApplied)
    val latestSendButton by rememberUpdatedState(onSendMouseButton)
    val latestSendWheel by rememberUpdatedState(onSendMouseWheel)
    val latestOnExpandedChange by rememberUpdatedState(onExpandedChange)
    val latestOnAnyButtonPressed by rememberUpdatedState(onAnyButtonPressedChange)
    val latestOnTargetLiftChange by rememberUpdatedState(onTargetCanvasLiftYChange)

    var lastInteractMs by remember { mutableLongStateOf(System.currentTimeMillis()) }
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

    val safeRightEdge = (containerWidthPx - rightSidebarWidthPx).coerceAtLeast(collapsedSizePx + marginPx)

    var collapsedPos by remember {
        mutableStateOf(
            Offset(
                x = (safeRightEdge - collapsedSizePx - with(density) { 12.dp.toPx() }).coerceAtLeast(marginPx),
                y = (containerHeightPx * 0.50f - collapsedSizePx * 0.5f).coerceAtLeast(marginPx),
            )
        )
    }

    var unliftedWheelTopLeft by remember {
        mutableStateOf(
            Offset(
                x = RadialMouseLayoutHelper.clampWheelX(
                    x = containerWidthPx * 0.55f,
                    wheelSizePx = wheelSizePx,
                    containerWidthPx = containerWidthPx,
                    rightSidebarWidthPx = rightSidebarWidthPx,
                    marginPx = marginPx,
                    leftBarWidthPx = leftBarWidthPx,
                ),
                y = RadialMouseLayoutHelper.clampUnliftedWheelY(
                    y = containerHeightPx * 0.40f,
                    wheelSizePx = wheelSizePx,
                    containerHeightPx = containerHeightPx,
                    marginPx = marginPx,
                    maxLiftPx = maxLiftPx,
                ),
            )
        )
    }

    fun syncLiftForWheel(topY: Float, isExpanded: Boolean) {
        val target = RadialMouseLayoutHelper.computeCanvasLiftY(
            unliftedWheelTopY = topY,
            wheelSizePx = wheelSizePx,
            containerHeightPx = latestContainerH,
            bottomMarginPx = marginPx,
            maxLiftPx = latestMaxLiftPx,
            expanded = isExpanded,
        )
        latestOnTargetLiftChange(target)
    }

    DisposableEffect(Unit) {
        onDispose {
            releaseAllButtons()
            onPointerDragActiveChange(false)
            onLeftBarTriggersVisibleChange(false)
            latestOnTargetLiftChange(0f)
        }
    }

    LaunchedEffect(expanded) {
        if (!expanded) {
            releaseAllButtons()
            latestOnTargetLiftChange(0f)
        } else {
            syncLiftForWheel(unliftedWheelTopLeft.y, isExpanded = true)
        }
    }

    LaunchedEffect(containerWidthPx, containerHeightPx, leftBarWidthPx, rightSidebarWidthPx, expanded) {
        collapsedPos = RadialMouseLayoutHelper.clampCollapsedPos(
            pos = collapsedPos,
            collapsedSizePx = collapsedSizePx,
            containerWidthPx = containerWidthPx,
            containerHeightPx = containerHeightPx,
            rightSidebarWidthPx = rightSidebarWidthPx,
            marginPx = marginPx,
            leftBarWidthPx = leftBarWidthPx,
        )
        val reclamped = Offset(
            x = RadialMouseLayoutHelper.clampWheelX(
                x = unliftedWheelTopLeft.x,
                wheelSizePx = wheelSizePx,
                containerWidthPx = containerWidthPx,
                rightSidebarWidthPx = rightSidebarWidthPx,
                marginPx = marginPx,
                leftBarWidthPx = leftBarWidthPx,
            ),
            y = RadialMouseLayoutHelper.clampUnliftedWheelY(
                y = unliftedWheelTopLeft.y,
                wheelSizePx = wheelSizePx,
                containerHeightPx = containerHeightPx,
                marginPx = marginPx,
                maxLiftPx = maxLiftPx,
            ),
        )
        unliftedWheelTopLeft = reclamped
        syncLiftForWheel(reclamped.y, isExpanded = expanded)
    }

    val leftTriggersVisible = expanded &&
        showLeftMouseButtons &&
        (isCenterDragging || leftBarLeftHeld || leftBarRightHeld)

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

    val visualWheelTopLeft = RadialMouseLayoutHelper.computeVisualWheelTopLeft(
        unliftedWheelTopLeft = unliftedWheelTopLeft,
        effectiveLiftY = effectiveCanvasLiftY,
        wheelSizePx = wheelSizePx,
        containerWidthPx = containerWidthPx,
        containerHeightPx = containerHeightPx,
        rightSidebarWidthPx = rightSidebarWidthPx,
        marginPx = marginPx,
        leftBarWidthPx = leftBarWidthPx,
    )

    val triggerColumnWidthDp = with(density) { leftBarWidthPx.coerceAtLeast(52.dp.toPx()).toDp() }
    val topTriggerPaddingDp = if (showLeftTelemetry) 122.dp else 44.dp

    Box(modifier = modifier.fillMaxSize()) {
        // Dynamic 无界趣连 Left Black-Bar Dual-Thumb `右键` (top) & `左键` (bottom) triggers:
        // Appear ONLY while actively dragging `✛` (or holding a trigger) so the left black bar stays
        // completely free for the 3-zone edge drawers at idle.
        AnimatedVisibility(
            visible = leftTriggersVisible,
            enter = fadeIn(animationSpec = tween(durationMillis = 120)),
            exit = fadeOut(animationSpec = tween(durationMillis = 140)),
            modifier = Modifier
                .align(Alignment.CenterStart)
                .fillMaxHeight()
                .width(triggerColumnWidthDp),
        ) {
            Column(
                modifier = Modifier
                    .fillMaxSize()
                    .padding(top = topTriggerPaddingDp, bottom = 44.dp),
                horizontalAlignment = Alignment.CenterHorizontally,
                verticalArrangement = Arrangement.SpaceBetween,
            ) {
                LeftBarMouseTrigger(
                    label = "右键",
                    isRightButton = true,
                    pressed = leftBarRightHeld,
                    onPressedChange = { down ->
                        lastInteractMs = System.currentTimeMillis()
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
                        lastInteractMs = System.currentTimeMillis()
                        leftBarLeftHeld = down
                        if (down) haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                        setSourceButton("leftbar_left", if (down) FfiMouseButton.LEFT else null)
                    },
                )
            }
        }

        if (!expanded) {
            // Collapsed floating circular mouse icon — raw kernel screen coords (zero jitter!)
            Box(
                modifier = Modifier
                    .offset { IntOffset(collapsedPos.x.roundToInt(), collapsedPos.y.roundToInt()) }
                    .size(collapsedSizeDp)
                    .alpha(idleAlpha)
                    .clip(CircleShape)
                    .background(Color(0xBD545C68))
                    .border(1.dp, Color.White.copy(alpha = 0.28f), CircleShape)
                    .semantics { contentDescription = "VirtualMouseToggle" }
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
                                    collapsedPos = RadialMouseLayoutHelper.clampCollapsedPos(
                                        pos = collapsedPos + delta,
                                        collapsedSizePx = collapsedSizePx,
                                        containerWidthPx = latestContainerW,
                                        containerHeightPx = latestContainerH,
                                        rightSidebarWidthPx = latestRightSidebarW,
                                        marginPx = marginPx,
                                        leftBarWidthPx = latestLeftBarW,
                                    )
                                }
                                true
                            }

                            MotionEvent.ACTION_POINTER_UP -> {
                                val pid = event.getPointerId(event.actionIndex)
                                val moved = collapsedDragTracker.totalMovedPx
                                if (collapsedDragTracker.endIfMatches(pid) && moved <= tapSlopPx) {
                                    haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                    val (cx, cy) = latestGetCursorUnlifted()
                                    val initial = RadialMouseLayoutHelper.computeInitialWheelTopLeft(
                                        cursorUnliftedX = cx,
                                        cursorUnliftedY = cy,
                                        leadX = radialLeadX,
                                        leadY = radialLeadY,
                                        wheelSizePx = wheelSizePx,
                                        containerWidthPx = latestContainerW,
                                        containerHeightPx = latestContainerH,
                                        rightSidebarWidthPx = latestRightSidebarW,
                                        marginPx = marginPx,
                                        maxLiftPx = latestMaxLiftPx,
                                        leftBarWidthPx = latestLeftBarW,
                                    )
                                    unliftedWheelTopLeft = initial
                                    syncLiftForWheel(initial.y, isExpanded = true)
                                    latestOnExpandedChange(true)
                                }
                                true
                            }

                            MotionEvent.ACTION_UP -> {
                                val wasActive = collapsedDragTracker.isActive()
                                val moved = collapsedDragTracker.totalMovedPx
                                collapsedDragTracker.reset()
                                if (wasActive && moved <= tapSlopPx) {
                                    haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                    val (cx, cy) = latestGetCursorUnlifted()
                                    val initial = RadialMouseLayoutHelper.computeInitialWheelTopLeft(
                                        cursorUnliftedX = cx,
                                        cursorUnliftedY = cy,
                                        leadX = radialLeadX,
                                        leadY = radialLeadY,
                                        wheelSizePx = wheelSizePx,
                                        containerWidthPx = latestContainerW,
                                        containerHeightPx = latestContainerH,
                                        rightSidebarWidthPx = latestRightSidebarW,
                                        marginPx = marginPx,
                                        maxLiftPx = latestMaxLiftPx,
                                        leftBarWidthPx = latestLeftBarW,
                                    )
                                    unliftedWheelTopLeft = initial
                                    syncLiftForWheel(initial.y, isExpanded = true)
                                    latestOnExpandedChange(true)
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
        } else {
            // 无界趣连 Five-Zone Frosted Radial Mouse Wheel — raw kernel screen coords (zero jitter!)
            Box(
                modifier = Modifier
                    .offset {
                        IntOffset(
                            visualWheelTopLeft.x.roundToInt(),
                            visualWheelTopLeft.y.roundToInt(),
                        )
                    }
                    .size(wheelSizeDp)
                    .alpha(idleAlpha)
                    .semantics { contentDescription = "RadialVirtualMouseWheel" },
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
                                                // Strict 1:1 delta gliding — zero teleport on grab!
                                                val (appliedDx, appliedDy) = latestMoveCursorApplied(delta.x, delta.y)
                                                val nextTopLeft = RadialMouseLayoutHelper.applyWheelDragDelta(
                                                    prevUnliftedWheelTopLeft = unliftedWheelTopLeft,
                                                    appliedCursorDx = appliedDx,
                                                    appliedCursorDy = appliedDy,
                                                    wheelSizePx = wheelSizePx,
                                                    containerWidthPx = latestContainerW,
                                                    containerHeightPx = latestContainerH,
                                                    rightSidebarWidthPx = latestRightSidebarW,
                                                    marginPx = marginPx,
                                                    maxLiftPx = latestMaxLiftPx,
                                                    leftBarWidthPx = latestLeftBarW,
                                                )
                                                unliftedWheelTopLeft = nextTopLeft
                                                syncLiftForWheel(nextTopLeft.y, isExpanded = true)
                                            }

                                            RadialMouseHitTest.isDraggableButtonZone(zone) -> {
                                                // Drag while holding ANY button petal (左键 / 右键 / 中键) past 8dp slop
                                                if (wheelDragTracker.totalMovedPx > buttonDragSlopPx) {
                                                    isPetalDragging = true
                                                    val (appliedDx, appliedDy) = latestMoveCursorApplied(delta.x, delta.y)
                                                    val nextTopLeft = RadialMouseLayoutHelper.applyWheelDragDelta(
                                                        prevUnliftedWheelTopLeft = unliftedWheelTopLeft,
                                                        appliedCursorDx = appliedDx,
                                                        appliedCursorDy = appliedDy,
                                                        wheelSizePx = wheelSizePx,
                                                        containerWidthPx = latestContainerW,
                                                        containerHeightPx = latestContainerH,
                                                        rightSidebarWidthPx = latestRightSidebarW,
                                                        marginPx = marginPx,
                                                        maxLiftPx = latestMaxLiftPx,
                                                        leftBarWidthPx = latestLeftBarW,
                                                    )
                                                    unliftedWheelTopLeft = nextTopLeft
                                                    syncLiftForWheel(nextTopLeft.y, isExpanded = true)
                                                }
                                            }

                                            zone == RadialMouseZone.SCROLL_TOP -> {
                                                val ts = latestTouchSettings
                                                val (wheelDy, rem) = RightBarScrollHelper.accumulateWheelDelta(
                                                    prevAccumPx = wheelGestureState.scrollAccum,
                                                    dyPx = delta.y,
                                                    stepPx = scrollStepPx,
                                                    naturalScroll = ts.naturalScroll,
                                                    scrollSpeed = ts.scrollSpeed,
                                                    notchDelta = 90,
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
                                            val notch: Short = if (wheelGestureState.downLocalY < wheelRadiusPx * 0.45f) {
                                                120
                                            } else {
                                                -120
                                            }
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
                                            val notch: Short = if (wheelGestureState.downLocalY < wheelRadiusPx * 0.45f) {
                                                120
                                            } else {
                                                -120
                                            }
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

                    val normalPetal = Color(0x9E8D95A2)
                    val pressedPetal = Color(0xE03B82F6) // Exact Wujie sky-blue active press highlight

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

                    // Center ✛ handle
                    drawCircle(
                        color = if (activeRadialZone == RadialMouseZone.CENTER_MOVE) pressedPetal else Color(0xB87E8694),
                        radius = wheelCenterRadiusPx * 0.92f,
                        center = Offset(wheelRadiusPx, wheelRadiusPx),
                    )
                    drawCircle(
                        color = Color.White.copy(alpha = 0.28f),
                        radius = wheelCenterRadiusPx * 0.92f,
                        center = Offset(wheelRadiusPx, wheelRadiusPx),
                        style = Stroke(width = 1.dp.toPx()),
                    )
                }

                // Crisp Chinese petal labels (non-interactive overlay on Canvas)
                Text(
                    text = "滚动",
                    color = Color.White,
                    fontSize = 12.5.sp,
                    fontWeight = FontWeight.Medium,
                    modifier = Modifier.align(Alignment.TopCenter).offset(y = 17.dp),
                )
                Text(
                    text = "中键",
                    color = Color.White,
                    fontSize = 12.5.sp,
                    fontWeight = FontWeight.Medium,
                    modifier = Modifier.align(Alignment.BottomCenter).offset(y = (-17).dp),
                )
                Text(
                    text = "左\n键",
                    color = Color.White,
                    fontSize = 12.sp,
                    lineHeight = 14.sp,
                    fontWeight = FontWeight.Medium,
                    modifier = Modifier.align(Alignment.CenterStart).offset(x = 19.dp),
                )
                Text(
                    text = "右\n键",
                    color = Color.White,
                    fontSize = 12.sp,
                    lineHeight = 14.sp,
                    fontWeight = FontWeight.Medium,
                    modifier = Modifier.align(Alignment.CenterEnd).offset(x = (-19).dp),
                )
                Icon(
                    imageVector = Icons.Default.OpenWith,
                    contentDescription = "拖动鼠标",
                    tint = Color.White,
                    modifier = Modifier.align(Alignment.Center).size(25.dp),
                )

                // Top-right mini `×` collapse button
                Box(
                    modifier = Modifier
                        .align(Alignment.TopEnd)
                        .offset(x = (-6).dp, y = 4.dp)
                        .size(closeBtnSizeDp)
                        .clip(CircleShape)
                        .background(Color(0xD8767E8C))
                        .border(1.dp, Color.White.copy(alpha = 0.35f), CircleShape)
                        .clickable {
                            releaseAllButtons()
                            latestOnTargetLiftChange(0f)
                            latestOnExpandedChange(false)
                        },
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
            .width(48.dp)
            .clip(RoundedCornerShape(12.dp))
            .background(if (pressed) Color(0xCC2563EB) else Color(0x551E293B))
            .border(
                0.75.dp,
                if (pressed) Color(0xFF93C5FD) else Color.White.copy(alpha = 0.14f),
                RoundedCornerShape(12.dp),
            )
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
