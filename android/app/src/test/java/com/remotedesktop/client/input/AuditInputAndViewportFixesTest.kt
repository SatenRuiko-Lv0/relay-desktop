package com.remotedesktop.client.input

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.core_client_ffi.FfiMouseButton
import uniffi.core_client_ffi.FfiTouchPhase
import uniffi.core_client_ffi.FfiTouchPoint
import kotlin.math.abs

class AuditInputAndViewportFixesTest {

    private class RecordingDispatcher : TouchInputDispatcher {
        val relMoves = mutableListOf<Pair<Int, Int>>()
        val absMoves = mutableListOf<Pair<UShort, UShort>>()
        val buttons = mutableListOf<Pair<FfiMouseButton, Boolean>>()
        val wheels = mutableListOf<Pair<Short, Short>>()
        val touchBatches = mutableListOf<List<FfiTouchPoint>>()
        val localCursorAbs = mutableListOf<Pair<Float, Float>>()
        val transforms = mutableListOf<ViewportTransform>()
        val feedbackEvents = mutableListOf<TouchFeedbackEvent>()
        var simulatedCursorNorm: Pair<Float, Float> = 0.5f to 0.5f

        override fun sendMouseMoveRel(dx: Int, dy: Int) {
            relMoves.add(dx to dy)
        }

        override fun sendMouseMoveAbs(x: UShort, y: UShort) {
            absMoves.add(x to y)
        }

        override fun sendMouseButton(button: FfiMouseButton, pressed: Boolean) {
            buttons.add(button to pressed)
        }

        override fun sendMouseWheel(dx: Short, dy: Short) {
            wheels.add(dx to dy)
        }

        override fun sendTouchEvent(points: List<FfiTouchPoint>) {
            touchBatches.add(points)
        }

        override fun onLocalCursorDelta(dxNorm: Float, dyNorm: Float) {
            simulatedCursorNorm = (simulatedCursorNorm.first + dxNorm).coerceIn(0f, 1f) to
                (simulatedCursorNorm.second + dyNorm).coerceIn(0f, 1f)
        }

        override fun onLocalCursorAbs(normX: Float, normY: Float) {
            localCursorAbs.add(normX to normY)
            simulatedCursorNorm = normX.coerceIn(0f, 1f) to normY.coerceIn(0f, 1f)
        }

        override fun getLocalCursorNormalized(): Pair<Float, Float> = simulatedCursorNorm

        override fun onViewportTransformChanged(transform: ViewportTransform) {
            transforms.add(transform)
        }

        override fun onTouchFeedback(event: TouchFeedbackEvent) {
            feedbackEvents.add(event)
        }
    }

