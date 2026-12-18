package com.remotedesktop.client.ui

import android.os.SystemClock
import android.view.MotionEvent
import android.view.View
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.defaultMinSize
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.OpenWith
import androidx.compose.material3.Icon
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.ui.Alignment
import androidx.compose.ui.ExperimentalComposeUiApi
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.drawWithCache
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
import androidx.compose.ui.hapticfeedback.HapticFeedback
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.pointer.pointerInteropFilter
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.onClick
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.remotedesktop.client.input.TouchSettings
import com.remotedesktop.client.input.WheelScrollIntegrator
import uniffi.core_client_ffi.FfiMouseButton

private val WheelPetalNormalColor = Color(0xBA1A2334)
private val WheelPetalPressedColor = Color(0xE83B82F6)
private val WheelRimBrush = Brush.linearGradient(
    listOf(
        Color.White.copy(alpha = 0.45f),
        Color.White.copy(alpha = 0.12f),
        Color(0xFF93C5FD).copy(alpha = 0.34f),
    ),
)
private val WheelCenterActiveBrush = Brush.verticalGradient(listOf(Color(0xF060A5FA), Color(0xE82563EB)))
private val WheelCenterNormalBrush = Brush.verticalGradient(listOf(Color(0xD82B3952), Color(0xCC161F30)))

private val LeftTriggerPressedBrush = Brush.verticalGradient(listOf(Color(0xE03B82F6), Color(0xCC2563EB)))
private val LeftTriggerNormalBrush = Brush.verticalGradient(listOf(Color(0xCC1E293B), Color(0xB80F172A)))
private val LeftTriggerShape = RoundedCornerShape(14.dp)

internal class WheelGestureStateHolder {
    var zone: RadialMouseZone = RadialMouseZone.OUTSIDE
    var downLocalY: Float = 0f
    var scrollAccum: Float = 0f
    var didScrollDrag: Boolean = false
}

