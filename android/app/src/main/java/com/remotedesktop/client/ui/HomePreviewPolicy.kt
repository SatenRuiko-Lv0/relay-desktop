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

internal const val PREVIEW_DUAL_ATLAS_W = 832
internal const val PREVIEW_DUAL_MIN_TILE_H = 128
internal const val PREVIEW_DUAL_MAX_TILE_H = 768

internal data class DualAtlasLayout(
    val atlasW: Int,
    val atlasH: Int,
    val topH: Int,
    val bottomH: Int,
) {
    val aspectRatio: Float get() = atlasW.toFloat() / atlasH.coerceAtLeast(1).toFloat()
    val topFraction: Float get() = topH.toFloat() / atlasH.coerceAtLeast(1).toFloat()
}

internal fun computeDualTileHeight(srcW: Int, srcH: Int): Int {
    val sw = srcW.coerceAtLeast(2).toLong()
    val sh = srcH.coerceAtLeast(2).toLong()
    val aw = PREVIEW_DUAL_ATLAS_W.toLong()
    val raw = (aw * sh + sw / 2L) / sw
    val even = ((raw + 1L) and 1L.inv()).toInt()
    return even.coerceIn(PREVIEW_DUAL_MIN_TILE_H, PREVIEW_DUAL_MAX_TILE_H)
}

internal fun computeDualAtlasLayout(topW: Int, topH: Int, botW: Int, botH: Int): DualAtlasLayout {
    val th = computeDualTileHeight(topW, topH)
    val bh = computeDualTileHeight(botW, botH)
    return DualAtlasLayout(
        atlasW = PREVIEW_DUAL_ATLAS_W,
        atlasH = th + bh,
        topH = th,
        bottomH = bh,
    )
}

internal fun computeMonitorPreviewAspect(width: Int, height: Int): Float {
    if (width <= 0 || height <= 0) return 16f / 10f
    val raw = width.toFloat() / height.toFloat()
    // Allow unequal heights for 16:10, 16:9, 21:9, 4:3, and moderate portrait without extreme overflow.
    return raw.coerceIn(PREVIEW_DUAL_ATLAS_W.toFloat() / PREVIEW_DUAL_MAX_TILE_H.toFloat(), 3.2f)
}

internal fun resolveDualAtlasSplitFraction(
    videoSize: Pair<Int, Int>?,
    monitorSizes: List<Pair<Int, Int>>,
): Float {
    if (monitorSizes.size < 2) return 0.5f
    val (w0, h0) = monitorSizes[0]
    val (w1, h1) = monitorSizes[1]
    if (w0 <= 0 || h0 <= 0 || w1 <= 0 || h1 <= 0) return 0.5f
    val expected = computeDualAtlasLayout(w0, h0, w1, h1)
    if (videoSize != null &&
        videoSize.first == PREVIEW_DUAL_ATLAS_W &&
        videoSize.second == 1024 &&
        kotlin.math.abs(expected.atlasH - 1024) > 4
    ) {
        // Backward-compatibility with v1.1.0 hosts sending fixed 832x1024 50/50 atlas.
        return 0.5f
    }
    return expected.topFraction.coerceIn(0.15f, 0.85f)
}
