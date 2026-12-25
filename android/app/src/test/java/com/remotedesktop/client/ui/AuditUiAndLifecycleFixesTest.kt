package com.remotedesktop.client.ui

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.pm.ActivityInfo
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Paint
import android.graphics.Path
import android.net.Uri
import android.view.MotionEvent
import android.view.View
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.size
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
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
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.unit.dp
import androidx.compose.ui.zIndex
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleOwner
import androidx.lifecycle.LifecycleRegistry
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.test.core.app.ApplicationProvider
import com.remotedesktop.client.DeepLinkIntentGuard
import com.remotedesktop.client.SessionOrientationController
import com.remotedesktop.client.cursor.CursorStateModel
import com.remotedesktop.client.cursor.LocalCursorOverlayView
import com.remotedesktop.client.input.InputMode
import com.remotedesktop.client.input.TouchEngine
import com.remotedesktop.client.input.TouchFeedbackEvent
import com.remotedesktop.client.input.TouchInputDispatcher
import com.remotedesktop.client.input.TouchSettings
import com.remotedesktop.client.input.ViewportTransform
import com.remotedesktop.client.ui.theme.AppTheme
import com.remotedesktop.client.ui.theme.ThemeMode
import io.mockk.mockk
import io.mockk.verify
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import org.robolectric.shadows.ShadowLooper
import java.util.concurrent.TimeUnit
import uniffi.core_client_ffi.FfiCursorState
import uniffi.core_client_ffi.FfiDirectPathKind
import uniffi.core_client_ffi.FfiMouseButton
import uniffi.core_client_ffi.FfiRelayConfig
import uniffi.core_client_ffi.FfiSessionState
import uniffi.core_client_ffi.FfiSessionStats
import uniffi.core_client_ffi.FfiTouchPhase
import uniffi.core_client_ffi.FfiTouchPoint
import uniffi.core_client_ffi.FfiTransportKind
import uniffi.core_client_ffi.FfiTransportMode

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], qualifiers = "w800dp-h411dp-xxhdpi")
class AuditUiAndLifecycleFixesTest {

    @get:Rule
    val composeRule = createComposeRule()

    private class TestLifecycleOwner(initialState: Lifecycle.State = Lifecycle.State.STARTED) : LifecycleOwner {
        val registry = LifecycleRegistry(this).apply { currentState = initialState }
        override val lifecycle: Lifecycle get() = registry
    }

    private data class RecordedKeyEvent(
        val scancode: UShort,
        val vk: UShort,
        val pressed: Boolean,
        val modifiers: UByte,
    )

    private class RecordingKeySender : KeyEventSender {
        val keys = mutableListOf<RecordedKeyEvent>()
        val texts = mutableListOf<String>()

        override fun sendKeyEvent(scancode: UShort, vk: UShort, pressed: Boolean, modifiers: UByte) {
            keys.add(RecordedKeyEvent(scancode, vk, pressed, modifiers))
        }

        override fun sendUnicodeText(text: String) {
            texts.add(text)
        }
    }

    private fun sampleStats() = FfiSessionStats(
        ewmaRttMs = 42.0,
        lastRttMs = 44uL,
        minRttMs = 35uL,
        activeTransport = FfiTransportKind.TCP_RELAY,
        directPath = FfiDirectPathKind.NONE,
        directControlActive = false,
        rxBitrateKbps = 8000u,
        rxFps = 60.0,
        rxVideoFrames = 1200uL,
        rxBytes = 1_048_576uL,
        txBytes = 262_144uL,
        reconnectCount = 0u,
    )

    @Test
    fun `UI-01 deep link intent guard consumes once, strips data, and never replays on recreation`() {
        val cfgUri = "rp-cfg://v1/test-payload"
        val intent = Intent(Intent.ACTION_VIEW, Uri.parse(cfgUri))

        // Fresh launch captures URI AND strips intent.data so Activity recreation cannot replay it
        assertEquals(cfgUri, DeepLinkIntentGuard.consumeDeepLinkIntent(intent, isFreshCreation = true))
        assertNull("Intent data must be cleared immediately after capture", intent.data)
        assertNull("Second consumption of cleared intent must return null", DeepLinkIntentGuard.consumeDeepLinkIntent(intent, isFreshCreation = true))

        // Recreation with savedInstanceState != null (isFreshCreation = false) must NOT replay even if data present
        val restoredIntent = Intent(Intent.ACTION_VIEW, Uri.parse("rp-pair://v1/stale-pair"))
        assertNull(DeepLinkIntentGuard.consumeDeepLinkIntent(restoredIntent, isFreshCreation = false))
        assertNull("Restored stale deep link data should also be stripped", restoredIntent.data)

        // Unrelated scheme is ignored without mutating intent data
        val webIntent = Intent(Intent.ACTION_VIEW, Uri.parse("https://example.com"))
        assertNull(DeepLinkIntentGuard.consumeDeepLinkIntent(webIntent, isFreshCreation = true))
        assertNotNull(webIntent.data)
    }

