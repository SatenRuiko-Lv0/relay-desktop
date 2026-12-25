package com.remotedesktop.client.ui.liquid

import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.width
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.BlendMode
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.GraphicsLayerScope
import androidx.compose.ui.graphics.Shape
import androidx.compose.ui.graphics.drawscope.DrawScope
import androidx.compose.ui.layout.LayoutCoordinates
import androidx.compose.ui.platform.LocalLayoutDirection
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.ProgressBarRangeInfo
import androidx.compose.ui.semantics.SemanticsActions
import androidx.compose.ui.semantics.SemanticsProperties
import androidx.compose.ui.test.assert
import androidx.compose.ui.test.SemanticsMatcher
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onNodeWithTag
import androidx.compose.ui.test.performSemanticsAction
import androidx.compose.ui.test.performTouchInput
import androidx.compose.ui.test.swipeLeft
import androidx.compose.ui.test.swipeRight
import androidx.compose.ui.unit.Density
import androidx.compose.ui.unit.LayoutDirection
import androidx.compose.ui.unit.dp
import com.remotedesktop.client.ui.theme.AppTheme
import com.remotedesktop.client.ui.theme.LocalEnableBlur
import com.remotedesktop.client.ui.theme.LocalEnableLiquidGlass
import com.remotedesktop.client.ui.theme.ThemeMode
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import top.yukonga.miuix.kmp.blur.Backdrop
import top.yukonga.miuix.kmp.blur.RuntimeShaderCache
import top.yukonga.miuix.kmp.blur.highlight.Highlight
import top.yukonga.miuix.kmp.blur.highlight.HighlightStyle

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [34])
class LiquidFixesTest {

    @get:Rule
    val composeRule = createComposeRule()

    private class ResidualBackdrop(
        override val isCoordinatesDependent: Boolean,
        override val offsetResidualX: Float,
        override val offsetResidualY: Float,
    ) : Backdrop {
        override fun DrawScope.drawBackdrop(
            density: Density,
            coordinates: LayoutCoordinates?,
            layerBlock: (GraphicsLayerScope.() -> Unit)?,
            downscaleFactor: Int,
        ) = Unit
    }

    @Test
    fun `isOpticalLiquidGlassActive rejects null and flat ColorBackdrop`() {
        val colorBackdrop = ColorBackdrop(Color.Black)
        val nestedFlat = CombinedBackdrop(colorBackdrop, TransformedBackdrop(colorBackdrop) { it() })
        var nullResult = true
        var colorResult = true
        var nestedFlatResult = true

        composeRule.setContent {
            CompositionLocalProvider(
                LocalEnableLiquidGlass provides true,
                LocalEnableBlur provides true,
            ) {
                nullResult = isOpticalLiquidGlassActive(null)
                colorResult = isOpticalLiquidGlassActive(colorBackdrop)
                nestedFlatResult = isOpticalLiquidGlassActive(nestedFlat)
            }
        }
        composeRule.waitForIdle()

        assertFalse(nullResult)
        assertFalse(colorResult)
        assertFalse(nestedFlatResult)
    }

    @Test
    fun `CombinedBackdrop forwards second residual when first is non-coordinate-dependent`() {
        val combined = CombinedBackdrop(
            first = ColorBackdrop(Color.Black),
            second = ResidualBackdrop(
                isCoordinatesDependent = true,
                offsetResidualX = 12.5f,
                offsetResidualY = -7.25f,
            ),
        )
        assertEquals(12.5f, combined.offsetResidualX, 1e-6f)
        assertEquals(-7.25f, combined.offsetResidualY, 1e-6f)
    }

    @Test
    fun `rememberGravityRotatedHighlight safely handles non-BloomStroke style`() {
        val customStyle = object : HighlightStyle {
            override val color: Color = Color.White
            override val blendMode: BlendMode = BlendMode.Plus
            override fun DrawScope.createShader(
                shape: Shape,
                blurRadius: Float,
                width: Float,
                runtimeShaderCache: RuntimeShaderCache,
            ): android.graphics.Shader = android.graphics.LinearGradient(
                0f, 0f, 1f, 1f, 0, 0, android.graphics.Shader.TileMode.CLAMP,
            )
        }
        val customHighlight = Highlight(width = 1.dp, alpha = 0.8f, style = customStyle)
        var returned: Highlight? = null

        composeRule.setContent {
            returned = rememberGravityRotatedHighlight(base = customHighlight).value
        }
        composeRule.waitForIdle()

        assertEquals(customHighlight, returned)
    }

