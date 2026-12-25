package com.remotedesktop.client.cursor

import com.remotedesktop.client.input.ViewportTransform
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.core_client_ffi.FfiCursorImage
import uniffi.core_client_ffi.FfiCursorState

class CursorCacheAndStateTest {

    private fun solidRgba(w: Int, h: Int, r: Int, g: Int, b: Int, a: Int): ByteArray {
        val out = ByteArray(w * h * 4)
        var i = 0
        while (i < out.size) {
            out[i++] = r.toByte()
            out[i++] = g.toByte()
            out[i++] = b.toByte()
            out[i++] = a.toByte()
        }
        return out
    }

    @Test
    fun `cache converts RGBA to ARGB, clamps hotspot, and rejects invalid images`() {
        val cache = CursorLruCache(maxEntries = 64)
        val valid = FfiCursorImage(
            cursorHash = 42uL,
            width = 16u,
            height = 16u,
            hotspotX = 99u,
            hotspotY = 100u,
            rgba = solidRgba(16, 16, 0x12, 0x34, 0x56, 0xAB),
        )
        assertTrue(cache.put(valid))
        val entry = cache.get(42uL)
        assertNotNull(entry)
        assertEquals(15, entry!!.hotspotX)
        assertEquals(15, entry.hotspotY)
        assertEquals(0xAB123456.toInt(), entry.argbPixels[0])

        // Invalid dimensions (> 512) and mismatched rgba length must be rejected without corrupting cache
        val tooWide = valid.copy(cursorHash = 99uL, width = 513u, rgba = solidRgba(513, 16, 0, 0, 0, 0))
        val badBytes = valid.copy(cursorHash = 100uL, rgba = ByteArray(10))
        assertFalse(cache.put(tooWide))
        assertFalse(cache.put(badBytes))
        assertEquals(1, cache.size())
        assertNotNull(cache.get(42uL))
        assertNull(cache.get(99uL))
    }

    @Test
    fun `cache evicts least recently used entries beyond 64`() {
        val cache = CursorLruCache(maxEntries = 64)
        for (i in 1..64) {
            assertTrue(
                cache.put(
                    FfiCursorImage(
                        cursorHash = i.toULong(),
                        width = 2u,
                        height = 2u,
                        hotspotX = 0u,
                        hotspotY = 0u,
                        rgba = solidRgba(2, 2, i, 0, 0, 255),
                    )
                )
            )
        }
        // Touch entry 1 so entry 2 becomes LRU
        assertNotNull(cache.get(1uL))
        assertTrue(
            cache.put(
                FfiCursorImage(
                    cursorHash = 65uL,
                    width = 2u,
                    height = 2u,
                    hotspotX = 0u,
                    hotspotY = 0u,
                    rgba = solidRgba(2, 2, 65, 0, 0, 255),
                )
            )
        )
        assertEquals(64, cache.size())
        assertNotNull(cache.get(1uL))
        assertNull(cache.get(2uL))
        assertNotNull(cache.get(65uL))
    }

    @Test
    fun `cursor state model handles image-before-state, cache miss fallback, hiding, and 0ms delta`() {
        var nowMs = 1000L
        val model = CursorStateModel(clockMs = { nowMs })

        // Image arrives BEFORE state
        val img = FfiCursorImage(
            cursorHash = 777uL,
            width = 4u,
            height = 4u,
            hotspotX = 1u,
            hotspotY = 2u,
            rgba = solidRgba(4, 4, 255, 255, 255, 255),
        )
        assertTrue(model.onCursorImage(img))

        model.onCursorState(FfiCursorState(visible = true, x = 32768u, y = 16384u, cursorHash = 777uL))
        var snap = model.snapshot()
        assertTrue(snap.visible)
        assertNotNull(snap.cachedCursor)
        assertEquals(32768f / 65535f, snap.normX, 1e-4f)

        // Immediate 0ms local delta overrides stale host echo within 120ms window
        model.applyLocalDelta(0.1f, -0.05f)
        val afterDelta = model.snapshot()
        assertEquals((32768f / 65535f) + 0.1f, afterDelta.normX, 1e-4f)

        nowMs += 30L
        model.onCursorState(FfiCursorState(visible = true, x = 1000u, y = 1000u, cursorHash = 888uL))
        snap = model.snapshot()
        // Position preserved during local override window, hash updated, cache miss -> null (fallback)
        assertEquals(afterDelta.normX, snap.normX, 1e-4f)
        assertNull(snap.cachedCursor)

        // After override window expires, host state syncs and visible=false hides cursor
        nowMs += 200L
        model.onCursorState(FfiCursorState(visible = false, x = 65535u, y = 65535u, cursorHash = 777uL))
        snap = model.snapshot()
        assertFalse(snap.visible)
        assertEquals(1.0f, snap.normX, 1e-4f)
        assertEquals(1.0f, snap.normY, 1e-4f)
    }