    @Test
    fun `UI-01 deep link confirmation dialog requires explicit confirm and handles cancel or invalid URI cleanly`() {
        var confirmed by mutableIntStateOf(0)
        var dismissed by mutableIntStateOf(0)
        var validDialog by mutableStateOf(true)

        composeRule.setContent {
            AppTheme(themeMode = ThemeMode.LIGHT, useMonet = false, enableFloatingBottomBar = false) {
                if (validDialog) {
                    DeepLinkConfirmationDialog(
                        uri = "rp-cfg://v1/abc",
                        previewTitle = "导入 VPS 中继配置",
                        previewSummary = "中继地址: relay.example.com:8443",
                        previewKind = "relay_cfg",
                        onConfirm = { confirmed++ },
                        onDismiss = { dismissed++ },
                    )
                } else {
                    DeepLinkConfirmationDialog(
                        uri = "rp-cfg://broken",
                        previewTitle = null,
                        previewSummary = null,
                        previewKind = null,
                        onConfirm = { confirmed++ },
                        onDismiss = { dismissed++ },
                    )
                }
            }
        }

        composeRule.onNodeWithText("导入 VPS 中继配置").assertIsDisplayed()
        composeRule.onNodeWithText("中继地址: relay.example.com:8443").assertIsDisplayed()

        // Cancel must NOT trigger confirm
        composeRule.onNodeWithText("取消").performClick()
        composeRule.waitForIdle()
        assertEquals(0, confirmed)
        assertEquals(1, dismissed)

        // Confirm triggers callback
        composeRule.onNodeWithText("确认应用配置").performClick()
        composeRule.waitForIdle()
        assertEquals(1, confirmed)

        // Invalid preview exposes only Close button (no confirm action)
        validDialog = false
        composeRule.waitForIdle()
        composeRule.onNodeWithText("无法识别的外部链接").assertIsDisplayed()
        composeRule.onNodeWithText("关闭").performClick()
        composeRule.waitForIdle()
        assertEquals(1, confirmed)
        assertEquals(2, dismissed)
    }

    @Test
    fun `UI-02 session orientation controller preserves manual portrait across focus regain and resets on disconnect`() {
        val controller = SessionOrientationController()

        // Entering session with autoLandscape=true requests landscape once
        assertEquals(
            ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE,
            controller.onSessionActiveChanged(active = true, autoLandscape = true),
        )
        assertTrue(controller.sessionActive)
        assertNull(controller.userOverriddenOrientation)

        // User taps Rotate Screen while in landscape -> switches to portrait & records override
        assertEquals(
            ActivityInfo.SCREEN_ORIENTATION_PORTRAIT,
            controller.onUserToggleOrientation(isCurrentlyLandscape = true),
        )
        assertEquals(ActivityInfo.SCREEN_ORIENTATION_PORTRAIT, controller.userOverriddenOrientation)

        // Window focus regained -> only system bars should re-hide; orientation MUST NOT be overwritten!
        assertTrue(controller.shouldReapplyImmersiveSystemBarsOnFocus())
        assertNull(
            "Re-invoking onSessionActiveChanged while manually overridden must preserve portrait",
            controller.onSessionActiveChanged(active = true, autoLandscape = true),
        )

        // Exiting session resets manual override and snaps back to portrait
        assertEquals(
            ActivityInfo.SCREEN_ORIENTATION_PORTRAIT,
            controller.onSessionActiveChanged(active = false, autoLandscape = true),
        )
        assertFalse(controller.sessionActive)
        assertNull(controller.userOverriddenOrientation)

        // Entering a brand-new session applies autoLandscape again
        assertEquals(
            ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE,
            controller.onSessionActiveChanged(active = true, autoLandscape = true),
        )

        // Entering freeform/multi-window must unlock orientation (UNSPECIFIED)
        // and stop immersive system-bar re-hiding.
        assertEquals(
            ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED,
            controller.onMultiWindowModeChanged(inMultiWindow = true, autoLandscape = true),
        )
        assertFalse(controller.shouldReapplyImmersiveSystemBarsOnFocus())
        assertEquals(
            ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED,
            controller.onSessionActiveChanged(active = true, autoLandscape = true, isMultiWindow = true),
        )

        // Exiting session while still inside floating mini-window stays UNSPECIFIED
        assertEquals(
            ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED,
            controller.onSessionActiveChanged(active = false, autoLandscape = true, isMultiWindow = true),
        )
        // Leaving mini-window back to fullscreen while on MainShell snaps to portrait
        assertEquals(
            ActivityInfo.SCREEN_ORIENTATION_PORTRAIT,
            controller.onMultiWindowModeChanged(inMultiWindow = false, autoLandscape = true),
        )
        // Entering a new session inside floating mini-window stays UNSPECIFIED
        assertEquals(
            ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED,
            controller.onSessionActiveChanged(active = true, autoLandscape = true, isMultiWindow = true),
        )
        assertFalse(controller.shouldReapplyImmersiveSystemBarsOnFocus())

        // Manual orientation toggle inside floating mini-window records override for fullscreen return
        assertEquals(
            ActivityInfo.SCREEN_ORIENTATION_PORTRAIT,
            controller.onUserToggleOrientation(isCurrentlyLandscape = true),
        )
        assertEquals(
            ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED,
            controller.onSessionActiveChanged(active = true, autoLandscape = true, isMultiWindow = true),
        )
        assertEquals(
            ActivityInfo.SCREEN_ORIENTATION_PORTRAIT,
            controller.onMultiWindowModeChanged(inMultiWindow = false, autoLandscape = true),
        )
        assertTrue(controller.shouldReapplyImmersiveSystemBarsOnFocus())

        // Active session with autoLandscape=false uses UNSPECIFIED so physical rotation works
        assertEquals(
            ActivityInfo.SCREEN_ORIENTATION_PORTRAIT,
            controller.onSessionActiveChanged(active = false, autoLandscape = false, isMultiWindow = false),
        )
        assertEquals(
            ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED,
            controller.onSessionActiveChanged(active = true, autoLandscape = false, isMultiWindow = false),
        )

        // Exit and re-enter fullscreen, then enter/leave multi-window without override -> landscape restored
        assertEquals(
            ActivityInfo.SCREEN_ORIENTATION_PORTRAIT,
            controller.onSessionActiveChanged(active = false, autoLandscape = true, isMultiWindow = false),
        )
        assertEquals(
            ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE,
            controller.onSessionActiveChanged(active = true, autoLandscape = true, isMultiWindow = false),
        )
        assertEquals(
            ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED,
            controller.onMultiWindowModeChanged(inMultiWindow = true, autoLandscape = true),
        )
        assertEquals(
            ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE,
            controller.onMultiWindowModeChanged(inMultiWindow = false, autoLandscape = true),
        )
        assertTrue(controller.shouldReapplyImmersiveSystemBarsOnFocus())
    }

