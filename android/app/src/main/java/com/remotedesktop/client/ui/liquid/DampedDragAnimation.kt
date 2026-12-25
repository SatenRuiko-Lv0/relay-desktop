// Adapted from Kyant0/AndroidLiquidGlass and KernelSU v3.3.1 (Apache 2.0),
// enhanced with live finger position reporting, horizontal scroll disambiguation, and Q-elastic spring physics.

package com.remotedesktop.client.ui.liquid

import androidx.compose.animation.core.Animatable
import androidx.compose.animation.core.spring
import androidx.compose.foundation.MutatorMutex
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.runtime.Stable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.input.pointer.AwaitPointerEventScope
import androidx.compose.ui.input.pointer.PointerEventPass
import androidx.compose.ui.input.pointer.PointerId
import androidx.compose.ui.input.pointer.PointerInputChange
import androidx.compose.ui.input.pointer.PointerInputScope
import androidx.compose.ui.input.pointer.changedToUpIgnoreConsumed
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.input.pointer.positionChange
import androidx.compose.ui.input.pointer.util.VelocityTracker
import androidx.compose.ui.unit.IntSize
import androidx.compose.ui.util.fastFirstOrNull
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Job
import kotlinx.coroutines.android.awaitFrame
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeoutOrNull
import kotlin.math.abs
import kotlin.math.hypot
import kotlin.time.TimeSource

