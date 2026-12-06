package com.remotedesktop.client.input

import android.view.MotionEvent
import uniffi.core_client_ffi.FfiMouseButton
import uniffi.core_client_ffi.FfiTouchPhase
import uniffi.core_client_ffi.FfiTouchPoint
import kotlin.math.abs
import kotlin.math.hypot
import kotlin.math.pow
import kotlin.math.roundToInt

enum class InputMode {
    /** Pointer / Trackpad mode (UU Remote「指针模式」): relative accelerated cursor, precision control. */
    TRACKPAD,

    /** Direct screen mouse mode (UU Remote「触控模式 / 指哪打哪」): tap moves & clicks, long-press RMB/drag. */
    TOUCH_MOUSE,

    /** Native Windows multi-touch injection (up to 10 simultaneous pointers). */
    DIRECT_TOUCH,
}

data class TouchSettings(
    val pointerSensitivity: Float = 1.0f,
    val naturalScroll: Boolean = true,
    val scrollSpeed: Float = 1.5f,
    val cursorFollowOnZoom: Boolean = true,
    val longPressMs: Long = 380L,
) {
    fun sanitized(): TouchSettings = copy(
        pointerSensitivity = if (pointerSensitivity.isFinite()) pointerSensitivity.coerceIn(0.4f, 3.0f) else 1.0f,
        scrollSpeed = if (scrollSpeed.isFinite()) scrollSpeed.coerceIn(0.4f, 3.5f) else 1.5f,
        longPressMs = longPressMs.coerceIn(240L, 900L),
    )
}

enum class TouchFeedbackType {
    LEFT_CLICK,
    RIGHT_CLICK,
    LONG_PRESS_ARMED,
    DRAG_START,
    THREE_FINGER_KEYBOARD,
}

data class TouchFeedbackEvent(
    val type: TouchFeedbackType,
    val screenX: Float,
    val screenY: Float,
    val timestampMs: Long,
)

data class PointerSample(
    val id: Int,
    val x: Float,
    val y: Float,
)

enum class TouchActionType {
    DOWN,
    POINTER_DOWN,
    MOVE,
    POINTER_UP,
    UP,
    CANCEL,
}

data class TouchFrame(
    val action: TouchActionType,
    val actionIndex: Int,
    val eventTimeMs: Long,
    val pointers: List<PointerSample>,
)

interface TouchInputDispatcher {
    fun sendMouseMoveRel(dx: Int, dy: Int)
    fun sendMouseMoveAbs(x: UShort, y: UShort) {}
    fun sendMouseButton(button: FfiMouseButton, pressed: Boolean)
    fun sendMouseWheel(dx: Short, dy: Short)
    fun sendTouchEvent(points: List<FfiTouchPoint>)
    fun onLocalCursorDelta(dxNorm: Float, dyNorm: Float)
    fun onLocalCursorAbs(normX: Float, normY: Float) {}
    fun getLocalCursorNormalized(): Pair<Float, Float>? = null
    fun onViewportTransformChanged(transform: ViewportTransform)
    fun onTouchFeedback(event: TouchFeedbackEvent) {}
}

/**
 * Pure Kotlin touch & trackpad state machine inspired by NetEase UU Remote (网易UU远程):
 * - **Trackpad / Pointer mode** (`TRACKPAD`, default):
 *   - Nonlinear speed acceleration curve * user sensitivity + 0ms local cursor delta
 *   - Cursor-follow auto-pan when zoomed in (`scale > 1.05x`)
 *   - 1-finger tap = LMB, double-tap-hold-move = LMB drag
 *   - 1-finger long-press (≥380ms): lift = RMB, move = LMB drag (with haptic/visual cue)
 *   - 2-finger tap = RMB, 2-finger drag = smooth wheel scroll (+ natural/classic toggle & inertia)
 *   - 2-finger pinch = 1.0x..5.0x viewport zoom + pan
 *   - 3-finger tap = toggle keyboard bar, 3-finger drag = pan zoomed viewport
 * - **Touch-Mouse / Point-and-Tap mode** (`TOUCH_MOUSE`, UU Remote「触控模式」):
 *   - 1-finger tap = jump cursor + LMB click (compatible with all legacy Win32/game UIs)
 *   - 1-finger double-tap = double-click; double-tap-hold-drag = LMB drag even when zoomed
 *   - 1-finger direct drag = LMB drag at 1.0x, or viewport pan when zoomed (`scale > 1.05x`)
 *   - 1-finger long-press: lift = RMB at touch point, move = LMB drag from touch point
 *   - 2-finger tap = RMB at midpoint, 2-finger scroll = wheel at midpoint + inertia, 2-finger pinch = zoom
 *   - 3-finger tap = toggle keyboard bar, 3-finger drag = pan zoomed viewport
 * - **Native Multi-Touch mode** (`DIRECT_TOUCH`):
 *   - Normalized `[0, 65535]` touch points mapped via [ViewportTransform.screenToNormalized]
 *   - Strictly `1..=10` pointers per `sendTouchEvent`, plus 2-finger pinch-zoom
 * - **Safe mode switch & disconnect**:
 *   - Releases all held mouse buttons and emits `FfiTouchPhase.CANCEL` for active pointers
 */
