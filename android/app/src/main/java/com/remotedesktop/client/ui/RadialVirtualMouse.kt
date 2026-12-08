package com.remotedesktop.client.ui

import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.gestures.detectDragGestures
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.CircleShape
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
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.input.pointer.positionChange
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalHapticFeedback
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
import kotlin.math.roundToInt

/**
 * Pure hit-testing zones for the Wujie-style Radial Virtual Mouse Wheel.
 */
internal enum class RadialMouseZone {
    CENTER_MOVE,
    SCROLL_TOP,
    LEFT_BUTTON,
    RIGHT_BUTTON,
    MIDDLE_BUTTON,
    OUTSIDE,
}

internal object RadialMouseHitTest {
    /**
     * Classifies a local offset `(dx, dy)` relative to wheel center `(0, 0)` into one of the
     * 5 Wujie radial mouse zones (`CENTER_MOVE`, `SCROLL_TOP`, `LEFT_BUTTON`, `RIGHT_BUTTON`,
     * `MIDDLE_BUTTON`) or `OUTSIDE`.
     */
    fun hitZone(
        dx: Float,
        dy: Float,
        centerRadiusPx: Float,
        outerRadiusPx: Float,
    ): RadialMouseZone {
        val dist = hypot(dx, dy)
        if (!dist.isFinite() || dist > outerRadiusPx) return RadialMouseZone.OUTSIDE
        if (dist <= centerRadiusPx) return RadialMouseZone.CENTER_MOVE

        // Angle in degrees [0, 360): 0 = right (+X), 90 = down (+Y), 180 = left (-X), 270 = up (-Y)
        var deg = (atan2(dy.toDouble(), dx.toDouble()) * 180.0 / PI).toFloat()
        if (deg < 0f) deg += 360f

        return when {
            deg in 225f..315f -> RadialMouseZone.SCROLL_TOP
            deg in 135f..225f -> RadialMouseZone.LEFT_BUTTON
            deg in 45f..135f -> RadialMouseZone.MIDDLE_BUTTON
            else -> RadialMouseZone.RIGHT_BUTTON
        }
    }
}

/**
 * Wujie Remote (`无界趣连`) & UU Remote-style Floating Mouse Button + Radial Virtual Mouse Wheel:
 *
 * - **Collapsed**: Subtle frosted grey circular mouse button draggable anywhere on screen.
 * - **Expanded**: Frosted translucent 4-petal radial mouse wheel (`滚动 / 左键 / 右键 / 中键`)
 *   with a central 4-way drag handle (`✛`) and top-right collapse `×` button:
 *   - Dragging `✛` glides the wheel alongside the jet-black arrow cursor at 1:1 precision
 *     without your thumb blocking the pointer tip.
 *   - Pressing `左键` / `右键` / `中键` fires synced clicks; holding & dragging `左键` performs
 *     single-thumb window drag / text selection.
 *   - Dragging vertically on `滚动` streams smooth wheel notches (tap top/bottom for single ticks).
 */
