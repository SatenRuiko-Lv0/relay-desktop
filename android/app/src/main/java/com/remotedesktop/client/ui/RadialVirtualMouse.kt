package com.remotedesktop.client.ui

import android.os.SystemClock
import android.view.MotionEvent
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.ExitTransition
import androidx.compose.animation.core.Animatable
import androidx.compose.animation.core.FastOutSlowInEasing
import androidx.compose.animation.core.VectorConverter
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.scaleIn
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material3.Icon
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.compose.ui.Alignment
import androidx.compose.ui.ExperimentalComposeUiApi
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.shadow
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.pointer.pointerInteropFilter
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.onClick
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.dp
import com.remotedesktop.client.input.TouchSettings
import com.remotedesktop.client.input.WheelScrollIntegrator
import com.remotedesktop.client.ui.icons.GlassIcons
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.launch
import uniffi.core_client_ffi.FfiMouseButton
import kotlin.math.roundToInt

private val CollapsedOrbFillBrush = Brush.verticalGradient(listOf(Color(0xD61F2A3D), Color(0xCC101725)))
private val CollapsedOrbRimBrush = Brush.linearGradient(
    listOf(
        Color.White.copy(alpha = 0.58f),
        Color.White.copy(alpha = 0.16f),
        Color(0xFF93C5FD).copy(alpha = 0.38f),
    ),
)
private val LeftBarScrimColor = Color(0x99060910)

private data class WheelSafeBoxPx(
    val minX: Float,
    val minY: Float,
    val maxX: Float,
    val maxY: Float,
)

