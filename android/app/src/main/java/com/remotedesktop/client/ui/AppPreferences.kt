package com.remotedesktop.client.ui

import android.content.Context
import android.content.SharedPreferences
import com.remotedesktop.client.input.InputMode
import com.remotedesktop.client.input.TouchSettings
import com.remotedesktop.client.ui.theme.ThemeMode
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import org.json.JSONArray
import org.json.JSONObject

data class ConnectionHistoryEntry(
    val id: Long = 0L,
    val roomId: String,
    val hostName: String,
    val connectedAtMs: Long,
    val durationSec: Long = 0L,
    val transportLabel: String = "",
)

data class HostDevicePrefs(
    val alias: String = "",
    val defaultFpsMode: String = "global", // "global" | "60" | "90" | "120" | "max"
    val autoPrivacyScreen: Boolean = false,
    val showLivePreview: Boolean = true,
)

data class AppUiSettings(
    val themeMode: ThemeMode = ThemeMode.SYSTEM,
    val useMonet: Boolean = false,
    val enableBlur: Boolean = true,
    val enableLiquidGlass: Boolean = true,
    val enableFloatingBottomBar: Boolean = true,
    val autoLandscape: Boolean = true,
    val defaultInputMode: InputMode = InputMode.DIRECT_TOUCH,
    val cursorSensitivity: Float = 1.25f,
    val scrollSpeed: Float = 1.0f,
    val naturalScroll: Boolean = true,
    val zoomFollowsCursor: Boolean = true,
    val showConnectionHud: Boolean = false,
    val showVirtualMouseWheel: Boolean = true,
    val showLeftMouseButtons: Boolean = true,
    val keyboardDockedTop: Boolean = false,
    val sidebarVerticalBias: Float = 0.5f,
    val radialMouseNormX: Float = -1f,
    val radialMouseNormY: Float = -1f,
    val quickShortcutsJson: String = "",
    val defaultResolutionMode: String = "native", // "native" | "1080p" | "720p"
    val defaultBitrateKbps: Int = 15000, // 8000 | 15000 | 25000 | 35000
    val previewQuality: String = "hd", // "standard" | "hd" | "ultra"
    val enableHomeLiveVideoStream: Boolean = true,
    val enableRemoteAudio: Boolean = true,
    val autoClipboardSync: Boolean = true,
) {
    fun toTouchSettings(): TouchSettings = TouchSettings(
        pointerSensitivity = cursorSensitivity,
        scrollSpeed = scrollSpeed,
        naturalScroll = naturalScroll,
        cursorFollowOnZoom = zoomFollowsCursor,
    )
}

class AppPreferences(context: Context) {
    private val prefs: SharedPreferences =
        context.applicationContext.getSharedPreferences("relay_desktop_ui_prefs", Context.MODE_PRIVATE)

    private val _settings = MutableStateFlow(loadSettings())
    val settings: StateFlow<AppUiSettings> = _settings.asStateFlow()

    private val _history = MutableStateFlow(loadHistory())
    val history: StateFlow<List<ConnectionHistoryEntry>> = _history.asStateFlow()

    private val _hostPrefs = MutableStateFlow(loadHostPrefs())
    val hostPrefs: StateFlow<Map<String, HostDevicePrefs>> = _hostPrefs.asStateFlow()

    fun updateHostPrefs(roomId: String, transform: (HostDevicePrefs) -> HostDevicePrefs) {
        val key = roomId.trim()
        if (key.isEmpty()) return
        val current = _hostPrefs.value
        val prev = current[key] ?: HostDevicePrefs()
        val raw = transform(prev)
        val normMode = when (raw.defaultFpsMode.lowercase()) {
            "60", "90", "120", "max" -> raw.defaultFpsMode.lowercase()
            else -> "global"
        }
        val next = raw.copy(
            alias = raw.alias.trim().take(32),
            defaultFpsMode = normMode,
        )
        val updated = current.toMutableMap()
        if (next == HostDevicePrefs()) {
            updated.remove(key)
        } else {
            updated[key] = next
        }
        _hostPrefs.value = updated
        saveHostPrefs(updated)
    }

