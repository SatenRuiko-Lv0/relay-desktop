package com.remotedesktop.client.ui

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyListState
import androidx.compose.material3.Text
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.layout.boundsInRoot
import androidx.compose.ui.layout.onGloballyPositioned
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.SemanticsActions
import androidx.compose.ui.semantics.SemanticsProperties
import androidx.compose.ui.test.SemanticsMatcher
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onAllNodesWithContentDescription
import androidx.compose.ui.test.onFirst
import androidx.compose.ui.test.onNodeWithContentDescription
import androidx.compose.ui.test.onNodeWithTag
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performScrollTo
import androidx.compose.ui.test.performTouchInput
import androidx.compose.ui.test.swipe
import androidx.compose.ui.test.swipeDown
import androidx.compose.ui.test.swipeLeft
import androidx.compose.ui.test.swipeRight
import androidx.compose.ui.test.swipeUp
import androidx.compose.ui.unit.dp
import com.remotedesktop.client.cursor.CursorStateModel
import com.remotedesktop.client.input.InputMode
import com.remotedesktop.client.input.PointerSample
import com.remotedesktop.client.input.TouchActionType
import com.remotedesktop.client.input.TouchEngine
import com.remotedesktop.client.input.TouchFeedbackEvent
import com.remotedesktop.client.input.TouchFeedbackType
import com.remotedesktop.client.input.TouchFrame
import com.remotedesktop.client.input.TouchInputDispatcher
import com.remotedesktop.client.input.TouchSettings
import com.remotedesktop.client.input.ViewportTransform
import com.remotedesktop.client.ui.liquid.ColorBackdrop
import com.remotedesktop.client.ui.liquid.FloatingBottomBar
import com.remotedesktop.client.ui.liquid.FloatingBottomBarItem
import com.remotedesktop.client.ui.liquid.LiquidSlider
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
import uniffi.core_client_ffi.FfiCursorState
import uniffi.core_client_ffi.FfiMouseButton
import uniffi.core_client_ffi.FfiSessionState
import uniffi.core_client_ffi.FfiSessionStats
import uniffi.core_client_ffi.FfiTouchPhase
import uniffi.core_client_ffi.FfiTouchPoint
import uniffi.core_client_ffi.FfiTransportKind
import uniffi.core_client_ffi.FfiTransportMode

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], qualifiers = "w411dp-h891dp-xxhdpi")
class Gate2ChallengerProbeTest {

    @get:Rule
    val composeRule = createComposeRule()

    private fun sampleStats(
        lastRttMs: ULong = 537uL,
        ewmaRttMs: Double = 172.4,
    ) = FfiSessionStats(
        ewmaRttMs = ewmaRttMs,
        lastRttMs = lastRttMs,
        minRttMs = 152uL,
        activeTransport = FfiTransportKind.TCP_RELAY,
        rxBitrateKbps = 8000u,
        rxFps = 60.0,
        rxVideoFrames = 1800uL,
        rxBytes = 2_097_152uL,
        txBytes = 524_288uL,
        reconnectCount = 0u,
    )

    // ==================== PROBE 1: Scrolling & Gesture Conflicts ====================

    @Test
    fun `probe 1a - SettingsTabScreen slanted 15deg drags, down drags, and fast flings over LiquidToggle and LiquidSteppedSlider`() {
        var uiSettings by mutableStateOf(AppUiSettings())
        var transportMode by mutableStateOf(FfiTransportMode.AUTO)

        composeRule.setContent {
            AppTheme(
                themeMode = ThemeMode.DARK,
                useMonet = false,
                enableBlur = false,
                enableFloatingBottomBar = true,
                enableLiquidGlass = true,
            ) {
                MainShell(
                    deviceId = "DEV-PROBE-01",
                    sessionState = FfiSessionState.Disconnected,
                    transportMode = transportMode,
                    savedRelayUri = null,
                    importedRelayConfig = null,
                    onlineHosts = emptyList(),
                    isDiscoveringHosts = false,
                    pairedHosts = emptyList(),
                    connectionHistory = emptyList(),
                    statusMessage = null,
                    lastError = null,
                    uiSettings = uiSettings,
                    onUpdateUiSettings = { block -> uiSettings = block(uiSettings) },
                    onSaveRelayUri = {},
                    onClearRelayUri = {},
                    onRefreshOnlineHosts = {},
                    onConnectOnlineHost = {},
                    onConnectPairedHost = {},
                    onRemovePairedHost = {},
                    onImportLegacyUri = {},
                    onPairWithCode = { _, _, _, _ -> },
                    onSetTransportMode = { transportMode = it },
                    onClearHistory = {},
                    onDismissError = {},
                )
            }
        }

        composeRule.onNodeWithText("设置").performClick()
        composeRule.waitForIdle()

        val initialLiquidGlass = uiSettings.enableLiquidGlass
        val initialSensitivity = uiSettings.cursorSensitivity

        // 1) Slanted ~15 degree upward drag directly over LiquidToggle (dx = +90, dy = -340 -> atan(90/340) = 14.8 deg)
        val anchor0 = composeRule.onNodeWithText("界面与液态玻璃").fetchSemanticsNode().boundsInRoot.top
        composeRule.onAllNodes(
            SemanticsMatcher.expectValue(SemanticsProperties.Role, Role.Switch),
            useUnmergedTree = true,
        ).onFirst().performTouchInput {
            swipe(
                start = center,
                end = Offset(centerX + 90f, centerY - 340f),
                durationMillis = 200L,
            )
        }
        composeRule.waitForIdle()
        val anchor1 = composeRule.onNodeWithText("界面与液态玻璃").fetchSemanticsNode().boundsInRoot.top
        assertTrue("15deg slanted swipe up over LiquidToggle must scroll ($anchor1 < $anchor0)", anchor1 < anchor0)
        assertEquals("15deg slanted swipe must NOT toggle LiquidToggle", initialLiquidGlass, uiSettings.enableLiquidGlass)

        // 2) Downward drag directly over LiquidToggle
        composeRule.onAllNodes(
            SemanticsMatcher.expectValue(SemanticsProperties.Role, Role.Switch),
            useUnmergedTree = true,
        ).onFirst().performTouchInput {
            swipe(
                start = center,
                end = Offset(centerX - 60f, centerY + 300f),
                durationMillis = 200L,
            )
        }
        composeRule.waitForIdle()
        val anchor2 = composeRule.onNodeWithText("界面与液态玻璃").fetchSemanticsNode().boundsInRoot.top
        assertTrue("Downward drag over LiquidToggle must scroll back down ($anchor2 > $anchor1)", anchor2 > anchor1)
        assertEquals(initialLiquidGlass, uiSettings.enableLiquidGlass)

        // 3) Fast fling upward (durationMillis = 60ms) over LiquidSteppedSlider
        composeRule.onNodeWithText("触控板指针灵敏度").performScrollTo().assertIsDisplayed()
        val sliderTrack = composeRule.onNodeWithTag("SensitivitySliderTrack")
        sliderTrack.performScrollTo().assertIsDisplayed()
        val sTopBefore = sliderTrack.fetchSemanticsNode().boundsInRoot.top
        sliderTrack.performTouchInput {
            swipe(
                start = center,
                end = Offset(centerX + 80f, centerY - 320f),
                durationMillis = 60L,
            )
        }
        composeRule.waitForIdle()
        val sTopAfter = composeRule.onNodeWithTag("SensitivitySliderTrack").fetchSemanticsNode().boundsInRoot.top
        assertTrue("Fast slanted fling over LiquidSteppedSlider must scroll ($sTopAfter < $sTopBefore)", sTopAfter < sTopBefore)
        assertEquals("Fast slanted fling must NOT mutate sensitivity", initialSensitivity, uiSettings.cursorSensitivity, 1e-4f)

        // 4) Downward drag over ScrollSpeedSliderTrack (LiquidSteppedSlider)
        val scrollTrack = composeRule.onNodeWithTag("ScrollSpeedSliderTrack")
        scrollTrack.performScrollTo().assertIsDisplayed()
        val initialScroll = uiSettings.scrollSpeed
        val scTopBefore = scrollTrack.fetchSemanticsNode().boundsInRoot.top
        scrollTrack.performTouchInput {
            swipe(
                start = center,
                end = Offset(centerX - 70f, centerY + 280f),
                durationMillis = 120L,
            )
        }
        composeRule.waitForIdle()
        val scTopAfter = composeRule.onNodeWithTag("ScrollSpeedSliderTrack").fetchSemanticsNode().boundsInRoot.top
        assertTrue("Downward slanted drag over ScrollSpeedSlider must scroll ($scTopAfter > $scTopBefore)", scTopAfter > scTopBefore)
        assertEquals(initialScroll, uiSettings.scrollSpeed, 1e-4f)
    }

