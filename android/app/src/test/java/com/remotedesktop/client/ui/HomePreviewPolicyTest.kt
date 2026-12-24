package com.remotedesktop.client.ui

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.core_client_ffi.FfiHostScreenState
import uniffi.core_client_ffi.FfiOnlineHost

class HomePreviewPolicyTest {

    private fun host(
        roomId: String,
        inSession: Boolean = false,
        screenState: FfiHostScreenState = FfiHostScreenState.ACTIVE,
        locked: Boolean = false,
    ): FfiOnlineHost = FfiOnlineHost(
        roomId = roomId,
        hostName = "Host-$roomId",
        hostIdPubHex = "00".repeat(32),
        width = 2560u,
        height = 1600u,
        fps = 60u,
        inSession = inSession,
        activeClientName = if (inSession) "Other" else null,
        locked = locked,
        screenState = screenState,
        onlineSinceMs = 0uL,
        platform = "windows",
    )

    @Test
    fun `allows all-scenario live preview on healthy device including normal battery`() {
        assertTrue(
            shouldAllowHomeLiveVideoStream(
                enableSetting = true,
                isPowerSaveMode = false,
                thermalStatus = 0,
                batteryPct = 42,
                isCharging = false,
            )
        )
        assertTrue(
            shouldAllowHomeLiveVideoStream(
                enableSetting = true,
                isPowerSaveMode = false,
                thermalStatus = 1,
                batteryPct = 10,
                isCharging = true,
            )
        )
    }

    @Test
    fun `blocks preview when disabled power save moderate thermal or unplugged low battery`() {
        assertFalse(
            shouldAllowHomeLiveVideoStream(
                enableSetting = false,
                isPowerSaveMode = false,
                thermalStatus = 0,
                batteryPct = 100,
                isCharging = true,
            )
        )
        assertFalse(
            shouldAllowHomeLiveVideoStream(
                enableSetting = true,
                isPowerSaveMode = true,
                thermalStatus = 0,
                batteryPct = 80,
                isCharging = false,
            )
        )
        assertFalse(
            shouldAllowHomeLiveVideoStream(
                enableSetting = true,
                isPowerSaveMode = false,
                thermalStatus = 2,
                batteryPct = 80,
                isCharging = false,
            )
        )
        assertFalse(
            shouldAllowHomeLiveVideoStream(
                enableSetting = true,
                isPowerSaveMode = false,
                thermalStatus = 0,
                batteryPct = 15,
                isCharging = false,
            )
        )
    }

    @Test
    fun `selects first eligible non-busy active or locked host respecting per-host preference`() {
        val hosts = listOf(
            host("busy", inSession = true),
            host("hidden"),
            host("off", screenState = FfiHostScreenState.SCREEN_OFF),
            host("privacy", screenState = FfiHostScreenState.PRIVACY_BLACKOUT),
            host("locked-ok", screenState = FfiHostScreenState.LOCKED, locked = true),
            host("active-ok", screenState = FfiHostScreenState.ACTIVE),
        )
        val prefs = mapOf("hidden" to HostDevicePrefs(showLivePreview = false))
        assertEquals("locked-ok", selectEligibleLivePreviewHost(hosts, prefs)?.roomId)

        assertNull(
            selectEligibleLivePreviewHost(
                listOf(
                    host("busy", inSession = true),
                    host("off", screenState = FfiHostScreenState.SCREEN_OFF),
                    host("privacy", screenState = FfiHostScreenState.PRIVACY_BLACKOUT),
                ),
                emptyMap(),
            )
        )

        // Excludes the phone's own local Android Root host room_id
        assertEquals(
            "active-ok",
            selectEligibleLivePreviewHost(
                listOf(host("self-mob"), host("active-ok")),
                emptyMap(),
                excludeRoomId = "self-mob",
            )?.roomId,
        )
    }

    @Test
    fun `dual atlas layout matches heterogeneous monitors with gap and handles legacy fallbacks`() {
        val layout = computeDualAtlasLayout(2560, 1600, 1920, 1080)
        assertEquals(
            DualAtlasLayout(atlasW = 832, atlasH = 1004, topH = 520, gapH = 16, bottomH = 468),
            layout,
        )

        val monitors = listOf(2560 to 1600, 1920 to 1080)
        // New host with 16px macroblock-aligned gap
        val gappedBounds = resolveDualAtlasBounds(832 to 1004, monitors)
        assertEquals(520f / 1004f, gappedBounds.topEndFraction, 0.0001f)
        assertEquals(536f / 1004f, gappedBounds.bottomStartFraction, 0.0001f)
        assertEquals(16f / 1004f, gappedBounds.gapFraction, 0.0001f)
        assertEquals(520f / 1004f, resolveDualAtlasSplitFraction(null, monitors), 0.0001f)

        // Legacy v1.0.0 zero-gap proportional host (832x988)
        val legacyZeroGap = resolveDualAtlasBounds(832 to 988, monitors)
        assertEquals(520f / 988f, legacyZeroGap.topEndFraction, 0.0001f)
        assertEquals(520f / 988f, legacyZeroGap.bottomStartFraction, 0.0001f)
        assertEquals(0f, legacyZeroGap.gapFraction, 0.0001f)

        // Legacy v1.1.0 fixed 832x1024 50/50 host
        val legacyFixed = resolveDualAtlasBounds(832 to 1024, monitors)
        assertEquals(0.5f, legacyFixed.topEndFraction, 0.0001f)
        assertEquals(0.5f, legacyFixed.bottomStartFraction, 0.0001f)

        // Cold-start before secondary monitor metadata arrives (using primary host aspect)
        val coldStart = resolveDualAtlasBounds(832 to 1004, emptyList(), primaryHostSize = 2560 to 1600)
        assertEquals(520f / 1004f, coldStart.topEndFraction, 0.0001f)
        assertEquals(536f / 1004f, coldStart.bottomStartFraction, 0.0001f)
        assertEquals(16f / 1004f, coldStart.gapFraction, 0.0001f)
    }

    @Test
    fun `monitor preview aspect preserves landscape ratios and clamps extreme portrait`() {
        assertEquals(1.6f, computeMonitorPreviewAspect(2560, 1600), 0.0001f)
        assertEquals(16f / 9f, computeMonitorPreviewAspect(1920, 1080), 0.0001f)
        assertEquals(3440f / 1440f, computeMonitorPreviewAspect(3440, 1440), 0.0001f)
        assertEquals(832f / 760f, computeMonitorPreviewAspect(1080, 1920), 0.0001f)
        assertEquals(3.2f, computeMonitorPreviewAspect(5120, 1000), 0.0001f)
    }
}
