package com.remotedesktop.client

import androidx.activity.OnBackPressedDispatcher
import androidx.activity.compose.LocalOnBackPressedDispatcherOwner
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.Computer
import androidx.compose.material.icons.rounded.History
import androidx.compose.material.icons.rounded.Settings
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.text.font.FontWeight
import com.remotedesktop.client.ui.FloatingPillNavBar
import com.remotedesktop.client.ui.PillNavTab
import com.remotedesktop.client.ui.QuickShortcutCustomizeOverlay
import androidx.compose.material3.Text
import androidx.compose.ui.test.assertHasClickAction
import androidx.compose.ui.test.assertHasNoClickAction
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.click
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onAllNodesWithContentDescription
import androidx.compose.ui.test.onAllNodesWithTag
import androidx.compose.ui.test.onNodeWithContentDescription
import androidx.compose.ui.test.onNodeWithTag
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performScrollTo
import androidx.compose.ui.test.performScrollToIndex
import androidx.compose.ui.test.performTextInput
import androidx.compose.ui.test.performTouchInput
import androidx.compose.ui.test.swipeDown
import androidx.compose.ui.unit.Density
import androidx.compose.ui.unit.dp
import com.remotedesktop.client.bridge.RelayGeoPolicyUiState
import com.remotedesktop.client.input.TouchSettings
import com.remotedesktop.client.ui.AppUiSettings
import com.remotedesktop.client.ui.LeftMonitorSwitchPill
import com.remotedesktop.client.ui.LeftQuickShortcutEdgeAndRail
import com.remotedesktop.client.ui.LeftTelemetryOverlay
import com.remotedesktop.client.ui.MainShell
import com.remotedesktop.client.ui.QuickShortcutDefaults
import com.remotedesktop.client.ui.QuickShortcutItem
import com.remotedesktop.client.ui.RemoteDisplayInfo
import com.remotedesktop.client.ui.RightRemoteSidebar
import com.remotedesktop.client.ui.SafeEdgeInsets
import com.remotedesktop.client.ui.computeRightSidebarDockWidthDp
import com.remotedesktop.client.ui.icons.GlassIcons
import com.remotedesktop.client.ui.liquid.DampedDragAnimation
import com.remotedesktop.client.ui.liquid.LiquidGlassActionButton
import com.remotedesktop.client.ui.liquid.LiquidGlassDialog
import com.remotedesktop.client.ui.liquid.LiquidGlassTextField
import com.remotedesktop.client.ui.liquid.asymptoticRubberBand
import com.remotedesktop.client.ui.reorderQuickShortcutItems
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
import uniffi.core_client_ffi.FfiDirectPathKind
import uniffi.core_client_ffi.FfiGeoPolicyMode
import uniffi.core_client_ffi.FfiRelayConfig
import uniffi.core_client_ffi.FfiRelayGeoPolicyStatus
import uniffi.core_client_ffi.FfiSessionState
import uniffi.core_client_ffi.FfiSessionStats
import uniffi.core_client_ffi.FfiTransportKind
import uniffi.core_client_ffi.FfiTransportMode
import uniffi.core_client_ffi.FfiVpsRegion

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], qualifiers = "w891dp-h411dp-xxhdpi")
class V101LiquidGlassAndUxPolishTest {

    @get:Rule
    val composeRule = createComposeRule()

    private fun sampleStats() = FfiSessionStats(
        ewmaRttMs = 42.0,
        lastRttMs = 45uL,
        minRttMs = 36uL,
        activeTransport = FfiTransportKind.TCP_RELAY,
        directPath = FfiDirectPathKind.NONE,
        directControlActive = false,
        rxBitrateKbps = 8000u,
        rxFps = 60.0,
        rxVideoFrames = 600uL,
        rxBytes = 1_048_576uL,
        txBytes = 131_072uL,
        reconnectCount = 0u,
    )