    @Test
    fun `probe 1b - LiquidSlider inside LazyColumn yields vertical, 15deg slanted, and fast flings while responding to horizontal drag`() {
        var sliderValue by mutableFloatStateOf(0.5f)
        val listState = LazyListState()

        composeRule.setContent {
            AppTheme(
                themeMode = ThemeMode.DARK,
                useMonet = false,
                enableBlur = false,
                enableFloatingBottomBar = false,
                enableLiquidGlass = false,
            ) {
                val backdrop = ColorBackdrop(Color(0xFF1E293B))
                LazyColumn(
                    state = listState,
                    modifier = Modifier.fillMaxSize().testTag("ProbeLazyColumn"),
                    contentPadding = PaddingValues(16.dp),
                    verticalArrangement = Arrangement.spacedBy(16.dp),
                ) {
                    item { Text("HeaderItem", modifier = Modifier.height(80.dp)) }
                    item {
                        LiquidSlider(
                            value = sliderValue,
                            onValueChange = { sliderValue = it },
                            valueRange = 0f..1f,
                            backdrop = backdrop,
                            contentDescription = "ProbeLiquidSlider",
                            modifier = Modifier.testTag("ProbeLiquidSlider"),
                        )
                    }
                    items(20) { idx ->
                        Text("Item $idx", modifier = Modifier.fillMaxWidth().height(80.dp))
                    }
                }
            }
        }
        composeRule.waitForIdle()

        val sliderNode = composeRule.onNodeWithTag("ProbeLiquidSlider")

        // 15deg slanted upward drag over LiquidSlider
        sliderNode.performTouchInput {
            swipe(
                start = center,
                end = Offset(centerX + 80f, centerY - 310f),
                durationMillis = 150L,
            )
        }
        composeRule.waitForIdle()
        assertEquals("Vertical slanted drag over LiquidSlider must NOT mutate value", 0.5f, sliderValue, 1e-4f)
        assertTrue("LazyColumn must have scrolled down", listState.firstVisibleItemIndex > 0 || listState.firstVisibleItemScrollOffset > 0)

        // Scroll back to top so HeaderItem & ProbeLiquidSlider are visible
        composeRule.onNodeWithTag("ProbeLazyColumn").performTouchInput {
            swipeDown(startY = centerY - 200f, endY = centerY + 600f)
        }
        composeRule.waitForIdle()
        composeRule.onNodeWithTag("ProbeLiquidSlider").assertIsDisplayed()

        // Downward drag over LiquidSlider (while scrolled slightly down first)
        composeRule.onNodeWithTag("ProbeLazyColumn").performTouchInput {
            swipeUp(startY = centerY, endY = centerY - 120f)
        }
        composeRule.waitForIdle()
        val posBeforeDown = composeRule.onNodeWithTag("ProbeLiquidSlider").fetchSemanticsNode().boundsInRoot.top
        composeRule.onNodeWithTag("ProbeLiquidSlider").performTouchInput {
            swipe(
                start = center,
                end = Offset(centerX - 40f, centerY + 180f),
                durationMillis = 150L,
            )
        }
        composeRule.waitForIdle()
        val posAfterDown = composeRule.onNodeWithTag("ProbeLiquidSlider").fetchSemanticsNode().boundsInRoot.top
        assertTrue("Downward drag over LiquidSlider must scroll back ($posAfterDown > $posBeforeDown)", posAfterDown > posBeforeDown)
        assertEquals("Downward drag over LiquidSlider must NOT mutate value", 0.5f, sliderValue, 1e-4f)

        // Fast vertical fling over LiquidSlider
        val offsetBeforeFling = listState.firstVisibleItemScrollOffset
        composeRule.onNodeWithTag("ProbeLiquidSlider").performTouchInput {
            swipe(
                start = center,
                end = Offset(centerX - 40f, centerY - 250f),
                durationMillis = 45L,
            )
        }
        composeRule.waitForIdle()
        assertEquals("Fast vertical fling over LiquidSlider must NOT mutate value", 0.5f, sliderValue, 1e-4f)
        assertTrue(
            "Fast vertical fling must scroll LazyColumn",
            listState.firstVisibleItemIndex > 0 || listState.firstVisibleItemScrollOffset > offsetBeforeFling,
        )

        // Scroll back to top and test horizontal drag on LiquidSlider
        composeRule.onNodeWithTag("ProbeLazyColumn").performTouchInput {
            swipeDown(startY = centerY - 200f, endY = centerY + 600f)
        }
        composeRule.waitForIdle()
        composeRule.onNodeWithTag("ProbeLiquidSlider").assertIsDisplayed()
        composeRule.onNodeWithTag("ProbeLiquidSlider").performTouchInput {
            swipeRight(startX = centerX, endX = right - 10f)
        }
        composeRule.waitForIdle()
        assertTrue("Horizontal swipe on LiquidSlider must increase value ($sliderValue > 0.6)", sliderValue > 0.6f)
    }