    fun removeHostPrefs(roomId: String) {
        val key = roomId.trim()
        if (key.isEmpty() || key !in _hostPrefs.value) return
        val updated = _hostPrefs.value.toMutableMap().apply { remove(key) }
        _hostPrefs.value = updated
        saveHostPrefs(updated)
    }

    fun updateSettings(transform: (AppUiSettings) -> AppUiSettings) {
        val raw = transform(_settings.value)
        val normResMode = when (raw.defaultResolutionMode.trim().lowercase()) {
            "1080p", "720p" -> raw.defaultResolutionMode.trim().lowercase()
            else -> "native"
        }
        val normBitrate = when (raw.defaultBitrateKbps) {
            8000, 15000, 25000, 35000 -> raw.defaultBitrateKbps
            else -> 15000
        }
        val normPreviewQuality = when (raw.previewQuality.trim().lowercase()) {
            "standard", "ultra" -> raw.previewQuality.trim().lowercase()
            else -> "hd"
        }
        val next = raw.copy(
            sidebarVerticalBias = if (raw.sidebarVerticalBias.isFinite()) raw.sidebarVerticalBias.coerceIn(0f, 1f) else 0.5f,
            radialMouseNormX = if (raw.radialMouseNormX.isFinite() && raw.radialMouseNormX in 0f..1f) raw.radialMouseNormX else -1f,
            radialMouseNormY = if (raw.radialMouseNormY.isFinite() && raw.radialMouseNormY in 0f..1f) raw.radialMouseNormY else -1f,
            defaultResolutionMode = normResMode,
            defaultBitrateKbps = normBitrate,
            previewQuality = normPreviewQuality,
        )
        _settings.value = next
        prefs.edit()
            .putInt("theme_mode", next.themeMode.id)
            .putBoolean("use_monet", next.useMonet)
            .putBoolean("enable_blur", next.enableBlur)
            .putBoolean("enable_liquid_glass", next.enableLiquidGlass)
            .putBoolean("enable_floating_bar", next.enableFloatingBottomBar)
            .putBoolean("auto_landscape", next.autoLandscape)
            .putString("default_input_mode", next.defaultInputMode.name)
            .putFloat("cursor_sensitivity", next.cursorSensitivity)
            .putFloat("scroll_speed", next.scrollSpeed)
            .putBoolean("natural_scroll", next.naturalScroll)
            .putBoolean("zoom_follows_cursor", next.zoomFollowsCursor)
            .putBoolean("show_connection_hud", next.showConnectionHud)
            .putBoolean("show_virtual_mouse_wheel", next.showVirtualMouseWheel)
            .putBoolean("show_left_mouse_buttons", next.showLeftMouseButtons)
            .putBoolean("keyboard_docked_top", next.keyboardDockedTop)
            .putFloat("sidebar_vertical_bias", next.sidebarVerticalBias)
            .putFloat("radial_mouse_norm_x", next.radialMouseNormX)
            .putFloat("radial_mouse_norm_y", next.radialMouseNormY)
            .putString("quick_shortcuts_json", next.quickShortcutsJson)
            .putString("default_resolution_mode", next.defaultResolutionMode)
            .putInt("default_bitrate_kbps", next.defaultBitrateKbps)
            .putString("preview_quality", next.previewQuality)
            .putBoolean("enable_home_live_video_stream", next.enableHomeLiveVideoStream)
            .putBoolean("enable_remote_audio", next.enableRemoteAudio)
            .putBoolean("auto_clipboard_sync", next.autoClipboardSync)
            .apply()
    }

