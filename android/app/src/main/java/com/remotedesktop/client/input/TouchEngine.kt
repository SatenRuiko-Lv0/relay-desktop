package com.remotedesktop.client.input

import android.os.Build
import android.view.MotionEvent
import uniffi.core_client_ffi.FfiMouseButton
import uniffi.core_client_ffi.FfiTouchPhase
import uniffi.core_client_ffi.FfiTouchPoint
import kotlin.math.abs
import kotlin.math.hypot
import kotlin.math.pow
import kotlin.math.roundToInt

enum class InputMode {
    /** 传统鼠标模式（触控板指针）：相对滑移指针 + 精准防漂移点击 + 双指滚轮/缩放。 */
    TRACKPAD,

    /** Windows 原生触控模式：1:1 直通 Windows InjectTouchInput 多点触控（1–10 点）。 */
    DIRECT_TOUCH,
}

data class TouchSettings(
    val pointerSensitivity: Float = 1.15f,
    val naturalScroll: Boolean = true,
    val scrollSpeed: Float = 1.0f,
    val cursorFollowOnZoom: Boolean = true,
    val longPressMs: Long = 420L,
) {
    fun sanitized(): TouchSettings = copy(
        pointerSensitivity = if (pointerSensitivity.isFinite()) pointerSensitivity.coerceIn(0.4f, 3.0f) else 1.15f,
        scrollSpeed = if (scrollSpeed.isFinite()) scrollSpeed.coerceIn(0.4f, 3.5f) else 1.0f,
        longPressMs = longPressMs.coerceIn(280L, 900L),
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
    POINTER_CANCEL,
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
    fun sendMouseClick(button: FfiMouseButton) {
        sendMouseButton(button, true)
        sendMouseButton(button, false)
    }

    /** Synchronous zero-hold click (`DOWN -> UP`) used on rapid double-taps to avoid 45ms timer races. */
    fun sendMouseClickImmediate(button: FfiMouseButton) {
        sendMouseClick(button)
    }

    fun sendMouseWheel(dx: Short, dy: Short)
    fun sendTouchEvent(points: List<FfiTouchPoint>)
    fun onLocalCursorDelta(dxNorm: Float, dyNorm: Float)
    fun onLocalCursorAbs(normX: Float, normY: Float) {}
    fun getLocalCursorNormalized(): Pair<Float, Float>? = null
    fun onViewportTransformChanged(transform: ViewportTransform)
    fun onTouchFeedback(event: TouchFeedbackEvent) {}
}

/**
 * Pure Kotlin touch & traditional-mouse input engine modeled after RustDesk & Sunshine/Moonlight:
 *
 * - **传统鼠标 (`TRACKPAD`, default)**:
 *   - Integrates accelerated relative finger deltas directly into clamped `[0, 1]` desktop
 *     coordinates and dispatches `MouseMoveAbs` (mapped strictly to the captured Windows monitor),
 *     eliminating Windows Enhance-Pointer-Precision drift and multi-monitor cursor escapes.
 *   - DPI-scaled tap slop (`touchSlopPx`) + zero tap-timeout dead zone so every 1-finger tap
 *     reliably registers as a crisp Left Click.
 *   - Double-tap = double-click; double-tap-hold-move = Left Drag.
 *   - 1-finger long-press (≥ 420ms): lift = Right Click, move after haptic = Left Drag.
 *   - 2-finger tap = Right Click; 2-finger drag = smooth wheel scroll (+ inertia); 2-finger pinch = zoom/pan.
 *   - 3-finger tap = toggle keyboard; 3-finger drag = pan zoomed viewport.
 *
 * - **Win 触控 (`DIRECT_TOUCH`)**:
 *   - Pure 1:1 native Windows `InjectTouchInput` multi-touch passthrough (1–10 simultaneous fingers).
 *   - Sends complete active-pointer frames on every action with zero artificial pinch hijacking,
 *     so native Windows tapping, scrolling, dragging, long-press right-click, and 2-finger pinch-zoom
 *     work identically to a physical Windows touchscreen.
 */
class TouchEngine(
    private val dispatcher: TouchInputDispatcher,
    initialTransform: ViewportTransform = ViewportTransform(),
    initialSettings: TouchSettings = TouchSettings(),
    touchSlopPx: Float = DEFAULT_TOUCH_SLOP_PX,
    density: Float = DEFAULT_DENSITY,
) {
    companion object {
        const val MAX_TOUCH_POINTERS = 10
        const val DEFAULT_TOUCH_SLOP_PX = 20f
        const val DEFAULT_DENSITY = 1f
        private const val TWO_FINGER_TAP_TIMEOUT_MS = 300L
        private const val THREE_FINGER_TAP_TIMEOUT_MS = 320L
        private const val DOUBLE_TAP_WINDOW_MS = 260L
        private const val DOUBLE_TAP_HOLD_DRAG_MS = 180L
        private const val DOUBLE_TAP_DRAG_SLOP_RATIO = 0.35f
        private const val PINCH_ACTIVATION_DP = 16f
        private const val PINCH_ACTIVATION_RATIO = 0.14f
        private const val SCROLL_AXIS_LOCK_RATIO = 1.5f
        private const val SCROLL_STOP_VEL_DP_PER_SEC = 22f
        private const val TRACKPAD_REF_SPEED = 2200f
        private const val TRACKPAD_MIN_GAIN = 0.72f
        private const val TRACKPAD_MAX_GAIN = 3.0f
        private const val TRACKPAD_CAP_GAIN = 4.2f
        private const val TRACKPAD_EXPONENT = 1.30f
        private const val ZOOM_PAN_THRESHOLD = 1.05f

        /**
         * Nonlinear trackpad acceleration curve: slow moves stay sub-1x for pixel precision,
         * brisk swipes accelerate smoothly across a 2560x1600 desktop without sluggishness.
         */
        fun computeAccelerationGain(
            distancePx: Float,
            dtMs: Long,
            density: Float = DEFAULT_DENSITY,
        ): Float {
            if (!distancePx.isFinite() || distancePx <= 0f) return TRACKPAD_MIN_GAIN
            val safeDensity = if (density.isFinite() && density > 0f) density else DEFAULT_DENSITY
            val safeDtMs = dtMs.coerceIn(4L, 100L)
            val speed = distancePx / (safeDtMs / 1000f)
            val ratio = (speed / (TRACKPAD_REF_SPEED * safeDensity)).coerceIn(0f, 4f)
            val gain = TRACKPAD_MIN_GAIN + (TRACKPAD_MAX_GAIN - TRACKPAD_MIN_GAIN) * ratio.pow(TRACKPAD_EXPONENT)
            return gain.coerceIn(TRACKPAD_MIN_GAIN, TRACKPAD_CAP_GAIN)
        }

        private fun normalizedToU16(norm: Float): UShort =
            (norm.coerceIn(0f, 1f) * 65535f).roundToInt().coerceIn(0, 65535).toUShort()
    }

    private var touchSlopPx: Float = if (touchSlopPx.isFinite()) touchSlopPx.coerceIn(10f, 96f) else DEFAULT_TOUCH_SLOP_PX
    private var density: Float = if (density.isFinite() && density > 0f) density else DEFAULT_DENSITY

    fun updateDisplayMetrics(density: Float, touchSlopPx: Float) {
        if (density.isFinite() && density > 0f) {
            this.density = density
        }
        if (touchSlopPx.isFinite()) {
            this.touchSlopPx = touchSlopPx.coerceIn(10f, 96f)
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
        ONE_FINGER_DOUBLE_TAP_MAYBE_DRAG,
        ONE_FINGER_LONG_PRESS_READY,
        ONE_FINGER_MOVE,
        ONE_FINGER_DRAG,
        TWO_FINGER_MAYBE_TAP_OR_SCROLL,
        TWO_FINGER_SCROLL,
        PINCH_ZOOM,
        THREE_FINGER_MAYBE_TAP_OR_PAN,
        THREE_FINGER_PAN,
        WAIT_ALL_UP,
    }

    private enum class ScrollAxisLock {
        NONE,
        VERTICAL,
        HORIZONTAL,
    }

    private var gesture = PointerGesture.IDLE
    private var scrollAxisLock = ScrollAxisLock.NONE
    private var activeSinglePointerId = MotionEvent.INVALID_POINTER_ID
    private var lastDirectTouchNorm: Pair<Float, Float>? = null
    private var gestureStartTimeMs = 0L
    private var lastEventTimeMs = 0L
    private var lastTapUpTimeMs = 0L
    private var lastTapUpX = 0f
    private var lastTapUpY = 0f
    private var downStartX = 0f
    private var downStartY = 0f
    private var prevSingleX = 0f
    private var prevSingleY = 0f
    private var prevMidX = 0f
    private var prevMidY = 0f
    private var twoFingerStartMidX = 0f
    private var twoFingerStartMidY = 0f
    private var threeFingerStartX = 0f
    private var threeFingerStartY = 0f
    private var prevThreeX = 0f
    private var prevThreeY = 0f
    private var initialPinchSpan = 0f
    private var prevPinchSpan = 0f
    private var accumScrollX = 0f
    private var accumScrollY = 0f

    // Trackpad virtual cursor fallback when dispatcher doesn't expose cursor position
    private var fallbackCursorNormX = 0.5f
    private var fallbackCursorNormY = 0.5f

    // Inertial scroll state
    private var inertiaVelX = 0f
    private var inertiaVelY = 0f
    private var lastScrollMoveTimeMs = 0L
    private var inertiaActive = false

    // Held button state (for gestures)
    private val pressedButtons = mutableSetOf<FfiMouseButton>()

    // Direct touch active pointers: id -> last NormalizedPoint
    private val activeTouchPointers = LinkedHashMap<Int, NormalizedPoint>()

    /** Explicit user-controlled pinch-zoom gate (default OFF so 2-finger gestures never accidentally zoom). */
    var zoomEnabled: Boolean = false
        private set
    private var directTouchZoomActive: Boolean = false
    private var suppressDirectTouchUntilAllUp: Boolean = false
    private var directZoomPrevMidX: Float = 0f
    private var directZoomPrevMidY: Float = 0f
    private var directZoomPrevSpan: Float = 0f

    fun setZoomEnabled(enabled: Boolean) {
        if (zoomEnabled == enabled) return
        zoomEnabled = enabled
        if (!enabled) {
            if (directTouchZoomActive) {
                directTouchZoomActive = false
                suppressDirectTouchUntilAllUp = true
            }
            resetZoom()
        }
    }

    fun updateSettings(newSettings: TouchSettings) {
        settings = newSettings.sanitized()
    }

    fun updateViewportAndVideo(
        viewWidth: Float,
        viewHeight: Float,
        videoWidth: Float,
        videoHeight: Float,
        contentInsetLeftPx: Float = 0f,
        contentInsetRightPx: Float = 0f,
    ) {
        viewportTransform = viewportTransform.withViewportAndVideo(
            viewWidth = viewWidth,
            viewHeight = viewHeight,
            videoWidth = videoWidth,
            videoHeight = videoHeight,
            contentInsetLeftPx = contentInsetLeftPx,
            contentInsetRightPx = contentInsetRightPx,
        )
        dispatcher.onViewportTransformChanged(viewportTransform)
    }

    fun resetZoom() {
        viewportTransform = viewportTransform.resetZoom()
        dispatcher.onViewportTransformChanged(viewportTransform)
    }

    /** Quick preset zoom (e.g., 1.5x / 2.0x / 1.0x) usable in BOTH Trackpad and Direct Touch modes. */
    fun setZoomScale(targetScale: Float) {
        if (!targetScale.isFinite() || targetScale <= ViewportTransform.MIN_SCALE + 0.05f) {
            resetZoom()
            return
        }
        val focusX = viewportTransform.viewWidth * 0.5f
        val focusY = viewportTransform.viewHeight * 0.5f
        viewportTransform = viewportTransform
            .resetZoom()
            .applyZoomAndPan(
                focusX = focusX,
                focusY = focusY,
                zoomFactor = targetScale.coerceIn(ViewportTransform.MIN_SCALE, ViewportTransform.MAX_SCALE),
                panDeltaX = 0f,
                panDeltaY = 0f,
            )
        dispatcher.onViewportTransformChanged(viewportTransform)
    }

    /** Initializes local cursor cleanly inside the visible desktop when expanding Virtual Mouse in Direct Touch. */
    fun syncCursorForVirtualMouseOpen() {
        val current = currentCursorNormalized()
        val target = if (mode == InputMode.DIRECT_TOUCH) {
            val recent = lastDirectTouchNorm
            if (recent != null && recent.first in 0f..1f && recent.second in 0f..1f) {
                recent
            } else if (current.first in 0.02f..0.98f && current.second in 0.02f..0.98f) {
                current
            } else {
                0.5f to 0.5f
            }
        } else {
            current.first.coerceIn(0f, 1f) to current.second.coerceIn(0f, 1f)
        }
        fallbackCursorNormX = target.first
        fallbackCursorNormY = target.second
        dispatcher.onLocalCursorAbs(target.first, target.second)
        dispatcher.sendMouseMoveAbs(normalizedToU16(target.first), normalizedToU16(target.second))
    }

    /** Snaps the remote & local cursor directly to normalized `[0, 1]` coordinates for concentric Virtual Mouse expand. */
    fun setCursorNormalizedForVirtualMouse(normX: Float, normY: Float) {
        val nx = if (normX.isFinite()) normX.coerceIn(0f, 1f) else 0.5f
        val ny = if (normY.isFinite()) normY.coerceIn(0f, 1f) else 0.5f
        fallbackCursorNormX = nx
        fallbackCursorNormY = ny
        dispatcher.onLocalCursorAbs(nx, ny)
        dispatcher.sendMouseMoveAbs(normalizedToU16(nx), normalizedToU16(ny))
    }

    /** Pans the zoomed viewport (`scale > 1.05x`) by screen-pixel deltas; returns `true` when pan changed. */
    fun panViewportBy(dxPx: Float, dyPx: Float): Boolean {
        if (viewportTransform.scale <= ZOOM_PAN_THRESHOLD || !dxPx.isFinite() || !dyPx.isFinite()) {
            return false
        }
        val updated = viewportTransform.panBy(dxPx, dyPx)
        if (updated != viewportTransform) {
            viewportTransform = updated
            dispatcher.onViewportTransformChanged(viewportTransform)
            return true
        }
        return false
    }

    fun setCanvasEdgeOffsets(offsetXPx: Float, offsetYPx: Float) {
        val updated = viewportTransform.withEdgeOffsets(offsetXPx, offsetYPx)
        if (updated != viewportTransform) {
            viewportTransform = updated
            dispatcher.onViewportTransformChanged(viewportTransform)
        }
    }

    fun setVerticalCanvasOffset(offsetPx: Float) {
        val updated = viewportTransform.withVerticalOffset(offsetPx)
        if (updated != viewportTransform) {
            viewportTransform = updated
            dispatcher.onViewportTransformChanged(viewportTransform)
        }
    }

    /** Returns `true` when actively performing a single-finger left-button pointer drag. */
    fun isPointerDragActive(): Boolean =
        mode == InputMode.TRACKPAD && gesture == PointerGesture.ONE_FINGER_DRAG

    fun setInputMode(newMode: InputMode) {
        if (mode == newMode) return
        cancelAllActiveInputs()
        mode = newMode
    }

    fun cancelAllActiveInputs() {
        stopInertialScroll()
        releaseAllMouseButtons()
        cancelActiveDirectTouches()
        gesture = PointerGesture.IDLE
        directTouchZoomActive = false
        suppressDirectTouchUntilAllUp = false
        scrollAxisLock = ScrollAxisLock.NONE
        activeSinglePointerId = MotionEvent.INVALID_POINTER_ID
        accumScrollX = 0f
        accumScrollY = 0f
    }

    /**
     * Returns `true` if a single-finger press in traditional mouse mode is waiting on the
     * long-press timer.
     */
    fun isWaitingForLongPress(): Boolean =
        mode == InputMode.TRACKPAD && gesture == PointerGesture.ONE_FINGER_MAYBE_TAP

    fun longPressDeadlineMs(): Long = gestureStartTimeMs + settings.longPressMs

    fun isWaitingForDoubleTapHold(): Boolean =
        mode == InputMode.TRACKPAD && gesture == PointerGesture.ONE_FINGER_DOUBLE_TAP_MAYBE_DRAG

    fun doubleTapHoldDeadlineMs(): Long = gestureStartTimeMs + DOUBLE_TAP_HOLD_DRAG_MS

    /** Promotes a held second tap past [DOUBLE_TAP_HOLD_DRAG_MS] into `ONE_FINGER_DRAG`. */
    fun checkDoubleTapHold(nowMs: Long): Boolean {
        if (!isWaitingForDoubleTapHold()) return false
        if ((nowMs - gestureStartTimeMs) < DOUBLE_TAP_HOLD_DRAG_MS) return false
        gesture = PointerGesture.ONE_FINGER_DRAG
        pressMouseButton(FfiMouseButton.LEFT)
        val (fx, fy) = feedbackPointForCursor(downStartX, downStartY)
        dispatcher.onTouchFeedback(TouchFeedbackEvent(TouchFeedbackType.DRAG_START, fx, fy, nowMs))
        return true
    }

    /**
     * Checks whether an ongoing stationary 1-finger press has crossed `settings.longPressMs`.
     */
    fun checkLongPress(nowMs: Long): Boolean {
        if (!isWaitingForLongPress()) return false
        if ((nowMs - gestureStartTimeMs) < settings.longPressMs) return false
        gesture = PointerGesture.ONE_FINGER_LONG_PRESS_READY
        val (fx, fy) = feedbackPointForCursor(downStartX, downStartY)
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
            InputMode.DIRECT_TOUCH -> handleDirectTouchFrame(frame)
        }
    }

    fun onAndroidMotionEvent(event: MotionEvent): Boolean {
        val canceledPointerUp = Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            event.actionMasked == MotionEvent.ACTION_POINTER_UP &&
            (event.flags and MotionEvent.FLAG_CANCELED) != 0
        val action = when {
            canceledPointerUp -> TouchActionType.POINTER_CANCEL
            event.actionMasked == MotionEvent.ACTION_DOWN -> TouchActionType.DOWN
            event.actionMasked == MotionEvent.ACTION_POINTER_DOWN -> TouchActionType.POINTER_DOWN
            event.actionMasked == MotionEvent.ACTION_MOVE -> TouchActionType.MOVE
            event.actionMasked == MotionEvent.ACTION_POINTER_UP -> TouchActionType.POINTER_UP
            event.actionMasked == MotionEvent.ACTION_UP -> TouchActionType.UP
            event.actionMasked == MotionEvent.ACTION_CANCEL -> TouchActionType.CANCEL
            else -> return false
        }
        val rawActionIndex = event.actionIndex
        if ((action == TouchActionType.POINTER_DOWN ||
                action == TouchActionType.POINTER_UP ||
                action == TouchActionType.POINTER_CANCEL) &&
            rawActionIndex >= MAX_TOUCH_POINTERS
        ) {
            return true
        }
        val pointerCount = event.pointerCount.coerceAtMost(MAX_TOUCH_POINTERS)
        if (action == TouchActionType.MOVE && event.historySize > 0) {
            for (h in 0 until event.historySize) {
                val histPointers = ArrayList<PointerSample>(pointerCount)
                for (i in 0 until pointerCount) {
                    histPointers.add(
                        PointerSample(
                            id = event.getPointerId(i),
                            x = event.getHistoricalX(i, h),
                            y = event.getHistoricalY(i, h),
                        )
                    )
                }
                onTouchFrame(
                    TouchFrame(
                        action = TouchActionType.MOVE,
                        actionIndex = rawActionIndex,
                        eventTimeMs = event.getHistoricalEventTime(h),
                        pointers = histPointers,
                    )
                )
            }
        }
        val pointers = ArrayList<PointerSample>(pointerCount)
        for (i in 0 until pointerCount) {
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
                actionIndex = rawActionIndex,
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

        inertiaVelX = WheelScrollIntegrator.decayVelocity(inertiaVelX, safeDtSec)
        inertiaVelY = WheelScrollIntegrator.decayVelocity(inertiaVelY, safeDtSec)

        val minStopVel = SCROLL_STOP_VEL_DP_PER_SEC * density
        if (!inertiaVelX.isFinite() || !inertiaVelY.isFinite() || hypot(inertiaVelX, inertiaVelY) < minStopVel) {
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
        scrollAxisLock = ScrollAxisLock.NONE
    }

    fun currentCursorNormalized(): Pair<Float, Float> {
        val fromModel = dispatcher.getLocalCursorNormalized()
        if (fromModel != null && fromModel.first.isFinite() && fromModel.second.isFinite()) {
            fallbackCursorNormX = fromModel.first.coerceIn(0f, 1f)
            fallbackCursorNormY = fromModel.second.coerceIn(0f, 1f)
        }
        return fallbackCursorNormX to fallbackCursorNormY
    }

    /** Returns the current cursor position in Android screen pixels (including canvas lift). */
    fun currentCursorScreenPos(): Pair<Float, Float> {
        val (nx, ny) = currentCursorNormalized()
        return viewportTransform.normalizedToScreen(nx, ny)
    }

    /** Returns the current cursor position in un-lifted Android screen pixels (excluding canvas lift). */
    fun currentCursorUnliftedScreenPos(): Pair<Float, Float> {
        val (nx, ny) = currentCursorNormalized()
        return viewportTransform.normalizedToUnliftedScreen(nx, ny)
    }

    /**
     * Returns the most recent user interaction point in un-lifted screen pixels (preferring the
     * last direct-touch tap when in `DIRECT_TOUCH` mode so opening the soft keyboard lifts the
     * exact Windows input field the user just tapped cleanly above the IME).
     */
    fun lastInteractionUnliftedScreenPos(preferDirectTouch: Boolean): Pair<Float, Float> {
        val norm = if (preferDirectTouch && mode == InputMode.DIRECT_TOUCH) {
            lastDirectTouchNorm ?: currentCursorNormalized()
        } else {
            currentCursorNormalized()
        }
        return viewportTransform.normalizedToUnliftedScreen(norm.first, norm.second)
    }

    /**
     * Moves the remote cursor directly by screen-pixel delta `(dxPx, dyPx)` (used by the
     * Wujie-style Radial Virtual Mouse Wheel center handle and held-petal drag) with 1:1
     * visual tracking, returning the updated un-lifted screen position and exact applied
     * screen-pixel delta `(appliedDx, appliedDy)` after `[0, 1]` edge clamping.
     */
    fun moveCursorDirectScreenDeltaApplied(
        dxPx: Float,
        dyPx: Float,
        autoPanZoom: Boolean = true,
    ): Pair<Float, Float> {
        if (!dxPx.isFinite() || !dyPx.isFinite()) return 0f to 0f
        val (prevSx, prevSy) = currentCursorUnliftedScreenPos()
        moveCursorDirectScreenDelta(dxPx, dyPx, autoPanZoom = autoPanZoom)
        val (nextSx, nextSy) = currentCursorUnliftedScreenPos()
        return (nextSx - prevSx) to (nextSy - prevSy)
    }

    /**
     * Moves the remote cursor directly by screen-pixel delta `(dxPx, dyPx)` (used by the
     * Wujie-style Radial Virtual Mouse Wheel center handle) with 1:1 visual tracking,
     * returning the updated cursor position in Android screen pixels.
     */
    fun moveCursorDirectScreenDelta(
        dxPx: Float,
        dyPx: Float,
        autoPanZoom: Boolean = true,
    ): Pair<Float, Float> {
        if (!dxPx.isFinite() || !dyPx.isFinite()) return currentCursorScreenPos()
        val (nextX, nextY) = applyCursorScreenDeltaAndAutoPan(dxPx, dyPx, autoPanZoom = autoPanZoom)
        return viewportTransform.normalizedToScreen(nextX, nextY)
    }

    /** Syncs the exact cursor absolute coordinate before dispatching a virtual mouse button event. */
    fun sendSyncedMouseButton(button: FfiMouseButton, pressed: Boolean) {
        val (curX, curY) = currentCursorNormalized()
        dispatcher.onLocalCursorAbs(curX, curY)
        if (pressed) {
            dispatcher.sendMouseMoveAbs(normalizedToU16(curX), normalizedToU16(curY))
            if (pressedButtons.add(button)) {
                dispatcher.sendMouseButton(button, true)
            }
        } else if (pressedButtons.remove(button)) {
            dispatcher.sendMouseButton(button, false)
        }
    }

    /** Dispatches a mouse wheel event from the Radial Virtual Mouse Wheel. */
    fun sendSyncedMouseWheel(dx: Short, dy: Short) {
        dispatcher.sendMouseWheel(dx, dy)
    }

    /** Clears stale interaction coordinates whenever the captured monitor changes. */
    fun onMonitorSwitched() {
        lastDirectTouchNorm = null
        fallbackCursorNormX = 0.5f
        fallbackCursorNormY = 0.5f
    }

    /**
     * Moves the real Windows cursor onto a valid point inside the actively captured monitor right
     * before an external wheel strip (e.g. RightRemoteSidebar) emits `WM_MOUSEWHEEL`, so Windows
     * delivers scroll input to the currently viewed window instead of an off-screen monitor.
     */
    fun syncCursorForExternalScroll() {
        val target = when {
            mode == InputMode.DIRECT_TOUCH -> {
                val recent = lastDirectTouchNorm
                if (recent != null &&
                    recent.first.isFinite() && recent.second.isFinite() &&
                    recent.first in 0.01f..0.99f && recent.second in 0.01f..0.99f
                ) {
                    recent
                } else {
                    val cur = currentCursorNormalized()
                    if (cur.first.isFinite() && cur.second.isFinite() &&
                        cur.first in 0.02f..0.98f && cur.second in 0.02f..0.98f
                    ) {
                        cur
                    } else {
                        0.5f to 0.5f
                    }
                }
            }
            else -> {
                val cur = currentCursorNormalized()
                if (cur.first.isFinite() && cur.second.isFinite() &&
                    cur.first in 0.02f..0.98f && cur.second in 0.02f..0.98f
                ) {
                    cur
                } else {
                    0.5f to 0.5f
                }
            }
        }
        val nx = target.first.coerceIn(0f, 1f)
        val ny = target.second.coerceIn(0f, 1f)
        fallbackCursorNormX = nx
        fallbackCursorNormY = ny
        dispatcher.onLocalCursorAbs(nx, ny)
        dispatcher.sendMouseMoveAbs(normalizedToU16(nx), normalizedToU16(ny))
    }

    private fun syncHostCursorToVisiblePointer() {
        val (nx, ny) = currentCursorNormalized()
        dispatcher.sendMouseMoveAbs(normalizedToU16(nx), normalizedToU16(ny))
    }

    private fun pressMouseButton(button: FfiMouseButton) {
        if (pressedButtons.add(button)) {
            syncHostCursorToVisiblePointer()
            dispatcher.sendMouseButton(button, true)
        }
    }

    private fun releaseMouseButton(button: FfiMouseButton) {
        if (pressedButtons.remove(button)) {
            dispatcher.sendMouseButton(button, false)
        }
    }

    private fun clickMouseButton(button: FfiMouseButton) {
        syncHostCursorToVisiblePointer()
        dispatcher.sendMouseClick(button)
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
        if (!rawDx.isFinite() || !rawDy.isFinite()) return
        val effDx = when (scrollAxisLock) {
            ScrollAxisLock.VERTICAL -> 0f
            ScrollAxisLock.HORIZONTAL -> rawDx
            ScrollAxisLock.NONE -> if (abs(rawDx) < abs(rawDy) * 0.35f) 0f else rawDx
        }
        val effDy = when (scrollAxisLock) {
            ScrollAxisLock.HORIZONTAL -> 0f
            ScrollAxisLock.VERTICAL -> rawDy
            ScrollAxisLock.NONE -> if (abs(rawDy) < abs(rawDx) * 0.35f) 0f else rawDy
        }
        val stepPx = WheelScrollIntegrator.stepPxForDensity(density)
        val (wheelX, nextAccumX) = if (effDx != 0f) {
            WheelScrollIntegrator.accumulate(
                prevAccumPx = accumScrollX,
                dyPx = effDx,
                stepPx = stepPx,
                naturalScroll = !settings.naturalScroll,
                scrollSpeed = settings.scrollSpeed,
            )
        } else {
            0.toShort() to accumScrollX
        }
        val (wheelY, nextAccumY) = if (effDy != 0f) {
            WheelScrollIntegrator.accumulate(
                prevAccumPx = accumScrollY,
                dyPx = effDy,
                stepPx = stepPx,
                naturalScroll = settings.naturalScroll,
                scrollSpeed = settings.scrollSpeed,
            )
        } else {
            0.toShort() to accumScrollY
        }
        accumScrollX = nextAccumX
        accumScrollY = nextAccumY
        if (wheelX.toInt() != 0 || wheelY.toInt() != 0) {
            dispatcher.sendMouseWheel(wheelX, wheelY)
        }
    }

    private fun feedbackPointForCursor(fallbackX: Float, fallbackY: Float): Pair<Float, Float> {
        val norm = dispatcher.getLocalCursorNormalized()
        if (norm != null) {
            return viewportTransform.normalizedToScreen(norm.first, norm.second)
        }
        return fallbackX to fallbackY
    }

    private fun enterTwoFingerGesture(ptrs: List<PointerSample>, t: Long) {
        if (gesture == PointerGesture.ONE_FINGER_DRAG) {
            releaseMouseButton(FfiMouseButton.LEFT)
        }
        val (mx, my, span) = midpointAndSpan(ptrs[0], ptrs[1])
        gestureStartTimeMs = t
        lastEventTimeMs = t
        twoFingerStartMidX = mx
        twoFingerStartMidY = my
        prevMidX = mx
        prevMidY = my
        initialPinchSpan = span
        prevPinchSpan = span
        accumScrollX = 0f
        accumScrollY = 0f
        inertiaVelX = 0f
        inertiaVelY = 0f
        scrollAxisLock = ScrollAxisLock.NONE
        lastScrollMoveTimeMs = t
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

    private fun handleTwoFingerMove(ptrs: List<PointerSample>, dt: Long) {
        val (mx, my, span) = midpointAndSpan(ptrs[0], ptrs[1])
        if (!mx.isFinite() || !my.isFinite() || !span.isFinite()) return
        val dMidX = mx - prevMidX
        val dMidY = my - prevMidY
        val spanDeltaFromInit = abs(span - initialPinchSpan)
        val spanRatioFromInit = if (initialPinchSpan > 1f) {
            spanDeltaFromInit / initialPinchSpan
        } else {
            0f
        }

        if (gesture == PointerGesture.TWO_FINGER_MAYBE_TAP_OR_SCROLL) {
            val pinchActivationPx = PINCH_ACTIVATION_DP * density
            if (zoomEnabled && spanDeltaFromInit > pinchActivationPx && spanRatioFromInit > PINCH_ACTIVATION_RATIO) {
                gesture = PointerGesture.PINCH_ZOOM
            } else {
                val totalDx = mx - twoFingerStartMidX
                val totalDy = my - twoFingerStartMidY
                if (hypot(totalDx, totalDy) > touchSlopPx * 0.75f) {
                    scrollAxisLock = when {
                        abs(totalDy) >= abs(totalDx) * SCROLL_AXIS_LOCK_RATIO -> ScrollAxisLock.VERTICAL
                        abs(totalDx) >= abs(totalDy) * SCROLL_AXIS_LOCK_RATIO -> ScrollAxisLock.HORIZONTAL
                        else -> ScrollAxisLock.NONE
                    }
                    gesture = PointerGesture.TWO_FINGER_SCROLL
                }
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
            val activeDx = if (scrollAxisLock == ScrollAxisLock.VERTICAL) 0f else dMidX
            val activeDy = if (scrollAxisLock == ScrollAxisLock.HORIZONTAL) 0f else dMidY
            if (activeDx.isFinite() && activeDy.isFinite() && hypot(activeDx, activeDy) > 0.5f) {
                lastScrollMoveTimeMs = lastEventTimeMs
                val maxVel = WheelScrollIntegrator.MAX_INERTIA_VEL_DP_PER_SEC * density
                val velDtSec = dt.coerceIn(4L, 100L) / 1000f
                val instVx = (activeDx / velDtSec).coerceIn(-maxVel, maxVel)
                val instVy = (activeDy / velDtSec).coerceIn(-maxVel, maxVel)
                inertiaVelX = (inertiaVelX * 0.4f + instVx * 0.6f).coerceIn(-maxVel, maxVel)
                inertiaVelY = (inertiaVelY * 0.4f + instVy * 0.6f).coerceIn(-maxVel, maxVel)
            }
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
            hypot(cx - threeFingerStartX, cy - threeFingerStartY) > touchSlopPx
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

    private fun handleMultiFingerPointerUp(t: Long) {
        when (gesture) {
            PointerGesture.TWO_FINGER_MAYBE_TAP_OR_SCROLL -> {
                if ((t - gestureStartTimeMs) <= TWO_FINGER_TAP_TIMEOUT_MS) {
                    clickMouseButton(FfiMouseButton.RIGHT)
                    val (fx, fy) = feedbackPointForCursor(prevMidX, prevMidY)
                    dispatcher.onTouchFeedback(TouchFeedbackEvent(TouchFeedbackType.RIGHT_CLICK, fx, fy, t))
                }
                gesture = PointerGesture.WAIT_ALL_UP
            }

            PointerGesture.TWO_FINGER_SCROLL -> {
                val pauseMs = (t - lastScrollMoveTimeMs).coerceAtLeast(0L)
                val speed = hypot(inertiaVelX, inertiaVelY)
                if (WheelScrollIntegrator.shouldLaunchInertia(speed, pauseMs, density)) {
                    val maxVel = WheelScrollIntegrator.MAX_INERTIA_VEL_DP_PER_SEC * density
                    inertiaVelX = inertiaVelX.coerceIn(-maxVel, maxVel)
                    inertiaVelY = inertiaVelY.coerceIn(-maxVel, maxVel)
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
                activeSinglePointerId = p.id
                gestureStartTimeMs = t
                lastEventTimeMs = t
                downStartX = p.x
                downStartY = p.y
                prevSingleX = p.x
                prevSingleY = p.y

                val withinDoubleTapWindow = (t - lastTapUpTimeMs) in 0L..DOUBLE_TAP_WINDOW_MS &&
                    hypot(p.x - lastTapUpX, p.y - lastTapUpY) <= touchSlopPx * 1.4f
                if (withinDoubleTapWindow) {
                    // Defer LEFT DOWN until finger moves past drag slop or crosses hold threshold
                    // so rapid double-taps emit two clean synchronous clicks without accidental drags.
                    gesture = PointerGesture.ONE_FINGER_DOUBLE_TAP_MAYBE_DRAG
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
                        gesture == PointerGesture.ONE_FINGER_DOUBLE_TAP_MAYBE_DRAG ||
                        gesture == PointerGesture.ONE_FINGER_LONG_PRESS_READY ||
                        gesture == PointerGesture.ONE_FINGER_MOVE ||
                        gesture == PointerGesture.ONE_FINGER_DRAG)
                ) {
                    val p = ptrs[0]
                    if (p.id != activeSinglePointerId) {
                        activeSinglePointerId = p.id
                        prevSingleX = p.x
                        prevSingleY = p.y
                        return true
                    }
                    val dx = p.x - prevSingleX
                    val dy = p.y - prevSingleY
                    prevSingleX = p.x
                    prevSingleY = p.y

                    if (gesture == PointerGesture.ONE_FINGER_MAYBE_TAP) {
                        val moved = hypot(p.x - downStartX, p.y - downStartY)
                        if (moved <= touchSlopPx) {
                            checkLongPress(t)
                        } else {
                            gesture = PointerGesture.ONE_FINGER_MOVE
                        }
                    }

                    if (gesture == PointerGesture.ONE_FINGER_DOUBLE_TAP_MAYBE_DRAG) {
                        val moved = hypot(p.x - downStartX, p.y - downStartY)
                        if (moved > touchSlopPx * DOUBLE_TAP_DRAG_SLOP_RATIO ||
                            (t - gestureStartTimeMs) >= DOUBLE_TAP_HOLD_DRAG_MS
                        ) {
                            gesture = PointerGesture.ONE_FINGER_DRAG
                            pressMouseButton(FfiMouseButton.LEFT)
                            val (fx, fy) = feedbackPointForCursor(p.x, p.y)
                            dispatcher.onTouchFeedback(TouchFeedbackEvent(TouchFeedbackType.DRAG_START, fx, fy, t))
                        }
                    }

                    if (gesture == PointerGesture.ONE_FINGER_LONG_PRESS_READY &&
                        hypot(p.x - downStartX, p.y - downStartY) > touchSlopPx * 0.7f
                    ) {
                        gesture = PointerGesture.ONE_FINGER_DRAG
                        pressMouseButton(FfiMouseButton.LEFT)
                        val (fx, fy) = feedbackPointForCursor(p.x, p.y)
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
                    handleTwoFingerMove(ptrs, dt)
                } else if (ptrs.size >= 3 &&
                    (gesture == PointerGesture.THREE_FINGER_MAYBE_TAP_OR_PAN ||
                        gesture == PointerGesture.THREE_FINGER_PAN)
                ) {
                    handleThreeFingerMove(ptrs)
                }
            }

            TouchActionType.POINTER_UP -> {
                val upPtr = ptrs.getOrNull(frame.actionIndex)
                if (upPtr != null && upPtr.id == activeSinglePointerId) {
                    val remaining = ptrs.firstOrNull { it.id != upPtr.id }
                    if (remaining != null) {
                        activeSinglePointerId = remaining.id
                        prevSingleX = remaining.x
                        prevSingleY = remaining.y
                    } else {
                        activeSinglePointerId = MotionEvent.INVALID_POINTER_ID
                    }
                }
                handleMultiFingerPointerUp(t)
            }

            TouchActionType.POINTER_CANCEL -> {
                val canceledPtr = ptrs.getOrNull(frame.actionIndex)
                val remaining = if (canceledPtr != null) {
                    ptrs.filter { it.id != canceledPtr.id }
                } else {
                    emptyList()
                }
                stopInertialScroll()
                when {
                    remaining.isEmpty() -> {
                        releaseAllMouseButtons()
                        gesture = PointerGesture.IDLE
                        activeSinglePointerId = MotionEvent.INVALID_POINTER_ID
                    }

                    remaining.size == 1 -> {
                        val p = remaining[0]
                        val keepDrag = gesture == PointerGesture.ONE_FINGER_DRAG && p.id == activeSinglePointerId
                        if (!keepDrag) {
                            releaseAllMouseButtons()
                            gesture = PointerGesture.ONE_FINGER_MOVE
                        }
                        activeSinglePointerId = p.id
                        prevSingleX = p.x
                        prevSingleY = p.y
                        downStartX = p.x
                        downStartY = p.y
                        lastEventTimeMs = t
                    }

                    remaining.size == 2 -> {
                        enterTwoFingerGesture(remaining, t)
                    }

                    else -> {
                        enterThreeFingerGesture(remaining, t)
                    }
                }
            }

            TouchActionType.UP -> {
                when (gesture) {
                    PointerGesture.ONE_FINGER_MAYBE_TAP -> {
                        // Zero tap dead zone: any stationary release < longPressMs ALWAYS fires Left Click!
                        if ((t - gestureStartTimeMs) >= settings.longPressMs) {
                            clickMouseButton(FfiMouseButton.RIGHT)
                            val (fx, fy) = feedbackPointForCursor(ptrs[0].x, ptrs[0].y)
                            dispatcher.onTouchFeedback(TouchFeedbackEvent(TouchFeedbackType.RIGHT_CLICK, fx, fy, t))
                        } else {
                            clickMouseButton(FfiMouseButton.LEFT)
                            val (fx, fy) = feedbackPointForCursor(ptrs[0].x, ptrs[0].y)
                            dispatcher.onTouchFeedback(TouchFeedbackEvent(TouchFeedbackType.LEFT_CLICK, fx, fy, t))
                            lastTapUpTimeMs = t
                            lastTapUpX = ptrs[0].x
                            lastTapUpY = ptrs[0].y
                        }
                    }

                    PointerGesture.ONE_FINGER_DOUBLE_TAP_MAYBE_DRAG -> {
                        // Rapid second tap lifted before drag slop/hold: emit crisp synchronous click!
                        syncHostCursorToVisiblePointer()
                        dispatcher.sendMouseClickImmediate(FfiMouseButton.LEFT)
                        val (fx, fy) = feedbackPointForCursor(ptrs[0].x, ptrs[0].y)
                        dispatcher.onTouchFeedback(TouchFeedbackEvent(TouchFeedbackType.LEFT_CLICK, fx, fy, t))
                        lastTapUpTimeMs = 0L
                    }

                    PointerGesture.ONE_FINGER_LONG_PRESS_READY -> {
                        clickMouseButton(FfiMouseButton.RIGHT)
                        val (fx, fy) = feedbackPointForCursor(ptrs[0].x, ptrs[0].y)
                        dispatcher.onTouchFeedback(TouchFeedbackEvent(TouchFeedbackType.RIGHT_CLICK, fx, fy, t))
                    }

                    PointerGesture.ONE_FINGER_DRAG -> {
                        releaseMouseButton(FfiMouseButton.LEFT)
                    }

                    PointerGesture.TWO_FINGER_MAYBE_TAP_OR_SCROLL -> {
                        if ((t - gestureStartTimeMs) <= TWO_FINGER_TAP_TIMEOUT_MS) {
                            clickMouseButton(FfiMouseButton.RIGHT)
                            val (fx, fy) = feedbackPointForCursor(prevMidX, prevMidY)
                            dispatcher.onTouchFeedback(TouchFeedbackEvent(TouchFeedbackType.RIGHT_CLICK, fx, fy, t))
                        }
                    }

                    PointerGesture.TWO_FINGER_SCROLL -> {
                        val pauseMs = (t - lastScrollMoveTimeMs).coerceAtLeast(0L)
                        val speed = hypot(inertiaVelX, inertiaVelY)
                        if (WheelScrollIntegrator.shouldLaunchInertia(speed, pauseMs, density)) {
                            val maxVel = WheelScrollIntegrator.MAX_INERTIA_VEL_DP_PER_SEC * density
                            inertiaVelX = inertiaVelX.coerceIn(-maxVel, maxVel)
                            inertiaVelY = inertiaVelY.coerceIn(-maxVel, maxVel)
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
                activeSinglePointerId = MotionEvent.INVALID_POINTER_ID
            }

            TouchActionType.CANCEL -> {
                releaseAllMouseButtons()
                stopInertialScroll()
                gesture = PointerGesture.IDLE
                activeSinglePointerId = MotionEvent.INVALID_POINTER_ID
            }
        }
        return true
    }

    private fun applyCursorScreenDeltaAndAutoPan(
        dxPx: Float,
        dyPx: Float,
        autoPanZoom: Boolean = true,
    ): Pair<Float, Float> {
        val rect = viewportTransform.aspectFitRect()
        val denomW = (rect.width * viewportTransform.scale).coerceAtLeast(1f)
        val denomH = (rect.height * viewportTransform.scale).coerceAtLeast(1f)
        val (curX, curY) = currentCursorNormalized()
        val nextX = (curX + dxPx / denomW).coerceIn(0f, 1f)
        val nextY = (curY + dyPx / denomH).coerceIn(0f, 1f)
        fallbackCursorNormX = nextX
        fallbackCursorNormY = nextY

        dispatcher.onLocalCursorAbs(nextX, nextY)
        dispatcher.sendMouseMoveAbs(normalizedToU16(nextX), normalizedToU16(nextY))

        if (autoPanZoom && settings.cursorFollowOnZoom && viewportTransform.scale > ZOOM_PAN_THRESHOLD) {
            val updated = viewportTransform.ensureNormalizedPointVisible(nextX, nextY)
            if (updated != viewportTransform) {
                viewportTransform = updated
                dispatcher.onViewportTransformChanged(viewportTransform)
            }
        }
        return nextX to nextY
    }

    /**
     * Integrates smooth accelerated trackpad deltas directly into clamped normalized desktop
     * coordinates `[0, 1]` and sends `MouseMoveAbs` (strictly within the captured Windows display).
     *
     * This keeps the visible local cursor and real Windows cursor 100% locked pixel-for-pixel,
     * avoids Windows Enhance-Pointer-Precision attenuation on slow aiming moves, and prevents
     * the pointer from ever escaping onto an uncaptured secondary monitor.
     */
    private fun emitTrackpadMove(dx: Float, dy: Float, dtMs: Long) {
        val dist = hypot(dx, dy)
        if (!dist.isFinite() || dist == 0f) return
        val gain = computeAccelerationGain(dist, dtMs, density) * settings.pointerSensitivity
        applyCursorScreenDeltaAndAutoPan(dx * gain, dy * gain)
    }

    private fun buildActiveTouchCancels(out: MutableList<FfiTouchPoint>) {
        for ((id, pt) in activeTouchPointers) {
            if (out.size >= MAX_TOUCH_POINTERS) {
                dispatcher.sendTouchEvent(out.toList())
                out.clear()
            }
            out.add(FfiTouchPoint(id.toUInt(), FfiTouchPhase.CANCEL, pt.u16X, pt.u16Y))
        }
    }

    private fun cancelActiveDirectTouches() {
        if (activeTouchPointers.isEmpty()) return
        val cancelBatch = ArrayList<FfiTouchPoint>(activeTouchPointers.size.coerceAtMost(MAX_TOUCH_POINTERS))
        buildActiveTouchCancels(cancelBatch)
        activeTouchPointers.clear()
        if (cancelBatch.isNotEmpty()) {
            dispatcher.sendTouchEvent(cancelBatch)
        }
    }

    /**
     * Pure 1:1 native Windows multi-touch passthrough (1–10 simultaneous pointers).
     * When [zoomEnabled] is `false` (default), 2-finger gestures NEVER accidentally zoom the
     * viewport; when [zoomEnabled] is `true`, 2-finger gestures smoothly pinch-zoom & pan.
     */
    private fun handleDirectTouchFrame(frame: TouchFrame): Boolean {
        val ptrs = frame.pointers
        val actionPtr = if (frame.actionIndex in ptrs.indices) ptrs[frame.actionIndex] else null
        val isExtraPointerAction = (frame.action == TouchActionType.POINTER_DOWN ||
            frame.action == TouchActionType.POINTER_UP ||
            frame.action == TouchActionType.POINTER_CANCEL) &&
            frame.actionIndex >= MAX_TOUCH_POINTERS
        if (isExtraPointerAction) {
            return true
        }
        val cappedPtrs = if (ptrs.size > MAX_TOUCH_POINTERS) ptrs.take(MAX_TOUCH_POINTERS) else ptrs

        if (frame.action == TouchActionType.DOWN) {
            directTouchZoomActive = false
            suppressDirectTouchUntilAllUp = false
        } else if (suppressDirectTouchUntilAllUp) {
            if (frame.action == TouchActionType.UP || frame.action == TouchActionType.CANCEL) {
                suppressDirectTouchUntilAllUp = false
                directTouchZoomActive = false
                return true
            }
            if (zoomEnabled && frame.action == TouchActionType.POINTER_DOWN && cappedPtrs.size >= 2) {
                suppressDirectTouchUntilAllUp = false
            } else {
                return true
            }
        }

        // Explicit pinch-zoom & 2-finger pan when user enabled the `画面放大` switch
        if (zoomEnabled) {
            when (frame.action) {
                TouchActionType.POINTER_DOWN -> {
                    if (cappedPtrs.size >= 2) {
                        cancelActiveDirectTouches()
                        val (mx, my, span) = midpointAndSpan(cappedPtrs[0], cappedPtrs[1])
                        directTouchZoomActive = true
                        directZoomPrevMidX = mx
                        directZoomPrevMidY = my
                        directZoomPrevSpan = span
                        return true
                    }
                }
                TouchActionType.MOVE -> {
                    if (directTouchZoomActive) {
                        if (cappedPtrs.size >= 2) {
                            val (mx, my, span) = midpointAndSpan(cappedPtrs[0], cappedPtrs[1])
                            if (mx.isFinite() && my.isFinite() && span.isFinite()) {
                                val factor = if (directZoomPrevSpan > 1f && span > 1f) {
                                    span / directZoomPrevSpan
                                } else {
                                    1f
                                }
                                viewportTransform = viewportTransform.applyZoomAndPan(
                                    focusX = mx,
                                    focusY = my,
                                    zoomFactor = factor,
                                    panDeltaX = mx - directZoomPrevMidX,
                                    panDeltaY = my - directZoomPrevMidY,
                                )
                                dispatcher.onViewportTransformChanged(viewportTransform)
                                directZoomPrevMidX = mx
                                directZoomPrevMidY = my
                                directZoomPrevSpan = span
                            }
                        } else {
                            directTouchZoomActive = false
                            suppressDirectTouchUntilAllUp = true
                        }
                        return true
                    }
                }
                TouchActionType.POINTER_UP, TouchActionType.POINTER_CANCEL -> {
                    if (directTouchZoomActive) {
                        val remaining = if (actionPtr != null) {
                            cappedPtrs.filter { it.id != actionPtr.id }
                        } else {
                            emptyList()
                        }
                        if (remaining.size >= 2) {
                            val (mx, my, span) = midpointAndSpan(remaining[0], remaining[1])
                            if (mx.isFinite() && my.isFinite() && span.isFinite()) {
                                directZoomPrevMidX = mx
                                directZoomPrevMidY = my
                                directZoomPrevSpan = span
                            }
                        } else {
                            directTouchZoomActive = false
                            suppressDirectTouchUntilAllUp = true
                        }
                        return true
                    }
                }
                TouchActionType.UP, TouchActionType.CANCEL -> {
                    if (directTouchZoomActive) {
                        directTouchZoomActive = false
                        suppressDirectTouchUntilAllUp = false
                        return true
                    }
                }
                else -> Unit
            }
        } else if (directTouchZoomActive) {
            directTouchZoomActive = false
            if (frame.action != TouchActionType.UP && frame.action != TouchActionType.CANCEL) {
                suppressDirectTouchUntilAllUp = true
            }
            return true
        }

        val batch = ArrayList<FfiTouchPoint>(cappedPtrs.size)

        when (frame.action) {
            TouchActionType.DOWN -> {
                cancelActiveDirectTouches()
                val p = cappedPtrs[0]
                if (viewportTransform.isScreenPointInsideVideo(p.x, p.y)) {
                    val norm = viewportTransform.screenToNormalized(p.x, p.y)
                    lastDirectTouchNorm = norm.normX to norm.normY
                    activeTouchPointers[p.id] = norm
                    batch.add(FfiTouchPoint(p.id.toUInt(), FfiTouchPhase.DOWN, norm.u16X, norm.u16Y))
                }
            }

            TouchActionType.POINTER_DOWN -> {
                for (p in cappedPtrs) {
                    val actionPtr = cappedPtrs.getOrNull(frame.actionIndex)
                    val isActive = activeTouchPointers.containsKey(p.id)
                    if (isActive) {
                        val norm = viewportTransform.screenToNormalized(p.x, p.y)
                        activeTouchPointers[p.id] = norm
                        batch.add(FfiTouchPoint(p.id.toUInt(), FfiTouchPhase.MOVE, norm.u16X, norm.u16Y))
                    } else if ((actionPtr == null || p.id == actionPtr.id) &&
                        viewportTransform.isScreenPointInsideVideo(p.x, p.y)
                    ) {
                        val norm = viewportTransform.screenToNormalized(p.x, p.y)
                        activeTouchPointers[p.id] = norm
                        batch.add(FfiTouchPoint(p.id.toUInt(), FfiTouchPhase.DOWN, norm.u16X, norm.u16Y))
                    }
                }
            }

            TouchActionType.MOVE -> {
                for (p in cappedPtrs) {
                    // Ignore orphan MOVE frames for pointer IDs never initiated via DOWN/POINTER_DOWN
                    // inside the rendered video area (e.g., black-bar taps or overlay leaks).
                    if (!activeTouchPointers.containsKey(p.id)) {
                        continue
                    }
                    val norm = viewportTransform.screenToNormalized(p.x, p.y)
                    activeTouchPointers[p.id] = norm
                    batch.add(FfiTouchPoint(p.id.toUInt(), FfiTouchPhase.MOVE, norm.u16X, norm.u16Y))
                }
            }

            TouchActionType.POINTER_UP -> {
                for (p in cappedPtrs) {
                    if (actionPtr != null && p.id == actionPtr.id) {
                        if (activeTouchPointers.remove(p.id) != null) {
                            val norm = viewportTransform.screenToNormalized(p.x, p.y)
                            batch.add(FfiTouchPoint(p.id.toUInt(), FfiTouchPhase.UP, norm.u16X, norm.u16Y))
                        }
                    } else if (activeTouchPointers.containsKey(p.id)) {
                        val norm = viewportTransform.screenToNormalized(p.x, p.y)
                        activeTouchPointers[p.id] = norm
                        batch.add(FfiTouchPoint(p.id.toUInt(), FfiTouchPhase.MOVE, norm.u16X, norm.u16Y))
                    }
                }
            }

            TouchActionType.POINTER_CANCEL -> {
                if (actionPtr == null) {
                    for (p in cappedPtrs) {
                        if (activeTouchPointers.remove(p.id) != null) {
                            val norm = viewportTransform.screenToNormalized(p.x, p.y)
                            batch.add(FfiTouchPoint(p.id.toUInt(), FfiTouchPhase.CANCEL, norm.u16X, norm.u16Y))
                        }
                    }
                    buildActiveTouchCancels(batch)
                    activeTouchPointers.clear()
                } else {
                    for (p in cappedPtrs) {
                        if (p.id == actionPtr.id) {
                            if (activeTouchPointers.remove(p.id) != null) {
                                val norm = viewportTransform.screenToNormalized(p.x, p.y)
                                batch.add(FfiTouchPoint(p.id.toUInt(), FfiTouchPhase.CANCEL, norm.u16X, norm.u16Y))
                            }
                        } else if (activeTouchPointers.containsKey(p.id)) {
                            val norm = viewportTransform.screenToNormalized(p.x, p.y)
                            activeTouchPointers[p.id] = norm
                            batch.add(FfiTouchPoint(p.id.toUInt(), FfiTouchPhase.MOVE, norm.u16X, norm.u16Y))
                        }
                    }
                }
            }

            TouchActionType.UP -> {
                for (p in cappedPtrs) {
                    if (activeTouchPointers.remove(p.id) != null) {
                        val norm = viewportTransform.screenToNormalized(p.x, p.y)
                        lastDirectTouchNorm = norm.normX to norm.normY
                        batch.add(FfiTouchPoint(p.id.toUInt(), FfiTouchPhase.UP, norm.u16X, norm.u16Y))
                    }
                }
                buildActiveTouchCancels(batch)
                activeTouchPointers.clear()
            }

            TouchActionType.CANCEL -> {
                for (p in cappedPtrs) {
                    if (activeTouchPointers.remove(p.id) != null) {
                        val norm = viewportTransform.screenToNormalized(p.x, p.y)
                        batch.add(FfiTouchPoint(p.id.toUInt(), FfiTouchPhase.CANCEL, norm.u16X, norm.u16Y))
                    }
                }
                buildActiveTouchCancels(batch)
                activeTouchPointers.clear()
            }
        }

        if (batch.isNotEmpty()) {
            dispatcher.sendTouchEvent(batch)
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
