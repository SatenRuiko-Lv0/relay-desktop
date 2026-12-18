package com.remotedesktop.client.ui

import android.os.SystemClock
import android.view.MotionEvent
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.Animatable
import androidx.compose.animation.core.FastOutSlowInEasing
import androidx.compose.animation.core.VectorConverter
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.scaleIn
import androidx.compose.animation.scaleOut
import androidx.compose.foundation.background
import androidx.compose.foundation.border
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
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Mouse
import androidx.compose.material3.Icon
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Alignment
import androidx.compose.ui.ExperimentalComposeUiApi
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.shadow
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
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
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.launch
import uniffi.core_client_ffi.FfiMouseButton
import kotlin.math.roundToInt

private val CollapsedOrbFillBrush = Brush.verticalGradient(listOf(Color(0xCC243147), Color(0xBF131B2B)))
private val CollapsedOrbRimBrush = Brush.linearGradient(
    listOf(
        Color.White.copy(alpha = 0.55f),
        Color.White.copy(alpha = 0.14f),
        Color(0xFF93C5FD).copy(alpha = 0.36f),
    ),
)

/**
 * Pure 无界趣连 (`Wujie`) 5-Zone Radial Virtual Mouse Overlay coordinator.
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
) {
    val density = LocalDensity.current
    val haptic = LocalHapticFeedback.current
    val hostView = LocalView.current

    val collapsedSizeDp = 46.dp
    val collapsedSizePx = with(density) { collapsedSizeDp.toPx() }
    val wheelSizeDp = 132.dp
    val wheelSizePx = with(density) { wheelSizeDp.toPx() }
    val wheelPadDp = 26.dp
    val wheelPadPx = with(density) { wheelPadDp.toPx() }
    val wheelContainerSizeDp = wheelSizeDp + wheelPadDp * 2
    val wheelRadiusPx = wheelSizePx * 0.5f
    val wheelCenterRadiusPx = with(density) { 23.dp.toPx() }

    val marginPx = with(density) { 6.dp.toPx() }
    val tapSlopPx = with(density) { 8.dp.toPx() }
    val buttonDragSlopPx = with(density) { 8.dp.toPx() }
    val scrollStepPx = WheelScrollIntegrator.stepPxForDensity(density.density)
    val safeLeftPx = with(density) { 8.dp.toPx() }
    val safeTopPx = with(density) { safeInsets.top.toPx() }
    val safeBottomPx = with(density) { safeInsets.bottom.toPx() }

    val radialLeadX = with(density) { (-6).dp.toPx() }
    val radialLeadY = with(density) { (-6).dp.toPx() }

    val latestContainerW by rememberUpdatedState(containerWidthPx)
    val latestContainerH by rememberUpdatedState(containerHeightPx)
    val latestLeftBarW by rememberUpdatedState(leftBarWidthPx)
    val latestRightSidebarW by rememberUpdatedState(rightSidebarWidthPx)
    val latestExpanded by rememberUpdatedState(expanded)
    val latestCursorPosArg by rememberUpdatedState(cursorUnshiftedScreenPos)
    val latestCursorPosProvider by rememberUpdatedState(cursorUnshiftedScreenPosProvider)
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
        isCollapsedDragging = false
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

    val leftTriggersVisible = expanded &&
        showLeftMouseButtons &&
        !hasActiveLeftDrawer &&
        (isCenterDragging || leftBarLeftHeld || leftBarRightHeld)
    val triggerContentWidthDp = with(density) { leftBarWidthPx.coerceAtLeast(52.dp.toPx()).toDp() }
    val triggerLeftSafePx = safeLeftPx
    val latestTriggerLeftSafePx by rememberUpdatedState(triggerLeftSafePx)
    val latestSafeTopPx by rememberUpdatedState(safeTopPx)
    val latestSafeBottomPx by rememberUpdatedState(safeBottomPx)

    val edgeShiftAnim = remember { Animatable(Offset.Zero, Offset.VectorConverter) }
    val animScope = rememberCoroutineScope()
    val lastReportedShift = remember {
        object {
            var value: Offset = Offset.Zero
        }
    }

    fun currentCursorUnshiftedPos(): Pair<Float, Float> =
        latestCursorPosProvider?.invoke() ?: latestCursorPosArg

    fun computeCurrentTargetEdgeShift(): Offset {
        val (ux, uy) = currentCursorUnshiftedPos()
        return RadialMouseLayoutHelper.computeEdgeShift(
            cursorUnshiftedX = ux,
            cursorUnshiftedY = uy,
            leadX = radialLeadX,
            leadY = radialLeadY,
            wheelSizePx = wheelSizePx,
            containerWidthPx = latestContainerW,
            containerHeightPx = latestContainerH,
            rightSidebarWidthPx = latestRightSidebarW,
            marginPx = marginPx,
            expanded = latestExpanded,
            leftSafePx = latestTriggerLeftSafePx,
            topSafePx = latestSafeTopPx,
            bottomSafePx = latestSafeBottomPx,
            wheelPadPx = wheelPadPx,
        )
    }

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
        animScope.launch(start = CoroutineStart.UNDISPATCHED) {
            edgeShiftAnim.snapTo(shift)
        }
        lastReportedShift.value = shift
        latestOnEdgeShiftChange(shift)
    }

    LaunchedEffect(Unit) {
        snapshotFlow {
            computeCurrentTargetEdgeShift() to (isCenterDragging || isPetalDragging)
        }
            .distinctUntilChanged()
            .collectLatest { (target, draggingNow) ->
                if (draggingNow) {
                    edgeShiftAnim.snapTo(target)
                } else {
                    edgeShiftAnim.animateTo(
                        targetValue = target,
                        animationSpec = tween(durationMillis = 170, easing = FastOutSlowInEasing),
                    )
                }
            }
    }

    LaunchedEffect(Unit) {
        snapshotFlow { edgeShiftAnim.value }
            .distinctUntilChanged()
            .collect { shift ->
                if (shift != lastReportedShift.value) {
                    lastReportedShift.value = shift
                    latestOnEdgeShiftChange(shift)
                }
            }
    }

    DisposableEffect(Unit) {
        onDispose {
            releaseAllButtons()
            onPointerDragActiveChange(false)
            onLeftBarTriggersVisibleChange(false)
            lastReportedShift.value = Offset.Zero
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

    // Poll/wait without restarting on every 120Hz lastInteractMs tick during drag!
    LaunchedEffect(expanded, isInteracting) {
        if (isInteracting) {
            dimmed = false
        } else {
            dimmed = false
            while (true) {
                val elapsed = SystemClock.elapsedRealtime() - lastInteractMs
                val remaining = 2_800L - elapsed
                if (remaining <= 0L) {
                    dimmed = true
                    break
                }
                delay(remaining)
            }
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

    val topTriggerPaddingDp = if (showLeftTelemetry) 122.dp else 20.dp

    Box(modifier = modifier.fillMaxSize()) {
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
            visible = !expanded && hasInitializedPos && !hideCollapsedOrb,
            enter = scaleIn(initialScale = 0.78f, animationSpec = tween(140)) + fadeIn(tween(120)),
            exit = scaleOut(targetScale = 0.78f, animationSpec = tween(100)) + fadeOut(tween(90)),
            modifier = Modifier.offset { IntOffset(collapsedPos.x.roundToInt(), collapsedPos.y.roundToInt()) },
        ) {
            Box(
                modifier = Modifier
                    .size(collapsedSizeDp)
                    .alpha(idleAlpha)
                    .shadow(10.dp, CircleShape)
                    .clip(CircleShape)
                    .background(CollapsedOrbFillBrush)
                    .border(1.1.dp, CollapsedOrbRimBrush, CircleShape)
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
                                    isCollapsedDragging = true
                                    lastInteractMs = SystemClock.elapsedRealtime()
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
                                    lastInteractMs = SystemClock.elapsedRealtime()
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
                                    isCollapsedDragging = false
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
                                isCollapsedDragging = false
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
                                isCollapsedDragging = false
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
                val (ux, uy) = currentCursorUnshiftedPos()
                val activeShift = if (isCenterDragging || isPetalDragging) {
                    computeCurrentTargetEdgeShift()
                } else {
                    edgeShiftAnim.value
                }
                val visualWheelTopLeft = RadialMouseLayoutHelper.computeRigidWheelTopLeft(
                    cursorUnshiftedX = ux,
                    cursorUnshiftedY = uy,
                    edgeShift = activeShift,
                    leadX = radialLeadX,
                    leadY = radialLeadY,
                )
                IntOffset(
                    (visualWheelTopLeft.x - wheelPadPx).roundToInt(),
                    (visualWheelTopLeft.y - wheelPadPx).roundToInt(),
                )
            },
        ) {
            RadialMouseWheelPanel(
                wheelContainerSizeDp = wheelContainerSizeDp,
                wheelSizeDp = wheelSizeDp,
                wheelRadiusPx = wheelRadiusPx,
                wheelCenterRadiusPx = wheelCenterRadiusPx,
                buttonDragSlopPx = buttonDragSlopPx,
                scrollStepPx = scrollStepPx,
                idleAlpha = idleAlpha,
                activeRadialZone = activeRadialZone,
                leftBarLeftHeld = leftBarLeftHeld,
                leftBarRightHeld = leftBarRightHeld,
                hostView = hostView,
                haptic = haptic,
                wheelDragTracker = wheelDragTracker,
                wheelGestureState = wheelGestureState,
                latestTouchSettingsProvider = { latestTouchSettings },
                onUpdateInteractMs = { lastInteractMs = it },
                onActiveZoneChange = { activeRadialZone = it },
                onCenterDraggingChange = { isCenterDragging = it },
                onPetalDraggingChange = { isPetalDragging = it },
                onSetSourceButton = ::setSourceButton,
                onEndWheelGesture = ::endWheelGesture,
                onReleaseAllButtons = ::releaseAllButtons,
                onMoveCursorApplied = { dx, dy -> latestMoveCursorApplied(dx, dy) },
                onSyncEdgeShiftImmediate = {
                    val (nextUx, nextUy) = latestGetCursorUnlifted()
                    syncEdgeShiftImmediate(nextUx, nextUy, isExpanded = true)
                },
                onSendWheel = { dx, dy -> latestSendWheel(dx, dy) },
                onCloseWheel = { latestOnExpandedChange(false) },
            )
        }
    }
}
