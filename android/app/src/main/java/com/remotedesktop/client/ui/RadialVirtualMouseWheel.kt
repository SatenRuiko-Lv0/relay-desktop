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
import androidx.compose.foundation.shape.CircleShape
import com.kyant.capsule.ContinuousRoundedRectangle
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
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.drawWithCache
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.geometry.CornerRadius
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Rect
import androidx.compose.ui.geometry.RoundRect
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.StrokeJoin
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.graphics.drawscope.clipPath
import androidx.compose.ui.hapticfeedback.HapticFeedback
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.pointer.RequestDisallowInterceptTouchEvent
import androidx.compose.ui.input.pointer.pointerInteropFilter
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.onClick
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.remotedesktop.client.input.TouchSettings
import com.remotedesktop.client.ui.icons.GlassIcons
import com.remotedesktop.client.ui.liquid.liquidPressScale
import uniffi.core_client_ffi.FfiMouseButton
import kotlin.math.PI
import kotlin.math.cos
import kotlin.math.sin

private val WheelPetalNormalColor = Color(0xC2141B29)
private val WheelPetalPressedColor = Color(0xEA2563EB)
private val WheelPetalBorderNormal = Color.White.copy(alpha = 0.42f)
private val WheelPetalBorderPressed = Color.White.copy(alpha = 0.80f)
private val WheelCenterActiveColor = Color(0xFF2563EB)
private val WheelCenterNormalBrush = Brush.verticalGradient(listOf(Color(0xDC1E293B), Color(0xCC111827)))
private val WheelCenterIdleRimColor = Color.White.copy(alpha = 0.52f)
private val WheelCursorIdleFill = Color(0xFF0A0D12)
private val WheelCursorPressedFill = Color(0xFF2563EB)
private val WheelCursorShadowColor = Color.Black.copy(alpha = 0.28f)

private val LeftTriggerPressedBrush = Brush.verticalGradient(listOf(Color(0xE83B82F6), Color(0xD92563EB)))
private val LeftTriggerNormalBrush = Brush.verticalGradient(listOf(Color(0xCC161F30), Color(0xB80D1320)))
private val LeftTriggerShape = ContinuousRoundedRectangle(16.dp)

internal class WheelGestureStateHolder {
    var zone: RadialMouseZone = RadialMouseZone.OUTSIDE
    var downLocalY: Float = 0f
    var scrollAccum: Float = 0f
    var didScrollDrag: Boolean = false
    var guardPointerId: Int = MotionEvent.INVALID_POINTER_ID
    val absorbedPointerIds: MutableSet<Int> = mutableSetOf()
    var lastButtonUpZone: RadialMouseZone = RadialMouseZone.OUTSIDE
    var lastButtonUpMs: Long = 0L
    var activeButtonDragSlopPx: Float = 0f
}

private fun polarPoint(center: Offset, radius: Float, deg: Float): Offset {
    val rad = deg * (PI / 180.0)
    return Offset(
        x = center.x + (cos(rad) * radius).toFloat(),
        y = center.y + (sin(rad) * radius).toFloat(),
    )
}

/**
 * Builds one rounded-corner annular sector petal with smooth tangent-aligned quadratic corners.
 */