class TouchEngine(
    private val dispatcher: TouchInputDispatcher,
    initialTransform: ViewportTransform = ViewportTransform(),
    initialSettings: TouchSettings = TouchSettings(),
) {
    companion object {
        const val MAX_TOUCH_POINTERS = 10
        private const val TAP_TIMEOUT_MS = 230L
        private const val THREE_FINGER_TAP_TIMEOUT_MS = 300L
        private const val DOUBLE_TAP_WINDOW_MS = 260L
        private const val TOUCH_SLOP_PX = 14f
        private const val PINCH_ACTIVATION_PX = 28f
        private const val PINCH_ACTIVATION_RATIO = 0.14f
        private const val INERTIA_FRICTION = 0.88f
        private const val INERTIA_MIN_VEL_PX_PER_SEC = 45f
        private const val TRACKPAD_REF_SPEED = 2400f
        private const val TRACKPAD_MIN_GAIN = 0.65f
        private const val TRACKPAD_MAX_GAIN = 3.2f
        private const val TRACKPAD_CAP_GAIN = 4.5f
        private const val TRACKPAD_EXPONENT = 1.35f
        private const val ZOOM_PAN_THRESHOLD = 1.05f

        /**
         * Nonlinear trackpad acceleration curve: slow drags stay sub-1x for precision,
         * fast flicks accelerate smoothly up to ~4.5x.
         */
        fun computeAccelerationGain(distancePx: Float, dtMs: Long): Float {
            if (!distancePx.isFinite() || distancePx <= 0f) return TRACKPAD_MIN_GAIN
            val safeDtMs = dtMs.coerceIn(1L, 100L)
            val speed = distancePx / (safeDtMs / 1000f)
            val ratio = (speed / TRACKPAD_REF_SPEED).coerceIn(0f, 4f)
            val gain = TRACKPAD_MIN_GAIN + (TRACKPAD_MAX_GAIN - TRACKPAD_MIN_GAIN) * ratio.pow(TRACKPAD_EXPONENT)
            return gain.coerceIn(TRACKPAD_MIN_GAIN, TRACKPAD_CAP_GAIN)
        }
    }

    var mode: InputMode = InputMode.TRACKPAD
        private set

    var viewportTransform: ViewportTransform = initialTransform.clamped()
        private set

    var settings: TouchSettings = initialSettings.sanitized()
        private set

    private enum class PointerGesture {
        IDLE,
        ONE_FINGER_MAYBE_TAP,
        ONE_FINGER_LONG_PRESS_READY,
        ONE_FINGER_MOVE,
        ONE_FINGER_DRAG,
        ONE_FINGER_PAN,
        TWO_FINGER_MAYBE_TAP_OR_SCROLL,
        TWO_FINGER_SCROLL,
        PINCH_ZOOM,
        THREE_FINGER_MAYBE_TAP_OR_PAN,
        THREE_FINGER_PAN,
        WAIT_ALL_UP,
    }

    private var gesture = PointerGesture.IDLE
    private var gestureStartTimeMs = 0L
    private var lastEventTimeMs = 0L
    private var lastTapUpTimeMs = 0L
    private var lastTapUpX = 0f
    private var lastTapUpY = 0f
    private var isSecondTapCandidate = false
    private var downStartX = 0f
    private var downStartY = 0f
    private var prevSingleX = 0f
    private var prevSingleY = 0f
    private var prevMidX = 0f
    private var prevMidY = 0f
    private var threeFingerStartX = 0f
    private var threeFingerStartY = 0f
    private var prevThreeX = 0f
    private var prevThreeY = 0f
    private var initialPinchSpan = 0f
    private var prevPinchSpan = 0f
    private var accumMoveX = 0f
    private var accumMoveY = 0f
    private var accumScrollX = 0f
    private var accumScrollY = 0f

    // Inertial scroll state
    private var inertiaVelX = 0f
    private var inertiaVelY = 0f
    private var inertiaActive = false

    // Held button state (for gestures)
    private val pressedButtons = mutableSetOf<FfiMouseButton>()

    // Direct touch active pointers: id -> last NormalizedPoint
    private val activeTouchPointers = LinkedHashMap<Int, NormalizedPoint>()
    private var directInPinch = false
    private var directInitialSpan = 0f
    private var directPrevSpan = 0f
    private var directPrevMidX = 0f
    private var directPrevMidY = 0f

    fun updateSettings(newSettings: TouchSettings) {
        settings = newSettings.sanitized()
    }

    fun updateViewportAndVideo(
        viewWidth: Float,
        viewHeight: Float,
        videoWidth: Float,
        videoHeight: Float,
    ) {
        viewportTransform = viewportTransform.withViewportAndVideo(
            viewWidth = viewWidth,
            viewHeight = viewHeight,
            videoWidth = videoWidth,
            videoHeight = videoHeight,
        )
        dispatcher.onViewportTransformChanged(viewportTransform)
    }

    fun resetZoom() {
        viewportTransform = viewportTransform.resetZoom()
        dispatcher.onViewportTransformChanged(viewportTransform)
    }

    fun setInputMode(newMode: InputMode) {
        if (mode == newMode) return
        cancelAllActiveInputs()
        mode = newMode
    }

    fun cancelAllActiveInputs() {
        stopInertialScroll()
        releaseAllMouseButtons()
        if (activeTouchPointers.isNotEmpty()) {
            val cancelPoints = activeTouchPointers.entries
                .take(MAX_TOUCH_POINTERS)
                .map { (id, pt) ->
                    FfiTouchPoint(
                        id = id.toUInt(),
                        phase = FfiTouchPhase.CANCEL,
                        x = pt.u16X,
                        y = pt.u16Y,
                    )
                }
            activeTouchPointers.clear()
            if (cancelPoints.isNotEmpty()) {
                dispatcher.sendTouchEvent(cancelPoints)
            }
        }
        gesture = PointerGesture.IDLE
        isSecondTapCandidate = false
        directInPinch = false
        accumMoveX = 0f
        accumMoveY = 0f
        accumScrollX = 0f
        accumScrollY = 0f
    }

    /**
     * Returns `true` if a single-finger press is currently waiting on the long-press timer.
     * Used by the UI layer to schedule a one-shot timer for instant haptic & visual long-press feedback.
     */
    fun isWaitingForLongPress(): Boolean =
        (mode == InputMode.TRACKPAD || mode == InputMode.TOUCH_MOUSE) &&
            gesture == PointerGesture.ONE_FINGER_MAYBE_TAP

    fun longPressDeadlineMs(): Long = gestureStartTimeMs + settings.longPressMs

    /**
     * Checks whether an ongoing stationary 1-finger press has crossed `settings.longPressMs`.
     * Safe to invoke from a UI timer or deterministically in unit tests; returns `true` when it
     * transitions into `ONE_FINGER_LONG_PRESS_READY`.
     */
    fun checkLongPress(nowMs: Long): Boolean {
        if (!isWaitingForLongPress()) return false
        if ((nowMs - gestureStartTimeMs) < settings.longPressMs) return false
        gesture = PointerGesture.ONE_FINGER_LONG_PRESS_READY
        val (fx, fy) = feedbackPointForCurrentMode(downStartX, downStartY)
        if (mode == InputMode.TOUCH_MOUSE) {
            moveAbsToScreen(downStartX, downStartY, followZoom = false)
        }
        dispatcher.onTouchFeedback(
            TouchFeedbackEvent(
                type = TouchFeedbackType.LONG_PRESS_ARMED,
                screenX = fx,
                screenY = fy,
                timestampMs = nowMs,
            )
        )
        return true
    }

    fun onTouchFrame(frame: TouchFrame): Boolean {
        if (frame.pointers.isEmpty()) return false
        return when (mode) {
            InputMode.TRACKPAD -> handleTrackpadFrame(frame)
            InputMode.TOUCH_MOUSE -> handleTouchMouseFrame(frame)
            InputMode.DIRECT_TOUCH -> handleDirectTouchFrame(frame)
        }
    }

    fun onAndroidMotionEvent(event: MotionEvent): Boolean {
        val action = when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> TouchActionType.DOWN
            MotionEvent.ACTION_POINTER_DOWN -> TouchActionType.POINTER_DOWN
            MotionEvent.ACTION_MOVE -> TouchActionType.MOVE
            MotionEvent.ACTION_POINTER_UP -> TouchActionType.POINTER_UP
            MotionEvent.ACTION_UP -> TouchActionType.UP
            MotionEvent.ACTION_CANCEL -> TouchActionType.CANCEL
            else -> return false
        }
        val pointers = ArrayList<PointerSample>(event.pointerCount.coerceAtMost(MAX_TOUCH_POINTERS))
        for (i in 0 until event.pointerCount) {
            pointers.add(
                PointerSample(
                    id = event.getPointerId(i),
                    x = event.getX(i),
                    y = event.getY(i),
                )
            )
        }
        return onTouchFrame(
            TouchFrame(
                action = action,
                actionIndex = event.actionIndex,
                eventTimeMs = event.eventTime,
                pointers = pointers,
            )
        )
    }

    /**
     * Advances inertial scroll by `dtMs` (typically 8ms..16ms on Choreographer).
     * Returns `true` while inertia remains active.
     */
    fun tickInertialScroll(dtMs: Long = 16L): Boolean {
        if (!inertiaActive) return false
        val safeDtSec = (dtMs.coerceIn(1L, 50L)) / 1000f
        emitWheelDelta(
            rawDx = inertiaVelX * safeDtSec,
            rawDy = inertiaVelY * safeDtSec,
        )

        val decay = INERTIA_FRICTION.pow(dtMs.coerceIn(1L, 50L) / 16f)
        inertiaVelX *= decay
        inertiaVelY *= decay

        if (hypot(inertiaVelX, inertiaVelY) < INERTIA_MIN_VEL_PX_PER_SEC) {
            stopInertialScroll()
            return false
        }
        return true
    }

    fun isInertialScrollActive(): Boolean = inertiaActive

    private fun stopInertialScroll() {
        inertiaActive = false
        inertiaVelX = 0f
        inertiaVelY = 0f
    }

    private fun pressMouseButton(button: FfiMouseButton) {
        if (pressedButtons.add(button)) {
            dispatcher.sendMouseButton(button, true)
        }
    }

    private fun releaseMouseButton(button: FfiMouseButton) {
        if (pressedButtons.remove(button)) {
            dispatcher.sendMouseButton(button, false)
        }
    }

    private fun releaseAllMouseButtons() {
        if (pressedButtons.isEmpty()) return
        val toRelease = pressedButtons.toList()
        pressedButtons.clear()
        for (btn in toRelease) {
            dispatcher.sendMouseButton(btn, false)
        }
    }

    private fun emitWheelDelta(rawDx: Float, rawDy: Float) {
        val signY = if (settings.naturalScroll) 1f else -1f
        val signX = if (settings.naturalScroll) -1f else 1f
        accumScrollX += rawDx * settings.scrollSpeed * signX
        accumScrollY += rawDy * settings.scrollSpeed * signY
        val emitX = accumScrollX.roundToInt()
        val emitY = accumScrollY.roundToInt()
        if (emitX != 0 || emitY != 0) {
            accumScrollX -= emitX
            accumScrollY -= emitY
            dispatcher.sendMouseWheel(
                emitX.coerceIn(Short.MIN_VALUE.toInt(), Short.MAX_VALUE.toInt()).toShort(),
                emitY.coerceIn(Short.MIN_VALUE.toInt(), Short.MAX_VALUE.toInt()).toShort(),
            )
        }
    }

    private fun feedbackPointForCurrentMode(touchX: Float, touchY: Float): Pair<Float, Float> {
        if (mode == InputMode.TRACKPAD) {
            val norm = dispatcher.getLocalCursorNormalized()
            if (norm != null) {
                return viewportTransform.normalizedToScreen(norm.first, norm.second)
            }
        }
        return touchX to touchY
    }

    private fun moveAbsToScreen(screenX: Float, screenY: Float, followZoom: Boolean): NormalizedPoint {
        val norm = viewportTransform.screenToNormalized(screenX, screenY)
        dispatcher.onLocalCursorAbs(norm.normX, norm.normY)
        dispatcher.sendMouseMoveAbs(norm.u16X, norm.u16Y)
        if (followZoom && settings.cursorFollowOnZoom && viewportTransform.scale > ZOOM_PAN_THRESHOLD) {
            val updated = viewportTransform.ensureNormalizedPointVisible(norm.normX, norm.normY)
            if (updated != viewportTransform) {
                viewportTransform = updated
                dispatcher.onViewportTransformChanged(viewportTransform)
            }
        }
        return norm
    }

    private fun enterTwoFingerGesture(ptrs: List<PointerSample>, t: Long) {
        if (gesture == PointerGesture.ONE_FINGER_DRAG) {
            releaseMouseButton(FfiMouseButton.LEFT)
        }
        val (mx, my, span) = midpointAndSpan(ptrs[0], ptrs[1])
        gestureStartTimeMs = t
        lastEventTimeMs = t
        prevMidX = mx
        prevMidY = my
        initialPinchSpan = span
        prevPinchSpan = span
        accumScrollX = 0f
        accumScrollY = 0f
        gesture = PointerGesture.TWO_FINGER_MAYBE_TAP_OR_SCROLL
    }

    private fun enterThreeFingerGesture(ptrs: List<PointerSample>, t: Long) {
        releaseAllMouseButtons()
        val (cx, cy) = centroid3(ptrs[0], ptrs[1], ptrs[2])
        gestureStartTimeMs = t
        lastEventTimeMs = t
        threeFingerStartX = cx
        threeFingerStartY = cy
        prevThreeX = cx
        prevThreeY = cy
        gesture = PointerGesture.THREE_FINGER_MAYBE_TAP_OR_PAN
    }

    private fun handleTwoFingerMove(ptrs: List<PointerSample>, dt: Long, moveCursorOnScrollStart: Boolean) {
        val (mx, my, span) = midpointAndSpan(ptrs[0], ptrs[1])
        val dMidX = mx - prevMidX
        val dMidY = my - prevMidY
        val spanDeltaFromInit = abs(span - initialPinchSpan)
        val spanRatioFromInit = if (initialPinchSpan > 1f) {
            abs(span - initialPinchSpan) / initialPinchSpan
        } else {
            0f
        }

        if (gesture != PointerGesture.PINCH_ZOOM &&
            (spanDeltaFromInit > PINCH_ACTIVATION_PX && spanRatioFromInit > PINCH_ACTIVATION_RATIO)
        ) {
            gesture = PointerGesture.PINCH_ZOOM
        } else if (gesture == PointerGesture.TWO_FINGER_MAYBE_TAP_OR_SCROLL &&
            (hypot(dMidX, dMidY) > TOUCH_SLOP_PX * 0.6f)
        ) {
            gesture = PointerGesture.TWO_FINGER_SCROLL
            if (moveCursorOnScrollStart) {
                moveAbsToScreen(mx, my, followZoom = false)
            }
        }

        if (gesture == PointerGesture.PINCH_ZOOM) {
            val factor = if (prevPinchSpan > 1f && span > 1f) span / prevPinchSpan else 1f
            viewportTransform = viewportTransform.applyZoomAndPan(
                focusX = mx,
                focusY = my,
                zoomFactor = factor,
                panDeltaX = dMidX,
                panDeltaY = dMidY,
            )
            dispatcher.onViewportTransformChanged(viewportTransform)
        } else if (gesture == PointerGesture.TWO_FINGER_SCROLL) {
            emitWheelDelta(dMidX, dMidY)
            val dtSec = dt / 1000f
            val instVx = dMidX / dtSec
            val instVy = dMidY / dtSec
            inertiaVelX = inertiaVelX * 0.4f + instVx * 0.6f
            inertiaVelY = inertiaVelY * 0.4f + instVy * 0.6f
        }

        prevMidX = mx
        prevMidY = my
        prevPinchSpan = span
    }

    private fun handleThreeFingerMove(ptrs: List<PointerSample>) {
        val (cx, cy) = centroid3(ptrs[0], ptrs[1], ptrs[2])
        val dx = cx - prevThreeX
        val dy = cy - prevThreeY
        prevThreeX = cx
        prevThreeY = cy

        if (gesture == PointerGesture.THREE_FINGER_MAYBE_TAP_OR_PAN &&
            hypot(cx - threeFingerStartX, cy - threeFingerStartY) > TOUCH_SLOP_PX
        ) {
            gesture = PointerGesture.THREE_FINGER_PAN
        }
        if (gesture == PointerGesture.THREE_FINGER_PAN) {
            val updated = viewportTransform.panBy(dx, dy)
            if (updated != viewportTransform) {
                viewportTransform = updated
                dispatcher.onViewportTransformChanged(viewportTransform)
            }
        }
    }

    private fun handleMultiFingerPointerUp(t: Long, moveCursorForTwoFingerRmb: Boolean) {
        when (gesture) {
            PointerGesture.TWO_FINGER_MAYBE_TAP_OR_SCROLL -> {
                if ((t - gestureStartTimeMs) <= TAP_TIMEOUT_MS) {
                    if (moveCursorForTwoFingerRmb) {
                        moveAbsToScreen(prevMidX, prevMidY, followZoom = false)
                    }
                    dispatcher.sendMouseButton(FfiMouseButton.RIGHT, true)
                    dispatcher.sendMouseButton(FfiMouseButton.RIGHT, false)
                    val (fx, fy) = feedbackPointForCurrentMode(prevMidX, prevMidY)
                    dispatcher.onTouchFeedback(TouchFeedbackEvent(TouchFeedbackType.RIGHT_CLICK, fx, fy, t))
                }
                gesture = PointerGesture.WAIT_ALL_UP
            }

            PointerGesture.TWO_FINGER_SCROLL -> {
                if (hypot(inertiaVelX, inertiaVelY) >= INERTIA_MIN_VEL_PX_PER_SEC) {
                    inertiaActive = true
                }
                gesture = PointerGesture.WAIT_ALL_UP
            }

            PointerGesture.PINCH_ZOOM -> {
                gesture = PointerGesture.WAIT_ALL_UP
            }

            PointerGesture.THREE_FINGER_MAYBE_TAP_OR_PAN -> {
                if ((t - gestureStartTimeMs) <= THREE_FINGER_TAP_TIMEOUT_MS) {
                    dispatcher.onTouchFeedback(
                        TouchFeedbackEvent(
                            type = TouchFeedbackType.THREE_FINGER_KEYBOARD,
                            screenX = threeFingerStartX,
                            screenY = threeFingerStartY,
                            timestampMs = t,
                        )
                    )
                }
                gesture = PointerGesture.WAIT_ALL_UP
            }

            PointerGesture.THREE_FINGER_PAN -> {
                gesture = PointerGesture.WAIT_ALL_UP
            }

            else -> Unit
        }
    }

    private fun handleTrackpadFrame(frame: TouchFrame): Boolean {
        val t = frame.eventTimeMs
        val ptrs = frame.pointers
        when (frame.action) {
            TouchActionType.DOWN -> {
                stopInertialScroll()
                val p = ptrs[0]
                gestureStartTimeMs = t
                lastEventTimeMs = t
                downStartX = p.x
                downStartY = p.y
                prevSingleX = p.x
                prevSingleY = p.y
                accumMoveX = 0f
                accumMoveY = 0f

                val withinDoubleTapWindow = (t - lastTapUpTimeMs) in 0L..DOUBLE_TAP_WINDOW_MS &&
                    hypot(p.x - lastTapUpX, p.y - lastTapUpY) <= TOUCH_SLOP_PX * 3f
                if (withinDoubleTapWindow) {
                    gesture = PointerGesture.ONE_FINGER_DRAG
                    pressMouseButton(FfiMouseButton.LEFT)
                } else {
                    gesture = PointerGesture.ONE_FINGER_MAYBE_TAP
                }
            }

            TouchActionType.POINTER_DOWN -> {
                stopInertialScroll()
                if (ptrs.size == 2) {
                    enterTwoFingerGesture(ptrs, t)
                } else if (ptrs.size == 3) {
                    enterThreeFingerGesture(ptrs, t)
                }
            }

            TouchActionType.MOVE -> {
                val dt = (t - lastEventTimeMs).coerceAtLeast(1L)
                lastEventTimeMs = t
                if (gesture == PointerGesture.WAIT_ALL_UP) {
                    return true
                }
                if (ptrs.size == 1 &&
                    (gesture == PointerGesture.ONE_FINGER_MAYBE_TAP ||
                        gesture == PointerGesture.ONE_FINGER_LONG_PRESS_READY ||
                        gesture == PointerGesture.ONE_FINGER_MOVE ||
                        gesture == PointerGesture.ONE_FINGER_DRAG)
                ) {
                    val p = ptrs[0]
                    val dx = p.x - prevSingleX
                    val dy = p.y - prevSingleY
                    prevSingleX = p.x
                    prevSingleY = p.y

                    if (gesture == PointerGesture.ONE_FINGER_MAYBE_TAP) {
                        val moved = hypot(p.x - downStartX, p.y - downStartY)
                        if (moved <= TOUCH_SLOP_PX) {
                            checkLongPress(t)
                        } else {
                            gesture = PointerGesture.ONE_FINGER_MOVE
                        }
                    }

                    if (gesture == PointerGesture.ONE_FINGER_LONG_PRESS_READY &&
                        hypot(p.x - downStartX, p.y - downStartY) > TOUCH_SLOP_PX * 0.7f
                    ) {
                        gesture = PointerGesture.ONE_FINGER_DRAG
                        pressMouseButton(FfiMouseButton.LEFT)
                        val (fx, fy) = feedbackPointForCurrentMode(p.x, p.y)
                        dispatcher.onTouchFeedback(TouchFeedbackEvent(TouchFeedbackType.DRAG_START, fx, fy, t))
                    }

                    if (gesture == PointerGesture.ONE_FINGER_MOVE ||
                        gesture == PointerGesture.ONE_FINGER_DRAG
                    ) {
                        emitTrackpadMove(dx, dy, dt)
                    }
                } else if (ptrs.size == 2 &&
                    (gesture == PointerGesture.TWO_FINGER_MAYBE_TAP_OR_SCROLL ||
                        gesture == PointerGesture.TWO_FINGER_SCROLL ||
                        gesture == PointerGesture.PINCH_ZOOM)
                ) {
                    handleTwoFingerMove(ptrs, dt, moveCursorOnScrollStart = false)
                } else if (ptrs.size >= 3 &&
                    (gesture == PointerGesture.THREE_FINGER_MAYBE_TAP_OR_PAN ||
                        gesture == PointerGesture.THREE_FINGER_PAN)
                ) {
                    handleThreeFingerMove(ptrs)
                }
            }

            TouchActionType.POINTER_UP -> {
                handleMultiFingerPointerUp(t, moveCursorForTwoFingerRmb = false)
            }

            TouchActionType.UP -> {
                when (gesture) {
                    PointerGesture.ONE_FINGER_MAYBE_TAP -> {
                        if ((t - gestureStartTimeMs) >= settings.longPressMs) {
                            dispatcher.sendMouseButton(FfiMouseButton.RIGHT, true)
                            dispatcher.sendMouseButton(FfiMouseButton.RIGHT, false)
                            val (fx, fy) = feedbackPointForCurrentMode(ptrs[0].x, ptrs[0].y)
                            dispatcher.onTouchFeedback(TouchFeedbackEvent(TouchFeedbackType.RIGHT_CLICK, fx, fy, t))
                        } else if ((t - gestureStartTimeMs) <= TAP_TIMEOUT_MS) {
                            dispatcher.sendMouseButton(FfiMouseButton.LEFT, true)
                            dispatcher.sendMouseButton(FfiMouseButton.LEFT, false)
                            val (fx, fy) = feedbackPointForCurrentMode(ptrs[0].x, ptrs[0].y)
                            dispatcher.onTouchFeedback(TouchFeedbackEvent(TouchFeedbackType.LEFT_CLICK, fx, fy, t))
                            lastTapUpTimeMs = t
                            lastTapUpX = ptrs[0].x
                            lastTapUpY = ptrs[0].y
                        }
                    }

                    PointerGesture.ONE_FINGER_LONG_PRESS_READY -> {
                        dispatcher.sendMouseButton(FfiMouseButton.RIGHT, true)
                        dispatcher.sendMouseButton(FfiMouseButton.RIGHT, false)
                        val (fx, fy) = feedbackPointForCurrentMode(ptrs[0].x, ptrs[0].y)
                        dispatcher.onTouchFeedback(TouchFeedbackEvent(TouchFeedbackType.RIGHT_CLICK, fx, fy, t))
                    }

                    PointerGesture.ONE_FINGER_DRAG -> {
                        releaseMouseButton(FfiMouseButton.LEFT)
                    }

                    PointerGesture.TWO_FINGER_MAYBE_TAP_OR_SCROLL -> {
                        if ((t - gestureStartTimeMs) <= TAP_TIMEOUT_MS) {
                            dispatcher.sendMouseButton(FfiMouseButton.RIGHT, true)
                            dispatcher.sendMouseButton(FfiMouseButton.RIGHT, false)
                            val (fx, fy) = feedbackPointForCurrentMode(prevMidX, prevMidY)
                            dispatcher.onTouchFeedback(TouchFeedbackEvent(TouchFeedbackType.RIGHT_CLICK, fx, fy, t))
                        }
                    }

                    PointerGesture.TWO_FINGER_SCROLL -> {
                        if (hypot(inertiaVelX, inertiaVelY) >= INERTIA_MIN_VEL_PX_PER_SEC) {
                            inertiaActive = true
                        }
                    }

                    PointerGesture.THREE_FINGER_MAYBE_TAP_OR_PAN -> {
                        if ((t - gestureStartTimeMs) <= THREE_FINGER_TAP_TIMEOUT_MS) {
                            dispatcher.onTouchFeedback(
                                TouchFeedbackEvent(
                                    TouchFeedbackType.THREE_FINGER_KEYBOARD,
                                    threeFingerStartX,
                                    threeFingerStartY,
                                    t,
                                )
                            )
                        }
                    }

                    else -> Unit
                }
                gesture = PointerGesture.IDLE
            }

            TouchActionType.CANCEL -> {
                releaseAllMouseButtons()
                stopInertialScroll()
                gesture = PointerGesture.IDLE
            }
        }
        return true
    }

    /**
     * UU Remote「触控模式 / 指哪打哪」:
     * - Single tap: move cursor directly to tap point and left-click
     * - Double tap: double-click at tap point; double-tap + drag: LMB drag even when zoomed
     * - Direct 1-finger slide: LMB drag at 1.0x, or smooth viewport pan when zoomed (`scale > 1.05x`)
     * - Long press: stationary release = RMB at point; long-press + move = LMB drag even when zoomed
     * - 2-finger tap = RMB at midpoint, 2-finger slide = scroll wheel at midpoint + inertia, 2-finger pinch = zoom
     * - 3-finger tap = toggle keyboard bar, 3-finger drag = pan zoomed viewport
     */
    private fun handleTouchMouseFrame(frame: TouchFrame): Boolean {
        val t = frame.eventTimeMs
        val ptrs = frame.pointers
        when (frame.action) {
            TouchActionType.DOWN -> {
                stopInertialScroll()
                val p = ptrs[0]
                gestureStartTimeMs = t
                lastEventTimeMs = t
                downStartX = p.x
                downStartY = p.y
                prevSingleX = p.x
                prevSingleY = p.y
                isSecondTapCandidate = (t - lastTapUpTimeMs) in 0L..DOUBLE_TAP_WINDOW_MS &&
                    hypot(p.x - lastTapUpX, p.y - lastTapUpY) <= TOUCH_SLOP_PX * 3.5f
                gesture = PointerGesture.ONE_FINGER_MAYBE_TAP
            }

            TouchActionType.POINTER_DOWN -> {
                stopInertialScroll()
                isSecondTapCandidate = false
                if (ptrs.size == 2) {
                    enterTwoFingerGesture(ptrs, t)
                } else if (ptrs.size == 3) {
                    enterThreeFingerGesture(ptrs, t)
                }
            }

            TouchActionType.MOVE -> {
                val dt = (t - lastEventTimeMs).coerceAtLeast(1L)
                lastEventTimeMs = t
                if (gesture == PointerGesture.WAIT_ALL_UP) {
                    return true
                }
                if (ptrs.size == 1 &&
                    (gesture == PointerGesture.ONE_FINGER_MAYBE_TAP ||
                        gesture == PointerGesture.ONE_FINGER_LONG_PRESS_READY ||
                        gesture == PointerGesture.ONE_FINGER_DRAG ||
                        gesture == PointerGesture.ONE_FINGER_PAN)
                ) {
                    val p = ptrs[0]
                    val dx = p.x - prevSingleX
                    val dy = p.y - prevSingleY
                    prevSingleX = p.x
                    prevSingleY = p.y

                    if (gesture == PointerGesture.ONE_FINGER_MAYBE_TAP) {
                        val moved = hypot(p.x - downStartX, p.y - downStartY)
                        if (moved <= TOUCH_SLOP_PX) {
                            checkLongPress(t)
                        } else if (viewportTransform.scale > ZOOM_PAN_THRESHOLD && !isSecondTapCandidate) {
                            // Zoomed in: 1-finger drag pans the zoomed screen cleanly
                            gesture = PointerGesture.ONE_FINGER_PAN
                        } else {
                            // Direct drag at 1.0x (or double-tap-drag while zoomed): hold LMB and follow finger
                            gesture = PointerGesture.ONE_FINGER_DRAG
                            moveAbsToScreen(downStartX, downStartY, followZoom = false)
                            pressMouseButton(FfiMouseButton.LEFT)
                            dispatcher.onTouchFeedback(TouchFeedbackEvent(TouchFeedbackType.DRAG_START, downStartX, downStartY, t))
                        }
                    }

                    if (gesture == PointerGesture.ONE_FINGER_LONG_PRESS_READY &&
                        hypot(p.x - downStartX, p.y - downStartY) > TOUCH_SLOP_PX * 0.7f
                    ) {
                        gesture = PointerGesture.ONE_FINGER_DRAG
                        moveAbsToScreen(downStartX, downStartY, followZoom = false)
                        pressMouseButton(FfiMouseButton.LEFT)
                        dispatcher.onTouchFeedback(TouchFeedbackEvent(TouchFeedbackType.DRAG_START, downStartX, downStartY, t))
                    }

                    when (gesture) {
                        PointerGesture.ONE_FINGER_DRAG -> {
                            moveAbsToScreen(p.x, p.y, followZoom = true)
                        }

                        PointerGesture.ONE_FINGER_PAN -> {
                            val updated = viewportTransform.panBy(dx, dy)
                            if (updated != viewportTransform) {
                                viewportTransform = updated
                                dispatcher.onViewportTransformChanged(viewportTransform)
                            }
                        }

                        else -> Unit
                    }
                } else if (ptrs.size == 2 &&
                    (gesture == PointerGesture.TWO_FINGER_MAYBE_TAP_OR_SCROLL ||
                        gesture == PointerGesture.TWO_FINGER_SCROLL ||
                        gesture == PointerGesture.PINCH_ZOOM)
                ) {
                    handleTwoFingerMove(ptrs, dt, moveCursorOnScrollStart = true)
                } else if (ptrs.size >= 3 &&
                    (gesture == PointerGesture.THREE_FINGER_MAYBE_TAP_OR_PAN ||
                        gesture == PointerGesture.THREE_FINGER_PAN)
                ) {
                    handleThreeFingerMove(ptrs)
                }
            }

            TouchActionType.POINTER_UP -> {
                handleMultiFingerPointerUp(t, moveCursorForTwoFingerRmb = true)
            }

            TouchActionType.UP -> {
                val p = ptrs[0]
                when (gesture) {
                    PointerGesture.ONE_FINGER_MAYBE_TAP -> {
                        if ((t - gestureStartTimeMs) >= settings.longPressMs) {
                            moveAbsToScreen(downStartX, downStartY, followZoom = false)
                            dispatcher.sendMouseButton(FfiMouseButton.RIGHT, true)
                            dispatcher.sendMouseButton(FfiMouseButton.RIGHT, false)
                            dispatcher.onTouchFeedback(TouchFeedbackEvent(TouchFeedbackType.RIGHT_CLICK, downStartX, downStartY, t))
                        } else if ((t - gestureStartTimeMs) <= TAP_TIMEOUT_MS + 100L) {
                            moveAbsToScreen(p.x, p.y, followZoom = false)
                            dispatcher.sendMouseButton(FfiMouseButton.LEFT, true)
                            dispatcher.sendMouseButton(FfiMouseButton.LEFT, false)
                            dispatcher.onTouchFeedback(TouchFeedbackEvent(TouchFeedbackType.LEFT_CLICK, p.x, p.y, t))
                            lastTapUpTimeMs = t
                            lastTapUpX = p.x
                            lastTapUpY = p.y
                        }
                    }

                    PointerGesture.ONE_FINGER_LONG_PRESS_READY -> {
                        moveAbsToScreen(downStartX, downStartY, followZoom = false)
                        dispatcher.sendMouseButton(FfiMouseButton.RIGHT, true)
                        dispatcher.sendMouseButton(FfiMouseButton.RIGHT, false)
                        dispatcher.onTouchFeedback(TouchFeedbackEvent(TouchFeedbackType.RIGHT_CLICK, downStartX, downStartY, t))
                    }

                    PointerGesture.ONE_FINGER_DRAG -> {
                        moveAbsToScreen(p.x, p.y, followZoom = false)
                        releaseMouseButton(FfiMouseButton.LEFT)
                    }

                    PointerGesture.TWO_FINGER_MAYBE_TAP_OR_SCROLL -> {
                        if ((t - gestureStartTimeMs) <= TAP_TIMEOUT_MS) {
                            moveAbsToScreen(prevMidX, prevMidY, followZoom = false)
                            dispatcher.sendMouseButton(FfiMouseButton.RIGHT, true)
                            dispatcher.sendMouseButton(FfiMouseButton.RIGHT, false)
                            dispatcher.onTouchFeedback(TouchFeedbackEvent(TouchFeedbackType.RIGHT_CLICK, prevMidX, prevMidY, t))
                        }
                    }

                    PointerGesture.TWO_FINGER_SCROLL -> {
                        if (hypot(inertiaVelX, inertiaVelY) >= INERTIA_MIN_VEL_PX_PER_SEC) {
                            inertiaActive = true
                        }
                    }

                    PointerGesture.THREE_FINGER_MAYBE_TAP_OR_PAN -> {
                        if ((t - gestureStartTimeMs) <= THREE_FINGER_TAP_TIMEOUT_MS) {
                            dispatcher.onTouchFeedback(
                                TouchFeedbackEvent(
                                    TouchFeedbackType.THREE_FINGER_KEYBOARD,
                                    threeFingerStartX,
                                    threeFingerStartY,
                                    t,
                                )
                            )
                        }
                    }

                    else -> Unit
                }
                gesture = PointerGesture.IDLE
                isSecondTapCandidate = false
            }

            TouchActionType.CANCEL -> {
                releaseAllMouseButtons()
                stopInertialScroll()
                gesture = PointerGesture.IDLE
                isSecondTapCandidate = false
            }
        }
        return true
    }

    private fun emitTrackpadMove(dx: Float, dy: Float, dtMs: Long) {
        val dist = hypot(dx, dy)
        if (!dist.isFinite() || dist == 0f) return
        val gain = computeAccelerationGain(dist, dtMs) * settings.pointerSensitivity
        val scaledDx = dx * gain
        val scaledDy = dy * gain

        val rect = viewportTransform.aspectFitRect()
        val normDx = scaledDx / (rect.width * viewportTransform.scale).coerceAtLeast(1f)
        val normDy = scaledDy / (rect.height * viewportTransform.scale).coerceAtLeast(1f)
        dispatcher.onLocalCursorDelta(normDx, normDy)

        if (settings.cursorFollowOnZoom && viewportTransform.scale > ZOOM_PAN_THRESHOLD) {
            val cur = dispatcher.getLocalCursorNormalized()
            if (cur != null) {
                val updated = viewportTransform.ensureNormalizedPointVisible(cur.first, cur.second)
                if (updated != viewportTransform) {
                    viewportTransform = updated
                    dispatcher.onViewportTransformChanged(viewportTransform)
                }
            }
        }

        accumMoveX += scaledDx
        accumMoveY += scaledDy
        val sendX = accumMoveX.roundToInt()
        val sendY = accumMoveY.roundToInt()
        if (sendX != 0 || sendY != 0) {
            accumMoveX -= sendX
            accumMoveY -= sendY
            dispatcher.sendMouseMoveRel(sendX, sendY)
        }
    }

    private fun handleDirectTouchFrame(frame: TouchFrame): Boolean {
        val ptrs = frame.pointers
        if (ptrs.size == 2 && frame.action == TouchActionType.POINTER_DOWN) {
            val (mx, my, span) = midpointAndSpan(ptrs[0], ptrs[1])
            directInitialSpan = span
            directPrevSpan = span
            directPrevMidX = mx
            directPrevMidY = my
        }

        if (ptrs.size == 2 && frame.action == TouchActionType.MOVE) {
            val (mx, my, span) = midpointAndSpan(ptrs[0], ptrs[1])
            val spanDelta = abs(span - directInitialSpan)
            val spanRatio = if (directInitialSpan > 1f) spanDelta / directInitialSpan else 0f
            if (!directInPinch && spanDelta > PINCH_ACTIVATION_PX && spanRatio > PINCH_ACTIVATION_RATIO) {
                // Cancel active touch points before taking over for pinch-zoom
                if (activeTouchPointers.isNotEmpty()) {
                    val cancelPts = activeTouchPointers.entries
                        .take(MAX_TOUCH_POINTERS)
                        .map { (id, pt) -> FfiTouchPoint(id.toUInt(), FfiTouchPhase.CANCEL, pt.u16X, pt.u16Y) }
                    activeTouchPointers.clear()
                    dispatcher.sendTouchEvent(cancelPts)
                }
                directInPinch = true
            }
            if (directInPinch) {
                val factor = if (directPrevSpan > 1f && span > 1f) span / directPrevSpan else 1f
                viewportTransform = viewportTransform.applyZoomAndPan(
                    focusX = mx,
                    focusY = my,
                    zoomFactor = factor,
                    panDeltaX = mx - directPrevMidX,
                    panDeltaY = my - directPrevMidY,
                )
                dispatcher.onViewportTransformChanged(viewportTransform)
                directPrevSpan = span
                directPrevMidX = mx
                directPrevMidY = my
                return true
            }
            directPrevSpan = span
            directPrevMidX = mx
            directPrevMidY = my
        }

        if (directInPinch) {
            if (frame.action == TouchActionType.UP || frame.action == TouchActionType.CANCEL ||
                (frame.action == TouchActionType.POINTER_UP && ptrs.size <= 2)
            ) {
                directInPinch = false
            }
            return true
        }

        val cappedPtrs = if (ptrs.size > MAX_TOUCH_POINTERS) ptrs.take(MAX_TOUCH_POINTERS) else ptrs
        val batch = ArrayList<FfiTouchPoint>(cappedPtrs.size)

        when (frame.action) {
            TouchActionType.DOWN -> {
                activeTouchPointers.clear()
                val p = cappedPtrs[0]
                val norm = viewportTransform.screenToNormalized(p.x, p.y)
                activeTouchPointers[p.id] = norm
                batch.add(FfiTouchPoint(p.id.toUInt(), FfiTouchPhase.DOWN, norm.u16X, norm.u16Y))
            }

            TouchActionType.POINTER_DOWN -> {
                val activePtr = ptrs.getOrNull(frame.actionIndex)
                for (p in cappedPtrs) {
                    val norm = viewportTransform.screenToNormalized(p.x, p.y)
                    val isNew = activePtr != null && p.id == activePtr.id
                    val phase = if (isNew || !activeTouchPointers.containsKey(p.id)) {
                        FfiTouchPhase.DOWN
                    } else {
                        FfiTouchPhase.MOVE
                    }
                    activeTouchPointers[p.id] = norm
                    batch.add(FfiTouchPoint(p.id.toUInt(), phase, norm.u16X, norm.u16Y))
                }
            }

            TouchActionType.MOVE -> {
                for (p in cappedPtrs) {
                    val norm = viewportTransform.screenToNormalized(p.x, p.y)
                    val phase = if (activeTouchPointers.containsKey(p.id)) {
                        FfiTouchPhase.MOVE
                    } else {
                        FfiTouchPhase.DOWN
                    }
                    activeTouchPointers[p.id] = norm
                    batch.add(FfiTouchPoint(p.id.toUInt(), phase, norm.u16X, norm.u16Y))
                }
            }

            TouchActionType.POINTER_UP -> {
                val upPtr = ptrs.getOrNull(frame.actionIndex)
                for (p in cappedPtrs) {
                    val norm = viewportTransform.screenToNormalized(p.x, p.y)
                    if (upPtr != null && p.id == upPtr.id) {
                        activeTouchPointers.remove(p.id)
                        batch.add(FfiTouchPoint(p.id.toUInt(), FfiTouchPhase.UP, norm.u16X, norm.u16Y))
                    } else if (activeTouchPointers.containsKey(p.id)) {
                        activeTouchPointers[p.id] = norm
                        batch.add(FfiTouchPoint(p.id.toUInt(), FfiTouchPhase.MOVE, norm.u16X, norm.u16Y))
                    }
                }
            }

            TouchActionType.UP -> {
                for (p in cappedPtrs) {
                    val norm = viewportTransform.screenToNormalized(p.x, p.y)
                    batch.add(FfiTouchPoint(p.id.toUInt(), FfiTouchPhase.UP, norm.u16X, norm.u16Y))
                }
                activeTouchPointers.clear()
            }

            TouchActionType.CANCEL -> {
                for (p in cappedPtrs) {
                    val norm = viewportTransform.screenToNormalized(p.x, p.y)
                    batch.add(FfiTouchPoint(p.id.toUInt(), FfiTouchPhase.CANCEL, norm.u16X, norm.u16Y))
                }
                activeTouchPointers.clear()
            }
        }

        if (batch.isNotEmpty()) {
            dispatcher.sendTouchEvent(batch.take(MAX_TOUCH_POINTERS))
        }
        return true
    }

    private fun midpointAndSpan(a: PointerSample, b: PointerSample): Triple<Float, Float, Float> {
        val mx = (a.x + b.x) * 0.5f
        val my = (a.y + b.y) * 0.5f
        val span = hypot(b.x - a.x, b.y - a.y)
        return Triple(mx, my, span)
    }

    private fun centroid3(a: PointerSample, b: PointerSample, c: PointerSample): Pair<Float, Float> {
        return ((a.x + b.x + c.x) / 3f) to ((a.y + b.y + c.y) / 3f)
    }
}
