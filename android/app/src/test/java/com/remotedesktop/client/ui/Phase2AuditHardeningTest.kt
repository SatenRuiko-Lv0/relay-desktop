package com.remotedesktop.client.ui

import android.content.ClipData
import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.Context
import android.graphics.SurfaceTexture
import android.net.Uri
import android.os.PersistableBundle
import android.os.SystemClock
import android.util.Base64
import android.view.KeyEvent
import android.view.TextureView
import android.view.View
import java.nio.charset.StandardCharsets
import javax.crypto.Cipher
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.size
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onNodeWithContentDescription
import androidx.compose.ui.test.onNodeWithTag
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performTouchInput
import androidx.compose.ui.test.click
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleOwner
import androidx.lifecycle.LifecycleRegistry
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.test.core.app.ApplicationProvider
import com.remotedesktop.client.input.InputMode
import com.remotedesktop.client.input.TouchSettings
import com.remotedesktop.client.ui.theme.AppTheme
import com.remotedesktop.client.ui.theme.ThemeMode
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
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
import org.robolectric.shadows.ShadowSystemClock
import java.time.Duration
import uniffi.core_client_ffi.FfiDirectPathKind
import uniffi.core_client_ffi.FfiMouseButton
import uniffi.core_client_ffi.FfiSessionState
import uniffi.core_client_ffi.FfiSessionStats
import uniffi.core_client_ffi.FfiTransportKind
import uniffi.core_client_ffi.FfiTransportMode

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], qualifiers = "w800dp-h411dp-xxhdpi")
class Phase2AuditHardeningTest {

    @get:Rule
    val composeRule = createComposeRule()

    private class TestLifecycleOwner(initialState: Lifecycle.State = Lifecycle.State.RESUMED) : LifecycleOwner {
        val registry = LifecycleRegistry(this).apply { currentState = initialState }
        override val lifecycle: Lifecycle get() = registry
    }

    private fun generateTestAesKey(): SecretKey =
        KeyGenerator.getInstance("AES").apply { init(256) }.generateKey()

    private fun referenceFnv1a(text: String): ULong {
        var hash = 0xcbf29ce484222325UL
        for (b in text.toByteArray(Charsets.UTF_8)) {
            hash = (hash xor b.toUByte().toULong()) * 0x100000001b3UL
        }
        return hash
    }

    private fun sampleStats() = FfiSessionStats(
        ewmaRttMs = 20.0,
        lastRttMs = 20uL,
        minRttMs = 15uL,
        activeTransport = FfiTransportKind.NOISE_UDP,
        directPath = FfiDirectPathKind.NONE,
        directControlActive = false,
        rxBitrateKbps = 12000u,
        rxFps = 60.0,
        rxVideoFrames = 600uL,
        rxBytes = 100_000uL,
        txBytes = 10_000uL,
        reconnectCount = 0u,
    )

    @Test
    fun `resolveSegmentedIndex preserves valid index 0 and falls back only when absent`() {
        val previewModes = listOf("standard", "hd", "ultra")
        assertEquals(0, resolveSegmentedIndex(previewModes, "standard", fallback = 1))
        assertEquals(1, resolveSegmentedIndex(previewModes, "hd", fallback = 1))
        assertEquals(2, resolveSegmentedIndex(previewModes, "ultra", fallback = 1))
        assertEquals(1, resolveSegmentedIndex(previewModes, "unknown", fallback = 1))

        val edgeModes = listOf(720, 1080, 1440)
        assertEquals(0, resolveSegmentedIndex(edgeModes, 720, fallback = 1))
        val fpsModes = listOf(30, 60)
        assertEquals(0, resolveSegmentedIndex(fpsModes, 30, fallback = 1))
    }

