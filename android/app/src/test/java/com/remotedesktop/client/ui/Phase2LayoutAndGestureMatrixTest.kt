package com.remotedesktop.client.ui

import android.view.MotionEvent
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.size
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onAllNodesWithText
import androidx.compose.ui.test.onNodeWithContentDescription
import androidx.compose.ui.test.onNodeWithTag
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.unit.Density
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import com.remotedesktop.client.input.InputMode
import com.remotedesktop.client.input.TouchEngine
import com.remotedesktop.client.input.TouchFeedbackEvent
import com.remotedesktop.client.input.TouchInputDispatcher
import com.remotedesktop.client.input.TouchSettings
import com.remotedesktop.client.input.ViewportTransform
import com.remotedesktop.client.input.WheelScrollIntegrator
import com.remotedesktop.client.ui.theme.AppTheme
import com.remotedesktop.client.ui.theme.ThemeMode
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import uniffi.core_client_ffi.FfiMouseButton
import uniffi.core_client_ffi.FfiSessionState
import uniffi.core_client_ffi.FfiSessionStats
import uniffi.core_client_ffi.FfiTouchPoint
import uniffi.core_client_ffi.FfiTransportKind
import uniffi.core_client_ffi.FfiTransportMode
import kotlin.math.abs

private data class DeviceMatrixProfile(
    val name: String,
    val widthDp: Dp,
    val heightDp: Dp,
    val safeInsets: SafeEdgeInsets,
    val density: Float = 2.625f,
    val fontScale: Float = 1.0f,
)

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], qualifiers = "w1000dp-h1000dp-xxhdpi")
class Phase2LayoutAndGestureMatrixTest {

    @get:Rule
    val composeRule = createComposeRule()

    private val matrixProfiles = listOf(
        DeviceMatrixProfile("portrait_360x800", 360.dp, 800.dp, SafeEdgeInsets(top = 28.dp, bottom = 24.dp)),
        DeviceMatrixProfile("portrait_411x915_3btn", 411.dp, 915.dp, SafeEdgeInsets(top = 32.dp, bottom = 48.dp)),
        DeviceMatrixProfile("landscape_800x360_left_cutout", 800.dp, 360.dp, SafeEdgeInsets(start = 36.dp, bottom = 20.dp)),
        DeviceMatrixProfile("landscape_800x360_right_cutout", 800.dp, 360.dp, SafeEdgeInsets(end = 36.dp, bottom = 20.dp)),
        DeviceMatrixProfile("landscape_915x411_large_font", 915.dp, 411.dp, SafeEdgeInsets(start = 32.dp, end = 32.dp, bottom = 24.dp), fontScale = 1.3f),
    )

    private val dummyKeySender = object : KeyEventSender {
        override fun sendKeyEvent(scancode: UShort, vk: UShort, pressed: Boolean, modifiers: UByte) = Unit
        override fun sendUnicodeText(text: String) = Unit
    }

    private fun sampleStats() = FfiSessionStats(
        ewmaRttMs = 152.0,
        lastRttMs = 154uL,
        minRttMs = 148uL,
        activeTransport = FfiTransportKind.TCP_RELAY,
        rxBitrateKbps = 3200u,
        rxFps = 30.0,
        rxVideoFrames = 600uL,
        rxBytes = 1_048_576uL,
        txBytes = 131_072uL,
        reconnectCount = 0u,
    )

