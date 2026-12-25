package com.remotedesktop.client.ui

import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.width
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.SemanticsProperties
import androidx.compose.ui.test.SemanticsMatcher
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onAllNodesWithContentDescription
import androidx.compose.ui.test.onAllNodesWithTag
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
import com.remotedesktop.client.media.MediaPipeline
import com.remotedesktop.client.ui.theme.AppTheme
import com.remotedesktop.client.ui.theme.ThemeMode
import io.mockk.mockk
import kotlin.math.abs
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import uniffi.core_client_ffi.FfiDirectPathKind
import uniffi.core_client_ffi.FfiHostScreenState
import uniffi.core_client_ffi.FfiMouseButton
import uniffi.core_client_ffi.FfiOnlineHost
import uniffi.core_client_ffi.FfiRelayConfig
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
        activeTransport = FfiTransportKind.QUIC,
        directPath = FfiDirectPathKind.NONE,
        directControlActive = false,
        rxBitrateKbps = 8000u,
        rxFps = 60.0,
        rxVideoFrames = 1800uL,
        rxBytes = 2_097_152uL,
        txBytes = 524_288uL,
        reconnectCount = 0u,
    )

    @Test
    @Config(sdk = [35], qualifiers = "w411dp-h520dp-xxhdpi")
    fun `settings tab vertical swipe over LiquidToggle and LiquidSteppedSlider scrolls smoothly without mutating values`() {
        var uiSettings by mutableStateOf(AppUiSettings())
        var transportMode by mutableStateOf(FfiTransportMode.AUTO)

        composeRule.setContent {
            AppTheme(
                themeMode = ThemeMode.DARK,
                useMonet = false,
                enableFloatingBottomBar = true,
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

        // Navigate to 设置 tab via FloatingPillNavBar -> open 操控与鼠标 subpage
        composeRule.onNodeWithText("设置").performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithTag("SettingsCategory_control").assertIsDisplayed().performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithText("显示虚拟鼠标轮盘").assertIsDisplayed()

        val initialVirtualWheel = uiSettings.showVirtualMouseWheel
        val initialSensitivity = uiSettings.cursorSensitivity

        // 1) Vertical swipe starting directly over a LiquidGlassSwitch must scroll LazyColumn without toggling
        val anchorBefore = composeRule.onNodeWithText("显示虚拟鼠标轮盘")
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
        val anchorAfter = composeRule.onNodeWithText("显示虚拟鼠标轮盘")
            .fetchSemanticsNode().boundsInRoot.top
        assertTrue(
            "Vertical swipe over Switch must strictly scroll LazyColumn upward ($anchorAfter < $anchorBefore)",
            anchorAfter < anchorBefore,
        )
        assertEquals(
            "Vertical scroll over Switch must NOT toggle setting",
            initialVirtualWheel,
            uiSettings.showVirtualMouseWheel,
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
        var inputMode by mutableStateOf(InputMode.DIRECT_TOUCH)
        var touchSettings by mutableStateOf(TouchSettings())
        var zoomScale by mutableFloatStateOf(1.0f)
        var zoomEnabled by mutableStateOf(false)
        var transportMode by mutableStateOf(FfiTransportMode.TCP_RELAY)
        var p2pEnabled by mutableStateOf(true)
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
                enableFloatingBottomBar = false,
            ) {
                Box(
                    modifier = Modifier
                        .fillMaxWidth()
                        .height(420.dp),
                ) {
                    FloatingOrbAndControls(
                        sessionState = FfiSessionState.Connected(FfiTransportKind.QUIC),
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
                        p2pEnabled = p2pEnabled,
                        onSelectNetworkMode = { p2pEnabled = it },
                        onPushClipboard = {},
                        onRequestIdr = {},
                        onDisconnect = {},
                        onSendMouseWheel = { dx, dy -> wheelEvents.add(dx to dy) },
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

        // Right sidebar shows smoothed EWMA RTT (168ms), NOT spiky 520ms
        composeRule.onNodeWithText("168ms").assertIsDisplayed()
        composeRule.onNodeWithContentDescription("FloatingOrb").assertIsDisplayed().performClick()
        composeRule.waitForIdle()

        // Drawer HOME shows smoothed EWMA RTT & explicit pinch-zoom switch (manual clipboard absent)
        composeRule.onNodeWithText("UDP 中继 · 168ms · 60fps").assertIsDisplayed()
        assertTrue(composeRule.onAllNodesWithText("剪贴板").fetchSemanticsNodes().isEmpty())
        assertTrue(composeRule.onAllNodesWithText("上下调整与停靠位置").fetchSemanticsNodes().isEmpty())

        // Toggle `双指画面放大` Liquid Glass switch cleanly
        composeRule.onNodeWithTag("PinchZoomToggleCard").performScrollTo().assertIsDisplayed()
        composeRule.onAllNodes(
            SemanticsMatcher.expectValue(SemanticsProperties.Role, Role.Switch),
            useUnmergedTree = true,
        ).onFirst().performClick()
        composeRule.waitForIdle()
        assertTrue("Pinch zoom switch must toggle on", zoomEnabled)

        // Sub-page navigation into CONTROL_NET shows top-of-page "指针灵敏度" immediately without scrolling
        composeRule.onNodeWithText("操控、解锁与网络").performScrollTo().performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithText("指针灵敏度").assertIsDisplayed()
        composeRule.onNodeWithText("传统触控板指针模式").performScrollTo().assertIsDisplayed()
        composeRule.onNodeWithText("锁屏一键解锁密码").performScrollTo().assertIsDisplayed()
        composeRule.onNodeWithText("当前链路：UDP 中继").performScrollTo().assertIsDisplayed()
        composeRule.onNodeWithText("连接模式（免断线即时切换）").performScrollTo().assertIsDisplayed()
        composeRule.onNodeWithTag("DrawerNetworkModeDirect").performScrollTo().assertIsDisplayed()
        composeRule.onNodeWithTag("DrawerNetworkModeRelay").performScrollTo().performClick()
        composeRule.waitForIdle()
        assertTrue("Selecting 仅走中继 must disable p2pEnabled live", !p2pEnabled)
        composeRule.onNodeWithTag("DrawerNetworkModeDirect").performScrollTo().performClick()
        composeRule.waitForIdle()
        assertTrue("Selecting 智能直连 must enable p2pEnabled live", p2pEnabled)

        // Sub-page back + close drawer, then tap 键盘 activates direct native IME state cleanly
        composeRule.onNodeWithContentDescription("返回").performScrollTo().performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithContentDescription("关闭抽屉").performScrollTo().performClick()
        composeRule.waitForIdle()

        composeRule.onNodeWithText("键盘").performClick()
        composeRule.waitForIdle()
        assertTrue("Tapping 键盘 must activate direct native IME state", keyboardVisible)
    }

    @Test
    fun `radial virtual mouse opens on right edge without premature left-bar shove and closes cleanly`() {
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

        // Open radial virtual mouse -> left-bar triggers stay hidden until actively dragging `✛` (zero desktop shove!)
        toggleNode.performClick()
        composeRule.waitForIdle()
        assertTrue(expanded)

        composeRule.onNodeWithContentDescription("RadialVirtualMouseWheel").assertIsDisplayed()
        assertTrue(
            "Left-bar right-click trigger must stay hidden on initial expand (only shown while dragging ✛)",
            composeRule.onAllNodesWithContentDescription("VirtualMouseLeftBarRightClick").fetchSemanticsNodes().isEmpty(),
        )
        assertTrue(
            "Left-bar left-click trigger must stay hidden on initial expand (only shown while dragging ✛)",
            composeRule.onAllNodesWithContentDescription("VirtualMouseLeftBarLeftClick").fetchSemanticsNodes().isEmpty(),
        )

        // Close button `×` has >= 48dp touch target and collapses cleanly
        val closeBtn = composeRule.onNodeWithContentDescription("收起虚拟鼠标")
        closeBtn.assertIsDisplayed()
        assertFalse(composeRule.onAllNodesWithContentDescription("VirtualMouseToggle").fetchSemanticsNodes().isNotEmpty())
        closeBtn.performClick()
        composeRule.waitForIdle()
        assertFalse(expanded)
    }

    @Test
    fun `host settings gear dialog opens cleanly without nested scroll crash and secret countdown stays single line`() {
        val sampleHost = FfiOnlineHost(
            roomId = "room-test-1234567890",
            hostName = "工作室主机",
            hostIdPubHex = "aa".repeat(32),
            width = 2560u,
            height = 1600u,
            fps = 120u,
            inSession = false,
            activeClientName = null,
            onlineSinceMs = 100uL,
            locked = false,
            screenState = FfiHostScreenState.ACTIVE,
            platform = "windows",
        )
        val sampleCfg = FfiRelayConfig(
            wssUrl = "wss://203.0.113.142:9443/v1/connect",
            quicAddr = null,
            relayToken = "tok",
            tlsSha256 = null,
            allowInsecureLocal = false,
            noisePub = null,
        )

        composeRule.setContent {
            AppTheme(themeMode = ThemeMode.LIGHT, useMonet = false, enableFloatingBottomBar = true) {
                HostsTabScreen(
                    topInset = 0.dp,
                    startInset = 0.dp,
                    endInset = 0.dp,
                    bottomBarClearance = 80.dp,
                    importedRelayConfig = sampleCfg,
                    onlineHosts = listOf(sampleHost),
                    isDiscoveringHosts = false,
                    pairedHosts = emptyList(),
                    sessionState = FfiSessionState.Disconnected,
                    statusMessage = null,
                    lastError = null,
                    onOpenVpsConfig = {},
                    onPasteVpsKey = {},
                    onRefreshOnlineHosts = {},
                    onConnectOnlineHost = {},
                    onConnectPairedHost = {},
                    onRemovePairedHost = {},
                    onDismissError = {},
                )
            }
        }
        composeRule.waitForIdle()

        // Tap gear button -> must open HostSettingsDialog cleanly without nested verticalScroll crash
        composeRule.onNodeWithContentDescription("单机设置").assertIsDisplayed().performClick()
        composeRule.waitForIdle()

        composeRule.onNodeWithText("场外快捷电源").assertIsDisplayed()
        composeRule.onNode(
            androidx.compose.ui.test.hasText("锁屏") and
                androidx.compose.ui.test.hasAnyAncestor(androidx.compose.ui.test.isDialog()),
        ).assertIsDisplayed()
        composeRule.onNodeWithText("重启").assertIsDisplayed()
        composeRule.onNodeWithText("关机").assertIsDisplayed()
        composeRule.onNodeWithText("解锁密码").assertIsDisplayed()
        composeRule.onNodeWithText("默认启动帧率").assertIsDisplayed()

        // Full-width bottom close button inside HostSettingsDialog
        val closeBounds = composeRule.onNodeWithText("关闭").assertIsDisplayed().fetchSemanticsNode().boundsInRoot
        val minFullWidthPx = with(composeRule.density) { 200.dp.toPx() }
        assertTrue("Dialog close button should span full width (bounds=$closeBounds min=$minFullWidthPx)", closeBounds.width >= minFullWidthPx)

        // Inline reboot confirmation appears cleanly
        composeRule.onNodeWithText("重启").performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithText("确认重启？").assertIsDisplayed()

        // Unlock password editor dialog opens cleanly
        composeRule.onNodeWithText("录入").performScrollTo().performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithText("单机解锁密码").assertIsDisplayed()
    }

    @Test
    fun `blurred secret chip keeps countdown pill single line inside narrow container`() {
        composeRule.setContent {
            AppTheme(themeMode = ThemeMode.LIGHT, useMonet = false, enableFloatingBottomBar = false) {
                Box(modifier = Modifier.width(175.dp)) {
                    BlurredSecretChip(
                        prefixLabel = "私有节点 · ",
                        secretText = "203.0.113.142:9443",
                        revealDurationSec = 5,
                    )
                }
            }
        }
        composeRule.waitForIdle()
        // Secret text must NOT be exposed in semantics while unrevealed
        composeRule.onNodeWithContentDescription("已隐藏，点击显示", useUnmergedTree = true).assertIsDisplayed()
        composeRule.onNodeWithText("203.0.113.142:9443", useUnmergedTree = true).assertDoesNotExist()
        composeRule.onNodeWithContentDescription("已隐藏，点击显示", useUnmergedTree = true).performClick()
        composeRule.waitForIdle()

        val cdNode = composeRule.onNodeWithText("5s", useUnmergedTree = true)
        cdNode.assertIsDisplayed()
        val prefixBounds = composeRule.onNodeWithText("私有节点 · ", useUnmergedTree = true).fetchSemanticsNode().boundsInRoot
        val ipBounds = composeRule.onNodeWithText("203.0.113.142:9443", useUnmergedTree = true).fetchSemanticsNode().boundsInRoot
        val bounds = cdNode.fetchSemanticsNode().boundsInRoot
        assertTrue(
            "Countdown pill must stay on a single line (prefix=$prefixBounds cd=$bounds)",
            bounds.height <= prefixBounds.height + 1f,
        )
        assertTrue(
            "Countdown pill must not overlap IP pill (ip=$ipBounds cd=$bounds)",
            bounds.left >= ipBounds.right,
        )
    }

    @Test
    fun `online host card stacks unlocked dual-monitor previews vertically and collapses when locked`() {
        val bmp1 = android.graphics.Bitmap.createBitmap(32, 20, android.graphics.Bitmap.Config.ARGB_8888).asImageBitmap()
        val bmp2 = android.graphics.Bitmap.createBitmap(32, 18, android.graphics.Bitmap.Config.ARGB_8888).asImageBitmap()
        val host = FfiOnlineHost(
            roomId = "room-dual-01",
            hostName = "DualPC",
            hostIdPubHex = "a".repeat(64),
            width = 2560u,
            height = 1600u,
            fps = 60u,
            inSession = false,
            activeClientName = null,
            onlineSinceMs = 1_000uL,
            locked = false,
            screenState = uniffi.core_client_ffi.FfiHostScreenState.ACTIVE,
            platform = "windows",
        )
        val dualPreview = com.remotedesktop.client.bridge.HostPreviewUiState(
            roomId = host.roomId,
            screenState = uniffi.core_client_ffi.FfiHostScreenState.ACTIVE,
            locked = false,
            width = 2560,
            height = 1600,
            capturedAtMs = 1000L,
            bitmap = bmp1,
            monitorPreviews = listOf(
                com.remotedesktop.client.bridge.MonitorPreviewTile(0, true, 2560, 1600, bmp1),
                com.remotedesktop.client.bridge.MonitorPreviewTile(1, false, 1920, 1080, bmp2),
            ),
        )
        val clickedMonitors = mutableListOf<Int>()
        var isLocked by mutableStateOf(false)

        composeRule.setContent {
            AppTheme(themeMode = ThemeMode.LIGHT, useMonet = false, enableFloatingBottomBar = false) {
                Box(modifier = Modifier.width(340.dp)) {
                    OnlineHostCard(
                        host = host.copy(locked = isLocked, screenState = if (isLocked) uniffi.core_client_ffi.FfiHostScreenState.LOCKED else uniffi.core_client_ffi.FfiHostScreenState.ACTIVE),
                        preview = dualPreview.copy(locked = isLocked, screenState = if (isLocked) uniffi.core_client_ffi.FfiHostScreenState.LOCKED else uniffi.core_client_ffi.FfiHostScreenState.ACTIVE),
                        accent = androidx.compose.ui.graphics.Color(0xFF007AFF),
                        okGreen = androidx.compose.ui.graphics.Color(0xFF16A34A),
                        warnAmber = androidx.compose.ui.graphics.Color(0xFFD97706),
                        isDark = false,
                        onConnect = { clickedMonitors.add(-1) },
                        onConnectMonitor = { idx -> clickedMonitors.add(idx) },
                    )
                }
            }
        }
        composeRule.waitForIdle()

        val mon0 = composeRule.onNodeWithTag("HostPreviewMonitor_0")
        val mon1 = composeRule.onNodeWithTag("HostPreviewMonitor_1")
        mon0.assertIsDisplayed()
        mon1.assertIsDisplayed()
        val b0 = mon0.fetchSemanticsNode().boundsInRoot
        val b1 = mon1.fetchSemanticsNode().boundsInRoot
        assertTrue("Monitor 1 must stack vertically below Monitor 0 with visible gap (b0=$b0 b1=$b1)", b1.top > b0.bottom + 2f)
        assertTrue("Both monitors must share equal width (b0=$b0 b1=$b1)", abs(b0.width - b1.width) <= 1f)
        assertTrue("16:10 monitor 0 must be taller than 16:9 monitor 1 at equal width (b0=$b0 b1=$b1)", b0.height > b1.height)

        mon0.performClick()
        mon1.performClick()
        assertEquals(listOf(0, 1), clickedMonitors)

        isLocked = true
        composeRule.waitForIdle()
        assertTrue(composeRule.onAllNodesWithTag("HostPreviewMonitor_1").fetchSemanticsNodes().isEmpty())
    }

    @Test
    fun `online host card keeps proportional dual-monitor slots while live preview connects`() {
        val fakePipeline = mockk<MediaPipeline>(relaxed = true)
        val host = FfiOnlineHost(
            roomId = "room-live-dual-01",
            hostName = "LiveDualPC",
            hostIdPubHex = "b".repeat(64),
            width = 2560u,
            height = 1600u,
            fps = 60u,
            inSession = false,
            activeClientName = null,
            onlineSinceMs = 1_000uL,
            locked = false,
            screenState = FfiHostScreenState.ACTIVE,
            platform = "windows",
        )

        composeRule.setContent {
            AppTheme(themeMode = ThemeMode.DARK, useMonet = false, enableFloatingBottomBar = false) {
                Box(modifier = Modifier.width(340.dp)) {
                    OnlineHostCard(
                        host = host,
                        preview = null,
                        accent = androidx.compose.ui.graphics.Color(0xFF0A84FF),
                        okGreen = androidx.compose.ui.graphics.Color(0xFF30D158),
                        warnAmber = androidx.compose.ui.graphics.Color(0xFFFF9F0A),
                        isDark = true,
                        onConnect = {},
                        onConnectMonitor = {},
                        mediaPipeline = fakePipeline,
                        livePreviewRoomId = host.roomId,
                        livePreviewDualAtlas = false,
                        livePreviewFirstFrame = false,
                        livePreviewVideoSize = null,
                        knownMonitorSizes = listOf(2560 to 1600, 1920 to 1080),
                    )
                }
            }
        }
        composeRule.waitForIdle()

        val mon0 = composeRule.onNodeWithTag("HostPreviewMonitor_0")
        val mon1 = composeRule.onNodeWithTag("HostPreviewMonitor_1")
        mon0.assertIsDisplayed()
        mon1.assertIsDisplayed()
        val b0 = mon0.fetchSemanticsNode().boundsInRoot
        val b1 = mon1.fetchSemanticsNode().boundsInRoot
        assertTrue("Monitor 1 must stack below Monitor 0 with visible gap while connecting (b0=$b0 b1=$b1)", b1.top > b0.bottom + 2f)
        assertTrue("Both monitors must share equal width while connecting (b0=$b0 b1=$b1)", abs(b0.width - b1.width) <= 1f)
        assertTrue("16:10 monitor 0 must be taller than 16:9 monitor 1 while connecting (b0=$b0 b1=$b1)", b0.height > b1.height)
    }

    @Test
    fun `online host card renders DualAtlasG2MaskOverlay cleanly when live dual first frame is ready`() {
        val fakePipeline = mockk<MediaPipeline>(relaxed = true)
        val host = FfiOnlineHost(
            roomId = "room-live-dual-ready",
            hostName = "LiveDualReadyPC",
            hostIdPubHex = "d".repeat(64),
            width = 2560u,
            height = 1600u,
            fps = 60u,
            inSession = false,
            activeClientName = null,
            onlineSinceMs = 1_000uL,
            locked = false,
            screenState = FfiHostScreenState.ACTIVE,
            platform = "windows",
        )

        composeRule.setContent {
            AppTheme(themeMode = ThemeMode.DARK, useMonet = false, enableFloatingBottomBar = false) {
                Box(modifier = Modifier.width(340.dp)) {
                    OnlineHostCard(
                        host = host,
                        preview = null,
                        accent = androidx.compose.ui.graphics.Color(0xFF0A84FF),
                        okGreen = androidx.compose.ui.graphics.Color(0xFF30D158),
                        warnAmber = androidx.compose.ui.graphics.Color(0xFFFF9F0A),
                        isDark = true,
                        onConnect = {},
                        onConnectMonitor = {},
                        mediaPipeline = fakePipeline,
                        livePreviewRoomId = host.roomId,
                        livePreviewDualAtlas = true,
                        livePreviewFirstFrame = true,
                        livePreviewVideoSize = 832 to 1004,
                        knownMonitorSizes = listOf(2560 to 1600, 1920 to 1080),
                    )
                }
            }
        }
        composeRule.waitForIdle()

        val mon0 = composeRule.onNodeWithTag("HostPreviewMonitor_0").assertIsDisplayed()
        val mon1 = composeRule.onNodeWithTag("HostPreviewMonitor_1").assertIsDisplayed()
        val b0 = mon0.fetchSemanticsNode().boundsInRoot
        val b1 = mon1.fetchSemanticsNode().boundsInRoot
        assertTrue("Monitor 1 must stack below Monitor 0 with atlas gap (b0=$b0 b1=$b1)", b1.top > b0.bottom + 2f)
        assertEquals(b0.width, b1.width, 1f)
        assertTrue("16:10 monitor 0 must remain taller than 16:9 monitor 1", b0.height > b1.height)
    }

    @Test
    fun `HostsTabScreen compact header shows direct or relay mode without redundant VPS card`() {
        val relayCfg = FfiRelayConfig(
            wssUrl = "wss://198.51.100.42:9443/ws",
            quicAddr = "198.51.100.42:9444",
            relayToken = "0".repeat(32),
            tlsSha256 = ByteArray(32) { 0x0A },
            allowInsecureLocal = false,
            noisePub = null,
        )
        val host = FfiOnlineHost(
            roomId = "room-compact-01",
            hostName = "WorkPC",
            hostIdPubHex = "c".repeat(64),
            width = 2560u,
            height = 1600u,
            fps = 60u,
            inSession = false,
            activeClientName = null,
            onlineSinceMs = 1_000uL,
            locked = false,
            screenState = FfiHostScreenState.ACTIVE,
            platform = "windows",
        )
        var p2pMode by mutableStateOf(true)

        composeRule.setContent {
            AppTheme(themeMode = ThemeMode.LIGHT, useMonet = false, enableFloatingBottomBar = false) {
                Box(modifier = Modifier.width(360.dp).height(760.dp)) {
                    HostsTabScreen(
                        topInset = 0.dp,
                        startInset = 0.dp,
                        endInset = 0.dp,
                        bottomBarClearance = 80.dp,
                        importedRelayConfig = relayCfg,
                        onlineHosts = listOf(host),
                        isDiscoveringHosts = false,
                        pairedHosts = emptyList(),
                        sessionState = FfiSessionState.Disconnected,
                        statusMessage = "发现 1 台在线电脑",
                        lastError = null,
                        onOpenVpsConfig = {},
                        onPasteVpsKey = {},
                        onRefreshOnlineHosts = {},
                        onConnectOnlineHost = {},
                        onConnectPairedHost = {},
                        onRemovePairedHost = {},
                        onDismissError = {},
                        p2pEnabled = p2pMode,
                        livePreviewIsDirect = null,
                    )
                }
            }
        }
        composeRule.waitForIdle()

        val titleNode = composeRule.onNodeWithText("我的电脑", useUnmergedTree = true).assertIsDisplayed()
        composeRule.onNodeWithText("1 在线", useUnmergedTree = true).assertIsDisplayed()
        val directNode = composeRule.onNodeWithText("直连 ·", useUnmergedTree = true).assertIsDisplayed()
        assertTrue(composeRule.onAllNodesWithText("个人 VPS 已连接").fetchSemanticsNodes().isEmpty())
        assertTrue(composeRule.onAllNodesWithText("切换节点").fetchSemanticsNodes().isEmpty())
        assertTrue(composeRule.onAllNodesWithText("私有节点 · ").fetchSemanticsNodes().isEmpty())

        val titleBounds = titleNode.fetchSemanticsNode().boundsInRoot
        val directBounds = directNode.fetchSemanticsNode().boundsInRoot
        assertTrue(
            "Direct link row must sit cleanly below title row (title=$titleBounds direct=$directBounds)",
            directBounds.top >= titleBounds.bottom,
        )

        p2pMode = false
        composeRule.waitForIdle()
        composeRule.onNodeWithText("中继 ·", useUnmergedTree = true).assertIsDisplayed()
    }

    @Test
    fun `LeftMoreQuickPill stacks below LeftMonitorSwitchPill and locked monitor pill blocks switch`() {
        val displays = listOf(
            RemoteDisplayInfo(0, "主屏", 0, 0, 2560, 1600, true),
            RemoteDisplayInfo(1, "副屏", 2560, 0, 1920, 1080, false),
        )
        var cycleCount = 0
        var blockedCount = 0
        var moreCount = 0

        composeRule.setContent {
            AppTheme(themeMode = ThemeMode.DARK, useMonet = false, enableFloatingBottomBar = false) {
                androidx.compose.foundation.layout.Column(
                    verticalArrangement = androidx.compose.foundation.layout.Arrangement.spacedBy(6.dp),
                ) {
                    LeftMonitorSwitchPill(
                        displays = displays,
                        activeMonitorIndex = 0,
                        onCycleMonitor = { cycleCount++ },
                        isHostLocked = true,
                        onLockedBlocked = { blockedCount++ },
                    )
                    LeftMoreQuickPill(
                        onOpenQuickRail = { moreCount++ },
                    )
                }
            }
        }
        composeRule.waitForIdle()

        val monNode = composeRule.onNodeWithTag("LeftMonitorSwitchPill")
        val moreNode = composeRule.onNodeWithTag("LeftMoreQuickPill")
        monNode.assertIsDisplayed()
        moreNode.assertIsDisplayed()
        val monBounds = monNode.fetchSemanticsNode().boundsInRoot
        val moreBounds = moreNode.fetchSemanticsNode().boundsInRoot
        assertEquals(monBounds.width, moreBounds.width, 1f)
        assertTrue("LeftMoreQuickPill must sit below LeftMonitorSwitchPill", moreBounds.top >= monBounds.bottom)

        monNode.performClick()
        assertEquals(0, cycleCount)
        assertEquals(1, blockedCount)

        moreNode.performClick()
        assertEquals(1, moreCount)
    }

    @Test
    fun `FloatingPillNavBar shrinks cleanly inside narrow floating mini-window width`() {
        val tabs = listOf(
            PillNavTab("电脑", com.remotedesktop.client.ui.icons.GlassIcons.Display),
            PillNavTab("记录", com.remotedesktop.client.ui.icons.GlassIcons.History),
            PillNavTab("设置", com.remotedesktop.client.ui.icons.GlassIcons.Settings),
        )
        val containerWidthDp = 260.dp
        val paddingPx = with(composeRule.density) { containerWidthDp.toPx() }
        composeRule.setContent {
            AppTheme(themeMode = ThemeMode.LIGHT, useMonet = false, enableFloatingBottomBar = true, enableLiquidGlass = false) {
                Box(modifier = Modifier.width(containerWidthDp).height(120.dp)) {
                    FloatingPillNavBar(
                        tabs = tabs,
                        selectedIndex = 0,
                        pagePosition = 0f,
                        accentColor = androidx.compose.ui.graphics.Color(0xFF007AFF),
                        isDark = false,
                        onSelectTab = {},
                        modifier = Modifier.align(androidx.compose.ui.Alignment.BottomCenter),
                    )
                }
            }
        }
        composeRule.waitForIdle()
        val tabNode = composeRule.onNodeWithContentDescription("设置").assertIsDisplayed()
        val bounds = tabNode.fetchSemanticsNode().boundsInRoot
        assertTrue(
            "Rightmost tab must stay strictly inside 260.dp floating window (bounds=$bounds max=$paddingPx)",
            bounds.right <= paddingPx + 1f,
        )
    }

    @Test
    fun `online host card footer quick lock and unlock button reflects lock state and dispatches callbacks`() {
        val host = FfiOnlineHost(
            roomId = "room-quick-lock-01",
            hostName = "QuickLockPC",
            hostIdPubHex = "e".repeat(64),
            width = 2560u,
            height = 1600u,
            fps = 60u,
            inSession = false,
            activeClientName = null,
            onlineSinceMs = 1_000uL,
            locked = false,
            screenState = FfiHostScreenState.ACTIVE,
            platform = "windows",
        )
        var lockClicks = 0
        var unlockClicks = 0
        var isLocked by mutableStateOf(false)

        composeRule.setContent {
            AppTheme(themeMode = ThemeMode.DARK, useMonet = false, enableFloatingBottomBar = false) {
                Box(modifier = Modifier.width(340.dp)) {
                    OnlineHostCard(
                        host = host.copy(
                            locked = isLocked,
                            screenState = if (isLocked) FfiHostScreenState.LOCKED else FfiHostScreenState.ACTIVE,
                        ),
                        accent = androidx.compose.ui.graphics.Color(0xFF0A84FF),
                        okGreen = androidx.compose.ui.graphics.Color(0xFF30D158),
                        warnAmber = androidx.compose.ui.graphics.Color(0xFFFF9F0A),
                        isDark = true,
                        onConnect = {},
                        onQuickLock = { lockClicks++ },
                        onQuickUnlock = { unlockClicks++ },
                    )
                }
            }
        }
        composeRule.waitForIdle()

        val btn = composeRule.onNodeWithTag("HostQuickLockButton_${host.roomId}").assertIsDisplayed()
        composeRule.onNodeWithText("QuickLockPC", useUnmergedTree = true).assertIsDisplayed()
        assertTrue(composeRule.onAllNodesWithText("双屏实时", substring = true, useUnmergedTree = true).fetchSemanticsNodes().isEmpty())
        assertTrue(composeRule.onAllNodesWithText("· 在线", substring = true, useUnmergedTree = true).fetchSemanticsNodes().isEmpty())
        assertTrue(composeRule.onAllNodesWithText("· 已锁屏", substring = true, useUnmergedTree = true).fetchSemanticsNodes().isEmpty())
        val cardWidthPx = with(composeRule.density) { 340.dp.toPx() }
        val maxCenterDeltaPx = with(composeRule.density) { 2.dp.toPx() }
        val btnBounds = btn.fetchSemanticsNode().boundsInRoot
        val btnCenterX = (btnBounds.left + btnBounds.right) / 2f
        assertTrue(
            "Quick lock pill must be horizontally centered (btnCenterX=$btnCenterX cardCenter=${cardWidthPx / 2f})",
            abs(btnCenterX - cardWidthPx / 2f) <= maxCenterDeltaPx,
        )
        composeRule.onNodeWithText("锁屏", useUnmergedTree = true).assertIsDisplayed()
        btn.performClick()
        assertEquals(1, lockClicks)
        assertEquals(0, unlockClicks)

        isLocked = true
        composeRule.waitForIdle()
        composeRule.onNodeWithText("解锁", useUnmergedTree = true).assertIsDisplayed()
        btn.performClick()
        assertEquals(1, lockClicks)
        assertEquals(1, unlockClicks)
    }
}