    @Test
    fun `asymptoticRubberBand physics and DampedDragAnimation bounds and progress work cleanly`() {
        assertEquals(0f, asymptoticRubberBand(0f, 22f), 1e-6f)
        assertEquals(0f, asymptoticRubberBand(50f, 0f), 1e-6f)
        assertEquals(0f, asymptoticRubberBand(50f, -5f), 1e-6f)

        val small = asymptoticRubberBand(10f, 22f)
        val medium = asymptoticRubberBand(60f, 22f)
        val huge = asymptoticRubberBand(5000f, 22f)
        assertTrue(small > 0f && small < medium)
        assertTrue(medium < huge && huge < 22f)
        assertEquals(-medium, asymptoticRubberBand(-60f, 22f), 1e-5f)

        lateinit var anim: DampedDragAnimation
        composeRule.setContent {
            val scope = rememberCoroutineScope()
            anim = DampedDragAnimation(
                animationScope = scope,
                initialValue = 1f,
                valueRange = 0f..3f,
                visibilityThreshold = 0.001f,
                initialScale = 1f,
                pressedScale = 1.46f,
                onDragStarted = {},
                onDragStopped = {},
                onDrag = { _, _, _ -> },
            )
        }
        composeRule.waitForIdle()
        assertEquals(1f / 3f, anim.progress, 1e-4f)

        composeRule.runOnIdle {
            anim.snapValue(99f)
        }
        composeRule.waitForIdle()
        assertEquals(3f, anim.value, 1e-4f)
        assertEquals(1f, anim.progress, 1e-4f)

        composeRule.runOnIdle {
            anim.valueRange = 0f..4f
            anim.snapValue(2f)
        }
        composeRule.waitForIdle()
        assertEquals(0.5f, anim.progress, 1e-4f)

        composeRule.runOnIdle {
            anim.snapValue(-10f)
        }
        composeRule.waitForIdle()
        assertEquals(0f, anim.value, 1e-4f)
        assertEquals(0f, anim.progress, 1e-4f)
    }

    @Test
    fun `DampedDragAnimation release settles scale back to 1f after press and snapValue interruption`() {
        lateinit var anim: DampedDragAnimation
        composeRule.setContent {
            val scope = rememberCoroutineScope()
            anim = DampedDragAnimation(
                animationScope = scope,
                initialValue = 0f,
                valueRange = 0f..2f,
                visibilityThreshold = 0.001f,
                initialScale = 1f,
                pressedScale = 82f / 56f,
                onDragStarted = {},
                onDragStopped = {},
                onDrag = { _, _, _ -> },
            )
        }
        composeRule.waitForIdle()

        // Advance past press expansion, interrupt with updateValue + snapValue + release, and advance clock
        composeRule.mainClock.autoAdvance = false
        composeRule.runOnIdle {
            anim.press()
        }
        composeRule.mainClock.advanceTimeBy(120)
        assertTrue("Pill must expand on press", anim.scaleX > 1.05f)

        composeRule.runOnIdle {
            anim.updateValue(1f)
            anim.snapValue(0.35f)
            anim.release()
        }
        composeRule.mainClock.advanceTimeBy(1200)
        composeRule.mainClock.autoAdvance = true
        composeRule.waitForIdle()

        assertEquals("scaleX must settle cleanly back to 1f after release", 1f, anim.scaleX, 0.02f)
        assertEquals("scaleY must settle cleanly back to 1f after release", 1f, anim.scaleY, 0.02f)
        assertEquals("pressProgress must settle cleanly back to 0f after release", 0f, anim.pressProgress, 0.02f)
    }

    @Test
    fun `FloatingPillNavBar updates selectedIndex and handles intermediate pager positions cleanly`() {
        val tabs = listOf(
            PillNavTab("电脑", Icons.Rounded.Computer),
            PillNavTab("记录", Icons.Rounded.History),
            PillNavTab("设置", Icons.Rounded.Settings),
        )
        var selected by mutableIntStateOf(0)
        var pagePos by mutableStateOf(0f)

        composeRule.setContent {
            AppTheme(themeMode = ThemeMode.DARK, useMonet = false, enableFloatingBottomBar = false) {
                Box(modifier = Modifier.size(411.dp, 120.dp)) {
                    FloatingPillNavBar(
                        tabs = tabs,
                        selectedIndex = selected,
                        pagePositionProvider = { pagePos },
                        accentColor = Color(0xFF0A84FF),
                        isDark = true,
                        onSelectTab = { selected = it },
                    )
                }
            }
        }
        composeRule.waitForIdle()

        composeRule.onNodeWithText("记录").performClick()
        composeRule.waitForIdle()
        assertEquals(1, selected)

        // Simulate pager animating smoothly through fractional positions to 1.0 and cancelling back
        pagePos = 0.45f
        composeRule.waitForIdle()
        pagePos = 1.0f
        composeRule.waitForIdle()
        composeRule.onNodeWithText("记录").assertIsDisplayed()
        composeRule.onNodeWithText("设置").performClick()
        composeRule.waitForIdle()
        assertEquals(2, selected)
    }

