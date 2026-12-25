package com.remotedesktop.client.ui.liquid

import androidx.compose.foundation.gestures.detectVerticalDragGestures
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import com.kyant.capsule.ContinuousCapsule
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.BlendMode
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.GraphicsLayerScope
import androidx.compose.ui.graphics.Shape
import androidx.compose.ui.graphics.drawscope.DrawScope
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.LayoutCoordinates
import androidx.compose.ui.layout.boundsInWindow
import androidx.compose.ui.layout.onGloballyPositioned
import androidx.compose.ui.platform.LocalLayoutDirection
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.ProgressBarRangeInfo
import androidx.compose.ui.semantics.SemanticsActions
import androidx.compose.ui.semantics.SemanticsProperties
import androidx.compose.ui.test.assert
import androidx.compose.ui.test.SemanticsMatcher
import androidx.compose.ui.test.down
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.moveBy
import androidx.compose.ui.test.onNodeWithTag
import androidx.compose.ui.test.performSemanticsAction
import androidx.compose.ui.test.performTouchInput
import androidx.compose.ui.test.swipeLeft
import androidx.compose.ui.test.swipeRight
import androidx.compose.ui.test.up
import androidx.compose.ui.geometry.Offset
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
                strokeWidthPx: Float,
                highlightAlpha: Float,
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

    @Test
    fun `liquidPressScale cancels on Final pass when parent consumes drag move`() {
        var restingWidth = 0f
        var pressedWidth = 0f
        var afterConsumeWidth = 0f

        composeRule.setContent {
            Box(
                modifier = Modifier
                    .width(120.dp)
                    .height(120.dp)
                    .pointerInput(Unit) {
                        detectVerticalDragGestures { change, _ -> change.consume() }
                    },
            ) {
                Box(
                    modifier = Modifier
                        .width(100.dp)
                        .height(100.dp)
                        .liquidPressScale(enabled = true, pressedScale = 0.80f)
                        .onGloballyPositioned { coords ->
                            val w = coords.boundsInWindow().width
                            if (restingWidth == 0f) restingWidth = w
                            afterConsumeWidth = w
                        }
                        .testTag("child_box"),
                )
            }
        }
        composeRule.waitForIdle()

        composeRule.mainClock.autoAdvance = false
        composeRule.onNodeWithTag("child_box").performTouchInput {
            down(Offset(50f, 50f))
        }
        composeRule.mainClock.advanceTimeBy(300)
        pressedWidth = afterConsumeWidth
        assertTrue(
            "Expected child to shrink while pressed ($pressedWidth < $restingWidth)",
            pressedWidth < restingWidth * 0.92f,
        )

        composeRule.onNodeWithTag("child_box").performTouchInput {
            moveBy(Offset(0f, 25f))
        }
        composeRule.mainClock.advanceTimeBy(600)
        assertTrue(
            "Expected child to cancel press and spring back after parent scroll consume ($afterConsumeWidth vs resting $restingWidth)",
            afterConsumeWidth > restingWidth * 0.95f,
        )

        composeRule.onNodeWithTag("child_box").performTouchInput {
            moveBy(Offset(0f, 15f))
        }
        composeRule.mainClock.advanceTimeBy(120)
        assertTrue(
            "Expected continued drag move NOT to re-press child ($afterConsumeWidth vs resting $restingWidth)",
            afterConsumeWidth > restingWidth * 0.95f,
        )
        composeRule.onNodeWithTag("child_box").performTouchInput { up() }
        composeRule.mainClock.autoAdvance = true
        composeRule.waitForIdle()
    }

    @Test
    fun `LiquidSegmentedControl inside unbounded horizontalScroll lays out safely`() {
        composeRule.setContent {
            AppTheme(themeMode = ThemeMode.DARK, useMonet = false, enableFloatingBottomBar = true) {
                Box(modifier = Modifier.horizontalScroll(rememberScrollState())) {
                    LiquidSegmentedControl(
                        options = listOf("One", "Two"),
                        selectedIndex = 0,
                        onSelect = {},
                        backdrop = ColorBackdrop(Color.Black),
                    )
                }
            }
        }
        composeRule.waitForIdle()
    }

    @Test
    fun `DampedDragAnimation animateToValue cancelled mid-flight still settles scale to 1f`() {
        lateinit var anim: DampedDragAnimation
        composeRule.setContent {
            val scope = rememberCoroutineScope()
            anim = DampedDragAnimation(
                animationScope = scope,
                initialValue = 0f,
                valueRange = 0f..1f,
                visibilityThreshold = 0.001f,
                initialScale = 1f,
                pressedScale = 1.46f,
                onDragStarted = {},
                onDragStopped = {},
                onDrag = { _, _, _ -> },
            )
        }
        composeRule.waitForIdle()

        composeRule.mainClock.autoAdvance = false
        composeRule.runOnIdle { anim.animateToValue(1f) }
        composeRule.mainClock.advanceTimeBy(80)
        assertTrue("animateToValue should inflate scale while running", anim.scaleX > 1.02f)

        composeRule.runOnIdle { anim.snapValue(0.5f) }
        composeRule.mainClock.advanceTimeBy(1500)
        composeRule.mainClock.autoAdvance = true
        composeRule.waitForIdle()

        assertEquals(0.5f, anim.value, 0.02f)
        assertEquals(1f, anim.scaleX, 0.02f)
        assertEquals(1f, anim.scaleY, 0.02f)
        assertEquals(0f, anim.pressProgress, 0.02f)
    }

    @Test
    fun `DampedDragAnimation invokes onDragCancelled when disposed mid-drag`() {
        var showBox by mutableStateOf(true)
        var cancelledCount = 0
        composeRule.setContent {
            val scope = rememberCoroutineScope()
            val anim = remember(scope) {
                DampedDragAnimation(
                    animationScope = scope,
                    initialValue = 0f,
                    valueRange = 0f..1f,
                    visibilityThreshold = 0.001f,
                    initialScale = 1f,
                    pressedScale = 1.4f,
                    onDragStarted = {},
                    onDragStopped = {},
                    onDragCancelled = { cancelledCount++ },
                    onDrag = { _, _, _ -> },
                )
            }
            if (showBox) {
                Box(
                    modifier = Modifier
                        .width(120.dp)
                        .height(58.dp)
                        .then(anim.modifier)
                        .testTag("drag_dispose_box"),
                )
            }
        }
        composeRule.waitForIdle()

        composeRule.onNodeWithTag("drag_dispose_box").performTouchInput {
            down(Offset(40f, 29f))
        }
        composeRule.waitForIdle()

        composeRule.runOnIdle { showBox = false }
        composeRule.waitForIdle()

        assertEquals(1, cancelledCount)
    }

    @Test
    fun `InteractiveHighlight with ContinuousCapsule shape composes and releases safely`() {
        lateinit var highlight: InteractiveHighlight
        composeRule.setContent {
            val scope = rememberCoroutineScope()
            highlight = remember(scope) {
                InteractiveHighlight(
                    animationScope = scope,
                    shape = ContinuousCapsule,
                )
            }
            Box(
                modifier = Modifier
                    .width(240.dp)
                    .height(66.dp)
                    .then(highlight.modifier)
                    .then(highlight.gestureModifier)
                    .testTag("clipped_highlight_box"),
            )
        }
        composeRule.waitForIdle()

        composeRule.onNodeWithTag("clipped_highlight_box").performTouchInput {
            down(Offset(80f, 33f))
            moveBy(Offset(20f, 0f))
        }
        composeRule.waitForIdle()
        composeRule.runOnIdle { highlight.onRelease() }
        composeRule.waitForIdle()
    }
}
