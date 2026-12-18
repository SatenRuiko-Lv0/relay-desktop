package com.remotedesktop.client.ui

import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onNodeWithContentDescription
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performScrollTo
import androidx.compose.ui.unit.dp
import androidx.test.ext.junit.runners.AndroidJUnit4
import com.remotedesktop.client.input.InputMode
import com.remotedesktop.client.input.TouchSettings
import com.remotedesktop.client.ui.theme.AppTheme
import com.remotedesktop.client.ui.theme.ThemeMode
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import uniffi.core_client_ffi.FfiDirectPathKind
import uniffi.core_client_ffi.FfiMouseButton
import uniffi.core_client_ffi.FfiSessionState
import uniffi.core_client_ffi.FfiSessionStats
import uniffi.core_client_ffi.FfiTransportKind
import uniffi.core_client_ffi.FfiTransportMode

@RunWith(AndroidJUnit4::class)
class RemoteControlsComposeTest {

    @get:Rule
    val composeRule = createComposeRule()

    private val dummyKeySender = object : KeyEventSender {
        override fun sendKeyEvent(scancode: UShort, vk: UShort, pressed: Boolean, modifiers: UByte) = Unit
        override fun sendUnicodeText(text: String) = Unit
    }

    @Test
    fun drawerNavigationTransportChipsAndPostOpenTopBottomControlsWork() {
        var inputMode by mutableStateOf(InputMode.DIRECT_TOUCH)
        var touchSettings by mutableStateOf(TouchSettings())
        var zoomScale by mutableFloatStateOf(1.0f)
        var zoomEnabled by mutableStateOf(false)
        var transportMode by mutableStateOf(FfiTransportMode.AUTO)
        var p2pEnabled by mutableStateOf(true)
        var showHud by mutableStateOf(true)
        var showWheel by mutableStateOf(true)
        var showLeftBtns by mutableStateOf(true)
        var sidebarVisible by mutableStateOf(true)
        var keyboardVisible by mutableStateOf(false)
        var keyboardDockedTop by mutableStateOf(false)
        var verticalBias by mutableFloatStateOf(0.5f)
        var virtualMouseExpanded by mutableStateOf(false)
        var boxW by mutableFloatStateOf(0f)
        var boxH by mutableFloatStateOf(0f)
        var panelState by mutableStateOf(ControlPanelUiState())
        val buttons = mutableListOf<Pair<FfiMouseButton, Boolean>>()

        val stats = FfiSessionStats(
            ewmaRttMs = 162.0,
            lastRttMs = 498uL,
            minRttMs = 150uL,
            activeTransport = FfiTransportKind.TCP_RELAY,
            directPath = FfiDirectPathKind.NONE,
            directControlActive = false,
            rxBitrateKbps = 9500u,
            rxFps = 60.0,
            rxVideoFrames = 1800uL,
            rxBytes = 1_048_576uL,
            txBytes = 262_144uL,
            reconnectCount = 0u,
        )

        composeRule.setContent {
            AppTheme(
                themeMode = ThemeMode.DARK,
                useMonet = false,
                enableFloatingBottomBar = false,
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
                        leftBarWidthPx = 120f,
                        rightSidebarWidthPx = 150f,
                        showLeftMouseButtons = showLeftBtns,
                        showLeftTelemetry = false,
                        touchSettings = touchSettings,
                        expanded = virtualMouseExpanded,
                        cursorUnshiftedScreenPos = (boxW * 0.5f) to (boxH * 0.5f),
                        onCanvasEdgeShiftChange = {},
                        onExpandedChange = { virtualMouseExpanded = it },
                        onAnyButtonPressedChange = {},
                        onPointerDragActiveChange = {},
                        onLeftBarTriggersVisibleChange = {},
                        getCursorUnliftedScreenPos = { (boxW * 0.5f) to (boxH * 0.5f) },
                        onMoveCursorByScreenDeltaApplied = { dx, dy -> dx to dy },
                        onSendMouseButton = { b, p -> buttons.add(b to p) },
                        onSendMouseWheel = { _, _ -> },
                    )

                    FloatingOrbAndControls(
                        sessionState = FfiSessionState.Connected(FfiTransportKind.TCP_RELAY),
                        stats = stats,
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
                        p2pEnabled = p2pEnabled,
                        onSelectNetworkMode = { p2pEnabled = it },
                        onPushClipboard = {},
                        onRequestIdr = {},
                        onDisconnect = {},
                        keyboardDockedTop = keyboardDockedTop,
                        onToggleKeyboardDock = { keyboardDockedTop = !keyboardDockedTop },
                        sidebarVerticalBias = verticalBias,
                        onAdjustVerticalBias = { verticalBias = it },
                        onSetZoomScale = { zoomScale = it },
                        zoomEnabled = zoomEnabled,
                        onToggleZoomEnabled = { zoomEnabled = it },
                    )
                }
            }
        }

        // Open FloatingOrb drawer -> verify pinch-zoom card -> navigate pages -> switch network mode
        composeRule.onNodeWithContentDescription("FloatingOrb").performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithText("极速中继 · 162ms · 60fps").assertIsDisplayed()
        composeRule.onNodeWithText("双指画面放大").performScrollTo().assertIsDisplayed()

        composeRule.onNodeWithText("操控、解锁与网络").performScrollTo().performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithText("传统触控板指针模式").performScrollTo().assertIsDisplayed()
        composeRule.onNodeWithText("当前链路：极速中继").performScrollTo().assertIsDisplayed()
        composeRule.onNodeWithText("智能直连 (推荐)").performScrollTo().assertIsDisplayed()
        composeRule.onNodeWithText("仅走中继").performScrollTo().performClick()
        composeRule.waitForIdle()
        assertTrue(!p2pEnabled)

        composeRule.onNodeWithContentDescription("返回").performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithContentDescription("关闭抽屉").performClick()
        composeRule.waitForIdle()

        // Tap 键盘 activates direct native IME state cleanly
        composeRule.onNodeWithText("键盘").performClick()
        composeRule.waitForIdle()
        assertTrue(keyboardVisible)

        // Open RadialVirtualMouse -> opens compact Liquid Glass wheel cleanly and collapses via ×
        composeRule.onNodeWithContentDescription("VirtualMouseToggle").performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithContentDescription("RadialVirtualMouseWheel").assertIsDisplayed()
        composeRule.onNodeWithContentDescription("收起虚拟鼠标").performClick()
        composeRule.waitForIdle()
        assertTrue(!virtualMouseExpanded)
    }
}