    @Test
    fun `reorderQuickShortcutItems handles forward, backward, bounds, and disabled preservation`() {
        val a = QuickShortcutItem("a", "A", enabled = true)
        val b = QuickShortcutItem("b", "B", enabled = false)
        val c = QuickShortcutItem("c", "C", enabled = true)
        val d = QuickShortcutItem("d", "D", enabled = true)
        val list = listOf(a, b, c, d)

        assertEquals(listOf(b, c, a, d), reorderQuickShortcutItems(list, 0, 2))
        assertEquals(listOf(d, a, b, c), reorderQuickShortcutItems(list, 3, 0))
        assertEquals(list, reorderQuickShortcutItems(list, 1, 1))
        assertEquals(list, reorderQuickShortcutItems(list, -1, 2))
        assertEquals(list, reorderQuickShortcutItems(list, 1, 99))

        val reordered = reorderQuickShortcutItems(list, 0, 3)
        assertEquals(listOf("b", "c", "d", "a"), reordered.map { it.id })
        assertFalse("Disabled item must preserve enabled=false", reordered.first { it.id == "b" }.enabled)
    }

    @Test
    fun `LeftMonitorSwitchPill shows non-clickable 屏1 slash 1 for single monitor and clickable 屏1 slash N for multi-monitor`() {
        var displays by mutableStateOf(
            listOf(RemoteDisplayInfo(0, "Primary", width = 1920, height = 1080, isPrimary = true))
        )
        var activeIdx by mutableIntStateOf(0)
        var cycles by mutableIntStateOf(0)

        composeRule.setContent {
            AppTheme(themeMode = ThemeMode.DARK, useMonet = false, enableFloatingBottomBar = false) {
                Box(modifier = Modifier.size(400.dp, 200.dp)) {
                    LeftMonitorSwitchPill(
                        displays = displays,
                        activeMonitorIndex = activeIdx,
                        onCycleMonitor = {
                            cycles++
                            activeIdx = (activeIdx + 1) % displays.size
                        },
                    )
                }
            }
        }

        // Single monitor: renders 屏1/1 calmly and is NOT clickable
        composeRule.onNodeWithText("屏1/1").assertIsDisplayed()
        composeRule.onNodeWithTag("LeftMonitorSwitchPill").assertHasNoClickAction()
        composeRule.onNodeWithTag("LeftMonitorSwitchPill").performTouchInput { click() }
        composeRule.waitForIdle()
        assertEquals("Single-monitor pill tap must NOT invoke onCycleMonitor", 0, cycles)

        // Multi-monitor (2 displays): renders 屏1/2, clickable -> cycles to 屏2/2
        displays = listOf(
            RemoteDisplayInfo(0, "Primary", width = 2560, height = 1600, isPrimary = true),
            RemoteDisplayInfo(1, "Secondary", left = 2560, width = 1920, height = 1080),
        )
        activeIdx = 0
        composeRule.waitForIdle()
        composeRule.onNodeWithText("屏1/2").assertIsDisplayed()
        composeRule.onNodeWithTag("LeftMonitorSwitchPill").assertHasClickAction().performClick()
        composeRule.waitForIdle()
        assertEquals(1, cycles)
        composeRule.onNodeWithText("屏2/2").assertIsDisplayed()

        // 3 displays -> 屏1/3 .. 屏3/3
        displays = displays + RemoteDisplayInfo(2, "Third", left = 4480, width = 1280, height = 720)
        activeIdx = 2
        composeRule.waitForIdle()
        composeRule.onNodeWithText("屏3/3").assertIsDisplayed()
    }