@Stable
class DampedDragAnimation(
    private val animationScope: CoroutineScope,
    val initialValue: Float,
    valueRange: ClosedRange<Float>,
    val visibilityThreshold: Float,
    val initialScale: Float,
    val pressedScale: Float,
    val canDrag: (Offset) -> Boolean = { true },
    val consumeDrag: Boolean = false,
    val requireHorizontalLock: Boolean = false,
    val onTap: (DampedDragAnimation.(position: Offset) -> Unit)? = null,
    val onDragStarted: DampedDragAnimation.(position: Offset) -> Unit,
    val onDragStopped: DampedDragAnimation.() -> Unit,
    val onDragCancelled: DampedDragAnimation.() -> Unit = onDragStopped,
    val onDrag: DampedDragAnimation.(size: IntSize, position: Offset, dragAmount: Offset) -> Unit,
) {
    private val valueRangeState = mutableStateOf(valueRange)
    var valueRange: ClosedRange<Float>
        get() = valueRangeState.value
        set(value) {
            valueRangeState.value = value
        }

    private val valueAnimationSpec = spring(0.88f, 950f, visibilityThreshold)
    private val velocityAnimationSpec = spring(0.46f, 280f, visibilityThreshold * 10f)
    private val pressProgressAnimationSpec = spring(0.92f, 900f, 0.001f)
    private val scaleXAnimationSpec = spring(0.42f, 340f, 0.001f)
    private val scaleYAnimationSpec = spring(0.46f, 340f, 0.001f)

    private val valueAnimation = Animatable(initialValue, visibilityThreshold)
    private val velocityAnimation = Animatable(0f, 5f)
    private val liveVelocityState = mutableFloatStateOf(0f)
    private var useLiveVelocity by mutableStateOf(false)
    private val pressProgressAnimation = Animatable(0f, 0.001f)
    private val scaleXAnimation = Animatable(initialScale, 0.001f)
    private val scaleYAnimation = Animatable(initialScale, 0.001f)

    private val mutatorMutex = MutatorMutex()
    private var pressToken: Long = 0L
    private var pressJob: Job? = null
    private var releaseJob: Job? = null
    private var valueJob: Job? = null

    private val velocityTracker = VelocityTracker()
    private val startMark = TimeSource.Monotonic.markNow()

    val value: Float get() = valueAnimation.value
    val targetValue: Float get() = valueAnimation.targetValue
    val pressProgress: Float get() = pressProgressAnimation.value
    val scaleX: Float get() = scaleXAnimation.value
    val scaleY: Float get() = scaleYAnimation.value
    val velocity: Float get() = if (useLiveVelocity) liveVelocityState.floatValue else velocityAnimation.value

    val progress: Float
        get() {
            val span = (valueRange.endInclusive - valueRange.start).coerceAtLeast(1e-6f)
            return ((value - valueRange.start) / span).coerceIn(0f, 1f)
        }

    val modifier: Modifier = Modifier.pointerInput(requireHorizontalLock) {
        if (requireHorizontalLock) {
            inspectHorizontalDragOrTap(
                consumeDrag = consumeDrag,
                onPressVisual = { press() },
                onTapUp = { downPos ->
                    val tapHandler = onTap
                    if (tapHandler != null) {
                        tapHandler(downPos)
                    } else {
                        onDragStarted(downPos)
                        onDragStopped()
                    }
                    release()
                },
                onHorizontalDragStart = { downPos ->
                    onDragStarted(downPos)
                    press()
                },
                onHorizontalDrag = { change, dragAmount ->
                    val isInside = canDrag(change.position)
                    val wasInside = canDrag(change.previousPosition)
                    if (isInside && wasInside) {
                        onDrag(size, change.position, dragAmount)
                    }
                },
                onHorizontalDragEnd = {
                    onDragStopped()
                    release()
                },
                onYieldOrCancel = {
                    onDragCancelled()
                    release()
                },
            )
        } else {
            inspectDragGestures(
                consumeDrag = consumeDrag,
                onDragStart = { down ->
                    onDragStarted(down.position)
                    press()
                },
                onDragEnd = {
                    onDragStopped()
                    release()
                },
                onDragCancel = {
                    onDragCancelled()
                    release()
                },
            ) { change, dragAmount ->
                val isInside = canDrag(change.position)
                val wasInside = canDrag(change.previousPosition)
                if (isInside && wasInside) {
                    onDrag(size, change.position, dragAmount)
                }
            }
        }
    }

    private fun pressInternal(): Long {
        val token = ++pressToken
        releaseJob?.cancel()
        pressJob?.cancel()
        velocityTracker.resetTracking()
        liveVelocityState.floatValue = 0f
        useLiveVelocity = false
        pressJob = animationScope.launch {
            launch { pressProgressAnimation.animateTo(1f, pressProgressAnimationSpec) }
            launch { scaleXAnimation.animateTo(pressedScale, scaleXAnimationSpec) }
            launch { scaleYAnimation.animateTo(pressedScale, scaleYAnimationSpec) }
        }
        return token
    }

    private fun releaseIfCurrent(token: Long) {
        if (pressToken == token) {
            release()
        }
    }

    fun press() {
        pressInternal()
    }

    fun release() {
        pressToken++
        releaseJob?.cancel()
        releaseJob = animationScope.launch {
            awaitFrame()
            if (value != targetValue) {
                val threshold = ((valueRange.endInclusive - valueRange.start) * 0.025f).coerceAtLeast(1e-4f)
                withTimeoutOrNull(360L) {
                    snapshotFlow { valueAnimation.value }
                        .first { abs(it - valueAnimation.targetValue) <= threshold }
                }
            }
            pressJob?.cancel()
            val settleVelocity = if (useLiveVelocity) liveVelocityState.floatValue else velocityAnimation.value
            useLiveVelocity = false
            liveVelocityState.floatValue = 0f
            launch {
                velocityAnimation.snapTo(settleVelocity)
                velocityAnimation.animateTo(0f, velocityAnimationSpec)
            }
            launch { pressProgressAnimation.animateTo(0f, pressProgressAnimationSpec) }
            launch { scaleXAnimation.animateTo(initialScale, scaleXAnimationSpec) }
            launch { scaleYAnimation.animateTo(initialScale, scaleYAnimationSpec) }
        }
    }

    fun updateValue(value: Float) {
        val clamped = value.coerceIn(valueRange)
        valueJob?.cancel()
        valueJob = animationScope.launch(start = CoroutineStart.UNDISPATCHED) {
            valueAnimation.animateTo(clamped, valueAnimationSpec) { updateVelocity() }
            val settleVelocity = liveVelocityState.floatValue
            useLiveVelocity = false
            liveVelocityState.floatValue = 0f
            velocityAnimation.snapTo(settleVelocity)
            velocityAnimation.animateTo(0f, velocityAnimationSpec)
        }
    }

    fun snapValue(value: Float) {
        val clamped = value.coerceIn(valueRange)
        valueJob?.cancel()
        valueJob = animationScope.launch(start = CoroutineStart.UNDISPATCHED) {
            valueAnimation.snapTo(clamped)
            updateVelocity()
        }
    }

    fun animateToValue(value: Float) {
        valueJob?.cancel()
        releaseJob?.cancel()
        valueJob = animationScope.launch {
            mutatorMutex.mutate {
                val token = pressInternal()
                try {
                    val clamped = value.coerceIn(valueRange)
                    useLiveVelocity = false
                    liveVelocityState.floatValue = 0f
                    val settleVelJob = if (velocityAnimation.value != 0f) {
                        launch { velocityAnimation.animateTo(0f, velocityAnimationSpec) }
                    } else {
                        null
                    }
                    valueAnimation.animateTo(clamped, valueAnimationSpec)
                    settleVelJob?.join()
                } finally {
                    releaseIfCurrent(token)
                }
            }
        }
    }

    private fun updateVelocity() {
        velocityTracker.addPosition(
            startMark.elapsedNow().inWholeMilliseconds,
            Offset(value, 0f),
        )
        val span = (valueRange.endInclusive - valueRange.start).coerceAtLeast(1e-6f)
        liveVelocityState.floatValue = velocityTracker.calculateVelocity().x / span
        useLiveVelocity = true
    }
}