    @Test
    fun `clipboard hash matches UTF8 bytes, enforces cap, skips sensitive and content URIs, and suppresses async echo`() {
        val samples = listOf(
            "hello world",
            "中文测试 123",
            "emoji 😀🚀🎉",
            "mixed aé中😀\uD800end",
        )
        for (s in samples) {
            assertEquals("Hash mismatch for '$s'", referenceFnv1a(s), ClipboardAntiLoopGuard.computeContentHash(s))
        }

        val guard = ClipboardAntiLoopGuard()
        assertTrue(guard.onInboundClipboard(42uL, "alpha"))
        assertFalse("Duplicate seqHash must be rejected", guard.shouldAcceptInbound(42uL, "beta"))
        assertNull("Oversized clipboard >256KB must be rejected", guard.prepareOutboundCandidate("a".repeat(ClipboardAntiLoopGuard.MAX_CLIPBOARD_BYTES + 1)))

        val sensitiveClip = ClipData.newPlainText("pwd", "s3cr3t").apply {
            description.extras = PersistableBundle().apply {
                putBoolean(ClipDescription.EXTRA_IS_SENSITIVE, true)
            }
        }
        assertNull(ClipboardClipExtractor.extractSafeText(sensitiveClip))
        assertNull(ClipboardClipExtractor.extractSafeText(ClipData.newRawUri("file", Uri.parse("content://authority/secret"))))
        assertNull(ClipboardClipExtractor.extractSafeText(ClipData.newRawUri("file", Uri.parse("file:///etc/hosts"))))
        assertEquals("https://example.com/a", ClipboardClipExtractor.extractSafeText(ClipData.newRawUri("web", Uri.parse("https://example.com/a"))))

        // Async echo suppression window
        val ctx = ApplicationProvider.getApplicationContext<Context>()
        val cm = ctx.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        var nowMs = 1000L
        val sent = mutableListOf<String>()
        val bridge = AndroidClipboardBridge(
            context = ctx,
            canSend = { true },
            clockMs = { nowMs },
            onSendClipboard = { _, text -> sent.add(text) },
        )
        bridge.start()
        try {
            bridge.applyInboundFromHost(1uL, "from-host")
            // Even 100ms later (async binder callback), same inbound hash is suppressed
            nowMs = 1100L
            cm.setPrimaryClip(ClipData.newPlainText("RemoteDesktop", "from-host"))
            assertTrue("Async echo must not resend host text", sent.isEmpty())
            // Fresh user copy after inbound must still sync
            nowMs = 1200L
            cm.setPrimaryClip(ClipData.newPlainText("user", "from-phone"))
            assertEquals(listOf("from-phone"), sent)
        } finally {
            bridge.stop()
        }
    }