    @Test
    @Config(sdk = [35], qualifiers = "w411dp-h891dp-xxhdpi")
    fun `SettingsTabScreen renders 连接与传输方式 and VPS 中继地域防火墙 (GeoIP) as distinct top-level sections`() {
        val relayCfg = FfiRelayConfig("wss://relay.example.com:8443/v1/connect", null, "tok", null, false, null)
        composeRule.setContent {
            AppTheme(
                themeMode = ThemeMode.DARK,
                useMonet = false,
                enableFloatingBottomBar = true,
                enableLiquidGlass = true,
            ) {
                MainShell(
                    deviceId = "DEV-SPLIT-01",
                    sessionState = FfiSessionState.Disconnected,
                    transportMode = FfiTransportMode.TCP_RELAY,
                    savedRelayUri = "rp-cfg://v1/test",
                    importedRelayConfig = relayCfg,
                    onlineHosts = emptyList(),
                    isDiscoveringHosts = false,
                    pairedHosts = emptyList(),
                    connectionHistory = emptyList(),
                    statusMessage = null,
                    lastError = null,
                    uiSettings = AppUiSettings(),
                    onUpdateUiSettings = {},
                    onSaveRelayUri = {},
                    onClearRelayUri = {},
                    onRefreshOnlineHosts = {},
                    onConnectOnlineHost = {},
                    onConnectPairedHost = {},
                    onRemovePairedHost = {},
                    onImportLegacyUri = {},
                    onPairWithCode = { _, _, _, _ -> },
                    onSetTransportMode = {},
                    onClearHistory = {},
                    onDismissError = {},
                    p2pEnabled = true,
                    relayGeoPolicy = RelayGeoPolicyUiState(
                        loading = false,
                        supported = true,
                        status = FfiRelayGeoPolicyStatus(
                            configured = FfiGeoPolicyMode.AUTO,
                            effective = FfiGeoPolicyMode.BLOCK_CN,
                            vpsRegion = FfiVpsRegion.OVERSEAS,
                            blockedCount = 0uL,
                            cnV4Ranges = 1600uL,
                            cnV6Ranges = 420uL,
                        ),
                    ),
                )
            }
        }

        composeRule.onNodeWithText("设置").performClick()
        composeRule.waitForIdle()

        composeRule.onNodeWithTag("SettingsCategory_network").performClick()
        composeRule.waitForIdle()

        composeRule.onNodeWithTag("SettingsSubPageLazyColumn").performScrollToIndex(1)
        composeRule.waitForIdle()
        composeRule.onNodeWithText("连接与传输方式").assertIsDisplayed()
        composeRule.onNodeWithText("智能直连 (推荐)").assertIsDisplayed()

        composeRule.onNodeWithTag("SettingsSubPageLazyColumn").performScrollToIndex(2)
        composeRule.waitForIdle()
        composeRule.onNodeWithText("私有 VPS 节点与安全凭据").assertIsDisplayed()

        composeRule.onNodeWithTag("SettingsSubPageLazyColumn").performScrollToIndex(3)
        composeRule.waitForIdle()
        composeRule.onNodeWithText("VPS 中继地域防火墙 (GeoIP)").assertIsDisplayed()
        composeRule.onNodeWithText("VPS 服务端地域接入策略").assertIsDisplayed()
    }

