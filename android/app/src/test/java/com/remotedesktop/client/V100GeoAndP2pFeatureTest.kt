package com.remotedesktop.client

import android.content.Context
import android.net.LinkProperties
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.hasText
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onAllNodesWithText
import androidx.compose.ui.test.onFirst
import androidx.compose.ui.test.onNodeWithContentDescription
import androidx.compose.ui.test.onNodeWithTag
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performScrollTo
import androidx.compose.ui.test.performScrollToIndex
import androidx.compose.ui.unit.Density
import androidx.compose.ui.unit.dp
import androidx.test.core.app.ApplicationProvider
import com.remotedesktop.client.bridge.RelayGeoPolicyUiState
import com.remotedesktop.client.bridge.RustBridge
import com.remotedesktop.client.bridge.SessionControllerFactory
import com.remotedesktop.client.bridge.UriParser
import com.remotedesktop.client.input.InputMode
import com.remotedesktop.client.input.TouchSettings
import com.remotedesktop.client.ui.AppUiSettings
import com.remotedesktop.client.ui.ControlPanelUiState
import com.remotedesktop.client.ui.FloatingOrbAndControls
import com.remotedesktop.client.ui.KeyEventSender
import com.remotedesktop.client.ui.LeftTelemetryOverlay
import com.remotedesktop.client.ui.MainShell
import com.remotedesktop.client.ui.RadialVirtualMouseOverlay
import com.remotedesktop.client.ui.formatTransportLabel
import com.remotedesktop.client.ui.theme.AppTheme
import com.remotedesktop.client.ui.theme.ThemeMode
import io.mockk.every
import io.mockk.mockk
import io.mockk.verify
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.advanceUntilIdle
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import uniffi.core_client_ffi.FfiDirectPathKind
import uniffi.core_client_ffi.FfiException
import uniffi.core_client_ffi.FfiGeoPolicyMode
import uniffi.core_client_ffi.FfiPairingBundle
import uniffi.core_client_ffi.FfiRelayConfig
import uniffi.core_client_ffi.FfiRelayGeoPolicyStatus
import uniffi.core_client_ffi.FfiSessionState
import uniffi.core_client_ffi.FfiSessionStats
import uniffi.core_client_ffi.FfiTransportKind
import uniffi.core_client_ffi.FfiTransportMode
import uniffi.core_client_ffi.FfiVpsRegion
import uniffi.core_client_ffi.SessionControllerInterface

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], qualifiers = "w411dp-h891dp-xxhdpi")
class V100GeoAndP2pFeatureTest {

    @get:Rule
    val composeRule = createComposeRule()

    private interface CloseableController : SessionControllerInterface, AutoCloseable

    private val dummyKeySender = object : KeyEventSender {
        override fun sendKeyEvent(scancode: UShort, vk: UShort, pressed: Boolean, modifiers: UByte) = Unit
        override fun sendUnicodeText(text: String) = Unit
    }

    private fun testParser(relayCfg: FfiRelayConfig): UriParser = object : UriParser {
        override fun parseRelayConfig(uri: String): FfiRelayConfig = relayCfg
        override fun parsePairingBundle(uri: String): FfiPairingBundle = error("unused")
        override fun parseTransportMode(raw: Int): FfiTransportMode = FfiTransportMode.TCP_RELAY
    }

    private fun makeStats(
        activeTransport: FfiTransportKind? = FfiTransportKind.TCP_RELAY,
        directPath: FfiDirectPathKind = FfiDirectPathKind.NONE,
        directControlActive: Boolean = false,
        ewmaRttMs: Double = 48.0,
    ) = FfiSessionStats(
        ewmaRttMs = ewmaRttMs,
        lastRttMs = 52uL,
        minRttMs = 38uL,
        activeTransport = activeTransport,
        directPath = directPath,
        directControlActive = directControlActive,
        rxBitrateKbps = 6500u,
        rxFps = 60.0,
        rxVideoFrames = 900uL,
        rxBytes = 1_572_864uL,
        txBytes = 196_608uL,
        reconnectCount = 0u,
    )

