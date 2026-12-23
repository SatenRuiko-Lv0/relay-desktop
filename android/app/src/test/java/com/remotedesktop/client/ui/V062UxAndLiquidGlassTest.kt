package com.remotedesktop.client.ui

import android.content.Context
import android.os.SystemClock
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.View
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.size
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.ExperimentalComposeUiApi
import androidx.compose.ui.Modifier
import androidx.compose.ui.input.pointer.pointerInteropFilter
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.zIndex
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.assertIsEnabled
import androidx.compose.ui.test.assertIsNotEnabled
import androidx.compose.ui.test.getUnclippedBoundsInRoot
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onAllNodesWithTag
import androidx.compose.ui.test.onAllNodesWithText
import androidx.compose.ui.test.onNodeWithContentDescription
import androidx.compose.ui.test.onNodeWithTag
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performScrollTo
import androidx.compose.ui.test.performTextInput
import androidx.compose.ui.test.performTouchInput
import androidx.compose.ui.test.swipeUp
import androidx.compose.ui.unit.dp
import androidx.test.core.app.ApplicationProvider
import com.remotedesktop.client.bridge.RustBridge
import com.remotedesktop.client.bridge.SessionControllerFactory
import com.remotedesktop.client.input.InputMode
import com.remotedesktop.client.input.PointerSample
import com.remotedesktop.client.input.TouchActionType
import com.remotedesktop.client.input.TouchEngine
import com.remotedesktop.client.input.TouchFeedbackEvent
import com.remotedesktop.client.input.TouchFrame
import com.remotedesktop.client.input.TouchInputDispatcher
import com.remotedesktop.client.input.TouchSettings
import com.remotedesktop.client.input.ViewportTransform
import com.remotedesktop.client.ui.theme.AppTheme
import com.remotedesktop.client.ui.theme.ThemeMode
import io.mockk.every
import io.mockk.mockk
import io.mockk.verify
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.StandardTestDispatcher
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
import uniffi.core_client_ffi.FfiHostLockState
import uniffi.core_client_ffi.FfiMouseButton
import uniffi.core_client_ffi.FfiSessionState
import uniffi.core_client_ffi.FfiSessionStats
import uniffi.core_client_ffi.FfiSystemAction
import uniffi.core_client_ffi.FfiTouchPoint
import uniffi.core_client_ffi.FfiTransportKind
import uniffi.core_client_ffi.FfiTransportMode
import uniffi.core_client_ffi.SessionControllerInterface

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], qualifiers = "w891dp-h411dp-xxhdpi")
class V062UxAndLiquidGlassTest {

    @get:Rule
    val composeRule = createComposeRule()

    private class RecordingKeySender : KeyEventSender {
        data class Evt(val scancode: UShort, val vk: UShort, val pressed: Boolean, val mods: UByte)

        val keys = mutableListOf<Evt>()
        val texts = mutableListOf<String>()

        override fun sendKeyEvent(scancode: UShort, vk: UShort, pressed: Boolean, modifiers: UByte) {
            keys.add(Evt(scancode, vk, pressed, modifiers))
        }

        override fun sendUnicodeText(text: String) {
            texts.add(text)
        }
    }

    private fun sampleStats() = FfiSessionStats(
        ewmaRttMs = 48.0,
        lastRttMs = 50uL,
        minRttMs = 42uL,
        activeTransport = FfiTransportKind.TCP_RELAY,
        directPath = FfiDirectPathKind.NONE,
        directControlActive = false,
        rxBitrateKbps = 8000u,
        rxFps = 60.0,
        rxVideoFrames = 1200uL,
        rxBytes = 2_097_152uL,
        txBytes = 524_288uL,
        reconnectCount = 0u,
    )