    @Test
    fun `DampedDragAnimation animateToValue reaches target and settles scale to 1f`() {
        lateinit var anim: DampedDragAnimation
        composeRule.setContent {
            val scope = rememberCoroutineScope()
            anim = DampedDragAnimation(
                animationScope = scope,
                initialValue = 0f,
                valueRange = 0f..1f,
                visibilityThreshold = 0.001f,
                initialScale = 1f,
                pressedScale = 1.4f,
                onDragStarted = {},
                onDragStopped = {},
                onDrag = { _, _, _ -> },
            )
        }
        composeRule.waitForIdle()

        composeRule.mainClock.autoAdvance = false
        composeRule.runOnIdle { anim.animateToValue(1f) }
        composeRule.mainClock.advanceTimeBy(120)
        assertTrue("animateToValue should keep press expansion active while moving", anim.scaleX > 1.02f)

        composeRule.mainClock.advanceTimeBy(1500)
        composeRule.mainClock.autoAdvance = true
        composeRule.waitForIdle()

        assertEquals(1f, anim.value, 0.02f)
        assertEquals(1f, anim.scaleX, 0.02f)
        assertEquals(1f, anim.scaleY, 0.02f)
        assertEquals(0f, anim.pressProgress, 0.02f)
    }

    @Test
    fun `LiquidSlider exposes progressBarRangeInfo and setProgress semantics`() {
        var sliderVal by mutableStateOf(0.25f)
        composeRule.setContent {
            AppTheme(themeMode = ThemeMode.DARK, useMonet = false, enableFloatingBottomBar = true) {
                LiquidSlider(
                    value = sliderVal,
                    onValueChange = { sliderVal = it },
                    valueRange = 0f..1f,
                    backdrop = ColorBackdrop(Color.Black),
                    modifier = Modifier
                        .width(240.dp)
                        .testTag("slider"),
                )
            }
        }
        composeRule.waitForIdle()

        composeRule.onNodeWithTag("slider").assert(
            SemanticsMatcher.expectValue(
                SemanticsProperties.ProgressBarRangeInfo,
                ProgressBarRangeInfo(0.25f, 0f..1f),
            ),
        )
        composeRule.onNodeWithTag("slider").performSemanticsAction(SemanticsActions.SetProgress) { set ->
            assertTrue(set(0.75f))
        }
        composeRule.waitForIdle()
        assertEquals(0.75f, sliderVal, 1e-4f)
    }

    @Test
    fun `LiquidSteppedSlider does not double-emit on drag stop and supports RTL`() {
        val emitted = mutableListOf<Int>()
        var current = 0
        composeRule.setContent {
            CompositionLocalProvider(LocalLayoutDirection provides LayoutDirection.Rtl) {
                AppTheme(themeMode = ThemeMode.DARK, useMonet = false, enableFloatingBottomBar = true) {
                    LiquidSteppedSlider(
                        steps = listOf(0, 1, 2, 3),
                        selectedValue = current,
                        onValueSelected = {
                            emitted.add(it)
                            current = it
                        },
                        backdrop = ColorBackdrop(Color.Black),
                        compact = true,
                        trackTestTag = "stepped_track",
                        modifier = Modifier.width(240.dp),
                    )
                }
            }
        }
        composeRule.waitForIdle()

        composeRule.onNodeWithTag("stepped_track").performTouchInput { swipeLeft() }
        composeRule.waitForIdle()

        assertTrue("RTL swipeLeft should advance stepped slider (${emitted})", emitted.isNotEmpty())
        assertEquals(
            "Consecutive duplicate step emissions must not happen: $emitted",
            emitted.zipWithNext().count { (a, b) -> a == b },
            0,
        )
    }

    @Test
    fun `liquidPressScale modifier node equality and basic composition work`() {
        val m1 = Modifier.liquidPressScale(enabled = true, pressedScale = 0.92f)
        val m2 = Modifier.liquidPressScale(enabled = true, pressedScale = 0.92f)
        val m3 = Modifier.liquidPressScale(enabled = true, pressedScale = 0.85f)
        assertEquals(m1, m2)
        assertFalse(m1 == m3)

        composeRule.setContent {
            Box(
                modifier = Modifier
                    .width(48.dp)
                    .liquidPressScale(enabled = true, pressedScale = 0.90f)
                    .testTag("press_box"),
            )
        }
        composeRule.onNodeWithTag("press_box").performTouchInput { swipeRight() }
        composeRule.waitForIdle()
    }
}
