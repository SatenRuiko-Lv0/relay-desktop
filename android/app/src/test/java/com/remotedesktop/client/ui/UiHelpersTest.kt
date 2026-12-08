package com.remotedesktop.client.ui

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.core_client_ffi.FfiAuthRejectCode
import uniffi.core_client_ffi.FfiSessionState
import uniffi.core_client_ffi.FfiTransportKind

class UiHelpersTest {

    @Test
    fun `IME helper ignores composing text and chunks large Chinese text safely`() {
        assertNull(ImeCommitHelper.extractFinalizedCommit("", hasComposition = false))
        assertNull(ImeCommitHelper.extractFinalizedCommit("nihao", hasComposition = true))
        assertEquals("你好世界", ImeCommitHelper.extractFinalizedCommit("你好世界", hasComposition = false))

        // 2000 Chinese chars = 6000 UTF-8 bytes -> must split into 2 chunks each <= 4096 bytes
        val longChinese = "中".repeat(2000)
        val chunks = ImeCommitHelper.chunkUtf8(longChinese)
        assertEquals(2, chunks.size)
        assertTrue(chunks.all { it.toByteArray(Charsets.UTF_8).size <= 4096 })
        assertEquals(longChinese, chunks.joinToString(""))

        // Emoji surrogate pairs (4 UTF-8 bytes each) must never split mid-pair
        val emojis = "🚀".repeat(1200) // 4800 bytes
        val emojiChunks = ImeCommitHelper.chunkUtf8(emojis)
        assertEquals(2, emojiChunks.size)
        assertTrue(emojiChunks.all { it.toByteArray(Charsets.UTF_8).size <= 4096 })
        assertEquals(emojis, emojiChunks.joinToString(""))
    }

    @Test
    fun `clipboard anti-loop guard prevents echoing inbound host text back`() {
        val guard = ClipboardAntiLoopGuard()
        assertTrue(guard.onInboundClipboard(101uL, "from-windows-host"))
        // Duplicate seqHash+text suppressed
        assertFalse(guard.onInboundClipboard(101uL, "from-windows-host"))
        // Outbound check for same text suppressed (anti-loop)
        assertNull(guard.prepareOutboundClipboard("from-windows-host"))

        // Genuinely new Android clipboard text allowed once
        val hash = guard.prepareOutboundClipboard("from-android-client")
        assertNotNull(hash)
        assertNull(guard.prepareOutboundClipboard("from-android-client"))
    }

    @Test
    fun `shortcut tracker emits explicit modifier sequences and releases in reverse order`() {
        data class RecordedKey(val scancode: UShort, val vk: UShort, val pressed: Boolean)

        val events = mutableListOf<RecordedKey>()
        val sender = object : KeyEventSender {
            override fun sendKeyEvent(scancode: UShort, vk: UShort, pressed: Boolean, modifiers: UByte) {
                events.add(RecordedKey(scancode, vk, pressed))
            }

            override fun sendUnicodeText(text: String) = Unit
        }
        val tracker = ShortcutPressTracker(sender)
        val winKey = ShortcutCatalog.defaultShortcuts.first { it.id == "win" }
        val ctrlC = ShortcutCatalog.defaultShortcuts.first { it.id == "ctrl_c" }
        val ctrlV = ShortcutCatalog.defaultShortcuts.first { it.id == "ctrl_v" }
        val altTab = ShortcutCatalog.defaultShortcuts.first { it.id == "alt_tab" }

        // Single Ctrl+C tap emits: LCtrl DOWN -> C DOWN -> C UP -> LCtrl UP
        tracker.triggerTap(ctrlC)
        assertEquals(
            listOf(
                RecordedKey(0x001Du.toUShort(), 0x11u.toUShort(), true),
                RecordedKey(0x002Eu.toUShort(), 0x43u.toUShort(), true),
                RecordedKey(0x002Eu.toUShort(), 0x43u.toUShort(), false),
                RecordedKey(0x001Du.toUShort(), 0x11u.toUShort(), false),
            ),
            events,
        )

        // Alt+Tab tap emits: LAlt DOWN -> Tab DOWN -> Tab UP -> LAlt UP
        events.clear()
        tracker.triggerTap(altTab)
        assertEquals(
            listOf(
                RecordedKey(0x0038u.toUShort(), 0x12u.toUShort(), true),
                RecordedKey(0x000Fu.toUShort(), 0x09u.toUShort(), true),
                RecordedKey(0x000Fu.toUShort(), 0x09u.toUShort(), false),
                RecordedKey(0x0038u.toUShort(), 0x12u.toUShort(), false),
            ),
            events,
        )

        // Overlapping Ctrl+C and Ctrl+V keeps LCtrl held until both release
        events.clear()
        tracker.onPress(ctrlC)
        tracker.onPress(ctrlV)
        assertEquals(2, tracker.activeCount())
        tracker.onRelease(ctrlC)
        assertEquals(1, tracker.activeCount())
        // Only C UP should have emitted so far; LCtrl remains held for Ctrl+V
        assertEquals(
            listOf(
                RecordedKey(0x001Du.toUShort(), 0x11u.toUShort(), true),
                RecordedKey(0x002Eu.toUShort(), 0x43u.toUShort(), true),
                RecordedKey(0x002Fu.toUShort(), 0x56u.toUShort(), true),
                RecordedKey(0x002Eu.toUShort(), 0x43u.toUShort(), false),
            ),
            events,
        )
        tracker.onRelease(ctrlV)
        assertEquals(0, tracker.activeCount())
        assertEquals(RecordedKey(0x002Fu.toUShort(), 0x56u.toUShort(), false), events[4])
        assertEquals(RecordedKey(0x001Du.toUShort(), 0x11u.toUShort(), false), events[5])

        // releaseAll() releases held keys and modifiers in reverse order
        events.clear()
        assertEquals(0xE05Bu.toUShort(), winKey.scancode)
        tracker.onPress(winKey)
        tracker.onPress(ctrlC)
        assertEquals(2, tracker.activeCount())

        tracker.releaseAll()
        assertEquals(0, tracker.activeCount())
        assertEquals(
            listOf(
                RecordedKey(0xE05Bu.toUShort(), 0x5Bu.toUShort(), true),
                RecordedKey(0x001Du.toUShort(), 0x11u.toUShort(), true),
                RecordedKey(0x002Eu.toUShort(), 0x43u.toUShort(), true),
                RecordedKey(0x002Eu.toUShort(), 0x43u.toUShort(), false),
                RecordedKey(0x001Du.toUShort(), 0x11u.toUShort(), false),
                RecordedKey(0xE05Bu.toUShort(), 0x5Bu.toUShort(), false),
            ),
            events,
        )
    }