    @Test
    fun `RightRemoteSidebar sits flush against right edge inside right black bar with zero desktop overlap and non-truncated 303ms`() {
        assertEquals(58.dp, computeRightSidebarDockWidthDp(rightBlackBarDp = 0.dp, safeEndDp = 38.dp))
        assertEquals(58.dp, computeRightSidebarDockWidthDp(rightBlackBarDp = 40.dp, safeEndDp = 38.dp))
        assertEquals(72.dp, computeRightSidebarDockWidthDp(rightBlackBarDp = 72.dp, safeEndDp = 38.dp))
        assertEquals(76.dp, computeRightSidebarDockWidthDp(rightBlackBarDp = 98.dp, safeEndDp = 38.dp))

        var safeInsets by mutableStateOf(SafeEdgeInsets())
        var rightBlackBarDp by mutableStateOf(0.dp)
        val density = 2.625f
        val widthDp = 800.dp
        val heightDp = 360.dp
        val highLatencyStats = sampleStats().copy(ewmaRttMs = 303.0, lastRttMs = 303uL)

        composeRule.setContent {
            CompositionLocalProvider(LocalDensity provides Density(density, 1f)) {
                AppTheme(themeMode = ThemeMode.DARK, useMonet = false, enableFloatingBottomBar = false) {
                    Box(modifier = Modifier.size(widthDp, heightDp)) {
                        RightRemoteSidebar(
                            sessionState = FfiSessionState.Connected(FfiTransportKind.TCP_RELAY),
                            stats = highLatencyStats,
                            safeInsets = safeInsets,
                            touchSettings = TouchSettings(),
                            drawerExpanded = false,
                            keyboardBarVisible = false,
                            showConnectionHud = true,
                            onSendMouseWheel = { _, _ -> },
                            onScrollStripStateChanged = { _, _, _ -> },
                            onToggleDrawer = {},
                            onToggleKeyboard = {},
                            onShowDesktop = {},
                            onShowAllWindows = {},
                            onToggleTelemetry = {},
                            rightBlackBarDp = rightBlackBarDp,
                            modifier = Modifier.align(Alignment.CenterEnd),
                        )
                    }
                }
            }
        }

        val containerW = widthDp.value * density
        val containerH = heightDp.value * density

        val noCutoutBounds = composeRule.onNodeWithTag("RightRemoteSidebar").fetchSemanticsNode().boundsInRoot
        assertEquals(containerW, noCutoutBounds.right, 1f)
        assertEquals(0f, noCutoutBounds.top, 1f)
        assertEquals(containerH, noCutoutBounds.bottom, 1f)
        assertEquals(58f * density, noCutoutBounds.width, 1.5f)
        composeRule.onNodeWithText("303ms").assertIsDisplayed()

        // Landscape phone with right cutout (38dp) + 72dp black bar: width stays strictly <= 72dp (0 px desktop overlap)
        safeInsets = SafeEdgeInsets(top = 24.dp, bottom = 20.dp, end = 38.dp)
        rightBlackBarDp = 72.dp
        composeRule.waitForIdle()

        val cutoutBounds = composeRule.onNodeWithTag("RightRemoteSidebar").fetchSemanticsNode().boundsInRoot
        assertEquals(containerW, cutoutBounds.right, 1f)
        assertEquals(0f, cutoutBounds.top, 1f)
        assertEquals(containerH, cutoutBounds.bottom, 1f)
        assertEquals(72f * density, cutoutBounds.width, 1.5f)
        assertTrue(
            "Right sidebar left edge (${cutoutBounds.left}) must not cross desktop boundary (${containerW - 72f * density})",
            cutoutBounds.left >= containerW - 72f * density - 1f,
        )
        composeRule.onNodeWithText("303ms").assertIsDisplayed()
    }

    @Test
    fun `LeftMonitorSwitchPill stacks directly below LeftTelemetryOverlay at TopStart without overlap`() {
        val displays = listOf(
            RemoteDisplayInfo(0, "Primary", width = 1920, height = 1080, isPrimary = true),
            RemoteDisplayInfo(1, "Secondary", left = 1920, width = 1920, height = 1080),
        )
        composeRule.setContent {
            AppTheme(themeMode = ThemeMode.DARK, useMonet = false, enableFloatingBottomBar = false) {
                Box(modifier = Modifier.size(891.dp, 411.dp)) {
                    Column(
                        modifier = Modifier
                            .align(Alignment.TopStart)
                            .padding(start = 4.dp, top = 6.dp),
                        verticalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        LeftTelemetryOverlay(
                            sessionState = FfiSessionState.Connected(FfiTransportKind.TCP_RELAY),
                            stats = sampleStats(),
                            videoHeight = 1080,
                            modifier = Modifier.widthIn(min = 50.dp, max = 64.dp),
                        )
                        LeftMonitorSwitchPill(
                            displays = displays,
                            activeMonitorIndex = 0,
                            onCycleMonitor = {},
                            modifier = Modifier.width(54.dp),
                        )
                    }
                }
            }
        }
        composeRule.waitForIdle()
        val telemetryBounds = composeRule.onNodeWithText("42ms").fetchSemanticsNode().boundsInRoot
        val monitorBounds = composeRule.onNodeWithTag("LeftMonitorSwitchPill").fetchSemanticsNode().boundsInRoot
        assertTrue(
            "LeftMonitorSwitchPill top (${monitorBounds.top}) must sit cleanly below telemetry HUD bottom (${telemetryBounds.bottom})",
            monitorBounds.top >= telemetryBounds.bottom,
        )
    }