    @Test
    fun `probe 1c - UuRightControlDrawer touch-drag scrolling across all 4 pages, per-page scroll reset, and transport chips horizontal scroll`() {
        var inputMode by mutableStateOf(InputMode.TRACKPAD)
        var touchSettings by mutableStateOf(TouchSettings())
        var transportMode by mutableStateOf(FfiTransportMode.AUTO)
        var panelState by mutableStateOf(ControlPanelUiState())

        composeRule.setContent {
            AppTheme(
                themeMode = ThemeMode.DARK,
                useMonet = false,
                enableBlur = false,
                enableFloatingBottomBar = false,
                enableLiquidGlass = false,
            ) {
                Box(
                    modifier = Modifier
                        .fillMaxWidth()
                        .height(360.dp),
                ) {
                    FloatingOrbAndControls(
                        sessionState = FfiSessionState.Connected(FfiTransportKind.TCP_RELAY),
                        stats = sampleStats(),
                        inputMode = inputMode,
                        touchSettings = touchSettings,
                        zoomScale = 1.0f,
                        transportMode = transportMode,
                        isLandscape = true,
                        showConnectionHud = true,
                        onToggleShowConnectionHud = {},
                        showVirtualMouseWheel = true,
                        onToggleVirtualMouseWheel = {},
                        showLeftMouseButtons = true,
                        onToggleLeftMouseButtons = {},
                        sidebarVisible = true,
                        onToggleSidebarVisible = {},
                        keyboardBarVisible = false,
                        bannerText = null,
                        panelUiState = panelState,
                        onPanelUiStateChange = { panelState = it },
                        keySender = object : KeyEventSender {
                            override fun sendKeyEvent(scancode: UShort, vk: UShort, pressed: Boolean, modifiers: UByte) = Unit
                            override fun sendUnicodeText(text: String) = Unit
                        },
                        onToggleInputMode = { inputMode = it },
                        onUpdateTouchSettings = { touchSettings = it },
                        onToggleKeyboardBar = {},
                        onToggleOrientation = {},
                        onResetZoom = {},
                        onSendQualityConfig = {},
                        onSendDisplayConfig = {},
                        onSetTransportMode = { transportMode = it },
                        onPushClipboard = {},
                        onRequestIdr = {},
                        onDisconnect = {},
                    )
                }
            }
        }

        // Open drawer
        composeRule.onNodeWithContentDescription("FloatingOrb").performClick()
        composeRule.waitForIdle()

        // 1) HOME page touch-drag scroll
        val homeTopBefore = composeRule.onNodeWithText("虚拟鼠标轮盘").fetchSemanticsNode().boundsInRoot.top
        composeRule.onNodeWithText("虚拟鼠标轮盘").performTouchInput {
            swipeUp(startY = centerY, endY = centerY - 300f)
        }
        composeRule.waitForIdle()
        val homeTopAfter = composeRule.onNodeWithText("虚拟鼠标轮盘").fetchSemanticsNode().boundsInRoot.top
        assertTrue("HOME must scroll via touch-drag ($homeTopAfter < $homeTopBefore)", homeTopAfter < homeTopBefore)

        // 2) Switch to DISPLAY -> must reset scroll to 0 -> touch-drag scroll works
        composeRule.onNodeWithText("显示与画质").performScrollTo().performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithText("目标帧率").assertIsDisplayed()
        val dispTopBefore = composeRule.onNodeWithText("目标帧率").fetchSemanticsNode().boundsInRoot.top
        composeRule.onNodeWithText("目标帧率").performTouchInput {
            swipeUp(startY = centerY, endY = centerY - 300f)
        }
        composeRule.waitForIdle()
        val dispTopAfter = composeRule.onNodeWithText("目标帧率").fetchSemanticsNode().boundsInRoot.top
        assertTrue("DISPLAY must scroll via touch-drag ($dispTopAfter < $dispTopBefore)", dispTopAfter < dispTopBefore)

        // Go back to HOME -> scroll resets to 0 so top telemetry header is immediately displayed
        composeRule.onNodeWithContentDescription("返回").performScrollTo().performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithText("极速 TCP · 172ms · 60fps").assertIsDisplayed()

        // 3) Switch to SHORTCUTS -> touch-drag scroll works
        composeRule.onNodeWithText("系统快捷操作").performScrollTo().performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithText("点按即向被控电脑发送组合键").assertIsDisplayed()
        val scBefore = composeRule.onNodeWithText("点按即向被控电脑发送组合键").fetchSemanticsNode().boundsInRoot.top
        composeRule.onNodeWithText("点按即向被控电脑发送组合键").performTouchInput {
            swipeUp(startY = centerY, endY = centerY - 280f)
        }
        composeRule.waitForIdle()
        val scAfter = composeRule.onNodeWithText("点按即向被控电脑发送组合键").fetchSemanticsNode().boundsInRoot.top
        assertTrue("SHORTCUTS must scroll via touch-drag ($scAfter < $scBefore)", scAfter < scBefore)

        composeRule.onNodeWithContentDescription("返回").performScrollTo().performClick()
        composeRule.waitForIdle()

        // 4) Switch to CONTROL_NET -> touch-drag scroll works, transport chips scroll horizontally without clipping
        composeRule.onNodeWithText("操控与网络").performScrollTo().performClick()
        composeRule.waitForIdle()
        val cnBefore = composeRule.onNodeWithText("指针灵敏度").fetchSemanticsNode().boundsInRoot.top
        composeRule.onNodeWithText("指针灵敏度").performTouchInput {
            swipeUp(startY = centerY, endY = centerY - 300f)
        }
        composeRule.waitForIdle()
        val cnAfter = composeRule.onNodeWithText("指针灵敏度").fetchSemanticsNode().boundsInRoot.top
        assertTrue("CONTROL_NET must scroll via touch-drag ($cnAfter < $cnBefore)", cnAfter < cnBefore)

        composeRule.onNodeWithText("传输通道").performScrollTo().assertIsDisplayed()
        val chipRowLeftBefore = composeRule.onNodeWithText("极速TCP").fetchSemanticsNode().boundsInRoot.left
        composeRule.onNodeWithText("极速TCP").performTouchInput { swipeLeft() }
        composeRule.waitForIdle()
        val chipRowLeftAfter = composeRule.onNodeWithText("极速TCP").fetchSemanticsNode().boundsInRoot.left
        assertTrue("Transport chip row must scroll horizontally ($chipRowLeftAfter <= $chipRowLeftBefore)", chipRowLeftAfter <= chipRowLeftBefore)
        val quicNode = composeRule.onNodeWithText("QUIC")
        quicNode.performScrollTo().assertIsDisplayed()
        val quicBounds = quicNode.fetchSemanticsNode().boundsInRoot
        assertTrue("QUIC chip must not wrap/clip (height=${quicBounds.height})", quicBounds.height > 0f && quicBounds.width > 0f)
        quicNode.performClick()
        composeRule.waitForIdle()
        assertEquals(FfiTransportMode.FORCE_QUIC, transportMode)
    }

    // ==================== PROBE 2: Post-Open Top/Bottom Adjustment Buttons ====================