    @Test
    fun `secure unlock store fails closed on keystore error, enforces GCM AAD binding, and prunes corrupt entries`() {
        val ctx = ApplicationProvider.getApplicationContext<Context>()
        val prefs = ctx.getSharedPreferences("relay_desktop_unlock_vault", Context.MODE_PRIVATE)
        prefs.edit().clear().commit()

        // 1) Real-device mode (allowMemoryFallback = false) with broken Keystore MUST return false
        val failingStore = SecureUnlockCredentialStore(
            context = ctx,
            keyProviderOverride = { null },
            allowMemoryFallback = false,
        )
        assertFalse(failingStore.saveCredential("host-a", "secret"))
        assertFalse(failingStore.hasCredential("host-a"))
        assertNull(failingStore.loadCredential("host-a"))
        assertEquals(0, failingStore.savedHostCount())

        // 2) Working Keystore encrypts with GCM AAD bound to hostKey
        val key = generateTestAesKey()
        val store = SecureUnlockCredentialStore(
            context = ctx,
            keyProviderOverride = { key },
            allowMemoryFallback = false,
        )
        assertTrue(store.saveCredential("host-a", "PassA!1"))
        assertTrue(store.hasCredential("host-a"))
        assertEquals("PassA!1", store.loadCredential("host-a"))
        assertEquals(1, store.savedHostCount())

        // Copy host-a ciphertext into host-b key -> AAD mismatch MUST fail decrypt and prune host-b!
        val rawCipher = prefs.getString("cred_v2_host-a", null)
        assertNotNull(rawCipher)
        prefs.edit().putString("cred_v2_host-b", rawCipher).commit()
        assertFalse("Swapped ciphertext across hostKey must fail AAD check", store.hasCredential("host-b"))
        assertNull(prefs.getString("cred_v2_host-b", null))
        assertEquals(1, store.savedHostCount())

        // Legacy cred_v1_ (encrypted WITHOUT AAD) transparently migrates to AAD-bound cred_v2_
        val legacyCipher = Cipher.getInstance("AES/GCM/NoPadding").apply {
            init(Cipher.ENCRYPT_MODE, key)
        }
        val legacyCt = legacyCipher.doFinal("LegacyPass!9".toByteArray(StandardCharsets.UTF_8))
        val legacyBlob = ByteArray(legacyCipher.iv.size + legacyCt.size).also {
            System.arraycopy(legacyCipher.iv, 0, it, 0, legacyCipher.iv.size)
            System.arraycopy(legacyCt, 0, it, legacyCipher.iv.size, legacyCt.size)
        }
        prefs.edit().putString("cred_v1_host-legacy", Base64.encodeToString(legacyBlob, Base64.NO_WRAP)).commit()
        assertTrue(store.hasCredential("host-legacy"))
        assertNull("Legacy cred_v1_ must be removed after migration", prefs.getString("cred_v1_host-legacy", null))
        assertNotNull("Migrated cred_v2_ must exist", prefs.getString("cred_v2_host-legacy", null))
        assertEquals("LegacyPass!9", store.loadCredential("host-legacy"))
        assertEquals(2, store.savedHostCount())

        // Rotated/invalidated Keystore key -> hasCredential/savedHostCount return false/0 and prune dead entries
        val rotatedKeyStore = SecureUnlockCredentialStore(
            context = ctx,
            keyProviderOverride = { generateTestAesKey() },
            allowMemoryFallback = false,
        )
        assertFalse(rotatedKeyStore.hasCredential("host-a"))
        assertEquals(0, rotatedKeyStore.savedHostCount())
        assertNull(prefs.getString("cred_v2_host-a", null))
        assertNull(prefs.getString("cred_v2_host-legacy", null))
    }

    @Test
    fun `manual clipboard push works when canAutoSend is false while listener push is suppressed`() {
        val ctx = ApplicationProvider.getApplicationContext<Context>()
        val cm = ctx.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        val sent = mutableListOf<String>()
        val bridge = AndroidClipboardBridge(
            context = ctx,
            canSend = { true },
            canAutoSend = { false },
            onSendClipboard = { _, text -> sent.add(text) },
        )
        bridge.start()
        try {
            cm.setPrimaryClip(ClipData.newPlainText("user", "manual-only"))
            assertTrue("Listener auto-push must be suppressed when canAutoSend=false", sent.isEmpty())
            assertTrue("Manual push must still succeed when canSend=true", bridge.pushLocalClipboardIfChanged())
            assertEquals(listOf("manual-only"), sent)
        } finally {
            bridge.stop()
        }
    }

    @Test
    fun `detachTextureListenerAfterWindowDetach keeps listener until detach completes`() {
        val ctx = ApplicationProvider.getApplicationContext<Context>()
        val tv = TextureView(ctx)
        val listener = object : TextureView.SurfaceTextureListener {
            override fun onSurfaceTextureAvailable(surface: SurfaceTexture, width: Int, height: Int) = Unit
            override fun onSurfaceTextureSizeChanged(surface: SurfaceTexture, width: Int, height: Int) = Unit
            override fun onSurfaceTextureDestroyed(surface: SurfaceTexture): Boolean = true
            override fun onSurfaceTextureUpdated(surface: SurfaceTexture) = Unit
        }
        tv.surfaceTextureListener = listener
        detachTextureListenerAfterWindowDetach(tv, listener)
        assertNull("Unattached TextureView should clear listener immediately", tv.surfaceTextureListener)
    }

