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

enum class VirtualMouseStyle {
    /** 无界趣连同款：五区磨砂轮盘（滚动 / 左键 / 右键 / 中键 / 十字拖动） */
    RADIAL,

    /** 网易 UU 远程同款：拟物实体鼠标（大左/右键 / 中间滚轮 / 底部蓝亮移动区） */
    CLASSIC,
}

data class AppUiSettings(
    val themeMode: ThemeMode = ThemeMode.SYSTEM,
    val useMonet: Boolean = false,
    val enableBlur: Boolean = true,
    val enableLiquidGlass: Boolean = true,
    val enableFloatingBottomBar: Boolean = true,
    val autoLandscape: Boolean = true,
    val defaultInputMode: InputMode = InputMode.TRACKPAD,
    val cursorSensitivity: Float = 1.25f,
    val scrollSpeed: Float = 1.0f,
    val naturalScroll: Boolean = true,
    val zoomFollowsCursor: Boolean = true,
    val showConnectionHud: Boolean = false,
    val showVirtualMouseWheel: Boolean = true,
    val virtualMouseStyle: VirtualMouseStyle = VirtualMouseStyle.RADIAL,
    val showLeftMouseButtons: Boolean = true,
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
        val next = transform(_settings.value)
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
            .putString("virtual_mouse_style", next.virtualMouseStyle.name)
            .putBoolean("show_left_mouse_buttons", next.showLeftMouseButtons)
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
        val modeStr = prefs.getString("default_input_mode", InputMode.TRACKPAD.name)
        val inputMode = InputMode.entries.find { it.name == modeStr } ?: InputMode.TRACKPAD
        val vmStyleStr = prefs.getString("virtual_mouse_style", VirtualMouseStyle.RADIAL.name)
        val vmStyle = VirtualMouseStyle.entries.find { it.name == vmStyleStr } ?: VirtualMouseStyle.RADIAL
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
            virtualMouseStyle = vmStyle,
            showLeftMouseButtons = prefs.getBoolean("show_left_mouse_buttons", true),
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