    @Test
    fun `compact floating session window detection handles phone mini-window vs fullscreen vs large split`() {
        assertFalse(isCompactFloatingSessionWindow(840.dp, 390.dp, isMultiWindow = false))
        assertFalse(isCompactFloatingSessionWindow(390.dp, 840.dp, isMultiWindow = false))
        assertTrue(isCompactFloatingSessionWindow(360.dp, 260.dp, isMultiWindow = true))
        assertTrue(isCompactFloatingSessionWindow(280.dp, 480.dp, isMultiWindow = true))
        assertTrue(isCompactFloatingSessionWindow(260.dp, 460.dp, isMultiWindow = false))
        assertFalse(isCompactFloatingSessionWindow(600.dp, 420.dp, isMultiWindow = true))
    }

    @Test
    fun `UI-03 widened permanent right sidebar clears FloatingOrb from VirtualMouseToggle so clicking virtual mouse works`() {
        assertEquals(60.dp, computeRightOverlayReservedEndDp(sidebarVisible = false, safeEndDp = 24.dp))
        assertEquals(58.dp, computeRightOverlayReservedEndDp(sidebarVisible = true, safeEndDp = 24.dp))
        assertEquals(72.dp, computeRightOverlayReservedEndDp(sidebarVisible = true, safeEndDp = 38.dp, rightBlackBarDp = 72.dp))

        var drawerExpanded by mutableStateOf(false)
        var virtualMouseExpanded by mutableStateOf(false)
        var containerW by mutableStateOf(0f)
        var containerH by mutableStateOf(0f)
        val safeInsets = SafeEdgeInsets(end = 12.dp)

        composeRule.setContent {
            val rightReservedDp = computeRightOverlayReservedEndDp(sidebarVisible = true, safeEndDp = safeInsets.end)
            val rightReservedPx = with(composeRule.density) { rightReservedDp.toPx() }
            AppTheme(themeMode = ThemeMode.DARK, useMonet = false, enableFloatingBottomBar = false) {
                Box(
                    modifier = Modifier
                        .size(width = 800.dp, height = 400.dp)
                        .onSizeChanged {
                            containerW = it.width.toFloat()
                            containerH = it.height.toFloat()
                        },
                ) {
                    RadialVirtualMouseOverlay(
                        containerWidthPx = containerW,
                        containerHeightPx = containerH,
                        leftBarWidthPx = 120f,
                        rightSidebarWidthPx = rightReservedPx,
                        safeInsets = safeInsets,
                        showLeftMouseButtons = true,
                        showLeftTelemetry = false,
                        touchSettings = TouchSettings(),
                        expanded = virtualMouseExpanded,
                        cursorUnshiftedScreenPos = (containerW * 0.5f) to (containerH * 0.5f),
                        onCanvasEdgeShiftChange = {},
                        onExpandedChange = { virtualMouseExpanded = it },
                        onAnyButtonPressedChange = {},
                        onPointerDragActiveChange = {},
                        onLeftBarTriggersVisibleChange = {},
                        getCursorUnliftedScreenPos = { (containerW * 0.5f) to (containerH * 0.5f) },
                        onMoveCursorByScreenDeltaApplied = { dx, dy -> dx to dy },
                        onSendMouseButton = { _, _ -> },
                        onSendMouseWheel = { _, _ -> },
                        modifier = Modifier
                            .fillMaxSize()
                            .zIndex(5f),
                    )
                    FloatingOrbAndControls(
                        sessionState = FfiSessionState.Connected(FfiTransportKind.TCP_RELAY),
                        stats = sampleStats(),
                        safeInsets = safeInsets,
                        inputMode = InputMode.DIRECT_TOUCH,
                        touchSettings = TouchSettings(),
                        zoomScale = 1.0f,
                        transportMode = FfiTransportMode.TCP_RELAY,
                        isLandscape = true,
                        showConnectionHud = false,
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
                        keySender = RecordingKeySender(),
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
                        onRightDrawerExpandedChange = { drawerExpanded = it },
                        modifier = Modifier
                            .fillMaxSize()
                            .zIndex(7f),
                    )
                }
            }
        }
        composeRule.waitForIdle()

        val toggleBounds = composeRule.onNodeWithContentDescription("VirtualMouseToggle")
            .assertIsDisplayed()
            .fetchSemanticsNode().boundsInRoot
        val orbBounds = composeRule.onNodeWithContentDescription("FloatingOrb")
            .assertIsDisplayed()
            .fetchSemanticsNode().boundsInRoot

        assertTrue(
            "VirtualMouseToggle (${toggleBounds.right}) must sit strictly left of RightRemoteSidebar (${orbBounds.left})",
            toggleBounds.right <= orbBounds.left + 0.5f,
        )

        // Clicking VirtualMouseToggle expands the virtual mouse without being intercepted by FloatingOrb
        composeRule.onNodeWithContentDescription("VirtualMouseToggle").performClick()
        composeRule.waitForIdle()
        assertTrue("VirtualMouseToggle click must expand wheel", virtualMouseExpanded)
        assertFalse("VirtualMouseToggle click must not open drawer", drawerExpanded)

        // Clicking FloatingOrb opens the control drawer cleanly
        composeRule.onNodeWithContentDescription("FloatingOrb").performClick()
        composeRule.waitForIdle()
        assertTrue("FloatingOrb click must open drawer", drawerExpanded)
    }