    @Test
    fun `5-config cutout and fontScale matrix holds strict sidebar, drawer, mutual-exclusion, and keyboard invariants`() {
        var profile by mutableStateOf(matrixProfiles.first())
        var drawerOpen by mutableStateOf(true)
        var keyboardOpen by mutableStateOf(false)
        var activeMonitor by mutableIntStateOf(0)
        val dualDisplays = listOf(
            RemoteDisplayInfo(0, "Primary", width = 2560, height = 1600, isPrimary = true),
            RemoteDisplayInfo(1, "Secondary", left = 2560, width = 1920, height = 1080),
        )

        composeRule.setContent {
            CompositionLocalProvider(LocalDensity provides Density(profile.density, profile.fontScale)) {
                AppTheme(
                    themeMode = ThemeMode.DARK,
                    useMonet = false,
                    enableFloatingBottomBar = false,
                ) {
                    Box(modifier = Modifier.size(profile.widthDp, profile.heightDp)) {
                        FloatingOrbAndControls(
                            sessionState = FfiSessionState.Connected(FfiTransportKind.TCP_RELAY),
                            stats = sampleStats(),
                            safeInsets = profile.safeInsets,
                            displays = dualDisplays,
                            activeMonitorIndex = activeMonitor,
                            onCycleMonitor = { activeMonitor = (activeMonitor + 1) % dualDisplays.size },
                            renderedFps = 30.0,
                            drawerExpandedOverride = drawerOpen,
                            onRightDrawerExpandedChange = { next ->
                                if (next) keyboardOpen = false
                                drawerOpen = next
                            },
                            inputMode = InputMode.TRACKPAD,
                            touchSettings = TouchSettings(),
                            zoomScale = 1.0f,
                            transportMode = FfiTransportMode.TCP_RELAY,
                            isLandscape = profile.widthDp > profile.heightDp,
                            showConnectionHud = true,
                            onToggleShowConnectionHud = {},
                            showVirtualMouseWheel = true,
                            onToggleVirtualMouseWheel = {},
                            showLeftMouseButtons = true,
                            onToggleLeftMouseButtons = {},
                            sidebarVisible = true,
                            onToggleSidebarVisible = {},
                            keyboardBarVisible = keyboardOpen,
                            bannerText = null,
                            panelUiState = ControlPanelUiState(),
                            onPanelUiStateChange = {},
                            keySender = dummyKeySender,
                            onToggleInputMode = {},
                            onUpdateTouchSettings = {},
                            onToggleKeyboardBar = {
                                val next = !keyboardOpen
                                if (next) drawerOpen = false
                                keyboardOpen = next
                            },
                            onToggleOrientation = {},
                            onResetZoom = {},
                            onSendQualityConfig = {},
                            onSendDisplayConfig = {},
                            onSetTransportMode = {},
                            onPushClipboard = {},
                            onRequestIdr = {},
                            onDisconnect = {},
                        )
                    }
                }
            }
        }

        for (p in matrixProfiles) {
            profile = p
            drawerOpen = true
            keyboardOpen = false
            composeRule.waitForIdle()

            val px = p.density
            val containerW = p.widthDp.value * px
            val sidebarBounds = composeRule.onNodeWithTag("RightRemoteSidebar").fetchSemanticsNode().boundsInRoot
            val expectedSidebarW = (RIGHT_SIDEBAR_WIDTH_DP + p.safeInsets.end).value * px
            assertEquals("${p.name}: sidebar outer background spans across end cutout", expectedSidebarW, sidebarBounds.width, 2f)
            assertEquals("${p.name}: sidebar flush to container right edge", containerW, sidebarBounds.right, 2f)
            val contentW = (sidebarBounds.width - p.safeInsets.end.value * px)
            assertEquals("${p.name}: interactive sidebar content remains uncompressed 54dp", RIGHT_SIDEBAR_WIDTH_DP.value * px, contentW, 2f)

            val drawerBounds = composeRule.onNodeWithTag("RightControlDrawer").fetchSemanticsNode().boundsInRoot
            val minLeftPx = (p.safeInsets.start + 44.dp).value * px - 2f
            assertTrue("${p.name}: drawer leaves >=44dp scrim past start cutout (${drawerBounds.left} >= $minLeftPx)", drawerBounds.left >= minLeftPx)
            assertTrue("${p.name}: drawer width <= 304dp", drawerBounds.width <= 304f * px + 2f)
            assertTrue("${p.name}: drawer sits flush left of sidebar without overlap", drawerBounds.right <= sidebarBounds.left + 2f)
            assertTrue("${p.name}: obsolete double-arrow card remains deleted", composeRule.onAllNodesWithText("上下调整与停靠位置").fetchSemanticsNodes().isEmpty())

            // Conditional multi-monitor cycle button is present when 2 displays exist
            composeRule.onNodeWithContentDescription("切换显示器").assertIsDisplayed()

            // Opening keyboard closes drawer (mutual exclusion) and keeps Row-1 height uniform
            composeRule.onNodeWithText("键盘").performClick()
            composeRule.waitForIdle()
            assertFalse("${p.name}: drawer closes when keyboard opens", drawerOpen)
            assertTrue("${p.name}: keyboard opens", keyboardOpen)

            val kbBounds = composeRule.onNodeWithTag("FloatingKeyboardBar").fetchSemanticsNode().boundsInRoot
            val expectedMaxKbHeightPx = (96f + p.safeInsets.bottom.value) * px + 2f
            assertTrue("${p.name}: keyboard stays compact (${kbBounds.height} <= $expectedMaxKbHeightPx)", kbBounds.height <= expectedMaxKbHeightPx)
            assertTrue("${p.name}: keyboard does not overlap sidebar", kbBounds.right <= sidebarBounds.left + 2f)

            val row1Children = composeRule.onNodeWithTag("KeyboardStripRow1").fetchSemanticsNode().children
            assertTrue("${p.name}: keyboard row1 has key chips", row1Children.size >= 5)
            val heights = row1Children.map { it.size.height.toFloat() }
            assertTrue("${p.name}: every keyboard row1 chip has non-zero height", heights.all { it > 0f })
            assertTrue(
                "${p.name}: keyboard row1 chip height variance must be <= 1px (min=${heights.min()}, max=${heights.max()})",
                heights.max() - heights.min() <= 1.5f,
            )

            val imeBoxBounds = composeRule.onNodeWithTag("KeyboardImeInputBox").fetchSemanticsNode().boundsInRoot
            assertTrue(
                "${p.name}: IME box stays usable width (${imeBoxBounds.width / px}dp)",
                imeBoxBounds.width / px >= 135f,
            )
        }
    }