@Composable
fun RadialVirtualMouseOverlay(
    containerWidthPx: Float,
    containerHeightPx: Float,
    rightSidebarWidthPx: Float,
    touchSettings: TouchSettings,
    getCursorScreenPos: () -> Pair<Float, Float>,
    onMoveCursorByScreenDelta: (dxPx: Float, dyPx: Float) -> Pair<Float, Float>,
    onSendMouseButton: (FfiMouseButton, Boolean) -> Unit,
    onSendMouseWheel: (Short, Short) -> Unit,
    modifier: Modifier = Modifier,
) {
    val density = LocalDensity.current
    val haptic = LocalHapticFeedback.current

    val collapsedSizeDp = 46.dp
    val wheelSizeDp = 176.dp
    val closeBtnSizeDp = 28.dp
    val collapsedSizePx = with(density) { collapsedSizeDp.toPx() }
    val wheelSizePx = with(density) { wheelSizeDp.toPx() }
    val wheelRadiusPx = wheelSizePx * 0.5f
    val centerRadiusPx = with(density) { 30.dp.toPx() }
    val marginPx = with(density) { 12.dp.toPx() }
    val cursorLeadOffsetPx = with(density) { 26.dp.toPx() }
    val leftDragSlopPx = with(density) { 10.dp.toPx() }
    val scrollStepPx = with(density) { 14.dp.toPx() }

    val safeMaxX = (containerWidthPx - rightSidebarWidthPx - marginPx).coerceAtLeast(marginPx + collapsedSizePx)
    val safeMaxY = (containerHeightPx - marginPx).coerceAtLeast(marginPx + collapsedSizePx)

    var expanded by remember { mutableStateOf(false) }
    var lastInteractMs by remember { mutableLongStateOf(System.currentTimeMillis()) }
    var dimmed by remember { mutableStateOf(false) }
    var activeZone by remember { mutableStateOf(RadialMouseZone.OUTSIDE) }

    // Track collapsed floating button position (default: right-middle area just like Screenshot 3)
    var collapsedPos by remember {
        mutableStateOf(
            Offset(
                x = (safeMaxX - collapsedSizePx - with(density) { 16.dp.toPx() }).coerceAtLeast(marginPx),
                y = (containerHeightPx * 0.50f - collapsedSizePx * 0.5f).coerceAtLeast(marginPx),
            )
        )
    }

    // Track expanded radial wheel top-left position
    var wheelTopLeft by remember {
        mutableStateOf(
            Offset(
                x = (containerWidthPx * 0.55f).coerceIn(marginPx, (safeMaxX - wheelSizePx).coerceAtLeast(marginPx)),
                y = (containerHeightPx * 0.38f).coerceIn(marginPx, (safeMaxY - wheelSizePx).coerceAtLeast(marginPx)),
            )
        )
    }

    // Track any currently pressed mouse buttons so dispose/collapse always releases cleanly
    var heldButton by remember { mutableStateOf<FfiMouseButton?>(null) }

    fun releaseHeldButton() {
        heldButton?.let { btn ->
            heldButton = null
            onSendMouseButton(btn, false)
        }
    }

    DisposableEffect(Unit) {
        onDispose {
            releaseHeldButton()
        }
    }

    LaunchedEffect(containerWidthPx, containerHeightPx, rightSidebarWidthPx) {
        collapsedPos = Offset(
            x = collapsedPos.x.coerceIn(marginPx, (safeMaxX - collapsedSizePx).coerceAtLeast(marginPx)),
            y = collapsedPos.y.coerceIn(marginPx, (safeMaxY - collapsedSizePx).coerceAtLeast(marginPx)),
        )
        wheelTopLeft = Offset(
            x = wheelTopLeft.x.coerceIn(marginPx, (safeMaxX - wheelSizePx).coerceAtLeast(marginPx)),
            y = wheelTopLeft.y.coerceIn(marginPx, (safeMaxY - wheelSizePx).coerceAtLeast(marginPx)),
        )
    }

    LaunchedEffect(lastInteractMs, expanded) {
        dimmed = false
        delay(2600L)
        dimmed = true
    }

    val idleAlpha by animateFloatAsState(
        targetValue = when {
            activeZone != RadialMouseZone.OUTSIDE -> 0.98f
            expanded -> if (dimmed) 0.72f else 0.94f
            else -> if (dimmed) 0.52f else 0.92f
        },
        label = "radial_mouse_alpha",
    )

    Box(modifier = modifier.fillMaxSize()) {
        if (!expanded) {
            // Collapsed translucent mouse icon (exact Wujie Screenshot 3 / UU Screenshot 2)
            Box(
                modifier = Modifier
                    .offset { IntOffset(collapsedPos.x.roundToInt(), collapsedPos.y.roundToInt()) }
                    .size(collapsedSizeDp)
                    .alpha(idleAlpha)
                    .clip(CircleShape)
                    .background(Color(0xB8565E6B))
                    .border(1.dp, Color.White.copy(alpha = 0.28f), CircleShape)
                    .semantics { contentDescription = "VirtualMouseToggle" }
                    .pointerInput(containerWidthPx, containerHeightPx, rightSidebarWidthPx) {
                        detectTapGestures(
                            onTap = {
                                lastInteractMs = System.currentTimeMillis()
                                haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                // Place expanded wheel smoothly beside the active cursor arrow (Screenshot 5!)
                                val (cx, cy) = getCursorScreenPos()
                                val targetX = (cx + cursorLeadOffsetPx)
                                    .coerceIn(marginPx, (safeMaxX - wheelSizePx).coerceAtLeast(marginPx))
                                val targetY = (cy + cursorLeadOffsetPx * 0.5f)
                                    .coerceIn(marginPx, (safeMaxY - wheelSizePx).coerceAtLeast(marginPx))
                                wheelTopLeft = Offset(targetX, targetY)
                                expanded = true
                            }
                        )
                    }
                    .pointerInput(containerWidthPx, containerHeightPx, rightSidebarWidthPx) {
                        detectDragGestures(
                            onDragStart = { lastInteractMs = System.currentTimeMillis() },
                            onDrag = { change, dragAmount ->
                                change.consume()
                                lastInteractMs = System.currentTimeMillis()
                                collapsedPos = Offset(
                                    x = (collapsedPos.x + dragAmount.x)
                                        .coerceIn(marginPx, (safeMaxX - collapsedSizePx).coerceAtLeast(marginPx)),
                                    y = (collapsedPos.y + dragAmount.y)
                                        .coerceIn(marginPx, (safeMaxY - collapsedSizePx).coerceAtLeast(marginPx)),
                                )
                            }
                        )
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
            // Expanded Wujie-style Radial Virtual Mouse Wheel (exact Screenshot 5!)
            Box(
                modifier = Modifier
                    .offset { IntOffset(wheelTopLeft.x.roundToInt(), wheelTopLeft.y.roundToInt()) }
                    .size(wheelSizeDp)
                    .alpha(idleAlpha)
                    .semantics { contentDescription = "RadialVirtualMouseWheel" },
            ) {
                // Interactive 5-zone Canvas (4 outer petals + center ✛ handle)
                Canvas(
                    modifier = Modifier
                        .fillMaxSize()
                        .pointerInput(containerWidthPx, containerHeightPx, rightSidebarWidthPx, touchSettings) {
                            awaitEachGesture {
                                val down = awaitFirstDown(requireUnconsumed = true)
                                val zone = RadialMouseHitTest.hitZone(
                                    dx = down.position.x - wheelRadiusPx,
                                    dy = down.position.y - wheelRadiusPx,
                                    centerRadiusPx = centerRadiusPx,
                                    outerRadiusPx = wheelRadiusPx,
                                )
                                if (zone == RadialMouseZone.OUTSIDE) {
                                    // Do NOT consume touches outside the circular rim — pass straight to desktop!
                                    return@awaitEachGesture
                                }

                                down.consume()
                                lastInteractMs = System.currentTimeMillis()
                                activeZone = zone

                                when (zone) {
                                    RadialMouseZone.LEFT_BUTTON -> {
                                        haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                        heldButton = FfiMouseButton.LEFT
                                        onSendMouseButton(FfiMouseButton.LEFT, true)
                                    }
                                    RadialMouseZone.RIGHT_BUTTON -> {
                                        haptic.performHapticFeedback(HapticFeedbackType.LongPress)
                                        heldButton = FfiMouseButton.RIGHT
                                        onSendMouseButton(FfiMouseButton.RIGHT, true)
                                    }
                                    RadialMouseZone.MIDDLE_BUTTON -> {
                                        haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                        heldButton = FfiMouseButton.MIDDLE
                                        onSendMouseButton(FfiMouseButton.MIDDLE, true)
                                    }
                                    RadialMouseZone.CENTER_MOVE,
                                    RadialMouseZone.SCROLL_TOP -> Unit
                                    RadialMouseZone.OUTSIDE -> return@awaitEachGesture
                                }

                                var totalDragDist = 0f
                                var scrollAccum = 0f
                                var didScrollDrag = false

                                try {
                                    while (true) {
                                        val event = awaitPointerEvent()
                                        val change = event.changes.firstOrNull { it.id == down.id }
                                            ?: event.changes.firstOrNull()
                                            ?: break

                                        if (!change.pressed) {
                                            change.consume()
                                            // If user tapped `滚动` without dragging, emit a crisp single scroll notch
                                            if (zone == RadialMouseZone.SCROLL_TOP && !didScrollDrag) {
                                                val localY = change.position.y
                                                val notch: Short = if (localY < wheelRadiusPx * 0.45f) 120 else -120
                                                onSendMouseWheel(0, notch)
                                            }
                                            break
                                        }

                                        val delta = change.positionChange()
                                        if (delta != Offset.Zero) {
                                            change.consume()
                                            lastInteractMs = System.currentTimeMillis()
                                            totalDragDist += hypot(delta.x, delta.y)

                                            when (zone) {
                                                RadialMouseZone.CENTER_MOVE -> {
                                                    val sens = touchSettings.pointerSensitivity
                                                    val (nextCx, nextCy) = onMoveCursorByScreenDelta(
                                                        delta.x * sens,
                                                        delta.y * sens,
                                                    )
                                                    // Keep the wheel smoothly tracking right beside the cursor arrow tip!
                                                    wheelTopLeft = Offset(
                                                        x = (nextCx + cursorLeadOffsetPx).coerceIn(
                                                            marginPx,
                                                            (safeMaxX - wheelSizePx).coerceAtLeast(marginPx),
                                                        ),
                                                        y = (nextCy + cursorLeadOffsetPx * 0.4f).coerceIn(
                                                            marginPx,
                                                            (safeMaxY - wheelSizePx).coerceAtLeast(marginPx),
                                                        ),
                                                    )
                                                }

                                                RadialMouseZone.LEFT_BUTTON -> {
                                                    // Single-thumb left-drag: holding 左键 and sliding > 10dp drags the cursor!
                                                    if (totalDragDist > leftDragSlopPx) {
                                                        val sens = touchSettings.pointerSensitivity
                                                        val (nextCx, nextCy) = onMoveCursorByScreenDelta(
                                                            delta.x * sens,
                                                            delta.y * sens,
                                                        )
                                                        wheelTopLeft = Offset(
                                                            x = (nextCx + cursorLeadOffsetPx).coerceIn(
                                                                marginPx,
                                                                (safeMaxX - wheelSizePx).coerceAtLeast(marginPx),
                                                            ),
                                                            y = (nextCy + cursorLeadOffsetPx * 0.4f).coerceIn(
                                                                marginPx,
                                                                (safeMaxY - wheelSizePx).coerceAtLeast(marginPx),
                                                            ),
                                                        )
                                                    }
                                                }

                                                RadialMouseZone.SCROLL_TOP -> {
                                                    val dir = if (touchSettings.naturalScroll) 1f else -1f
                                                    scrollAccum += delta.y * dir * touchSettings.scrollSpeed
                                                    val notches = (scrollAccum / scrollStepPx).toInt()
                                                    if (notches != 0) {
                                                        didScrollDrag = true
                                                        scrollAccum -= notches * scrollStepPx
                                                        val wheelDy = (notches * 90).coerceIn(-600, 600).toShort()
                                                        onSendMouseWheel(0, wheelDy)
                                                    }
                                                }

                                                RadialMouseZone.RIGHT_BUTTON,
                                                RadialMouseZone.MIDDLE_BUTTON,
                                                RadialMouseZone.OUTSIDE -> Unit
                                            }
                                        }
                                    }
                                } finally {
                                    releaseHeldButton()
                                    activeZone = RadialMouseZone.OUTSIDE
                                }
                            }
                        },
                ) {
                    val strokeW = (wheelRadiusPx - centerRadiusPx) * 0.86f
                    val arcMidR = centerRadiusPx + strokeW * 0.56f
                    val topLeftArc = Offset(wheelRadiusPx - arcMidR, wheelRadiusPx - arcMidR)
                    val arcSize = Size(arcMidR * 2f, arcMidR * 2f)

                    val normalPetal = Color(0xA6757D8A)
                    val pressedPetal = Color(0xDD2563EB)

                    // Top petal: 滚动 (229°..311°)
                    drawArc(
                        color = if (activeZone == RadialMouseZone.SCROLL_TOP) pressedPetal else normalPetal,
                        startAngle = 229f,
                        sweepAngle = 82f,
                        useCenter = false,
                        topLeft = topLeftArc,
                        size = arcSize,
                        style = Stroke(width = strokeW, cap = StrokeCap.Butt),
                    )
                    // Right petal: 右键 (319°..41°)
                    drawArc(
                        color = if (activeZone == RadialMouseZone.RIGHT_BUTTON) pressedPetal else normalPetal,
                        startAngle = 319f,
                        sweepAngle = 82f,
                        useCenter = false,
                        topLeft = topLeftArc,
                        size = arcSize,
                        style = Stroke(width = strokeW, cap = StrokeCap.Butt),
                    )
                    // Bottom petal: 中键 (49°..131°)
                    drawArc(
                        color = if (activeZone == RadialMouseZone.MIDDLE_BUTTON) pressedPetal else normalPetal,
                        startAngle = 49f,
                        sweepAngle = 82f,
                        useCenter = false,
                        topLeft = topLeftArc,
                        size = arcSize,
                        style = Stroke(width = strokeW, cap = StrokeCap.Butt),
                    )
                    // Left petal: 左键 (139°..221°)
                    drawArc(
                        color = if (activeZone == RadialMouseZone.LEFT_BUTTON) pressedPetal else normalPetal,
                        startAngle = 139f,
                        sweepAngle = 82f,
                        useCenter = false,
                        topLeft = topLeftArc,
                        size = arcSize,
                        style = Stroke(width = strokeW, cap = StrokeCap.Butt),
                    )

                    // Center ✛ circular handle
                    drawCircle(
                        color = if (activeZone == RadialMouseZone.CENTER_MOVE) pressedPetal else Color(0xC2656D7A),
                        radius = centerRadiusPx * 0.90f,
                        center = Offset(wheelRadiusPx, wheelRadiusPx),
                    )
                    drawCircle(
                        color = Color.White.copy(alpha = 0.25f),
                        radius = centerRadiusPx * 0.90f,
                        center = Offset(wheelRadiusPx, wheelRadiusPx),
                        style = Stroke(width = 1.dp.toPx()),
                    )
                }

                // Crisp white Chinese petal labels matching Screenshot 5
                Text(
                    text = "滚动",
                    color = Color.White,
                    fontSize = 13.sp,
                    fontWeight = FontWeight.Medium,
                    modifier = Modifier
                        .align(Alignment.TopCenter)
                        .offset(y = 18.dp),
                )
                Text(
                    text = "中键",
                    color = Color.White,
                    fontSize = 13.sp,
                    fontWeight = FontWeight.Medium,
                    modifier = Modifier
                        .align(Alignment.BottomCenter)
                        .offset(y = (-18).dp),
                )
                Text(
                    text = "左\n键",
                    color = Color.White,
                    fontSize = 12.5.sp,
                    lineHeight = 14.sp,
                    fontWeight = FontWeight.Medium,
                    modifier = Modifier
                        .align(Alignment.CenterStart)
                        .offset(x = 20.dp),
                )
                Text(
                    text = "右\n键",
                    color = Color.White,
                    fontSize = 12.5.sp,
                    lineHeight = 14.sp,
                    fontWeight = FontWeight.Medium,
                    modifier = Modifier
                        .align(Alignment.CenterEnd)
                        .offset(x = (-20).dp),
                )

                // Center ✛ icon
                Icon(
                    imageVector = Icons.Default.OpenWith,
                    contentDescription = "拖动鼠标",
                    tint = Color.White,
                    modifier = Modifier
                        .align(Alignment.Center)
                        .size(26.dp),
                )

                // Top-right mini `×` collapse badge (exact Screenshot 5!)
                Box(
                    modifier = Modifier
                        .align(Alignment.TopEnd)
                        .offset(x = (-6).dp, y = 4.dp)
                        .size(closeBtnSizeDp)
                        .clip(CircleShape)
                        .background(Color(0xD8646C78))
                        .border(1.dp, Color.White.copy(alpha = 0.35f), CircleShape)
                        .clickable {
                            releaseHeldButton()
                            expanded = false
                            lastInteractMs = System.currentTimeMillis()
                        },
                    contentAlignment = Alignment.Center,
                ) {
                    Icon(
                        imageVector = Icons.Default.Close,
                        contentDescription = "收起虚拟鼠标",
                        tint = Color.White,
                        modifier = Modifier.size(16.dp),
                    )
                }
            }
        }
    }
}