    @OptIn(ExperimentalCoroutinesApi::class)
    @Test
    fun `RustBridge persists p2pEnabled, debounces onNetworkChanged, and manages GeoIP policy state`() = runTest {
        val ctx = ApplicationProvider.getApplicationContext<Context>()
        val prefs = ctx.getSharedPreferences("v100_bridge_test_prefs", Context.MODE_PRIVATE)
        prefs.edit().clear().apply()

        val dispatcher = StandardTestDispatcher(testScheduler)
        val controller1 = mockk<CloseableController>(relaxed = true)
        val relayCfg = FfiRelayConfig("wss://10.0.2.2:9443/v1/connect", null, "tok", null, false, null)
        val overseasStatus = FfiRelayGeoPolicyStatus(
            configured = FfiGeoPolicyMode.AUTO,
            effective = FfiGeoPolicyMode.BLOCK_CN,
            vpsRegion = FfiVpsRegion.OVERSEAS,
            blockedCount = 7uL,
            cnV4Ranges = 1600uL,
            cnV6Ranges = 420uL,
        )
        val allowAllStatus = overseasStatus.copy(
            configured = FfiGeoPolicyMode.ALLOW_ALL,
            effective = FfiGeoPolicyMode.ALLOW_ALL,
        )

        every { controller1.deviceId() } returns "dev-1"
        every { controller1.listPairedHosts() } returns emptyList()
        every { controller1.transportMode() } returns FfiTransportMode.FORCE_QUIC
        every { controller1.state() } returns FfiSessionState.Disconnected
        every { controller1.saveRelayConfigUri("rp-cfg://v1/relay") } returns relayCfg
        every { controller1.fetchRelayGeoPolicy(relayCfg) } returns overseasStatus andThenThrows FfiException.Transport("unknown action")
        every { controller1.setRelayGeoPolicy(relayCfg, FfiGeoPolicyMode.ALLOW_ALL) } returns allowAllStatus
        every { controller1.setRelayGeoPolicy(relayCfg, FfiGeoPolicyMode.BLOCK_CN) } throws FfiException.Transport("relay timeout")

        val bridge1 = RustBridge(
            controllerFactory = SessionControllerFactory { _, _ -> controller1 },
            uriParser = testParser(relayCfg),
            ioDispatcher = dispatcher,
            prefs = prefs,
        )
        assertTrue(bridge1.p2pEnabled.value)
        bridge1.initialize("/tmp/test-geo-1")
        advanceUntilIdle()
        verify(exactly = 1) { controller1.setP2pEnabled(true) }

        // GeoIP refresh before VPS config is saved fails gracefully with hint
        bridge1.refreshRelayGeoPolicy()
        assertFalse(bridge1.relayGeoPolicy.value.supported)
        assertEquals("尚未配置个人 VPS 密钥", bridge1.relayGeoPolicy.value.error)

        // Save VPS config, fetch GeoIP policy cleanly, then update GeoIP policy
        bridge1.saveRelayConfigUri("rp-cfg://v1/relay")
        advanceUntilIdle()
        bridge1.refreshRelayGeoPolicy()
        advanceUntilIdle()
        assertTrue(bridge1.relayGeoPolicy.value.supported)
        assertEquals(overseasStatus, bridge1.relayGeoPolicy.value.status)
        assertNull(bridge1.relayGeoPolicy.value.error)

        bridge1.updateRelayGeoPolicy(FfiGeoPolicyMode.ALLOW_ALL)
        advanceUntilIdle()
        assertEquals(FfiGeoPolicyMode.ALLOW_ALL, bridge1.relayGeoPolicy.value.status?.configured)
        assertTrue(bridge1.statusMessage.value?.contains("全部放行") == true)

        // Transient GeoIP failure stays scoped in relayGeoPolicy.error and never mutates global lastError
        bridge1.updateRelayGeoPolicy(FfiGeoPolicyMode.BLOCK_CN)
        advanceUntilIdle()
        assertTrue(bridge1.relayGeoPolicy.value.error?.contains("relay timeout") == true)
        assertNull("GeoIP update failure must not leak into global lastError", bridge1.lastError.value)

        // Older relay returning "unknown action" falls back cleanly without scary error text
        bridge1.refreshRelayGeoPolicy()
        advanceUntilIdle()
        assertFalse(bridge1.relayGeoPolicy.value.supported)
        assertNull(bridge1.relayGeoPolicy.value.error)

        // Simplified 2-mode toggle when ALREADY on FORCE_QUIC skips setTransportMode() to preserve in-flight handshake
        bridge1.selectSimplifiedNetworkMode(p2pDirect = false)
        advanceUntilIdle()
        assertFalse(bridge1.p2pEnabled.value)
        assertEquals(FfiTransportMode.FORCE_QUIC, bridge1.transportMode.value)
        verify(exactly = 0) { controller1.setTransportMode(any()) }
        verify(exactly = 1) { controller1.setP2pEnabled(false) }

        // Rapid network flap events debounce (~400ms) into a single notifyNetworkChanged() call
        bridge1.onNetworkChanged()
        bridge1.onNetworkChanged()
        bridge1.onNetworkChanged()
        advanceTimeBy(300L)
        verify(exactly = 0) { controller1.notifyNetworkChanged() }
        advanceTimeBy(150L)
        verify(exactly = 1) { controller1.notifyNetworkChanged() }

        bridge1.close()
        advanceUntilIdle()

        // New RustBridge reads persisted p2pEnabled=false and syncs it on initialize(),
        // and enforces FORCE_QUIC on initialize() if controller wasn't already on FORCE_QUIC.
        val controller2 = mockk<CloseableController>(relaxed = true)
        every { controller2.deviceId() } returns "dev-2"
        every { controller2.listPairedHosts() } returns emptyList()
        every { controller2.transportMode() } returnsMany listOf(
            FfiTransportMode.FORCE_WSS,
            FfiTransportMode.FORCE_QUIC,
        )
        every { controller2.state() } returns FfiSessionState.Disconnected

        val bridge2 = RustBridge(
            controllerFactory = SessionControllerFactory { _, _ -> controller2 },
            uriParser = testParser(relayCfg),
            ioDispatcher = dispatcher,
            prefs = prefs,
        )
        assertFalse(bridge2.p2pEnabled.value)
        bridge2.initialize("/tmp/test-geo-2")
        advanceUntilIdle()
        verify(exactly = 1) { controller2.setP2pEnabled(false) }
        verify(exactly = 1) { controller2.setTransportMode(FfiTransportMode.FORCE_QUIC) }

        bridge2.selectSimplifiedNetworkMode(p2pDirect = true)
        advanceUntilIdle()
        verify(exactly = 1) { controller2.setTransportMode(FfiTransportMode.FORCE_QUIC) }
        verify(exactly = 1) { controller2.setP2pEnabled(true) }
        assertEquals(FfiTransportMode.FORCE_QUIC, bridge2.transportMode.value)
        bridge2.close()
        advanceUntilIdle()
    }