    @Test
    fun `UI-05 and UI-06 default resolution follows host 0x0 and drawer renders stream summary cleanly under light theme`() {
        val defaultPanel = ControlPanelUiState()
        assertEquals(0, defaultPanel.selectedWidth)
        assertEquals(0, defaultPanel.selectedHeight)
        assertEquals("跟随 (2560×1440)", formatDrawerResolutionSummary(defaultPanel, 2560, 1440))

        // Toggling privacy screen or FPS on default panel MUST send 0x0 (never force 1920x1080!)
        val privacyCfg = buildDisplayConfig(defaultPanel.copy(privacyScreen = true, selectedFps = 120))
        assertEquals(0.toUShort(), privacyCfg.targetWidth)
        assertEquals(0.toUShort(), privacyCfg.targetHeight)
        assertEquals(120.toUByte(), privacyCfg.fps)
        assertTrue(privacyCfg.privacyScreen)

        // Explicitly choosing 1080p sends 1920x1080
        val explicit1080 = buildDisplayConfig(defaultPanel.copy(selectedWidth = 1920, selectedHeight = 1080))
        assertEquals(1920.toUShort(), explicit1080.targetWidth)
        assertEquals(1080.toUShort(), explicit1080.targetHeight)
        assertEquals("1920×1080", formatDrawerResolutionSummary(defaultPanel.copy(selectedWidth = 1920, selectedHeight = 1080), 2560, 1440))

        // Compose check: drawer renders dark-styled FilterChips cleanly even if outer theme is LIGHT
        val sentConfigs = mutableListOf<uniffi.core_client_ffi.FfiDisplayConfig>()
        var panelState by mutableStateOf(ControlPanelUiState())
        composeRule.setContent {
            AppTheme(themeMode = ThemeMode.LIGHT, useMonet = false, enableFloatingBottomBar = false) {
                Box(modifier = Modifier.size(width = 800.dp, height = 400.dp)) {
                    FloatingOrbAndControls(
                        sessionState = FfiSessionState.Connected(FfiTransportKind.TCP_RELAY),
                        stats = sampleStats(),
                        inputMode = InputMode.TRACKPAD,
                        touchSettings = TouchSettings(),
                        zoomScale = 1.0f,
                        transportMode = FfiTransportMode.TCP_RELAY,
                        isLandscape = true,
                        showConnectionHud = false,
                        onToggleShowConnectionHud = {},
                        showVirtualMouseWheel = false,
                        onToggleVirtualMouseWheel = {},
                        showLeftMouseButtons = false,
                        onToggleLeftMouseButtons = {},
                        sidebarVisible = true,
                        onToggleSidebarVisible = {},
                        keyboardBarVisible = false,
                        bannerText = null,
                        panelUiState = panelState,
                        onPanelUiStateChange = { panelState = it },
                        keySender = RecordingKeySender(),
                        onToggleInputMode = {},
                        onUpdateTouchSettings = {},
                        onToggleKeyboardBar = {},
                        onToggleOrientation = {},
                        onResetZoom = {},
                        onSendQualityConfig = {},
                        onSendDisplayConfig = { sentConfigs.add(it) },
                        onSetTransportMode = {},
                        onPushClipboard = {},
                        onRequestIdr = {},
                        onDisconnect = {},
                        drawerExpandedOverride = true,
                        videoWidth = 2560,
                        videoHeight = 1440,
                    )
                }
            }
        }
        composeRule.waitForIdle()
        composeRule.onNodeWithText("跟随 (2560×1440) · 60帧 · 15M").performScrollTo().assertIsDisplayed()
        composeRule.onNodeWithText("防窥黑屏").performScrollTo().performClick()
        composeRule.waitForIdle()
        assertEquals(1, sentConfigs.size)
        assertEquals(0.toUShort(), sentConfigs.last().targetWidth)
        assertEquals(0.toUShort(), sentConfigs.last().targetHeight)
        assertTrue(sentConfigs.last().privacyScreen)
    }