    @Test
    fun `radial mouse scroll top honors naturalScroll and collapsed pos respects safe top and bottom insets`() {
        val (downNatural, _) = RadialMouseHitTest.accumulateScrollTopDrag(0f, 40f, 30f, 1.0f, naturalScroll = true)
        val (downClassic, _) = RadialMouseHitTest.accumulateScrollTopDrag(0f, 40f, 30f, 1.0f, naturalScroll = false)
        assertTrue("naturalScroll=true drag down must oppose classic ($downNatural vs $downClassic)", downNatural * downClassic < 0)

        val clamped = RadialMouseLayoutHelper.clampCollapsedPos(
            pos = Offset(500f, 0f),
            collapsedSizePx = 100f,
            containerWidthPx = 1000f,
            containerHeightPx = 600f,
            rightSidebarWidthPx = 60f,
            marginPx = 10f,
            safeTopPx = 48f,
            safeBottomPx = 36f,
        )
        assertEquals(58f, clamped.y, 1e-3f)

        val clampedBottom = RadialMouseLayoutHelper.clampCollapsedPos(
            pos = Offset(500f, 999f),
            collapsedSizePx = 100f,
            containerWidthPx = 1000f,
            containerHeightPx = 600f,
            rightSidebarWidthPx = 60f,
            marginPx = 10f,
            safeTopPx = 48f,
            safeBottomPx = 36f,
        )
        assertEquals(454f, clampedBottom.y, 1e-3f)
    }

    @Test
    fun `IME chunks commits over 4096 UTF8 bytes and AndroidKeyMapper maps alphanumeric, F keys, and modifiers`() {
        val ctx = ApplicationProvider.getApplicationContext<Context>()
        val chunks = mutableListOf<String>()
        val sender = object : KeyEventSender {
            override fun sendKeyEvent(scancode: UShort, vk: UShort, pressed: Boolean, modifiers: UByte) = Unit
            override fun sendUnicodeText(text: String) {
                chunks.add(text)
            }
        }
        val ic = RemoteDirectInputConnection(View(ctx), sender, null) {}
        val bigText = "你".repeat(2000) // 6000 UTF-8 bytes
        ic.commitText(bigText, 1)
        assertTrue("Commit >4096 UTF-8 bytes must split into multiple chunks", chunks.size >= 2)
        assertTrue(chunks.all { it.toByteArray(Charsets.UTF_8).size <= ImeCommitHelper.MAX_UNICODE_UTF8_BYTES })
        assertEquals(bigText, chunks.joinToString(""))

        assertNotNull(AndroidKeyMapper.mapKeyCode(KeyEvent.KEYCODE_A))
        assertNotNull(AndroidKeyMapper.mapKeyCode(KeyEvent.KEYCODE_Z))
        assertNotNull(AndroidKeyMapper.mapKeyCode(KeyEvent.KEYCODE_0))
        assertNotNull(AndroidKeyMapper.mapKeyCode(KeyEvent.KEYCODE_9))
        assertNotNull(AndroidKeyMapper.mapKeyCode(KeyEvent.KEYCODE_F1))
        assertNotNull(AndroidKeyMapper.mapKeyCode(KeyEvent.KEYCODE_F12))
        assertNotNull(AndroidKeyMapper.mapKeyCode(KeyEvent.KEYCODE_CTRL_LEFT))
        assertNotNull(AndroidKeyMapper.mapKeyCode(KeyEvent.KEYCODE_ALT_LEFT))
        assertNotNull(AndroidKeyMapper.mapKeyCode(KeyEvent.KEYCODE_SHIFT_LEFT))
        assertNotNull(AndroidKeyMapper.mapKeyCode(KeyEvent.KEYCODE_META_LEFT))
    }