    @Test
    fun `formatSessionState renders human-readable labels for all variants`() {
        val states = listOf(
            FfiSessionState.Disconnected,
            FfiSessionState.Connecting,
            FfiSessionState.WaitingForPeer,
            FfiSessionState.Authenticating,
            FfiSessionState.Pairing,
            FfiSessionState.Connected(FfiTransportKind.WSS),
            FfiSessionState.Reconnecting(attempt = 2u, nextRetryMs = 500uL),
            FfiSessionState.AuthRejected(FfiAuthRejectCode.DEVICE_REVOKED, "device revoked"),
            FfiSessionState.Replaced,
            FfiSessionState.Failed("timeout"),
        )
        for (state in states) {
            val formatted = formatSessionState(state)
            assertTrue(formatted.isNotBlank())
            assertFalse("Raw JVM object hash leaked in '$formatted'", formatted.contains("FfiSessionState$"))
        }
        assertEquals("Disconnected", formatSessionState(FfiSessionState.Disconnected))
        assertEquals("Auth Rejected: device revoked", formatSessionState(FfiSessionState.AuthRejected(FfiAuthRejectCode.DEVICE_REVOKED, "device revoked")))
    }

    @Test
    fun `orb layout clamps inside bounds across orientation changes and snaps to nearest edge`() {
        val snappedLeft = OrbLayoutHelper.snapToHorizontalEdge(
            x = 200f,
            y = 1800f,
            containerWidth = 1080f,
            containerHeight = 1920f,
            orbSizePx = 140f,
            marginPx = 24f,
        )
        assertEquals(24f, snappedLeft.x, 1e-3f)
        assertEquals(1920f - 140f - 24f, snappedLeft.y, 1e-3f)

        // Rotate from portrait (1080x1920) to landscape (1920x1080) -> y must clamp inside 1080
        val rotated = OrbLayoutHelper.snapToHorizontalEdge(
            x = 900f,
            y = snappedLeft.y,
            containerWidth = 1920f,
            containerHeight = 1080f,
            orbSizePx = 140f,
            marginPx = 24f,
        )
        assertTrue(rotated.y <= 1080f - 140f - 24f)
        assertTrue(rotated.x == 24f || rotated.x == 1920f - 140f - 24f)
    }

