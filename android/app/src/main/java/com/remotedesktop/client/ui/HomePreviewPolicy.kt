package com.remotedesktop.client.ui

import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.os.BatteryManager
import android.os.Build
import android.os.PowerManager
import uniffi.core_client_ffi.FfiHostScreenState
import uniffi.core_client_ffi.FfiOnlineHost

/**
 * Pure policy decision for all-scenario home live preview video streaming.
 *
 * Streams on both Wi-Fi and cellular networks by default (static desktops emit 0 kbps) and only
 * pauses when explicitly disabled or under power-save, moderate+ thermal pressure, or low battery
 * while unplugged.
 */
internal fun shouldAllowHomeLiveVideoStream(
    enableSetting: Boolean,
    isPowerSaveMode: Boolean,
    thermalStatus: Int,
    batteryPct: Int,
    isCharging: Boolean,
): Boolean {
    if (!enableSetting) return false
    if (isPowerSaveMode) return false
    if (thermalStatus >= 2) return false
    if (!isCharging && batteryPct in 0..15) return false
    return true
}

internal fun queryDeviceAllowsHomeLiveVideoStream(
    context: Context,
    enableSetting: Boolean,
): Boolean {
    if (!enableSetting) return false
    val powerManager = runCatching {
        context.getSystemService(Context.POWER_SERVICE) as? PowerManager
    }.getOrNull()
    val isPowerSave = runCatching { powerManager?.isPowerSaveMode == true }.getOrDefault(false)
    val thermalStatus = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
        runCatching { powerManager?.currentThermalStatus ?: 0 }.getOrDefault(0)
    } else {
        0
    }
    val batteryIntent = runCatching {
        context.registerReceiver(null, IntentFilter(Intent.ACTION_BATTERY_CHANGED))
    }.getOrNull()
    val level = batteryIntent?.getIntExtra(BatteryManager.EXTRA_LEVEL, -1) ?: -1
    val scale = batteryIntent?.getIntExtra(BatteryManager.EXTRA_SCALE, -1) ?: -1
    val batteryPct = if (level >= 0 && scale > 0) (level * 100) / scale else -1
    val status = batteryIntent?.getIntExtra(BatteryManager.EXTRA_STATUS, -1) ?: -1
    val isCharging = status == BatteryManager.BATTERY_STATUS_CHARGING ||
        status == BatteryManager.BATTERY_STATUS_FULL

    return shouldAllowHomeLiveVideoStream(
        enableSetting = true,
        isPowerSaveMode = isPowerSave,
        thermalStatus = thermalStatus,
        batteryPct = batteryPct,
        isCharging = isCharging,
    )
}

internal fun selectEligibleLivePreviewHost(
    onlineHosts: List<FfiOnlineHost>,
    hostPrefs: Map<String, HostDevicePrefs>,
): FfiOnlineHost? = onlineHosts.firstOrNull { host ->
    !host.inSession &&
        (hostPrefs[host.roomId]?.showLivePreview ?: true) &&
        host.screenState != FfiHostScreenState.SCREEN_OFF &&
        host.screenState != FfiHostScreenState.PRIVACY_BLACKOUT
}