    @Test
    fun `SettingsTabScreen renders 2-mode network switch, GeoIP card, and self-lockout confirmation dialog`() {
        val relayCfg = FfiRelayConfig("wss://relay.example.com:8443/v1/connect", null, "tok", null, false, null)
        var p2pEnabled by mutableStateOf(true)
        var refreshCalls by mutableIntStateOf(0)
        val appliedPolicies = mutableListOf<FfiGeoPolicyMode>()
        var geoState by mutableStateOf(
            RelayGeoPolicyUiState(
                loading = false,
                supported = true,
                status = FfiRelayGeoPolicyStatus(
                    configured = FfiGeoPolicyMode.AUTO,
                    effective = FfiGeoPolicyMode.BLOCK_CN,
                    vpsRegion = FfiVpsRegion.OVERSEAS,
                    blockedCount = 7uL,
                    cnV4Ranges = 1600uL,
                    cnV6Ranges = 420uL,
                ),
            )
        )

        composeRule.setContent {
            AppTheme(
                themeMode = ThemeMode.DARK,
                useMonet = false,
                enableFloatingBottomBar = true,
                enableLiquidGlass = true,
            ) {
                MainShell(
                    deviceId = "DEV-GEO-01",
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
                    p2pEnabled = p2pEnabled,
                    onSelectNetworkMode = { p2pEnabled = it },
                    relayGeoPolicy = geoState,
                    onRefreshRelayGeoPolicy = { refreshCalls++ },
                    onUpdateRelayGeoPolicy = { appliedPolicies.add(it) },
                )
            }
        }

        // Switch to Settings tab -> auto-fetches GeoIP policy cleanly
        composeRule.onNodeWithText("设置").performClick()
        composeRule.waitForIdle()
        assertEquals(1, refreshCalls)

        // Open Network & Security Node subpage
        composeRule.onNodeWithTag("SettingsCategory_network").performClick()
        composeRule.waitForIdle()

        // 1) Simplified 2-mode selector present (no legacy 4-chip protocol names)
        composeRule.onNodeWithTag("SettingsSubPageLazyColumn").performScrollToIndex(1)
        composeRule.waitForIdle()
        composeRule.onNodeWithTag("SettingsNetworkModeDirect").performScrollTo().assertIsDisplayed()
        composeRule.onNodeWithTag("SettingsNetworkModeRelay").performScrollTo().assertIsDisplayed()
        assertTrue(composeRule.onAllNodesWithText("极速TCP").fetchSemanticsNodes().isEmpty())
        assertTrue(composeRule.onAllNodesWithText("QUIC").fetchSemanticsNodes().isEmpty())

        composeRule.onNodeWithTag("SettingsNetworkModeRelay").performScrollTo().performClick()
        composeRule.waitForIdle()
        assertFalse(p2pEnabled)
        composeRule.onNodeWithTag("SettingsNetworkModeDirect").performScrollTo().performClick()
        composeRule.waitForIdle()
        assertTrue(p2pEnabled)

        // 2) GeoIP policy card (OVERSEAS + BLOCK_CN) & refresh button
        composeRule.onNodeWithTag("SettingsSubPageLazyColumn").performScrollToIndex(3)
        composeRule.waitForIdle()
        composeRule.onNodeWithTag("RelayGeoPolicyCard").performScrollTo().assertIsDisplayed()
        composeRule.onNodeWithText("海外节点").performScrollTo().assertIsDisplayed()
        composeRule.onNodeWithText("生效：拦截中国大陆 IP").performScrollTo().assertIsDisplayed()
        composeRule.onNodeWithText("已拦截连接数: 7").performScrollTo().assertIsDisplayed()
        composeRule.onNodeWithText("内置 APNIC 规则: 2020 条").performScrollTo().assertIsDisplayed()

        composeRule.onNodeWithContentDescription("刷新地域策略").performScrollTo().performClick()
        composeRule.waitForIdle()
        assertEquals(2, refreshCalls)

        // Selecting strict opposing policy ("仅限大陆(拦海外)" on OVERSEAS node) opens confirmation dialog
        composeRule.onNodeWithText("仅限大陆(拦海外)").performScrollTo().performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithText("确认切换地域访问策略？").assertIsDisplayed()
        composeRule.onNodeWithText("取消").performClick()
        composeRule.waitForIdle()
        assertTrue("Cancelling dialog must not apply policy", appliedPolicies.isEmpty())

        // Confirming applies BLOCK_NON_CN
        composeRule.onNodeWithText("仅限大陆(拦海外)").performScrollTo().performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithText("确认切换").performClick()
        composeRule.waitForIdle()
        assertEquals(listOf(FfiGeoPolicyMode.BLOCK_NON_CN), appliedPolicies)

        // Safe policy ("全部放行") applies immediately without confirmation dialog
        composeRule.onNodeWithText("全部放行").performScrollTo().performClick()
        composeRule.waitForIdle()
        assertEquals(listOf(FfiGeoPolicyMode.BLOCK_NON_CN, FfiGeoPolicyMode.ALLOW_ALL), appliedPolicies)

        // ALLOW_ALL -> AUTO on OVERSEAS resolves to BLOCK_CN and MUST open self-lockout confirmation dialog
        appliedPolicies.clear()
        geoState = RelayGeoPolicyUiState(
            loading = false,
            supported = true,
            status = FfiRelayGeoPolicyStatus(
                configured = FfiGeoPolicyMode.ALLOW_ALL,
                effective = FfiGeoPolicyMode.ALLOW_ALL,
                vpsRegion = FfiVpsRegion.OVERSEAS,
                blockedCount = 0uL,
                cnV4Ranges = 1600uL,
                cnV6Ranges = 420uL,
            ),
        )
        composeRule.waitForIdle()
        composeRule.onNodeWithText("智能默认").performScrollTo().performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithText("确认切换地域访问策略？").assertIsDisplayed()
        composeRule.onNode(hasText("智能默认（生效：拦截中国大陆 IP）", substring = true)).assertIsDisplayed()
        composeRule.onNodeWithText("确认切换").performClick()
        composeRule.waitForIdle()
        assertEquals(listOf(FfiGeoPolicyMode.AUTO), appliedPolicies)

        // ALLOW_ALL -> AUTO on CN resolves to BLOCK_NON_CN and MUST open self-lockout confirmation dialog
        appliedPolicies.clear()
        geoState = RelayGeoPolicyUiState(
            loading = false,
            supported = true,
            status = FfiRelayGeoPolicyStatus(
                configured = FfiGeoPolicyMode.ALLOW_ALL,
                effective = FfiGeoPolicyMode.ALLOW_ALL,
                vpsRegion = FfiVpsRegion.CN,
                blockedCount = 0uL,
                cnV4Ranges = 1600uL,
                cnV6Ranges = 420uL,
            ),
        )
        composeRule.waitForIdle()
        composeRule.onNodeWithText("智能默认").performScrollTo().performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithText("确认切换地域访问策略？").assertIsDisplayed()
        composeRule.onNode(hasText("智能默认（生效：拦截海外 IP）", substring = true)).assertIsDisplayed()
        composeRule.onNodeWithText("确认切换").performClick()
        composeRule.waitForIdle()
        assertEquals(listOf(FfiGeoPolicyMode.AUTO), appliedPolicies)

        // BLOCK_CN -> AUTO on LOCAL resolves to ALLOW_ALL and applies immediately without dialog
        appliedPolicies.clear()
        geoState = RelayGeoPolicyUiState(
            loading = false,
            supported = true,
            status = FfiRelayGeoPolicyStatus(
                configured = FfiGeoPolicyMode.BLOCK_CN,
                effective = FfiGeoPolicyMode.BLOCK_CN,
                vpsRegion = FfiVpsRegion.LOCAL,
                blockedCount = 2uL,
                cnV4Ranges = 1600uL,
                cnV6Ranges = 420uL,
            ),
        )
        composeRule.waitForIdle()
        composeRule.onNodeWithText("智能默认").performScrollTo().performClick()
        composeRule.waitForIdle()
        assertTrue(composeRule.onAllNodesWithText("确认切换地域访问策略？").fetchSemanticsNodes().isEmpty())
        assertEquals(listOf(FfiGeoPolicyMode.AUTO), appliedPolicies)

        // 3) CN node + BLOCK_NON_CN -> selecting "仅限海外(拦CN)" opens lockout confirmation dialog
        appliedPolicies.clear()
        geoState = RelayGeoPolicyUiState(
            loading = false,
            supported = true,
            status = FfiRelayGeoPolicyStatus(
                configured = FfiGeoPolicyMode.AUTO,
                effective = FfiGeoPolicyMode.BLOCK_NON_CN,
                vpsRegion = FfiVpsRegion.CN,
                blockedCount = 12uL,
                cnV4Ranges = 1600uL,
                cnV6Ranges = 420uL,
            ),
        )
        composeRule.waitForIdle()
        composeRule.onNodeWithText("中国大陆节点").performScrollTo().assertIsDisplayed()
        composeRule.onNodeWithText("生效：拦截海外 IP").performScrollTo().assertIsDisplayed()
        composeRule.onNodeWithText("仅限海外(拦CN)").performScrollTo().performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithText("确认切换地域访问策略？").assertIsDisplayed()
        composeRule.onNodeWithText("确认切换").performClick()
        composeRule.waitForIdle()
        assertEquals(listOf(FfiGeoPolicyMode.BLOCK_CN), appliedPolicies)

        // 4) Unsupported legacy relay fallback + retry button
        geoState = RelayGeoPolicyUiState(loading = false, supported = false, status = null, error = null)
        composeRule.waitForIdle()
        composeRule.onNodeWithText("当前中继版本暂不支持或暂不可达，升级至 v1.0.0 中继后可在此管理")
            .performScrollTo()
            .assertIsDisplayed()
        composeRule.onNodeWithText("重试").performScrollTo().performClick()
        composeRule.waitForIdle()
        assertEquals(3, refreshCalls)
    }

