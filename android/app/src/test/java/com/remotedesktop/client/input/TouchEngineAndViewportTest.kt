package com.remotedesktop.client.input

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.core_client_ffi.FfiMouseButton
import uniffi.core_client_ffi.FfiTouchPhase
import uniffi.core_client_ffi.FfiTouchPoint

class TouchEngineAndViewportTest {

    private class RecordingDispatcher : TouchInputDispatcher {
        val relMoves = mutableListOf<Pair<Int, Int>>()
        val absMoves = mutableListOf<Pair<UShort, UShort>>()
        val buttons = mutableListOf<Pair<FfiMouseButton, Boolean>>()
        val wheels = mutableListOf<Pair<Short, Short>>()
        val touchBatches = mutableListOf<List<FfiTouchPoint>>()
        val localCursorDeltas = mutableListOf<Pair<Float, Float>>()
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
            localCursorDeltas.add(dxNorm to dyNorm)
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
    fun `viewport transform clamps scale and sanitizes non-finite inputs`() {
        val vp = ViewportTransform(
            viewWidth = 1080f,
            viewHeight = 1920f,
            videoWidth = 1920f,
            videoHeight = 1080f,
            scale = 12f,
            panX = Float.NaN,
            panY = Float.POSITIVE_INFINITY,
        ).clamped()

        assertEquals(ViewportTransform.MAX_SCALE, vp.scale, 1e-4f)
        assertTrue(vp.panX.isFinite())
        assertTrue(vp.panY.isFinite())

        val minVp = vp.copy(scale = 0.2f).clamped()
        assertEquals(ViewportTransform.MIN_SCALE, minVp.scale, 1e-4f)
        assertEquals(0f, minVp.panX, 1e-4f)
        assertEquals(0f, minVp.panY, 1e-4f)
    }

    @Test
    fun `inverse matrix maps screen coordinates accurately before clamping`() {
        // 1920x1080 video aspect-fit inside 1080x1920 view -> width=1080, height=607.5, top=656.25
        val base = ViewportTransform(
            viewWidth = 1080f,
            viewHeight = 1920f,
            videoWidth = 1920f,
            videoHeight = 1080f,
        )
        val zoomed = base.applyZoomAndPan(
            focusX = 540f,
            focusY = 960f,
            zoomFactor = 2.0f,
            panDeltaX = 120f,
            panDeltaY = -80f,
        )
        assertEquals(2.0f, zoomed.scale, 1e-4f)

        // Round-trip forward -> inverse for arbitrary normalized point
        val (sx, sy) = zoomed.normalizedToScreen(0.25f, 0.75f)
        val back = zoomed.screenToNormalized(sx, sy)
        assertEquals(0.25f, back.normX, 1e-3f)
        assertEquals(0.75f, back.normY, 1e-3f)

        // Outside aspect-fit video bounds -> clamped to [0, 65535] AFTER inverse transform
        val topOutside = base.screenToNormalized(540f, 10f)
        assertEquals(0.toUShort(), topOutside.u16Y)
        val bottomRightOutside = base.screenToNormalized(2000f, 1910f)
        assertEquals(65535.toUShort(), bottomRightOutside.u16X)
        assertEquals(65535.toUShort(), bottomRightOutside.u16Y)
    }

    @Test
    fun `trackpad acceleration curve increases monotonically and stays finite`() {
        val slow = TouchEngine.computeAccelerationGain(2f, 16L)
        val medium = TouchEngine.computeAccelerationGain(20f, 16L)
        val fast = TouchEngine.computeAccelerationGain(120f, 16L)
        assertTrue(slow < medium)
        assertTrue(medium < fast)
        assertTrue(fast.isFinite())
    }