    @Test
    fun `QuickShortcutCustomizeOverlay uses drag handles and 1-2-3 badges with zero arrow buttons and supports add or remove`() {
        var expanded by mutableStateOf(true)
        var items by mutableStateOf(QuickShortcutDefaults.builtInItems)

        composeRule.setContent {
            AppTheme(themeMode = ThemeMode.DARK, useMonet = false, enableFloatingBottomBar = false) {
                Box(modifier = Modifier.size(891.dp, 411.dp)) {
                    LeftQuickShortcutEdgeAndRail(
                        expanded = expanded,
                        items = items,
                        safeInsets = SafeEdgeInsets(),
                        onExpandedChange = { expanded = it },
                        onFireShortcut = {},
                        onLockHost = {},
                        onRestartHost = {},
                        onShutdownHost = {},
                        onUpdateItems = { items = it },
                    )
                }
            }
        }

        // Open editor via "编辑" button in 2-column dock
        composeRule.onNodeWithTag("CustomizeQuickRailBtn").assertIsDisplayed().performClick()
        composeRule.waitForIdle()

        composeRule.onNodeWithTag("QuickShortcutCustomizeOverlay").assertIsDisplayed()
        composeRule.onNodeWithText("自定义快捷栏").assertIsDisplayed()
        composeRule.onNodeWithText("已启用 · 拖拽调整顺序 (1 · 2 · 3)").assertIsDisplayed()
        composeRule.onNodeWithText("快捷库").assertIsDisplayed()

        // Zero legacy ↑/↓ arrow buttons anywhere
        assertTrue(composeRule.onAllNodesWithContentDescription("上移").fetchSemanticsNodes().isEmpty())
        assertTrue(composeRule.onAllNodesWithContentDescription("下移").fetchSemanticsNodes().isEmpty())

        // Numbered order badges (1, 2, 3) & drag handles present
        composeRule.onNodeWithTag("QuickOrderBadge_sys_lock").assertIsDisplayed()
        composeRule.onNodeWithTag("QuickDragHandle_sys_lock").assertIsDisplayed()
        composeRule.onNodeWithTag("QuickOrderBadge_ctrl_c").assertIsDisplayed()
        composeRule.onNodeWithTag("QuickDragHandle_ctrl_c").assertIsDisplayed()
        composeRule.onNodeWithTag("QuickOrderBadge_ctrl_v").assertIsDisplayed()

        // Dragging `sys_lock` downward past `ctrl_c` and `ctrl_v` reorders it cleanly
        val handleBounds = composeRule.onNodeWithTag("QuickDragHandle_sys_lock").fetchSemanticsNode().boundsInRoot
        composeRule.onNodeWithTag("QuickDragHandle_sys_lock").performTouchInput {
            swipeDown(startY = centerY, endY = centerY + handleBounds.height * 3.8f, durationMillis = 250)
        }
        composeRule.waitForIdle()

        // Remove `ctrl_c` -> moves to library; add `ctrl_s` ("保存") from library -> becomes enabled
        composeRule.onNodeWithTag("QuickRemove_ctrl_c").performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithTag("QuickLibraryAdd_ctrl_c").assertIsDisplayed()

        composeRule.onNodeWithTag("QuickLibraryAdd_ctrl_s").performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithTag("QuickOrderBadge_ctrl_s").performScrollTo().assertIsDisplayed()

        composeRule.onNodeWithTag("QuickCustomizeSaveBtn").performClick()
        composeRule.waitForIdle()

        val enabledIds = items.filter { it.enabled }.map { it.id }
        assertFalse(enabledIds.contains("ctrl_c"))
        assertTrue(enabledIds.contains("ctrl_s"))
        assertTrue("Dragged sys_lock must move past ctrl_v: $enabledIds", enabledIds.indexOf("sys_lock") > enabledIds.indexOf("ctrl_v"))
        assertFalse(items.first { it.id == "ctrl_c" }.enabled)
        assertTrue(items.first { it.id == "ctrl_s" }.enabled)
    }

