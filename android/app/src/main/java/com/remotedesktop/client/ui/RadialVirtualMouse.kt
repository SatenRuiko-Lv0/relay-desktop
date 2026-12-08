package com.remotedesktop.client.ui

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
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
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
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
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.LayoutCoordinates
import androidx.compose.ui.layout.onGloballyPositioned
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
}

/** Pure hit-testing zones for the UU Remote-style (`网易 UU 远程`) Skeuomorphic Physical Mouse. */
internal enum class ClassicMouseZone {
    LEFT_BUTTON,
    RIGHT_BUTTON,
    SCROLL_WHEEL,
    PALM_MOVE,
    OUTSIDE,
}

internal object ClassicMouseHitTest {
    fun hitZone(
        x: Float,
        y: Float,
        width: Float,
        height: Float,
    ): ClassicMouseZone {
        if (!x.isFinite() || !y.isFinite() || width <= 0f || height <= 0f) return ClassicMouseZone.OUTSIDE
        if (x < 0f || x > width || y < 0f || y > height) return ClassicMouseZone.OUTSIDE

        val splitY = height * 0.56f
        val wheelHalfW = width * 0.16f
        val wheelTop = height * 0.12f
        val wheelBottom = height * 0.48f
        val centerX = width * 0.5f

        if (x in (centerX - wheelHalfW)..(centerX + wheelHalfW) && y in wheelTop..wheelBottom) {
            return ClassicMouseZone.SCROLL_WHEEL
        }
        if (y <= splitY) {
            return if (x < centerX) ClassicMouseZone.LEFT_BUTTON else ClassicMouseZone.RIGHT_BUTTON
        }
        return ClassicMouseZone.PALM_MOVE
    }
}

/**
 * Dual-style Virtual Mouse Overlay modeled directly after **无界趣连** & **网易 UU 远程**:
 *
 * - **All drag tracking uses `LayoutCoordinates.localToRoot()`**, completely eliminating the
 *   Jetpack Compose self-offset coordinate feedback loop (zero jitter, zero bounce, 1:1 thumb lock!).
 * - **Style 1 — `RADIAL`（无界趣连五区轮盘）**:
 *   - Collapsed: translucent circular mouse icon (draggable anywhere, tap to expand).
 *   - Expanded: frosted 5-zone radial wheel (`滚动 / 左键 / 右键 / 中键 / ✛`) with sky-blue press
 *     glow, 1:1 thumb-locked dragging, single-thumb left-drag (hold `左键` + slide >10dp), smooth
 *     wheel scrolling, and top-right `×` collapse button.
 * - **Style 2 — `CLASSIC`（网易 UU 远程拟物实体鼠标）**:
 *   - Collapsed: crisp white pill mouse icon on the edge (draggable anywhere, tap to expand).
 *   - Expanded: translucent light-slate rounded physical mouse (`左键 / 右键 / 中间滚轮 / 底部蓝亮移动区`)
 *     able to hang partially into the black bars so bottom taskbar & corner `[×]` buttons are always reachable.
 * - **Left Black-Bar Dual-Thumb Trigger Buttons（无界趣连同款）**:
 *   - When expanded (and `showLeftMouseButtons == true`), shows crisp `右键` (upper) & `左键` (lower)
 *     triggers in the **left black bar** with independent multi-touch: hold `左键` with your left thumb
 *     while gliding the cursor with your right thumb to highlight text or drag windows effortlessly!
 */