    @Test
    fun `wheel scroll inertia travel matches within 10 percent between 60Hz and 120Hz and cancels after pause`() {
        fun simulateFling(dtSec: Float, density: Float): Int {
            var v = 600f * density
            var rem = 0f
            var totalWheel = 0
            val stepPx = WheelScrollIntegrator.stepPxForDensity(density)
            val stopVel = 22f * density
            var elapsed = 0f
            while (abs(v) >= stopVel && elapsed < 3f) {
                val (w, nextRem) = WheelScrollIntegrator.accumulate(rem, v * dtSec, stepPx)
                rem = nextRem
                totalWheel += w.toInt()
                v = WheelScrollIntegrator.decayVelocity(v, dtSec)
                elapsed += dtSec
            }
            return totalWheel
        }

        val travel60 = simulateFling(1f / 60f, density = 2.625f)
        val travel120 = simulateFling(1f / 120f, density = 2.625f)
        assertTrue("Expected non-zero fling travel ($travel60 vs $travel120)", travel60 > 100 && travel120 > 100)
        val ratio = travel120.toFloat() / travel60.toFloat()
        assertTrue("120Hz vs 60Hz fling travel must match within ±10% (ratio=$ratio)", ratio in 0.90f..1.10f)

        assertFalse(
            "Resting >= 60ms before lift must cancel fling inertia",
            WheelScrollIntegrator.shouldLaunchInertia(800f, pauseBeforeReleaseMs = 60L, density = 2.0f),
        )
        assertTrue(
            "Active release with < 60ms pause should launch fling inertia",
            WheelScrollIntegrator.shouldLaunchInertia(800f, pauseBeforeReleaseMs = 16L, density = 2.0f),
        )
    }