    @Test
    fun `QuickShortcutCustomizeOverlay dismisses cleanly on BackHandler and resets via 恢复默认`() {
        var showOverlay by mutableStateOf(true)
        var savedItems by mutableStateOf<List<QuickShortcutItem>?>(null)
        lateinit var hostDispatcher: OnBackPressedDispatcher

        composeRule.setContent {
            val existingOwner = LocalOnBackPressedDispatcherOwner.current
            hostDispatcher = requireNotNull(existingOwner).onBackPressedDispatcher
            AppTheme(themeMode = ThemeMode.DARK, useMonet = false, enableFloatingBottomBar = false) {
                Box(modifier = Modifier.size(891.dp, 411.dp)) {
                    if (showOverlay) {
                        QuickShortcutCustomizeOverlay(
                            items = QuickShortcutDefaults.builtInItems,
                            safeInsets = SafeEdgeInsets(),
                            onDismiss = { showOverlay = false },
                            onSave = {
                                savedItems = it
                                showOverlay = false
                            },
                        )
                    }
                }
            }
        }
        composeRule.waitForIdle()
        composeRule.onNodeWithTag("QuickShortcutCustomizeOverlay").assertIsDisplayed()

        // Remove an item, tap 恢复默认, confirm item returns cleanly
        composeRule.onNodeWithTag("QuickRemove_ctrl_c").performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithTag("QuickLibraryAdd_ctrl_c").assertIsDisplayed()

        composeRule.onNodeWithText("恢复默认").performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithTag("QuickOrderBadge_ctrl_c").assertIsDisplayed()

        // Pressing Android Back dismisses overlay without saving
        composeRule.runOnIdle {
            hostDispatcher.onBackPressed()
        }
        composeRule.waitForIdle()
        assertFalse(showOverlay)
        assertEquals(null, savedItems)
        assertTrue(composeRule.onAllNodesWithTag("QuickShortcutCustomizeOverlay").fetchSemanticsNodes().isEmpty())
    }

    @Test
    fun `GlassIcons catalog instantiates all SF-Symbols vectors cleanly with uniform 24dp viewport`() {
        assertTrue("Expected unified GlassIcons catalog", GlassIcons.allIcons.size >= 50)
        val seenNames = mutableSetOf<String>()
        GlassIcons.allIcons.forEach { (key, vector) ->
            assertTrue("Icon name should not be blank for $key", vector.name.isNotBlank())
            assertTrue("Duplicate GlassIcons key: $key", seenNames.add(key))
            assertEquals("Expected 24.dp width for $key", 24.dp, vector.defaultWidth)
            assertEquals("Expected 24.dp height for $key", 24.dp, vector.defaultHeight)
            assertTrue("Expected vector paths inside $key", vector.root.size > 0)
        }
    }

    @Test
    fun `LiquidGlassTextField accepts text input via testTag and clears cleanly on clear icon click`() {
        var inputValue by mutableStateOf("")

        composeRule.setContent {
            AppTheme(themeMode = ThemeMode.DARK, useMonet = false, enableFloatingBottomBar = false) {
                Box(modifier = Modifier.size(360.dp, 160.dp).padding(16.dp)) {
                    LiquidGlassTextField(
                        value = inputValue,
                        onValueChange = { inputValue = it },
                        placeholder = "请输入接入码",
                        darkSurface = true,
                        modifier = Modifier.testTag("TestGlassInput"),
                    )
                }
            }
        }
        composeRule.waitForIdle()

        composeRule.onNodeWithText("请输入接入码").assertIsDisplayed()
        composeRule.onNodeWithTag("TestGlassInput").performClick()
        composeRule.onNodeWithTag("TestGlassInput").performTextInput("rp-v1-abc")
        composeRule.waitForIdle()
        assertEquals("rp-v1-abc", inputValue)

        composeRule.onNodeWithContentDescription("清空输入").assertIsDisplayed().performClick()
        composeRule.waitForIdle()
        assertEquals("", inputValue)
    }

