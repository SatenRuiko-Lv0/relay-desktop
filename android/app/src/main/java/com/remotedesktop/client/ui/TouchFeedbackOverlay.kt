package com.remotedesktop.client.ui

import android.os.SystemClock
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.runtime.withFrameNanos
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.drawscope.Stroke
import com.remotedesktop.client.input.TouchFeedbackEvent
import com.remotedesktop.client.input.TouchFeedbackType

private val LeftClickFillColor = Color(0xFF38BDF8)
private val LeftClickRingColor = Color(0xFF7DD3FC)
private val RightClickFillColor = Color(0xFFF59E0B)
private val RightClickOuterColor = Color(0xFFFBBF24)
private val RightClickInnerColor = Color(0xFFFDE68A)
private val LongPressFillColor = Color(0xFFFB923C)
private val LongPressRingColor = Color(0xFFFDBA74)
private val DragStartFillColor = Color(0xFF34D399)
private val DragStartRingColor = Color(0xFF6EE7B7)
private val ThreeFingerColor = Color(0xFFA78BFA)

private val LeftClickStrokes = Array(8) { idx ->
    val t = idx / 7f
    Stroke(width = 3f * (1f - t * 0.5f))
}
private val RightOuterStroke = Stroke(width = 3.5f)
private val RightInnerStroke = Stroke(width = 2.5f)
private val LongPressStroke = Stroke(width = 4f)
private val DragStartStroke = Stroke(width = 3.5f)
private val ThreeFingerStroke = Stroke(width = 3f)

/**
 * Lightweight, non-intercepting visual ripple overlay inspired by NetEase UU Remote.
 * Gives instant 0ms visual confirmation on tap, right-click, long-press arm, and drag start
 * even over high-latency cross-region links.
 */
@Composable
fun TouchFeedbackOverlay(
    feedbackEvents: List<TouchFeedbackEvent>,
    onPruneExpired: (nowMs: Long) -> Unit,
    modifier: Modifier = Modifier,
) {
    var frameNowMs by remember { mutableLongStateOf(SystemClock.elapsedRealtime()) }
    val hasEvents = feedbackEvents.isNotEmpty()
    val latestEvents by rememberUpdatedState(feedbackEvents)
    val latestOnPrune by rememberUpdatedState(onPruneExpired)

    LaunchedEffect(hasEvents) {
        while (hasEvents && latestEvents.isNotEmpty()) {
            withFrameNanos {
                val now = SystemClock.elapsedRealtime()
                frameNowMs = now
                if (latestEvents.any { (now - it.timestampMs) >= 460L }) {
                    latestOnPrune(now)
                }
            }
        }
    }

    if (!hasEvents) return

    Canvas(modifier = modifier.fillMaxSize()) {
        val now = frameNowMs
        for (ev in feedbackEvents) {
            val durationMs = when (ev.type) {
                TouchFeedbackType.LEFT_CLICK -> 240f
                TouchFeedbackType.RIGHT_CLICK -> 320f
                TouchFeedbackType.LONG_PRESS_ARMED -> 420f
                TouchFeedbackType.DRAG_START -> 340f
                TouchFeedbackType.THREE_FINGER_KEYBOARD -> 260f
            }
            val elapsed = (now - ev.timestampMs).coerceAtLeast(0L).toFloat()
            val t = (elapsed / durationMs).coerceIn(0f, 1f)
            if (t >= 1f) continue

            val center = Offset(ev.screenX, ev.screenY)
            val alpha = (1f - t) * 0.85f

            when (ev.type) {
                TouchFeedbackType.LEFT_CLICK -> {
                    val radius = 12f + t * 34f
                    val stroke = LeftClickStrokes[(t * 7f).toInt().coerceIn(0, 7)]
                    drawCircle(
                        color = LeftClickFillColor.copy(alpha = alpha * 0.25f),
                        radius = radius,
                        center = center,
                    )
                    drawCircle(
                        color = LeftClickRingColor.copy(alpha = alpha),
                        radius = radius,
                        center = center,
                        style = stroke,
                    )
                }

                TouchFeedbackType.RIGHT_CLICK -> {
                    val outer = 16f + t * 44f
                    val inner = 8f + t * 24f
                    drawCircle(
                        color = RightClickFillColor.copy(alpha = alpha * 0.22f),
                        radius = outer,
                        center = center,
                    )
                    drawCircle(
                        color = RightClickOuterColor.copy(alpha = alpha),
                        radius = outer,
                        center = center,
                        style = RightOuterStroke,
                    )
                    drawCircle(
                        color = RightClickInnerColor.copy(alpha = alpha * 0.9f),
                        radius = inner,
                        center = center,
                        style = RightInnerStroke,
                    )
                }

                TouchFeedbackType.LONG_PRESS_ARMED -> {
                    val radius = 22f + t * 28f
                    drawCircle(
                        color = LongPressFillColor.copy(alpha = alpha * 0.28f),
                        radius = radius,
                        center = center,
                    )
                    drawCircle(
                        color = LongPressRingColor.copy(alpha = alpha),
                        radius = radius,
                        center = center,
                        style = LongPressStroke,
                    )
                }

                TouchFeedbackType.DRAG_START -> {
                    val radius = 14f + t * 30f
                    drawCircle(
                        color = DragStartFillColor.copy(alpha = alpha * 0.26f),
                        radius = radius,
                        center = center,
                    )
                    drawCircle(
                        color = DragStartRingColor.copy(alpha = alpha),
                        radius = radius,
                        center = center,
                        style = DragStartStroke,
                    )
                }

                TouchFeedbackType.THREE_FINGER_KEYBOARD -> {
                    val radius = 24f + t * 48f
                    drawCircle(
                        color = ThreeFingerColor.copy(alpha = alpha),
                        radius = radius,
                        center = center,
                        style = ThreeFingerStroke,
                    )
                }
            }
        }
    }
}