    @Test
    fun `probe 2a - RadialVirtualMouse center drag keeps LeftBarMouseTrigger mounted, SCROLL_TOP zones & 48dp close button`() {
        var expanded by mutableStateOf(false)
        var boxW by mutableFloatStateOf(0f)
        var boxH by mutableFloatStateOf(0f)
        val buttons = mutableListOf<Pair<FfiMouseButton, Boolean>>()
        val wheels = mutableListOf<Pair<Short, Short>>()
        var cursorPos by mutableStateOf(1200f to 500f)
        var leftTriggersVisibleLatest by mutableStateOf(false)

        composeRule.setContent {
            AppTheme(
                themeMode = ThemeMode.DARK,
                useMonet = false,
                enableBlur = false,
                enableFloatingBottomBar = false,
                enableLiquidGlass = false,
            ) {
                Box(
                    modifier = Modifier
                        .fillMaxSize()
                        .onGloballyPositioned { coords ->
                            boxW = coords.size.width.toFloat()
                            boxH = coords.size.height.toFloat()
                        },
                ) {
                    RadialVirtualMouseOverlay(
                        containerWidthPx = boxW,
                        containerHeightPx = boxH,
                        leftBarWidthPx = 140f,
                        rightSidebarWidthPx = 160f,
                        showLeftMouseButtons = true,
                        showLeftTelemetry = true,
                        touchSettings = TouchSettings(),
                        expanded = expanded,
                        cursorUnshiftedScreenPos = cursorPos,
                        onCanvasEdgeShiftChange = {},
                        onExpandedChange = { expanded = it },
                        onAnyButtonPressedChange = {},
                        onPointerDragActiveChange = {},
                        onLeftBarTriggersVisibleChange = { leftTriggersVisibleLatest = it },
                        getCursorUnliftedScreenPos = { cursorPos },
                        onMoveCursorByScreenDeltaApplied = { dx, dy ->
                            cursorPos = (cursorPos.first + dx) to (cursorPos.second + dy)
                            dx to dy
                        },
                        onSendMouseButton = { b, p -> buttons.add(b to p) },
                        onSendMouseWheel = { dx, dy -> wheels.add(dx to dy) },
                    )
                }
            }
        }
        composeRule.waitForIdle()

        // Open RadialVirtualMouse
        composeRule.onNodeWithContentDescription("VirtualMouseToggle").performClick()
        composeRule.waitForIdle()
        assertTrue(expanded)
        assertTrue(leftTriggersVisibleLatest)
        composeRule.onNodeWithContentDescription("VirtualMouseLeftBarRightClick").assertIsDisplayed()
        composeRule.onNodeWithContentDescription("VirtualMouseLeftBarLeftClick").assertIsDisplayed()

        // Drag center `✛` of RadialVirtualMouseWheel -> release -> LeftBarMouseTrigger MUST stay mounted!
        val wheelNode = composeRule.onNodeWithContentDescription("RadialVirtualMouseWheel")
        wheelNode.performTouchInput {
            swipe(
                start = center,
                end = Offset(centerX + 40f, centerY + 30f),
                durationMillis = 120L,
            )
        }
        composeRule.waitForIdle()
        assertTrue("LeftBar triggers must stay mounted when center drag stops", leftTriggersVisibleLatest)
        composeRule.onNodeWithContentDescription("VirtualMouseLeftBarRightClick").assertIsDisplayed()
        composeRule.onNodeWithContentDescription("VirtualMouseLeftBarLeftClick").assertIsDisplayed()

        // Verify SCROLL_TOP upper (+120) vs lower (-120) tap hit zones on actual wheel Canvas!
        wheels.clear()
        val wheelTopPadPx = with(composeRule.density) { 12.dp.toPx() }
        val upperTapOffsetY = wheelTopPadPx + with(composeRule.density) { 10.dp.toPx() }
        val lowerTapOffsetY = wheelTopPadPx + with(composeRule.density) { 40.dp.toPx() }

        wheelNode.performTouchInput {
            down(Offset(centerX, upperTapOffsetY))
            up()
        }
        composeRule.waitForIdle()
        assertEquals("Upper SCROLL_TOP tap must emit +120", listOf(0.toShort() to 120.toShort()), wheels)

        wheels.clear()
        wheelNode.performTouchInput {
            down(Offset(centerX, lowerTapOffsetY))
            up()
        }
        composeRule.waitForIdle()
        assertEquals("Lower SCROLL_TOP tap must emit -120", listOf(0.toShort() to (-120).toShort()), wheels)

        // Verify RIGHT_BUTTON center tap still hits RIGHT_BUTTON cleanly (not stolen by close button)
        buttons.clear()
        val rightBtnY = wheelTopPadPx + with(composeRule.density) { 76.dp.toPx() }
        val rightBtnX = wheelTopPadPx + with(composeRule.density) { 126.dp.toPx() }
        wheelNode.performTouchInput {
            down(Offset(rightBtnX, rightBtnY))
            up()
        }
        composeRule.waitForIdle()
        assertEquals(listOf(FfiMouseButton.RIGHT to true, FfiMouseButton.RIGHT to false), buttons)

        // Verify `×` close button clickable container has >= 48.dp target
        val min48Px = with(composeRule.density) { 48.dp.toPx() } - 1f
        val closeClickable = composeRule.onAllNodes(
            SemanticsMatcher("close clickable ancestor") { node ->
                node.config.contains(SemanticsActions.OnClick) &&
                    node.children.any { ch ->
                        ch.children.any { gc ->
                            gc.config.getOrElseNullable(SemanticsProperties.ContentDescription) { null }
                                ?.contains("收起虚拟鼠标") == true
                        }
                    }
            },
            useUnmergedTree = true,
        ).onFirst()
        val closeBounds = closeClickable.fetchSemanticsNode().boundsInRoot
        assertTrue("Close button width >= 48dp (${closeBounds.width})", closeBounds.width >= min48Px)
        assertTrue("Close button height >= 48dp (${closeBounds.height})", closeBounds.height >= min48Px)

        composeRule.onNodeWithContentDescription("收起虚拟鼠标").performClick()
        composeRule.waitForIdle()
        assertFalse(expanded)
    }