    @Test
    fun `LiquidGlassDialog renders title content and fires confirm and dismiss actions`() {
        var showDialog by mutableStateOf(true)
        var confirmed by mutableStateOf(false)
        var dismissed by mutableStateOf(false)

        composeRule.setContent {
            AppTheme(themeMode = ThemeMode.DARK, useMonet = false, enableFloatingBottomBar = false) {
                Box(modifier = Modifier.size(411.dp, 600.dp)) {
                    if (showDialog) {
                        LiquidGlassDialog(
                            onDismissRequest = {
                                dismissed = true
                                showDialog = false
                            },
                            title = "确认操作",
                            darkSurface = true,
                            confirmButton = {
                                LiquidGlassActionButton(
                                    label = "确定",
                                    primary = true,
                                    darkSurface = true,
                                    onClick = {
                                        confirmed = true
                                        showDialog = false
                                    },
                                )
                            },
                            dismissButton = {
                                LiquidGlassActionButton(
                                    label = "取消",
                                    darkSurface = true,
                                    onClick = {
                                        dismissed = true
                                        showDialog = false
                                    },
                                )
                            },
                        ) {
                            Text("测试玻璃弹窗正文", color = Color.White, fontWeight = FontWeight.Medium)
                        }
                    }
                }
            }
        }
        composeRule.waitForIdle()

        composeRule.onNodeWithText("确认操作").assertIsDisplayed()
        composeRule.onNodeWithText("测试玻璃弹窗正文").assertIsDisplayed()
        composeRule.onNodeWithText("确定").performClick()
        composeRule.waitForIdle()

        assertTrue(confirmed)
        assertFalse(dismissed)
        assertFalse(showDialog)
    }

    @Test
    @Config(sdk = [35], qualifiers = "w411dp-h891dp-xxhdpi")
    fun `Settings 3A hub renders 4 categories with live summaries and display subpage persists edits`() {
        var uiSettings by mutableStateOf(AppUiSettings())
        composeRule.setContent {
            AppTheme(
                themeMode = ThemeMode.DARK,
                useMonet = false,
                enableFloatingBottomBar = true,
                enableLiquidGlass = true,
            ) {
                MainShell(
                    deviceId = "DEV-SET-3A",
                    sessionState = FfiSessionState.Disconnected,
                    transportMode = FfiTransportMode.TCP_RELAY,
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
                    onSetTransportMode = {},
                    onClearHistory = {},
                    onDismissError = {},
                )
            }
        }

        composeRule.onNodeWithText("设置").performClick()
        composeRule.waitForIdle()

        composeRule.onNodeWithTag("SettingsCategory_display").assertIsDisplayed()
        composeRule.onNodeWithTag("SettingsCategory_control").assertIsDisplayed()
        composeRule.onNodeWithTag("SettingsCategory_network").assertIsDisplayed()
        composeRule.onNodeWithTag("SettingsCategory_appearance").assertIsDisplayed()
        composeRule.onNodeWithText("原画跟随 · 15M · 预览高清").assertIsDisplayed()

        composeRule.onNodeWithTag("SettingsCategory_display").performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithText("极清").performClick()
        composeRule.onNodeWithText("1080p").performClick()
        composeRule.onNodeWithTag("DefaultBitrate_25000").performScrollTo().performClick()
        composeRule.waitForIdle()

        assertEquals("ultra", uiSettings.previewQuality)
        assertEquals("1080p", uiSettings.defaultResolutionMode)
        assertEquals(25000, uiSettings.defaultBitrateKbps)

        composeRule.onNodeWithTag("SettingsSubPageBack").performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithText("1080p · 25M · 预览极清").assertIsDisplayed()
    }
}
