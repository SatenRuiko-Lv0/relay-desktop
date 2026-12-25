package com.remotedesktop.client.input

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.core_client_ffi.FfiMouseButton
import uniffi.core_client_ffi.FfiTouchPoint

class Phase2InputHardeningTest {

    private class RecordingDispatcher : TouchInputDispatcher {
        val buttons = mutableListOf<Pair<FfiMouseButton, Boolean>>()
        val absMoves = mutableListOf<Pair<UShort, UShort>>()
        var cursorNorm = 0.5f to 0.5f

        override fun sendMouseMoveRel(dx: Int, dy: Int) = Unit
        override fun sendMouseMoveAbs(x: UShort, y: UShort) {
            absMoves.add(x to y)
        }
        override fun sendMouseButton(button: FfiMouseButton, pressed: Boolean) {
            buttons.add(button to pressed)
        }
        override fun sendMouseWheel(dx: Short, dy: Short) = Unit
        override fun sendTouchEvent(points: List<FfiTouchPoint>) = Unit
        override fun onLocalCursorDelta(dxNorm: Float, dyNorm: Float) = Unit
        override fun onLocalCursorAbs(normX: Float, normY: Float) {
            cursorNorm = normX to normY
        }
        override fun getLocalCursorNormalized(): Pair<Float, Float> = cursorNorm
        override fun onViewportTransformChanged(transform: ViewportTransform) = Unit
    }

    @Test
    fun `cancelAllActiveInputs releases buttons pressed via sendSyncedMouseButton without duplicate UP`() {
        val disp = RecordingDispatcher()
        val engine = TouchEngine(disp)

        engine.sendSyncedMouseButton(FfiMouseButton.LEFT, true)
        engine.sendSyncedMouseButton(FfiMouseButton.RIGHT, true)
        engine.sendSyncedMouseButton(FfiMouseButton.LEFT, true) // duplicate down deduplicated
        assertEquals(
            listOf(FfiMouseButton.LEFT to true, FfiMouseButton.RIGHT to true),
            disp.buttons,
        )

        engine.cancelAllActiveInputs()
        assertEquals(
            listOf(
                FfiMouseButton.LEFT to true,
                FfiMouseButton.RIGHT to true,
                FfiMouseButton.LEFT to false,
                FfiMouseButton.RIGHT to false,
            ),
            disp.buttons,
        )

        // Calling release after cancelAllActiveInputs must not emit duplicate UP
        disp.buttons.clear()
        engine.sendSyncedMouseButton(FfiMouseButton.LEFT, false)
        assertTrue(disp.buttons.isEmpty())
    }

    @Test
    fun `computeAccelerationGain scales with density and clamps 1ms dt spike`() {
        val gainAt4ms = TouchEngine.computeAccelerationGain(distancePx = 20f, dtMs = 4L, density = 2f)
        val gainAt1ms = TouchEngine.computeAccelerationGain(distancePx = 20f, dtMs = 1L, density = 2f)
        assertEquals("1ms batched sample must clamp to 4ms floor", gainAt4ms, gainAt1ms, 1e-6f)

        val gain1x = TouchEngine.computeAccelerationGain(distancePx = 20f, dtMs = 16L, density = 1f)
        val gain3x = TouchEngine.computeAccelerationGain(distancePx = 60f, dtMs = 16L, density = 3f)
        assertEquals("Identical dp velocity must yield identical acceleration gain", gain1x, gain3x, 1e-4f)
    }

    @Test
    fun `viewport clamped allows panning asymmetric-inset overflow when baseWidth times scale fits viewWidth`() {
        val vp = ViewportTransform(
            viewWidth = 1000f,
            viewHeight = 500f,
            videoWidth = 1600f,
            videoHeight = 1000f,
            contentInsetLeftPx = 200f,
            contentInsetRightPx = 0f,
            scale = 1.1f,
            panX = -100f,
        ).clamped()

        val fit = vp.aspectFitRect()
        assertTrue("Scaled width should still be <= viewWidth for this test", fit.width * vp.scale <= vp.viewWidth)
        assertTrue("Asymmetric inset overflow on right must allow negative panX (got ${vp.panX})", vp.panX < 0f)
        val rightEdge = vp.normalizedToScreen(1f, 0.5f).first
        assertEquals(1000f, rightEdge, 1e-2f)
    }
}
