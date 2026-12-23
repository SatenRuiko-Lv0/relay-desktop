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
    }
}