    @Test
    fun `probe 2b - FloatingKeyboardBar post-open dock toggle, 48dp arrow keys, RightRemoteSidebar collapse & drawer adjust buttons`() {
        var sidebarVisible by mutableStateOf(true)
        var keyboardVisible by mutableStateOf(false)
        var keyboardDockedTop by mutableStateOf(false)
        var verticalBias by mutableFloatStateOf(0.5f)
        var panelState by mutableStateOf(ControlPanelUiState())
        val sentKeys = mutableListOf<Pair<UShort, Boolean>>()
        val wheelEvents = mutableListOf<Pair<Short, Short>>()

        composeRule.setContent {
            AppTheme(
                themeMode = ThemeMode.DARK,
                useMonet = false,
                enableBlur = false,
                enableFloatingBottomBar = false,
                enableLiquidGlass = false,
            ) {
                Box(modifier = Modifier.fillMaxSize()) {
                    FloatingOrbAndControls(
                        sessionState = FfiSessionState.Connected(FfiTransportKind.TCP_RELAY),
                        stats = sampleStats(),
                        inputMode = InputMode.TRACKPAD,
                        touchSettings = TouchSettings(),
                        zoomScale = 1.0f,
                        transportMode = FfiTransportMode.TCP_RELAY,
                        isLandscape = true,
                        showConnectionHud = true,
                        onToggleShowConnectionHud = {},
                        showVirtualMouseWheel = true,
                        onToggleVirtualMouseWheel = {},
                        showLeftMouseButtons = true,
                        onToggleLeftMouseButtons = {},
                        sidebarVisible = sidebarVisible,
                        onToggleSidebarVisible = { sidebarVisible = !sidebarVisible },
                        keyboardBarVisible = keyboardVisible,
                        bannerText = null,
                        panelUiState = panelState,
                        onPanelUiStateChange = { panelState = it },
                        keySender = object : KeyEventSender {
                            override fun sendKeyEvent(scancode: UShort, vk: UShort, pressed: Boolean, modifiers: UByte) {
                                sentKeys.add(vk to pressed)
                            }
                            override fun sendUnicodeText(text: String) = Unit
                        },
                        onToggleInputMode = {},
                        onUpdateTouchSettings = {},
                        onToggleKeyboardBar = { keyboardVisible = !keyboardVisible },
                        onToggleOrientation = {},
                        onResetZoom = {},
                        onSendQualityConfig = {},
                        onSendDisplayConfig = {},
                        onSetTransportMode = {},
                        onPushClipboard = {},
                        onRequestIdr = {},
                        onDisconnect = {},
                        onSendMouseWheel = { dx, dy -> wheelEvents.add(dx to dy) },
                        keyboardDockedTop = keyboardDockedTop,
                        onToggleKeyboardDock = { keyboardDockedTop = !keyboardDockedTop },
                        sidebarVerticalBias = verticalBias,
                        onAdjustVerticalBias = { verticalBias = it },
                    )
                }
            }
        }

        val min48Px = with(composeRule.density) { 48.dp.toPx() } - 1f

        // 1) Verify RightRemoteSidebar collapse chevron >= 48dp and collapses to FloatingOrb handle >= 48dp
        val collapseIcon = composeRule.onNodeWithContentDescription("隐藏侧边栏")
        collapseIcon.assertIsDisplayed()
        collapseIcon.performClick()
        composeRule.waitForIdle()
        assertFalse(sidebarVisible)

        val expandOrb = composeRule.onNodeWithContentDescription("FloatingOrb")
        expandOrb.assertIsDisplayed()
        val orbBounds = expandOrb.fetchSemanticsNode().boundsInRoot
        assertTrue("Collapsed FloatingOrb height >= 48dp (${orbBounds.height}px)", orbBounds.height >= min48Px)
        expandOrb.performClick()
        composeRule.waitForIdle()
        assertTrue(sidebarVisible)

        // 2) Open UuRightControlDrawer and verify all post-open ▲/▼ adjustment buttons
        composeRule.onNodeWithContentDescription("FloatingOrb").performClick()
        composeRule.waitForIdle()

        val upBias = composeRule.onNodeWithContentDescription("向上调整位置")
        val downBias = composeRule.onNodeWithContentDescription("向下调整位置")
        val upScroll = composeRule.onNodeWithContentDescription("向上滚动一格")
        val downScroll = composeRule.onNodeWithContentDescription("向下滚动一格")
        upBias.performScrollTo().assertIsDisplayed()
        assertTrue(upBias.fetchSemanticsNode().boundsInRoot.height >= min48Px)
        downBias.performScrollTo().assertIsDisplayed()
        assertTrue(downBias.fetchSemanticsNode().boundsInRoot.height >= min48Px)
        upBias.performClick()
        composeRule.waitForIdle()
        assertEquals(0.25f, verticalBias, 1e-3f)
        downBias.performClick()
        composeRule.waitForIdle()
        assertEquals(0.50f, verticalBias, 1e-3f)

        upScroll.performScrollTo().assertIsDisplayed()
        assertTrue(upScroll.fetchSemanticsNode().boundsInRoot.height >= min48Px)
        downScroll.performScrollTo().assertIsDisplayed()
        assertTrue(downScroll.fetchSemanticsNode().boundsInRoot.height >= min48Px)
        upScroll.performClick()
        downScroll.performClick()
        composeRule.waitForIdle()
        assertEquals(listOf(0.toShort() to 120.toShort(), 0.toShort() to (-120).toShort()), wheelEvents)

        composeRule.onNodeWithContentDescription("关闭抽屉").performScrollTo().performClick()
        composeRule.waitForIdle()

        // 3) Open FloatingKeyboardBar -> verify ↑/↓ accessible (>= 48dp) and dispatch VK_UP (0x26) / VK_DOWN (0x28)
        composeRule.onNodeWithText("键盘").performClick()
        composeRule.waitForIdle()
        val upArrow = composeRule.onNodeWithText("↑")
        val downArrow = composeRule.onNodeWithText("↓")
        upArrow.assertIsDisplayed()
        downArrow.assertIsDisplayed()
        assertTrue(upArrow.fetchSemanticsNode().boundsInRoot.height >= min48Px)
        assertTrue(downArrow.fetchSemanticsNode().boundsInRoot.height >= min48Px)
        upArrow.performClick()
        downArrow.performClick()
        composeRule.waitForIdle()
        assertTrue(sentKeys.contains(0x26u.toUShort() to true))
        assertTrue(sentKeys.contains(0x28u.toUShort() to true))

        // Toggle 置顶/置底 cleanly flips BottomCenter -> TopCenter -> BottomCenter
        val dockTopBtn = composeRule.onNodeWithContentDescription("置顶键盘")
        val bottomPos = dockTopBtn.fetchSemanticsNode().boundsInRoot.top
        dockTopBtn.performClick()
        composeRule.waitForIdle()
        assertTrue(keyboardDockedTop)
        val dockBottomBtn = composeRule.onNodeWithContentDescription("置底键盘")
        val topPos = dockBottomBtn.fetchSemanticsNode().boundsInRoot.top
        assertTrue("TopCenter ($topPos) must be above BottomCenter ($bottomPos)", topPos < bottomPos)
        dockBottomBtn.performClick()
        composeRule.waitForIdle()
        assertFalse(keyboardDockedTop)
    }