@OptIn(ExperimentalComposeUiApi::class)
@Composable
internal fun RadialMouseWheelPanel(
    wheelContainerSizeDp: Dp,
    wheelSizeDp: Dp,
    wheelRadiusPx: Float,
    wheelCenterRadiusPx: Float,
    buttonDragSlopPx: Float,
    scrollStepPx: Float,
    idleAlpha: Float,
    activeRadialZone: RadialMouseZone,
    leftBarLeftHeld: Boolean,
    leftBarRightHeld: Boolean,
    hostView: View,
    haptic: HapticFeedback,
    wheelDragTracker: RadialMouseRawDragTracker,
    wheelGestureState: WheelGestureStateHolder,
    latestTouchSettingsProvider: () -> TouchSettings,
    onUpdateInteractMs: (Long) -> Unit,
    onActiveZoneChange: (RadialMouseZone) -> Unit,
    onCenterDraggingChange: (Boolean) -> Unit,
    onPetalDraggingChange: (Boolean) -> Unit,
    onSetSourceButton: (String, FfiMouseButton?) -> Unit,
    onEndWheelGesture: () -> Unit,
    onReleaseAllButtons: () -> Unit,
    onMoveCursorApplied: (Float, Float) -> Unit,
    onSyncEdgeShiftImmediate: () -> Unit,
    onSendWheel: (Short, Short) -> Unit,
    onCloseWheel: () -> Unit,
) {
    val closeBtnVisibleSizeDp = 26.dp
    // With wheelPadDp = 26.dp (184.dp container, center at 92.dp, wheel radius 66.dp),
    // the 44.dp TopEnd box spans [140..184] x [0..44] (min distance 67.88.dp > 66.dp),
    // so it NEVER overlaps the 1:30 arc between SCROLL_TOP and RIGHT_BUTTON!
    val closeBtnTouchSizeDp = 44.dp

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
            Spacer(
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

                                onUpdateInteractMs(SystemClock.elapsedRealtime())
                                wheelGestureState.zone = zone
                                wheelGestureState.downLocalY = localY
                                wheelGestureState.scrollAccum = 0f
                                wheelGestureState.didScrollDrag = false
                                onActiveZoneChange(zone)
                                onCenterDraggingChange(zone == RadialMouseZone.CENTER_MOVE)
                                onPetalDraggingChange(false)

                                val btn = RadialMouseHitTest.mouseButtonForZone(zone)
                                if (btn != null) {
                                    val feedback = if (btn == FfiMouseButton.RIGHT) {
                                        HapticFeedbackType.LongPress
                                    } else {
                                        HapticFeedbackType.TextHandleMove
                                    }
                                    haptic.performHapticFeedback(feedback)
                                    onSetSourceButton("widget", btn)
                                }
                                true
                            }

                            MotionEvent.ACTION_MOVE -> {
                                val pid = wheelDragTracker.activePointerId
                                if (pid == MotionEvent.INVALID_POINTER_ID) return@pointerInteropFilter false
                                val idx = event.findPointerIndex(pid)
                                if (idx < 0) {
                                    onEndWheelGesture()
                                    return@pointerInteropFilter false
                                }
                                val raw = extractRawScreenPos(event, idx)
                                val delta = wheelDragTracker.move(pid, raw.x, raw.y)
                                    ?: return@pointerInteropFilter true
                                if (delta != Offset.Zero) {
                                    onUpdateInteractMs(SystemClock.elapsedRealtime())
                                    val zone = wheelGestureState.zone
                                    when {
                                        zone == RadialMouseZone.CENTER_MOVE -> {
                                            onMoveCursorApplied(delta.x, delta.y)
                                            onSyncEdgeShiftImmediate()
                                        }

                                        RadialMouseHitTest.isDraggableButtonZone(zone) -> {
                                            if (wheelDragTracker.totalMovedPx > buttonDragSlopPx) {
                                                onPetalDraggingChange(true)
                                                onMoveCursorApplied(delta.x, delta.y)
                                                onSyncEdgeShiftImmediate()
                                            }
                                        }

                                        zone == RadialMouseZone.SCROLL_TOP -> {
                                            val ts = latestTouchSettingsProvider()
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
                                                onSendWheel(0, wheelDy)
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
                                        onSendWheel(0, notch)
                                    }
                                    onEndWheelGesture()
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
                                        onSendWheel(0, notch)
                                    }
                                    onEndWheelGesture()
                                }
                                wasActive
                            }

                            MotionEvent.ACTION_CANCEL -> {
                                val wasActive = wheelDragTracker.isActive()
                                onEndWheelGesture()
                                wasActive
                            }

                            else -> wheelDragTracker.isActive()
                        }
                    }
                    .drawWithCache {
                        val strokeW = (wheelRadiusPx - wheelCenterRadiusPx) * 0.86f
                        val arcMidR = wheelCenterRadiusPx + strokeW * 0.56f
                        val topLeftArc = Offset(wheelRadiusPx - arcMidR, wheelRadiusPx - arcMidR)
                        val arcSize = Size(arcMidR * 2f, arcMidR * 2f)
                        val petalStroke = Stroke(width = strokeW, cap = StrokeCap.Butt)
                        val rimRadius = wheelRadiusPx - 1.dp.toPx()
                        val rimStroke = Stroke(width = 1.1.dp.toPx())
                        val centerRadius = wheelCenterRadiusPx * 0.92f
                        val centerRimStroke = Stroke(width = 1.dp.toPx())
                        val centerOffset = Offset(wheelRadiusPx, wheelRadiusPx)
                        val centerRimColor = Color.White.copy(alpha = 0.42f)

                        onDrawBehind {
                            drawArc(
                                color = if (activeRadialZone == RadialMouseZone.SCROLL_TOP) WheelPetalPressedColor else WheelPetalNormalColor,
                                startAngle = 229f,
                                sweepAngle = 82f,
                                useCenter = false,
                                topLeft = topLeftArc,
                                size = arcSize,
                                style = petalStroke,
                            )
                            drawArc(
                                color = if (activeRadialZone == RadialMouseZone.RIGHT_BUTTON || leftBarRightHeld) WheelPetalPressedColor else WheelPetalNormalColor,
                                startAngle = 319f,
                                sweepAngle = 82f,
                                useCenter = false,
                                topLeft = topLeftArc,
                                size = arcSize,
                                style = petalStroke,
                            )
                            drawArc(
                                color = if (activeRadialZone == RadialMouseZone.MIDDLE_BUTTON) WheelPetalPressedColor else WheelPetalNormalColor,
                                startAngle = 49f,
                                sweepAngle = 82f,
                                useCenter = false,
                                topLeft = topLeftArc,
                                size = arcSize,
                                style = petalStroke,
                            )
                            drawArc(
                                color = if (activeRadialZone == RadialMouseZone.LEFT_BUTTON || leftBarLeftHeld) WheelPetalPressedColor else WheelPetalNormalColor,
                                startAngle = 139f,
                                sweepAngle = 82f,
                                useCenter = false,
                                topLeft = topLeftArc,
                                size = arcSize,
                                style = petalStroke,
                            )
                            drawCircle(
                                brush = WheelRimBrush,
                                radius = rimRadius,
                                center = centerOffset,
                                style = rimStroke,
                            )
                            drawCircle(
                                brush = if (activeRadialZone == RadialMouseZone.CENTER_MOVE) WheelCenterActiveBrush else WheelCenterNormalBrush,
                                radius = centerRadius,
                                center = centerOffset,
                            )
                            drawCircle(
                                color = centerRimColor,
                                radius = centerRadius,
                                center = centerOffset,
                                style = centerRimStroke,
                            )
                        }
                    },
            )

            // Tightened SCROLL_TOP petal indicators so `▲ 滚动 ▼` never collides with center `✛` at fontScale 1.3x
            Column(
                modifier = Modifier
                    .align(Alignment.TopCenter)
                    .padding(top = 3.dp),
                horizontalAlignment = Alignment.CenterHorizontally,
            ) {
                Text(
                    text = "▲",
                    color = Color.White.copy(alpha = 0.80f),
                    fontSize = 7.sp,
                    lineHeight = 8.sp,
                )
                Text(
                    text = "滚动",
                    color = Color.White,
                    fontSize = 10.sp,
                    lineHeight = 11.sp,
                    fontWeight = FontWeight.Medium,
                )
                Text(
                    text = "▼",
                    color = Color.White.copy(alpha = 0.80f),
                    fontSize = 7.sp,
                    lineHeight = 8.sp,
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

        // Top-right `×` collapse touch box strictly outside the 132dp circle rim
        Box(
            modifier = Modifier
                .align(Alignment.TopEnd)
                .size(closeBtnTouchSizeDp)
                .clip(CircleShape)
                .clickable {
                    onReleaseAllButtons()
                    onCloseWheel()
                },
            contentAlignment = Alignment.BottomStart,
        ) {
            Box(
                modifier = Modifier
                    .padding(start = 4.dp, bottom = 4.dp)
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

/**
 * Dedicated Left Black-Bar Mouse Click Button supporting independent hold + simultaneous right-thumb cursor dragging.
 */
@OptIn(ExperimentalComposeUiApi::class)
@Composable
internal fun LeftBarMouseTrigger(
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
            .clip(LeftTriggerShape)
            .background(if (pressed) LeftTriggerPressedBrush else LeftTriggerNormalBrush)
            .border(
                0.9.dp,
                if (pressed) Color.White.copy(alpha = 0.55f) else Color.White.copy(alpha = 0.28f),
                LeftTriggerShape,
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
        Spacer(
            modifier = Modifier
                .size(width = 18.dp, height = 24.dp)
                .drawWithCache {
                    val w = size.width
                    val h = size.height
                    val r = w * 0.48f
                    val splitY = h * 0.48f
                    val outline = Path().apply {
                        addRoundRect(RoundRect(Rect(0f, 0f, w, h), CornerRadius(r, r)))
                    }
                    val borderStroke = Stroke(width = 1.2.dp.toPx())
                    val lineW = 1.dp.toPx()
                    val dividerColor = Color(0xFF0F172A)
                    val topHalfLeft = Size(w * 0.5f, splitY)
                    val topHalfRightPos = Offset(w * 0.5f, 0f)
                    val bottomPos = Offset(0f, splitY)
                    val bottomSize = Size(w, h - splitY)
                    val midTop = Offset(w * 0.5f, 0f)
                    val midBot = Offset(w * 0.5f, splitY)
                    val splitStart = Offset(0f, splitY)
                    val splitEnd = Offset(w, splitY)

                    onDrawBehind {
                        val lit = if (pressed) Color.White else Color(0xFFE2E8F0)
                        val dim = if (pressed) Color(0x88BFDBFE) else Color(0x4464748B)
                        clipPath(outline) {
                            drawRect(if (!isRightButton) lit else dim, Offset.Zero, topHalfLeft)
                            drawRect(if (isRightButton) lit else dim, topHalfRightPos, topHalfLeft)
                            drawRect(dim, bottomPos, bottomSize)
                        }
                        drawPath(outline, color = lit, style = borderStroke)
                        drawLine(dividerColor, midTop, midBot, strokeWidth = lineW)
                        drawLine(dividerColor, splitStart, splitEnd, strokeWidth = lineW)
                    }
                },
        )
        Text(
            text = label,
            color = if (pressed) Color.White else Color(0xFFCBD5E1),
            fontSize = 10.sp,
            fontWeight = if (pressed) FontWeight.SemiBold else FontWeight.Normal,
        )
    }
}