    @Test
    fun `UI-07 floating keyboard bar releases sticky modifiers on ON_PAUSE and updates activeMaskFlow`() {
        val sender = RecordingKeySender()
        val tracker = StickyModifierTracker(sender)
        val lifecycleOwner = TestLifecycleOwner(Lifecycle.State.RESUMED)

        composeRule.setContent {
            CompositionLocalProvider(LocalLifecycleOwner provides lifecycleOwner) {
                AppTheme(themeMode = ThemeMode.DARK, useMonet = false, enableFloatingBottomBar = false) {
                    FloatingKeyboardBar(
                        keySender = sender,
                        directCommitEnabled = true,
                        onClose = {},
                        stickyModifierTracker = tracker,
                    )
                }
            }
        }
        composeRule.waitForIdle()

        // Tap Ctrl chip -> sends LCTRL DOWN and sets activeMaskFlow
        composeRule.onNodeWithText("Ctrl").performClick()
        composeRule.waitForIdle()
        assertTrue(tracker.isActive(ShortcutCatalog.LCTRL))
        assertEquals(ShortcutCatalog.MOD_CTRL, tracker.activeMaskFlow.value)

        // App pauses (Home / lock screen / split-screen focus loss) -> releases LCTRL UP automatically!
        composeRule.runOnIdle {
            lifecycleOwner.registry.handleLifecycleEvent(Lifecycle.Event.ON_PAUSE)
        }
        composeRule.waitForIdle()

        assertFalse("ON_PAUSE must release all sticky modifiers", tracker.hasAnyActive())
        assertEquals(0.toUByte(), tracker.activeMaskFlow.value)
        assertTrue(
            "Host must receive LCTRL UP on ON_PAUSE",
            sender.keys.any { it.scancode == ShortcutCatalog.LCTRL.scancode && !it.pressed },
        )
    }