    @Test
    fun `HUD, sidebar, and drawer render distinct P2P, LAN, and Relay transport badges cleanly`() {
        assertEquals("LAN 直连", formatTransportLabel(FfiTransportKind.QUIC, FfiDirectPathKind.LAN_DIRECT))
        assertEquals("P2P IPv6", formatTransportLabel(FfiTransportKind.QUIC, FfiDirectPathKind.P2P_IPV6))
        assertEquals("P2P IPv4", formatTransportLabel(FfiTransportKind.QUIC, FfiDirectPathKind.P2P_IPV4))
        assertEquals("UDP 中继", formatTransportLabel(FfiTransportKind.QUIC, FfiDirectPathKind.NONE))
        assertEquals("TCP 中继", formatTransportLabel(FfiTransportKind.TCP_RELAY, FfiDirectPathKind.NONE))
        assertEquals("WSS 中继", formatTransportLabel(FfiTransportKind.WSS, FfiDirectPathKind.NONE))

        var stats by mutableStateOf(
            makeStats(
                activeTransport = FfiTransportKind.TCP_RELAY,
                directPath = FfiDirectPathKind.P2P_IPV6,
                directControlActive = true,
                ewmaRttMs = 48.0,
            )
        )
        var p2pEnabled by mutableStateOf(true)

        composeRule.setContent {
            AppTheme(
                themeMode = ThemeMode.DARK,
                useMonet = false,
                enableFloatingBottomBar = false,
            ) {
                Box(
                    modifier = Modifier
                        .width(891.dp)
                        .height(411.dp),
                ) {
                    LeftTelemetryOverlay(
                        sessionState = FfiSessionState.Connected(FfiTransportKind.TCP_RELAY),
                        stats = stats,
                        videoHeight = 1080,
                        renderedFps = 60.0,
                        modifier = Modifier.padding(12.dp),
                    )
                    FloatingOrbAndControls(
                        sessionState = FfiSessionState.Connected(FfiTransportKind.TCP_RELAY),
                        stats = stats,
                        inputMode = InputMode.DIRECT_TOUCH,
                        touchSettings = TouchSettings(),
                        zoomScale = 1.0f,
                        transportMode = FfiTransportMode.TCP_RELAY,
                        p2pEnabled = p2pEnabled,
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
                        keySender = dummyKeySender,
                        onToggleInputMode = {},
                        onUpdateTouchSettings = {},
                        onToggleKeyboardBar = {},
                        onToggleOrientation = {},
                        onResetZoom = {},
                        onSendQualityConfig = {},
                        onSendDisplayConfig = {},
                        onSetTransportMode = {},
                        onSelectNetworkMode = { p2pEnabled = it },
                        onPushClipboard = {},
                        onRequestIdr = {},
                        onDisconnect = {},
                    )
                }
            }
        }

        // Left HUD shows "P2P IPv6"; right sidebar pill shows "P2P"
        composeRule.onNodeWithText("P2P IPv6").assertIsDisplayed()
        composeRule.onNodeWithText("P2P").assertIsDisplayed()

        // Open drawer -> HOME header & CONTROL_NET page show P2P IPv6 + 双通道直连 + 2-mode switcher
        composeRule.onNodeWithContentDescription("FloatingOrb").performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithText("P2P IPv6 · 48ms · 60fps").assertIsDisplayed()

        composeRule.onNodeWithText("操控、解锁与网络").performScrollTo().performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithText("当前链路：P2P IPv6").performScrollTo().assertIsDisplayed()
        composeRule.onNodeWithText("双通道直连").performScrollTo().assertIsDisplayed()
        composeRule.onNodeWithTag("DrawerNetworkModeRelay").performScrollTo().performClick()
        composeRule.waitForIdle()
        assertFalse(p2pEnabled)

        // Switching stats to LAN_DIRECT and Relay (NONE) updates HUD & sidebar labels live
        composeRule.onNodeWithContentDescription("关闭抽屉").performScrollTo().performClick()
        composeRule.waitForIdle()
        stats = makeStats(
            activeTransport = FfiTransportKind.TCP_RELAY,
            directPath = FfiDirectPathKind.LAN_DIRECT,
            directControlActive = true,
            ewmaRttMs = 12.0,
        )
        composeRule.waitForIdle()
        composeRule.onNodeWithText("LAN 直连").assertIsDisplayed()
        composeRule.onNodeWithText("LAN").assertIsDisplayed()

        stats = makeStats(
            activeTransport = FfiTransportKind.QUIC,
            directPath = FfiDirectPathKind.NONE,
            directControlActive = false,
            ewmaRttMs = 145.0,
        )
        composeRule.waitForIdle()
        composeRule.onNodeWithText("UDP 中继").assertIsDisplayed()
        assertEquals(2, composeRule.onAllNodesWithText("145ms").fetchSemanticsNodes().size)
        composeRule.onAllNodesWithText("145ms").onFirst().assertIsDisplayed()
    }