    @Test
    fun `drawer whitespace tap does not leak to scrim and child click survives 2px jitter`() {
        var scrimClicks by mutableIntStateOf(0)
        var closes by mutableIntStateOf(0)
        composeRule.setContent {
            AppTheme(themeMode = ThemeMode.DARK, useMonet = false, enableFloatingBottomBar = false) {
                Box(modifier = Modifier.size(800.dp, 400.dp)) {
                    Box(
                        modifier = Modifier
                            .fillMaxSize()
                            .clickable { scrimClicks++ },
                    )
                    UuRightControlDrawer(
                        sessionState = FfiSessionState.Connected(FfiTransportKind.NOISE_UDP),
                        stats = sampleStats(),
                        renderedFps = 60.0,
                        drawerWidthDp = 320.dp,
                        safeInsets = SafeEdgeInsets(),
                        sidebarVisible = true,
                        displays = emptyList(),
                        activeMonitorIndex = 0,
                        onSelectMonitor = {},
                        onlineHosts = emptyList(),
                        activeRoomId = "r1",
                        onSwitchHost = {},
                        inputMode = InputMode.TRACKPAD,
                        touchSettings = TouchSettings(),
                        zoomScale = 1f,
                        transportMode = FfiTransportMode.AUTO,
                        showConnectionHud = false,
                        onToggleShowConnectionHud = {},
                        showVirtualMouseWheel = false,
                        onToggleVirtualMouseWheel = {},
                        showLeftMouseButtons = false,
                        onToggleLeftMouseButtons = {},
                        panelUiState = ControlPanelUiState(),
                        onPanelUiStateChange = {},
                        pressTracker = ShortcutPressTracker(object : KeyEventSender {
                            override fun sendKeyEvent(scancode: UShort, vk: UShort, pressed: Boolean, modifiers: UByte) = Unit
                            override fun sendUnicodeText(text: String) = Unit
                        }),
                        onToggleInputMode = {},
                        onUpdateTouchSettings = {},
                        onToggleOrientation = {},
                        onSendQualityConfig = {},
                        onSendDisplayConfig = {},
                        onSetTransportMode = {},
                        onRequestIdr = {},
                        onResetZoom = {},
                        onDisconnect = {},
                        onClose = { closes++ },
                    )
                }
            }
        }
        composeRule.waitForIdle()
        composeRule.onNodeWithTag("RightControlDrawer").performTouchInput {
            click(Offset(width * 0.5f, height * 0.92f))
        }
        composeRule.waitForIdle()
        assertEquals("Whitespace tap inside drawer must not dismiss scrim", 0, scrimClicks)

        // Child button tap with 2px finger jitter MUST still trigger onClick
        composeRule.onNodeWithContentDescription("关闭抽屉").performTouchInput {
            down(center)
            moveBy(Offset(2f, 2f))
            up()
        }
        composeRule.waitForIdle()
        assertEquals("Drawer child click must survive 2px jitter", 1, closes)
    }