    @Test
    fun `cursor state model scales local override window with ewmaRttMs to avoid high-RTT snap-back`() {
        var nowMs = 5000L
        val model = CursorStateModel(clockMs = { nowMs })
        assertEquals(120L, model.currentOverrideWindowMs())

        model.updateEwmaRttMs(250.0)
        assertEquals(330L, model.currentOverrideWindowMs())

        model.applyLocalAbsolute(0.75f, 0.25f)
        // Stale host echo arrives 250ms later (< 330ms override window) -> must NOT snap cursor back!
        nowMs += 250L
        model.onCursorState(FfiCursorState(visible = true, x = 1000u, y = 1000u, cursorHash = 0uL))
        var snap = model.snapshot()
        assertEquals(0.75f, snap.normX, 1e-4f)
        assertEquals(0.25f, snap.normY, 1e-4f)

        // Once 330ms window expires, host echo syncs cleanly
        nowMs += 100L
        model.onCursorState(FfiCursorState(visible = true, x = 32768u, y = 32768u, cursorHash = 0uL))
        snap = model.snapshot()
        assertEquals(32768f / 65535f, snap.normX, 1e-4f)

        // Ceiling clamps at 600ms even on extreme 900ms spikes
        model.updateEwmaRttMs(900.0)
        assertEquals(600L, model.currentOverrideWindowMs())
    }

    @Test
    fun `setLocalPositionLocked ignores host position jumps while still updating visible and hash`() {
        var nowMs = 10_000L
        var hostJumps = 0
        val model = CursorStateModel(clockMs = { nowMs })
        model.setHostJumpListener { _, _ -> hostJumps++ }

        model.applyLocalAbsolute(0.40f, 0.60f)
        model.setLocalPositionLocked(true)

        // Advance well past MAX_OVERRIDE_WINDOW_MS (600ms) -> locked state must still block host position jump
        nowMs += 5_000L
        model.onCursorState(FfiCursorState(visible = false, x = 500u, y = 60000u, cursorHash = 999uL))
        val lockedSnap = model.snapshot()
        assertFalse(lockedSnap.visible)
        assertEquals(999uL, lockedSnap.cursorHash)
        assertEquals(0.40f, lockedSnap.normX, 1e-4f)
        assertEquals(0.60f, lockedSnap.normY, 1e-4f)
        assertEquals(0, hostJumps)

        // Unlocking resumes normal host state synchronization (once override window elapses)
        model.setLocalPositionLocked(false)
        nowMs += 5_000L
        model.onCursorState(FfiCursorState(visible = true, x = 32768u, y = 16384u, cursorHash = 1001uL))
        val unlockedSnap = model.snapshot()
        assertTrue(unlockedSnap.visible)
        assertEquals(1001uL, unlockedSnap.cursorHash)
        assertEquals(32768f / 65535f, unlockedSnap.normX, 1e-4f)
        assertEquals(16384f / 65535f, unlockedSnap.normY, 1e-4f)
        assertEquals(1, hostJumps)
    }

    @Test
    fun `cursor cache enforces byte cap and resetForNewSession clears cache`() {
        val cache = CursorLruCache(maxEntries = 64, maxBytes = 1024L)
        // Each 8x8 RGBA cursor = 256 bytes -> cap holds at most 4 cursors
        for (i in 1..6) {
            assertTrue(
                cache.put(
                    FfiCursorImage(
                        cursorHash = i.toULong(),
                        width = 8u,
                        height = 8u,
                        hotspotX = 0u,
                        hotspotY = 0u,
                        rgba = solidRgba(8, 8, i, 0, 0, 255),
                    ),
                ),
            )
        }
        assertEquals(4, cache.size())
        assertTrue(cache.totalBytes() <= 1024L)
        assertNull(cache.get(1uL))
        assertNull(cache.get(2uL))
        assertNotNull(cache.get(6uL))

        val model = CursorStateModel(cache = cache)
        model.resetForNewSession()
        assertEquals(0, cache.size())
        assertEquals(0L, cache.totalBytes())
    }

    @Test
    fun `cursor state model invokes listeners outside synchronized lock`() {
        val model = CursorStateModel()
        var heldInInvalidate = true
        var heldInJump = true
        model.setInvalidateListener { heldInInvalidate = Thread.holdsLock(model) }
        model.setHostJumpListener { _, _ -> heldInJump = Thread.holdsLock(model) }

        model.onCursorState(FfiCursorState(visible = true, x = 0u, y = 0u, cursorHash = 1uL))
        assertFalse(heldInInvalidate)
        assertFalse(heldInJump)

        heldInInvalidate = true
        model.applyLocalDelta(0.1f, 0.1f)
        assertFalse(heldInInvalidate)
    }

    @Test
    fun `cursor draw scale responds to viewport zoom and stays clamped to dp bounds`() {
        val vp1x = ViewportTransform(viewWidth = 1080f, viewHeight = 2400f, videoWidth = 1920f, videoHeight = 1080f, scale = 1f)
        val vp3x = vp1x.copy(scale = 3f)
        val s1 = LocalCursorOverlayView.computeCursorDrawScale(vp1x, cursorWidthPx = 32, density = 3f)
        val s3 = LocalCursorOverlayView.computeCursorDrawScale(vp3x, cursorWidthPx = 32, density = 3f)
        assertTrue("Expected zoomed cursor ($s3) > 1x cursor ($s1)", s3 > s1)
        val maxOversized = LocalCursorOverlayView.computeCursorDrawScale(vp3x, cursorWidthPx = 512, density = 3f)
        assertTrue("Oversized cursor width must stay <= 56dp", maxOversized * 512f <= 56f * 3f + 0.5f)
    }
}