    @Test
    fun `INP-04 direct touch POINTER_CANCEL cancels only rejected palm pointer without spurious DOWN`() {
        val disp = RecordingDispatcher()
        val engine = TouchEngine(
            disp,
            ViewportTransform(viewWidth = 2400f, viewHeight = 1080f, videoWidth = 1920f, videoHeight = 1080f),
        )
        engine.setInputMode(InputMode.DIRECT_TOUCH)

        // Finger 0 touches down, palm touches inside desktop right edge as pointer 1, OS cancels pointer 1 via POINTER_CANCEL
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 10L, listOf(PointerSample(0, 800f, 540f))))
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_DOWN,
                1,
                20L,
                listOf(PointerSample(0, 800f, 540f), PointerSample(1, 2100f, 900f)),
            )
        )
        disp.touchBatches.clear()

        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_CANCEL,
                1,
                30L,
                listOf(PointerSample(0, 810f, 540f), PointerSample(1, 2100f, 900f)),
            )
        )
        assertEquals(1, disp.touchBatches.size)
        val cancelBatch = disp.touchBatches[0]
        assertEquals(2, cancelBatch.size)
        assertEquals(FfiTouchPhase.MOVE, cancelBatch.first { it.id == 0u }.phase)
        assertEquals(FfiTouchPhase.CANCEL, cancelBatch.first { it.id == 1u }.phase)

        // Subsequent MOVE of finger 0 MUST remain MOVE (never re-inject a synthetic DOWN click!)
        disp.touchBatches.clear()
        engine.onTouchFrame(TouchFrame(TouchActionType.MOVE, 0, 46L, listOf(PointerSample(0, 860f, 540f))))
        assertEquals(1, disp.touchBatches.size)
        assertEquals(1, disp.touchBatches[0].size)
        assertEquals(0u, disp.touchBatches[0][0].id)
        assertEquals(FfiTouchPhase.MOVE, disp.touchBatches[0][0].phase)
    }

    @Test
    fun `INP-04 trackpad POINTER_CANCEL preserves remaining finger tracking without stray clicks or IDLE dead state`() {
        val disp = RecordingDispatcher()
        val engine = TouchEngine(
            disp,
            ViewportTransform(viewWidth = 2400f, viewHeight = 1080f, videoWidth = 1920f, videoHeight = 1080f),
            touchSlopPx = 30f,
            density = 3f,
        )

        // Finger 0 moves cursor, palm touches down (id=1), OS cancels palm via POINTER_CANCEL
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 100L, listOf(PointerSample(0, 500f, 500f))))
        engine.onTouchFrame(TouchFrame(TouchActionType.MOVE, 0, 116L, listOf(PointerSample(0, 560f, 500f))))
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_DOWN,
                1,
                125L,
                listOf(PointerSample(0, 560f, 500f), PointerSample(1, 2200f, 950f)),
            )
        )
        disp.buttons.clear()
        disp.absMoves.clear()

        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_CANCEL,
                1,
                140L,
                listOf(PointerSample(0, 565f, 500f), PointerSample(1, 2200f, 950f)),
            )
        )
        assertTrue("Palm POINTER_CANCEL must NOT emit synthetic RMB click", disp.buttons.isEmpty())

        // Remaining finger 0 continues moving -> cursor MUST keep moving (not dead IDLE!)
        engine.onTouchFrame(TouchFrame(TouchActionType.MOVE, 0, 156L, listOf(PointerSample(0, 665f, 520f))))
        assertTrue("Remaining finger must keep moving cursor after palm POINTER_CANCEL", disp.absMoves.isNotEmpty())

        // Lifting finger 0 after moving must not emit stray clicks
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 172L, listOf(PointerSample(0, 665f, 520f))))
        assertTrue("Lift after palm-recovered move must not emit stray click", disp.buttons.isEmpty())
    }

    @Test
    fun `INP-04 trackpad POINTER_CANCEL from three fingers restores two-finger scrolling cleanly`() {
        val disp = RecordingDispatcher()
        val engine = TouchEngine(
            disp,
            ViewportTransform(viewWidth = 2400f, viewHeight = 1080f, videoWidth = 1920f, videoHeight = 1080f),
            touchSlopPx = 24f,
            density = 2f,
        )

        val p0 = PointerSample(0, 500f, 500f)
        val p1 = PointerSample(1, 650f, 500f)
        val p2 = PointerSample(2, 2200f, 950f) // palm
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 10L, listOf(p0)))
        engine.onTouchFrame(TouchFrame(TouchActionType.POINTER_DOWN, 1, 20L, listOf(p0, p1)))
        engine.onTouchFrame(TouchFrame(TouchActionType.POINTER_DOWN, 2, 30L, listOf(p0, p1, p2)))
        engine.onTouchFrame(TouchFrame(TouchActionType.POINTER_CANCEL, 2, 40L, listOf(p0, p1, p2)))

        // Remaining 2 fingers scroll vertically -> must emit wheel events
        disp.wheels.clear()
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.MOVE,
                0,
                56L,
                listOf(PointerSample(0, 500f, 600f), PointerSample(1, 650f, 600f)),
            )
        )
        assertTrue("Remaining 2 fingers must scroll after 3rd palm POINTER_CANCEL", disp.wheels.isNotEmpty())
        assertEquals(0, disp.feedbackEvents.count { it.type == TouchFeedbackType.THREE_FINGER_KEYBOARD })
    }

    @Test
    fun `INP-05 two-finger scroll scales by density, locks vertical axis, caps same-ms inertia velocity, and guards NaN`() {
        fun totalVerticalWheelForDpSwipe(density: Float, swipeDp: Float): Pair<List<Pair<Short, Short>>, Int> {
            val disp = RecordingDispatcher()
            val engine = TouchEngine(
                disp,
                touchSlopPx = 14f * density,
                density = density,
            )
            val dxPx = 8f * density // minor unintended horizontal wobble
            val dyPx = swipeDp * density
            engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 100L, listOf(PointerSample(0, 400f, 400f))))
            engine.onTouchFrame(
                TouchFrame(
                    TouchActionType.POINTER_DOWN,
                    1,
                    105L,
                    listOf(PointerSample(0, 400f, 400f), PointerSample(1, 400f + 80f * density, 400f)),
                )
            )
            engine.onTouchFrame(
                TouchFrame(
                    TouchActionType.MOVE,
                    0,
                    121L,
                    listOf(
                        PointerSample(0, 400f + dxPx, 400f + dyPx),
                        PointerSample(1, 400f + 80f * density + dxPx, 400f + dyPx),
                    ),
                )
            )
            val totalY = disp.wheels.sumOf { it.second.toInt() }
            return disp.wheels to totalY
        }

        val (wheels1x, total1x) = totalVerticalWheelForDpSwipe(density = 1f, swipeDp = 50f)
        val (wheels3x, total3x) = totalVerticalWheelForDpSwipe(density = 3f, swipeDp = 50f)

        assertTrue("Expected non-zero wheel notches at 1x ($total1x)", total1x > 0)
        assertEquals("Density-scaled 1x and 3x swipes of identical dp must produce identical wheel travel", total1x, total3x)
        assertTrue(
            "Vertical axis lock must suppress stray HWHEEL on slight X wobble",
            wheels3x.all { it.first.toInt() == 0 },
        )
        assertTrue(
            "Wheel output must emit crisp WheelScrollIntegrator notches (no ±1 sub-notch spam)",
            wheels3x.all { abs(it.second.toInt()) >= WheelScrollIntegrator.DEFAULT_NOTCH_DELTA },
        )

        // Same-millisecond batched historical samples must cap inertia velocity (no runaway fling!)
        val capDisp = RecordingDispatcher()
        val capEngine = TouchEngine(capDisp, touchSlopPx = 30f, density = 3f)
        capEngine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 1000L, listOf(PointerSample(0, 300f, 300f))))
        capEngine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_DOWN,
                1,
                1001L,
                listOf(PointerSample(0, 300f, 300f), PointerSample(1, 500f, 300f)),
            )
        )
        // Huge jump arriving in same ms (dt coerced to >= 1ms -> velDt floored & capped)
        capEngine.onTouchFrame(
            TouchFrame(
                TouchActionType.MOVE,
                0,
                1001L,
                listOf(PointerSample(0, 300f, 900f), PointerSample(1, 500f, 900f)),
            )
        )
        capEngine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_UP,
                1,
                1002L,
                listOf(PointerSample(0, 300f, 900f), PointerSample(1, 500f, 900f)),
            )
        )
        capDisp.wheels.clear()
        var ticks = 0
        while (capEngine.tickInertialScroll(16L) && ticks < 200) {
            ticks++
        }
        assertFalse("Capped inertia must settle cleanly within bounded ticks", capEngine.isInertialScrollActive())
        val flingTotal = capDisp.wheels.sumOf { abs(it.second.toInt()) }
        assertTrue("Fling total must be strictly bounded (got $flingTotal)", flingTotal in 100..6000)

        // Non-finite pointer samples must never throw IllegalArgumentException
        capEngine.onTouchFrame(
            TouchFrame(
                TouchActionType.MOVE,
                0,
                1020L,
                listOf(PointerSample(0, Float.NaN, Float.POSITIVE_INFINITY), PointerSample(1, 500f, 500f)),
            )
        )
    }

    @Test
    fun `INP-05 locked two-finger scroll resists finger-span drift and pinch threshold scales with density`() {
        val disp = RecordingDispatcher()
        val vp = ViewportTransform(viewWidth = 2400f, viewHeight = 1080f, videoWidth = 1920f, videoHeight = 1080f)
        val engine = TouchEngine(disp, vp, touchSlopPx = 42f, density = 3f)
        engine.setZoomEnabled(true)

        // 1) Start 2-finger vertical scroll with initial span = 200px
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 100L, listOf(PointerSample(0, 400f, 400f))))
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_DOWN,
                1,
                105L,
                listOf(PointerSample(0, 400f, 400f), PointerSample(1, 600f, 400f)),
            )
        )
        // Cross scroll slop (> 42 * 0.75 = 31.5px) cleanly into TWO_FINGER_SCROLL
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.MOVE,
                0,
                121L,
                listOf(PointerSample(0, 400f, 470f), PointerSample(1, 600f, 470f)),
            )
        )
        assertEquals(1.0f, engine.viewportTransform.scale, 1e-4f)
        assertTrue(disp.wheels.isNotEmpty())

        // Continue scrolling while fingers naturally drift 45px apart (> old 28px & > 14% of 200px) -> MUST stay scrolling, NOT hijack into PINCH_ZOOM!
        val wheelsBefore = disp.wheels.size
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.MOVE,
                0,
                137L,
                listOf(PointerSample(0, 377f, 560f), PointerSample(1, 622f, 560f)),
            )
        )
        assertEquals("Locked TWO_FINGER_SCROLL must not be hijacked into pinch-zoom", 1.0f, engine.viewportTransform.scale, 1e-4f)
        assertTrue("Scroll must keep emitting wheel deltas during finger drift", disp.wheels.size > wheelsBefore)
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 150L, listOf(PointerSample(0, 377f, 560f))))

        // 2) From rest at 3x density (pinch threshold = 16dp * 3 = 48px): 32px span drift does NOT enter pinch
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 500L, listOf(PointerSample(0, 400f, 400f))))
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_DOWN,
                1,
                505L,
                listOf(PointerSample(0, 400f, 400f), PointerSample(1, 560f, 400f)),
            )
        )
        // Span changes from 160 -> 192 (+32px, +20%, < 48px density-scaled threshold)
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.MOVE,
                0,
                521L,
                listOf(PointerSample(0, 384f, 400f), PointerSample(1, 576f, 400f)),
            )
        )
        assertEquals("32px drift at 3x density (< 16dp=48px) must not trigger pinch", 1.0f, engine.viewportTransform.scale, 1e-4f)

        // Deliberate pinch past 48px (160 -> 260, +100px) MUST trigger pinch zoom
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.MOVE,
                0,
                537L,
                listOf(PointerSample(0, 350f, 400f), PointerSample(1, 610f, 400f)),
            )
        )
        assertTrue("Deliberate pinch past 16dp must scale viewport", engine.viewportTransform.scale > 1.2f)
    }

    @Test
    fun `INP-06 viewport pan bounds never expose letterbox black voids on 20-9 landscape or portrait`() {
        // 1) 20:9 Landscape (2400x1080) showing 16:9 video (base.width = 1920, base.height = 1080)
        val landscapeBase = ViewportTransform(
            viewWidth = 2400f,
            viewHeight = 1080f,
            videoWidth = 1920f,
            videoHeight = 1080f,
        )
        // At 1.2x: 1920 * 1.2 = 2304 < 2400 -> horizontal pan MUST clamp to 0 (no black void drag!)
        val landscape12x = landscapeBase.copy(scale = 1.2f, panX = 500f, panY = 500f).clamped()
        assertEquals(0f, landscape12x.panX, 1e-3f)
        assertEquals((1080f * 1.2f - 1080f) * 0.5f, landscape12x.panY, 1e-3f)

        // At 1.5x: 1920 * 1.5 = 2880 -> exact maxPanX = (2880 - 2400) / 2 = 240f (NOT old 480f!)
        val landscape15xLeft = landscapeBase.copy(scale = 1.5f, panX = 999f).clamped()
        assertEquals(240f, landscape15xLeft.panX, 1e-3f)
        assertEquals("Left desktop edge must sit flush at x=0 with zero black void", 0f, landscape15xLeft.normalizedToScreen(0f, 0.5f).first, 1e-2f)

        val landscape15xRight = landscapeBase.copy(scale = 1.5f, panX = -999f).clamped()
        assertEquals(-240f, landscape15xRight.panX, 1e-3f)
        assertEquals("Right desktop edge must sit flush at x=2400", 2400f, landscape15xRight.normalizedToScreen(1f, 0.5f).first, 1e-2f)

        // Cursor-follow auto-pan near edge must also respect exact flush bounds
        val followed = landscapeBase.copy(scale = 1.5f).clamped().ensureNormalizedPointVisible(0f, 0.5f)
        assertTrue("ensureNormalizedPointVisible must never pull black void onto screen", followed.normalizedToScreen(0f, 0.5f).first <= 0.01f)

        // 2) 20:9 Portrait (1080x2400) showing 16:9 video (base.width = 1080, base.height = 607.5)
        val portraitBase = ViewportTransform(
            viewWidth = 1080f,
            viewHeight = 2400f,
            videoWidth = 1920f,
            videoHeight = 1080f,
        )
        // At 2.0x: 607.5 * 2 = 1215 < 2400 -> vertical pan MUST clamp to 0!
        val portrait2x = portraitBase.copy(scale = 2.0f, panX = 999f, panY = 999f).clamped()
        assertEquals(540f, portrait2x.panX, 1e-3f)
        assertEquals(0f, portrait2x.panY, 1e-3f)

        // At 5.0x: 607.5 * 5 = 3037.5 -> exact maxPanY = (3037.5 - 2400) / 2 = 318.75f
        val portrait5x = portraitBase.copy(scale = 5.0f, panY = 999f).clamped()
        assertEquals(318.75f, portrait5x.panY, 1e-2f)
        assertEquals("Top desktop edge must sit flush at y=0", 0f, portrait5x.normalizedToScreen(0.5f, 0f).second, 1e-2f)
    }
}