    @Test
    fun `probe 2c - RightRemoteSidebar vertical drag emits mouse wheel events while short tap opens drawer`() {
        val wheelEvents = mutableListOf<Pair<Short, Short>>()
        var drawerOpen = false

        composeRule.setContent {
            AppTheme(
                themeMode = ThemeMode.DARK,
                useMonet = false,
                enableBlur = false,
                enableFloatingBottomBar = false,
                enableLiquidGlass = false,
            ) {
                Box(modifier = Modifier.fillMaxSize()) {
                    FloatingOrbAndControls(
                        sessionState = FfiSessionState.Connected(FfiTransportKind.TCP_RELAY),
                        stats = sampleStats(),
                        inputMode = InputMode.TRACKPAD,
                        touchSettings = TouchSettings(),
                        zoomScale = 1.0f,
                        transportMode = FfiTransportMode.TCP_RELAY,
                        isLandscape = true,
                        showConnectionHud = true,
                        onToggleShowConnectionHud = {},
                        showVirtualMouseWheel = true,
                        onToggleVirtualMouseWheel = {},
                        showLeftMouseButtons = true,
                        onToggleLeftMouseButtons = {},
                        sidebarVisible = true,
                        onToggleSidebarVisible = {},
                        keyboardBarVisible = false,
                        bannerText = null,
                        panelUiState = ControlPanelUiState(),
                        onPanelUiStateChange = {},
                        keySender = object : KeyEventSender {
                            override fun sendKeyEvent(scancode: UShort, vk: UShort, pressed: Boolean, modifiers: UByte) = Unit
                            override fun sendUnicodeText(text: String) = Unit
                        },
                        onToggleInputMode = {},
                        onUpdateTouchSettings = {},
                        onToggleKeyboardBar = {},
                        onToggleOrientation = {},
                        onResetZoom = {},
                        onSendQualityConfig = {},
                        onSendDisplayConfig = {},
                        onSetTransportMode = {},
                        onPushClipboard = {},
                        onRequestIdr = {},
                        onDisconnect = {},
                        onSendMouseWheel = { dx, dy -> wheelEvents.add(dx to dy) },
                        onRightDrawerExpandedChange = { drawerOpen = it },
                    )
                }
            }
        }
        composeRule.waitForIdle()

        // Vertical drag on RightRemoteSidebar over "桌面" item (> 12dp slop) must emit wheel events and NOT open drawer
        composeRule.onNodeWithText("桌面").performTouchInput {
            swipeUp(startY = centerY + 120f, endY = centerY - 220f)
        }
        composeRule.waitForIdle()
        assertTrue("Vertical swipe on RightRemoteSidebar must emit wheel events", wheelEvents.isNotEmpty())
        assertTrue("Natural scroll upward drag emits negative dy", wheelEvents.all { it.second < 0 })
        assertFalse("Vertical scroll must not open drawer", drawerOpen)

        // Short tap on "操作" (FloatingOrb) opens drawer
        composeRule.onNodeWithContentDescription("FloatingOrb").performClick()
        composeRule.waitForIdle()
        assertTrue(drawerOpen)
    }

