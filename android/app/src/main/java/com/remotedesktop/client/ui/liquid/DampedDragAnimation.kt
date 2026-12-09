// Adapted from Kyant0/AndroidLiquidGlass and KernelSU v3.3.1 (Apache 2.0),
// enhanced with live finger position reporting, dynamic valueRange safety, and Q-elastic spring physics.

package com.remotedesktop.client.ui.liquid

import androidx.compose.animation.core.Animatable
import androidx.compose.animation.core.spring
import androidx.compose.foundation.MutatorMutex
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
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
import kotlin.math.abs
import kotlin.time.TimeSource

enum class DragAxis {
    ANY,
    HORIZONTAL_ONLY,
}

internal enum class AxisLockDecision {
    UNDECIDED,
    LOCK_HORIZONTAL,
    ABORT_VERTICAL,
}

internal object DragAxisHelper {
    fun decide(dx: Float, dy: Float, touchSlopPx: Float, axis: DragAxis): AxisLockDecision {
        if (!dx.isFinite() || !dy.isFinite()) return AxisLockDecision.UNDECIDED
        if (axis == DragAxis.ANY) return AxisLockDecision.LOCK_HORIZONTAL
        val slop = touchSlopPx.coerceAtLeast(1f)
        val absDx = abs(dx)
        val absDy = abs(dy)
        return when {
            absDy > slop && absDy >= absDx -> AxisLockDecision.ABORT_VERTICAL
            absDx > slop && absDx > absDy * 1.25f -> AxisLockDecision.LOCK_HORIZONTAL
            else -> AxisLockDecision.UNDECIDED
        }
    }
}

