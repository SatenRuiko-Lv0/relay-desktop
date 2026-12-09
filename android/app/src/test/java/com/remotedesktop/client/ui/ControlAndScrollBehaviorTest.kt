package com.remotedesktop.client.ui

import androidx.compose.ui.geometry.Offset
import androidx.test.core.app.ApplicationProvider
import com.remotedesktop.client.input.InputMode
import com.remotedesktop.client.input.TouchSettings
import com.remotedesktop.client.ui.theme.ThemeMode
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class ControlAndScrollBehaviorTest {

    @Test
    fun `app preferences unifies scrollSpeed default and persists keyboard dock and vertical bias`() {
        val ctx = ApplicationProvider.getApplicationContext<android.content.Context>()
        val prefs = AppPreferences(ctx)

        // Default scrollSpeed matches TouchSettings()
        assertEquals(TouchSettings().scrollSpeed, prefs.settings.value.scrollSpeed, 1e-4f)
        assertFalse(prefs.settings.value.keyboardDockedTop)
        assertEquals(0.5f, prefs.settings.value.sidebarVerticalBias, 1e-4f)

        prefs.updateSettings {
            it.copy(
                themeMode = ThemeMode.DARK,
                defaultInputMode = InputMode.DIRECT_TOUCH,
                keyboardDockedTop = true,
                sidebarVerticalBias = 0.25f,
                radialMouseNormX = 0.92f,
                radialMouseNormY = 0.30f,
            )
        }

        // Re-read from SharedPreferences to verify round-trip persistence
        val reloaded = AppPreferences(ctx)
        assertTrue(reloaded.settings.value.keyboardDockedTop)
        assertEquals(0.25f, reloaded.settings.value.sidebarVerticalBias, 1e-4f)
        assertEquals(0.92f, reloaded.settings.value.radialMouseNormX, 1e-4f)
        assertEquals(0.30f, reloaded.settings.value.radialMouseNormY, 1e-4f)
        assertEquals(InputMode.DIRECT_TOUCH, reloaded.settings.value.defaultInputMode)

        // Non-finite inputs sanitize safely
        reloaded.updateSettings {
            it.copy(
                sidebarVerticalBias = Float.NaN,
                radialMouseNormX = 2.5f,
                radialMouseNormY = Float.NEGATIVE_INFINITY,
            )
        }
        assertEquals(0.5f, reloaded.settings.value.sidebarVerticalBias, 1e-4f)
        assertEquals(-1f, reloaded.settings.value.radialMouseNormX, 1e-4f)
        assertEquals(-1f, reloaded.settings.value.radialMouseNormY, 1e-4f)
    }

    @Test
    fun `right sidebar scroll helper clamps thumb safely with inset padding and smooth step pacing`() {
        val thumbH = 192f
        val pad = 54f
        val trackH = 1080f
        assertEquals(pad, RightBarScrollHelper.computeThumbTopPx(0f, trackH, thumbH, pad), 1e-3f)
        assertEquals(trackH - thumbH - pad, RightBarScrollHelper.computeThumbTopPx(trackH, trackH, thumbH, pad), 1e-3f)

        // Finer 10dp step / 60 notch delta pacing emits proportional wheel notches
        val (wheelUp, rem) = RightBarScrollHelper.accumulateWheelDelta(
            prevAccumPx = 0f,
            dyPx = -35f,
            stepPx = 30f,
            naturalScroll = true,
            scrollSpeed = 1.0f,
            notchDelta = 60,
        )
        assertEquals((-60).toShort(), wheelUp)
        assertEquals(-5f, rem, 1e-3f)
    }

    @Test
    fun `radial virtual mouse vertical bias moves default right-edge position cleanly between top and bottom`() {
        val topBias = RadialMouseLayoutHelper.defaultCollapsedPos(
            collapsedSizePx = 138f,
            containerWidthPx = 2400f,
            containerHeightPx = 1080f,
            rightSidebarWidthPx = 174f,
            marginPx = 36f,
            verticalBias = 0.0f,
        )
        val bottomBias = RadialMouseLayoutHelper.defaultCollapsedPos(
            collapsedSizePx = 138f,
            containerWidthPx = 2400f,
            containerHeightPx = 1080f,
            rightSidebarWidthPx = 174f,
            marginPx = 36f,
            verticalBias = 1.0f,
        )
        assertEquals(topBias.x, bottomBias.x, 1e-3f)
        assertTrue(topBias.x > 1800f)
        assertEquals(36f, topBias.y, 1e-3f)
        assertEquals(1080f - 138f - 36f, bottomBias.y, 1e-3f)
        assertTrue(Offset(bottomBias.x, bottomBias.y).y > topBias.y)
    }
}
