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
    val roomId: String,
    val hostName: String,
    val connectedAtMs: Long,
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

    fun updateSettings(transform: (AppUiSettings) -> AppUiSettings) {
        val raw = transform(_settings.value)
        val next = raw.copy(
            sidebarVerticalBias = if (raw.sidebarVerticalBias.isFinite()) raw.sidebarVerticalBias.coerceIn(0f, 1f) else 0.5f,
            radialMouseNormX = if (raw.radialMouseNormX.isFinite() && raw.radialMouseNormX in 0f..1f) raw.radialMouseNormX else -1f,
            radialMouseNormY = if (raw.radialMouseNormY.isFinite() && raw.radialMouseNormY in 0f..1f) raw.radialMouseNormY else -1f,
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
            .apply()
    }

    fun recordConnection(roomId: String, hostName: String) {
        if (roomId.isBlank()) return
        val entry = ConnectionHistoryEntry(
            roomId = roomId,
            hostName = hostName.ifBlank { roomId },
            connectedAtMs = System.currentTimeMillis(),
        )
        val merged = (listOf(entry) + _history.value.filterNot { it.roomId == roomId && (entry.connectedAtMs - it.connectedAtMs) < 10_000L })
            .take(30)
        _history.value = merged
        saveHistory(merged)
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
                            roomId = obj.optString("roomId"),
                            hostName = obj.optString("hostName"),
                            connectedAtMs = obj.optLong("connectedAtMs"),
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
                    .put("roomId", item.roomId)
                    .put("hostName", item.hostName)
                    .put("connectedAtMs", item.connectedAtMs)
            )
        }
        prefs.edit().putString("connection_history_json", arr.toString()).apply()
    }
}