    @Test
    fun `direct native IME handles empty backspace, hold-delete, Chinese composing delete, commit, Enter, Back, and sticky combos`() {
        val ctx = ApplicationProvider.getApplicationContext<Context>()
        val sender = RecordingKeySender()
        val sticky = StickyModifierTracker(sender)
        var dismissed = 0
        val ic = RemoteDirectInputConnection(
            targetView = View(ctx),
            keySender = sender,
            stickyModifierTracker = sticky,
            onDismissRequested = { dismissed++ },
        )

        // 1) Empty buffer deleteSurroundingText(1, 0) & code-points variant both send Windows VK_BACK
        ic.deleteSurroundingText(1, 0)
        ic.deleteSurroundingTextInCodePoints(1, 0)
        val backDowns = sender.keys.count { it.vk == 0x08u.toUShort() && it.pressed }
        val backUps = sender.keys.count { it.vk == 0x08u.toUShort() && !it.pressed }
        assertEquals(2, backDowns)
        assertEquals(2, backUps)

        // 2) Hold-delete batch forwards multiple backspaces cleanly
        sender.keys.clear()
        ic.deleteSurroundingText(4, 0)
        assertEquals(4, sender.keys.count { it.vk == 0x08u.toUShort() && it.pressed })

        // 3) Active Chinese Pinyin composing span deletes locally WITHOUT sending premature host Backspace!
        sender.keys.clear()
        ic.setComposingText("nihao", 1)
        ic.deleteSurroundingText(1, 0)
        assertTrue("Deleting inside Pinyin preedit must NOT send host Backspace", sender.keys.isEmpty())

        // 4) Committing Chinese text emits unicode cleanly and restores sentinel so next Backspace works!
        ic.commitText("你好", 1)
        assertEquals(listOf("你好"), sender.texts)
        ic.sendKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_DEL))
        assertEquals(1, sender.keys.count { it.vk == 0x08u.toUShort() && it.pressed })

        // 5) Enter sends VK_RETURN, Back UP triggers dismiss callback
        sender.keys.clear()
        ic.sendKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_ENTER))
        assertEquals(1, sender.keys.count { it.vk == 0x0Du.toUShort() && it.pressed })
        ic.sendKeyEvent(KeyEvent(KeyEvent.ACTION_UP, KeyEvent.KEYCODE_BACK))
        assertEquals(1, dismissed)

        // 6) Sticky Ctrl + commitText("c") fires Ctrl+C combo cleanly instead of plain unicode
        sender.keys.clear()
        sender.texts.clear()
        sticky.toggle(ShortcutCatalog.LCTRL)
        ic.commitText("c", 1)
        assertTrue(sender.texts.isEmpty())
        assertTrue(sender.keys.any { it.vk == 0x43u.toUShort() && it.pressed && it.mods == ShortcutCatalog.MOD_CTRL })
        assertFalse(sticky.hasAnyActive())
    }

    @Test
    fun `secure unlock credential store saves, reloads, overwrites, clears, and rejects invalid inputs`() {
        val ctx = ApplicationProvider.getApplicationContext<Context>()
        val store = SecureUnlockCredentialStore(ctx)
        store.clearAll()

        assertFalse(store.hasCredential("room-alpha"))
        assertNull(store.loadCredential("room-alpha"))
        assertFalse(store.saveCredential("", "1234"))
        assertFalse(store.saveCredential("room-alpha", ""))
        assertFalse(store.saveCredential("room-alpha", "x".repeat(129)))

        assertTrue(store.saveCredential("room-alpha", "MyWinPass!42"))
        assertTrue(store.hasCredential("room-alpha"))
        assertEquals("MyWinPass!42", store.loadCredential("room-alpha"))
        assertEquals(1, store.savedHostCount())

        // Overwrite works cleanly
        assertTrue(store.saveCredential("room-alpha", "654321"))
        assertEquals("654321", store.loadCredential("room-alpha"))

        // Second host tracked independently
        assertTrue(store.saveCredential("room-beta", "beta-pin"))
        assertEquals(2, store.savedHostCount())
        store.clearCredential("room-alpha")
        assertFalse(store.hasCredential("room-alpha"))
        assertEquals("beta-pin", store.loadCredential("room-beta"))

        store.clearAll()
        assertEquals(0, store.savedHostCount())
        assertNull(store.loadCredential("room-beta"))
    }

    @Test
    fun `touch engine explicit zoomEnabled toggle gates pinch zoom in both DIRECT_TOUCH and TRACKPAD and resets to 1x on disable`() {
        val touchBatches = mutableListOf<List<FfiTouchPoint>>()
        val engine = TouchEngine(
            dispatcher = object : TouchInputDispatcher {
                override fun sendMouseMoveRel(dx: Int, dy: Int) = Unit
                override fun sendMouseMoveAbs(x: UShort, y: UShort) = Unit
                override fun sendMouseButton(button: FfiMouseButton, pressed: Boolean) = Unit
                override fun sendMouseWheel(dx: Short, dy: Short) = Unit
                override fun sendTouchEvent(points: List<FfiTouchPoint>) { touchBatches.add(points) }
                override fun onLocalCursorDelta(dxNorm: Float, dyNorm: Float) = Unit
                override fun onLocalCursorAbs(normX: Float, normY: Float) = Unit
                override fun getLocalCursorNormalized(): Pair<Float, Float> = 0.5f to 0.5f
                override fun onViewportTransformChanged(transform: ViewportTransform) = Unit
                override fun onTouchFeedback(event: TouchFeedbackEvent) = Unit
            },
            initialTransform = ViewportTransform(viewWidth = 2400f, viewHeight = 1080f, videoWidth = 1920f, videoHeight = 1080f),
            touchSlopPx = 24f,
            density = 3f,
        )

        fun performPinch(t0: Long) {
            engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, t0, listOf(PointerSample(0, 900f, 540f))))
            engine.onTouchFrame(
                TouchFrame(
                    TouchActionType.POINTER_DOWN,
                    1,
                    t0 + 10L,
                    listOf(PointerSample(0, 900f, 540f), PointerSample(1, 1100f, 540f)),
                ),
            )
            engine.onTouchFrame(
                TouchFrame(
                    TouchActionType.MOVE,
                    0,
                    t0 + 26L,
                    listOf(PointerSample(0, 720f, 540f), PointerSample(1, 1280f, 540f)),
                ),
            )
            engine.onTouchFrame(TouchFrame(TouchActionType.POINTER_UP, 1, t0 + 40L, listOf(PointerSample(0, 720f, 540f), PointerSample(1, 1280f, 540f))))
            engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, t0 + 50L, listOf(PointerSample(0, 720f, 540f))))
        }

        // Default zoomEnabled = false -> pinch blocked in BOTH DIRECT_TOUCH and TRACKPAD
        assertFalse(engine.zoomEnabled)
        engine.setInputMode(InputMode.DIRECT_TOUCH)
        performPinch(100L)
        assertEquals("DIRECT_TOUCH with zoomEnabled=false must stay 1.0x", 1.0f, engine.viewportTransform.scale, 1e-4f)
        assertTrue("DIRECT_TOUCH with zoomEnabled=false forwards pointers to Windows touch", touchBatches.isNotEmpty())

        engine.setInputMode(InputMode.TRACKPAD)
        performPinch(300L)
        assertEquals("TRACKPAD with zoomEnabled=false must stay 1.0x", 1.0f, engine.viewportTransform.scale, 1e-4f)

        // Enabling zoomEnabled = true allows pinch zoom in DIRECT_TOUCH!
        engine.setInputMode(InputMode.DIRECT_TOUCH)
        engine.setZoomEnabled(true)
        assertTrue(engine.zoomEnabled)
        performPinch(500L)
        assertTrue("DIRECT_TOUCH with zoomEnabled=true must pinch-zoom (${engine.viewportTransform.scale})", engine.viewportTransform.scale > 1.4f)

        // Disabling zoomEnabled immediately resets viewport scale back to 1.0x
        engine.setZoomEnabled(false)
        assertEquals(1.0f, engine.viewportTransform.scale, 1e-4f)
        assertEquals(0f, engine.viewportTransform.panX, 1e-4f)
        assertEquals(0f, engine.viewportTransform.panY, 1e-4f)
    }

    @Test
    fun `left quick shortcut rail triggers immediate lock without confirm and requires 2-step confirm for restart and shutdown`() {
        // Serialization round-trip check
        val custom = QuickShortcutDefaults.builtInItems + QuickShortcutItem(
            id = "custom_f5",
            label = "刷新 F5",
            kind = QuickActionKind.SHORTCUT_KEY,
            scancode = 0x003F,
            vk = 0x74,
            modifiers = 0,
            enabled = true,
            isCustom = true,
        )
        val roundTripped = QuickShortcutDefaults.deserialize(QuickShortcutDefaults.serialize(custom))
        assertEquals(custom, roundTripped)

        var expanded by mutableStateOf(false)
        var items by mutableStateOf(QuickShortcutDefaults.builtInItems)
        var lockCount by mutableIntStateOf(0)
        var restartCount by mutableIntStateOf(0)
        var shutdownCount by mutableIntStateOf(0)
        val firedShortcuts = mutableListOf<String>()

        composeRule.setContent {
            AppTheme(themeMode = ThemeMode.DARK, useMonet = false, enableFloatingBottomBar = false) {
                Box(modifier = Modifier.size(891.dp, 411.dp)) {
                    LeftQuickShortcutEdgeAndRail(
                        expanded = expanded,
                        items = items,
                        safeInsets = SafeEdgeInsets(),
                        topHandleOffsetDp = 120.dp,
                        onExpandedChange = { expanded = it },
                        onFireShortcut = { firedShortcuts.add(it.id) },
                        onLockHost = { lockCount++ },
                        onRestartHost = { restartCount++ },
                        onShutdownHost = { shutdownCount++ },
                        onUpdateItems = { items = it },
                    )
                }
            }
        }

        // Tap upper-left edge pull handle -> expands shortcut rail
        composeRule.onNodeWithTag("LeftQuickRailHandle").assertIsDisplayed().performClick()
        composeRule.waitForIdle()
        assertTrue(expanded)

        // 1) `锁定电脑` fires IMMEDIATELY with NO confirmation dialog!
        composeRule.onNodeWithText("锁定电脑").performScrollTo().performClick()
        composeRule.waitForIdle()
        assertEquals(1, lockCount)
        assertFalse("Immediate lock auto-closes shortcut rail", expanded)

        // 2) Re-open rail & tap `重启电脑` -> MUST show 2-step confirmation dialog (0 calls before confirm!)
        composeRule.onNodeWithTag("LeftQuickRailHandle").performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithText("重启电脑").performScrollTo().performClick()
        composeRule.waitForIdle()
        assertEquals("Restart must NOT fire before confirmation", 0, restartCount)
        composeRule.onNodeWithText("确认重启远程电脑？").assertIsDisplayed()
        composeRule.onNodeWithText("取消").performClick()
        composeRule.waitForIdle()
        assertEquals(0, restartCount)

        // Confirm restart -> fires callback cleanly
        composeRule.onNodeWithText("重启电脑").performScrollTo().performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithText("确认重启").performClick()
        composeRule.waitForIdle()
        assertEquals(1, restartCount)

        // 3) Re-open rail & tap `关闭电脑` -> MUST show 2-step confirmation dialog
        composeRule.onNodeWithTag("LeftQuickRailHandle").performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithText("关闭电脑").performScrollTo().performClick()
        composeRule.waitForIdle()
        assertEquals("Shutdown must NOT fire before confirmation", 0, shutdownCount)
        composeRule.onNodeWithText("确认关闭远程电脑？").assertIsDisplayed()
        composeRule.onNodeWithText("确认关机").performClick()
        composeRule.waitForIdle()
        assertEquals(1, shutdownCount)
    }

    @Test
    fun `right control drawer scrolls immediately in 0ms on open and left monitor switcher cycles displays on tap`() {
        var drawerOpen by mutableStateOf(false)
        var monitorIdx by mutableIntStateOf(0)
        val displays = listOf(
            RemoteDisplayInfo(0, "Primary", width = 2560, height = 1600, isPrimary = true),
            RemoteDisplayInfo(1, "Secondary", left = 2560, width = 1920, height = 1080),
        )

        composeRule.setContent {
            AppTheme(themeMode = ThemeMode.DARK, useMonet = false, enableFloatingBottomBar = false) {
                Box(modifier = Modifier.size(891.dp, 340.dp)) {
                    LeftMonitorSwitchPill(
                        displays = displays,
                        activeMonitorIndex = monitorIdx,
                        onCycleMonitor = { monitorIdx = (monitorIdx + 1) % displays.size },
                    )
                    FloatingOrbAndControls(
                        sessionState = FfiSessionState.Connected(FfiTransportKind.TCP_RELAY),
                        stats = sampleStats(),
                        inputMode = InputMode.DIRECT_TOUCH,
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
                        drawerExpandedOverride = drawerOpen,
                        onRightDrawerExpandedChange = { drawerOpen = it },
                    )
                }
            }
        }

        // Left black-bar monitor pill cycles 屏1/2 -> 屏2/2 on single tap
        composeRule.onNodeWithText("屏1/2").assertIsDisplayed().performClick()
        composeRule.waitForIdle()
        assertEquals(1, monitorIdx)
        composeRule.onNodeWithText("屏2/2").assertIsDisplayed()

        // Open right drawer and IMMEDIATELY swipe up (0 ms delay) -> header moves strictly upward!
        composeRule.onNodeWithContentDescription("FloatingOrb").performClick()
        composeRule.waitForIdle()
        assertTrue(drawerOpen)

        val topBefore = composeRule.onNodeWithText("双指画面放大").fetchSemanticsNode().boundsInRoot.top
        composeRule.onNodeWithTag("RightControlDrawer").performTouchInput {
            swipeUp(startY = bottom - 30f, endY = top + 30f, durationMillis = 120L)
        }
        composeRule.waitForIdle()
        val topAfter = composeRule.onNodeWithText("双指画面放大").fetchSemanticsNode().boundsInRoot.top
        assertTrue(
            "Drawer must scroll immediately on first drag with 0ms delay ($topAfter < $topBefore)",
            topAfter < topBefore,
        )
    }

    @Test
    fun `lock screen unlock overlay appears when locked, triggers one-tap unlock, and disappears when unlocked`() {
        var lockState by mutableStateOf(
            FfiHostLockState(
                locked = true,
                serviceReady = true,
                uipiBlockedSeq = 0u,
                statusHint = null,
            ),
        )
        var hasSaved by mutableStateOf(true)
        var isUnlocking by mutableStateOf(false)
        var unlockClicks by mutableIntStateOf(0)
        var editClicks by mutableIntStateOf(0)
        var notReadyClicks by mutableIntStateOf(0)

        composeRule.setContent {
            AppTheme(themeMode = ThemeMode.DARK, useMonet = false, enableFloatingBottomBar = false) {
                Box(modifier = Modifier.fillMaxSize()) {
                    LockScreenUnlockOverlay(
                        hostLockState = lockState,
                        hasSavedPassword = hasSaved,
                        isUnlocking = isUnlocking,
                        onOneTapUnlock = { unlockClicks++ },
                        onEditPassword = { editClicks++ },
                        onServiceNotReadyClick = { notReadyClicks++ },
                    )
                }
            }
        }

        // Locked + saved password -> shows unified `[ 🔓 一键解锁电脑 | ⚙ ]` capsule
        composeRule.onNodeWithText("一键解锁电脑").assertIsDisplayed().performClick()
        composeRule.waitForIdle()
        assertEquals(1, unlockClicks)

        composeRule.onNodeWithTag("EditUnlockPasswordBtn").assertIsDisplayed().performClick()
        composeRule.waitForIdle()
        assertEquals(1, editClicks)

        // While unlocking -> concise text, no fixed spinner, Unlock button disabled, gear remains clickable
        isUnlocking = true
        composeRule.waitForIdle()
        composeRule.onNodeWithText("解锁中...").assertIsDisplayed()
        composeRule.onNodeWithTag("UnlockComputerButton").assertIsNotEnabled()
        composeRule.onNodeWithTag("EditUnlockPasswordBtn").assertIsEnabled().performClick()
        composeRule.waitForIdle()
        assertEquals(2, editClicks)

        // Back to idle -> status hint pill renders ABOVE the unlock capsule
        isUnlocking = false
        lockState = lockState.copy(statusHint = "密码错误，请重试")
        composeRule.waitForIdle()
        val hintBounds = composeRule.onNodeWithText("密码错误，请重试").getUnclippedBoundsInRoot()
        val capsuleBounds = composeRule.onNodeWithTag("UnlockComputerButton").getUnclippedBoundsInRoot()
        assertTrue(
            "Expected status hint above unlock capsule, got hint=$hintBounds capsule=$capsuleBounds",
            hintBounds.bottom <= capsuleBounds.top,
        )

        // No saved password -> shows `设置密码并解锁` and inline gear stays accessible
        hasSaved = false
        composeRule.waitForIdle()
        composeRule.onNodeWithText("设置密码并解锁").assertIsDisplayed()
        composeRule.onNodeWithTag("EditUnlockPasswordBtn").assertIsDisplayed()

        // Service not ready -> shows non-misleading `电脑已锁屏` + calm sub-pill ABOVE the capsule
        lockState = lockState.copy(serviceReady = false, statusHint = null)
        composeRule.waitForIdle()
        composeRule.onNodeWithText("电脑已锁屏").assertIsDisplayed().performClick()
        composeRule.waitForIdle()
        assertEquals(1, notReadyClicks)
        assertEquals(2, editClicks)
        val notReadyBounds = composeRule
            .onNodeWithText("需在电脑端开启系统增强服务以支持一键解锁")
            .assertIsDisplayed()
            .getUnclippedBoundsInRoot()
        val notReadyCapsuleBounds = composeRule.onNodeWithTag("UnlockComputerButton").getUnclippedBoundsInRoot()
        assertTrue(
            "Expected service-not-ready pill above unlock capsule, got pill=$notReadyBounds capsule=$notReadyCapsuleBounds",
            notReadyBounds.bottom <= notReadyCapsuleBounds.top,
        )

        // Host unlocks -> overlay vanishes completely!
        lockState = lockState.copy(locked = false)
        composeRule.waitForIdle()
        assertTrue(composeRule.onAllNodesWithTag("LockScreenUnlockOverlay").fetchSemanticsNodes().isEmpty())
    }

    private interface CloseableUnlockController : SessionControllerInterface, AutoCloseable

    @OptIn(ExperimentalCoroutinesApi::class)
    @Test
    fun `hostLockEvent increments seq for duplicate failures rejects control chars and recovers on send error`() = runTest {
        val dispatcher = StandardTestDispatcher(testScheduler)
        val controller = mockk<CloseableUnlockController>(relaxed = true)
        every { controller.deviceId() } returns "dev-unlock-test"
        every { controller.listPairedHosts() } returns emptyList()
        every { controller.transportMode() } returns FfiTransportMode.AUTO
        every { controller.state() } returns FfiSessionState.Connected(FfiTransportKind.WSS)

        val bridge = RustBridge(
            controllerFactory = SessionControllerFactory { _, _ -> controller },
            ioDispatcher = dispatcher,
        )
        bridge.initialize("/tmp/test-unlock")
        advanceUntilIdle()

        val initialSeq = bridge.hostLockEvent.value.seq
        val failState = FfiHostLockState(
            locked = true,
            serviceReady = true,
            statusHint = "密码错误",
            uipiBlockedSeq = 0u,
        )
        bridge.listener.onHostLockState(failState)
        val firstSeq = bridge.hostLockEvent.value.seq
        assertTrue(firstSeq > initialSeq)
        assertEquals("密码错误", bridge.hostLockEvent.value.state.statusHint)

        // Exact duplicate failure state MUST still increment seq so UI never drops it
        bridge.listener.onHostLockState(failState)
        val secondSeq = bridge.hostLockEvent.value.seq
        assertEquals(firstSeq + 1L, secondSeq)
        assertEquals(failState, bridge.hostLockEvent.value.state)

        // Control chars rejected synchronously without hitting controller
        bridge.unlockRemoteHost("1234\n5678")
        val invalidSeq = bridge.hostLockEvent.value.seq
        assertEquals(secondSeq + 1L, invalidSeq)
        assertEquals("解锁密码不能包含换行或非法控制字符", bridge.hostLockEvent.value.state.statusHint)
        verify(exactly = 0) { controller.sendSystemAction(any()) }

        // sendSystemAction exception emits synthetic recovery event
        every { controller.sendSystemAction(any<FfiSystemAction.UnlockScreen>()) } throws
            FfiException.NotConnected()
        bridge.unlockRemoteHost("valid-pin")
        advanceUntilIdle()
        val errorSeq = bridge.hostLockEvent.value.seq
        assertEquals(invalidSeq + 1L, errorSeq)
        assertEquals("发送解锁指令失败，请检查连接后重试", bridge.hostLockEvent.value.state.statusHint)

        // Disconnect resets lock state AND increments seq
        bridge.disconnect()
        advanceUntilIdle()
        assertEquals(errorSeq + 1L, bridge.hostLockEvent.value.seq)
        assertFalse(bridge.hostLockEvent.value.state.locked)
        assertNull(bridge.hostLockEvent.value.state.statusHint)

        bridge.close()
        advanceUntilIdle()
    }

    @Test
    @Config(sdk = [35], qualifiers = "w411dp-h891dp-xxhdpi")
    fun `app preferences defaults to DIRECT_TOUCH and enables Liquid Glass with customizable shortcuts`() {
        val ctx = ApplicationProvider.getApplicationContext<Context>()
        ctx.getSharedPreferences("remote_desktop_ui_prefs", Context.MODE_PRIVATE).edit().clear().apply()
        val prefs = AppPreferences(ctx)

        assertEquals(InputMode.DIRECT_TOUCH, prefs.settings.value.defaultInputMode)
        assertTrue(prefs.settings.value.enableLiquidGlass)
        assertTrue(prefs.settings.value.showVirtualMouseWheel)
        assertTrue(prefs.settings.value.quickShortcutsJson.isEmpty())

        // Light-theme MainShell renders Liquid Glass cleanly without RenderNode recursion
        composeRule.setContent {
            AppTheme(
                themeMode = ThemeMode.LIGHT,
                useMonet = false,
                enableFloatingBottomBar = true,
                enableLiquidGlass = true,
                enableBlur = true,
            ) {
                MainShell(
                    deviceId = "DEV-GLASS-01",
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
                    uiSettings = prefs.settings.value,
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
                )
            }
        }
        composeRule.waitForIdle()
        composeRule.onNodeWithText("电脑").assertIsDisplayed()
        composeRule.onNodeWithText("设置").performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithText("外观与液态玻璃").assertIsDisplayed()
        composeRule.onNodeWithTag("SettingsCategory_appearance").performScrollTo().performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithText("液态玻璃质感").performScrollTo().assertIsDisplayed()
    }

    @OptIn(ExperimentalComposeUiApi::class)
    @Test
    fun `radial virtual mouse rapid double-click, overlapping 2-finger release, and arrow-tip guard leak zero events to DIRECT_TOUCH sibling`() {
        val touchBatches = mutableListOf<List<FfiTouchPoint>>()
        val mouseButtons = mutableListOf<Pair<FfiMouseButton, Boolean>>()
        val moveDeltas = mutableListOf<Pair<Float, Float>>()
        val cursorPos = Pair(1200f, 360f) // 400dp, 120dp at xxhdpi (3x)
        var currentCursor = cursorPos

        val engine = TouchEngine(
            dispatcher = object : TouchInputDispatcher {
                override fun sendMouseMoveRel(dx: Int, dy: Int) = Unit
                override fun sendMouseMoveAbs(x: UShort, y: UShort) = Unit
                override fun sendMouseButton(button: FfiMouseButton, pressed: Boolean) {
                    mouseButtons.add(button to pressed)
                }
                override fun sendMouseWheel(dx: Short, dy: Short) = Unit
                override fun sendTouchEvent(points: List<FfiTouchPoint>) {
                    touchBatches.add(points)
                }
                override fun onLocalCursorDelta(dxNorm: Float, dyNorm: Float) = Unit
                override fun onLocalCursorAbs(normX: Float, normY: Float) = Unit
                override fun getLocalCursorNormalized(): Pair<Float, Float> = 0.45f to 0.30f
                override fun onViewportTransformChanged(transform: ViewportTransform) = Unit
                override fun onTouchFeedback(event: TouchFeedbackEvent) = Unit
            },
            initialTransform = ViewportTransform(viewWidth = 2673f, viewHeight = 1233f, videoWidth = 1920f, videoHeight = 1080f),
            touchSlopPx = 24f,
            density = 3f,
        )
        engine.setInputMode(InputMode.DIRECT_TOUCH)

        var hostView: View? = null
        composeRule.setContent {
            hostView = LocalView.current
            AppTheme(themeMode = ThemeMode.DARK, useMonet = false, enableFloatingBottomBar = false) {
                Box(modifier = Modifier.size(891.dp, 411.dp)) {
                    Box(
                        modifier = Modifier
                            .fillMaxSize()
                            .zIndex(2f)
                            .pointerInteropFilter { ev -> engine.onAndroidMotionEvent(ev) },
                    )
                    RadialVirtualMouseOverlay(
                        containerWidthPx = 2673f,
                        containerHeightPx = 1233f,
                        leftBarWidthPx = 0f,
                        rightSidebarWidthPx = 0f,
                        showLeftMouseButtons = true,
                        showLeftTelemetry = false,
                        touchSettings = TouchSettings(),
                        expanded = true,
                        cursorUnshiftedScreenPos = currentCursor,
                        cursorUnshiftedScreenPosProvider = { currentCursor },
                        onCanvasEdgeShiftChange = {},
                        onExpandedChange = {},
                        onAnyButtonPressedChange = {},
                        onPointerDragActiveChange = {},
                        onLeftBarTriggersVisibleChange = {},
                        getCursorUnliftedScreenPos = { currentCursor },
                        onMoveCursorByScreenDeltaApplied = { dx, dy ->
                            moveDeltas.add(dx to dy)
                            currentCursor = (currentCursor.first + dx) to (currentCursor.second + dy)
                            dx to dy
                        },
                        onSendMouseButton = { btn, pressed -> mouseButtons.add(btn to pressed) },
                        onSendMouseWheel = { _, _ -> },
                        modifier = Modifier
                            .fillMaxSize()
                            .zIndex(7.5f),
                    )
                }
            }
        }
        composeRule.waitForIdle()
        val view = hostView!!

        fun dispatchSingle(downTime: Long, eventTime: Long, action: Int, x: Float, y: Float) {
            val ev = MotionEvent.obtain(downTime, eventTime, action, x, y, 0)
            try {
                view.dispatchTouchEvent(ev)
            } finally {
                ev.recycle()
            }
        }

        fun dispatchMulti(
            downTime: Long,
            eventTime: Long,
            action: Int,
            vararg ptrs: Triple<Int, Float, Float>,
        ) {
            val props = Array(ptrs.size) { i ->
                MotionEvent.PointerProperties().apply {
                    id = ptrs[i].first
                    toolType = MotionEvent.TOOL_TYPE_FINGER
                }
            }
            val coords = Array(ptrs.size) { i ->
                MotionEvent.PointerCoords().apply {
                    x = ptrs[i].second
                    y = ptrs[i].third
                    pressure = 1f
                    size = 1f
                }
            }
            val ev = MotionEvent.obtain(
                downTime,
                eventTime,
                action,
                ptrs.size,
                props,
                coords,
                0,
                0,
                1f,
                1f,
                0,
                0,
                0,
                0,
            )
            try {
                view.dispatchTouchEvent(ev)
            } finally {
                ev.recycle()
            }
        }

        val leftX = cursorPos.first + 60f // 1260f (center of LEFT petal)
        val leftY = cursorPos.second + 204f // 564f
        val t0 = SystemClock.uptimeMillis()

        // 1) Rapid 2x taps on LEFT petal with 50px micro-jitter on 2nd tap (> 42px base slop, <= 69.3px repeat slop)
        dispatchSingle(t0, t0, MotionEvent.ACTION_DOWN, leftX, leftY)
        dispatchSingle(t0, t0 + 30L, MotionEvent.ACTION_UP, leftX, leftY)
        dispatchSingle(t0 + 90L, t0 + 90L, MotionEvent.ACTION_DOWN, leftX, leftY)
        dispatchSingle(t0 + 90L, t0 + 105L, MotionEvent.ACTION_MOVE, leftX + 50f, leftY)
        dispatchSingle(t0 + 90L, t0 + 120L, MotionEvent.ACTION_UP, leftX + 50f, leftY)
        composeRule.waitForIdle()

        assertEquals(
            listOf(
                FfiMouseButton.LEFT to true,
                FfiMouseButton.LEFT to false,
                FfiMouseButton.LEFT to true,
                FfiMouseButton.LEFT to false,
            ),
            mouseButtons,
        )
        assertTrue("Rapid 2x left click must not drift cursor/wheel: $moveDeltas", moveDeltas.isEmpty())
        assertEquals(cursorPos, currentCursor)
        assertTrue("Rapid 2x left click must leak ZERO events to DIRECT_TOUCH sibling", touchBatches.isEmpty())

        // 2) Overlapping 2-finger sequence: DOWN(0) -> POINTER_DOWN(1) -> POINTER_UP(0) -> MOVE(1) -> UP(1)
        // Use dispatchMulti consistently so pointer 0 keeps a uniform TOOL_TYPE_FINGER across the gesture.
        mouseButtons.clear()
        val t1 = t0 + 500L
        dispatchMulti(
            t1,
            t1,
            MotionEvent.ACTION_DOWN,
            Triple(0, leftX, leftY),
        )
        dispatchMulti(
            t1,
            t1 + 15L,
            MotionEvent.ACTION_POINTER_DOWN or (1 shl MotionEvent.ACTION_POINTER_INDEX_SHIFT),
            Triple(0, leftX, leftY),
            Triple(1, leftX + 10f, leftY + 8f),
        )
        dispatchMulti(
            t1,
            t1 + 35L,
            MotionEvent.ACTION_POINTER_UP or (0 shl MotionEvent.ACTION_POINTER_INDEX_SHIFT),
            Triple(0, leftX, leftY),
            Triple(1, leftX + 10f, leftY + 8f),
        )
        dispatchMulti(
            t1,
            t1 + 55L,
            MotionEvent.ACTION_MOVE,
            Triple(1, leftX + 40f, leftY + 25f),
        )
        dispatchMulti(
            t1,
            t1 + 75L,
            MotionEvent.ACTION_UP,
            Triple(1, leftX + 40f, leftY + 25f),
        )
        composeRule.waitForIdle()

        assertEquals(
            listOf(FfiMouseButton.LEFT to true, FfiMouseButton.LEFT to false),
            mouseButtons,
        )
        assertTrue("Overlapping 2-finger release must not drift cursor: $moveDeltas", moveDeltas.isEmpty())
        assertTrue("Overlapping 2-finger release must leak ZERO events to DIRECT_TOUCH sibling", touchBatches.isEmpty())

        // 3) Tap inside 10:30 arrow-tip guard (cursorPos + 4px, cursorPos + 4px)
        mouseButtons.clear()
        val t2 = t1 + 500L
        dispatchSingle(t2, t2, MotionEvent.ACTION_DOWN, cursorPos.first + 4f, cursorPos.second + 4f)
        dispatchSingle(t2, t2 + 25L, MotionEvent.ACTION_UP, cursorPos.first + 4f, cursorPos.second + 4f)
        composeRule.waitForIdle()

        assertTrue("Arrow-tip guard tap must not click", mouseButtons.isEmpty())
        assertTrue("Arrow-tip guard tap must leak ZERO events to DIRECT_TOUCH sibling", touchBatches.isEmpty())
    }

    @Test
    fun `unlock password dialog docks compactly at top in landscape to avoid floating keyboard occlusion`() {
        var submitted: String? = null
        var dismissed = 0
        var cleared = 0

        composeRule.setContent {
            AppTheme(themeMode = ThemeMode.DARK, useMonet = false, enableFloatingBottomBar = false) {
                UnlockPasswordSetupDialog(
                    hostLabel = "TestHost",
                    hasExisting = true,
                    unlockImmediately = true,
                    onDismiss = { dismissed++ },
                    onSaveAndMaybeUnlock = { submitted = it },
                    onClear = { cleared++ },
                )
            }
        }
        composeRule.waitForIdle()

        val inputNode = composeRule.onNodeWithTag("UnlockPasswordInput").assertIsDisplayed()
        val saveNode = composeRule.onNodeWithText("保存并解锁").assertIsDisplayed()
        val cancelNode = composeRule.onNodeWithText("取消").assertIsDisplayed()
        val clearNode = composeRule.onNodeWithText("清除密码").assertIsDisplayed()

        assertTrue(
            "Input must sit strictly in top 180dp strip (got ${inputNode.getUnclippedBoundsInRoot()})",
            inputNode.getUnclippedBoundsInRoot().bottom < 180.dp,
        )
        assertTrue(saveNode.getUnclippedBoundsInRoot().bottom < 180.dp)
        assertTrue(cancelNode.getUnclippedBoundsInRoot().bottom < 180.dp)
        assertTrue(clearNode.getUnclippedBoundsInRoot().bottom < 180.dp)

        inputNode.performTextInput("123456")
        composeRule.waitForIdle()
        saveNode.performClick()
        composeRule.waitForIdle()
        assertEquals("123456", submitted)

        clearNode.performClick()
        cancelNode.performClick()
        composeRule.waitForIdle()
        assertEquals(1, cleared)
        assertEquals(1, dismissed)
    }
}