class DampedDragAnimation(
    private val animationScope: CoroutineScope,
    val initialValue: Float,
    var valueRange: ClosedRange<Float>,
    val visibilityThreshold: Float,
    val initialScale: Float,
    val pressedScale: Float,
    val canDrag: (Offset) -> Boolean = { true },
    val consumeDrag: Boolean = false,
    val dragAxis: DragAxis = DragAxis.ANY,
    val onDragStarted: DampedDragAnimation.(position: Offset) -> Unit,
    val onDragStopped: DampedDragAnimation.() -> Unit,
    val onDragCancelled: DampedDragAnimation.() -> Unit = onDragStopped,
    val onDrag: DampedDragAnimation.(size: IntSize, position: Offset, dragAmount: Offset) -> Unit,
) {
    private val valueAnimationSpec = spring(0.88f, 950f, visibilityThreshold)
    private val velocityAnimationSpec = spring(0.46f, 280f, visibilityThreshold * 10f)
    private val pressProgressAnimationSpec = spring(0.92f, 900f, 0.001f)
    private val scaleXAnimationSpec = spring(0.42f, 340f, 0.001f)
    private val scaleYAnimationSpec = spring(0.46f, 340f, 0.001f)

    private val valueAnimation = Animatable(initialValue, visibilityThreshold)
    private val velocityAnimation = Animatable(0f, 5f)
    private val pressProgressAnimation = Animatable(0f, 0.001f)
    private val scaleXAnimation = Animatable(initialScale, 0.001f)
    private val scaleYAnimation = Animatable(initialScale, 0.001f)

    private val mutatorMutex = MutatorMutex()
    private var pressJob: Job? = null
    private var releaseJob: Job? = null
    private var valueJob: Job? = null
    private var velocityJob: Job? = null

    private val velocityTracker = VelocityTracker()
    private val startMark = TimeSource.Monotonic.markNow()

    val value: Float get() = valueAnimation.value
    val targetValue: Float get() = valueAnimation.targetValue
    val pressProgress: Float get() = pressProgressAnimation.value
    val scaleX: Float get() = scaleXAnimation.value
    val scaleY: Float get() = scaleYAnimation.value
    val velocity: Float get() = velocityAnimation.value

    val progress: Float
        get() {
            val span = (valueRange.endInclusive - valueRange.start).coerceAtLeast(1e-6f)
            return ((value - valueRange.start) / span).coerceIn(0f, 1f)
        }

    val modifier: Modifier = Modifier.pointerInput(dragAxis, consumeDrag) {
        inspectDragGestures(
            consumeDrag = consumeDrag,
            dragAxis = dragAxis,
            onPressStart = { press() },
            onDragStart = { down ->
                onDragStarted(down.position)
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

    fun press() {
        releaseJob?.cancel()
        pressJob?.cancel()
        velocityTracker.resetTracking()
        pressJob = animationScope.launch {
            launch { pressProgressAnimation.animateTo(1f, pressProgressAnimationSpec) }
            launch { scaleXAnimation.animateTo(pressedScale, scaleXAnimationSpec) }
            launch { scaleYAnimation.animateTo(pressedScale, scaleYAnimationSpec) }
        }
    }

    fun release() {
        releaseJob?.cancel()
        releaseJob = animationScope.launch {
            awaitFrame()
            if (value != targetValue) {
                val threshold = (valueRange.endInclusive - valueRange.start) * 0.025f
                snapshotFlow { valueAnimation.value }
                    .first { abs(it - valueAnimation.targetValue) <= threshold }
            }
            launch { velocityAnimation.animateTo(0f, velocityAnimationSpec) }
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
            velocityJob?.cancel()
            velocityJob = animationScope.launch {
                velocityAnimation.animateTo(0f, velocityAnimationSpec)
            }
        }
    }

    fun snapValue(value: Float) {
        val clamped = value.coerceIn(valueRange)
        valueJob?.cancel()
        animationScope.launch(start = CoroutineStart.UNDISPATCHED) {
            valueAnimation.snapTo(clamped)
            updateVelocity()
        }
    }

    fun animateToValue(value: Float) {
        animationScope.launch {
            mutatorMutex.mutate {
                press()
                val clamped = value.coerceIn(valueRange)
                launch { valueAnimation.animateTo(clamped, valueAnimationSpec) }
                if (velocity != 0f) {
                    launch { velocityAnimation.animateTo(0f, velocityAnimationSpec) }
                }
                release()
            }
        }
    }

    private fun updateVelocity() {
        velocityTracker.addPosition(
            startMark.elapsedNow().inWholeMilliseconds,
            Offset(value, 0f),
        )
        val span = (valueRange.endInclusive - valueRange.start).coerceAtLeast(1e-6f)
        val targetVelocity = velocityTracker.calculateVelocity().x / span
        velocityJob?.cancel()
        velocityJob = animationScope.launch(start = CoroutineStart.UNDISPATCHED) {
            velocityAnimation.snapTo(targetVelocity)
        }
    }
}

suspend fun PointerInputScope.inspectDragGestures(
    consumeDrag: Boolean = false,
    dragAxis: DragAxis = DragAxis.ANY,
    onPressStart: (down: PointerInputChange) -> Unit = {},
    onDragStart: (down: PointerInputChange) -> Unit = {},
    onDragEnd: (change: PointerInputChange) -> Unit = {},
    onDragCancel: () -> Unit = {},
    onDrag: (change: PointerInputChange, dragAmount: Offset) -> Unit,
) {
    val slop = viewConfiguration.touchSlop.coerceAtLeast(1f)
    awaitEachGesture {
        val down = awaitFirstDown(requireUnconsumed = false)
        onPressStart(down)
        if (dragAxis == DragAxis.ANY) {
            onDragStart(down)
            onDrag(down, Offset.Zero)
            val upEvent = dragPointer(
                pointerId = down.id,
                onDrag = { change ->
                    val delta = change.positionChange()
                    if (consumeDrag) change.consume()
                    onDrag(change, delta)
                },
            )
            if (upEvent == null) {
                onDragCancel()
            } else {
                onDragEnd(upEvent)
            }
        } else {
            var pointerId = down.id
            var totalDelta = Offset.Zero
            var locked = false
            var aborted = false
            var tapUpChange: PointerInputChange? = null

            while (true) {
                val event = awaitPointerEvent()
                val change = event.changes.fastFirstOrNull { it.id == pointerId }
                if (change == null || change.isConsumed) {
                    aborted = true
                    break
                }
                if (change.changedToUpIgnoreConsumed()) {
                    val otherDown = event.changes.fastFirstOrNull { it.pressed }
                    if (otherDown == null) {
                        tapUpChange = change
                        break
                    } else {
                        pointerId = otherDown.id
                        continue
                    }
                }
                val step = change.positionChange()
                if (step != Offset.Zero) {
                    totalDelta += step
                    when (DragAxisHelper.decide(totalDelta.x, totalDelta.y, slop, DragAxis.HORIZONTAL_ONLY)) {
                        AxisLockDecision.ABORT_VERTICAL -> {
                            aborted = true
                            break
                        }
                        AxisLockDecision.LOCK_HORIZONTAL -> {
                            if (consumeDrag) change.consume()
                            locked = true
                            onDragStart(down)
                            onDrag(change, totalDelta)
                            pointerId = change.id
                            break
                        }
                        AxisLockDecision.UNDECIDED -> Unit
                    }
                }
            }

            if (aborted) {
                onDragCancel()
                return@awaitEachGesture
            }

            if (tapUpChange != null && !locked) {
                if (consumeDrag && !tapUpChange.isConsumed) {
                    tapUpChange.consume()
                }
                onDragStart(down)
                onDrag(down, Offset.Zero)
                onDragEnd(tapUpChange)
                return@awaitEachGesture
            }

            val upEvent = dragPointer(
                pointerId = pointerId,
                onDrag = { change ->
                    val delta = change.positionChange()
                    if (consumeDrag) change.consume()
                    onDrag(change, delta)
                },
            )
            if (upEvent == null) {
                onDragCancel()
            } else {
                if (consumeDrag && !upEvent.isConsumed) {
                    upEvent.consume()
                }
                onDragEnd(upEvent)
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
        } else if (dragEvent.previousPosition != dragEvent.position) {
            return dragEvent
        }
    }
}