    @Test
    fun `MainActivity NetworkHandoverTracker handles null LinkProperties, foreground handover, and background switch on resume`() {
        val tracker = NetworkHandoverTracker()
        assertNull(tracker.computeLinkAddressesHash(null))
        assertEquals(emptyList<String>().hashCode(), tracker.computeLinkAddressesHash(LinkProperties()))

        // 1) Initial onStart on Wi-Fi (handle=100, hash=11) + sticky callbacks must NOT trigger
        assertFalse(tracker.onCallbackRegistered(nowElapsedMs = 1_000L, newHandle = 100L, newHash = 11))
        assertFalse(tracker.onCallbackEvent(nowElapsedMs = 1_010L, handle = 100L, linkHash = null))
        assertFalse(tracker.onCallbackEvent(nowElapsedMs = 1_020L, handle = 100L, linkHash = 11))

        // 2) Same network IP renewal -> triggers handover once
        assertTrue(tracker.onCallbackEvent(nowElapsedMs = 5_000L, handle = 100L, linkHash = 22))
        assertFalse(tracker.onCallbackEvent(nowElapsedMs = 5_100L, handle = 100L, linkHash = 22))

        // 3) Foreground switch 100 -> 200 triggers on onAvailable(linkHash=null); immediate onLinkPropertiesChanged stores 55 without double-firing
        assertTrue(tracker.onCallbackEvent(nowElapsedMs = 8_000L, handle = 200L, linkHash = null))
        assertFalse(tracker.onCallbackEvent(nowElapsedMs = 8_020L, handle = 200L, linkHash = 55))

        // 4) Background handover (unregistered in onStop while on 200/55, resumes in onStart on 300/77) -> triggers handover!
        assertTrue(tracker.onCallbackRegistered(nowElapsedMs = 20_000L, newHandle = 300L, newHash = 77))

        // 5) Offline startup suppresses <250ms sticky callback and fires >=250ms transition
        val offlineTracker = NetworkHandoverTracker()
        assertFalse(offlineTracker.onCallbackRegistered(nowElapsedMs = 1_000L, newHandle = null, newHash = null))
        assertFalse(offlineTracker.onCallbackEvent(nowElapsedMs = 1_050L, handle = 400L, linkHash = null))
        val offlineLate = NetworkHandoverTracker()
        assertFalse(offlineLate.onCallbackRegistered(nowElapsedMs = 1_000L, newHandle = null, newHash = null))
        assertTrue(offlineLate.onCallbackEvent(nowElapsedMs = 1_500L, handle = 400L, linkHash = null))
    }