    fun recordConnection(roomId: String, hostName: String, transportLabel: String = ""): Long {
        if (roomId.isBlank()) return 0L
        val nowMs = System.currentTimeMillis()
        val current = _history.value
        val top = current.firstOrNull()
        val cleanName = hostName.ifBlank { roomId }
        val cleanTx = transportLabel.trim()
        if (top != null && top.roomId == roomId && (nowMs - top.connectedAtMs) in 0L..14_999L) {
            val resolvedId = if (top.id > 0L) top.id else maxOf(nowMs, (current.maxOfOrNull { it.id } ?: 0L) + 1L)
            val updatedTop = top.copy(
                id = resolvedId,
                hostName = cleanName,
                transportLabel = cleanTx.ifBlank { top.transportLabel },
            )
            val updated = listOf(updatedTop) + current.drop(1)
            _history.value = updated
            saveHistory(updated)
            return resolvedId
        }
        val nextId = maxOf(nowMs, (current.maxOfOrNull { it.id } ?: 0L) + 1L)
        val entry = ConnectionHistoryEntry(
            id = nextId,
            roomId = roomId,
            hostName = cleanName,
            connectedAtMs = nowMs,
            durationSec = 0L,
            transportLabel = cleanTx,
        )
        val merged = (listOf(entry) + current).take(50)
        _history.value = merged
        saveHistory(merged)
        return nextId
    }

    fun updateConnectionMetadata(
        entryId: Long,
        transportLabel: String? = null,
        durationSec: Long? = null,
    ) {
        if (entryId <= 0L) return
        val current = _history.value
        val idx = current.indexOfFirst { it.id == entryId }
        if (idx < 0) return
        val existing = current[idx]
        val nextTx = transportLabel?.trim().takeUnless { it.isNullOrBlank() } ?: existing.transportLabel
        val nextDur = durationSec?.coerceAtLeast(0L) ?: existing.durationSec
        if (nextTx == existing.transportLabel && nextDur == existing.durationSec) return
        val updated = current.toMutableList()
        updated[idx] = existing.copy(transportLabel = nextTx, durationSec = nextDur)
        _history.value = updated
        saveHistory(updated)
    }

    fun removeHistoryEntry(entryId: Long, connectedAtMs: Long) {
        val current = _history.value
        val filtered = current.filterNot {
            if (entryId > 0L) it.id == entryId else (it.id == 0L && it.connectedAtMs == connectedAtMs)
        }
        if (filtered.size == current.size) return
        _history.value = filtered
        saveHistory(filtered)
    }

    fun clearHistory() {
        _history.value = emptyList()
        prefs.edit().remove("connection_history_json").apply()
    }

    private fun loadSettings(): AppUiSettings {
        val modeStr = prefs.getString("default_input_mode", InputMode.DIRECT_TOUCH.name)
        val inputMode = InputMode.entries.find { it.name == modeStr } ?: InputMode.DIRECT_TOUCH
        return AppUiSettings(
            themeMode = ThemeMode.fromId(prefs.getInt("theme_mode", ThemeMode.SYSTEM.id)),
            useMonet = prefs.getBoolean("use_monet", false),
            enableBlur = prefs.getBoolean("enable_blur", true),
            enableLiquidGlass = prefs.getBoolean("enable_liquid_glass", true),
            enableFloatingBottomBar = prefs.getBoolean("enable_floating_bar", true),
            autoLandscape = prefs.getBoolean("auto_landscape", true),
            defaultInputMode = inputMode,
            cursorSensitivity = prefs.getFloat("cursor_sensitivity", 1.25f).coerceIn(0.4f, 3.0f),
            scrollSpeed = prefs.getFloat("scroll_speed", 1.0f).coerceIn(0.4f, 3.0f),
            naturalScroll = prefs.getBoolean("natural_scroll", true),
            zoomFollowsCursor = prefs.getBoolean("zoom_follows_cursor", true),
            showConnectionHud = prefs.getBoolean("show_connection_hud", false),
            showVirtualMouseWheel = prefs.getBoolean("show_virtual_mouse_wheel", true),
            showLeftMouseButtons = prefs.getBoolean("show_left_mouse_buttons", true),
            keyboardDockedTop = prefs.getBoolean("keyboard_docked_top", false),
            sidebarVerticalBias = prefs.getFloat("sidebar_vertical_bias", 0.5f).let {
                if (it.isFinite()) it.coerceIn(0f, 1f) else 0.5f
            },
            radialMouseNormX = prefs.getFloat("radial_mouse_norm_x", -1f).let {
                if (it.isFinite() && it in 0f..1f) it else -1f
            },
            radialMouseNormY = prefs.getFloat("radial_mouse_norm_y", -1f).let {
                if (it.isFinite() && it in 0f..1f) it else -1f
            },
            quickShortcutsJson = prefs.getString("quick_shortcuts_json", "").orEmpty(),
            defaultResolutionMode = prefs.getString("default_resolution_mode", "native").orEmpty().lowercase().let {
                if (it in setOf("1080p", "720p")) it else "native"
            },
            defaultBitrateKbps = prefs.getInt("default_bitrate_kbps", 15000).let {
                if (it in setOf(8000, 15000, 25000, 35000)) it else 15000
            },
            previewQuality = prefs.getString("preview_quality", "hd").orEmpty().lowercase().let {
                if (it in setOf("standard", "ultra")) it else "hd"
            },
            enableHomeLiveVideoStream = prefs.getBoolean("enable_home_live_video_stream", true),
            enableRemoteAudio = prefs.getBoolean("enable_remote_audio", true),
            autoClipboardSync = prefs.getBoolean("auto_clipboard_sync", true),
        )
    }