    @Test
    fun `radial virtual mouse releases held buttons on ON_PAUSE`() {
        val lifecycleOwner = TestLifecycleOwner(Lifecycle.State.RESUMED)
        val buttonEvents = mutableListOf<Pair<FfiMouseButton, Boolean>>()
        composeRule.setContent {
            CompositionLocalProvider(LocalLifecycleOwner provides lifecycleOwner) {
                AppTheme(themeMode = ThemeMode.DARK, useMonet = false, enableFloatingBottomBar = false) {
                    Box(modifier = Modifier.size(800.dp, 400.dp)) {
                        RadialVirtualMouseOverlay(
                            containerWidthPx = 800f,
                            containerHeightPx = 400f,
                            leftBarWidthPx = 60f,
                            rightSidebarWidthPx = 60f,
                            showLeftMouseButtons = true,
                            showLeftTelemetry = false,
                            touchSettings = TouchSettings(),
                            expanded = true,
                            cursorUnshiftedScreenPos = 400f to 200f,
                            onCanvasEdgeShiftChange = {},
                            onExpandedChange = {},
                            onAnyButtonPressedChange = {},
                            onPointerDragActiveChange = {},
                            onLeftBarTriggersVisibleChange = {},
                            getCursorUnliftedScreenPos = { 400f to 200f },
                            onMoveCursorByScreenDeltaApplied = { dx, dy -> dx to dy },
                            onSendMouseButton = { btn, pressed -> buttonEvents.add(btn to pressed) },
                            onSendMouseWheel = { _, _ -> },
                        )
                    }
                }
            }
        }
        composeRule.waitForIdle()
        composeRule.onNodeWithContentDescription("RadialVirtualMouseWheel").assertIsDisplayed()
        // Hold down the LEFT_BUTTON petal (9 o'clock inside the 136dp wheel)
        composeRule.onNodeWithContentDescription("RadialVirtualMouseWheel").performTouchInput {
            down(Offset(width * 0.14f, height * 0.50f))
        }
        composeRule.waitForIdle()
        assertTrue(
            "Expected LEFT button DOWN before ON_PAUSE (got $buttonEvents)",
            buttonEvents.any { it.first == FfiMouseButton.LEFT && it.second },
        )
        // Dispatch ON_PAUSE -> held LEFT button MUST be released automatically!
        composeRule.runOnIdle {
            lifecycleOwner.registry.handleLifecycleEvent(Lifecycle.Event.ON_PAUSE)
        }
        composeRule.waitForIdle()
        assertTrue(
            "Expected LEFT button UP after ON_PAUSE (got $buttonEvents)",
            buttonEvents.any { it.first == FfiMouseButton.LEFT && !it.second },
        )
    }

    @Test
    fun `compact floating session controls expose menu with keyboard clipboard and disconnect`() {
        var disconnects by mutableIntStateOf(0)
        composeRule.setContent {
            AppTheme(themeMode = ThemeMode.DARK, useMonet = false, enableFloatingBottomBar = false) {
                CompactFloatingSessionControls(
                    isConnected = true,
                    keyboardBarVisible = false,
                    bannerText = null,
                    safeInsets = SafeEdgeInsets(),
                    onToggleKeyboard = {},
                    onPushClipboard = {},
                    onRequestIdr = {},
                    onToggleOrientation = {},
                    onDisconnect = { disconnects++ },
                )
            }
        }
        composeRule.waitForIdle()
        composeRule.onNodeWithText("菜单").performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithText("打开键盘").assertIsDisplayed()
        composeRule.onNodeWithText("同步剪贴板").assertIsDisplayed()
        composeRule.onNodeWithText("断开连接").performClick()
        composeRule.waitForIdle()
        assertEquals(1, disconnects)
    }

    @Test
    fun `left telemetry overlay preserves elapsed session time across remount`() {
        val startedAt = SystemClock.elapsedRealtime().coerceAtLeast(1L)
        ShadowSystemClock.advanceBy(Duration.ofSeconds(65))
        var show by mutableStateOf(true)
        composeRule.setContent {
            AppTheme(themeMode = ThemeMode.DARK, useMonet = false, enableFloatingBottomBar = false) {
                if (show) {
                    LeftTelemetryOverlay(
                        sessionState = FfiSessionState.Connected(FfiTransportKind.NOISE_UDP),
                        stats = sampleStats(),
                        videoHeight = 1080,
                        sessionConnectedAtElapsedMs = startedAt,
                    )
                }
            }
        }
        composeRule.waitForIdle()
        composeRule.onNodeWithText("00:01:05").assertIsDisplayed()
        show = false
        composeRule.waitForIdle()
        show = true
        composeRule.waitForIdle()
        composeRule.onNodeWithText("00:01:05").assertIsDisplayed()
    }
}