    @Test
    fun `direct IME sentinel forwards backspace on empty field and strips zero-width marker on commit`() {
        assertEquals(
            DirectImeAction.Backspace,
            DirectImeSentinel.processChange(
                previousText = DirectImeSentinel.TEXT,
                updatedText = "",
                hasComposition = false,
            ),
        )
        assertEquals(
            DirectImeAction.Commit("你好"),
            DirectImeSentinel.processChange(
                previousText = DirectImeSentinel.TEXT,
                updatedText = "${DirectImeSentinel.TEXT}你好",
                hasComposition = false,
            ),
        )
        assertEquals(
            DirectImeAction.KeepComposing,
            DirectImeSentinel.processChange(
                previousText = DirectImeSentinel.TEXT,
                updatedText = "${DirectImeSentinel.TEXT}ni",
                hasComposition = true,
            ),
        )
    }

    @Test
    fun `radial mouse rigid edge shift clears all four safe cutout bounds and wheel pad idempotently`() {
        val leftSafe = 180f
        val rightReserved = 160f
        val topSafe = 40f
        val bottomSafe = 60f
        val wheelPad = 24f
        val margin = 24f
        val wheelSize = 300f
        val w = 1600f
        val h = 720f

        val corners = listOf(0f to 0f, w to 0f, 0f to h, w to h)
        for ((cx, cy) in corners) {
            val shift1 = RadialMouseLayoutHelper.computeEdgeShift(
                cursorUnshiftedX = cx,
                cursorUnshiftedY = cy,
                leadX = 4f,
                leadY = 4f,
                wheelSizePx = wheelSize,
                containerWidthPx = w,
                containerHeightPx = h,
                rightSidebarWidthPx = rightReserved,
                marginPx = margin,
                expanded = true,
                leftSafePx = leftSafe,
                topSafePx = topSafe,
                bottomSafePx = bottomSafe,
                wheelPadPx = wheelPad,
            )
            val shift2 = RadialMouseLayoutHelper.computeEdgeShift(
                cursorUnshiftedX = cx,
                cursorUnshiftedY = cy,
                leadX = 4f,
                leadY = 4f,
                wheelSizePx = wheelSize,
                containerWidthPx = w,
                containerHeightPx = h,
                rightSidebarWidthPx = rightReserved,
                marginPx = margin,
                expanded = true,
                leftSafePx = leftSafe,
                topSafePx = topSafe,
                bottomSafePx = bottomSafe,
                wheelPadPx = wheelPad,
            )
            assertEquals("Rigid edge shift must be purely synchronous/idempotent with zero spring lag", shift1, shift2)
            val topLeft = RadialMouseLayoutHelper.computeRigidWheelTopLeft(cx, cy, shift1, 4f, 4f)
            assertTrue("Wheel left (${topLeft.x}) stays clear of left safe margin", topLeft.x >= leftSafe + margin + wheelPad - 1f)
            assertTrue("Wheel right (${topLeft.x + wheelSize}) stays clear of right sidebar", topLeft.x + wheelSize <= w - rightReserved - margin - wheelPad + 1f)
            assertTrue("Wheel top (${topLeft.y}) stays clear of top cutout", topLeft.y >= topSafe + margin + wheelPad - 1f)
            assertTrue("Wheel bottom (${topLeft.y + wheelSize}) stays clear of bottom bar", topLeft.y + wheelSize <= h - bottomSafe - margin - wheelPad + 1f)
        }
        assertEquals(Offset.Zero, RadialMouseLayoutHelper.computeEdgeShift(0f, 0f, 4f, 4f, wheelSize, w, h, rightReserved, margin, expanded = false))
    }

