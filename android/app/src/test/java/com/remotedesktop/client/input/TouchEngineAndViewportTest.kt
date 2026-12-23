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
        val immediateClicks = mutableListOf<FfiMouseButton>()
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

        override fun sendMouseClickImmediate(button: FfiMouseButton) {
            immediateClicks.add(button)
            super.sendMouseClickImmediate(button)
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

        val (sx, sy) = zoomed.normalizedToScreen(0.25f, 0.75f)
        val back = zoomed.screenToNormalized(sx, sy)
        assertEquals(0.25f, back.normX, 1e-3f)
        assertEquals(0.75f, back.normY, 1e-3f)

        val topOutside = base.screenToNormalized(540f, 10f)
        assertEquals(0.toUShort(), topOutside.u16Y)
        val bottomRightOutside = base.screenToNormalized(2000f, 1910f)
        assertEquals(65535.toUShort(), bottomRightOutside.u16X)
        assertEquals(65535.toUShort(), bottomRightOutside.u16Y)

        // 2D edge offsets keep normalizedToScreen, screenToNormalized, normalizedToUnliftedScreen,
        // and surfaceViewTransform in exact 1:1 lockstep
        val shifted = base.withEdgeOffsets(-240f, -380f)
        val (baseX, baseY) = base.normalizedToScreen(0.8f, 0.9f)
        val (shiftedX, shiftedY) = shifted.normalizedToScreen(0.8f, 0.9f)
        assertEquals(baseX - 240f, shiftedX, 1e-3f)
        assertEquals(baseY - 380f, shiftedY, 1e-3f)
        val (unshiftedX, unshiftedY) = shifted.normalizedToUnliftedScreen(0.8f, 0.9f)
        assertEquals(baseX, unshiftedX, 1e-3f)
        assertEquals(baseY, unshiftedY, 1e-3f)
        val roundTrip = shifted.screenToNormalized(shiftedX, shiftedY)
        assertEquals(0.8f, roundTrip.normX, 1e-3f)
        assertEquals(0.9f, roundTrip.normY, 1e-3f)
        val (svX, svY) = shifted.surfaceViewTransform().localNormalizedToScreen(0.8f, 0.9f)
        assertEquals(shiftedX, svX, 1e-3f)
        assertEquals(shiftedY, svY, 1e-3f)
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
    fun `trackpad gestures emit crisp 1-tap LMB with zero dead zone, DPI-scaled slop, 2-tap RMB, double-tap drag, and inertial scroll`() {
        val disp = RecordingDispatcher()
        // Simulate a high-DPI phone (3x density -> 42px touch slop)
        val engine = TouchEngine(disp, touchSlopPx = 42f)

        // 1) Normal quick tap with natural 25px fingertip roll -> MUST still register as Left Click!
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 100L, listOf(PointerSample(0, 300f, 300f))))
        engine.onTouchFrame(TouchFrame(TouchActionType.MOVE, 0, 130L, listOf(PointerSample(0, 320f, 315f))))
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 170L, listOf(PointerSample(0, 320f, 315f))))
        assertEquals(
            listOf(FfiMouseButton.LEFT to true, FfiMouseButton.LEFT to false),
            disp.buttons,
        )
        assertTrue("Click must sync host cursor via abs move first", disp.absMoves.isNotEmpty())

        // 2) Deliberate 320ms tap (previously dropped in 230..380ms dead zone) -> MUST still emit Left Click!
        disp.buttons.clear()
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 1000L, listOf(PointerSample(0, 300f, 300f))))
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 1320L, listOf(PointerSample(0, 305f, 303f))))
        assertEquals(
            listOf(FfiMouseButton.LEFT to true, FfiMouseButton.LEFT to false),
            disp.buttons,
        )

        // 3) Double-tap-hold-move beyond drag slop -> LMB drag synced 1:1 via abs moves
        disp.buttons.clear()
        disp.absMoves.clear()
        disp.localCursorAbs.clear()
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 1450L, listOf(PointerSample(0, 305f, 303f))))
        assertTrue("Double-tap DOWN must defer LEFT DOWN until slop/hold", disp.buttons.isEmpty())
        engine.onTouchFrame(TouchFrame(TouchActionType.MOVE, 0, 1466L, listOf(PointerSample(0, 385f, 343f))))
        assertEquals(listOf(FfiMouseButton.LEFT to true), disp.buttons)
        assertTrue(disp.absMoves.size >= 2)
        assertTrue(disp.localCursorAbs.isNotEmpty())
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 1520L, listOf(PointerSample(0, 385f, 343f))))
        assertEquals(
            listOf(FfiMouseButton.LEFT to true, FfiMouseButton.LEFT to false),
            disp.buttons,
        )

        // 4) 2-finger tap -> RMB click
        disp.buttons.clear()
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 2000L, listOf(PointerSample(0, 400f, 400f))))
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_DOWN,
                1,
                2010L,
                listOf(PointerSample(0, 400f, 400f), PointerSample(1, 500f, 400f)),
            )
        )
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_UP,
                1,
                2090L,
                listOf(PointerSample(0, 400f, 400f), PointerSample(1, 500f, 400f)),
            )
        )
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 2100L, listOf(PointerSample(0, 400f, 400f))))
        assertEquals(
            listOf(FfiMouseButton.RIGHT to true, FfiMouseButton.RIGHT to false),
            disp.buttons,
        )

        // 5) 2-finger scroll + inertial decay
        disp.wheels.clear()
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 3000L, listOf(PointerSample(0, 400f, 400f))))
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_DOWN,
                1,
                3005L,
                listOf(PointerSample(0, 400f, 400f), PointerSample(1, 500f, 400f)),
            )
        )
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.MOVE,
                0,
                3021L,
                listOf(PointerSample(0, 400f, 500f), PointerSample(1, 500f, 500f)),
            )
        )
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_UP,
                1,
                3030L,
                listOf(PointerSample(0, 400f, 500f), PointerSample(1, 500f, 500f)),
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
    fun `win touch passes 1-10 pointers directly through including 2-finger pinch without hijacking and cancels on mode switch`() {
        val disp = RecordingDispatcher()
        val engine = TouchEngine(
            disp,
            ViewportTransform(viewWidth = 1080f, viewHeight = 1920f, videoWidth = 1920f, videoHeight = 1080f)
        )
        engine.setInputMode(InputMode.DIRECT_TOUCH)

        // 2-finger pinch must pass straight to Windows InjectTouchInput (not hijack Android viewport zoom!)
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
                listOf(PointerSample(0, 300f, 960f), PointerSample(1, 780f, 960f)),
            )
        )
        assertEquals("Win Touch must not hijack 2-finger pinch into local viewport zoom", 1.0f, engine.viewportTransform.scale, 1e-4f)
        assertEquals(3, disp.touchBatches.size)
        assertEquals(2, disp.touchBatches.last().size)
        assertTrue(disp.touchBatches.last().all { it.phase == FfiTouchPhase.MOVE })

        // Cap at 10 simultaneous pointers (introduce pointers 2..9 sequentially via POINTER_DOWN; 11th/12th dropped)
        disp.touchBatches.clear()
        for (newId in 2 until 10) {
            val activeList = (0..newId).map { i -> PointerSample(id = i, x = 100f + i * 40f, y = 960f) }
            engine.onTouchFrame(TouchFrame(TouchActionType.POINTER_DOWN, newId, 90L + newId, activeList))
        }
        val twelvePointers = (0 until 12).map { i ->
            PointerSample(id = i, x = 100f + i * 40f, y = 960f)
        }
        engine.onTouchFrame(TouchFrame(TouchActionType.POINTER_DOWN, 10, 110L, twelvePointers))
        assertEquals(8, disp.touchBatches.size)
        assertEquals(10, disp.touchBatches.last().size)

        // Switching back to traditional mouse cancels all active Windows touch contacts cleanly
        engine.setInputMode(InputMode.TRACKPAD)
        assertEquals(9, disp.touchBatches.size)
        val cancelBatch = disp.touchBatches.last()
        assertEquals(10, cancelBatch.size)
        assertTrue(cancelBatch.all { it.phase == FfiTouchPhase.CANCEL })
    }

    @Test
    fun `pointer down ignores inactive black-bar finger that drifted inside video`() {
        val disp = RecordingDispatcher()
        // Landscape 2400x1080 displaying 16:9 1920x1080 -> video occupies x in [240, 2160].
        val engine = TouchEngine(
            disp,
            ViewportTransform(viewWidth = 2400f, viewHeight = 1080f, videoWidth = 1920f, videoHeight = 1080f)
        )
        engine.setInputMode(InputMode.DIRECT_TOUCH)
        // Finger 0 taps in the left black bar -> ignored.
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 10L, listOf(PointerSample(0, 100f, 540f))))
        assertTrue(disp.touchBatches.isEmpty())

        // Finger 0 drifts inside video, then Finger 1 taps in right black bar -> neither should emit DOWN!
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_DOWN,
                1,
                20L,
                listOf(PointerSample(0, 500f, 540f), PointerSample(1, 2280f, 540f)),
            )
        )
        assertTrue("drifted inactive finger must not phantom-emit DOWN", disp.touchBatches.isEmpty())
    }

    @Test
    fun `pinch zoom scales viewport in traditional mouse mode and cancelAllActiveInputs releases held drag`() {
        val disp = RecordingDispatcher()
        val engine = TouchEngine(
            disp,
            ViewportTransform(viewWidth = 1080f, viewHeight = 1920f, videoWidth = 1920f, videoHeight = 1080f)
        )
        engine.setZoomEnabled(true)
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

        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 60L, listOf(PointerSample(0, 340f, 960f))))

        // Double-tap drag past slop + cancelAllActiveInputs must release held LMB
        disp.buttons.clear()
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 100L, listOf(PointerSample(0, 500f, 500f))))
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 140L, listOf(PointerSample(0, 500f, 500f))))
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 200L, listOf(PointerSample(0, 500f, 500f))))
        engine.onTouchFrame(TouchFrame(TouchActionType.MOVE, 0, 220L, listOf(PointerSample(0, 540f, 500f))))
        assertEquals(listOf(FfiMouseButton.LEFT to true, FfiMouseButton.LEFT to false, FfiMouseButton.LEFT to true), disp.buttons)
        engine.cancelAllActiveInputs()
        assertEquals(FfiMouseButton.LEFT to false, disp.buttons.last())
    }

    @Test
    fun `surfaceViewTransform matches normalizedToScreen across portrait landscape zoom and pan`() {
        val configs = listOf(
            ViewportTransform(viewWidth = 1080f, viewHeight = 2400f, videoWidth = 1920f, videoHeight = 1080f),
            ViewportTransform(viewWidth = 2400f, viewHeight = 1080f, videoWidth = 1920f, videoHeight = 1080f),
            ViewportTransform(viewWidth = 2400f, viewHeight = 1080f, videoWidth = 2560f, videoHeight = 1600f),
            ViewportTransform(viewWidth = 2780f, viewHeight = 1264f, videoWidth = 2560f, videoHeight = 1600f),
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
                val tv = vp.textureViewTransform()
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
                    val (texX, texY) = tv.mapNormalized(nx, ny, vp.viewWidth, vp.viewHeight)
                    assertEquals("SurfaceView X mismatch for $vp at ($nx, $ny)", expectedX, actualX, 1e-3f)
                    assertEquals("SurfaceView Y mismatch for $vp at ($nx, $ny)", expectedY, actualY, 1e-3f)
                    assertEquals("TextureView X mismatch for $vp at ($nx, $ny)", expectedX, texX, 1e-3f)
                    assertEquals("TextureView Y mismatch for $vp at ($nx, $ny)", expectedY, texY, 1e-3f)
                }
            }
        }
    }

    @Test
    fun `trackpad POINTER_DOWN stops active inertial scroll immediately`() {
        val disp = RecordingDispatcher()
        val engine = TouchEngine(disp)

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
        assertTrue(engine.checkLongPress(560L))
        assertEquals(TouchFeedbackType.LONG_PRESS_ARMED, disp.feedbackEvents.last().type)

        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 600L, listOf(PointerSample(0, 402f, 501f))))
        assertEquals(
            listOf(FfiMouseButton.RIGHT to true, FfiMouseButton.RIGHT to false),
            disp.buttons,
        )
        assertEquals(TouchFeedbackType.RIGHT_CLICK, disp.feedbackEvents.last().type)

        // 2) Long-press + drag -> holds LMB while moving and releases on UP
        disp.buttons.clear()
        disp.absMoves.clear()
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 1000L, listOf(PointerSample(0, 400f, 500f))))
        assertTrue(engine.checkLongPress(1460L))
        engine.onTouchFrame(TouchFrame(TouchActionType.MOVE, 0, 1490L, listOf(PointerSample(0, 460f, 540f))))
        assertEquals(listOf(FfiMouseButton.LEFT to true), disp.buttons)
        assertTrue(disp.absMoves.size >= 2)
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 1540L, listOf(PointerSample(0, 460f, 540f))))
        assertEquals(
            listOf(FfiMouseButton.LEFT to true, FfiMouseButton.LEFT to false),
            disp.buttons,
        )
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

    @Test
    fun `viewport auto-lift preserves exact inverse coordinate mapping and TouchEngine drag state`() {
        val base = ViewportTransform(
            viewWidth = 2400f,
            viewHeight = 1080f,
            videoWidth = 1920f,
            videoHeight = 1080f,
        )
        val lifted = base.withVerticalOffset(-240f)
        val sv = lifted.surfaceViewTransform()
        val rect = lifted.aspectFitRect()
        assertEquals(rect.left, sv.translationX, 1e-3f)
        assertEquals(rect.top - 240f, sv.translationY, 1e-3f)

        // Exact round-trip at 1.0x lifted (including bottom taskbar pixel y = 1.0f!)
        for ((nx, ny) in listOf(0f to 0f, 0.5f to 0.5f, 0.25f to 1.0f, 1.0f to 1.0f)) {
            val (sx, sy) = lifted.normalizedToScreen(nx, ny)
            val (ux, uy) = lifted.normalizedToUnliftedScreen(nx, ny)
            assertEquals(uy - 240f, sy, 1e-3f)
            assertEquals(ux, sx, 1e-3f)
            val roundTrip = lifted.screenToNormalized(sx, sy)
            assertEquals(nx, roundTrip.normX, 1e-3f)
            assertEquals(ny, roundTrip.normY, 1e-3f)
            val (svX, svY) = sv.localNormalizedToScreen(nx, ny)
            assertEquals(sx, svX, 1e-3f)
            assertEquals(sy, svY, 1e-3f)
        }

        // Exact round-trip while zoomed 2.0x AND lifted
        val zoomedLifted = lifted.applyZoomAndPan(
            focusX = 1200f,
            focusY = 400f,
            zoomFactor = 2.0f,
            panDeltaX = 50f,
            panDeltaY = -30f,
        )
        val (zsx, zsy) = zoomedLifted.normalizedToScreen(0.4f, 0.8f)
        val zBack = zoomedLifted.screenToNormalized(zsx, zsy)
        assertEquals(0.4f, zBack.normX, 1e-3f)
        assertEquals(0.8f, zBack.normY, 1e-3f)

        // Non-finite vertical offset sanitizes cleanly to 0f
        assertEquals(0f, base.withVerticalOffset(Float.NaN).verticalOffsetPx, 1e-4f)

        // TouchEngine direct delta reports exact clamped un-lifted delta and tracks ONE_FINGER_DRAG
        val disp = RecordingDispatcher()
        disp.simulatedCursorNorm = 0.5f to 0.95f
        val engine = TouchEngine(disp, base)
        engine.setVerticalCanvasOffset(-180f)
        val (appliedDx, appliedDy) = engine.moveCursorDirectScreenDeltaApplied(40f, 500f)
        assertEquals(40f, appliedDx, 0.5f)
        // Only 5% of 1080px = 54px vertical room remained before clamping at y=1.0
        assertEquals(54f, appliedDy, 0.5f)
        assertEquals(1.0f, disp.simulatedCursorNorm.second, 1e-4f)

        assertFalse(engine.isPointerDragActive())
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 100L, listOf(PointerSample(0, 400f, 400f))))
        engine.checkLongPress(600L)
        engine.onTouchFrame(TouchFrame(TouchActionType.MOVE, 0, 620L, listOf(PointerSample(0, 480f, 400f))))
        assertTrue(engine.isPointerDragActive())
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 650L, listOf(PointerSample(0, 480f, 400f))))
        assertFalse(engine.isPointerDragActive())
    }

    @Test
    fun `rapid double-tap with minor jitter emits two crisp LEFT clicks without drag`() {
        val disp = RecordingDispatcher()
        val engine = TouchEngine(disp, touchSlopPx = 40f)
        assertEquals(1.0f, engine.settings.scrollSpeed, 1e-4f)

        // Tap 1
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 100L, listOf(PointerSample(0, 400f, 400f))))
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 140L, listOf(PointerSample(0, 402f, 401f))))
        // Tap 2 within 260ms, with 6px jitter (<= 40 * 0.35 = 14px) and < 90ms hold
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 210L, listOf(PointerSample(0, 404f, 403f))))
        engine.onTouchFrame(TouchFrame(TouchActionType.MOVE, 0, 230L, listOf(PointerSample(0, 408f, 406f))))
        assertFalse("Minor jitter must not enter pointer drag", engine.isPointerDragActive())
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 250L, listOf(PointerSample(0, 408f, 406f))))

        assertEquals(
            listOf(
                FfiMouseButton.LEFT to true,
                FfiMouseButton.LEFT to false,
                FfiMouseButton.LEFT to true,
                FfiMouseButton.LEFT to false,
            ),
            disp.buttons,
        )
        assertEquals(listOf(FfiMouseButton.LEFT), disp.immediateClicks)
    }

    @Test
    fun `2-to-1 finger lift causes no cursor jump or stray click and quick zoom works in direct touch`() {
        val disp = RecordingDispatcher()
        val vp = ViewportTransform(viewWidth = 2400f, viewHeight = 1080f, videoWidth = 1920f, videoHeight = 1080f)
        val engine = TouchEngine(disp, vp, touchSlopPx = 30f)

        // 2-finger scroll then lift 1 finger -> remaining finger moves MUST NOT jump cursor or click
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 100L, listOf(PointerSample(0, 500f, 500f))))
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_DOWN,
                1,
                110L,
                listOf(PointerSample(0, 500f, 500f), PointerSample(1, 700f, 500f)),
            )
        )
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.MOVE,
                0,
                130L,
                listOf(PointerSample(0, 500f, 620f), PointerSample(1, 700f, 620f)),
            )
        )
        disp.absMoves.clear()
        disp.buttons.clear()
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_UP,
                0,
                150L,
                listOf(PointerSample(0, 500f, 620f), PointerSample(1, 700f, 620f)),
            )
        )
        engine.onTouchFrame(TouchFrame(TouchActionType.MOVE, 0, 170L, listOf(PointerSample(1, 900f, 650f))))
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 190L, listOf(PointerSample(1, 900f, 650f))))
        assertTrue("2-to-1 lift must not jump cursor", disp.absMoves.isEmpty())
        assertTrue("2-to-1 lift must not emit stray click", disp.buttons.isEmpty())

        // Direct touch quick zoom toggle + cursor sync when opening virtual mouse
        engine.setInputMode(InputMode.DIRECT_TOUCH)
        engine.setZoomScale(1.5f)
        assertEquals(1.5f, engine.viewportTransform.scale, 1e-3f)
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 300L, listOf(PointerSample(0, 1200f, 540f))))
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 320L, listOf(PointerSample(0, 1200f, 540f))))
        disp.localCursorAbs.clear()
        engine.syncCursorForVirtualMouseOpen()
        assertTrue(disp.localCursorAbs.isNotEmpty())
        val (cx, cy) = disp.localCursorAbs.last()
        assertTrue(cx in 0f..1f && cy in 0f..1f)
        engine.setZoomScale(1.0f)
        assertEquals(1.0f, engine.viewportTransform.scale, 1e-3f)
    }

    @Test
    fun `sendSyncedMouseButton refreshes local cursor abs on rapid double-click and direct touch ignores orphan MOVE`() {
        val disp = RecordingDispatcher()
        val vp = ViewportTransform(viewWidth = 2400f, viewHeight = 1080f, videoWidth = 1920f, videoHeight = 1080f)
        val engine = TouchEngine(disp, vp, touchSlopPx = 30f)
        engine.setInputMode(InputMode.DIRECT_TOUCH)

        // Rapid 2x virtual-mouse left clicks must keep cursor pinned with zero drift and refresh onLocalCursorAbs
        engine.setCursorNormalizedForVirtualMouse(0.42f, 0.37f)
        disp.localCursorAbs.clear()
        disp.absMoves.clear()
        disp.buttons.clear()

        engine.sendSyncedMouseButton(FfiMouseButton.LEFT, true)
        engine.sendSyncedMouseButton(FfiMouseButton.LEFT, false)
        engine.sendSyncedMouseButton(FfiMouseButton.LEFT, true)
        engine.sendSyncedMouseButton(FfiMouseButton.LEFT, false)

        assertEquals(
            listOf(
                FfiMouseButton.LEFT to true,
                FfiMouseButton.LEFT to false,
                FfiMouseButton.LEFT to true,
                FfiMouseButton.LEFT to false,
            ),
            disp.buttons,
        )
        assertEquals(4, disp.localCursorAbs.size)
        for ((nx, ny) in disp.localCursorAbs) {
            assertEquals(0.42f, nx, 1e-4f)
            assertEquals(0.37f, ny, 1e-4f)
        }

        // Orphan MOVE (without prior DOWN/POINTER_DOWN) for unknown pointer ID must emit ZERO touch DOWN events
        disp.touchBatches.clear()
        engine.onTouchFrame(TouchFrame(TouchActionType.MOVE, 0, 500L, listOf(PointerSample(7, 900f, 540f))))
        assertTrue(
            "Orphan MOVE in DIRECT_TOUCH must not synthesize FfiTouchPhase.DOWN",
            disp.touchBatches.isEmpty(),
        )

        // Normal DOWN followed by MOVE for id=7 plus orphan id=8 -> only id=7 emits MOVE
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 510L, listOf(PointerSample(7, 900f, 540f))))
        disp.touchBatches.clear()
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.MOVE,
                0,
                526L,
                listOf(PointerSample(7, 920f, 540f), PointerSample(8, 1200f, 540f)),
            )
        )
        assertEquals(1, disp.touchBatches.size)
        assertEquals(1, disp.touchBatches[0].size)
        assertEquals(7u, disp.touchBatches[0][0].id)
        assertEquals(FfiTouchPhase.MOVE, disp.touchBatches[0][0].phase)
    }

    @Test
    fun `direct touch ignores taps starting in letterbox black bars while allowing drags from inside desktop to cross edge`() {
        val disp = RecordingDispatcher()
        // 2400x1080 landscape showing 1920x1080 -> fitRect = [240..2160] x [0..1080]
        val landscapeVp = ViewportTransform(
            viewWidth = 2400f,
            viewHeight = 1080f,
            videoWidth = 1920f,
            videoHeight = 1080f,
        )
        assertFalse(landscapeVp.isScreenPointInsideVideo(80f, 540f))
        assertFalse(landscapeVp.isScreenPointInsideVideo(239f, 540f))
        assertTrue(landscapeVp.isScreenPointInsideVideo(240f, 540f))
        assertTrue(landscapeVp.isScreenPointInsideVideo(2160f, 540f))
        assertFalse(landscapeVp.isScreenPointInsideVideo(2161f, 540f))
        assertFalse(landscapeVp.isScreenPointInsideVideo(2320f, 540f))
        assertFalse(landscapeVp.isScreenPointInsideVideo(Float.NaN, 540f))

        // Zooming 1.5x expands desktop across full width -> x=80f is now inside video!
        val zoomedVp = landscapeVp.copy(scale = 1.5f).clamped()
        assertTrue(zoomedVp.isScreenPointInsideVideo(80f, 540f))
        assertTrue(zoomedVp.isScreenPointInsideVideo(2320f, 540f))

        // Edge shift moves the valid video region in lockstep
        val shiftedVp = landscapeVp.withEdgeOffsets(-200f, 0f)
        assertTrue(shiftedVp.isScreenPointInsideVideo(100f, 540f)) // shifted fitLeft = 40f
        assertFalse(shiftedVp.isScreenPointInsideVideo(2000f, 540f)) // shifted fitRight = 1960f

        // Portrait letterbox top/bottom bars
        val portraitVp = ViewportTransform(
            viewWidth = 1080f,
            viewHeight = 2400f,
            videoWidth = 1920f,
            videoHeight = 1080f,
        )
        assertFalse(portraitVp.isScreenPointInsideVideo(540f, 100f))
        assertTrue(portraitVp.isScreenPointInsideVideo(540f, 1200f))
        assertFalse(portraitVp.isScreenPointInsideVideo(540f, 2300f))

        val engine = TouchEngine(disp, landscapeVp, touchSlopPx = 30f)
        engine.setInputMode(InputMode.DIRECT_TOUCH)

        // 1) Tapping & dragging in left black bar -> ZERO touch events dispatched!
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 100L, listOf(PointerSample(0, 80f, 540f))))
        engine.onTouchFrame(TouchFrame(TouchActionType.MOVE, 0, 116L, listOf(PointerSample(0, 120f, 560f))))
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 132L, listOf(PointerSample(0, 120f, 560f))))
        // 2) Tapping in right black bar -> ZERO touch events dispatched!
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 200L, listOf(PointerSample(0, 2280f, 540f))))
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 220L, listOf(PointerSample(0, 2280f, 540f))))
        assertTrue("Letterbox black-bar taps must emit zero Windows touch events", disp.touchBatches.isEmpty())

        // 3) Secondary finger touching right black bar while finger 0 is active inside desktop -> ignored
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 300L, listOf(PointerSample(0, 800f, 540f))))
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_DOWN,
                1,
                310L,
                listOf(PointerSample(0, 800f, 540f), PointerSample(1, 2300f, 540f)),
            )
        )
        assertEquals(2, disp.touchBatches.size)
        assertEquals(1, disp.touchBatches.last().size)
        assertEquals(0u, disp.touchBatches.last()[0].id)
        assertEquals(FfiTouchPhase.MOVE, disp.touchBatches.last()[0].phase)

        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_UP,
                1,
                325L,
                listOf(PointerSample(0, 820f, 540f), PointerSample(1, 2300f, 540f)),
            )
        )
        assertEquals(1, disp.touchBatches.last().size)
        assertEquals(0u, disp.touchBatches.last()[0].id)
        assertEquals(FfiTouchPhase.MOVE, disp.touchBatches.last()[0].phase)

        // 4) Dragging active finger 0 from inside desktop outward into left black bar still tracks & clamps cleanly!
        engine.onTouchFrame(TouchFrame(TouchActionType.MOVE, 0, 340L, listOf(PointerSample(0, 50f, 540f))))
        assertEquals(1, disp.touchBatches.last().size)
        assertEquals(FfiTouchPhase.MOVE, disp.touchBatches.last()[0].phase)
        assertEquals(0.toUShort(), disp.touchBatches.last()[0].x)

        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 360L, listOf(PointerSample(0, 50f, 540f))))
        assertEquals(1, disp.touchBatches.last().size)
        assertEquals(FfiTouchPhase.UP, disp.touchBatches.last()[0].phase)
        assertEquals(0.toUShort(), disp.touchBatches.last()[0].x)
    }
}
