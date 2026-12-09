package com.remotedesktop.client.ui

import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.SemanticsProperties
import androidx.compose.ui.test.SemanticsMatcher
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onAllNodesWithContentDescription
import androidx.compose.ui.test.onAllNodesWithText
import androidx.compose.ui.test.onFirst
import androidx.compose.ui.test.onNodeWithContentDescription
import androidx.compose.ui.test.onNodeWithTag
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performScrollTo
import androidx.compose.ui.test.performTouchInput
import androidx.compose.ui.test.swipeLeft
import androidx.compose.ui.test.swipeRight
import androidx.compose.ui.test.swipeUp
import androidx.compose.ui.unit.dp
import com.remotedesktop.client.input.InputMode
import com.remotedesktop.client.input.TouchSettings
import com.remotedesktop.client.ui.theme.AppTheme
import com.remotedesktop.client.ui.theme.ThemeMode
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import uniffi.core_client_ffi.FfiMouseButton
import uniffi.core_client_ffi.FfiSessionState
import uniffi.core_client_ffi.FfiSessionStats
import uniffi.core_client_ffi.FfiTransportKind
import uniffi.core_client_ffi.FfiTransportMode

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], qualifiers = "w411dp-h891dp-xxhdpi")
class MainShellAndControlsRobolectricTest {

    @get:Rule
    val composeRule = createComposeRule()

    private val dummyKeySender = object : KeyEventSender {
        val sentKeys = mutableListOf<Pair<UShort, Boolean>>()
        override fun sendKeyEvent(scancode: UShort, vk: UShort, pressed: Boolean, modifiers: UByte) {
            sentKeys.add(vk to pressed)
        }

        override fun sendUnicodeText(text: String) = Unit
    }