    @Test
    fun `regression - collapsed FloatingOrb edge handle clickable target must be at least 48dp wide`() {
        composeRule.setContent {
            AppTheme(
                themeMode = ThemeMode.DARK,
                useMonet = false,
                enableBlur = false,
                enableFloatingBottomBar = false,
                enableLiquidGlass = false,
            ) {
                Box(modifier = Modifier.fillMaxSize()) {
                    FloatingOrbAndControls(
                        sessionState = FfiSessionState.Connected(FfiTransportKind.TCP_RELAY),
                        stats = sampleStats(),
                        inputMode = InputMode.TRACKPAD,
                        touchSettings = TouchSettings(),
                        zoomScale = 1.0f,
                        transportMode = FfiTransportMode.TCP_RELAY,
                        isLandscape = true,
                        showConnectionHud = true,
                        onToggleShowConnectionHud = {},
                        showVirtualMouseWheel = true,
                        onToggleVirtualMouseWheel = {},
                        showLeftMouseButtons = true,
                        onToggleLeftMouseButtons = {},
                        sidebarVisible = false,
                        onToggleSidebarVisible = {},
                        keyboardBarVisible = false,
                        bannerText = null,
                        panelUiState = ControlPanelUiState(),
                        onPanelUiStateChange = {},
                        keySender = object : KeyEventSender {
                            override fun sendKeyEvent(scancode: UShort, vk: UShort, pressed: Boolean, modifiers: UByte) = Unit
                            override fun sendUnicodeText(text: String) = Unit
                        },
                        onToggleInputMode = {},
                        onUpdateTouchSettings = {},
                        onToggleKeyboardBar = {},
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
        composeRule.waitForIdle()

        val min48Px = with(composeRule.density) { 48.dp.toPx() } - 1f
        val orbBounds = composeRule.onNodeWithContentDescription("FloatingOrb")
            .assertIsDisplayed()
            .fetchSemanticsNode()
            .boundsInRoot
        assertTrue(
            "Collapsed FloatingOrb clickable width must be >= 48dp (was ${orbBounds.width}px / ${orbBounds.width / composeRule.density.density}dp)",
            orbBounds.width >= min48Px,
        )
        assertTrue(
            "Collapsed FloatingOrb clickable height must be >= 48dp (was ${orbBounds.height}px)",
            orbBounds.height >= min48Px,
        )
    }

    // ==================== PROBE 3: Animations & Recomposition Probes ====================

    @Test
    fun `probe 3a - TouchFeedbackOverlay does not trigger parent recomposition or onPruneExpired before 460ms`() {
        var ripples by mutableStateOf(
            listOf(
                TouchFeedbackEvent(
                    type = TouchFeedbackType.LEFT_CLICK,
                    screenX = 200f,
                    screenY = 300f,
                    timestampMs = System.currentTimeMillis(),
                )
            )
        )
        var parentRecompositions by mutableIntStateOf(0)
        var pruneCalls by mutableIntStateOf(0)

        composeRule.mainClock.autoAdvance = false
        composeRule.setContent {
            SideEffect { parentRecompositions++ }
            TouchFeedbackOverlay(
                feedbackEvents = ripples,
                onPruneExpired = { nowMs ->
                    pruneCalls++
                    ripples = ripples.filter { (nowMs - it.timestampMs) < 460L }
                },
            )
        }
        composeRule.mainClock.advanceTimeByFrame()
        val initialRecompositions = parentRecompositions

        // Advance 20 frames (~320ms) while ripple is active -> ZERO prune calls and ZERO parent recompositions!
        repeat(20) {
            composeRule.mainClock.advanceTimeBy(16L)
        }
        assertEquals("onPruneExpired must NOT fire before 460ms", 0, pruneCalls)
        assertEquals("Active ripple must NOT trigger parent recompositions", initialRecompositions, parentRecompositions)
    }

    @Test
    fun `probe 3b - RadialVirtualMouse animates edgeShift on open while snapping 1-to-1 during active center drag`() {
        var expanded by mutableStateOf(false)
        var cursorPos by mutableStateOf(1850f to 1050f) // near bottom-right corner
        val recordedShifts = mutableListOf<Offset>()

        composeRule.mainClock.autoAdvance = false
        composeRule.setContent {
            AppTheme(
                themeMode = ThemeMode.DARK,
                useMonet = false,
                enableBlur = false,
                enableFloatingBottomBar = false,
                enableLiquidGlass = false,
            ) {
                RadialVirtualMouseOverlay(
                    containerWidthPx = 2400f,
                    containerHeightPx = 1080f,
                    leftBarWidthPx = 140f,
                    rightSidebarWidthPx = 160f,
                    showLeftMouseButtons = true,
                    showLeftTelemetry = false,
                    touchSettings = TouchSettings(),
                    expanded = expanded,
                    cursorUnshiftedScreenPos = cursorPos,
                    onCanvasEdgeShiftChange = { shift ->
                        if (recordedShifts.lastOrNull() != shift) {
                            recordedShifts.add(shift)
                        }
                    },
                    onExpandedChange = { expanded = it },
                    onAnyButtonPressedChange = {},
                    onPointerDragActiveChange = {},
                    onLeftBarTriggersVisibleChange = {},
                    getCursorUnliftedScreenPos = { cursorPos },
                    onMoveCursorByScreenDeltaApplied = { dx, dy ->
                        cursorPos = (cursorPos.first + dx) to (cursorPos.second + dy)
                        dx to dy
                    },
                    onSendMouseButton = { _, _ -> },
                    onSendMouseWheel = { _, _ -> },
                )
            }
        }
        composeRule.mainClock.advanceTimeByFrame()
        recordedShifts.clear()

        // Open wheel near bottom-right corner -> edgeShift must animate smoothly across multiple intermediate frames
        expanded = true
        composeRule.waitForIdle()
        repeat(20) {
            composeRule.mainClock.advanceTimeBy(16L)
        }
        assertTrue(
            "Open edgeShift transition must produce intermediate animated steps (${recordedShifts.size}: $recordedShifts)",
            recordedShifts.size >= 3,
        )
        val finalShift = recordedShifts.last()
        assertTrue("Edge shift near bottom-right must move up & left ($finalShift)", finalShift.x < -100f && finalShift.y < -300f)

        // Now verify active center `✛` drag updates cursor + edgeShift synchronously (zero spring lag)
        composeRule.mainClock.autoAdvance = true
        composeRule.waitForIdle()
        recordedShifts.clear()
        val wheelNode = composeRule.onNodeWithContentDescription("RadialVirtualMouseWheel")
        wheelNode.performTouchInput {
            down(center)
            moveBy(Offset(-150f, -150f))
            up()
        }
        composeRule.waitForIdle()
        assertTrue("Center drag back toward center must shift cursor and reduce edgeShift", cursorPos.first < 1850f && cursorPos.second < 1050f)
        assertTrue("Center drag must update edgeShift immediately", recordedShifts.isNotEmpty())
    }

    @Test
    fun `probe 3c - FloatingBottomBar pill stays clamped inside bar bounds under edge drags and overshoots`() {
        var selected by mutableIntStateOf(0)
        var barLeft = 0f
        var barRight = 0f

        composeRule.setContent {
            AppTheme(
                themeMode = ThemeMode.DARK,
                useMonet = false,
                enableBlur = false,
                enableFloatingBottomBar = true,
                enableLiquidGlass = false,
            ) {
                Box(modifier = Modifier.fillMaxSize(), contentAlignment = Alignment.BottomCenter) {
                    FloatingBottomBar(
                        selectedIndex = selected,
                        onSelected = { selected = it },
                        backdrop = null,
                        tabsCount = 3,
                        isGlassEnabled = false,
                        modifier = Modifier
                            .testTag("ProbeBottomBar")
                            .onGloballyPositioned { coords ->
                                val b = coords.boundsInRoot()
                                barLeft = b.left
                                barRight = b.right
                            },
                    ) { activateTab ->
                        listOf("电脑", "记录", "设置").forEachIndexed { idx, label ->
                            FloatingBottomBarItem(
                                selected = selected == idx,
                                onClick = { activateTab(idx) },
                            ) {
                                Text(label)
                            }
                        }
                    }
                }
            }
        }
        composeRule.waitForIdle()

        // Drag far past left edge from tab 0
        composeRule.onNodeWithTag("ProbeBottomBar").performTouchInput {
            swipeLeft(startX = centerX, endX = left - 300f)
        }
        composeRule.waitForIdle()
        assertEquals(0, selected)
        assertTrue("Bar width valid", barRight > barLeft)

        // Select tab 2 and drag far past right edge
        composeRule.onNodeWithText("设置").performClick()
        composeRule.waitForIdle()
        assertEquals(2, selected)
        composeRule.onNodeWithTag("ProbeBottomBar").performTouchInput {
            swipeRight(startX = centerX, endX = right + 300f)
        }
        composeRule.waitForIdle()
        assertEquals(2, selected)
    }

    // ==================== PROBE 4: Control Experience & RTT Probes ====================

    @Test
    fun `probe 4a - RadialVirtualMouse collapsedPos anchors RIGHT edge when containerWidthPx transitions 0f to 2400f`() {
        var containerW by mutableFloatStateOf(0f)
        var containerH by mutableFloatStateOf(0f)

        composeRule.setContent {
            AppTheme(
                themeMode = ThemeMode.DARK,
                useMonet = false,
                enableBlur = false,
                enableFloatingBottomBar = false,
                enableLiquidGlass = false,
            ) {
                RadialVirtualMouseOverlay(
                    containerWidthPx = containerW,
                    containerHeightPx = containerH,
                    leftBarWidthPx = 140f,
                    rightSidebarWidthPx = 160f,
                    showLeftMouseButtons = true,
                    showLeftTelemetry = false,
                    touchSettings = TouchSettings(),
                    expanded = false,
                    cursorUnshiftedScreenPos = 1200f to 540f,
                    onCanvasEdgeShiftChange = {},
                    onExpandedChange = {},
                    onAnyButtonPressedChange = {},
                    onPointerDragActiveChange = {},
                    onLeftBarTriggersVisibleChange = {},
                    getCursorUnliftedScreenPos = { 1200f to 540f },
                    onMoveCursorByScreenDeltaApplied = { dx, dy -> dx to dy },
                    onSendMouseButton = { _, _ -> },
                    onSendMouseWheel = { _, _ -> },
                )
            }
        }
        composeRule.waitForIdle()
        assertTrue(composeRule.onAllNodesWithContentDescription("VirtualMouseToggle").fetchSemanticsNodes().isEmpty())

        // Transition 0f -> 2400f x 1080f -> MUST anchor on RIGHT edge (NOT left edge!)
        containerW = 2400f
        containerH = 1080f
        composeRule.waitForIdle()

        val toggleBounds = composeRule.onNodeWithContentDescription("VirtualMouseToggle").fetchSemanticsNode().boundsInRoot
        assertTrue("Collapsed orb MUST anchor on RIGHT edge (${toggleBounds.left} > 1800)", toggleBounds.left > 1800f)
        assertTrue("Collapsed orb MUST clear right sidebar (${toggleBounds.right} <= 2240)", toggleBounds.right <= 2245f)
    }

    @Test
    fun `probe 4b - TouchEngine rapid double-tap with 4px jitter, double-tap-hold drag, DIRECT_TOUCH pinch & 2-to-1 lift`() {
        val buttons = mutableListOf<Pair<FfiMouseButton, Boolean>>()
        val immediateClicks = mutableListOf<FfiMouseButton>()
        val absMoves = mutableListOf<Pair<UShort, UShort>>()
        val touchBatches = mutableListOf<List<FfiTouchPoint>>()

        val disp = object : TouchInputDispatcher {
            private var cur = 0.5f to 0.5f
            override fun sendMouseMoveRel(dx: Int, dy: Int) = Unit
            override fun sendMouseMoveAbs(x: UShort, y: UShort) { absMoves.add(x to y) }
            override fun sendMouseButton(button: FfiMouseButton, pressed: Boolean) { buttons.add(button to pressed) }
            override fun sendMouseClickImmediate(button: FfiMouseButton) {
                immediateClicks.add(button)
                super.sendMouseClickImmediate(button)
            }
            override fun sendMouseWheel(dx: Short, dy: Short) = Unit
            override fun sendTouchEvent(points: List<FfiTouchPoint>) { touchBatches.add(points) }
            override fun onLocalCursorDelta(dxNorm: Float, dyNorm: Float) {
                cur = (cur.first + dxNorm).coerceIn(0f, 1f) to (cur.second + dyNorm).coerceIn(0f, 1f)
            }
            override fun onLocalCursorAbs(normX: Float, normY: Float) { cur = normX to normY }
            override fun getLocalCursorNormalized(): Pair<Float, Float> = cur
            override fun onViewportTransformChanged(transform: ViewportTransform) = Unit
        }

        val engine = TouchEngine(
            dispatcher = disp,
            initialTransform = ViewportTransform(2400f, 1080f, 1920f, 1080f),
            touchSlopPx = 30f,
        )

        // 1) Rapid double-tap with 4px finger jitter within slop -> TWO crisp LEFT clicks, zero drag!
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 100L, listOf(PointerSample(0, 500f, 500f))))
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 130L, listOf(PointerSample(0, 502f, 501f))))
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 200L, listOf(PointerSample(0, 503f, 502f))))
        engine.onTouchFrame(TouchFrame(TouchActionType.MOVE, 0, 220L, listOf(PointerSample(0, 507f, 505f))))
        assertFalse(engine.isPointerDragActive())
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 240L, listOf(PointerSample(0, 507f, 505f))))
        assertEquals(
            listOf(
                FfiMouseButton.LEFT to true,
                FfiMouseButton.LEFT to false,
                FfiMouseButton.LEFT to true,
                FfiMouseButton.LEFT to false,
            ),
            buttons,
        )
        assertEquals(listOf(FfiMouseButton.LEFT), immediateClicks)

        // 2) Double-tap-hold + drag beyond slop -> tap1 click + LEFT DOWN -> move -> LEFT UP
        buttons.clear()
        absMoves.clear()
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 1000L, listOf(PointerSample(0, 500f, 500f))))
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 1030L, listOf(PointerSample(0, 500f, 500f))))
        buttons.clear() // clear tap 1 before tap 2 drag
        absMoves.clear()
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 1100L, listOf(PointerSample(0, 500f, 500f))))
        engine.onTouchFrame(TouchFrame(TouchActionType.MOVE, 0, 1120L, listOf(PointerSample(0, 540f, 520f))))
        assertTrue(engine.isPointerDragActive())
        assertEquals(listOf(FfiMouseButton.LEFT to true), buttons)
        assertTrue(absMoves.size >= 2)
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 1180L, listOf(PointerSample(0, 540f, 520f))))
        assertEquals(listOf(FfiMouseButton.LEFT to true, FfiMouseButton.LEFT to false), buttons)

        // 3) DIRECT_TOUCH 2-finger pinch + 2-to-1 lift cleanly
        buttons.clear()
        absMoves.clear()
        touchBatches.clear()
        engine.setInputMode(InputMode.DIRECT_TOUCH)
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 2000L, listOf(PointerSample(0, 900f, 540f))))
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_DOWN,
                1,
                2010L,
                listOf(PointerSample(0, 900f, 540f), PointerSample(1, 1300f, 540f)),
            )
        )
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.MOVE,
                0,
                2026L,
                listOf(PointerSample(0, 800f, 540f), PointerSample(1, 1400f, 540f)),
            )
        )
        assertEquals(1.0f, engine.viewportTransform.scale, 1e-4f)
        assertEquals(2, touchBatches.last().size)
        assertTrue(touchBatches.last().all { it.phase == FfiTouchPhase.MOVE })

        // 2-to-1 finger lift in DIRECT_TOUCH
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_UP,
                1,
                2040L,
                listOf(PointerSample(0, 800f, 540f), PointerSample(1, 1400f, 540f)),
            )
        )
        val liftBatch = touchBatches.last()
        assertEquals(FfiTouchPhase.MOVE, liftBatch.first { it.id == 0u }.phase)
        assertEquals(FfiTouchPhase.UP, liftBatch.first { it.id == 1u }.phase)
        engine.onTouchFrame(TouchFrame(TouchActionType.MOVE, 0, 2056L, listOf(PointerSample(0, 820f, 540f))))
        assertEquals(1, touchBatches.last().size)
        assertEquals(FfiTouchPhase.MOVE, touchBatches.last()[0].phase)
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 2070L, listOf(PointerSample(0, 820f, 540f))))
        assertEquals(FfiTouchPhase.UP, touchBatches.last()[0].phase)
        assertTrue("DIRECT_TOUCH must not emit mouse clicks", buttons.isEmpty())
    }

    @Test
    fun `probe 4c - CursorStateModel 250ms stale echo at ewma 220ms vs 0ms default and HUD RTT 172_4 vs 537`() {
        var nowMs = 10_000L
        val model = CursorStateModel(clockMs = { nowMs })
        assertEquals(120L, model.currentOverrideWindowMs())

        model.updateEwmaRttMs(220.0)
        assertEquals(300L, model.currentOverrideWindowMs())
        model.applyLocalAbsolute(0.8f, 0.3f)

        nowMs += 250L
        model.onCursorState(FfiCursorState(visible = true, x = 500u, y = 500u, cursorHash = 0uL))
        val snap = model.snapshot()
        assertEquals("250ms stale echo at ewmaRtt=220ms must NOT snap cursor back", 0.8f, snap.normX, 1e-4f)
        assertEquals(0.3f, snap.normY, 1e-4f)

        // Reset ewmaRttMs to 0.0 -> preserves 120L default
        model.updateEwmaRttMs(0.0)
        assertEquals(120L, model.currentOverrideWindowMs())

        // HUD RTT formatting under ewmaRttMs=172.4 vs lastRttMs=537 spike
        val stats = sampleStats(lastRttMs = 537uL, ewmaRttMs = 172.4)
        assertEquals(172L, resolveDisplayRttMs(stats))
    }
}