/**
 * Wujie-grade (`无界趣连`) 5-Zone Radial Virtual Mouse Overlay coordinator with concentric in-place
 * expand, stateful dead-zone camera hysteresis, single-axis edge-push reachability gain, built-in
 * zero-lag cursor arrow, and full-height left-bar thumb pads.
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
    cursorUnshiftedScreenPos: Pair<Float, Float> = Pair(0f, 0f),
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
    hideCollapsedOrb: Boolean = false,
    cursorUnshiftedScreenPosProvider: (() -> Pair<Float, Float>)? = null,
    onExpandAtArrowTipScreenPos: ((Offset) -> Unit)? = null,
    getCursorNormalizedPos: () -> Pair<Float, Float> = { 0.5f to 0.5f },
    getDesktopUnshiftedBounds: (() -> Pair<Offset, Offset>)? = null,
    onPanZoomedViewport: ((dxPx: Float, dyPx: Float) -> Boolean)? = null,
    onInteractingChange: (Boolean) -> Unit = {},
) {
    val density = LocalDensity.current
    val haptic = LocalHapticFeedback.current
    val hostView = LocalView.current

    // Wujie-calibrated dimensions: 42dp orb, 136dp wheel (0dp edge-shift pad), 18dp touch-guard halo
    val collapsedSizeDp = 42.dp
    val collapsedSizePx = with(density) { collapsedSizeDp.toPx() }
    val wheelSizeDp = 136.dp
    val wheelSizePx = with(density) { wheelSizeDp.toPx() }
    val wheelRadiusPx = wheelSizePx * 0.5f
    val touchHaloDp = 18.dp
    val touchHaloPx = with(density) { touchHaloDp.toPx() }
    val wheelCenterRadiusPx = with(density) { 28.dp.toPx() }

    val marginPx = with(density) { 6.dp.toPx() }
    val tapSlopPx = with(density) { 8.dp.toPx() }
    val buttonDragSlopPx = with(density) { 14.dp.toPx() }
    val scrollStepPx = WheelScrollIntegrator.stepPxForDensity(density.density)
    val safeStartPx = with(density) { safeInsets.start.toPx() }
    val safeEndPx = with(density) { safeInsets.end.toPx() }
    val safeTopPx = with(density) { safeInsets.top.toPx() }
    val safeBottomPx = with(density) { safeInsets.bottom.toPx() }
    val topInsetExtraPx = with(density) { 4.dp.toPx() }

    // leadX = 0f, leadY = 0f -> wheelTopLeft = cursorScreenPos, wheelCenter = cursor + (68dp, 68dp)
    val radialLeadX = 0f
    val radialLeadY = 0f

    val latestContainerW by rememberUpdatedState(containerWidthPx)
    val latestContainerH by rememberUpdatedState(containerHeightPx)
    val latestLeftBarW by rememberUpdatedState(leftBarWidthPx)
    val latestRightSidebarW by rememberUpdatedState(rightSidebarWidthPx)
    val latestSafeStartPx by rememberUpdatedState(safeStartPx)
    val latestSafeEndPx by rememberUpdatedState(safeEndPx)
    val latestSafeTopPx by rememberUpdatedState(safeTopPx)
    val latestSafeBottomPx by rememberUpdatedState(safeBottomPx)
    val latestCursorPosArg by rememberUpdatedState(cursorUnshiftedScreenPos)
    val latestCursorPosProvider by rememberUpdatedState(cursorUnshiftedScreenPosProvider)
    val latestTouchSettings by rememberUpdatedState(touchSettings)
    val latestGetCursorUnlifted by rememberUpdatedState(getCursorUnliftedScreenPos)
    val latestGetCursorNormalized by rememberUpdatedState(getCursorNormalizedPos)
    val latestGetDesktopBounds by rememberUpdatedState(getDesktopUnshiftedBounds)
    val latestOnPanZoomedViewport by rememberUpdatedState(onPanZoomedViewport)
    val latestMoveCursorApplied by rememberUpdatedState(onMoveCursorByScreenDeltaApplied)
    val latestSendButton by rememberUpdatedState(onSendMouseButton)
    val latestSendWheel by rememberUpdatedState(onSendMouseWheel)
    val latestOnExpandedChange by rememberUpdatedState(onExpandedChange)
    val latestOnExpandAtArrowTip by rememberUpdatedState(onExpandAtArrowTipScreenPos)
    val latestOnAnyButtonPressed by rememberUpdatedState(onAnyButtonPressedChange)
    val latestOnEdgeShiftChange by rememberUpdatedState(onCanvasEdgeShiftChange)
    val latestOnCollapsedNormChanged by rememberUpdatedState(onCollapsedPosNormChanged)
    val latestOnInteractingChange by rememberUpdatedState(onInteractingChange)

    val lastInteractMsRef = remember { longArrayOf(SystemClock.elapsedRealtime()) }
    var dimmed by remember { mutableStateOf(false) }

    var activeRadialZone by remember { mutableStateOf(RadialMouseZone.OUTSIDE) }
    var isCollapsedDragging by remember { mutableStateOf(false) }
    var isCenterDragging by remember { mutableStateOf(false) }
    var isPetalDragging by remember { mutableStateOf(false) }
    var leftBarLeftHeld by remember { mutableStateOf(false) }
    var leftBarRightHeld by remember { mutableStateOf(false) }

    val buttonRefCounter = remember { RadialMouseButtonRefCounter() }
    val collapsedDragTracker = remember { RadialMouseRawDragTracker() }
    val wheelDragTracker = remember { RadialMouseRawDragTracker() }
    val wheelGestureState = remember { WheelGestureStateHolder() }

    fun setSourceButton(source: String, button: FfiMouseButton?) {
        val anyHeld = buttonRefCounter.setSource(source, button) { btn, pressed ->
            latestSendButton(btn, pressed)
        }
        latestOnAnyButtonPressed(anyHeld)
        latestOnInteractingChange(
            isCollapsedDragging ||
                activeRadialZone != RadialMouseZone.OUTSIDE ||
                leftBarLeftHeld ||
                leftBarRightHeld ||
                anyHeld,
        )
    }

    fun endWheelGesture() {
        wheelDragTracker.reset()
        wheelGestureState.zone = RadialMouseZone.OUTSIDE
        wheelGestureState.scrollAccum = 0f
        wheelGestureState.didScrollDrag = false
        wheelGestureState.activeButtonDragSlopPx = buttonDragSlopPx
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
        isCollapsedDragging = false
        wheelDragTracker.reset()
        wheelGestureState.zone = RadialMouseZone.OUTSIDE
        wheelGestureState.scrollAccum = 0f
        wheelGestureState.didScrollDrag = false
        wheelGestureState.guardPointerId = MotionEvent.INVALID_POINTER_ID
        wheelGestureState.absorbedPointerIds.clear()
        wheelGestureState.activeButtonDragSlopPx = buttonDragSlopPx
        activeRadialZone = RadialMouseZone.OUTSIDE
        isCenterDragging = false
        isPetalDragging = false
        leftBarLeftHeld = false
        leftBarRightHeld = false
        latestOnAnyButtonPressed(false)
        latestOnInteractingChange(false)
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
                        safeTopPx = safeTopPx,
                        safeBottomPx = safeBottomPx,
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
                        safeTopPx = safeTopPx,
                        safeBottomPx = safeBottomPx,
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
                    safeTopPx = safeTopPx,
                    safeBottomPx = safeBottomPx,
                )
                savedNormX = nx
                savedNormY = ny
                initPos
            } else {
                Offset.Zero
            }
        )
    }

    // Mode A safe box: wheel may transiently overlap right sidebar so ~100% of desktop stays visible
    fun currentSafeBox(): WheelSafeBoxPx {
        val minX = latestSafeStartPx + marginPx
        val maxX = (latestContainerW - latestSafeEndPx - marginPx).coerceAtLeast(minX)
        // When safeTop == 0 and fitTop == 0, minY = 0 enforces shiftY <= 0 (zero spurious top black gap)
        val minY = if (latestSafeTopPx > 0f) latestSafeTopPx + topInsetExtraPx else 0f
        val maxY = (latestContainerH - latestSafeBottomPx - marginPx).coerceAtLeast(minY)
        return WheelSafeBoxPx(minX = minX, minY = minY, maxX = maxX, maxY = maxY)
    }

    fun currentDesktopUnshiftedBounds(): Pair<Offset, Offset> {
        return latestGetDesktopBounds?.invoke()
            ?: (Offset.Zero to Offset(latestContainerW.coerceAtLeast(1f), latestContainerH.coerceAtLeast(1f)))
    }

    // Single source of truth for desktop edge-shift: synchronous drag snaps & 260ms collapse glide
    val edgeShiftAnim = remember { Animatable(Offset.Zero, Offset.VectorConverter) }
    val animScope = rememberCoroutineScope()
    val lastReportedShift = remember {
        object {
            var value: Offset = Offset.Zero
        }
    }

    fun currentCursorUnshiftedPos(): Pair<Float, Float> =
        latestCursorPosProvider?.invoke() ?: latestCursorPosArg

    fun applyEdgeShiftAtomic(shift: Offset) {
        if (shift != lastReportedShift.value) {
            lastReportedShift.value = shift
            latestOnEdgeShiftChange(shift)
        }
    }

    fun snapEdgeShiftAtomic(shift: Offset) {
        if (edgeShiftAnim.value != shift) {
            animScope.launch(start = CoroutineStart.UNDISPATCHED) {
                edgeShiftAnim.snapTo(shift)
            }
        }
        applyEdgeShiftAtomic(shift)
    }

    fun requestConcentricExpand() {
        haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
        lastInteractMsRef[0] = SystemClock.elapsedRealtime()
        val box = currentSafeBox()
        val orbCenter = Offset(
            x = collapsedPos.x + collapsedSizePx * 0.5f,
            y = collapsedPos.y + collapsedSizePx * 0.5f,
        )
        val wheelCenter = RadialMouseLayoutHelper.computeConcentricExpandWheelCenter(
            orbCenter = orbCenter,
            wheelRadiusPx = wheelRadiusPx,
            minX = box.minX,
            minY = box.minY,
            maxX = box.maxX,
            maxY = box.maxY,
        )
        val arrowTip = RadialMouseLayoutHelper.computeExpandArrowTip(
            wheelCenter = wheelCenter,
            wheelRadiusPx = wheelRadiusPx,
            leadX = radialLeadX,
            leadY = radialLeadY,
        )
        // Clear any residual shift before mapping arrowTip so screenToNormalized uses unshifted space
        snapEdgeShiftAtomic(Offset.Zero)
        latestOnExpandAtArrowTip?.invoke(arrowTip)
        latestOnExpandedChange(true)
    }

    fun handleWheelDragMove(rawDelta: Offset) {
        val box = currentSafeBox()
        val (curUx, curUy) = latestGetCursorUnlifted()
        val curShift = edgeShiftAnim.value
        val curWheelTopLeft = RadialMouseLayoutHelper.computeRigidWheelTopLeft(
            cursorUnshiftedX = curUx,
            cursorUnshiftedY = curUy,
            edgeShift = curShift,
            leadX = radialLeadX,
            leadY = radialLeadY,
        )
        val (normX, normY) = latestGetCursorNormalized()
        val gainedDelta = RadialMouseLayoutHelper.computeEdgePushGain(
            delta = rawDelta,
            wheelLeft = curWheelTopLeft.x,
            wheelTop = curWheelTopLeft.y,
            wheelSizePx = wheelSizePx,
            minX = box.minX,
            minY = box.minY,
            maxX = box.maxX,
            maxY = box.maxY,
            cursorNormX = normX,
            cursorNormY = normY,
        )
        latestMoveCursorApplied(gainedDelta.x, gainedDelta.y)

        var (nextUx, nextUy) = latestGetCursorUnlifted()

        // When zoomed in (scale > 1.05x), feed edge overflow into viewport panBy first before edge-shift
        val panZoomed = latestOnPanZoomedViewport
        if (panZoomed != null) {
            val sx = curShift.x
            val sy = curShift.y
            val wheelLeft = nextUx + sx + radialLeadX
            val wheelRight = wheelLeft + wheelSizePx
            val leftEdge = minOf(wheelLeft, nextUx + sx)
            val wheelTop = nextUy + sy + radialLeadY
            val wheelBottom = wheelTop + wheelSizePx
            val topEdge = minOf(wheelTop, nextUy + sy)

            val panDx = when {
                wheelRight > box.maxX && sx <= 0.5f -> -(wheelRight - box.maxX)
                leftEdge < box.minX && sx >= -0.5f -> (box.minX - leftEdge)
                else -> 0f
            }
            val panDy = when {
                wheelBottom > box.maxY && sy <= 0.5f -> -(wheelBottom - box.maxY)
                topEdge < box.minY && sy >= -0.5f -> (box.minY - topEdge)
                else -> 0f
            }
            if ((panDx != 0f || panDy != 0f) && panZoomed(panDx, panDy)) {
                val refreshed = latestGetCursorUnlifted()
                nextUx = refreshed.first
                nextUy = refreshed.second
            }
        }

        val (deskTopLeft, deskBottomRight) = currentDesktopUnshiftedBounds()
        val nextShift = RadialMouseLayoutHelper.stepStatefulEdgeShift(
            currentShift = curShift,
            cursorUnshiftedX = nextUx,
            cursorUnshiftedY = nextUy,
            leadX = radialLeadX,
            leadY = radialLeadY,
            wheelSizePx = wheelSizePx,
            fitLeft = deskTopLeft.x,
            fitTop = deskTopLeft.y,
            fitRight = deskBottomRight.x,
            fitBottom = deskBottomRight.y,
            minX = box.minX,
            minY = box.minY,
            maxX = box.maxX,
            maxY = box.maxY,
            expanded = true,
        )
        snapEdgeShiftAtomic(nextShift)
    }

    // Unified lifecycle for idle cursor adjustments when expanded & smooth 260ms glide-back on collapse
    LaunchedEffect(expanded) {
        if (!expanded) {
            releaseAllButtons()
            if (edgeShiftAnim.value != Offset.Zero) {
                edgeShiftAnim.animateTo(
                    targetValue = Offset.Zero,
                    animationSpec = tween(durationMillis = 260, easing = FastOutSlowInEasing),
                ) {
                    applyEdgeShiftAtomic(value)
                }
            } else {
                applyEdgeShiftAtomic(Offset.Zero)
            }
        } else {
            snapshotFlow { currentCursorUnshiftedPos() }
                .distinctUntilChanged()
                .collectLatest { (ux, uy) ->
                    if (!isCenterDragging && !isPetalDragging && latestContainerW > 0f && latestContainerH > 0f) {
                        val box = currentSafeBox()
                        val (deskTopLeft, deskBottomRight) = currentDesktopUnshiftedBounds()
                        val target = RadialMouseLayoutHelper.stepStatefulEdgeShift(
                            currentShift = edgeShiftAnim.value,
                            cursorUnshiftedX = ux,
                            cursorUnshiftedY = uy,
                            leadX = radialLeadX,
                            leadY = radialLeadY,
                            wheelSizePx = wheelSizePx,
                            fitLeft = deskTopLeft.x,
                            fitTop = deskTopLeft.y,
                            fitRight = deskBottomRight.x,
                            fitBottom = deskBottomRight.y,
                            minX = box.minX,
                            minY = box.minY,
                            maxX = box.maxX,
                            maxY = box.maxY,
                            expanded = true,
                        )
                        if (target != edgeShiftAnim.value) {
                            try {
                                edgeShiftAnim.animateTo(
                                    targetValue = target,
                                    animationSpec = tween(durationMillis = 160, easing = FastOutSlowInEasing),
                                ) {
                                    applyEdgeShiftAtomic(value)
                                }
                            } catch (_: CancellationException) {
                                // `snapEdgeShiftAtomic` interrupts `edgeShiftAnim` via MutatorMutex;
                                // keep the snapshotFlow collector alive unless the scope itself cancelled.
                                currentCoroutineContext().ensureActive()
                            }
                        }
                    }
                }
        }
    }

    // Re-clamp stateful edge shift cleanly if container size or insets change while expanded
    LaunchedEffect(expanded, containerWidthPx, containerHeightPx, safeStartPx, safeEndPx, safeTopPx, safeBottomPx) {
        if (expanded && containerWidthPx > 0f && containerHeightPx > 0f) {
            val (ux, uy) = currentCursorUnshiftedPos()
            val box = currentSafeBox()
            val (deskTopLeft, deskBottomRight) = currentDesktopUnshiftedBounds()
            val clamped = RadialMouseLayoutHelper.stepStatefulEdgeShift(
                currentShift = edgeShiftAnim.value,
                cursorUnshiftedX = ux,
                cursorUnshiftedY = uy,
                leadX = radialLeadX,
                leadY = radialLeadY,
                wheelSizePx = wheelSizePx,
                fitLeft = deskTopLeft.x,
                fitTop = deskTopLeft.y,
                fitRight = deskBottomRight.x,
                fitBottom = deskBottomRight.y,
                minX = box.minX,
                minY = box.minY,
                maxX = box.maxX,
                maxY = box.maxY,
                expanded = true,
            )
            if (clamped != edgeShiftAnim.value) {
                snapEdgeShiftAtomic(clamped)
            }
        }
    }

    val lifecycleOwner = LocalLifecycleOwner.current
    DisposableEffect(lifecycleOwner) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE || event == Lifecycle.Event.ON_STOP) {
                releaseAllButtons()
            }
        }
        lifecycleOwner.lifecycle.addObserver(observer)
        onDispose {
            lifecycleOwner.lifecycle.removeObserver(observer)
            releaseAllButtons()
            onPointerDragActiveChange(false)
            onLeftBarTriggersVisibleChange(false)
            latestOnInteractingChange(false)
            lastReportedShift.value = Offset.Zero
            latestOnEdgeShiftChange(Offset.Zero)
        }
    }

    LaunchedEffect(
        containerWidthPx,
        containerHeightPx,
        leftBarWidthPx,
        rightSidebarWidthPx,
        safeTopPx,
        safeBottomPx,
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
                        safeTopPx = safeTopPx,
                        safeBottomPx = safeBottomPx,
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
                        safeTopPx = safeTopPx,
                        safeBottomPx = safeBottomPx,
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
                    safeTopPx = safeTopPx,
                    safeBottomPx = safeBottomPx,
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
                    safeTopPx = safeTopPx,
                    safeBottomPx = safeBottomPx,
                )
            }
        }
    }

    var leftBarLingerActive by remember { mutableStateOf(false) }
    LaunchedEffect(expanded, showLeftMouseButtons, hasActiveLeftDrawer, isCenterDragging, leftBarLeftHeld, leftBarRightHeld) {
        if (!expanded || !showLeftMouseButtons || hasActiveLeftDrawer) {
            leftBarLingerActive = false
        } else if (isCenterDragging || leftBarLeftHeld || leftBarRightHeld) {
            leftBarLingerActive = true
        } else if (leftBarLingerActive) {
            delay(450L)
            leftBarLingerActive = false
        }
    }

    val leftTriggersVisible = expanded &&
        showLeftMouseButtons &&
        !hasActiveLeftDrawer &&
        (isCenterDragging || leftBarLeftHeld || leftBarRightHeld || leftBarLingerActive)
    val triggerContentWidthDp = with(density) { leftBarWidthPx.coerceAtLeast(58.dp.toPx()).toDp() }

    LaunchedEffect(leftTriggersVisible) {
        onLeftBarTriggersVisibleChange(leftTriggersVisible)
    }

    val pointerDragActive = expanded && (isPetalDragging || (isCenterDragging && leftBarLeftHeld))
    LaunchedEffect(pointerDragActive) {
        onPointerDragActiveChange(pointerDragActive)
    }

    val isInteracting = isCollapsedDragging ||
        activeRadialZone != RadialMouseZone.OUTSIDE ||
        leftBarLeftHeld ||
        leftBarRightHeld

    LaunchedEffect(isInteracting) {
        latestOnInteractingChange(isInteracting)
    }

    // Poll/wait without restarting on every 120Hz lastInteractMs tick during drag!
    LaunchedEffect(expanded, isInteracting) {
        if (isInteracting) {
            dimmed = false
        } else {
            dimmed = false
            while (true) {
                val elapsed = SystemClock.elapsedRealtime() - lastInteractMsRef[0]
                val remaining = 2_800L - elapsed
                if (remaining <= 0L) {
                    dimmed = true
                    break
                }
                delay(remaining)
            }
        }
    }

    val idleAlphaState = animateFloatAsState(
        targetValue = when {
            isInteracting -> 0.98f
            expanded -> if (dimmed) 0.76f else 0.94f
            else -> if (dimmed) 0.56f else 0.92f
        },
        label = "virtual_mouse_alpha",
    )

    val anyButtonPressed = leftBarLeftHeld ||
        leftBarRightHeld ||
        RadialMouseHitTest.isDraggableButtonZone(activeRadialZone)

    Box(modifier = modifier.fillMaxSize()) {
        // Full-height left-bar thumb pads (`右键` top half + `左键` bottom half) absorbing all left-bar touches
        AnimatedVisibility(
            visible = leftTriggersVisible,
            enter = fadeIn(animationSpec = tween(durationMillis = 110)),
            exit = fadeOut(animationSpec = tween(durationMillis = 130)),
            modifier = Modifier
                .align(Alignment.CenterStart)
                .fillMaxHeight()
                .width(triggerContentWidthDp + safeInsets.start),
        ) {
            Box(modifier = Modifier.fillMaxSize()) {
                // Sibling scrim absorbs touches in padding/gaps without interfering with child multi-touch
                Box(
                    modifier = Modifier
                        .fillMaxSize()
                        .background(LeftBarScrimColor)
                        .pointerInteropFilter { true },
                )
                Column(
                    modifier = Modifier
                        .fillMaxSize()
                        .padding(
                            start = safeInsets.start + 4.dp,
                            end = 4.dp,
                            top = safeInsets.top + 8.dp,
                            bottom = safeInsets.bottom + 8.dp,
                        ),
                    horizontalAlignment = Alignment.CenterHorizontally,
                    verticalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    LeftBarMouseTrigger(
                        label = "右键",
                        isRightButton = true,
                        pressed = leftBarRightHeld,
                        onPressedChange = { down ->
                            lastInteractMsRef[0] = SystemClock.elapsedRealtime()
                            leftBarRightHeld = down
                            if (down) haptic.performHapticFeedback(HapticFeedbackType.LongPress)
                            setSourceButton("leftbar_right", if (down) FfiMouseButton.RIGHT else null)
                        },
                        modifier = Modifier
                            .fillMaxWidth()
                            .weight(1f),
                    )
                    LeftBarMouseTrigger(
                        label = "左键",
                        isRightButton = false,
                        pressed = leftBarLeftHeld,
                        onPressedChange = { down ->
                            lastInteractMsRef[0] = SystemClock.elapsedRealtime()
                            leftBarLeftHeld = down
                            if (down) haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                            setSourceButton("leftbar_left", if (down) FfiMouseButton.LEFT else null)
                        },
                        modifier = Modifier
                            .fillMaxWidth()
                            .weight(1f),
                    )
                }
            }
        }

        // Sleek 42dp Liquid Glass collapsed mouse orb parked cleanly inside right thumb zone
        AnimatedVisibility(
            visible = !expanded && hasInitializedPos && !hideCollapsedOrb,
            enter = scaleIn(initialScale = 0.82f, animationSpec = tween(130)) + fadeIn(tween(110)),
            exit = ExitTransition.None,
            modifier = Modifier.offset { IntOffset(collapsedPos.x.roundToInt(), collapsedPos.y.roundToInt()) },
        ) {
            Box(
                modifier = Modifier
                    .size(collapsedSizeDp)
                    .graphicsLayer {
                        alpha = idleAlphaState.value
                        clip = false
                    }
                    .clip(CircleShape)
                    .background(CollapsedOrbFillBrush)
                    .border(1.1.dp, CollapsedOrbRimBrush, CircleShape)
                    .border(0.6.dp, Color(0x40000000), CircleShape)
                    .semantics {
                        contentDescription = "VirtualMouseToggle"
                        onClick {
                            requestConcentricExpand()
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
                                    isCollapsedDragging = true
                                    lastInteractMsRef[0] = SystemClock.elapsedRealtime()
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
                                    isCollapsedDragging = false
                                    return@pointerInteropFilter false
                                }
                                val raw = extractRawScreenPos(event, idx)
                                val delta = collapsedDragTracker.move(pid, raw.x, raw.y)
                                    ?: return@pointerInteropFilter true
                                if (delta != Offset.Zero && collapsedDragTracker.totalMovedPx > tapSlopPx) {
                                    lastInteractMsRef[0] = SystemClock.elapsedRealtime()
                                    val nextPos = RadialMouseLayoutHelper.clampCollapsedPos(
                                        pos = collapsedPos + delta,
                                        collapsedSizePx = collapsedSizePx,
                                        containerWidthPx = latestContainerW,
                                        containerHeightPx = latestContainerH,
                                        rightSidebarWidthPx = latestRightSidebarW,
                                        marginPx = marginPx,
                                        leftBarWidthPx = latestLeftBarW,
                                        safeTopPx = latestSafeTopPx,
                                        safeBottomPx = latestSafeBottomPx,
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
                                        safeTopPx = latestSafeTopPx,
                                        safeBottomPx = latestSafeBottomPx,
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
                                    isCollapsedDragging = false
                                    if (moved <= tapSlopPx) {
                                        requestConcentricExpand()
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
                                isCollapsedDragging = false
                                if (wasActive) {
                                    if (moved <= tapSlopPx) {
                                        requestConcentricExpand()
                                    } else {
                                        latestOnCollapsedNormChanged(savedNormX, savedNormY)
                                    }
                                }
                                wasActive
                            }

                            MotionEvent.ACTION_CANCEL -> {
                                val wasActive = collapsedDragTracker.isActive()
                                collapsedDragTracker.reset()
                                isCollapsedDragging = false
                                wasActive
                            }

                            else -> collapsedDragTracker.isActive()
                        }
                    },
                contentAlignment = Alignment.Center,
            ) {
                Icon(
                    imageVector = GlassIcons.Mouse,
                    contentDescription = "虚拟鼠标",
                    tint = Color.White,
                    modifier = Modifier.size(19.dp),
                )
            }
        }

        // Expanded radial wheel + built-in 0-lag cursor arrow: immediate 0ms hide on collapse (zero ghost!)
        // Pure fadeIn avoids scaleIn coordinate skew during early rapid taps.
        AnimatedVisibility(
            visible = expanded,
            enter = fadeIn(tween(90)),
            exit = ExitTransition.None,
            modifier = Modifier.offset {
                val (ux, uy) = currentCursorUnshiftedPos()
                val visualWheelTopLeft = RadialMouseLayoutHelper.computeRigidWheelTopLeft(
                    cursorUnshiftedX = ux,
                    cursorUnshiftedY = uy,
                    edgeShift = edgeShiftAnim.value,
                    leadX = radialLeadX,
                    leadY = radialLeadY,
                )
                IntOffset(
                    (visualWheelTopLeft.x - touchHaloPx).roundToInt(),
                    (visualWheelTopLeft.y - touchHaloPx).roundToInt(),
                )
            },
        ) {
            RadialMouseWheelPanel(
                wheelSizeDp = wheelSizeDp,
                touchHaloDp = touchHaloDp,
                wheelRadiusPx = wheelRadiusPx,
                touchHaloPx = touchHaloPx,
                wheelCenterRadiusPx = wheelCenterRadiusPx,
                buttonDragSlopPx = buttonDragSlopPx,
                scrollStepPx = scrollStepPx,
                idleAlphaProvider = { idleAlphaState.value },
                activeRadialZone = activeRadialZone,
                leftBarLeftHeld = leftBarLeftHeld,
                leftBarRightHeld = leftBarRightHeld,
                anyButtonPressed = anyButtonPressed,
                hostView = hostView,
                haptic = haptic,
                wheelDragTracker = wheelDragTracker,
                wheelGestureState = wheelGestureState,
                latestTouchSettingsProvider = { latestTouchSettings },
                onUpdateInteractMs = { lastInteractMsRef[0] = it },
                onActiveZoneChange = { activeRadialZone = it },
                onCenterDraggingChange = { isCenterDragging = it },
                onPetalDraggingChange = { isPetalDragging = it },
                onSetSourceButton = ::setSourceButton,
                onEndWheelGesture = ::endWheelGesture,
                onReleaseAllButtons = ::releaseAllButtons,
                onApplyDragMove = ::handleWheelDragMove,
                onSendWheel = { dx, dy -> latestSendWheel(dx, dy) },
                onCloseWheel = { latestOnExpandedChange(false) },
            )
        }
    }
}