private fun buildRoundedAnnularSectorPath(
    center: Offset,
    innerR: Float,
    outerR: Float,
    startDeg: Float,
    sweepDeg: Float,
    cornerR: Float,
): Path {
    val radialThick = (outerR - innerR).coerceAtLeast(1f)
    val cOut = cornerR.coerceIn(0f, radialThick * 0.42f)
    val cIn = (cornerR * 0.72f).coerceIn(0f, radialThick * 0.36f)
    val dOutDeg = ((cOut / outerR.coerceAtLeast(1f)) * (180.0 / PI)).toFloat()
        .coerceAtMost(sweepDeg * 0.25f)
    val dInDeg = ((cIn / innerR.coerceAtLeast(1f)) * (180.0 / PI)).toFloat()
        .coerceAtMost(sweepDeg * 0.25f)

    val a0 = startDeg
    val a1 = startDeg + sweepDeg
    val outerRect = Rect(center.x - outerR, center.y - outerR, center.x + outerR, center.y + outerR)
    val innerRect = Rect(center.x - innerR, center.y - innerR, center.x + innerR, center.y + innerR)

    val pStart = polarPoint(center, outerR, a0 + dOutDeg)
    val pOut1Ctrl = polarPoint(center, outerR, a1)
    val pOut1End = polarPoint(center, outerR - cOut, a1)
    val pIn1Start = polarPoint(center, innerR + cIn, a1)
    val pIn1Ctrl = polarPoint(center, innerR, a1)
    val pIn1End = polarPoint(center, innerR, a1 - dInDeg)
    val pIn0Ctrl = polarPoint(center, innerR, a0)
    val pIn0End = polarPoint(center, innerR + cIn, a0)
    val pOut0Start = polarPoint(center, outerR - cOut, a0)
    val pOut0Ctrl = polarPoint(center, outerR, a0)

    return Path().apply {
        moveTo(pStart.x, pStart.y)
        arcTo(outerRect, a0 + dOutDeg, sweepDeg - 2f * dOutDeg, forceMoveTo = false)
        quadraticTo(pOut1Ctrl.x, pOut1Ctrl.y, pOut1End.x, pOut1End.y)
        lineTo(pIn1Start.x, pIn1Start.y)
        quadraticTo(pIn1Ctrl.x, pIn1Ctrl.y, pIn1End.x, pIn1End.y)
        arcTo(innerRect, a1 - dInDeg, -(sweepDeg - 2f * dInDeg), forceMoveTo = false)
        quadraticTo(pIn0Ctrl.x, pIn0Ctrl.y, pIn0End.x, pIn0End.y)
        lineTo(pOut0Start.x, pOut0Start.y)
        quadraticTo(pOut0Ctrl.x, pOut0Ctrl.y, pStart.x, pStart.y)
        close()
    }
}

private fun buildVirtualCursorArrowPath(tipX: Float, tipY: Float, dp: Float): Path = Path().apply {
    moveTo(tipX, tipY)
    lineTo(tipX, tipY + 19.2f * dp)
    lineTo(tipX + 4.8f * dp, tipY + 14.8f * dp)
    lineTo(tipX + 8.6f * dp, tipY + 22.0f * dp)
    lineTo(tipX + 11.4f * dp, tipY + 20.6f * dp)
    lineTo(tipX + 7.6f * dp, tipY + 13.4f * dp)
    lineTo(tipX + 14.5f * dp, tipY + 13.4f * dp)
    close()
}