    @Test
    fun `SettingsTabScreen GeoIP card wraps cleanly at 320dp width and 1_3x fontScale and cursor provider skips parent recompositions`() {
        val cursorPosState = mutableStateOf(300f to 200f)
        var parentCompositionCount by mutableIntStateOf(0)
        var geoExpanded by mutableStateOf(false)

        composeRule.setContent {
            val baseDensity = LocalDensity.current
            CompositionLocalProvider(LocalDensity provides Density(baseDensity.density, fontScale = 1.3f)) {
                AppTheme(themeMode = ThemeMode.DARK, useMonet = false, enableFloatingBottomBar = true) {
                    Box(modifier = Modifier.width(320.dp).height(640.dp)) {
                        if (!geoExpanded) {
                            SideEffect { parentCompositionCount++ }
                            RadialVirtualMouseOverlay(
                                containerWidthPx = 800f,
                                containerHeightPx = 1200f,
                                leftBarWidthPx = 0f,
                                rightSidebarWidthPx = 100f,
                                showLeftMouseButtons = false,
                                showLeftTelemetry = false,
                                touchSettings = TouchSettings(),
                                expanded = true,
                                cursorUnshiftedScreenPosProvider = { cursorPosState.value },
                                onCanvasEdgeShiftChange = {},
                                onExpandedChange = {},
                                onAnyButtonPressedChange = {},
                                onPointerDragActiveChange = {},
                                onLeftBarTriggersVisibleChange = {},
                                getCursorUnliftedScreenPos = { cursorPosState.value },
                                onMoveCursorByScreenDeltaApplied = { dx, dy -> dx to dy },
                                onSendMouseButton = { _, _ -> },
                                onSendMouseWheel = { _, _ -> },
                                modifier = Modifier.fillMaxSize(),
                            )
                        } else {
                            val relayCfg = FfiRelayConfig("wss://relay.example.com:8443/v1/connect", null, "tok", null, false, null)
                            MainShell(
                                deviceId = "DEV-NARROW",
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
                                relayGeoPolicy = RelayGeoPolicyUiState(
                                    loading = false,
                                    supported = true,
                                    status = FfiRelayGeoPolicyStatus(
                                        configured = FfiGeoPolicyMode.AUTO,
                                        effective = FfiGeoPolicyMode.BLOCK_CN,
                                        vpsRegion = FfiVpsRegion.OVERSEAS,
                                        blockedCount = 128uL,
                                        cnV4Ranges = 1600uL,
                                        cnV6Ranges = 420uL,
                                    ),
                                ),
                            )
                        }
                    }
                }
            }
        }

        composeRule.waitForIdle()
        val initialCompositions = parentCompositionCount
        repeat(10) { idx ->
            cursorPosState.value = (300f + idx * 12f) to (200f + idx * 8f)
            composeRule.waitForIdle()
        }
        assertEquals(
            "Cursor position updates via provider lambda must trigger 0 outer recompositions",
            initialCompositions,
            parentCompositionCount,
        )

        geoExpanded = true
        composeRule.waitForIdle()
        composeRule.onNodeWithText("设置").performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithTag("SettingsCategory_network").performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithTag("SettingsSubPageLazyColumn").performScrollToIndex(3)
        composeRule.waitForIdle()
        composeRule.onNodeWithTag("RelayGeoPolicyCard").performScrollTo().assertIsDisplayed()
        composeRule.onNodeWithText("海外节点").performScrollTo().assertIsDisplayed()
        composeRule.onNodeWithText("仅限海外(拦CN)").performScrollTo().assertIsDisplayed()
        composeRule.onNodeWithText("仅限大陆(拦海外)").performScrollTo().assertIsDisplayed()
    }
}