    @Test
    fun `touch engine replays historical MotionEvent samples and ignores FLAG_CANCELED pointer up`() {
        var normX = 0.5f
        var normY = 0.5f
        var absMoves = 0
        var clicks = 0
        val engine = TouchEngine(
            dispatcher = object : TouchInputDispatcher {
                override fun sendMouseMoveRel(dx: Int, dy: Int) = Unit
                override fun sendMouseMoveAbs(x: UShort, y: UShort) { absMoves++ }
                override fun sendMouseButton(button: FfiMouseButton, pressed: Boolean) = Unit
                override fun sendMouseClick(button: FfiMouseButton) { clicks++ }
                override fun sendMouseClickImmediate(button: FfiMouseButton) { clicks++ }
                override fun sendMouseWheel(dx: Short, dy: Short) = Unit
                override fun sendTouchEvent(points: List<FfiTouchPoint>) = Unit
                override fun onLocalCursorDelta(dxNorm: Float, dyNorm: Float) {
                    normX = (normX + dxNorm).coerceIn(0f, 1f)
                    normY = (normY + dyNorm).coerceIn(0f, 1f)
                }
                override fun onLocalCursorAbs(x: Float, y: Float) { normX = x; normY = y }
                override fun getLocalCursorNormalized(): Pair<Float, Float> = normX to normY
                override fun onViewportTransformChanged(transform: ViewportTransform) = Unit
                override fun onTouchFeedback(event: TouchFeedbackEvent) = Unit
            },
            touchSlopPx = 10f,
        )
        engine.updateViewportAndVideo(1000f, 500f, 1920f, 1080f)

        val down = MotionEvent.obtain(0L, 0L, MotionEvent.ACTION_DOWN, 200f, 200f, 0)
        engine.onAndroidMotionEvent(down)
        val move = MotionEvent.obtain(0L, 4L, MotionEvent.ACTION_MOVE, 220f, 200f, 0)
        move.addBatch(8L, 245f, 205f, 1f, 1f, 0)
        move.addBatch(12L, 270f, 210f, 1f, 1f, 0)
        engine.onAndroidMotionEvent(move)
        val up = MotionEvent.obtain(0L, 16L, MotionEvent.ACTION_UP, 270f, 210f, 0)
        engine.onAndroidMotionEvent(up)
        assertTrue("Expected historical batch samples to emit multiple pointer updates ($absMoves)", absMoves >= 2)
        down.recycle(); move.recycle(); up.recycle()

        // Two-finger tap canceled via FLAG_CANCELED on ACTION_POINTER_UP must emit 0 right-clicks
        val pProps = arrayOf(
            MotionEvent.PointerProperties().apply { id = 0; toolType = MotionEvent.TOOL_TYPE_FINGER },
            MotionEvent.PointerProperties().apply { id = 1; toolType = MotionEvent.TOOL_TYPE_FINGER },
        )
        val pCoords = arrayOf(
            MotionEvent.PointerCoords().apply { x = 300f; y = 250f },
            MotionEvent.PointerCoords().apply { x = 380f; y = 250f },
        )
        val d1 = MotionEvent.obtain(100L, 100L, MotionEvent.ACTION_DOWN, 1, pProps, pCoords, 0, 0, 1f, 1f, 0, 0, 0, 0)
        val d2 = MotionEvent.obtain(100L, 110L, MotionEvent.ACTION_POINTER_DOWN or (1 shl 8), 2, pProps, pCoords, 0, 0, 1f, 1f, 0, 0, 0, 0)
        val cancelUp = MotionEvent.obtain(100L, 140L, MotionEvent.ACTION_POINTER_UP or (1 shl 8), 2, pProps, pCoords, 0, 0, 1f, 1f, 0, 0, 0, MotionEvent.FLAG_CANCELED)
        engine.onAndroidMotionEvent(d1)
        engine.onAndroidMotionEvent(d2)
        engine.onAndroidMotionEvent(cancelUp)
        assertEquals("FLAG_CANCELED pointer-up must suppress synthetic tap/right-click", 0, clicks)
        d1.recycle(); d2.recycle(); cancelUp.recycle()
    }
}