    @Test
    fun `sticky modifier tracker latches combo keys and auto-releases cleanly`() {
        data class KeyEvt(val scancode: UShort, val vk: UShort, val pressed: Boolean, val mods: UByte)

        val events = mutableListOf<KeyEvt>()
        val sender = object : KeyEventSender {
            override fun sendKeyEvent(scancode: UShort, vk: UShort, pressed: Boolean, modifiers: UByte) {
                events.add(KeyEvt(scancode, vk, pressed, modifiers))
            }

            override fun sendUnicodeText(text: String) = Unit
        }
        val sticky = StickyModifierTracker(sender)

        // Latch Ctrl, then type 'f' -> emits LCtrl DOWN, F DOWN, F UP, LCtrl UP and clears latch
        assertTrue(sticky.toggle(ShortcutCatalog.LCTRL))
        assertTrue(sticky.isActive(ShortcutCatalog.LCTRL))
        assertTrue(sticky.tryConsumeAsciiCombo("f"))
        assertFalse(sticky.hasAnyActive())
        assertEquals(
            listOf(
                KeyEvt(0x001Du.toUShort(), 0x11u.toUShort(), true, ShortcutCatalog.MOD_CTRL),
                KeyEvt(0x0021u.toUShort(), 0x46u.toUShort(), true, ShortcutCatalog.MOD_CTRL),
                KeyEvt(0x0021u.toUShort(), 0x46u.toUShort(), false, ShortcutCatalog.MOD_CTRL),
                KeyEvt(0x001Du.toUShort(), 0x11u.toUShort(), false, 0u),
            ),
            events,
        )

        // Latch Ctrl + Shift then releaseAll -> releases in reverse order (Shift UP then Ctrl UP)
        events.clear()
        sticky.toggle(ShortcutCatalog.LCTRL)
        sticky.toggle(ShortcutCatalog.LSHIFT)
        assertEquals(
            (ShortcutCatalog.MOD_CTRL.toInt() or ShortcutCatalog.MOD_SHIFT.toInt()).toUByte(),
            sticky.activeMask(),
        )
        sticky.releaseAll()
        assertFalse(sticky.hasAnyActive())
        assertEquals(0x002Au.toUShort(), events[events.size - 2].scancode)
        assertFalse(events[events.size - 2].pressed)
        assertEquals(0x001Du.toUShort(), events.last().scancode)
        assertFalse(events.last().pressed)
    }

    @Test
    fun `radial virtual mouse hit test classifies all five petals and outer rim accurately`() {
        val centerR = 30f
        val outerR = 88f
        assertEquals(RadialMouseZone.CENTER_MOVE, RadialMouseHitTest.hitZone(0f, 0f, centerR, outerR))
        assertEquals(RadialMouseZone.CENTER_MOVE, RadialMouseHitTest.hitZone(15f, -15f, centerR, outerR))
        assertEquals(RadialMouseZone.SCROLL_TOP, RadialMouseHitTest.hitZone(0f, -60f, centerR, outerR))
        assertEquals(RadialMouseZone.LEFT_BUTTON, RadialMouseHitTest.hitZone(-60f, 0f, centerR, outerR))
        assertEquals(RadialMouseZone.RIGHT_BUTTON, RadialMouseHitTest.hitZone(60f, 0f, centerR, outerR))
        assertEquals(RadialMouseZone.MIDDLE_BUTTON, RadialMouseHitTest.hitZone(0f, 60f, centerR, outerR))
        assertEquals(RadialMouseZone.OUTSIDE, RadialMouseHitTest.hitZone(95f, 0f, centerR, outerR))
        assertEquals(RadialMouseZone.OUTSIDE, RadialMouseHitTest.hitZone(-70f, -70f, centerR, outerR))
    }

    @Test
    fun `classic physical virtual mouse hit test classifies buttons wheel palm and outside`() {
        val w = 100f
        val h = 140f
        assertEquals(ClassicMouseZone.LEFT_BUTTON, ClassicMouseHitTest.hitZone(20f, 35f, w, h))
        assertEquals(ClassicMouseZone.RIGHT_BUTTON, ClassicMouseHitTest.hitZone(80f, 35f, w, h))
        assertEquals(ClassicMouseZone.SCROLL_WHEEL, ClassicMouseHitTest.hitZone(50f, 40f, w, h))
        assertEquals(ClassicMouseZone.PALM_MOVE, ClassicMouseHitTest.hitZone(50f, 110f, w, h))
        assertEquals(ClassicMouseZone.PALM_MOVE, ClassicMouseHitTest.hitZone(15f, 95f, w, h))
        assertEquals(ClassicMouseZone.OUTSIDE, ClassicMouseHitTest.hitZone(-1f, 50f, w, h))
        assertEquals(ClassicMouseZone.OUTSIDE, ClassicMouseHitTest.hitZone(50f, 141f, w, h))
        assertEquals(ClassicMouseZone.OUTSIDE, ClassicMouseHitTest.hitZone(Float.NaN, 50f, w, h))
    }

    @Test
    fun `system quick actions catalog covers core editing and windows shortcuts`() {
        val ids = ShortcutCatalog.systemQuickActions.map { it.id }.toSet()
        assertTrue(ids.containsAll(listOf("ctrl_x", "ctrl_c", "ctrl_v", "ctrl_a", "ctrl_z", "task_mgr", "snip", "win_l")))
        assertEquals(14, ShortcutCatalog.systemQuickActions.size)
    }
}