    @Test
    fun `UI-08 main shell polling pauses when lifecycle stops and resumes on STARTED`() {
        val lifecycleOwner = TestLifecycleOwner(Lifecycle.State.STARTED)
        var refreshCount by mutableIntStateOf(0)
        val relayCfg = FfiRelayConfig(
            wssUrl = "wss://relay.example.com:8443/ws",
            quicAddr = null,
            relayToken = "tok",
            tlsSha256 = null,
            allowInsecureLocal = false,
            noisePub = null,
        )

        composeRule.setContent {
            CompositionLocalProvider(LocalLifecycleOwner provides lifecycleOwner) {
                AppTheme(themeMode = ThemeMode.DARK, useMonet = false, enableFloatingBottomBar = false) {
                    MainShell(
                        deviceId = "DEV-01",
                        sessionState = FfiSessionState.Disconnected,
                        transportMode = FfiTransportMode.AUTO,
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
                        onRefreshOnlineHosts = { refreshCount++ },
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
        }
        composeRule.waitForIdle()
        assertEquals("Initial STARTED state should trigger 1 refresh", 1, refreshCount)

        // Move lifecycle below STARTED (app backgrounded / screen locked)
        composeRule.runOnIdle {
            lifecycleOwner.registry.currentState = Lifecycle.State.CREATED
        }
        composeRule.waitForIdle()
        val countWhenStopped = refreshCount

        // Advance past multiple 12s intervals while stopped -> ZERO polls allowed!
        composeRule.mainClock.advanceTimeBy(30_000L)
        ShadowLooper.idleMainLooper(30, TimeUnit.SECONDS)
        composeRule.waitForIdle()
        assertEquals("Backgrounded MainShell must NOT poll online hosts", countWhenStopped, refreshCount)

        // Return to foreground (STARTED) -> polling resumes immediately
        composeRule.runOnIdle {
            lifecycleOwner.registry.currentState = Lifecycle.State.STARTED
        }
        ShadowLooper.idleMainLooper()
        composeRule.waitForIdle()
        assertTrue("Returning to STARTED must resume online-host refresh", refreshCount > countWhenStopped)

        composeRule.runOnIdle {
            lifecycleOwner.registry.currentState = Lifecycle.State.DESTROYED
        }
    }

    @Test
    fun `INP-02 sticky modifiers use Ascii no-autocorrect options, consume composing single chars, and sync Row-1 shortcuts`() {
        val activeOpts = StickyKeyboardCoordinator.keyboardOptionsFor(stickyActive = true)
        assertEquals(KeyboardType.Ascii, activeOpts.keyboardType)
        assertEquals(false, activeOpts.autoCorrectEnabled)

        val idleOpts = StickyKeyboardCoordinator.keyboardOptionsFor(stickyActive = false)
        assertEquals(KeyboardType.Unspecified, idleOpts.keyboardType)

        val sender = RecordingKeySender()
        val sticky = StickyModifierTracker(sender)
        val shortcuts = ShortcutPressTracker(sender)

        // 1) Composing single letter 'f' with Ctrl latched MUST fire Ctrl+F immediately even when hasComposition=true!
        sticky.toggle(ShortcutCatalog.LCTRL)
        assertTrue(
            StickyKeyboardCoordinator.tryHandleValueChange(
                updatedText = "${DirectImeSentinel.TEXT}f",
                hasComposition = true,
                stickyTracker = sticky,
            )
        )
        assertFalse(sticky.hasAnyActive())
        assertEquals(0.toUByte(), sticky.activeMaskFlow.value)
        assertTrue(sender.keys.any { it.vk == 0x46u.toUShort() && it.pressed && it.modifiers == ShortcutCatalog.MOD_CTRL })
        assertTrue(sender.keys.last().scancode == ShortcutCatalog.LCTRL.scancode && !sender.keys.last().pressed)

        // 2) Single letter with trailing space auto-commit ("r ") with Win latched consumes Win+R cleanly
        sender.keys.clear()
        sticky.toggle(ShortcutCatalog.LWIN)
        StickyKeyboardCoordinator.commitTextOrCombo("r ", sticky, sender)
        assertFalse(sticky.hasAnyActive())
        assertTrue(sender.texts.isEmpty())
        assertTrue(sender.keys.any { it.vk == 0x52u.toUShort() && it.pressed && it.modifiers == ShortcutCatalog.MOD_WIN })

        // 3) Multi-character paste while Ctrl latched releases Ctrl BEFORE sending Unicode text
        sender.keys.clear()
        sender.texts.clear()
        sticky.toggle(ShortcutCatalog.LCTRL)
        StickyKeyboardCoordinator.commitTextOrCombo("hello", sticky, sender)
        assertFalse(sticky.hasAnyActive())
        assertTrue(sender.keys.any { it.scancode == ShortcutCatalog.LCTRL.scancode && !it.pressed })
        assertEquals(listOf("hello"), sender.texts)

        // 4) Clicking Row-1 shortcut with built-in modifiers (Ctrl+C) while Ctrl is latched releases sticky tracker first
        sender.keys.clear()
        sticky.toggle(ShortcutCatalog.LCTRL)
        val ctrlC = ShortcutCatalog.keyboardStripShortcuts.first { it.id == "ctrl_c" }
        StickyKeyboardCoordinator.triggerRowShortcut(ctrlC, sticky, shortcuts)
        assertFalse("Sticky tracker must clear after Row-1 modified shortcut click", sticky.hasAnyActive())
        assertEquals(0.toUByte(), sticky.activeMaskFlow.value)
        assertTrue(sender.keys.any { it.vk == 0x43u.toUShort() && it.pressed })
        assertFalse("Final event must release modifier cleanly", sender.keys.last().pressed)
    }

    @Test
    fun `INP-03 direct IME sentinel locks empty cursor to index 1 and suppresses backspace on preedit clear`() {
        // Cursor tapped before leading \u200B -> resets selection to TextRange(1)
        val beforeSentinel = TextFieldValue(DirectImeSentinel.TEXT, selection = TextRange(0), composition = null)
        val normalized = DirectImeSentinel.normalizeKeepComposing(beforeSentinel)
        assertEquals(DirectImeSentinel.TEXT, normalized.text)
        assertEquals(TextRange(1), normalized.selection)

        // Clearing pinyin preedit ("\u200Bni" -> "") must NOT emit spurious Backspace!
        assertEquals(
            DirectImeAction.KeepComposing,
            DirectImeSentinel.processChange(
                previousText = "${DirectImeSentinel.TEXT}ni",
                updatedText = "",
                hasComposition = false,
            ),
        )

        // Backspace on genuinely empty field ("\u200B" -> "") STILL emits Backspace!
        assertEquals(
            DirectImeAction.Backspace,
            DirectImeSentinel.processChange(
                previousText = DirectImeSentinel.TEXT,
                updatedText = "",
                hasComposition = false,
            ),
        )
    }

    @Test
    fun `INP-04 Android 13+ MotionEvent ACTION_POINTER_UP with FLAG_CANCELED cancels only palm pointer`() {
        val touchBatches = mutableListOf<List<FfiTouchPoint>>()
        val absMoves = mutableListOf<Pair<UShort, UShort>>()
        val clicks = mutableListOf<FfiMouseButton>()
        var normX = 0.5f
        var normY = 0.5f

        val engine = TouchEngine(
            dispatcher = object : TouchInputDispatcher {
                override fun sendMouseMoveRel(dx: Int, dy: Int) = Unit
                override fun sendMouseMoveAbs(x: UShort, y: UShort) { absMoves.add(x to y) }
                override fun sendMouseButton(button: FfiMouseButton, pressed: Boolean) {
                    if (pressed) clicks.add(button)
                }
                override fun sendMouseWheel(dx: Short, dy: Short) = Unit
                override fun sendTouchEvent(points: List<FfiTouchPoint>) { touchBatches.add(points) }
                override fun onLocalCursorDelta(dxNorm: Float, dyNorm: Float) = Unit
                override fun onLocalCursorAbs(x: Float, y: Float) { normX = x; normY = y }
                override fun getLocalCursorNormalized(): Pair<Float, Float> = normX to normY
                override fun onViewportTransformChanged(transform: ViewportTransform) = Unit
                override fun onTouchFeedback(event: TouchFeedbackEvent) = Unit
            },
            initialTransform = ViewportTransform(1000f, 500f, 1920f, 1080f),
            touchSlopPx = 20f,
            density = 2f,
        )

        val pProps = arrayOf(
            MotionEvent.PointerProperties().apply { id = 0; toolType = MotionEvent.TOOL_TYPE_FINGER },
            MotionEvent.PointerProperties().apply { id = 1; toolType = MotionEvent.TOOL_TYPE_FINGER },
        )
        val pCoords = arrayOf(
            MotionEvent.PointerCoords().apply { x = 300f; y = 250f },
            MotionEvent.PointerCoords().apply { x = 900f; y = 450f },
        )

        // 1) DIRECT_TOUCH mode
        engine.setInputMode(InputMode.DIRECT_TOUCH)
        val dtDown = MotionEvent.obtain(10L, 10L, MotionEvent.ACTION_DOWN, 1, pProps, pCoords, 0, 0, 1f, 1f, 0, 0, 0, 0)
        val dtPtrDown = MotionEvent.obtain(10L, 20L, MotionEvent.ACTION_POINTER_DOWN or (1 shl 8), 2, pProps, pCoords, 0, 0, 1f, 1f, 0, 0, 0, 0)
        val dtPalmCancel = MotionEvent.obtain(10L, 30L, MotionEvent.ACTION_POINTER_UP or (1 shl 8), 2, pProps, pCoords, 0, 0, 1f, 1f, 0, 0, 0, MotionEvent.FLAG_CANCELED)
        engine.onAndroidMotionEvent(dtDown)
        engine.onAndroidMotionEvent(dtPtrDown)
        touchBatches.clear()
        engine.onAndroidMotionEvent(dtPalmCancel)
        assertEquals(FfiTouchPhase.MOVE, touchBatches.last().first { it.id == 0u }.phase)
        assertEquals(FfiTouchPhase.CANCEL, touchBatches.last().first { it.id == 1u }.phase)
        dtDown.recycle(); dtPtrDown.recycle(); dtPalmCancel.recycle()

        // 2) TRACKPAD mode: after palm FLAG_CANCELED, finger 0 still moves cursor cleanly
        engine.setInputMode(InputMode.TRACKPAD)
        val tpDown = MotionEvent.obtain(100L, 100L, MotionEvent.ACTION_DOWN, 1, pProps, pCoords, 0, 0, 1f, 1f, 0, 0, 0, 0)
        val tpPtrDown = MotionEvent.obtain(100L, 110L, MotionEvent.ACTION_POINTER_DOWN or (1 shl 8), 2, pProps, pCoords, 0, 0, 1f, 1f, 0, 0, 0, 0)
        val tpPalmCancel = MotionEvent.obtain(100L, 120L, MotionEvent.ACTION_POINTER_UP or (1 shl 8), 2, pProps, pCoords, 0, 0, 1f, 1f, 0, 0, 0, MotionEvent.FLAG_CANCELED)
        val p0Moved = arrayOf(MotionEvent.PointerCoords().apply { x = 420f; y = 260f })
        val tpMoveAfter = MotionEvent.obtain(100L, 136L, MotionEvent.ACTION_MOVE, 1, arrayOf(pProps[0]), p0Moved, 0, 0, 1f, 1f, 0, 0, 0, 0)
        clicks.clear()
        absMoves.clear()
        engine.onAndroidMotionEvent(tpDown)
        engine.onAndroidMotionEvent(tpPtrDown)
        engine.onAndroidMotionEvent(tpPalmCancel)
        engine.onAndroidMotionEvent(tpMoveAfter)
        assertTrue("Palm FLAG_CANCELED must not emit click", clicks.isEmpty())
        assertTrue("Remaining finger must keep moving cursor after palm FLAG_CANCELED", absMoves.isNotEmpty())
        tpDown.recycle(); tpPtrDown.recycle(); tpPalmCancel.recycle(); tpMoveAfter.recycle()
    }

    @Test
    fun `INP-07 cursor model and local cursor overlay stay hidden when visible is false`() {
        val model = CursorStateModel()
        val ctx = ApplicationProvider.getApplicationContext<Context>()
        val overlay = LocalCursorOverlayView(ctx, model) { ViewportTransform(1000f, 500f, 1920f, 1080f) }
        overlay.measure(
            View.MeasureSpec.makeMeasureSpec(1000, View.MeasureSpec.EXACTLY),
            View.MeasureSpec.makeMeasureSpec(500, View.MeasureSpec.EXACTLY),
        )
        overlay.layout(0, 0, 1000, 500)

        // Positive check: visible=true draws fallback vector pointer
        val visibleCanvas = mockk<Canvas>(relaxed = true)
        overlay.draw(visibleCanvas)
        verify(atLeast = 1) { visibleCanvas.drawPath(any<Path>(), any<Paint>()) }

        // Host hides cursor -> snapshot.visible becomes false
        model.onCursorState(FfiCursorState(visible = false, x = 32768u, y = 32768u, cursorHash = 0uL))
        assertFalse(model.snapshot().visible)

        // Local absolute trackpad move must NOT resurrect a host-hidden cursor
        model.applyLocalAbsolute(0.6f, 0.4f)
        assertFalse("applyLocalAbsolute must respect visible=false from host", model.snapshot().visible)

        // LocalCursorOverlayView must draw nothing when snapshot.visible == false
        val hiddenCanvas = mockk<Canvas>(relaxed = true)
        overlay.draw(hiddenCanvas)
        verify(exactly = 0) { hiddenCanvas.drawPath(any<Path>(), any<Paint>()) }
        verify(exactly = 0) { hiddenCanvas.drawBitmap(any<Bitmap>(), any<Float>(), any<Float>(), any<Paint>()) }

        // New session reset restores visible = true
        model.resetForNewSession()
        assertTrue(model.snapshot().visible)
    }

    @Test
    fun `INP-08 clipboard anti-loop guard supports A-B-A cycle and AndroidClipboardBridge handles URI items safely`() {
        val guard = ClipboardAntiLoopGuard()

        // Phone copies "A" -> Host sends "B" -> Phone copies "A" again -> MUST NOT be dropped!
        assertNotNull(guard.prepareOutboundClipboard("A"))
        assertTrue(guard.onInboundClipboard(10uL, "B"))
        assertNull("Echo of inbound B must be suppressed", guard.prepareOutboundClipboard("B"))
        assertNotNull("Re-copying A after B must be synced again", guard.prepareOutboundClipboard("A"))

        // Reverse: Host sends "B" again after phone sent "A" -> MUST be accepted!
        assertTrue(guard.onInboundClipboard(10uL, "B"))
        assertFalse("Duplicate inbound B must be suppressed", guard.onInboundClipboard(11uL, "B"))

        // AndroidClipboardBridge URI item safety + accurate Boolean return value
        val ctx = ApplicationProvider.getApplicationContext<Context>()
        val cm = ctx.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        val sent = mutableListOf<String>()
        var connected = false
        val bridge = AndroidClipboardBridge(
            context = ctx,
            canSend = { connected },
        ) { _, text -> sent.add(text) }

        cm.setPrimaryClip(ClipData.newPlainText("test", "hello"))
        assertFalse("Disconnected push must return false without poisoning hash", bridge.pushLocalClipboardIfChanged())
        assertTrue(sent.isEmpty())

        connected = true
        assertTrue("Connected push with new text must return true", bridge.pushLocalClipboardIfChanged())
        assertEquals(listOf("hello"), sent)
        assertFalse("Duplicate push of unchanged text must return false", bridge.pushLocalClipboardIfChanged())

        // URI clipboard items invoke context.getContentResolver() inside coerceToText(appContext):
        // - Web URI coerces cleanly to its URL text and sends (previously threw NPE with coerceToText(null))
        val webUri = "https://example.com/path"
        cm.setPrimaryClip(ClipData.newRawUri("uri", Uri.parse(webUri)))
        assertTrue("Web URI item should coerce cleanly with appContext and send", bridge.pushLocalClipboardIfChanged())
        assertEquals(webUri, sent.last())

        // - Unreadable content:// URI coerces to empty text on API 30+ and returns false cleanly without crashing
        val unreadableContentUri = "content://com.remotedesktop.client.test/item/1"
        cm.setPrimaryClip(ClipData.newRawUri("uri", Uri.parse(unreadableContentUri)))
        assertFalse("Unreadable content URI should return false without sending empty text", bridge.pushLocalClipboardIfChanged())
        assertEquals(webUri, sent.last())
    }
}