    @Test
    fun `trackpad gestures emit 1-tap LMB, 2-tap RMB, double-tap drag, and inertial scroll`() {
        val disp = RecordingDispatcher()
        val engine = TouchEngine(disp)

        // 1-finger tap -> LMB click
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 100L, listOf(PointerSample(0, 300f, 300f))))
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 160L, listOf(PointerSample(0, 302f, 301f))))
        assertEquals(
            listOf(FfiMouseButton.LEFT to true, FfiMouseButton.LEFT to false),
            disp.buttons,
        )

        // Double-tap-hold-move -> drag
        disp.buttons.clear()
        disp.relMoves.clear()
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 240L, listOf(PointerSample(0, 302f, 301f))))
        assertEquals(listOf(FfiMouseButton.LEFT to true), disp.buttons)
        engine.onTouchFrame(TouchFrame(TouchActionType.MOVE, 0, 256L, listOf(PointerSample(0, 342f, 321f))))
        assertTrue(disp.relMoves.isNotEmpty())
        assertTrue(disp.localCursorDeltas.isNotEmpty())
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 320L, listOf(PointerSample(0, 342f, 321f))))
        assertEquals(
            listOf(FfiMouseButton.LEFT to true, FfiMouseButton.LEFT to false),
            disp.buttons,
        )

        // 2-finger tap -> RMB click
        disp.buttons.clear()
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 1000L, listOf(PointerSample(0, 400f, 400f))))
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_DOWN,
                1,
                1010L,
                listOf(PointerSample(0, 400f, 400f), PointerSample(1, 500f, 400f)),
            )
        )
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_UP,
                1,
                1080L,
                listOf(PointerSample(0, 400f, 400f), PointerSample(1, 500f, 400f)),
            )
        )
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 1090L, listOf(PointerSample(0, 400f, 400f))))
        assertEquals(
            listOf(FfiMouseButton.RIGHT to true, FfiMouseButton.RIGHT to false),
            disp.buttons,
        )

        // 2-finger scroll + inertial decay
        disp.wheels.clear()
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 2000L, listOf(PointerSample(0, 400f, 400f))))
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_DOWN,
                1,
                2005L,
                listOf(PointerSample(0, 400f, 400f), PointerSample(1, 500f, 400f)),
            )
        )
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.MOVE,
                0,
                2021L,
                listOf(PointerSample(0, 400f, 460f), PointerSample(1, 500f, 460f)),
            )
        )
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_UP,
                1,
                2030L,
                listOf(PointerSample(0, 400f, 460f), PointerSample(1, 500f, 460f)),
            )
        )
        assertTrue(disp.wheels.isNotEmpty())
        assertTrue(engine.isInertialScrollActive())
        var ticks = 0
        while (engine.tickInertialScroll(16L) && ticks < 200) {
            ticks++
        }
        assertFalse(engine.isInertialScrollActive())
        assertTrue(ticks > 1)
    }

    @Test
    fun `direct touch caps at 10 pointers and cancels cleanly on mode switch`() {
        val disp = RecordingDispatcher()
        val engine = TouchEngine(disp)
        engine.setInputMode(InputMode.DIRECT_TOUCH)

        val twelvePointers = (0 until 12).map { i ->
            PointerSample(id = i, x = 100f + i * 40f, y = 960f)
        }
        engine.onTouchFrame(TouchFrame(TouchActionType.MOVE, 0, 100L, twelvePointers))
        assertEquals(1, disp.touchBatches.size)
        assertEquals(10, disp.touchBatches[0].size)

        // Switching back to trackpad must cancel all 10 active touch points
        engine.setInputMode(InputMode.TRACKPAD)
        assertEquals(2, disp.touchBatches.size)
        val cancelBatch = disp.touchBatches[1]
        assertEquals(10, cancelBatch.size)
        assertTrue(cancelBatch.all { it.phase == FfiTouchPhase.CANCEL })
    }

    @Test
    fun `pinch zoom scales viewport in trackpad mode`() {
        val disp = RecordingDispatcher()
        val engine = TouchEngine(
            disp,
            ViewportTransform(viewWidth = 1080f, viewHeight = 1920f, videoWidth = 1920f, videoHeight = 1080f)
        )
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 10L, listOf(PointerSample(0, 440f, 960f))))
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_DOWN,
                1,
                20L,
                listOf(PointerSample(0, 440f, 960f), PointerSample(1, 640f, 960f)),
            )
        )
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.MOVE,
                0,
                36L,
                listOf(PointerSample(0, 340f, 960f), PointerSample(1, 740f, 960f)),
            )
        )
        assertTrue(engine.viewportTransform.scale > 1.5f)
        assertTrue(engine.viewportTransform.scale <= ViewportTransform.MAX_SCALE)
    }

    @Test
    fun `direct touch pinch zoom cancels active touch pointers and cancelAllActiveInputs releases held drag`() {
        val disp = RecordingDispatcher()
        val engine = TouchEngine(
            disp,
            ViewportTransform(viewWidth = 1080f, viewHeight = 1920f, videoWidth = 1920f, videoHeight = 1080f)
        )
        engine.setInputMode(InputMode.DIRECT_TOUCH)
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 10L, listOf(PointerSample(0, 440f, 960f))))
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_DOWN,
                1,
                20L,
                listOf(PointerSample(0, 440f, 960f), PointerSample(1, 640f, 960f)),
            )
        )
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.MOVE,
                0,
                36L,
                listOf(PointerSample(0, 320f, 960f), PointerSample(1, 760f, 960f)),
            )
        )
        assertTrue(engine.viewportTransform.scale > 1.5f)
        assertTrue(disp.touchBatches.last().all { it.phase == FfiTouchPhase.CANCEL })

        // Switch to trackpad, start double-tap drag, and verify cancelAllActiveInputs releases LMB
        engine.setInputMode(InputMode.TRACKPAD)
        disp.buttons.clear()
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 100L, listOf(PointerSample(0, 500f, 500f))))
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 140L, listOf(PointerSample(0, 500f, 500f))))
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 200L, listOf(PointerSample(0, 500f, 500f))))
        assertEquals(listOf(FfiMouseButton.LEFT to true, FfiMouseButton.LEFT to false, FfiMouseButton.LEFT to true), disp.buttons)
        engine.cancelAllActiveInputs()
        assertEquals(FfiMouseButton.LEFT to false, disp.buttons.last())
    }

    @Test
    fun `surfaceViewTransform matches normalizedToScreen across portrait landscape zoom and pan`() {
        val configs = listOf(
            // Portrait rd_test (1080x2400) with 1920x1080 stream
            ViewportTransform(viewWidth = 1080f, viewHeight = 2400f, videoWidth = 1920f, videoHeight = 1080f),
            // Landscape (2400x1080) with 1920x1080 stream
            ViewportTransform(viewWidth = 2400f, viewHeight = 1080f, videoWidth = 1920f, videoHeight = 1080f),
            // 4:3 stream in portrait
            ViewportTransform(viewWidth = 1080f, viewHeight = 2400f, videoWidth = 1280f, videoHeight = 960f),
        )
        val scales = listOf(1.0f, 1.5f, 2.5f, 5.0f)
        val sampleNorms = listOf(0f to 0f, 0.25f to 0.75f, 0.5f to 0.5f, 1f to 1f)

        for (base in configs) {
            for (targetScale in scales) {
                val vp = if (targetScale == 1.0f) {
                    base
                } else {
                    base.applyZoomAndPan(
                        focusX = base.viewWidth * 0.4f,
                        focusY = base.viewHeight * 0.55f,
                        zoomFactor = targetScale,
                        panDeltaX = 110f,
                        panDeltaY = -75f,
                    )
                }
                val sv = vp.surfaceViewTransform()
                val rect = vp.aspectFitRect()
                assertEquals(rect.width, sv.layoutWidthPx, 1e-4f)
                assertEquals(rect.height, sv.layoutHeightPx, 1e-4f)
                assertEquals(0f, sv.pivotX, 1e-4f)
                assertEquals(0f, sv.pivotY, 1e-4f)
                assertEquals(vp.scale, sv.scaleX, 1e-4f)
                assertEquals(vp.scale, sv.scaleY, 1e-4f)

                for ((nx, ny) in sampleNorms) {
                    val (expectedX, expectedY) = vp.normalizedToScreen(nx, ny)
                    val (actualX, actualY) = sv.localNormalizedToScreen(nx, ny)
                    assertEquals("X mismatch for $vp at ($nx, $ny)", expectedX, actualX, 1e-3f)
                    assertEquals("Y mismatch for $vp at ($nx, $ny)", expectedY, actualY, 1e-3f)
                }
            }
        }
    }

    @Test
    fun `direct touch exits directInPinch on POINTER_UP and resumes 1-finger and 2-finger touch`() {
        val disp = RecordingDispatcher()
        val engine = TouchEngine(
            disp,
            ViewportTransform(viewWidth = 1080f, viewHeight = 2400f, videoWidth = 1920f, videoHeight = 1080f)
        )
        engine.setInputMode(InputMode.DIRECT_TOUCH)

        // Start 2-finger pinch
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 10L, listOf(PointerSample(0, 400f, 1200f))))
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_DOWN,
                1,
                20L,
                listOf(PointerSample(0, 400f, 1200f), PointerSample(1, 600f, 1200f)),
            )
        )
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.MOVE,
                0,
                36L,
                listOf(PointerSample(0, 250f, 1200f), PointerSample(1, 750f, 1200f)),
            )
        )
        assertTrue(engine.viewportTransform.scale > 1.5f)
        disp.touchBatches.clear()

        // Lift 1 finger (Android POINTER_UP still includes both pointers -> ptrs.size == 2)
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_UP,
                1,
                50L,
                listOf(PointerSample(0, 250f, 1200f), PointerSample(1, 750f, 1200f)),
            )
        )

        // Remaining 1-finger MOVE must now emit touch events again (DOWN/MOVE)
        engine.onTouchFrame(TouchFrame(TouchActionType.MOVE, 0, 66L, listOf(PointerSample(0, 300f, 1200f))))
        assertEquals(1, disp.touchBatches.size)
        assertEquals(1, disp.touchBatches[0].size)
        assertEquals(FfiTouchPhase.DOWN, disp.touchBatches[0][0].phase)

        // Subsequent 2-finger POINTER_DOWN without lifting finger 0 must also dispatch touch batch
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_DOWN,
                1,
                80L,
                listOf(PointerSample(0, 300f, 1200f), PointerSample(1, 500f, 1200f)),
            )
        )
        assertEquals(2, disp.touchBatches.size)
        assertEquals(2, disp.touchBatches[1].size)
    }

    @Test
    fun `trackpad POINTER_DOWN stops active inertial scroll immediately`() {
        val disp = RecordingDispatcher()
        val engine = TouchEngine(disp)

        // Trigger active inertial scroll via 2-finger scroll + POINTER_UP (keeping finger 0 down)
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 100L, listOf(PointerSample(0, 400f, 400f))))
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_DOWN,
                1,
                105L,
                listOf(PointerSample(0, 400f, 400f), PointerSample(1, 500f, 400f)),
            )
        )
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.MOVE,
                0,
                120L,
                listOf(PointerSample(0, 400f, 520f), PointerSample(1, 500f, 520f)),
            )
        )
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_UP,
                1,
                130L,
                listOf(PointerSample(0, 400f, 520f), PointerSample(1, 520f, 520f)),
            )
        )
        assertTrue(engine.isInertialScrollActive())

        // Touching down a 2nd finger must halt inertial scroll immediately
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_DOWN,
                1,
                150L,
                listOf(PointerSample(0, 400f, 520f), PointerSample(1, 550f, 520f)),
            )
        )
        assertFalse(engine.isInertialScrollActive())
    }

    @Test
    fun `trackpad long-press triggers RMB on lift and LMB drag when moved`() {
        val disp = RecordingDispatcher()
        val engine = TouchEngine(disp)

        // 1) Stationary long-press + release -> RMB click
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 100L, listOf(PointerSample(0, 400f, 500f))))
        assertTrue(engine.isWaitingForLongPress())
        assertTrue(engine.checkLongPress(520L))
        assertEquals(TouchFeedbackType.LONG_PRESS_ARMED, disp.feedbackEvents.last().type)

        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 560L, listOf(PointerSample(0, 402f, 501f))))
        assertEquals(
            listOf(FfiMouseButton.RIGHT to true, FfiMouseButton.RIGHT to false),
            disp.buttons,
        )
        assertEquals(TouchFeedbackType.RIGHT_CLICK, disp.feedbackEvents.last().type)

        // 2) Long-press + drag -> holds LMB while moving and releases on UP
        disp.buttons.clear()
        disp.relMoves.clear()
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 1000L, listOf(PointerSample(0, 400f, 500f))))
        assertTrue(engine.checkLongPress(1420L))
        engine.onTouchFrame(TouchFrame(TouchActionType.MOVE, 0, 1450L, listOf(PointerSample(0, 460f, 540f))))
        assertEquals(listOf(FfiMouseButton.LEFT to true), disp.buttons)
        assertTrue(disp.relMoves.isNotEmpty())
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 1500L, listOf(PointerSample(0, 460f, 540f))))
        assertEquals(
            listOf(FfiMouseButton.LEFT to true, FfiMouseButton.LEFT to false),
            disp.buttons,
        )
    }

    @Test
    fun `touch-mouse mode supports point-and-tap, long-press RMB, direct drag, and zoomed pan`() {
        val disp = RecordingDispatcher()
        val baseVp = ViewportTransform(viewWidth = 1080f, viewHeight = 1920f, videoWidth = 1920f, videoHeight = 1080f)
        val engine = TouchEngine(disp, baseVp)
        engine.setInputMode(InputMode.TOUCH_MOUSE)

        // 1) Tap -> abs move + LMB click
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 100L, listOf(PointerSample(0, 540f, 960f))))
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 150L, listOf(PointerSample(0, 542f, 960f))))
        assertEquals(1, disp.absMoves.size)
        assertEquals(listOf(FfiMouseButton.LEFT to true, FfiMouseButton.LEFT to false), disp.buttons)
        assertEquals(TouchFeedbackType.LEFT_CLICK, disp.feedbackEvents.last().type)

        // 2) Direct drag at 1.0x -> LMB held + abs moves + release
        disp.absMoves.clear()
        disp.buttons.clear()
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 600L, listOf(PointerSample(0, 300f, 960f))))
        engine.onTouchFrame(TouchFrame(TouchActionType.MOVE, 0, 620L, listOf(PointerSample(0, 380f, 960f))))
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 660L, listOf(PointerSample(0, 380f, 960f))))
        assertEquals(listOf(FfiMouseButton.LEFT to true, FfiMouseButton.LEFT to false), disp.buttons)
        assertTrue(disp.absMoves.size >= 2)

        // 3) Long-press release -> RMB at touch location
        disp.buttons.clear()
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 1200L, listOf(PointerSample(0, 500f, 960f))))
        assertTrue(engine.checkLongPress(1650L))
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 1700L, listOf(PointerSample(0, 500f, 960f))))
        assertEquals(listOf(FfiMouseButton.RIGHT to true, FfiMouseButton.RIGHT to false), disp.buttons)

        // 4) Zoom in to 2.5x -> single-finger drag pans viewport without pressing LMB
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 2000L, listOf(PointerSample(0, 440f, 960f))))
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_DOWN,
                1,
                2010L,
                listOf(PointerSample(0, 440f, 960f), PointerSample(1, 640f, 960f)),
            )
        )
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.MOVE,
                0,
                2030L,
                listOf(PointerSample(0, 290f, 960f), PointerSample(1, 790f, 960f)),
            )
        )
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 2050L, listOf(PointerSample(0, 290f, 960f))))
        assertTrue(engine.viewportTransform.scale > 2.0f)

        val panBefore = engine.viewportTransform.panX
        disp.buttons.clear()
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 2500L, listOf(PointerSample(0, 500f, 960f))))
        engine.onTouchFrame(TouchFrame(TouchActionType.MOVE, 0, 2520L, listOf(PointerSample(0, 650f, 960f))))
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 2560L, listOf(PointerSample(0, 650f, 960f))))
        assertTrue("1-finger drag while zoomed should pan viewport", engine.viewportTransform.panX != panBefore)
        assertTrue("1-finger pan must not click LMB", disp.buttons.isEmpty())
    }

    @Test
    fun `three-finger tap toggles keyboard and zoomed cursor-follow auto-pans viewport`() {
        val disp = RecordingDispatcher()
        val zoomedVp = ViewportTransform(
            viewWidth = 1080f,
            viewHeight = 1920f,
            videoWidth = 1920f,
            videoHeight = 1080f,
            scale = 2.5f,
            panX = 0f,
            panY = 0f,
        ).clamped()
        val engine = TouchEngine(disp, zoomedVp)

        // 3-finger tap emits THREE_FINGER_KEYBOARD and does not click mouse buttons
        val threePtrs = listOf(
            PointerSample(0, 300f, 900f),
            PointerSample(1, 500f, 900f),
            PointerSample(2, 700f, 900f),
        )
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 100L, threePtrs.take(1)))
        engine.onTouchFrame(TouchFrame(TouchActionType.POINTER_DOWN, 1, 105L, threePtrs.take(2)))
        engine.onTouchFrame(TouchFrame(TouchActionType.POINTER_DOWN, 2, 110L, threePtrs))
        engine.onTouchFrame(TouchFrame(TouchActionType.POINTER_UP, 2, 170L, threePtrs))
        engine.onTouchFrame(TouchFrame(TouchActionType.POINTER_UP, 1, 180L, threePtrs.take(2)))
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 190L, threePtrs.take(1)))
        assertEquals(1, disp.feedbackEvents.count { it.type == TouchFeedbackType.THREE_FINGER_KEYBOARD })
        assertTrue(disp.buttons.isEmpty())

        // Moving cursor near right edge while zoomed auto-pans viewport to keep pointer visible
        disp.simulatedCursorNorm = 0.85f to 0.5f
        val panBefore = engine.viewportTransform.panX
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 500L, listOf(PointerSample(0, 400f, 500f))))
        engine.onTouchFrame(TouchFrame(TouchActionType.MOVE, 0, 516L, listOf(PointerSample(0, 520f, 500f))))
        assertTrue(
            "Cursor-follow auto-pan should shift panX left when cursor approaches right viewport edge",
            engine.viewportTransform.panX < panBefore,
        )

        // Natural vs classic scroll direction flips wheel sign
        engine.updateSettings(TouchSettings(naturalScroll = false, scrollSpeed = 2.0f))
        disp.wheels.clear()
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 1000L, listOf(PointerSample(0, 400f, 400f))))
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_DOWN,
                1,
                1005L,
                listOf(PointerSample(0, 400f, 400f), PointerSample(1, 500f, 400f)),
            )
        )
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.MOVE,
                0,
                1020L,
                listOf(PointerSample(0, 400f, 480f), PointerSample(1, 500f, 480f)),
            )
        )
        assertTrue(disp.wheels.isNotEmpty())
        assertTrue("Classic scroll must invert downward swipe to negative wheel", disp.wheels.first().second < 0)
    }
}