@Composable
fun RadialVirtualMouseOverlay(
    containerWidthPx: Float,
    containerHeightPx: Float,
    rightSidebarWidthPx: Float,
    style: VirtualMouseStyle,
    showLeftMouseButtons: Boolean,
    showLeftTelemetry: Boolean,
    touchSettings: TouchSettings,
    expanded: Boolean,
    onExpandedChange: (Boolean) -> Unit,
    onAnyButtonPressedChange: (Boolean) -> Unit,
    getCursorScreenPos: () -> Pair<Float, Float>,
    onMoveCursorByScreenDelta: (dxPx: Float, dyPx: Float) -> Pair<Float, Float>,
    onSendMouseButton: (FfiMouseButton, Boolean) -> Unit,
    onSendMouseWheel: (Short, Short) -> Unit,
    modifier: Modifier = Modifier,
) {
    val density = LocalDensity.current
    val haptic = LocalHapticFeedback.current

    val collapsedSizeDp = 46.dp
    val collapsedSizePx = with(density) { collapsedSizeDp.toPx() }
    val wheelSizeDp = 172.dp
    val wheelSizePx = with(density) { wheelSizeDp.toPx() }
    val wheelRadiusPx = wheelSizePx * 0.5f
    val wheelCenterRadiusPx = with(density) { 29.dp.toPx() }

    val classicWdp = 86.dp
    val classicHdp = 122.dp
    val classicWpx = with(density) { classicWdp.toPx() }
    val classicHpx = with(density) { classicHdp.toPx() }

    val closeBtnSizeDp = 26.dp
    val marginPx = with(density) { 8.dp.toPx() }
    val tapSlopPx = with(density) { 8.dp.toPx() }
    val leftDragSlopPx = with(density) { 10.dp.toPx() }
    val scrollStepPx = with(density) { 14.dp.toPx() }

    // Allow widgets to hang partially into the right/bottom black bars (like UU Remote 8s/14s)
    // so every single corner pixel of the Windows desktop (taskbar, tray clock, top-right X) is reachable!
    val safeRightEdge = (containerWidthPx - rightSidebarWidthPx).coerceAtLeast(collapsedSizePx + marginPx)
    val safeBottomEdge = containerHeightPx.coerceAtLeast(collapsedSizePx + marginPx)

    // Cursor sits cleanly at top-left outside the virtual mouse so your thumb never blocks the tip!
    val radialLeadX = with(density) { 14.dp.toPx() }
    val radialLeadY = with(density) { 10.dp.toPx() }
    val classicLeadX = with(density) { 10.dp.toPx() }
    val classicLeadY = with(density) { 8.dp.toPx() }

    var lastInteractMs by remember { mutableLongStateOf(System.currentTimeMillis()) }
    var dimmed by remember { mutableStateOf(false) }

    var activeRadialZone by remember { mutableStateOf(RadialMouseZone.OUTSIDE) }
    var activeClassicZone by remember { mutableStateOf(ClassicMouseZone.OUTSIDE) }
    var leftBarLeftHeld by remember { mutableStateOf(false) }
    var leftBarRightHeld by remember { mutableStateOf(false) }
    var widgetHeldButton by remember { mutableStateOf<FfiMouseButton?>(null) }

    // Ref-counted physical mouse button dispatcher so left-bar & widget buttons never fight or stick
    val heldSources = remember { mutableMapOf<String, FfiMouseButton>() }
    fun setSourceButton(source: String, button: FfiMouseButton?) {
        val prev = heldSources.remove(source)
        if (prev != null && !heldSources.values.contains(prev)) {
            onSendMouseButton(prev, false)
        }
        if (button != null) {
            val alreadyDown = heldSources.values.contains(button)
            heldSources[source] = button
            if (!alreadyDown) {
                onSendMouseButton(button, true)
            }
        }
        onAnyButtonPressedChange(heldSources.isNotEmpty())
    }

    fun releaseAllButtons() {
        val toRelease = heldSources.values.toSet()
        heldSources.clear()
        widgetHeldButton = null
        leftBarLeftHeld = false
        leftBarRightHeld = false
        for (btn in toRelease) {
            onSendMouseButton(btn, false)
        }
        onAnyButtonPressedChange(false)
    }

    DisposableEffect(Unit) {
        onDispose { releaseAllButtons() }
    }

    LaunchedEffect(expanded, style) {
        if (!expanded) {
            releaseAllButtons()
            activeRadialZone = RadialMouseZone.OUTSIDE
            activeClassicZone = ClassicMouseZone.OUTSIDE
        }
    }

    var collapsedPos by remember {
        mutableStateOf(
            Offset(
                x = (safeRightEdge - collapsedSizePx - with(density) { 12.dp.toPx() }).coerceAtLeast(marginPx),
                y = (containerHeightPx * 0.50f - collapsedSizePx * 0.5f).coerceAtLeast(marginPx),
            )
        )
    }
    var wheelTopLeft by remember {
        mutableStateOf(
            Offset(
                x = (containerWidthPx * 0.55f).coerceIn(marginPx, (safeRightEdge - wheelSizePx).coerceAtLeast(marginPx)),
                y = (containerHeightPx * 0.40f).coerceIn(marginPx, (safeBottomEdge - wheelSizePx).coerceAtLeast(marginPx)),
            )
        )
    }
    var classicTopLeft by remember {
        mutableStateOf(
            Offset(
                x = (containerWidthPx * 0.55f).coerceIn(marginPx, (safeRightEdge - classicWpx).coerceAtLeast(marginPx)),
                y = (containerHeightPx * 0.44f).coerceIn(marginPx, (safeBottomEdge - classicHpx).coerceAtLeast(marginPx)),
            )
        )
    }

    fun clampWheel(x: Float, y: Float): Offset = Offset(
        x = x.coerceIn(-wheelRadiusPx * 0.25f, (safeRightEdge - wheelSizePx * 0.72f).coerceAtLeast(marginPx)),
        y = y.coerceIn(-wheelRadiusPx * 0.15f, (safeBottomEdge - wheelSizePx * 0.72f).coerceAtLeast(marginPx)),
    )

    fun clampClassic(x: Float, y: Float): Offset = Offset(
        x = x.coerceIn(-classicWpx * 0.15f, (safeRightEdge - classicWpx * 0.65f).coerceAtLeast(marginPx)),
        y = y.coerceIn(marginPx, (safeBottomEdge - classicHpx * 0.72f).coerceAtLeast(marginPx)),
    )

    LaunchedEffect(containerWidthPx, containerHeightPx, rightSidebarWidthPx) {
        collapsedPos = Offset(
            x = collapsedPos.x.coerceIn(marginPx, (safeRightEdge - collapsedSizePx - 4f).coerceAtLeast(marginPx)),
            y = collapsedPos.y.coerceIn(marginPx, (safeBottomEdge - collapsedSizePx - marginPx).coerceAtLeast(marginPx)),
        )
        wheelTopLeft = clampWheel(wheelTopLeft.x, wheelTopLeft.y)
        classicTopLeft = clampClassic(classicTopLeft.x, classicTopLeft.y)
    }

    val isInteracting = activeRadialZone != RadialMouseZone.OUTSIDE ||
        activeClassicZone != ClassicMouseZone.OUTSIDE ||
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

    Box(modifier = modifier.fillMaxSize()) {
        // Wujie-style Left Black-Bar Dual-Thumb `右键 / 左键` quick triggers (appear when mouse expanded!)
        AnimatedVisibility(
            visible = expanded && showLeftMouseButtons,
            enter = fadeIn(),
            exit = fadeOut(),
            modifier = Modifier
                .align(if (showLeftTelemetry) Alignment.BottomStart else Alignment.CenterStart)
                .padding(
                    start = 6.dp,
                    bottom = if (showLeftTelemetry) 22.dp else 0.dp,
                ),
        ) {
            Column(
                modifier = Modifier.width(52.dp),
                horizontalAlignment = Alignment.CenterHorizontally,
                verticalArrangement = Arrangement.spacedBy(if (showLeftTelemetry) 18.dp else 44.dp),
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
            // Collapsed floating mouse toggle — jitter-free localToRoot drag + crisp tap to expand!
            var toggleCoords by remember { mutableStateOf<LayoutCoordinates?>(null) }
            val isClassic = style == VirtualMouseStyle.CLASSIC
            Box(
                modifier = Modifier
                    .offset { IntOffset(collapsedPos.x.roundToInt(), collapsedPos.y.roundToInt()) }
                    .size(if (isClassic) 38.dp else collapsedSizeDp, if (isClassic) 46.dp else collapsedSizeDp)
                    .onGloballyPositioned { toggleCoords = it }
                    .alpha(idleAlpha)
                    .clip(if (isClassic) RoundedCornerShape(18.dp) else CircleShape)
                    .background(if (isClassic) Color(0xE6F1F5F9) else Color(0xBD545C68))
                    .border(
                        1.dp,
                        if (isClassic) Color(0xFF94A3B8) else Color.White.copy(alpha = 0.28f),
                        if (isClassic) RoundedCornerShape(18.dp) else CircleShape,
                    )
                    .semantics { contentDescription = "VirtualMouseToggle" }
                    .pointerInput(containerWidthPx, containerHeightPx, rightSidebarWidthPx, style) {
                        awaitEachGesture {
                            val down = awaitFirstDown(requireUnconsumed = true)
                            down.consume()
                            lastInteractMs = System.currentTimeMillis()
                            var prevRoot = toggleCoords?.localToRoot(down.position)
                                ?: (collapsedPos + down.position)
                            var totalMoved = 0f
                            while (true) {
                                val ev = awaitPointerEvent()
                                val ch = ev.changes.firstOrNull { it.id == down.id } ?: break
                                if (!ch.pressed) {
                                    ch.consume()
                                    if (totalMoved <= tapSlopPx) {
                                        haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                        val (cx, cy) = getCursorScreenPos()
                                        wheelTopLeft = clampWheel(cx + radialLeadX, cy + radialLeadY)
                                        classicTopLeft = clampClassic(cx + classicLeadX, cy + classicLeadY)
                                        onExpandedChange(true)
                                    }
                                    break
                                }
                                val curRoot = toggleCoords?.localToRoot(ch.position)
                                    ?: (collapsedPos + ch.position)
                                val delta = curRoot - prevRoot
                                if (delta != Offset.Zero) {
                                    ch.consume()
                                    prevRoot = curRoot
                                    totalMoved += hypot(delta.x, delta.y)
                                    if (totalMoved > tapSlopPx) {
                                        lastInteractMs = System.currentTimeMillis()
                                        collapsedPos = Offset(
                                            x = (collapsedPos.x + delta.x).coerceIn(
                                                marginPx,
                                                (safeRightEdge - collapsedSizePx - 4f).coerceAtLeast(marginPx),
                                            ),
                                            y = (collapsedPos.y + delta.y).coerceIn(
                                                marginPx,
                                                (safeBottomEdge - collapsedSizePx - marginPx).coerceAtLeast(marginPx),
                                            ),
                                        )
                                    }
                                }
                            }
                        }
                    },
                contentAlignment = Alignment.Center,
            ) {
                Icon(
                    imageVector = Icons.Default.Mouse,
                    contentDescription = "虚拟鼠标",
                    tint = if (isClassic) Color(0xFF1E293B) else Color.White,
                    modifier = Modifier.size(if (isClassic) 20.dp else 22.dp),
                )
            }
        } else if (style == VirtualMouseStyle.RADIAL) {
            // ── Style 1: 无界趣连 Five-Zone Frosted Radial Mouse Wheel ──
            var wheelCoords by remember { mutableStateOf<LayoutCoordinates?>(null) }
            Box(
                modifier = Modifier
                    .offset { IntOffset(wheelTopLeft.x.roundToInt(), wheelTopLeft.y.roundToInt()) }
                    .size(wheelSizeDp)
                    .alpha(idleAlpha)
                    .semantics { contentDescription = "RadialVirtualMouseWheel" },
            ) {
                Canvas(
                    modifier = Modifier
                        .fillMaxSize()
                        .onGloballyPositioned { wheelCoords = it }
                        .pointerInput(containerWidthPx, containerHeightPx, rightSidebarWidthPx, touchSettings) {
                            awaitEachGesture {
                                val down = awaitFirstDown(requireUnconsumed = true)
                                val zone = RadialMouseHitTest.hitZone(
                                    dx = down.position.x - wheelRadiusPx,
                                    dy = down.position.y - wheelRadiusPx,
                                    centerRadiusPx = wheelCenterRadiusPx,
                                    outerRadiusPx = wheelRadiusPx,
                                )
                                if (zone == RadialMouseZone.OUTSIDE) {
                                    // Pass touches outside the circular wheel directly to desktop
                                    return@awaitEachGesture
                                }

                                down.consume()
                                lastInteractMs = System.currentTimeMillis()
                                activeRadialZone = zone

                                when (zone) {
                                    RadialMouseZone.LEFT_BUTTON -> {
                                        haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                        widgetHeldButton = FfiMouseButton.LEFT
                                        setSourceButton("widget", FfiMouseButton.LEFT)
                                    }
                                    RadialMouseZone.RIGHT_BUTTON -> {
                                        haptic.performHapticFeedback(HapticFeedbackType.LongPress)
                                        widgetHeldButton = FfiMouseButton.RIGHT
                                        setSourceButton("widget", FfiMouseButton.RIGHT)
                                    }
                                    RadialMouseZone.MIDDLE_BUTTON -> {
                                        haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                        widgetHeldButton = FfiMouseButton.MIDDLE
                                        setSourceButton("widget", FfiMouseButton.MIDDLE)
                                    }
                                    else -> Unit
                                }

                                // Root-window coordinates prevent ANY self-offset oscillation feedback loop!
                                var prevRoot = wheelCoords?.localToRoot(down.position)
                                    ?: (wheelTopLeft + down.position)
                                var totalDragDist = 0f
                                var scrollAccum = 0f
                                var didScrollDrag = false

                                try {
                                    while (true) {
                                        val event = awaitPointerEvent()
                                        val change = event.changes.firstOrNull { it.id == down.id }
                                            ?: break

                                        if (!change.pressed) {
                                            change.consume()
                                            if (zone == RadialMouseZone.SCROLL_TOP && !didScrollDrag) {
                                                val notch: Short = if (change.position.y < wheelRadiusPx * 0.45f) 120 else -120
                                                onSendMouseWheel(0, notch)
                                            }
                                            break
                                        }

                                        val curRoot = wheelCoords?.localToRoot(change.position)
                                            ?: (wheelTopLeft + change.position)
                                        val delta = curRoot - prevRoot
                                        if (delta != Offset.Zero) {
                                            change.consume()
                                            prevRoot = curRoot
                                            lastInteractMs = System.currentTimeMillis()
                                            totalDragDist += hypot(delta.x, delta.y)

                                            when (zone) {
                                                RadialMouseZone.CENTER_MOVE -> {
                                                    // True 1:1 thumb-locked cursor + wheel gliding (zero lag, zero drift!)
                                                    val (nextCx, nextCy) = onMoveCursorByScreenDelta(delta.x, delta.y)
                                                    wheelTopLeft = clampWheel(nextCx + radialLeadX, nextCy + radialLeadY)
                                                }

                                                RadialMouseZone.LEFT_BUTTON -> {
                                                    // Single-thumb left-drag: hold 左键 & slide > 10dp
                                                    if (totalDragDist > leftDragSlopPx) {
                                                        val (nextCx, nextCy) = onMoveCursorByScreenDelta(delta.x, delta.y)
                                                        wheelTopLeft = clampWheel(nextCx + radialLeadX, nextCy + radialLeadY)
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

                                                else -> Unit
                                            }
                                        }
                                    }
                                } finally {
                                    widgetHeldButton = null
                                    setSourceButton("widget", null)
                                    activeRadialZone = RadialMouseZone.OUTSIDE
                                }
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
                            onExpandedChange(false)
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
        } else {
            // ── Style 2: 网易 UU 远程 Skeuomorphic Physical Mouse (`8s / 14s / 16s`) ──
            var classicCoords by remember { mutableStateOf<LayoutCoordinates?>(null) }
            Box(
                modifier = Modifier
                    .offset { IntOffset(classicTopLeft.x.roundToInt(), classicTopLeft.y.roundToInt()) }
                    .size(classicWdp + 12.dp, classicHdp + 8.dp)
                    .alpha(idleAlpha)
                    .semantics { contentDescription = "ClassicVirtualMouse" },
            ) {
                Canvas(
                    modifier = Modifier
                        .align(Alignment.BottomStart)
                        .size(classicWdp, classicHdp)
                        .onGloballyPositioned { classicCoords = it }
                        .pointerInput(containerWidthPx, containerHeightPx, rightSidebarWidthPx, touchSettings) {
                            awaitEachGesture {
                                val down = awaitFirstDown(requireUnconsumed = true)
                                val zone = ClassicMouseHitTest.hitZone(
                                    x = down.position.x,
                                    y = down.position.y,
                                    width = classicWpx,
                                    height = classicHpx,
                                )
                                if (zone == ClassicMouseZone.OUTSIDE) return@awaitEachGesture

                                down.consume()
                                lastInteractMs = System.currentTimeMillis()
                                activeClassicZone = zone

                                when (zone) {
                                    ClassicMouseZone.LEFT_BUTTON -> {
                                        haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                        widgetHeldButton = FfiMouseButton.LEFT
                                        setSourceButton("widget", FfiMouseButton.LEFT)
                                    }
                                    ClassicMouseZone.RIGHT_BUTTON -> {
                                        haptic.performHapticFeedback(HapticFeedbackType.LongPress)
                                        widgetHeldButton = FfiMouseButton.RIGHT
                                        setSourceButton("widget", FfiMouseButton.RIGHT)
                                    }
                                    else -> Unit
                                }

                                var prevRoot = classicCoords?.localToRoot(down.position)
                                    ?: (classicTopLeft + down.position)
                                var totalDragDist = 0f
                                var scrollAccum = 0f
                                var didScrollDrag = false

                                try {
                                    while (true) {
                                        val event = awaitPointerEvent()
                                        val change = event.changes.firstOrNull { it.id == down.id }
                                            ?: break
                                        if (!change.pressed) {
                                            change.consume()
                                            // Tap scroll wheel -> Middle click!
                                            if (zone == ClassicMouseZone.SCROLL_WHEEL && !didScrollDrag && totalDragDist <= tapSlopPx) {
                                                onSendMouseButton(FfiMouseButton.MIDDLE, true)
                                                onSendMouseButton(FfiMouseButton.MIDDLE, false)
                                            }
                                            break
                                        }
                                        val curRoot = classicCoords?.localToRoot(change.position)
                                            ?: (classicTopLeft + change.position)
                                        val delta = curRoot - prevRoot
                                        if (delta != Offset.Zero) {
                                            change.consume()
                                            prevRoot = curRoot
                                            lastInteractMs = System.currentTimeMillis()
                                            totalDragDist += hypot(delta.x, delta.y)

                                            when (zone) {
                                                ClassicMouseZone.PALM_MOVE -> {
                                                    val (nextCx, nextCy) = onMoveCursorByScreenDelta(delta.x, delta.y)
                                                    classicTopLeft = clampClassic(nextCx + classicLeadX, nextCy + classicLeadY)
                                                }
                                                ClassicMouseZone.LEFT_BUTTON -> {
                                                    if (totalDragDist > leftDragSlopPx) {
                                                        val (nextCx, nextCy) = onMoveCursorByScreenDelta(delta.x, delta.y)
                                                        classicTopLeft = clampClassic(nextCx + classicLeadX, nextCy + classicLeadY)
                                                    }
                                                }
                                                ClassicMouseZone.SCROLL_WHEEL -> {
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
                                                else -> Unit
                                            }
                                        }
                                    }
                                } finally {
                                    widgetHeldButton = null
                                    setSourceButton("widget", null)
                                    activeClassicZone = ClassicMouseZone.OUTSIDE
                                }
                            }
                        },
                ) {
                    val w = size.width
                    val h = size.height
                    val corner = w * 0.44f
                    val splitY = h * 0.56f
                    val bodyPath = Path().apply {
                        addRoundRect(
                            RoundRect(
                                rect = Rect(0f, 0f, w, h),
                                cornerRadius = CornerRadius(corner, corner),
                            )
                        )
                    }

                    val bodyBase = Color(0xE8EEF2F7)
                    val activeBlue = Color(0xEB93C5FD) // Exact UU Remote soft-blue active highlight (`14.0s`)
                    val lineStroke = Color(0xFF64748B)

                    clipPath(bodyPath) {
                        // Left button top-left quadrant
                        drawRect(
                            color = if (activeClassicZone == ClassicMouseZone.LEFT_BUTTON || leftBarLeftHeld) activeBlue else bodyBase,
                            topLeft = Offset(0f, 0f),
                            size = Size(w * 0.5f, splitY),
                        )
                        // Right button top-right quadrant
                        drawRect(
                            color = if (activeClassicZone == ClassicMouseZone.RIGHT_BUTTON || leftBarRightHeld) activeBlue else bodyBase,
                            topLeft = Offset(w * 0.5f, 0f),
                            size = Size(w * 0.5f, splitY),
                        )
                        // Bottom palm drag zone
                        drawRect(
                            color = if (activeClassicZone == ClassicMouseZone.PALM_MOVE) activeBlue else Color(0xE8E2E8F0),
                            topLeft = Offset(0f, splitY),
                            size = Size(w, h - splitY),
                        )
                        // Divider lines
                        drawLine(lineStroke, Offset(w * 0.5f, 0f), Offset(w * 0.5f, splitY), strokeWidth = 1.2.dp.toPx())
                        drawLine(lineStroke, Offset(0f, splitY), Offset(w, splitY), strokeWidth = 1.2.dp.toPx())
                    }

                    // Outer mouse body outline
                    drawPath(
                        path = bodyPath,
                        color = lineStroke.copy(alpha = 0.85f),
                        style = Stroke(width = 1.4.dp.toPx()),
                    )

                    // Center vertical scroll wheel capsule
                    val wheelW = w * 0.25f
                    val wheelH = h * 0.30f
                    val wheelLeft = (w - wheelW) * 0.5f
                    val wheelTop = h * 0.14f
                    drawRoundRect(
                        color = if (activeClassicZone == ClassicMouseZone.SCROLL_WHEEL) Color(0xFF3B82F6) else Color.White,
                        topLeft = Offset(wheelLeft, wheelTop),
                        size = Size(wheelW, wheelH),
                        cornerRadius = CornerRadius(wheelW * 0.5f, wheelW * 0.5f),
                    )
                    drawRoundRect(
                        color = lineStroke,
                        topLeft = Offset(wheelLeft, wheelTop),
                        size = Size(wheelW, wheelH),
                        cornerRadius = CornerRadius(wheelW * 0.5f, wheelW * 0.5f),
                        style = Stroke(width = 1.2.dp.toPx()),
                    )
                    // Scroll wheel tactile ribs
                    val ribColor = if (activeClassicZone == ClassicMouseZone.SCROLL_WHEEL) Color.White else lineStroke
                    for (frac in listOf(0.32f, 0.50f, 0.68f)) {
                        val ry = wheelTop + wheelH * frac
                        drawLine(
                            ribColor,
                            Offset(wheelLeft + wheelW * 0.28f, ry),
                            Offset(wheelLeft + wheelW * 0.72f, ry),
                            strokeWidth = 1.1.dp.toPx(),
                            cap = StrokeCap.Round,
                        )
                    }

                    // Small tactile drag dot/bars in bottom palm (matching UU `14.0s`)
                    val pillW = w * 0.24f
                    val pillH = 3.dp.toPx()
                    drawRoundRect(
                        color = lineStroke.copy(alpha = 0.55f),
                        topLeft = Offset((w - pillW) * 0.5f, splitY + (h - splitY) * 0.48f),
                        size = Size(pillW, pillH),
                        cornerRadius = CornerRadius(pillH * 0.5f, pillH * 0.5f),
                    )
                }

                // Mini top-right `×` collapse badge
                Box(
                    modifier = Modifier
                        .align(Alignment.TopEnd)
                        .size(22.dp)
                        .clip(CircleShape)
                        .background(Color(0xCC334155))
                        .border(1.dp, Color.White.copy(alpha = 0.45f), CircleShape)
                        .clickable {
                            releaseAllButtons()
                            onExpandedChange(false)
                        },
                    contentAlignment = Alignment.Center,
                ) {
                    Icon(
                        imageVector = Icons.Default.Close,
                        contentDescription = "收起实体鼠标",
                        tint = Color.White,
                        modifier = Modifier.size(13.dp),
                    )
                }
            }
        }
    }
}

/**
 * Dedicated Left Black-Bar Mouse Click Button (exact Wujie `47.0s / 49.0s` dual-thumb ergonomics).
 * Supports independent hold + simultaneous right-thumb cursor dragging!
 */
@Composable
private fun LeftBarMouseTrigger(
    label: String,
    isRightButton: Boolean,
    pressed: Boolean,
    onPressedChange: (Boolean) -> Unit,
) {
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
            .pointerInput(isRightButton) {
                awaitEachGesture {
                    val down = awaitFirstDown(requireUnconsumed = true)
                    down.consume()
                    onPressedChange(true)
                    try {
                        while (true) {
                            val ev = awaitPointerEvent()
                            val ch = ev.changes.firstOrNull { it.id == down.id } ?: break
                            if (!ch.pressed) {
                                ch.consume()
                                break
                            }
                        }
                    } finally {
                        onPressedChange(false)
                    }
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
