package com.remotedesktop.client.ui

import androidx.compose.ui.geometry.Offset
import com.remotedesktop.client.ui.liquid.AxisLockDecision
import com.remotedesktop.client.ui.liquid.DragAxis
import com.remotedesktop.client.ui.liquid.DragAxisHelper
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.core_client_ffi.FfiAuthRejectCode
import uniffi.core_client_ffi.FfiMouseButton
import uniffi.core_client_ffi.FfiSessionState
import uniffi.core_client_ffi.FfiSessionStats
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
    fun `system quick actions catalog covers core editing and windows shortcuts`() {
        val ids = ShortcutCatalog.systemQuickActions.map { it.id }.toSet()
        assertTrue(ids.containsAll(listOf("ctrl_x", "ctrl_c", "ctrl_v", "ctrl_a", "ctrl_z", "task_mgr", "snip", "win_l")))
        assertEquals(14, ShortcutCatalog.systemQuickActions.size)
    }

    @Test
    fun `left edge 3-zone hit classification covers boundaries and invalid fractions`() {
        assertEquals(LeftEdgeZone.TOP_SHORTCUTS, WujieLeftEdgeHelper.classifyZone(-0.5f))
        assertEquals(LeftEdgeZone.TOP_SHORTCUTS, WujieLeftEdgeHelper.classifyZone(0.0f))
        assertEquals(LeftEdgeZone.TOP_SHORTCUTS, WujieLeftEdgeHelper.classifyZone(0.279f))
        assertEquals(LeftEdgeZone.MIDDLE_DISPLAYS, WujieLeftEdgeHelper.classifyZone(0.28f))
        assertEquals(LeftEdgeZone.MIDDLE_DISPLAYS, WujieLeftEdgeHelper.classifyZone(0.50f))
        assertEquals(LeftEdgeZone.MIDDLE_DISPLAYS, WujieLeftEdgeHelper.classifyZone(0.719f))
        assertEquals(LeftEdgeZone.BOTTOM_SYSTEM, WujieLeftEdgeHelper.classifyZone(0.72f))
        assertEquals(LeftEdgeZone.BOTTOM_SYSTEM, WujieLeftEdgeHelper.classifyZone(1.0f))
        assertEquals(LeftEdgeZone.BOTTOM_SYSTEM, WujieLeftEdgeHelper.classifyZone(1.5f))
        assertEquals(LeftEdgeZone.MIDDLE_DISPLAYS, WujieLeftEdgeHelper.classifyZone(Float.NaN))

        assertEquals(28f, WujieLeftEdgeHelper.computeLeftStripWidthDp(0f), 1e-4f)
        assertEquals(28f, WujieLeftEdgeHelper.computeLeftStripWidthDp(12f), 1e-4f)
        assertEquals(48f, WujieLeftEdgeHelper.computeLeftStripWidthDp(48f), 1e-4f)
        assertEquals(64f, WujieLeftEdgeHelper.computeLeftStripWidthDp(120f), 1e-4f)
        assertEquals(28f, WujieLeftEdgeHelper.computeLeftStripWidthDp(Float.NaN), 1e-4f)
    }

    @Test
    fun `left edge gesture disambiguates right-swipe drawer, left-swipe dismiss, vertical monitor switch, and diagonals`() {
        val slop = 28f

        // Sub-slop tap/jitter remains UNDECIDED
        assertEquals(LeftEdgeGesture.UNDECIDED, WujieLeftEdgeHelper.classifyGesture(10f, 4f, slop))
        assertEquals(LeftEdgeGesture.UNDECIDED, WujieLeftEdgeHelper.classifyGesture(0f, -20f, slop))
        assertEquals(LeftEdgeGesture.UNDECIDED, WujieLeftEdgeHelper.classifyGesture(Float.NaN, 50f, slop))

        // Right-swipe: dx > slop && dx > |dy| * 1.2
        assertEquals(LeftEdgeGesture.SWIPE_RIGHT_DRAWER, WujieLeftEdgeHelper.classifyGesture(40f, 10f, slop))
        assertEquals(LeftEdgeGesture.SWIPE_RIGHT_DRAWER, WujieLeftEdgeHelper.classifyGesture(40f, -30f, slop))
        // Ambiguous ~45-degree diagonal stays UNDECIDED
        assertEquals(LeftEdgeGesture.UNDECIDED, WujieLeftEdgeHelper.classifyGesture(40f, 38f, slop))

        // Left-swipe dismiss: dx < -slop && |dx| > |dy| * 1.2
        assertEquals(LeftEdgeGesture.SWIPE_LEFT_DISMISS, WujieLeftEdgeHelper.classifyGesture(-42f, 12f, slop))

        // Vertical monitor switch: |dy| > slop && |dy| > |dx| * 1.3
        assertEquals(LeftEdgeGesture.SWIPE_VERTICAL_MONITOR, WujieLeftEdgeHelper.classifyGesture(15f, -50f, slop))
        assertEquals(LeftEdgeGesture.SWIPE_VERTICAL_MONITOR, WujieLeftEdgeHelper.classifyGesture(10f, 55f, slop))
        assertEquals(LeftEdgeGesture.UNDECIDED, WujieLeftEdgeHelper.classifyGesture(35f, 40f, slop))

        // Monitor switch delta threshold (up = +1, down = -1)
        assertEquals(0, WujieLeftEdgeHelper.resolveMonitorSwitchDelta(-40f, 100f))
        assertEquals(1, WujieLeftEdgeHelper.resolveMonitorSwitchDelta(-100f, 100f))
        assertEquals(-1, WujieLeftEdgeHelper.resolveMonitorSwitchDelta(120f, 100f))

        // Instant cross-zone drawer switching and left-swipe dismissal
        var open: LeftEdgeZone? = null
        open = WujieLeftEdgeHelper.resolveDrawerTransition(open, LeftEdgeZone.TOP_SHORTCUTS, LeftEdgeGesture.SWIPE_RIGHT_DRAWER)
        assertEquals(LeftEdgeZone.TOP_SHORTCUTS, open)
        open = WujieLeftEdgeHelper.resolveDrawerTransition(open, LeftEdgeZone.BOTTOM_SYSTEM, LeftEdgeGesture.SWIPE_RIGHT_DRAWER)
        assertEquals(LeftEdgeZone.BOTTOM_SYSTEM, open)
        open = WujieLeftEdgeHelper.resolveDrawerTransition(open, LeftEdgeZone.BOTTOM_SYSTEM, LeftEdgeGesture.SWIPE_VERTICAL_MONITOR)
        assertEquals(LeftEdgeZone.BOTTOM_SYSTEM, open)
        open = WujieLeftEdgeHelper.resolveDrawerTransition(open, LeftEdgeZone.BOTTOM_SYSTEM, LeftEdgeGesture.SWIPE_LEFT_DISMISS)
        assertNull(open)

        // Single-monitor fallback & toast vs multi-monitor wrap-around
        val fallback = WujieLeftEdgeHelper.effectiveDisplays(emptyList(), 2560, 1600)
        assertEquals(1, fallback.size)
        assertEquals(2560, fallback[0].width)
        val singleOutcome = WujieLeftEdgeHelper.computeNextMonitor(fallback, activeIndex = 0, delta = 1)
        assertFalse(singleOutcome.changed)
        assertEquals(0, singleOutcome.nextIndex)
        assertEquals("当前主机仅 1 台显示器", singleOutcome.toastMessage)

        val dual = listOf(
            RemoteDisplayInfo(index = 0, name = "Primary", width = 1920, height = 1080, isPrimary = true),
            RemoteDisplayInfo(index = 1, name = "Secondary", left = -1920, top = 0, width = 1920, height = 1080, isPrimary = false),
        )
        val nextUp = WujieLeftEdgeHelper.computeNextMonitor(dual, activeIndex = 0, delta = 1)
        assertTrue(nextUp.changed)
        assertEquals(1, nextUp.nextIndex)
        assertEquals("已切换至显示器 2", nextUp.toastMessage)
        val wrapUp = WujieLeftEdgeHelper.computeNextMonitor(dual, activeIndex = 1, delta = 1)
        assertEquals(0, wrapUp.nextIndex)
        assertEquals("已切换至显示器 1", wrapUp.toastMessage)
        val wrapDown = WujieLeftEdgeHelper.computeNextMonitor(dual, activeIndex = 0, delta = -1)
        assertEquals(1, wrapDown.nextIndex)
    }

    @Test
    fun `right sidebar scroll strip disambiguates tap vs scroll, scales delta, flips natural scroll, and clamps thumb`() {
        val slopPx = 36f // 12dp @ 3x density
        assertFalse(RightBarScrollHelper.shouldEnterScrollMode(0f, slopPx))
        assertFalse(RightBarScrollHelper.shouldEnterScrollMode(35.9f, slopPx))
        assertFalse(RightBarScrollHelper.shouldEnterScrollMode(-35.9f, slopPx))
        assertTrue(RightBarScrollHelper.shouldEnterScrollMode(36f, slopPx))
        assertTrue(RightBarScrollHelper.shouldEnterScrollMode(-48f, slopPx))
        assertFalse(RightBarScrollHelper.shouldEnterScrollMode(Float.NaN, slopPx))

        // Natural scroll = true: dragging UP (dy < 0) yields negative wheel delta; DOWN (dy > 0) positive
        val (natUp, remUp) = RightBarScrollHelper.accumulateWheelDelta(
            prevAccumPx = 0f,
            dyPx = -30f,
            stepPx = 14f,
            naturalScroll = true,
            scrollSpeed = 1.0f,
            notchDelta = 90,
        )
        assertEquals((-180).toShort(), natUp)
        assertEquals(-2f, remUp, 1e-3f)

        // Natural scroll = false: dragging UP (dy < 0) flips to positive wheel delta
        val (classicUp, _) = RightBarScrollHelper.accumulateWheelDelta(
            prevAccumPx = 0f,
            dyPx = -30f,
            stepPx = 14f,
            naturalScroll = false,
            scrollSpeed = 1.0f,
            notchDelta = 90,
        )
        assertEquals(180.toShort(), classicUp)

        // Scroll speed multiplier scales notch emission and clamps at ±600
        val (fastDown, _) = RightBarScrollHelper.accumulateWheelDelta(
            prevAccumPx = 0f,
            dyPx = 28f,
            stepPx = 14f,
            naturalScroll = true,
            scrollSpeed = 2.0f,
            notchDelta = 90,
        )
        assertEquals(360.toShort(), fastDown)
        val (clamped, _) = RightBarScrollHelper.accumulateWheelDelta(
            prevAccumPx = 0f,
            dyPx = 5000f,
            stepPx = 14f,
            naturalScroll = true,
            scrollSpeed = 3.0f,
            notchDelta = 90,
        )
        assertEquals(RightBarScrollHelper.MAX_WHEEL_DELTA.toShort(), clamped)

        // Thumb Y clamping inside track
        assertEquals(20f, RightBarScrollHelper.computeThumbTopPx(0f, 1000f, 180f, 20f), 1e-3f)
        assertEquals(410f, RightBarScrollHelper.computeThumbTopPx(500f, 1000f, 180f, 20f), 1e-3f)
        assertEquals(800f, RightBarScrollHelper.computeThumbTopPx(1200f, 1000f, 180f, 20f), 1e-3f)
    }

    @Test
    fun `radial mouse raw drag tracker isolates active pointerId and button ref-counter avoids stuck buttons`() {
        val tracker = RadialMouseRawDragTracker()
        assertFalse(tracker.isActive())
        assertTrue(tracker.begin(pointerId = 1, rawX = 500f, rawY = 400f))
        // Secondary finger landing simultaneously must NOT hijack active pointer
        assertFalse(tracker.begin(pointerId = 2, rawX = 100f, rawY = 100f))
        assertNull(tracker.move(pointerId = 2, rawX = 250f, rawY = 250f))
        assertEquals(Offset(15f, -10f), tracker.move(pointerId = 1, rawX = 515f, rawY = 390f))
        // Lifting secondary finger does NOT end primary drag
        assertFalse(tracker.endIfMatches(2))
        assertTrue(tracker.isActive())
        assertTrue(tracker.endIfMatches(1))
        assertFalse(tracker.isActive())

        // All three button petals support held-petal dragging
        assertTrue(RadialMouseHitTest.isDraggableButtonZone(RadialMouseZone.LEFT_BUTTON))
        assertTrue(RadialMouseHitTest.isDraggableButtonZone(RadialMouseZone.RIGHT_BUTTON))
        assertTrue(RadialMouseHitTest.isDraggableButtonZone(RadialMouseZone.MIDDLE_BUTTON))
        assertFalse(RadialMouseHitTest.isDraggableButtonZone(RadialMouseZone.SCROLL_TOP))
        assertEquals(FfiMouseButton.MIDDLE, RadialMouseHitTest.mouseButtonForZone(RadialMouseZone.MIDDLE_BUTTON))

        // Ref-counted overlapping widget + left-bar triggers emit matched DOWN/UP with zero stuck buttons
        val dispatched = mutableListOf<Pair<FfiMouseButton, Boolean>>()
        val refCounter = RadialMouseButtonRefCounter()
        assertTrue(refCounter.setSource("widget", FfiMouseButton.LEFT) { b, p -> dispatched.add(b to p) })
        assertTrue(refCounter.setSource("leftbar_left", FfiMouseButton.LEFT) { b, p -> dispatched.add(b to p) })
        assertEquals(listOf(FfiMouseButton.LEFT to true), dispatched)
        // Releasing widget while left thumb holds leftbar_left keeps LEFT down
        assertTrue(refCounter.setSource("widget", null) { b, p -> dispatched.add(b to p) })
        assertEquals(1, dispatched.size)
        // Simultaneous RIGHT press on leftbar_right tracks independently
        assertTrue(refCounter.setSource("leftbar_right", FfiMouseButton.RIGHT) { b, p -> dispatched.add(b to p) })
        assertTrue(refCounter.isButtonHeld(FfiMouseButton.LEFT))
        assertTrue(refCounter.isButtonHeld(FfiMouseButton.RIGHT))
        // releaseAll (e.g. ACTION_CANCEL / collapse / dispose) releases both cleanly
        refCounter.releaseAll { b, p -> dispatched.add(b to p) }
        assertFalse(refCounter.isAnyPressed())
        assertTrue(dispatched.contains(FfiMouseButton.LEFT to false))
        assertTrue(dispatched.contains(FfiMouseButton.RIGHT to false))
    }

    @Test
    fun `radial mouse keeps wheel rigidly locked to cursor across all four edges and corners with zero drift`() {
        val containerW = 2400f
        val containerH = 1080f
        val wheelSize = 456f // 152dp @ 3x
        val sidebarW = 174f  // 58dp @ 3x
        val margin = 24f     // 8dp @ 3x
        val leadX = 6f       // 2dp @ 3x
        val leadY = 6f       // 2dp @ 3x

        fun verifyLocked(cursorUx: Float, cursorUy: Float): Offset {
            val shift = RadialMouseLayoutHelper.computeEdgeShift(
                cursorUnshiftedX = cursorUx,
                cursorUnshiftedY = cursorUy,
                leadX = leadX,
                leadY = leadY,
                wheelSizePx = wheelSize,
                containerWidthPx = containerW,
                containerHeightPx = containerH,
                rightSidebarWidthPx = sidebarW,
                marginPx = margin,
                expanded = true,
            )
            val visualCursor = Offset(cursorUx + shift.x, cursorUy + shift.y)
            val visualWheel = RadialMouseLayoutHelper.computeRigidWheelTopLeft(
                cursorUnshiftedX = cursorUx,
                cursorUnshiftedY = cursorUy,
                edgeShift = shift,
                leadX = leadX,
                leadY = leadY,
            )
            // Invariant 1: Wheel is ALWAYS rigidly locked at visualCursor + (leadX, leadY)
            assertEquals(visualCursor.x + leadX, visualWheel.x, 1e-3f)
            assertEquals(visualCursor.y + leadY, visualWheel.y, 1e-3f)
            // Invariant 2: Entire wheel stays completely visible and clear of the right sidebar
            assertTrue("wheel left >= margin (${visualWheel.x})", visualWheel.x >= margin - 1e-3f)
            assertTrue(
                "wheel right <= containerW - sidebarW - margin (${visualWheel.x + wheelSize})",
                visualWheel.x + wheelSize <= containerW - sidebarW - margin + 1e-3f,
            )
            assertTrue("wheel top >= margin (${visualWheel.y})", visualWheel.y >= margin - 1e-3f)
            assertTrue(
                "wheel bottom <= containerH - margin (${visualWheel.y + wheelSize})",
                visualWheel.y + wheelSize <= containerH - margin + 1e-3f,
            )
            return shift
        }

        // 1. Mid-screen -> zero shift
        val centerShift = verifyLocked(1200f, 540f)
        assertEquals(Offset.Zero, centerShift)

        // 2. Bottom Windows taskbar (ny = 1.0) -> desktop glides UP synchronously
        val taskbarShift = verifyLocked(1200f, 1080f)
        assertEquals(0f, taskbarShift.x, 1e-3f)
        assertTrue("Bottom edge must shift canvas upward (${taskbarShift.y})", taskbarShift.y < -400f)

        // 3. Top-right window close button (nx = 1.0, ny = 0.0 on 16:10 desktop ending at x = 2064)
        val topRightShift = verifyLocked(2064f, 0f)
        assertTrue("Right edge must shift canvas left (${topRightShift.x})", topRightShift.x < -200f)
        assertEquals(18f, topRightShift.y, 1e-3f) // gentle downward margin nudge

        // 4. Bottom-right system tray corner -> simultaneous 2D shift
        val bottomRightShift = verifyLocked(2064f, 1080f)
        assertTrue(bottomRightShift.x < -200f)
        assertTrue(bottomRightShift.y < -400f)

        // 5. Left edge (x = 0) -> shifts slightly right so wheel stays inside margin
        val leftShift = verifyLocked(0f, 500f)
        assertEquals(18f, leftShift.x, 1e-3f)
        assertEquals(0f, leftShift.y, 1e-3f)

        // 6. Pulling back to center immediately returns to exact Offset.Zero (zero cumulative drift!)
        assertEquals(Offset.Zero, verifyLocked(1200f, 540f))

        // 7. Collapsing wheel immediately resets shift to exact Offset.Zero
        assertEquals(
            Offset.Zero,
            RadialMouseLayoutHelper.computeEdgeShift(
                cursorUnshiftedX = 2064f,
                cursorUnshiftedY = 1080f,
                leadX = leadX,
                leadY = leadY,
                wheelSizePx = wheelSize,
                containerWidthPx = containerW,
                containerHeightPx = containerH,
                rightSidebarWidthPx = sidebarW,
                marginPx = margin,
                expanded = false,
            ),
        )

        // 8. Collapsed mouse icon still clamps clear of left edge strip and handles narrow viewports safely
        val leftStripPx = 180f
        val clampedCollapsed = RadialMouseLayoutHelper.clampCollapsedPos(
            pos = Offset(0f, 500f),
            collapsedSizePx = 138f,
            containerWidthPx = containerW,
            containerHeightPx = containerH,
            rightSidebarWidthPx = sidebarW,
            marginPx = margin,
            leftBarWidthPx = leftStripPx,
        )
        assertTrue(
            "Collapsed mouse icon must clamp clear of left strip (${clampedCollapsed.x} < ${leftStripPx + margin})",
            clampedCollapsed.x >= leftStripPx + margin,
        )
        val narrowCollapsed = RadialMouseLayoutHelper.clampCollapsedPos(
            pos = Offset(0f, 0f),
            collapsedSizePx = 138f,
            containerWidthPx = 220f,
            containerHeightPx = 300f,
            rightSidebarWidthPx = 100f,
            marginPx = 16f,
            leftBarWidthPx = 180f,
        )
        assertTrue(narrowCollapsed.x.isFinite() && narrowCollapsed.x >= 16f)
    }

    @Test
    fun `radial scroll top midpoint, default right-edge orb placement, RTT EWMA display, and drag axis lock work accurately`() {
        // 1. Balanced SCROLL_TOP midpoint
        val midY = RadialMouseHitTest.scrollTopMidLocalY(centerRadiusPx = 26f, outerRadiusPx = 76f)
        assertEquals(25f, midY, 1e-3f)
        assertEquals(120.toShort(), RadialMouseHitTest.scrollTopTapDelta(10f, 26f, 76f))
        assertEquals((-120).toShort(), RadialMouseHitTest.scrollTopTapDelta(40f, 26f, 76f))

        // 2. Default collapsed orb initializes on RIGHT edge clear of sidebar & preserves normalized pos on rotation
        val rightEdgePos = RadialMouseLayoutHelper.defaultCollapsedPos(
            collapsedSizePx = 138f,
            containerWidthPx = 2400f,
            containerHeightPx = 1080f,
            rightSidebarWidthPx = 174f,
            marginPx = 36f,
            leftBarWidthPx = 180f,
            verticalBias = 0.5f,
        )
        assertTrue("Collapsed orb must initialize on RIGHT side (${rightEdgePos.x})", rightEdgePos.x > 1800f)
        assertTrue("Collapsed orb must clear right sidebar", rightEdgePos.x + 138f <= 2400f - 174f)

        val (nx, ny) = RadialMouseLayoutHelper.toNormalizedPos(
            pos = rightEdgePos,
            collapsedSizePx = 138f,
            containerWidthPx = 2400f,
            containerHeightPx = 1080f,
            rightSidebarWidthPx = 174f,
            marginPx = 36f,
            leftBarWidthPx = 180f,
        )
        assertEquals(1.0f, nx, 1e-3f)
        assertEquals(0.5f, ny, 1e-3f)
        val rotated = RadialMouseLayoutHelper.fromNormalizedPos(
            normX = nx,
            normY = ny,
            collapsedSizePx = 138f,
            containerWidthPx = 1080f,
            containerHeightPx = 2400f,
            rightSidebarWidthPx = 174f,
            marginPx = 36f,
            leftBarWidthPx = 0f,
        )
        assertTrue("Normalized right-edge pos stays on right after rotation", rotated.x > 700f)

        // 3. Smoothed EWMA RTT formatting (fallback to lastRttMs only when ewmaRttMs <= 0)
        val spikyStats = FfiSessionStats(
            ewmaRttMs = 164.6,
            lastRttMs = 537uL,
            minRttMs = 152uL,
            activeTransport = FfiTransportKind.TCP_RELAY,
            rxBitrateKbps = 8000u,
            rxFps = 60.0,
            rxVideoFrames = 1200uL,
            rxBytes = 1024uL,
            txBytes = 512uL,
            reconnectCount = 0u,
        )
        assertEquals(165L, resolveDisplayRttMs(spikyStats))
        val coldStats = spikyStats.copy(ewmaRttMs = 0.0, lastRttMs = 180uL)
        assertEquals(180L, resolveDisplayRttMs(coldStats))

        // 4. DragAxisHelper directional axis lock
        val slop = 24f
        assertEquals(AxisLockDecision.UNDECIDED, DragAxisHelper.decide(12f, 5f, slop, DragAxis.HORIZONTAL_ONLY))
        assertEquals(AxisLockDecision.ABORT_VERTICAL, DragAxisHelper.decide(15f, 30f, slop, DragAxis.HORIZONTAL_ONLY))
        assertEquals(AxisLockDecision.ABORT_VERTICAL, DragAxisHelper.decide(0f, -26f, slop, DragAxis.HORIZONTAL_ONLY))
        assertEquals(AxisLockDecision.LOCK_HORIZONTAL, DragAxisHelper.decide(35f, 10f, slop, DragAxis.HORIZONTAL_ONLY))
        assertEquals(AxisLockDecision.UNDECIDED, DragAxisHelper.decide(30f, 28f, slop, DragAxis.HORIZONTAL_ONLY))
    }
}