    private fun loadHistory(): List<ConnectionHistoryEntry> {
        val raw = prefs.getString("connection_history_json", null) ?: return emptyList()
        return runCatching {
            val arr = JSONArray(raw)
            buildList(arr.length()) {
                for (i in 0 until arr.length()) {
                    val obj = arr.getJSONObject(i)
                    add(
                        ConnectionHistoryEntry(
                            id = obj.optLong("id", 0L),
                            roomId = obj.optString("roomId"),
                            hostName = obj.optString("hostName"),
                            connectedAtMs = obj.optLong("connectedAtMs"),
                            durationSec = obj.optLong("durationSec", 0L).coerceAtLeast(0L),
                            transportLabel = obj.optString("transportLabel", ""),
                        )
                    )
                }
            }.filter { it.roomId.isNotBlank() }
        }.getOrDefault(emptyList())
    }

    private fun saveHistory(list: List<ConnectionHistoryEntry>) {
        val arr = JSONArray()
        for (item in list) {
            arr.put(
                JSONObject()
                    .put("id", item.id)
                    .put("roomId", item.roomId)
                    .put("hostName", item.hostName)
                    .put("connectedAtMs", item.connectedAtMs)
                    .put("durationSec", item.durationSec)
                    .put("transportLabel", item.transportLabel)
            )
        }
        prefs.edit().putString("connection_history_json", arr.toString()).apply()
    }

    private fun loadHostPrefs(): Map<String, HostDevicePrefs> {
        val raw = prefs.getString("host_device_prefs_json", null) ?: return emptyMap()
        return runCatching {
            val root = JSONObject(raw)
            val result = LinkedHashMap<String, HostDevicePrefs>()
            val keys = root.keys()
            while (keys.hasNext()) {
                val k = keys.next()
                val obj = root.optJSONObject(k) ?: continue
                result[k] = HostDevicePrefs(
                    alias = obj.optString("alias", "").trim().take(32),
                    defaultFpsMode = obj.optString("defaultFpsMode", "global").lowercase().let {
                        if (it in setOf("60", "90", "120", "max")) it else "global"
                    },
                    autoPrivacyScreen = obj.optBoolean("autoPrivacyScreen", false),
                    showLivePreview = obj.optBoolean("showLivePreview", true),
                )
            }
            result
        }.getOrDefault(emptyMap())
    }

    private fun saveHostPrefs(map: Map<String, HostDevicePrefs>) {
        val root = JSONObject()
        for ((k, v) in map) {
            root.put(
                k,
                JSONObject()
                    .put("alias", v.alias)
                    .put("defaultFpsMode", v.defaultFpsMode)
                    .put("autoPrivacyScreen", v.autoPrivacyScreen)
                    .put("showLivePreview", v.showLivePreview)
            )
        }
        prefs.edit().putString("host_device_prefs_json", root.toString()).apply()
    }
}
