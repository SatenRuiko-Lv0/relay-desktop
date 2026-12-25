package com.remotedesktop.client.ui

import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.unit.dp
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.core_client_ffi.FfiAuthRejectCode
import uniffi.core_client_ffi.FfiDirectPathKind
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
    fun `drawer width helper preserves 44dp scrim on 360dp portrait and caps at 304dp`() {
        val narrow = computeDrawerWidthDp(containerWidthDp = 360.dp, rightReservedDp = 54.dp, safeStartDp = 0.dp)
        assertEquals(262.dp, narrow)
        val wide = computeDrawerWidthDp(containerWidthDp = 915.dp, rightReservedDp = 90.dp, safeStartDp = 36.dp)
        assertEquals(304.dp, wide)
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
    fun `effectiveRemoteDisplays falls back to synthetic primary display when host omits list`() {
        val fallback = effectiveRemoteDisplays(emptyList(), 2560, 1600)
        assertEquals(1, fallback.size)
        assertEquals(2560, fallback[0].width)
        assertTrue(fallback[0].isPrimary)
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
            directPath = FfiDirectPathKind.NONE,
            directControlActive = false,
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
    }

    @Test
    fun `stateful edge shift enforces dead-zone hysteresis, zero top black gap, Mode A right edge, and unclipped portrait reach`() {
        val wheelSize = 408f // 136dp @ 3x
        val minX = 18f       // 6dp @ 3x
        val maxX = 2382f     // 2400 - 18 (Mode A: allows transient overlap over right sidebar)
        val minY = 0f        // safeTop == 0 -> shiftY <= 0 invariant
        val maxY = 1062f     // 1080 - 18
        val fitLeft = 336f
        val fitTop = 0f
        val fitRight = 2064f
        val fitBottom = 1080f

        fun step(cur: Offset, ux: Float, uy: Float, expanded: Boolean = true): Offset =
            RadialMouseLayoutHelper.stepStatefulEdgeShift(
                currentShift = cur,
                cursorUnshiftedX = ux,
                cursorUnshiftedY = uy,
                leadX = 0f,
                leadY = 0f,
                wheelSizePx = wheelSize,
                fitLeft = fitLeft,
                fitTop = fitTop,
                fitRight = fitRight,
                fitBottom = fitBottom,
                minX = minX,
                minY = minY,
                maxX = maxX,
                maxY = maxY,
                expanded = expanded,
            )

        // 1. Mid-screen dead-zone stays strictly at Offset.Zero
        val midShift = step(Offset.Zero, 1200f, 540f)
        assertEquals(Offset.Zero, midShift)

        // 2. Dragging down to bottom Windows taskbar (uy = 1080) shifts desktop UP cleanly so wheelBottom == maxY
        val bottomShift = step(midShift, 1200f, 1080f)
        assertEquals(0f, bottomShift.x, 1e-3f)
        assertEquals(maxY - (1080f + wheelSize), bottomShift.y, 1e-3f) // -426f
        assertEquals(maxY, 1080f + bottomShift.y + wheelSize, 1e-3f)

        // 3. Lifting thumb or nudging upward to aim at taskbar icon stays FROZEN in dead-zone (zero snap-back!)
        val aimNudgeShift = step(bottomShift, 1200f, 1020f)
        assertEquals(bottomShift, aimNudgeShift)
        val innerPullShift = step(aimNudgeShift, 1200f, 600f)
        assertEquals(bottomShift, innerPullShift)

        // 4. Pulling all the way to the top edge (uy = 0) smoothly unwinds back to exact 0f (never positive!)
        val partialUnwind = step(innerPullShift, 1200f, 300f)
        assertTrue("Partial unwind moves smoothly toward 0 (${partialUnwind.y})", partialUnwind.y > bottomShift.y && partialUnwind.y < 0f)
        val topShift = step(partialUnwind, 1200f, 0f)
        assertEquals(0f, topShift.y, 1e-3f) // top-edge shiftY == 0 invariant (no top black gap!)

        // 5. Mode A right-edge shift: top-right close button (ux = 2064, uy = 0) needs only -90px shift
        val rightEdgeShift = step(Offset.Zero, 2064f, 0f)
        assertEquals(-90f, rightEdgeShift.x, 1e-3f)
        assertEquals(0f, rightEdgeShift.y, 1e-3f)
        assertEquals(maxX, 2064f + rightEdgeShift.x + wheelSize, 1e-3f)

        // 6. Portrait narrow viewport (900x2000, video 0..900 x 700..1206) exceeds old 0.40f*900=360px cap without clipping!
        val portraitShift = RadialMouseLayoutHelper.stepStatefulEdgeShift(
            currentShift = Offset.Zero,
            cursorUnshiftedX = 900f,
            cursorUnshiftedY = 1206f,
            leadX = 0f,
            leadY = 0f,
            wheelSizePx = 408f,
            fitLeft = 0f,
            fitTop = 700f,
            fitRight = 900f,
            fitBottom = 1206f,
            minX = 18f,
            minY = 96f,
            maxX = 882f,
            maxY = 1982f,
            expanded = true,
        )
        assertEquals(-426f, portraitShift.x, 1e-3f) // -426 exceeds old -360 cap!
        assertEquals(882f, 900f + portraitShift.x + 408f, 1e-3f)
        assertEquals(0f, portraitShift.y, 1e-3f)

        // 7. Collapse resets immediately to Offset.Zero
        assertEquals(Offset.Zero, step(bottomShift, 1200f, 1080f, expanded = false))
    }

    @Test
    fun `single-axis edge push gain stays 1to1 in interior and boosts 2_4x only when pushing parked edge`() {
        val wheelSize = 408f
        val minX = 18f
        val minY = 0f
        val maxX = 2382f
        val maxY = 1062f

        // 1. Interior -> strictly 1:1 on both axes
        val interior = RadialMouseLayoutHelper.computeEdgePushGain(
            delta = Offset(10f, 12f),
            wheelLeft = 900f,
            wheelTop = 400f,
            wheelSizePx = wheelSize,
            minX = minX,
            minY = minY,
            maxX = maxX,
            maxY = maxY,
            cursorNormX = 0.5f,
            cursorNormY = 0.5f,
        )
        assertEquals(Offset(10f, 12f), interior)

        // 2. Parked at bottom edge (wheelTop + 408 == 1062), pushing DOWN with cursorNormY < 0.999 -> Y boosted 2.4x, X stays 1:1
        val pushBottom = RadialMouseLayoutHelper.computeEdgePushGain(
            delta = Offset(5f, 10f),
            wheelLeft = 900f,
            wheelTop = maxY - wheelSize,
            wheelSizePx = wheelSize,
            minX = minX,
            minY = minY,
            maxX = maxX,
            maxY = maxY,
            cursorNormX = 0.5f,
            cursorNormY = 0.65f,
        )
        assertEquals(5f, pushBottom.x, 1e-3f)
        assertEquals(24f, pushBottom.y, 1e-3f)

        // 3. Parked at bottom edge, pulling UP -> strictly 1:1
        val pullUp = RadialMouseLayoutHelper.computeEdgePushGain(
            delta = Offset(5f, -10f),
            wheelLeft = 900f,
            wheelTop = maxY - wheelSize,
            wheelSizePx = wheelSize,
            minX = minX,
            minY = minY,
            maxX = maxX,
            maxY = maxY,
            cursorNormX = 0.5f,
            cursorNormY = 0.65f,
        )
        assertEquals(Offset(5f, -10f), pullUp)

        // 4. Parked at bottom edge, already reached desktop bottom (cursorNormY == 1.0f) -> strictly 1:1
        val atDesktopBottom = RadialMouseLayoutHelper.computeEdgePushGain(
            delta = Offset(5f, 10f),
            wheelLeft = 900f,
            wheelTop = maxY - wheelSize,
            wheelSizePx = wheelSize,
            minX = minX,
            minY = minY,
            maxX = maxX,
            maxY = maxY,
            cursorNormX = 0.5f,
            cursorNormY = 1.0f,
        )
        assertEquals(Offset(5f, 10f), atDesktopBottom)

        // 5. Parked at right edge pushing RIGHT -> X boosted 2.4x, Y stays 1:1
        val pushRight = RadialMouseLayoutHelper.computeEdgePushGain(
            delta = Offset(10f, -4f),
            wheelLeft = maxX - wheelSize,
            wheelTop = 300f,
            wheelSizePx = wheelSize,
            minX = minX,
            minY = minY,
            maxX = maxX,
            maxY = maxY,
            cursorNormX = 0.85f,
            cursorNormY = 0.3f,
        )
        assertEquals(24f, pushRight.x, 1e-3f)
        assertEquals(-4f, pushRight.y, 1e-3f)
    }

    @Test
    fun `concentric expand clamps wheel inside safe box and maps 10_30 arrow tip with zero initial shift`() {
        val wheelR = 204f // 68dp @ 3x
        val minX = 18f
        val minY = 0f
        val maxX = 2382f
        val maxY = 1062f

        // 1. Interior orb opens strictly concentrically under thumb
        val orbMid = Offset(1800f, 540f)
        val midCenter = RadialMouseLayoutHelper.computeConcentricExpandWheelCenter(
            orbCenter = orbMid,
            wheelRadiusPx = wheelR,
            minX = minX,
            minY = minY,
            maxX = maxX,
            maxY = maxY,
        )
        assertEquals(orbMid, midCenter)
        val midArrow = RadialMouseLayoutHelper.computeExpandArrowTip(midCenter, wheelR)
        assertEquals(Offset(1800f - wheelR, 540f - wheelR), midArrow)

        // 2. Corner orb clamps wheelCenter strictly inside safe box so zero petals clip & shift starts at Zero
        val orbCorner = Offset(2340f, 1020f)
        val clampedCenter = RadialMouseLayoutHelper.computeConcentricExpandWheelCenter(
            orbCenter = orbCorner,
            wheelRadiusPx = wheelR,
            minX = minX,
            minY = minY,
            maxX = maxX,
            maxY = maxY,
        )
        assertEquals(maxX - wheelR, clampedCenter.x, 1e-3f)
        assertEquals(maxY - wheelR, clampedCenter.y, 1e-3f)
        val cornerArrow = RadialMouseLayoutHelper.computeExpandArrowTip(clampedCenter, wheelR)
        val initialShift = RadialMouseLayoutHelper.stepStatefulEdgeShift(
            currentShift = Offset.Zero,
            cursorUnshiftedX = cornerArrow.x,
            cursorUnshiftedY = cornerArrow.y,
            leadX = 0f,
            leadY = 0f,
            wheelSizePx = wheelR * 2f,
            fitLeft = 0f,
            fitTop = 0f,
            fitRight = 2400f,
            fitBottom = 1080f,
            minX = minX,
            minY = minY,
            maxX = maxX,
            maxY = maxY,
            expanded = true,
        )
        assertEquals(Offset.Zero, initialShift)
    }

    @Test
    fun `radial center guard zone, touch halo absorption, and SCROLL_TOP drag-vs-tap polarity are consistent`() {
        // 1. Enlarged 28dp (84px @ 3x) center guard absorbs 25dp..28.5dp gap as CENTER_MOVE
        val centerR = 84f
        val outerR = 204f
        val haloPx = 42f // 14dp @ 3x
        assertEquals(RadialMouseZone.CENTER_MOVE, RadialMouseHitTest.hitZone(81f, 0f, centerR, outerR))
        assertEquals(RadialMouseZone.RIGHT_BUTTON, RadialMouseHitTest.hitZone(88f, 0f, centerR, outerR))
        assertEquals(RadialMouseZone.OUTSIDE, RadialMouseHitTest.hitZone(215f, 0f, centerR, outerR))

        // 2. Anti-miss guard halo absorbs 0..14dp outside rim and lets touches beyond halo pass through
        assertFalse(RadialMouseHitTest.isInsideTouchHalo(190f, 0f, outerR, haloPx))
        assertTrue(RadialMouseHitTest.isInsideTouchHalo(215f, 0f, outerR, haloPx))
        assertTrue(RadialMouseHitTest.isInsideTouchHalo(245f, 0f, outerR, haloPx))
        assertFalse(RadialMouseHitTest.isInsideTouchHalo(252f, 0f, outerR, haloPx))

        // 3. SCROLL_TOP polarity: drag DOWN and lower-half tap produce SAME negative sign; drag UP and upper-half tap SAME positive sign
        val lowerHalfTap = RadialMouseHitTest.scrollTopTapDelta(localY = 95f, centerRadiusPx = centerR, outerRadiusPx = outerR)
        val upperHalfTap = RadialMouseHitTest.scrollTopTapDelta(localY = 20f, centerRadiusPx = centerR, outerRadiusPx = outerR)
        val (dragDownDelta, _) = RadialMouseHitTest.accumulateScrollTopDrag(
            prevAccumPx = 0f,
            dyPx = 40f,
            stepPx = 30f,
            scrollSpeed = 1.0f,
        )
        val (dragUpDelta, _) = RadialMouseHitTest.accumulateScrollTopDrag(
            prevAccumPx = 0f,
            dyPx = -40f,
            stepPx = 30f,
            scrollSpeed = 1.0f,
        )
        assertTrue("Lower-half tap must be negative ($lowerHalfTap)", lowerHalfTap < 0)
        assertTrue("Drag DOWN must match lower-half tap negative sign ($dragDownDelta)", dragDownDelta < 0)
        assertTrue("Upper-half tap must be positive ($upperHalfTap)", upperHalfTap > 0)
        assertTrue("Drag UP must match upper-half tap positive sign ($dragUpDelta)", dragUpDelta > 0)
    }

    @Test
    fun `IME canvas auto-lift raises bottom input fields above soft keyboard without disturbing top fields`() {
        val viewH = 1080f
        val imeH = 580f
        val clearance = 120f // 40dp @ 3x -> visibleBottom = 380f
        // 1. IME closed -> 0 shift
        assertEquals(0f, RadialMouseLayoutHelper.computeImeCanvasLiftY(980f, viewH, 0f, clearance), 1e-3f)
        // 2. Top URL bar (y = 120f <= 380f) -> stays put
        assertEquals(0f, RadialMouseLayoutHelper.computeImeCanvasLiftY(120f, viewH, imeH, clearance), 1e-3f)
        // 3. Mid-lower input field (y = 680f > 380f) -> lifts exactly -300f so field sits at y = 380f
        assertEquals(-300f, RadialMouseLayoutHelper.computeImeCanvasLiftY(680f, viewH, imeH, clearance), 1e-3f)
        // 4. Bottom chat input (y = 1020f) -> capped at -imeH (-580f) so no blank gap below keyboard
        assertEquals(-580f, RadialMouseLayoutHelper.computeImeCanvasLiftY(1020f, viewH, imeH, clearance), 1e-3f)
    }

    @Test
    fun `arrow tip guard bounds and rapid repeat-tap drag slop hysteresis work as expected`() {
        val haloPx = 54f // 18dp @ 3x
        val dpPx = 3f
        // Inside arrow tip box: 0..(haloPx + 22dp) x 0..(haloPx + 26dp)
        assertTrue(RadialMouseHitTest.isInsideArrowTipGuard(haloPx, haloPx, haloPx, dpPx))
        assertTrue(RadialMouseHitTest.isInsideArrowTipGuard(haloPx + 22f * dpPx, haloPx + 26f * dpPx, haloPx, dpPx))
        assertFalse(RadialMouseHitTest.isInsideArrowTipGuard(-1f, haloPx, haloPx, dpPx))
        assertFalse(RadialMouseHitTest.isInsideArrowTipGuard(haloPx + 23f * dpPx, haloPx, haloPx, dpPx))
        assertFalse(RadialMouseHitTest.isInsideArrowTipGuard(haloPx, haloPx + 27f * dpPx, haloPx, dpPx))
        assertFalse(RadialMouseHitTest.isInsideArrowTipGuard(Float.NaN, haloPx, haloPx, dpPx))

        val baseSlop = 42f // 14dp @ 3x
        // Same draggable button zone within 320ms -> 1.65x widened drag slop
        assertEquals(
            baseSlop * 1.65f,
            RadialMouseHitTest.effectiveButtonDragSlopPx(
                baseSlopPx = baseSlop,
                zone = RadialMouseZone.LEFT_BUTTON,
                lastUpZone = RadialMouseZone.LEFT_BUTTON,
                elapsedSinceUpMs = 180L,
            ),
            1e-3f,
        )
        assertEquals(
            baseSlop * 1.65f,
            RadialMouseHitTest.effectiveButtonDragSlopPx(
                baseSlopPx = baseSlop,
                zone = RadialMouseZone.RIGHT_BUTTON,
                lastUpZone = RadialMouseZone.RIGHT_BUTTON,
                elapsedSinceUpMs = 320L,
            ),
            1e-3f,
        )
        // Expired (> 320ms), different zone, or non-button zone -> base slop
        assertEquals(
            baseSlop,
            RadialMouseHitTest.effectiveButtonDragSlopPx(baseSlop, RadialMouseZone.LEFT_BUTTON, RadialMouseZone.LEFT_BUTTON, 321L),
            1e-3f,
        )
        assertEquals(
            baseSlop,
            RadialMouseHitTest.effectiveButtonDragSlopPx(baseSlop, RadialMouseZone.LEFT_BUTTON, RadialMouseZone.RIGHT_BUTTON, 100L),
            1e-3f,
        )
        assertEquals(
            baseSlop,
            RadialMouseHitTest.effectiveButtonDragSlopPx(baseSlop, RadialMouseZone.CENTER_MOVE, RadialMouseZone.CENTER_MOVE, 100L),
            1e-3f,
        )
    }

    @Test
    fun `display refresh rate helper picks exact multiple high refresh mode and falls back cleanly`() {
        assertEquals(
            120,
            com.remotedesktop.client.DisplayRefreshRateHelper.detectMaxRefreshHz(
                listOf(60f, 90f, 120f),
                fallbackHz = 60f,
            ),
        )
        assertEquals(
            60,
            com.remotedesktop.client.DisplayRefreshRateHelper.detectMaxRefreshHz(
                emptyList(),
                fallbackHz = Float.NaN,
            ),
        )
        val modes = listOf(
            com.remotedesktop.client.DisplayModeCandidate(1, 1080, 2400, 60f),
            com.remotedesktop.client.DisplayModeCandidate(2, 1080, 2400, 90f),
            com.remotedesktop.client.DisplayModeCandidate(3, 1080, 2400, 120f),
            com.remotedesktop.client.DisplayModeCandidate(4, 1440, 3200, 120f),
        )
        assertEquals(
            3,
            com.remotedesktop.client.DisplayRefreshRateHelper.selectBestModeId(modes, 1080, 2400, 120),
        )
        assertEquals(
            2,
            com.remotedesktop.client.DisplayRefreshRateHelper.selectBestModeId(modes, 1080, 2400, 90),
        )
        assertEquals(
            1,
            com.remotedesktop.client.DisplayRefreshRateHelper.selectBestModeId(modes, 1080, 2400, 60),
        )
        assertEquals(
            3,
            com.remotedesktop.client.DisplayRefreshRateHelper.selectBestModeId(modes, 1080, 2400, 144),
        )
    }

    @Test
    fun `buildDisplayConfig encodes Max FPS mode as 0 and drawer summary reflects negotiated fps`() {
        val maxState = ControlPanelUiState(selectedFps = 120, maxFpsMode = true)
        val maxCfg = buildDisplayConfig(maxState)
        assertEquals(0.toUByte(), maxCfg.fps)
        assertEquals("Max (120帧)", formatDrawerFpsSummary(maxState, 120))
        assertEquals("Max (90帧)", formatDrawerFpsSummary(maxState, 90))
        assertEquals("Max", formatDrawerFpsSummary(ControlPanelUiState(selectedFps = 0, maxFpsMode = true), 0))

        val fixedState = ControlPanelUiState(selectedFps = 90, maxFpsMode = false)
        val fixedCfg = buildDisplayConfig(fixedState)
        assertEquals(90.toUByte(), fixedCfg.fps)
        assertEquals("90帧", formatDrawerFpsSummary(fixedState, 120))
        assertEquals("60帧", formatDrawerFpsSummary(ControlPanelUiState(), 60))
    }

    @Test
    fun `resolveHostCardVisualState covers active locked screen_off privacy and cached fallback`() {
        val baseHost = uniffi.core_client_ffi.FfiOnlineHost(
            roomId = "room-1",
            hostName = "Desk-PC",
            hostIdPubHex = "bb".repeat(32),
            width = 2560u,
            height = 1600u,
            fps = 120u,
            inSession = false,
            activeClientName = null,
            onlineSinceMs = 100uL,
            locked = false,
            screenState = uniffi.core_client_ffi.FfiHostScreenState.ACTIVE,
            platform = "windows",
        )
        val bmp = io.mockk.mockk<androidx.compose.ui.graphics.ImageBitmap>(relaxed = true)

        // Active with live bitmap
        val activeLive = resolveHostCardVisualState(
            baseHost,
            com.remotedesktop.client.bridge.HostPreviewUiState(
                roomId = "room-1",
                screenState = uniffi.core_client_ffi.FfiHostScreenState.ACTIVE,
                bitmap = bmp,
            ),
        )
        assertTrue(activeLive.showLiveBitmap)
        assertEquals("实时预览", activeLive.badgeLabel)

        // Active with cached fallback
        val activeCached = resolveHostCardVisualState(
            baseHost,
            com.remotedesktop.client.bridge.HostPreviewUiState(
                roomId = "room-1",
                screenState = uniffi.core_client_ffi.FfiHostScreenState.ACTIVE,
                bitmap = bmp,
                isCachedFallback = true,
            ),
        )
        assertTrue(activeCached.showLiveBitmap)
        assertTrue(activeCached.isCachedFallback)
        assertEquals("在线 · 缓存", activeCached.badgeLabel)

        // Locked with live Winlogon bitmap (user explicitly requested live lock screen!)
        val lockedLive = resolveHostCardVisualState(
            baseHost.copy(locked = true, screenState = uniffi.core_client_ffi.FfiHostScreenState.LOCKED),
            com.remotedesktop.client.bridge.HostPreviewUiState(
                roomId = "room-1",
                screenState = uniffi.core_client_ffi.FfiHostScreenState.LOCKED,
                locked = true,
                bitmap = bmp,
            ),
        )
        assertTrue(lockedLive.showLiveBitmap)
        assertTrue(lockedLive.isLocked)
        assertEquals("已锁屏 · 实时", lockedLive.badgeLabel)

        // Locked without bitmap
        val lockedNoBmp = resolveHostCardVisualState(
            baseHost.copy(locked = true, screenState = uniffi.core_client_ffi.FfiHostScreenState.LOCKED),
            null,
        )
        assertFalse(lockedNoBmp.showLiveBitmap)
        assertEquals("已锁屏", lockedNoBmp.badgeLabel)

        // Screen off unlocked & locked
        val screenOff = resolveHostCardVisualState(
            baseHost,
            com.remotedesktop.client.bridge.HostPreviewUiState(
                roomId = "room-1",
                screenState = uniffi.core_client_ffi.FfiHostScreenState.SCREEN_OFF,
                locked = false,
                bitmap = bmp,
            ),
        )
        assertFalse(screenOff.showLiveBitmap)
        assertTrue(screenOff.isScreenOff)
        assertEquals("已息屏", screenOff.badgeLabel)

        val screenOffLocked = resolveHostCardVisualState(
            baseHost,
            com.remotedesktop.client.bridge.HostPreviewUiState(
                roomId = "room-1",
                screenState = uniffi.core_client_ffi.FfiHostScreenState.SCREEN_OFF,
                locked = true,
            ),
        )
        assertFalse(screenOffLocked.showLiveBitmap)
        assertEquals("息屏锁屏", screenOffLocked.badgeLabel)

        // Privacy blackout
        val privacy = resolveHostCardVisualState(
            baseHost,
            com.remotedesktop.client.bridge.HostPreviewUiState(
                roomId = "room-1",
                screenState = uniffi.core_client_ffi.FfiHostScreenState.PRIVACY_BLACKOUT,
                bitmap = bmp,
            ),
        )
        assertFalse(privacy.showLiveBitmap)
        assertTrue(privacy.isPrivacy)
        assertEquals("防窥黑屏", privacy.badgeLabel)

        // Active session overrides active badge label
        val inSession = resolveHostCardVisualState(
            baseHost.copy(inSession = true, activeClientName = "Pixel-9"),
            com.remotedesktop.client.bridge.HostPreviewUiState(
                roomId = "room-1",
                screenState = uniffi.core_client_ffi.FfiHostScreenState.ACTIVE,
                bitmap = bmp,
            ),
        )
        assertEquals("控制中 · Pixel-9", inSession.badgeLabel)
    }

    @Test
    fun `history helpers classify days format relative time duration id and transport labels`() {
        val tz = java.util.TimeZone.getTimeZone("Asia/Shanghai")
        val cal = java.util.Calendar.getInstance(tz).apply {
            set(2026, java.util.Calendar.DECEMBER, 24, 14, 30, 0)
            set(java.util.Calendar.MILLISECOND, 0)
        }
        val nowMs = cal.timeInMillis

        assertEquals(HistoryDayBucket.TODAY, classifyHistoryDayBucket(nowMs - 10_000L, nowMs, tz))
        assertEquals(HistoryDayBucket.YESTERDAY, classifyHistoryDayBucket(nowMs - 24L * 3600_000L, nowMs, tz))
        assertEquals(HistoryDayBucket.EARLIER, classifyHistoryDayBucket(nowMs - 3L * 24L * 3600_000L, nowMs, tz))

        assertEquals("刚刚", formatRelativeHistoryTime(nowMs - 30_000L, nowMs, tz))
        assertEquals("5 分钟前", formatRelativeHistoryTime(nowMs - 5L * 60_000L, nowMs, tz))
        assertEquals("10:30", formatRelativeHistoryTime(nowMs - 4L * 3600_000L, nowMs, tz))
        assertTrue(formatRelativeHistoryTime(nowMs - 24L * 3600_000L, nowMs, tz).startsWith("昨天 "))
        assertTrue(formatRelativeHistoryTime(nowMs - 3L * 24L * 3600_000L, nowMs, tz).contains("12月21日"))

        assertNull(formatHistoryDuration(0L))
        assertEquals("时长 45 秒", formatHistoryDuration(45L))
        assertEquals("时长 3 分钟", formatHistoryDuration(180L))
        assertEquals("时长 3 分 12 秒", formatHistoryDuration(192L))
        assertEquals("时长 2 小时 5 分", formatHistoryDuration(7500L))

        assertEquals("1234567890", abbreviateDeviceId("1234567890"))
        assertEquals("446d57…abcdef", abbreviateDeviceId("446d576e7a112233abcdef"))

        assertEquals("LAN 直连", formatHistoryTransportLabel(FfiTransportKind.TCP_RELAY, FfiDirectPathKind.LAN_DIRECT))
        assertEquals("P2P IPv6", formatHistoryTransportLabel(FfiTransportKind.TCP_RELAY, FfiDirectPathKind.P2P_IPV6))
        assertEquals("P2P IPv4", formatHistoryTransportLabel(FfiTransportKind.TCP_RELAY, FfiDirectPathKind.P2P_IPV4))
        assertEquals("LAN 直连", formatHistoryTransportLabel(FfiTransportKind.QUIC_LAN_DIRECT, FfiDirectPathKind.NONE))
        assertEquals("LAN 直连", formatHistoryTransportLabel(FfiTransportKind.NOISE_UDP_LAN_DIRECT, FfiDirectPathKind.NONE))
        assertEquals("0-RTT UDP", formatHistoryTransportLabel(FfiTransportKind.NOISE_UDP, FfiDirectPathKind.NONE))
        assertEquals("UDP 中继", formatHistoryTransportLabel(FfiTransportKind.QUIC, FfiDirectPathKind.NONE))
        assertEquals("0-RTT TCP", formatHistoryTransportLabel(FfiTransportKind.TCP_RELAY, FfiDirectPathKind.NONE))
        assertEquals("", formatHistoryTransportLabel(null, FfiDirectPathKind.NONE))
        assertEquals("0-RTT UDP", formatTransportLabel(FfiTransportKind.NOISE_UDP))
        assertEquals("LAN 直连", formatTransportLabel(FfiTransportKind.NOISE_UDP_LAN_DIRECT))
        assertTrue(isLanDirectTransport(FfiTransportKind.NOISE_UDP_LAN_DIRECT))
    }

    @Test
    fun `history scheme 1 helpers filter periods build 7 day bars compute direct pct and collapse by day host`() {
        val tz = java.util.TimeZone.getTimeZone("Asia/Shanghai")
        val cal = java.util.Calendar.getInstance(tz).apply {
            set(2026, java.util.Calendar.DECEMBER, 24, 15, 0, 0)
            set(java.util.Calendar.MILLISECOND, 0)
        }
        val nowMs = cal.timeInMillis
        val list = listOf(
            ConnectionHistoryEntry(id = 1, roomId = "r1", hostName = "HostA", connectedAtMs = nowMs - 10_000L, durationSec = 120, transportLabel = "LAN 直连"),
            ConnectionHistoryEntry(id = 2, roomId = "r1", hostName = "HostA", connectedAtMs = nowMs - 3600_000L, durationSec = 180, transportLabel = "P2P IPv6"),
            ConnectionHistoryEntry(id = 3, roomId = "r2", hostName = "HostB", connectedAtMs = nowMs - 2L * 86_400_000L, durationSec = 300, transportLabel = "极速中继"),
            ConnectionHistoryEntry(id = 4, roomId = "r2", hostName = "HostB", connectedAtMs = nowMs - 10L * 86_400_000L, durationSec = 60, transportLabel = "极速中继"),
        )

        assertEquals(2, filterHistoryByPeriod(list, HistoryPeriodFilter.TODAY, nowMs, tz).size)
        assertEquals(3, filterHistoryByPeriod(list, HistoryPeriodFilter.LAST_7_DAYS, nowMs, tz).size)
        assertEquals(4, filterHistoryByPeriod(list, HistoryPeriodFilter.ALL, nowMs, tz).size)

        val bars = computeSevenDayActivityBars(list, nowMs, tz)
        assertEquals(7, bars.size)
        assertTrue(bars.last().isToday)
        assertEquals("今", bars.last().label)
        assertEquals(2, bars.last().count)
        assertEquals(1, bars[4].count) // 2 days ago

        assertEquals(50, computeDirectPathPercent(list))
        assertEquals(0, computeDirectPathPercent(emptyList()))

        val groups = collapseHistoryByDayAndHost(list, nowMs, aliasByRoom = mapOf("r1" to "工作室"), timeZone = tz)
        assertEquals(3, groups.size)
        assertEquals("工作室", groups[0].hostName)
        assertEquals("今天", groups[0].dayLabel)
        assertEquals(2, groups[0].entries.size)
        assertEquals(300L, groups[0].totalDurationSec)
    }

    @Test
    fun `top-left cutout band reclaims center-left punch hole and protects corner cutouts`() {
        // Center-left punch-hole in landscape (y = 480..600) does NOT overlap top-left band (0..468)
        val centerPunch = listOf(CutoutRectPx(left = 0, top = 480, right = 110, bottom = 600))
        assertEquals(
            0,
            computeTopLeftOverlayStartPx(centerPunch, systemBarLeftPx = 0, viewWidthPx = 2400, topBandHeightPx = 468),
        )

        // Top-left corner punch-hole (y = 16..120) DOES overlap top-left band -> keep right clearance
        val cornerPunch = listOf(CutoutRectPx(left = 12, top = 16, right = 110, bottom = 120))
        assertEquals(
            110,
            computeTopLeftOverlayStartPx(cornerPunch, systemBarLeftPx = 0, viewWidthPx = 2400, topBandHeightPx = 468),
        )

        // Right-half cutout never pushes top-left controls
        val rightPunch = listOf(CutoutRectPx(left = 2290, top = 16, right = 2400, bottom = 120))
        assertEquals(
            0,
            computeTopLeftOverlayStartPx(rightPunch, systemBarLeftPx = 0, viewWidthPx = 2400, topBandHeightPx = 468),
        )
    }

    @Test
    fun `ViewportTransform safe-zone insets leave 16x10 unchanged and prevent overlap on 16x9 and 21x9`() {
        val insetL = 204f
        val insetR = 174f

        // 16:10 (2560x1600) on 2400x1080 -> default centered fit already clears both bars unchanged
        val vt16x10 = com.remotedesktop.client.input.ViewportTransform(
            viewWidth = 2400f,
            viewHeight = 1080f,
            videoWidth = 2560f,
            videoHeight = 1600f,
            contentInsetLeftPx = insetL,
            contentInsetRightPx = insetR,
        )
        val r16x10 = vt16x10.aspectFitRect()
        assertEquals(336f, r16x10.left, 0.5f)
        assertEquals(1728f, r16x10.width, 0.5f)
        assertEquals(1080f, r16x10.height, 0.5f)

        // 16:9 (1920x1080) on 2400x1080 -> shifts gently inside safe zone with FULL height (0 shrink!)
        val vt16x9 = com.remotedesktop.client.input.ViewportTransform(
            viewWidth = 2400f,
            viewHeight = 1080f,
            videoWidth = 1920f,
            videoHeight = 1080f,
            contentInsetLeftPx = insetL,
            contentInsetRightPx = insetR,
        )
        val r16x9 = vt16x9.aspectFitRect()
        assertEquals(1080f, r16x9.height, 0.5f)
        assertEquals(1920f, r16x9.width, 0.5f)
        assertTrue("16:9 left (${r16x9.left}) must clear $insetL", r16x9.left >= insetL - 0.5f)
        assertTrue("16:9 right (${r16x9.left + r16x9.width}) must clear ${2400f - insetR}", r16x9.left + r16x9.width <= 2400f - insetR + 0.5f)

        // 21:9 (2560x1080) on 2400x1080 -> scales cleanly inside [insetL, 2400 - insetR]
        val vt21x9 = com.remotedesktop.client.input.ViewportTransform(
            viewWidth = 2400f,
            viewHeight = 1080f,
            videoWidth = 2560f,
            videoHeight = 1080f,
            contentInsetLeftPx = insetL,
            contentInsetRightPx = insetR,
        )
        val r21x9 = vt21x9.aspectFitRect()
        assertTrue(r21x9.left >= insetL - 0.5f)
        assertTrue(r21x9.left + r21x9.width <= 2400f - insetR + 0.5f)

        // Coordinate mapping round-trips accurately at scale 1.0 and 2.5
        for (sc in listOf(1.0f, 2.5f)) {
            val zoomed = vt16x9.copy(scale = sc).clamped()
            val (sx, sy) = zoomed.normalizedToScreen(0.35f, 0.72f)
            val back = zoomed.screenToNormalized(sx, sy)
            assertEquals(0.35f, back.normX, 1e-3f)
            assertEquals(0.72f, back.normY, 1e-3f)
        }
    }

    @Test
    fun `parseHostPreviewContainer decodes RDMP v1 dual monitor, raw JPEG fallback, and rejects malformed`() {
        val jpeg1 = byteArrayOf(0xFF.toByte(), 0xD8.toByte(), 0x11, 0x22, 0xFF.toByte(), 0xD9.toByte())
        val jpeg2 = byteArrayOf(0xFF.toByte(), 0xD8.toByte(), 0x33, 0x44, 0x55, 0xFF.toByte(), 0xD9.toByte())

        fun packEntry(idx: Int, primary: Boolean, w: Int, h: Int, data: ByteArray): ByteArray {
            val out = ByteArray(11 + data.size)
            out[0] = idx.toByte()
            out[1] = if (primary) 1 else 0
            out[2] = ((w ushr 8) and 0xFF).toByte()
            out[3] = (w and 0xFF).toByte()
            out[4] = ((h ushr 8) and 0xFF).toByte()
            out[5] = (h and 0xFF).toByte()
            out[6] = 0
            val len = data.size
            out[7] = ((len ushr 24) and 0xFF).toByte()
            out[8] = ((len ushr 16) and 0xFF).toByte()
            out[9] = ((len ushr 8) and 0xFF).toByte()
            out[10] = (len and 0xFF).toByte()
            System.arraycopy(data, 0, out, 11, data.size)
            return out
        }

        val e1 = packEntry(0, true, 2560, 1600, jpeg1)
        val e2 = packEntry(1, false, 1920, 1080, jpeg2)
        val rdmp = byteArrayOf('R'.code.toByte(), 'D'.code.toByte(), 'M'.code.toByte(), 'P'.code.toByte(), 1, 2) + e1 + e2

        val parsed = com.remotedesktop.client.bridge.parseHostPreviewContainer(rdmp)
        assertEquals(2, parsed.size)
        assertEquals(0, parsed[0].monitorIndex)
        assertTrue(parsed[0].isPrimary)
        assertEquals(2560, parsed[0].width)
        assertEquals(1600, parsed[0].height)
        assertTrue(parsed[0].jpegBytes.contentEquals(jpeg1))
        assertEquals(1, parsed[1].monitorIndex)
        assertFalse(parsed[1].isPrimary)
        assertEquals(1920, parsed[1].width)
        assertEquals(1080, parsed[1].height)
        assertTrue(parsed[1].jpegBytes.contentEquals(jpeg2))

        // Raw JPEG fallback
        val single = com.remotedesktop.client.bridge.parseHostPreviewContainer(jpeg1, 640, 360)
        assertEquals(1, single.size)
        assertEquals(0, single[0].monitorIndex)
        assertTrue(single[0].isPrimary)
        assertEquals(640, single[0].width)
        assertEquals(360, single[0].height)
        assertTrue(single[0].jpegBytes.contentEquals(jpeg1))

        // Truncated RDMP rejected cleanly
        val truncated = rdmp.copyOfRange(0, rdmp.size - 2)
        assertTrue(com.remotedesktop.client.bridge.parseHostPreviewContainer(truncated).isEmpty())

        // > 64 KiB dual-monitor RDMP (~140 KiB total, two 70 KiB tiles) decodes cleanly
        val hdJpeg1 = ByteArray(70_000) { 0x41 }.also { it[0] = 0xFF.toByte(); it[1] = 0xD8.toByte() }
        val hdJpeg2 = ByteArray(70_000) { 0x42 }.also { it[0] = 0xFF.toByte(); it[1] = 0xD8.toByte() }
        val hdBuf = java.io.ByteArrayOutputStream()
        hdBuf.write(byteArrayOf('R'.code.toByte(), 'D'.code.toByte(), 'M'.code.toByte(), 'P'.code.toByte(), 1, 2))
        listOf(hdJpeg1 to 0, hdJpeg2 to 1).forEach { (j, idx) ->
            hdBuf.write(byteArrayOf(idx.toByte(), (if (idx == 0) 1 else 0).toByte(), 0x0A, 0x00, 0x06, 0x40, 0))
            hdBuf.write(
                byteArrayOf(
                    ((j.size ushr 24) and 0xFF).toByte(),
                    ((j.size ushr 16) and 0xFF).toByte(),
                    ((j.size ushr 8) and 0xFF).toByte(),
                    (j.size and 0xFF).toByte(),
                )
            )
            hdBuf.write(j)
        }
        val hdParsed = com.remotedesktop.client.bridge.parseHostPreviewContainer(hdBuf.toByteArray())
        assertEquals(2, hdParsed.size)
        assertEquals(70_000, hdParsed[0].jpegBytes.size)
        assertEquals(70_000, hdParsed[1].jpegBytes.size)

        // Single entry > 256 KiB rejected cleanly
        val oversized = java.io.ByteArrayOutputStream()
        val bigLen = 262_145
        oversized.write(byteArrayOf('R'.code.toByte(), 'D'.code.toByte(), 'M'.code.toByte(), 'P'.code.toByte(), 1, 1))
        oversized.write(byteArrayOf(0, 1, 0x0A, 0x00, 0x06, 0x40, 0))
        oversized.write(
            byteArrayOf(
                ((bigLen ushr 24) and 0xFF).toByte(),
                ((bigLen ushr 16) and 0xFF).toByte(),
                ((bigLen ushr 8) and 0xFF).toByte(),
                (bigLen and 0xFF).toByte(),
            )
        )
        oversized.write(ByteArray(bigLen) { 0x11 })
        assertTrue(com.remotedesktop.client.bridge.parseHostPreviewContainer(oversized.toByteArray()).isEmpty())
    }

    @Test
    fun `buildInitialControlPanelUiState applies native resolution and 15M bitrate defaults`() {
        val defaultState = buildInitialControlPanelUiState(AppUiSettings())
        assertEquals(0, defaultState.selectedWidth)
        assertEquals(0, defaultState.selectedHeight)
        assertEquals(15000u, defaultState.selectedMaxBitrate)

        val customState = buildInitialControlPanelUiState(
            AppUiSettings(defaultResolutionMode = "1080p", defaultBitrateKbps = 25000),
        )
        assertEquals(1920, customState.selectedWidth)
        assertEquals(1080, customState.selectedHeight)
        assertEquals(25000u, customState.selectedMaxBitrate)

        val lowState = buildInitialControlPanelUiState(
            AppUiSettings(defaultResolutionMode = "720p", defaultBitrateKbps = 8000),
        )
        assertEquals(1280, lowState.selectedWidth)
        assertEquals(720, lowState.selectedHeight)
        assertEquals(8000u, lowState.selectedMaxBitrate)
    }

    @Test
    fun `WheelScrollIntegrator emits exact Windows WHEEL_DELTA 120 multiples`() {
        assertEquals(120, com.remotedesktop.client.input.WheelScrollIntegrator.DEFAULT_NOTCH_DELTA)
        val stepPx = com.remotedesktop.client.input.WheelScrollIntegrator.stepPxForDensity(2.0f)
        val (deltaPos, _) = com.remotedesktop.client.input.WheelScrollIntegrator.accumulate(
            prevAccumPx = 0f,
            dyPx = stepPx,
            stepPx = stepPx,
            naturalScroll = true,
            scrollSpeed = 1.0f,
        )
        assertEquals(120.toShort(), deltaPos)
        val (deltaNeg, _) = com.remotedesktop.client.input.WheelScrollIntegrator.accumulate(
            prevAccumPx = 0f,
            dyPx = -stepPx,
            stepPx = stepPx,
            naturalScroll = true,
            scrollSpeed = 1.0f,
        )
        assertEquals((-120).toShort(), deltaNeg)
    }

    @Test
    fun `TouchEngine syncCursorForExternalScroll targets last direct touch and resets on monitor switch`() {
        val sentAbs = mutableListOf<Pair<UShort, UShort>>()
        val engine = com.remotedesktop.client.input.TouchEngine(
            dispatcher = object : com.remotedesktop.client.input.TouchInputDispatcher {
                override fun sendMouseMoveRel(dx: Int, dy: Int) {}
                override fun sendMouseMoveAbs(x: UShort, y: UShort) { sentAbs.add(x to y) }
                override fun sendMouseButton(button: uniffi.core_client_ffi.FfiMouseButton, pressed: Boolean) {}
                override fun sendMouseClick(button: uniffi.core_client_ffi.FfiMouseButton) {}
                override fun sendMouseWheel(dx: Short, dy: Short) {}
                override fun sendTouchEvent(points: List<uniffi.core_client_ffi.FfiTouchPoint>) {}
                override fun onLocalCursorDelta(dxNorm: Float, dyNorm: Float) {}
                override fun onLocalCursorAbs(normX: Float, normY: Float) {}
                override fun getLocalCursorNormalized(): Pair<Float, Float>? = null
                override fun onViewportTransformChanged(transform: com.remotedesktop.client.input.ViewportTransform) {}
                override fun onTouchFeedback(event: com.remotedesktop.client.input.TouchFeedbackEvent) {}
            },
            touchSlopPx = 16f,
            density = 2f,
        )
        engine.updateViewportAndVideo(2400f, 1080f, 1920f, 1080f)
        engine.setInputMode(com.remotedesktop.client.input.InputMode.DIRECT_TOUCH)

        // Tap inside video at (0.25, 0.75) of video rect (left=240, w=1920, top=0, h=1080)
        engine.onTouchFrame(
            com.remotedesktop.client.input.TouchFrame(
                action = com.remotedesktop.client.input.TouchActionType.DOWN,
                actionIndex = 0,
                eventTimeMs = 10L,
                pointers = listOf(com.remotedesktop.client.input.PointerSample(0, 720f, 810f)),
            )
        )
        engine.onTouchFrame(
            com.remotedesktop.client.input.TouchFrame(
                action = com.remotedesktop.client.input.TouchActionType.UP,
                actionIndex = 0,
                eventTimeMs = 20L,
                pointers = listOf(com.remotedesktop.client.input.PointerSample(0, 720f, 810f)),
            )
        )

        engine.syncCursorForExternalScroll()
        assertEquals(1, sentAbs.size)
        assertTrue(sentAbs[0].first.toInt() in 16000..16800)
        assertTrue(sentAbs[0].second.toInt() in 48800..49500)

        // After switching monitors, fallback resets to monitor center (0.5, 0.5)
        engine.onMonitorSwitched()
        engine.syncCursorForExternalScroll()
        assertEquals(2, sentAbs.size)
        assertTrue(sentAbs[1].first.toInt() in 32500..33000)
        assertTrue(sentAbs[1].second.toInt() in 32500..33000)
    }
}