@OptIn(ExperimentalComposeUiApi::class)
@Composable
internal fun RadialMouseWheelPanel(
    wheelSizeDp: Dp,
    touchHaloDp: Dp,
    wheelRadiusPx: Float,
    touchHaloPx: Float,
    wheelCenterRadiusPx: Float,
    buttonDragSlopPx: Float,
    scrollStepPx: Float,
    idleAlphaProvider: () -> Float,
    activeRadialZone: RadialMouseZone,
    leftBarLeftHeld: Boolean,
    leftBarRightHeld: Boolean,
    anyButtonPressed: Boolean,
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
    onApplyDragMove: (Offset) -> Unit,
    onSendWheel: (Short, Short) -> Unit,
    onCloseWheel: () -> Unit,
) {
    val outerBoxSizeDp = wheelSizeDp + touchHaloDp * 2
    val closeBtnVisibleSizeDp = 24.dp
    val closeBtnTouchSizeDp = 38.dp
    val closeBtnPaddingDp = (touchHaloDp - (closeBtnTouchSizeDp - closeBtnVisibleSizeDp) / 2).coerceAtLeast(0.dp)
    val centerOffsetPx = touchHaloPx + wheelRadiusPx
    val dpPx = with(LocalDensity.current) { 1.dp.toPx() }
    val disallowIntercept = remember { RequestDisallowInterceptTouchEvent() }

    Box(modifier = Modifier.size(outerBoxSizeDp)) {
        // Full halo touch capture + Wujie-calibrated 4 separate rounded annular petals + center handle
        Spacer(
            modifier = Modifier
                .fillMaxSize()
                .graphicsLayer { alpha = idleAlphaProvider() }
                .pointerInteropFilter(requestDisallowInterceptTouchEvent = disallowIntercept) { event ->
                    when (event.actionMasked) {
                        MotionEvent.ACTION_DOWN,
                        MotionEvent.ACTION_POINTER_DOWN -> {
                            val idx = event.actionIndex
                            val pid = event.getPointerId(idx)
                            if (event.actionMasked == MotionEvent.ACTION_DOWN) {
                                wheelGestureState.absorbedPointerIds.clear()
                                wheelGestureState.guardPointerId = MotionEvent.INVALID_POINTER_ID
                            }
                            if (wheelDragTracker.isActive()) {
                                wheelGestureState.absorbedPointerIds.add(pid)
                                disallowIntercept(true)
                                return@pointerInteropFilter true
                            }
                            val localX = event.getX(idx)
                            val localY = event.getY(idx)
                            val dx = localX - centerOffsetPx
                            val dy = localY - centerOffsetPx
                            val zone = RadialMouseHitTest.hitZone(
                                dx = dx,
                                dy = dy,
                                centerRadiusPx = wheelCenterRadiusPx,
                                outerRadiusPx = wheelRadiusPx,
                            )
                            if (zone == RadialMouseZone.OUTSIDE) {
                                val inHalo = RadialMouseHitTest.isInsideTouchHalo(
                                    dx = dx,
                                    dy = dy,
                                    outerRadiusPx = wheelRadiusPx,
                                    haloPx = touchHaloPx,
                                )
                                val inArrowGuard = RadialMouseHitTest.isInsideArrowTipGuard(
                                    localX = localX,
                                    localY = localY,
                                    haloPx = touchHaloPx,
                                    dpPx = dpPx,
                                )
                                if (inHalo || inArrowGuard) {
                                    if (wheelGestureState.guardPointerId == MotionEvent.INVALID_POINTER_ID) {
                                        wheelGestureState.guardPointerId = pid
                                    } else if (wheelGestureState.guardPointerId != pid) {
                                        wheelGestureState.absorbedPointerIds.add(pid)
                                    }
                                    disallowIntercept(true)
                                    return@pointerInteropFilter true
                                }
                                return@pointerInteropFilter false
                            }
                            disallowIntercept(true)
                            if (event.actionMasked == MotionEvent.ACTION_DOWN) {
                                hostView.requestUnbufferedDispatch(event)
                            }
                            val raw = extractRawScreenPos(event, idx)
                            if (!wheelDragTracker.begin(pid, raw.x, raw.y)) {
                                disallowIntercept(false)
                                return@pointerInteropFilter false
                            }

                            val nowMs = SystemClock.elapsedRealtime()
                            if (wheelGestureState.guardPointerId != MotionEvent.INVALID_POINTER_ID &&
                                wheelGestureState.guardPointerId != pid
                            ) {
                                wheelGestureState.absorbedPointerIds.add(wheelGestureState.guardPointerId)
                            }
                            wheelGestureState.guardPointerId = MotionEvent.INVALID_POINTER_ID
                            wheelGestureState.absorbedPointerIds.remove(pid)
                            onUpdateInteractMs(nowMs)
                            wheelGestureState.zone = zone
                            wheelGestureState.downLocalY = localY - touchHaloPx
                            wheelGestureState.scrollAccum = 0f
                            wheelGestureState.didScrollDrag = false
                            wheelGestureState.activeButtonDragSlopPx = if (RadialMouseHitTest.isDraggableButtonZone(zone)) {
                                RadialMouseHitTest.effectiveButtonDragSlopPx(
                                    baseSlopPx = buttonDragSlopPx,
                                    zone = zone,
                                    lastUpZone = wheelGestureState.lastButtonUpZone,
                                    elapsedSinceUpMs = nowMs - wheelGestureState.lastButtonUpMs,
                                )
                            } else {
                                buttonDragSlopPx
                            }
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
                            if (pid == MotionEvent.INVALID_POINTER_ID) {
                                return@pointerInteropFilter wheelGestureState.guardPointerId != MotionEvent.INVALID_POINTER_ID ||
                                    wheelGestureState.absorbedPointerIds.isNotEmpty()
                            }
                            val idx = event.findPointerIndex(pid)
                            if (idx < 0) {
                                disallowIntercept(false)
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
                                        onApplyDragMove(delta)
                                    }

                                    RadialMouseHitTest.isDraggableButtonZone(zone) -> {
                                        val activeSlop = wheelGestureState.activeButtonDragSlopPx.coerceAtLeast(buttonDragSlopPx)
                                        if (wheelDragTracker.totalMovedPx > activeSlop) {
                                            onPetalDraggingChange(true)
                                            onApplyDragMove(delta)
                                        }
                                    }

                                    zone == RadialMouseZone.SCROLL_TOP -> {
                                        val ts = latestTouchSettingsProvider()
                                        val (wheelDy, rem) = RadialMouseHitTest.accumulateScrollTopDrag(
                                            prevAccumPx = wheelGestureState.scrollAccum,
                                            dyPx = delta.y,
                                            stepPx = scrollStepPx,
                                            scrollSpeed = ts.scrollSpeed,
                                            naturalScroll = ts.naturalScroll,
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
                            if (wheelGestureState.absorbedPointerIds.remove(pid)) {
                                if (!wheelDragTracker.isActive() &&
                                    wheelGestureState.guardPointerId == MotionEvent.INVALID_POINTER_ID &&
                                    wheelGestureState.absorbedPointerIds.isEmpty()
                                ) {
                                    disallowIntercept(false)
                                }
                                return@pointerInteropFilter true
                            }
                            if (pid == wheelGestureState.guardPointerId) {
                                wheelGestureState.guardPointerId = MotionEvent.INVALID_POINTER_ID
                                if (!wheelDragTracker.isActive() &&
                                    wheelGestureState.absorbedPointerIds.isEmpty()
                                ) {
                                    disallowIntercept(false)
                                }
                                return@pointerInteropFilter true
                            }
                            if (pid == wheelDragTracker.activePointerId) {
                                val upZone = wheelGestureState.zone
                                val activeSlop = wheelGestureState.activeButtonDragSlopPx.coerceAtLeast(buttonDragSlopPx)
                                if (RadialMouseHitTest.isDraggableButtonZone(upZone) &&
                                    wheelDragTracker.totalMovedPx <= activeSlop
                                ) {
                                    wheelGestureState.lastButtonUpZone = upZone
                                    wheelGestureState.lastButtonUpMs = SystemClock.elapsedRealtime()
                                }
                                if (upZone == RadialMouseZone.SCROLL_TOP &&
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
                                if (wheelGestureState.guardPointerId == MotionEvent.INVALID_POINTER_ID &&
                                    wheelGestureState.absorbedPointerIds.isEmpty()
                                ) {
                                    disallowIntercept(false)
                                }
                            }
                            true
                        }

                        MotionEvent.ACTION_UP -> {
                            val wasGuard = wheelGestureState.guardPointerId != MotionEvent.INVALID_POINTER_ID
                            val wasAbsorbed = wheelGestureState.absorbedPointerIds.isNotEmpty()
                            wheelGestureState.guardPointerId = MotionEvent.INVALID_POINTER_ID
                            wheelGestureState.absorbedPointerIds.clear()
                            val wasActive = wheelDragTracker.isActive()
                            if (wasActive) {
                                val upZone = wheelGestureState.zone
                                val activeSlop = wheelGestureState.activeButtonDragSlopPx.coerceAtLeast(buttonDragSlopPx)
                                if (RadialMouseHitTest.isDraggableButtonZone(upZone) &&
                                    wheelDragTracker.totalMovedPx <= activeSlop
                                ) {
                                    wheelGestureState.lastButtonUpZone = upZone
                                    wheelGestureState.lastButtonUpMs = SystemClock.elapsedRealtime()
                                }
                                if (upZone == RadialMouseZone.SCROLL_TOP &&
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
                            disallowIntercept(false)
                            wasActive || wasGuard || wasAbsorbed
                        }

                        MotionEvent.ACTION_CANCEL -> {
                            val wasGuard = wheelGestureState.guardPointerId != MotionEvent.INVALID_POINTER_ID
                            val wasAbsorbed = wheelGestureState.absorbedPointerIds.isNotEmpty()
                            wheelGestureState.guardPointerId = MotionEvent.INVALID_POINTER_ID
                            wheelGestureState.absorbedPointerIds.clear()
                            val wasActive = wheelDragTracker.isActive()
                            disallowIntercept(false)
                            onEndWheelGesture()
                            wasActive || wasGuard || wasAbsorbed
                        }

                        else -> wheelDragTracker.isActive() ||
                            wheelGestureState.guardPointerId != MotionEvent.INVALID_POINTER_ID ||
                            wheelGestureState.absorbedPointerIds.isNotEmpty()
                    }
                }
                .drawWithCache {
                    val centerOffset = Offset(centerOffsetPx, centerOffsetPx)
                    val outerR = wheelRadiusPx
                    val innerR = 28.5.dp.toPx()
                    val cornerR = 7.dp.toPx()
                    val centerVisualR = 25.dp.toPx()

                    // 4 separate rounded-corner annular petals separated by crisp ~10° radial gaps (no outer ring!)
                    val topPetal = buildRoundedAnnularSectorPath(centerOffset, innerR, outerR, 230f, 80f, cornerR)
                    val rightPetal = buildRoundedAnnularSectorPath(centerOffset, innerR, outerR, 320f, 80f, cornerR)
                    val bottomPetal = buildRoundedAnnularSectorPath(centerOffset, innerR, outerR, 50f, 80f, cornerR)
                    val leftPetal = buildRoundedAnnularSectorPath(centerOffset, innerR, outerR, 140f, 80f, cornerR)

                    val petalStroke = Stroke(width = 1.1.dp.toPx(), join = StrokeJoin.Round)
                    val centerIdleStroke = Stroke(width = 1.2.dp.toPx())
                    val centerActiveStroke = Stroke(width = 2.0.dp.toPx())

                    onDrawBehind {
                        val scrollPressed = activeRadialZone == RadialMouseZone.SCROLL_TOP
                        drawPath(topPetal, color = if (scrollPressed) WheelPetalPressedColor else WheelPetalNormalColor)
                        drawPath(
                            topPetal,
                            color = if (scrollPressed) WheelPetalBorderPressed else WheelPetalBorderNormal,
                            style = petalStroke,
                        )

                        val rightPressed = activeRadialZone == RadialMouseZone.RIGHT_BUTTON || leftBarRightHeld
                        drawPath(rightPetal, color = if (rightPressed) WheelPetalPressedColor else WheelPetalNormalColor)
                        drawPath(
                            rightPetal,
                            color = if (rightPressed) WheelPetalBorderPressed else WheelPetalBorderNormal,
                            style = petalStroke,
                        )

                        val middlePressed = activeRadialZone == RadialMouseZone.MIDDLE_BUTTON
                        drawPath(bottomPetal, color = if (middlePressed) WheelPetalPressedColor else WheelPetalNormalColor)
                        drawPath(
                            bottomPetal,
                            color = if (middlePressed) WheelPetalBorderPressed else WheelPetalBorderNormal,
                            style = petalStroke,
                        )

                        val leftPressed = activeRadialZone == RadialMouseZone.LEFT_BUTTON || leftBarLeftHeld
                        drawPath(leftPetal, color = if (leftPressed) WheelPetalPressedColor else WheelPetalNormalColor)
                        drawPath(
                            leftPetal,
                            color = if (leftPressed) WheelPetalBorderPressed else WheelPetalBorderNormal,
                            style = petalStroke,
                        )

                        val centerActive = activeRadialZone == RadialMouseZone.CENTER_MOVE
                        if (centerActive) {
                            drawCircle(
                                color = WheelCenterActiveColor,
                                radius = centerVisualR,
                                center = centerOffset,
                            )
                            drawCircle(
                                color = Color.White,
                                radius = centerVisualR,
                                center = centerOffset,
                                style = centerActiveStroke,
                            )
                        } else {
                            drawCircle(
                                brush = WheelCenterNormalBrush,
                                radius = centerVisualR,
                                center = centerOffset,
                            )
                            drawCircle(
                                color = WheelCenterIdleRimColor,
                                radius = centerVisualR,
                                center = centerOffset,
                                style = centerIdleStroke,
                            )
                        }
                    }
                },
        )

        // Exact 136dp visual wheel container holding labels and the 1:30 nestled `×` close button
        Box(
            modifier = Modifier
                .align(Alignment.Center)
                .size(wheelSizeDp)
                .graphicsLayer { alpha = idleAlphaProvider() }
                .semantics { contentDescription = "RadialVirtualMouseWheel" },
        ) {
            Text(
                text = "滚动",
                color = Color.White,
                fontSize = 11.sp,
                fontWeight = FontWeight.Medium,
                modifier = Modifier
                    .align(Alignment.TopCenter)
                    .offset(y = 12.dp),
            )
            Text(
                text = "中键",
                color = Color.White,
                fontSize = 11.sp,
                fontWeight = FontWeight.Medium,
                modifier = Modifier
                    .align(Alignment.BottomCenter)
                    .offset(y = (-12).dp),
            )
            Text(
                text = "左\n键",
                color = Color.White,
                fontSize = 10.5.sp,
                lineHeight = 12.5.sp,
                fontWeight = FontWeight.Medium,
                modifier = Modifier
                    .align(Alignment.CenterStart)
                    .offset(x = 14.dp),
            )
            Text(
                text = "右\n键",
                color = Color.White,
                fontSize = 10.5.sp,
                lineHeight = 12.5.sp,
                fontWeight = FontWeight.Medium,
                modifier = Modifier
                    .align(Alignment.CenterEnd)
                    .offset(x = (-14).dp),
            )
            Icon(
                imageVector = GlassIcons.MoveCrosshair,
                contentDescription = "拖动鼠标",
                tint = Color.White,
                modifier = Modifier
                    .align(Alignment.Center)
                    .size(20.dp),
            )
        }

        // `×` close button: visible 24dp circle nestled flush inside the 1:30 pocket of the 136dp
        // wheel square (0dp visual protrusion), with concentric 38dp touch target extending cleanly
        // 7dp into the outer touch halo so it never overlaps `滚动`/`右键` petals.
        Box(
            modifier = Modifier
                .align(Alignment.TopEnd)
                .padding(top = closeBtnPaddingDp, end = closeBtnPaddingDp)
                .size(closeBtnTouchSizeDp)
                .graphicsLayer { alpha = idleAlphaProvider() }
                .liquidPressScale()
                .clip(CircleShape)
                .clickable {
                    onReleaseAllButtons()
                    onCloseWheel()
                },
            contentAlignment = Alignment.Center,
        ) {
            Box(
                modifier = Modifier
                    .size(closeBtnVisibleSizeDp)
                    .clip(CircleShape)
                    .background(Color(0xDC111622))
                    .border(1.dp, Color.White.copy(alpha = 0.52f), CircleShape),
                contentAlignment = Alignment.Center,
            ) {
                Icon(
                    imageVector = GlassIcons.Close,
                    contentDescription = "收起虚拟鼠标",
                    tint = Color.White,
                    modifier = Modifier.size(13.dp),
                )
            }
        }

        // Built-in 0-lag jet-black + 2.2dp white-outline cursor arrow locked at exact 10:30 tip
        // (100% full opacity even when the wheel dims; never changes shape or size on click!)
        Spacer(
            modifier = Modifier
                .fillMaxSize()
                .drawWithCache {
                    val dp = 1.dp.toPx()
                    val arrowPath = buildVirtualCursorArrowPath(touchHaloPx, touchHaloPx, dp)
                    val shadowPath = buildVirtualCursorArrowPath(
                        touchHaloPx + 0.7f * dp,
                        touchHaloPx + 1.1f * dp,
                        dp,
                    )
                    val outlineStroke = Stroke(
                        width = 2.2f * dp,
                        join = StrokeJoin.Round,
                        cap = StrokeCap.Round,
                    )
                    onDrawBehind {
                        drawPath(shadowPath, color = WheelCursorShadowColor, style = outlineStroke)
                        drawPath(arrowPath, color = Color.White, style = outlineStroke)
                        drawPath(
                            arrowPath,
                            color = if (anyButtonPressed) WheelCursorPressedFill else WheelCursorIdleFill,
                        )
                    }
                },
        )
    }
}

/**
 * Dedicated Left-Bar Full-Height Mouse Thumb Pad supporting independent hold + simultaneous
 * right-thumb cursor dragging on the radial wheel.
 */
@OptIn(ExperimentalComposeUiApi::class)
@Composable
internal fun LeftBarMouseTrigger(
    label: String,
    isRightButton: Boolean,
    pressed: Boolean,
    onPressedChange: (Boolean) -> Unit,
    modifier: Modifier = Modifier,
) {
    val latestOnPressedChange by rememberUpdatedState(onPressedChange)
    val pointerTracker = remember {
        object {
            var activeId: Int = MotionEvent.INVALID_POINTER_ID
            val absorbedIds: MutableSet<Int> = mutableSetOf()
        }
    }

    DisposableEffect(Unit) {
        onDispose {
            pointerTracker.absorbedIds.clear()
            if (pointerTracker.activeId != MotionEvent.INVALID_POINTER_ID) {
                pointerTracker.activeId = MotionEvent.INVALID_POINTER_ID
                latestOnPressedChange(false)
            }
        }
    }

    Column(
        modifier = modifier
            .defaultMinSize(minWidth = 48.dp, minHeight = 72.dp)
            .clip(LeftTriggerShape)
            .background(if (pressed) LeftTriggerPressedBrush else LeftTriggerNormalBrush)
            .border(
                1.dp,
                if (pressed) Color.White.copy(alpha = 0.72f) else Color.White.copy(alpha = 0.30f),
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
                        val pid = event.getPointerId(event.actionIndex)
                        if (event.actionMasked == MotionEvent.ACTION_DOWN) {
                            pointerTracker.absorbedIds.clear()
                        }
                        if (pointerTracker.activeId == MotionEvent.INVALID_POINTER_ID) {
                            pointerTracker.activeId = pid
                            latestOnPressedChange(true)
                        } else if (pointerTracker.activeId != pid) {
                            pointerTracker.absorbedIds.add(pid)
                        }
                        true
                    }

                    MotionEvent.ACTION_MOVE -> {
                        pointerTracker.activeId != MotionEvent.INVALID_POINTER_ID ||
                            pointerTracker.absorbedIds.isNotEmpty()
                    }

                    MotionEvent.ACTION_POINTER_UP -> {
                        val pid = event.getPointerId(event.actionIndex)
                        if (pointerTracker.absorbedIds.remove(pid)) {
                            return@pointerInteropFilter true
                        }
                        if (pid == pointerTracker.activeId) {
                            pointerTracker.activeId = MotionEvent.INVALID_POINTER_ID
                            latestOnPressedChange(false)
                        }
                        true
                    }

                    MotionEvent.ACTION_UP,
                    MotionEvent.ACTION_CANCEL -> {
                        val wasAbsorbed = pointerTracker.absorbedIds.isNotEmpty()
                        pointerTracker.absorbedIds.clear()
                        val wasActive = pointerTracker.activeId != MotionEvent.INVALID_POINTER_ID
                        if (wasActive) {
                            pointerTracker.activeId = MotionEvent.INVALID_POINTER_ID
                            latestOnPressedChange(false)
                        }
                        wasActive || wasAbsorbed
                    }

                    else -> pointerTracker.activeId != MotionEvent.INVALID_POINTER_ID ||
                        pointerTracker.absorbedIds.isNotEmpty()
                }
            }
            .padding(vertical = 10.dp, horizontal = 4.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.spacedBy(6.dp, Alignment.CenterVertically),
    ) {
        Spacer(
            modifier = Modifier
                .size(width = 20.dp, height = 26.dp)
                .drawWithCache {
                    val w = size.width
                    val h = size.height
                    val r = w * 0.48f
                    val splitY = h * 0.48f
                    val outline = Path().apply {
                        addRoundRect(RoundRect(Rect(0f, 0f, w, h), CornerRadius(r, r)))
                    }
                    val borderStroke = Stroke(width = 1.25.dp.toPx())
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
            color = if (pressed) Color.White else Color(0xFFE2E8F0),
            fontSize = 11.sp,
            fontWeight = if (pressed) FontWeight.SemiBold else FontWeight.Medium,
        )
    }
}