suspend fun PointerInputScope.inspectDragGestures(
    consumeDrag: Boolean = false,
    onDragStart: (down: PointerInputChange) -> Unit = {},
    onDragEnd: (change: PointerInputChange) -> Unit = {},
    onDragCancel: () -> Unit = {},
    onDrag: (change: PointerInputChange, dragAmount: Offset) -> Unit,
) {
    awaitEachGesture {
        val initialDown = awaitFirstDown(requireUnconsumed = false, pass = PointerEventPass.Initial)
        val down = awaitFirstDown(requireUnconsumed = false)
        var finished = false
        onDragStart(down)
        try {
            onDrag(initialDown, Offset.Zero)
            val upEvent = dragPointer(
                pointerId = initialDown.id,
                onDrag = { change ->
                    val delta = change.positionChange()
                    if (consumeDrag) change.consume()
                    onDrag(change, delta)
                },
            )
            finished = true
            if (upEvent == null) {
                onDragCancel()
            } else {
                onDragEnd(upEvent)
            }
        } finally {
            if (!finished) {
                onDragCancel()
            }
        }
    }
}

private suspend fun PointerInputScope.inspectHorizontalDragOrTap(
    consumeDrag: Boolean,
    onPressVisual: () -> Unit,
    onTapUp: (downPos: Offset) -> Unit,
    onHorizontalDragStart: (downPos: Offset) -> Unit,
    onHorizontalDrag: (change: PointerInputChange, dragAmount: Offset) -> Unit,
    onHorizontalDragEnd: () -> Unit,
    onYieldOrCancel: () -> Unit,
) {
    val slop = viewConfiguration.touchSlop
    awaitEachGesture {
        val down = awaitFirstDown(requireUnconsumed = false)
        var finished = false
        onPressVisual()
        var pointer = down.id
        var lockedHorizontal = false
        var totalDx = 0f
        var totalDy = 0f

        try {
            while (true) {
                val event = awaitPointerEvent()
                val change = event.changes.fastFirstOrNull { it.id == pointer }
                if (change == null) {
                    finished = true
                    onYieldOrCancel()
                    return@awaitEachGesture
                }
                if (change.changedToUpIgnoreConsumed()) {
                    val otherDown = event.changes.fastFirstOrNull { it.pressed }
                    if (otherDown != null) {
                        pointer = otherDown.id
                        continue
                    }
                    finished = true
                    if (change.isConsumed && !lockedHorizontal) {
                        onYieldOrCancel()
                    } else if (lockedHorizontal) {
                        if (consumeDrag) change.consume()
                        onHorizontalDragEnd()
                    } else {
                        change.consume()
                        onTapUp(down.position)
                    }
                    return@awaitEachGesture
                }
                if (!change.pressed) {
                    finished = true
                    onYieldOrCancel()
                    return@awaitEachGesture
                }
                if (change.isConsumed) {
                    finished = true
                    onYieldOrCancel()
                    return@awaitEachGesture
                }
                val delta = change.positionChange()
                if (delta == Offset.Zero) continue

                if (!lockedHorizontal) {
                    totalDx += delta.x
                    totalDy += delta.y
                    val dist = hypot(totalDx, totalDy)
                    if (dist > slop) {
                        if (abs(totalDy) > abs(totalDx)) {
                            // Yield vertical gesture to parent LazyColumn / Scrollable cleanly without consuming!
                            finished = true
                            onYieldOrCancel()
                            return@awaitEachGesture
                        } else {
                            lockedHorizontal = true
                            onHorizontalDragStart(down.position)
                            if (consumeDrag) change.consume()
                            onHorizontalDrag(change, Offset(totalDx, totalDy))
                        }
                    }
                } else {
                    if (consumeDrag) change.consume()
                    onHorizontalDrag(change, delta)
                }
            }
        } finally {
            if (!finished) {
                onYieldOrCancel()
            }
        }
    }
}

private suspend inline fun AwaitPointerEventScope.dragPointer(
    pointerId: PointerId,
    onDrag: (PointerInputChange) -> Unit,
): PointerInputChange? {
    val isPointerUp = currentEvent.changes.fastFirstOrNull { it.id == pointerId }?.pressed != true
    if (isPointerUp) return null
    var pointer = pointerId
    while (true) {
        val change = awaitDragOrUp(pointer) ?: return null
        if (change.isConsumed) return null
        if (change.changedToUpIgnoreConsumed()) return change
        onDrag(change)
        pointer = change.id
    }
}

private suspend inline fun AwaitPointerEventScope.awaitDragOrUp(
    pointerId: PointerId,
): PointerInputChange? {
    var pointer = pointerId
    while (true) {
        val event = awaitPointerEvent()
        val dragEvent = event.changes.fastFirstOrNull { it.id == pointer } ?: return null
        if (dragEvent.changedToUpIgnoreConsumed()) {
            val otherDown = event.changes.fastFirstOrNull { it.pressed }
            if (otherDown == null) {
                return dragEvent
            } else {
                pointer = otherDown.id
            }
        } else if (!dragEvent.pressed) {
            return null
        } else if (dragEvent.previousPosition != dragEvent.position) {
            return dragEvent
        }
    }
}