    private fun sampleStats(
        lastRttMs: ULong = 520uL,
        ewmaRttMs: Double = 168.4,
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

    @Test
    fun `settings tab vertical swipe over LiquidToggle and LiquidSteppedSlider scrolls smoothly without mutating values`() {
        var uiSettings by mutableStateOf(AppUiSettings())
        var transportMode by mutableStateOf(FfiTransportMode.AUTO)

        composeRule.setContent {
            AppTheme(
                themeMode = ThemeMode.DARK,
                useMonet = false,
                enableBlur = false,
                enableFloatingBottomBar = true,
                enableLiquidGlass = false,
            ) {
                MainShell(
                    deviceId = "DEV-TEST-01",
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

        // Navigate to 设置 tab via FloatingBottomBar
        composeRule.onNodeWithText("设置").performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithText("界面与液态玻璃").assertIsDisplayed()

        val initialLiquidGlass = uiSettings.enableLiquidGlass
        val initialSensitivity = uiSettings.cursorSensitivity

        // 1) Vertical swipe starting directly over a LiquidToggle (Role.Switch) must scroll LazyColumn without toggling
        val anchorBefore = composeRule.onNodeWithText("界面与液态玻璃")
            .fetchSemanticsNode().boundsInRoot.top
        composeRule.onAllNodes(
            SemanticsMatcher.expectValue(SemanticsProperties.Role, Role.Switch),
            useUnmergedTree = true,
        )
            .onFirst()
            .performTouchInput {
                swipeUp(startY = centerY, endY = centerY - 360f)
            }
        composeRule.waitForIdle()
        val anchorAfter = composeRule.onNodeWithText("界面与液态玻璃")
            .fetchSemanticsNode().boundsInRoot.top
        assertTrue(
            "Vertical swipe over LiquidToggle must strictly scroll LazyColumn upward ($anchorAfter < $anchorBefore)",
            anchorAfter < anchorBefore,
        )
        assertEquals(
            "Vertical scroll over LiquidToggle must NOT toggle setting",
            initialLiquidGlass,
            uiSettings.enableLiquidGlass,
        )

        // 2) Scroll to pointer sensitivity LiquidSteppedSlider and verify vertical swipe directly over its track scrolls strictly upward without mutating sensitivity
        composeRule.onNodeWithText("触控板指针灵敏度").performScrollTo().assertIsDisplayed()
        val sliderTrack = composeRule.onNodeWithTag("SensitivitySliderTrack")
        sliderTrack.performScrollTo().assertIsDisplayed()
        val sliderTopBefore = sliderTrack.fetchSemanticsNode().boundsInRoot.top
        sliderTrack.performTouchInput {
            swipeUp(startY = centerY, endY = centerY - 360f)
        }
        composeRule.waitForIdle()
        val sliderTopAfter = composeRule.onNodeWithTag("SensitivitySliderTrack")
            .fetchSemanticsNode().boundsInRoot.top
        assertTrue(
            "Vertical swipe over LiquidSteppedSlider must strictly scroll LazyColumn upward ($sliderTopAfter < $sliderTopBefore)",
            sliderTopAfter < sliderTopBefore,
        )
        assertEquals(
            "Vertical scroll over LiquidSteppedSlider must NOT mutate sensitivity",
            initialSensitivity,
            uiSettings.cursorSensitivity,
            1e-4f,
        )

        // 3) Horizontal drag on LiquidSteppedSlider track locks horizontal axis and updates sensitivity
        val trackForHorizontal = composeRule.onNodeWithTag("SensitivitySliderTrack")
        trackForHorizontal.performScrollTo().assertIsDisplayed()
        trackForHorizontal.performTouchInput {
            swipeRight(startX = centerX, endX = right - 12f)
        }
        composeRule.waitForIdle()
        assertTrue(
            "Horizontal drag on LiquidSteppedSlider must increase sensitivity (${uiSettings.cursorSensitivity} > $initialSensitivity)",
            uiSettings.cursorSensitivity > initialSensitivity,
        )

        // 4) Tapping a discrete detent updates sensitivity cleanly back to 0.6x
        composeRule.onAllNodesWithText("0.6x").onFirst().performScrollTo().performClick()
        composeRule.waitForIdle()
        assertEquals(0.6f, uiSettings.cursorSensitivity, 1e-4f)
    }

    @Test
    fun `floating controls drawer opens, formats EWMA RTT, resets per-page scroll, scrolls transport chips, and provides 48dp top-bottom controls`() {
        var inputMode by mutableStateOf(InputMode.TRACKPAD)
        var touchSettings by mutableStateOf(TouchSettings())
        var zoomScale by mutableFloatStateOf(1.0f)
        var transportMode by mutableStateOf(FfiTransportMode.TCP_RELAY)
        var showHud by mutableStateOf(true)
        var showWheel by mutableStateOf(true)
        var showLeftBtns by mutableStateOf(true)
        var sidebarVisible by mutableStateOf(true)
        var keyboardVisible by mutableStateOf(false)
        var keyboardDockedTop by mutableStateOf(false)
        var verticalBias by mutableFloatStateOf(0.5f)
        var panelState by mutableStateOf(ControlPanelUiState())
        val wheelEvents = mutableListOf<Pair<Short, Short>>()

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
                        .height(420.dp),
                ) {
                    FloatingOrbAndControls(
                        sessionState = FfiSessionState.Connected(FfiTransportKind.TCP_RELAY),
                        stats = sampleStats(lastRttMs = 520uL, ewmaRttMs = 168.4),
                        inputMode = inputMode,
                        touchSettings = touchSettings,
                        zoomScale = zoomScale,
                        transportMode = transportMode,
                        isLandscape = true,
                        showConnectionHud = showHud,
                        onToggleShowConnectionHud = { showHud = it },
                        showVirtualMouseWheel = showWheel,
                        onToggleVirtualMouseWheel = { showWheel = it },
                        showLeftMouseButtons = showLeftBtns,
                        onToggleLeftMouseButtons = { showLeftBtns = it },
                        sidebarVisible = sidebarVisible,
                        onToggleSidebarVisible = { sidebarVisible = !sidebarVisible },
                        keyboardBarVisible = keyboardVisible,
                        bannerText = null,
                        panelUiState = panelState,
                        onPanelUiStateChange = { panelState = it },
                        keySender = dummyKeySender,
                        onToggleInputMode = { inputMode = it },
                        onUpdateTouchSettings = { touchSettings = it },
                        onToggleKeyboardBar = { keyboardVisible = !keyboardVisible },
                        onToggleOrientation = {},
                        onResetZoom = { zoomScale = 1.0f },
                        onSendQualityConfig = {},
                        onSendDisplayConfig = {},
                        onSetTransportMode = { transportMode = it },
                        onPushClipboard = {},
                        onRequestIdr = {},
                        onDisconnect = {},
                        onSendMouseWheel = { dx, dy -> wheelEvents.add(dx to dy) },
                        keyboardDockedTop = keyboardDockedTop,
                        onToggleKeyboardDock = { keyboardDockedTop = !keyboardDockedTop },
                        sidebarVerticalBias = verticalBias,
                        onAdjustVerticalBias = { verticalBias = it },
                        onSetZoomScale = { zoomScale = it },
                    )
                }
            }
        }

        // Right sidebar shows smoothed EWMA RTT (168ms), NOT spiky 520ms
        composeRule.onNodeWithText("168ms").assertIsDisplayed()
        composeRule.onNodeWithContentDescription("FloatingOrb").assertIsDisplayed().performClick()
        composeRule.waitForIdle()

        // Drawer HOME shows smoothed EWMA RTT
        composeRule.onNodeWithText("极速 TCP · 168ms · 60fps").assertIsDisplayed()

        // Quick zoom toggle works cleanly (horizontalScroll strip)
        composeRule.onNodeWithText("放大1.5x").performScrollTo().performClick()
        composeRule.waitForIdle()
        assertEquals(1.5f, zoomScale, 1e-3f)

        // Post-open top/bottom adjustment buttons have >= 48dp touch targets and update state
        val upAdjustNode = composeRule.onNodeWithContentDescription("向上调整位置")
        upAdjustNode.performScrollTo().assertIsDisplayed()
        val upBounds = upAdjustNode.fetchSemanticsNode().boundsInRoot
        val min48Px = with(composeRule.density) { 48.dp.toPx() } - 1f
        assertTrue("▲ adjustment height >= 48dp", upBounds.height >= min48Px)
        upAdjustNode.performClick()
        composeRule.waitForIdle()
        assertEquals(0.25f, verticalBias, 1e-3f)

        val downWheelNode = composeRule.onNodeWithContentDescription("向下滚动一格")
        downWheelNode.performScrollTo().performClick()
        composeRule.waitForIdle()
        assertEquals(listOf(0.toShort() to (-120).toShort()), wheelEvents)

        // Switch mode to DIRECT_TOUCH & back
        composeRule.onNodeWithText("屏幕触控").performScrollTo().performClick()
        composeRule.waitForIdle()
        assertEquals(InputMode.DIRECT_TOUCH, inputMode)

        // Scroll HOME drawer back to top, then strictly scroll HOME down before switching to CONTROL_NET;
        // per-page ScrollState must reset to 0 so top-of-page "指针灵敏度" is immediately displayed WITHOUT scrolling!
        composeRule.onNodeWithText("极速 TCP · 168ms · 60fps").performScrollTo()
        composeRule.waitForIdle()
        val homeTouchBefore = composeRule.onNodeWithText("虚拟鼠标轮盘").fetchSemanticsNode().boundsInRoot.top
        assertTrue("Expected '虚拟鼠标轮盘' visible inside drawer before scroll ($homeTouchBefore > 0)", homeTouchBefore > 0f)
        composeRule.onNodeWithText("虚拟鼠标轮盘").performTouchInput {
            swipeUp(startY = centerY, endY = centerY - 400f)
        }
        composeRule.waitForIdle()
        val homeTouchAfter = composeRule.onNodeWithText("虚拟鼠标轮盘").fetchSemanticsNode().boundsInRoot.top
        assertTrue(
            "HOME drawer must strictly scroll down before switching page ($homeTouchAfter < $homeTouchBefore)",
            homeTouchAfter > 0f && homeTouchAfter < homeTouchBefore,
        )
        composeRule.onNodeWithText("操控与网络").performScrollTo().performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithText("指针灵敏度").assertIsDisplayed()
        composeRule.onNodeWithText("收起右侧操作栏").performScrollTo()
        composeRule.waitForIdle()
        composeRule.onNodeWithText("传输通道").assertIsDisplayed()
        composeRule.onNodeWithText("极速TCP").performTouchInput {
            swipeLeft()
        }
        composeRule.waitForIdle()
        composeRule.onNodeWithText("QUIC").performScrollTo().performClick()
        composeRule.waitForIdle()
        assertEquals(FfiTransportMode.FORCE_QUIC, transportMode)

        // Sub-page back + close drawer, then open FloatingKeyboardBar and verify post-open top/bottom dock toggle & arrows
        composeRule.onNodeWithContentDescription("返回").performScrollTo().performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithContentDescription("关闭抽屉").performScrollTo().performClick()
        composeRule.waitForIdle()

        composeRule.onNodeWithText("键盘").performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithText("↑").assertIsDisplayed()
        composeRule.onNodeWithText("↓").assertIsDisplayed()

        val dockTopBtn = composeRule.onNodeWithContentDescription("置顶键盘")
        dockTopBtn.assertIsDisplayed()
        val bottomY = dockTopBtn.fetchSemanticsNode().boundsInRoot.top
        dockTopBtn.performClick()
        composeRule.waitForIdle()
        assertTrue(keyboardDockedTop)
        val topY = composeRule.onNodeWithContentDescription("置底键盘").fetchSemanticsNode().boundsInRoot.top
        assertTrue("Docking keyboard to top must move bar upward ($topY < $bottomY)", topY < bottomY)
    }

    @Test
    fun `radial virtual mouse opens on right edge, shows persistent 48dp top-bottom left-bar triggers, and closes cleanly`() {
        var expanded by mutableStateOf(false)
        var boxW by mutableFloatStateOf(0f)
        var boxH by mutableFloatStateOf(0f)
        val buttons = mutableListOf<Pair<FfiMouseButton, Boolean>>()
        val wheels = mutableListOf<Pair<Short, Short>>()
        var clickCount by mutableIntStateOf(0)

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
                        .onSizeChanged {
                            boxW = it.width.toFloat()
                            boxH = it.height.toFloat()
                        },
                ) {
                    RadialVirtualMouseOverlay(
                        containerWidthPx = boxW,
                        containerHeightPx = boxH,
                        leftBarWidthPx = 140f,
                        rightSidebarWidthPx = 160f,
                        showLeftMouseButtons = true,
                        showLeftTelemetry = false,
                        touchSettings = TouchSettings(),
                        expanded = expanded,
                        cursorUnshiftedScreenPos = (boxW * 0.5f) to (boxH * 0.5f),
                        onCanvasEdgeShiftChange = {},
                        onExpandedChange = {
                            expanded = it
                            clickCount++
                        },
                        onAnyButtonPressedChange = {},
                        onPointerDragActiveChange = {},
                        onLeftBarTriggersVisibleChange = {},
                        getCursorUnliftedScreenPos = { (boxW * 0.5f) to (boxH * 0.5f) },
                        onMoveCursorByScreenDeltaApplied = { dx, dy -> dx to dy },
                        onSendMouseButton = { b, p -> buttons.add(b to p) },
                        onSendMouseWheel = { dx, dy -> wheels.add(dx to dy) },
                    )
                }
            }
        }
        composeRule.waitForIdle()

        // Collapsed orb starts on RIGHT side of viewport
        val toggleNode = composeRule.onNodeWithContentDescription("VirtualMouseToggle")
        toggleNode.assertIsDisplayed()
        val toggleBounds = toggleNode.fetchSemanticsNode().boundsInRoot
        assertTrue("Collapsed orb must initialize on RIGHT half (${toggleBounds.left} vs $boxW)", toggleBounds.left > boxW * 0.5f)

        // Open radial virtual mouse -> left-bar top (`右键`) & bottom (`左键`) triggers appear IMMEDIATELY without `✛` drag
        toggleNode.performClick()
        composeRule.waitForIdle()
        assertTrue(expanded)

        composeRule.onNodeWithContentDescription("RadialVirtualMouseWheel").assertIsDisplayed()
        val rightTrigger = composeRule.onNodeWithContentDescription("VirtualMouseLeftBarRightClick")
        val leftTrigger = composeRule.onNodeWithContentDescription("VirtualMouseLeftBarLeftClick")
        rightTrigger.assertIsDisplayed()
        leftTrigger.assertIsDisplayed()

        val min48Px = with(composeRule.density) { 48.dp.toPx() } - 1f
        val rBounds = rightTrigger.fetchSemanticsNode().boundsInRoot
        val lBounds = leftTrigger.fetchSemanticsNode().boundsInRoot
        assertTrue("Top trigger width >= 48dp", rBounds.width >= min48Px)
        assertTrue("Top trigger height >= 48dp", rBounds.height >= min48Px)
        assertTrue("Bottom trigger height >= 48dp", lBounds.height >= min48Px)
        assertTrue("Right button sits above Left button", rBounds.top < lBounds.top)

        // Tapping `左键` dispatches LEFT DOWN/UP
        leftTrigger.performClick()
        composeRule.waitForIdle()
        assertEquals(listOf(FfiMouseButton.LEFT to true, FfiMouseButton.LEFT to false), buttons)

        // Close button `×` has >= 48dp touch target and collapses cleanly
        val closeBtn = composeRule.onNodeWithContentDescription("收起虚拟鼠标")
        closeBtn.assertIsDisplayed()
        assertFalse(composeRule.onAllNodesWithContentDescription("VirtualMouseToggle").fetchSemanticsNodes().isNotEmpty())
        closeBtn.performClick()
        composeRule.waitForIdle()
        assertFalse(expanded)
    }
}
