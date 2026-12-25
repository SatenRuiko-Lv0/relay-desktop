package com.remotedesktop.client.ui

import android.view.KeyCharacterMap
import android.view.KeyEvent
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow

data class ModifierKey(
    val bit: UByte,
    val scancode: UShort,
    val vk: UShort,
)

data class ShortcutKey(
    val id: String,
    val label: String,
    val scancode: UShort,
    val vk: UShort,
    val modifiers: UByte = 0u,
)

interface KeyEventSender {
    fun sendKeyEvent(scancode: UShort, vk: UShort, pressed: Boolean, modifiers: UByte)
    fun sendUnicodeText(text: String)
}

object ShortcutCatalog {
    const val MOD_CTRL: UByte = 0x01u
    const val MOD_SHIFT: UByte = 0x02u
    const val MOD_ALT: UByte = 0x04u
    const val MOD_WIN: UByte = 0x08u

    val LCTRL = ModifierKey(MOD_CTRL, scancode = 0x001Du.toUShort(), vk = 0x11u.toUShort())
    val LSHIFT = ModifierKey(MOD_SHIFT, scancode = 0x002Au.toUShort(), vk = 0x10u.toUShort())
    val LALT = ModifierKey(MOD_ALT, scancode = 0x0038u.toUShort(), vk = 0x12u.toUShort())
    val LWIN = ModifierKey(MOD_WIN, scancode = 0xE05Bu.toUShort(), vk = 0x5Bu.toUShort())

    private val orderedModifiers = listOf(LCTRL, LSHIFT, LALT, LWIN)

    fun modifierKeysFor(modifiers: UByte): List<ModifierKey> {
        val bits = modifiers.toInt()
        if (bits == 0) return emptyList()
        return orderedModifiers.filter { (bits and it.bit.toInt()) != 0 }
    }

    val defaultShortcuts: List<ShortcutKey> = listOf(
        ShortcutKey("ctrl_c", "Ctrl+C", scancode = 0x002Eu, vk = 0x43u, modifiers = MOD_CTRL),
        ShortcutKey("ctrl_v", "Ctrl+V", scancode = 0x002Fu, vk = 0x56u, modifiers = MOD_CTRL),
        ShortcutKey("ctrl_z", "Ctrl+Z", scancode = 0x002Cu, vk = 0x5Au, modifiers = MOD_CTRL),
        ShortcutKey("alt_tab", "Alt+Tab", scancode = 0x000Fu, vk = 0x09u, modifiers = MOD_ALT),
        ShortcutKey("win", "Win", scancode = 0xE05Bu, vk = 0x5Bu, modifiers = 0x00u),
        ShortcutKey("esc", "Esc", scancode = 0x0001u, vk = 0x1Bu, modifiers = 0x00u),
        ShortcutKey("left", "←", scancode = 0xE04Bu, vk = 0x25u, modifiers = 0x00u),
        ShortcutKey("up", "↑", scancode = 0xE048u, vk = 0x26u, modifiers = 0x00u),
        ShortcutKey("down", "↓", scancode = 0xE050u, vk = 0x28u, modifiers = 0x00u),
        ShortcutKey("right", "→", scancode = 0xE04Du, vk = 0x27u, modifiers = 0x00u),
    )

    /** Quick Windows system & editing shortcuts modeled after Wujie / UU Remote drawers. */
    val systemQuickActions: List<ShortcutKey> = listOf(
        ShortcutKey("ctrl_x", "剪切 (Ctrl+X)", scancode = 0x002Du, vk = 0x58u, modifiers = MOD_CTRL),
        ShortcutKey("ctrl_c", "复制 (Ctrl+C)", scancode = 0x002Eu, vk = 0x43u, modifiers = MOD_CTRL),
        ShortcutKey("ctrl_v", "粘贴 (Ctrl+V)", scancode = 0x002Fu, vk = 0x56u, modifiers = MOD_CTRL),
        ShortcutKey("ctrl_a", "全选 (Ctrl+A)", scancode = 0x001Eu, vk = 0x41u, modifiers = MOD_CTRL),
        ShortcutKey("ctrl_z", "撤销 (Ctrl+Z)", scancode = 0x002Cu, vk = 0x5Au, modifiers = MOD_CTRL),
        ShortcutKey("ctrl_s", "保存 (Ctrl+S)", scancode = 0x001Fu, vk = 0x53u, modifiers = MOD_CTRL),
        ShortcutKey(
            "task_mgr",
            "任务管理器",
            scancode = 0x0001u,
            vk = 0x1Bu,
            modifiers = (MOD_CTRL.toInt() or MOD_SHIFT.toInt()).toUByte(),
        ),
        ShortcutKey(
            "snip",
            "区域截屏",
            scancode = 0x001Fu,
            vk = 0x53u,
            modifiers = (MOD_WIN.toInt() or MOD_SHIFT.toInt()).toUByte(),
        ),
        ShortcutKey("win_l", "锁定电脑", scancode = 0x0026u, vk = 0x4Cu, modifiers = MOD_WIN),
        ShortcutKey("win_e", "文件管理器", scancode = 0x0012u, vk = 0x45u, modifiers = MOD_WIN),
        ShortcutKey("alt_tab", "切换窗口", scancode = 0x000Fu, vk = 0x09u, modifiers = MOD_ALT),
        ShortcutKey("alt_f4", "关闭窗口", scancode = 0x003Eu, vk = 0x73u, modifiers = MOD_ALT),
        ShortcutKey("win", "开始菜单", scancode = 0xE05Bu, vk = 0x5Bu),
        ShortcutKey("esc", "Esc 取消", scancode = 0x0001u, vk = 0x1Bu),
    )

    /** UU Remote-style quick action keys shown on the bottom floating keyboard strip. */
    val keyboardStripShortcuts: List<ShortcutKey> = listOf(
        ShortcutKey("esc", "Esc", scancode = 0x0001u, vk = 0x1Bu),
        ShortcutKey("tab", "Tab", scancode = 0x000Fu, vk = 0x09u),
        ShortcutKey("bksp", "⌫", scancode = 0x000Eu, vk = 0x08u),
        ShortcutKey("del", "Del", scancode = 0xE053u, vk = 0x2Eu),
        ShortcutKey("enter", "↵", scancode = 0x001Cu, vk = 0x0Du),
        ShortcutKey("left", "←", scancode = 0xE04Bu, vk = 0x25u),
        ShortcutKey("up", "↑", scancode = 0xE048u, vk = 0x26u),
        ShortcutKey("down", "↓", scancode = 0xE050u, vk = 0x28u),
        ShortcutKey("right", "→", scancode = 0xE04Du, vk = 0x27u),
        ShortcutKey("ctrl_a", "全选", scancode = 0x001Eu, vk = 0x41u, modifiers = MOD_CTRL),
        ShortcutKey("ctrl_c", "复制", scancode = 0x002Eu, vk = 0x43u, modifiers = MOD_CTRL),
        ShortcutKey("ctrl_v", "粘贴", scancode = 0x002Fu, vk = 0x56u, modifiers = MOD_CTRL),
        ShortcutKey("ctrl_z", "撤销", scancode = 0x002Cu, vk = 0x5Au, modifiers = MOD_CTRL),
        ShortcutKey("ctrl_s", "保存", scancode = 0x001Fu, vk = 0x53u, modifiers = MOD_CTRL),
        ShortcutKey("alt_tab", "切窗", scancode = 0x000Fu, vk = 0x09u, modifiers = MOD_ALT),
        ShortcutKey("win_d", "桌面", scancode = 0x0020u, vk = 0x44u, modifiers = MOD_WIN),
        ShortcutKey(
            "task_mgr",
            "任务管理器",
            scancode = 0x0001u,
            vk = 0x1Bu,
            modifiers = (MOD_CTRL.toInt() or MOD_SHIFT.toInt()).toUByte(),
        ),
        ShortcutKey("alt_f4", "Alt+F4", scancode = 0x003Eu, vk = 0x73u, modifiers = MOD_ALT),
    )

    val functionKeys: List<ShortcutKey> = listOf(
        ShortcutKey("f1", "F1", scancode = 0x003Bu, vk = 0x70u),
        ShortcutKey("f2", "F2", scancode = 0x003Cu, vk = 0x71u),
        ShortcutKey("f3", "F3", scancode = 0x003Du, vk = 0x72u),
        ShortcutKey("f4", "F4", scancode = 0x003Eu, vk = 0x73u),
        ShortcutKey("f5", "F5", scancode = 0x003Fu, vk = 0x74u),
        ShortcutKey("f6", "F6", scancode = 0x0040u, vk = 0x75u),
        ShortcutKey("f7", "F7", scancode = 0x0041u, vk = 0x76u),
        ShortcutKey("f8", "F8", scancode = 0x0042u, vk = 0x77u),
        ShortcutKey("f9", "F9", scancode = 0x0043u, vk = 0x78u),
        ShortcutKey("f10", "F10", scancode = 0x0044u, vk = 0x79u),
        ShortcutKey("f11", "F11", scancode = 0x0057u, vk = 0x7Au),
        ShortcutKey("f12", "F12", scancode = 0x0058u, vk = 0x7Bu),
    )

    /** Maps single ASCII letters/digits typed while a sticky modifier is latched to Windows scancode/VK. */
    fun asciiToScancodeVk(ch: Char): Pair<UShort, UShort>? = when (ch.uppercaseChar()) {
        'A' -> 0x001Eu.toUShort() to 0x41u.toUShort()
        'B' -> 0x0030u.toUShort() to 0x42u.toUShort()
        'C' -> 0x002Eu.toUShort() to 0x43u.toUShort()
        'D' -> 0x0020u.toUShort() to 0x44u.toUShort()
        'E' -> 0x0012u.toUShort() to 0x45u.toUShort()
        'F' -> 0x0021u.toUShort() to 0x46u.toUShort()
        'G' -> 0x0022u.toUShort() to 0x47u.toUShort()
        'H' -> 0x0023u.toUShort() to 0x48u.toUShort()
        'I' -> 0x0017u.toUShort() to 0x49u.toUShort()
        'J' -> 0x0024u.toUShort() to 0x4Au.toUShort()
        'K' -> 0x0025u.toUShort() to 0x4Bu.toUShort()
        'L' -> 0x0026u.toUShort() to 0x4Cu.toUShort()
        'M' -> 0x0032u.toUShort() to 0x4Du.toUShort()
        'N' -> 0x0031u.toUShort() to 0x4Eu.toUShort()
        'O' -> 0x0018u.toUShort() to 0x4Fu.toUShort()
        'P' -> 0x0019u.toUShort() to 0x50u.toUShort()
        'Q' -> 0x0010u.toUShort() to 0x51u.toUShort()
        'R' -> 0x0013u.toUShort() to 0x52u.toUShort()
        'S' -> 0x001Fu.toUShort() to 0x53u.toUShort()
        'T' -> 0x0014u.toUShort() to 0x54u.toUShort()
        'U' -> 0x0016u.toUShort() to 0x55u.toUShort()
        'V' -> 0x002Fu.toUShort() to 0x56u.toUShort()
        'W' -> 0x0011u.toUShort() to 0x57u.toUShort()
        'X' -> 0x002Du.toUShort() to 0x58u.toUShort()
        'Y' -> 0x0015u.toUShort() to 0x59u.toUShort()
        'Z' -> 0x002Cu.toUShort() to 0x5Au.toUShort()
        '0' -> 0x000Bu.toUShort() to 0x30u.toUShort()
        '1' -> 0x0002u.toUShort() to 0x31u.toUShort()
        '2' -> 0x0003u.toUShort() to 0x32u.toUShort()
        '3' -> 0x0004u.toUShort() to 0x33u.toUShort()
        '4' -> 0x0005u.toUShort() to 0x34u.toUShort()
        '5' -> 0x0006u.toUShort() to 0x35u.toUShort()
        '6' -> 0x0007u.toUShort() to 0x36u.toUShort()
        '7' -> 0x0008u.toUShort() to 0x37u.toUShort()
        '8' -> 0x0009u.toUShort() to 0x38u.toUShort()
        '9' -> 0x000Au.toUShort() to 0x39u.toUShort()
        else -> null
    }
}

/**
 * Sticky modifier controller (Ctrl / Alt / Shift / Win) for mobile soft-keyboard combos:
 * tapping a modifier latches it (`DOWN`); typing the next key sends the combo and cleanly
 * unlatches all sticky modifiers in reverse order so keys never stick on the host.
 */
class StickyModifierTracker(
    private val sender: KeyEventSender,
) {
    private val latched = LinkedHashMap<UByte, ModifierKey>()
    private val _activeMaskFlow = MutableStateFlow<UByte>(0u)
    val activeMaskFlow: StateFlow<UByte> = _activeMaskFlow.asStateFlow()

    @Synchronized
    fun toggle(mod: ModifierKey): Boolean {
        return if (latched.containsKey(mod.bit)) {
            latched.remove(mod.bit)
            val mask = activeMaskInternal()
            _activeMaskFlow.value = mask
            sender.sendKeyEvent(mod.scancode, mod.vk, pressed = false, modifiers = mask)
            false
        } else {
            latched[mod.bit] = mod
            val mask = activeMaskInternal()
            _activeMaskFlow.value = mask
            sender.sendKeyEvent(mod.scancode, mod.vk, pressed = true, modifiers = mask)
            true
        }
    }

    @Synchronized
    fun isActive(mod: ModifierKey): Boolean = latched.containsKey(mod.bit)

    @Synchronized
    fun hasAnyActive(): Boolean = latched.isNotEmpty()

    @Synchronized
    fun activeMask(): UByte = activeMaskInternal()

    @Synchronized
    fun tapKeyAndConsume(scancode: UShort, vk: UShort) {
        val mask = activeMaskInternal()
        sender.sendKeyEvent(scancode, vk, pressed = true, modifiers = mask)
        sender.sendKeyEvent(scancode, vk, pressed = false, modifiers = mask)
        releaseAllInternal()
    }

    /**
     * If sticky modifiers are active and `text` is a single ASCII key (e.g. `"f"` with `Ctrl` latched),
     * dispatches the real hardware combo (`Ctrl+F`), unlatches modifiers, and returns `true`.
     */
    @Synchronized
    fun tryConsumeAsciiCombo(text: String): Boolean {
        if (latched.isEmpty() || text.length != 1) return false
        val mapped = ShortcutCatalog.asciiToScancodeVk(text[0]) ?: return false
        tapKeyAndConsume(mapped.first, mapped.second)
        return true
    }

    @Synchronized
    fun releaseAll() {
        releaseAllInternal()
    }

    private fun activeMaskInternal(): UByte {
        var bits = 0
        for (k in latched.keys) {
            bits = bits or k.toInt()
        }
        return bits.toUByte()
    }

    private fun releaseAllInternal() {
        if (latched.isEmpty()) {
            _activeMaskFlow.value = 0u
            return
        }
        val mods = latched.values.toList().asReversed()
        latched.clear()
        _activeMaskFlow.value = 0u
        for (mod in mods) {
            sender.sendKeyEvent(mod.scancode, mod.vk, pressed = false, modifiers = 0u)
        }
    }
}

/**
 * Guarantees every pressed shortcut key (and any explicit modifier keys it requires)
 * receives matching `pressed = false` events in reverse order even on gesture cancellation,
 * overlapping shortcuts, or sheet dismissal.
 */
class ShortcutPressTracker(
    private val sender: KeyEventSender,
) {
    private val heldKeys = LinkedHashMap<String, ShortcutKey>()
    private val modifierRefCounts = LinkedHashMap<UByte, Int>()

    @Synchronized
    fun onPress(shortcut: ShortcutKey) {
        if (heldKeys.containsKey(shortcut.id)) return
        heldKeys[shortcut.id] = shortcut
        for (mod in ShortcutCatalog.modifierKeysFor(shortcut.modifiers)) {
            val prev = modifierRefCounts[mod.bit] ?: 0
            modifierRefCounts[mod.bit] = prev + 1
            if (prev == 0) {
                sender.sendKeyEvent(mod.scancode, mod.vk, pressed = true, modifiers = 0u)
            }
        }
        sender.sendKeyEvent(shortcut.scancode, shortcut.vk, pressed = true, modifiers = shortcut.modifiers)
    }

    @Synchronized
    fun onRelease(shortcut: ShortcutKey) {
        val removed = heldKeys.remove(shortcut.id) ?: return
        releaseShortcutInternal(removed)
    }

    @Synchronized
    fun triggerTap(shortcut: ShortcutKey) {
        onPress(shortcut)
        onRelease(shortcut)
    }

    @Synchronized
    fun releaseAll() {
        if (heldKeys.isEmpty()) return
        val snapshot = heldKeys.values.toList().asReversed()
        heldKeys.clear()
        for (key in snapshot) {
            releaseShortcutInternal(key)
        }
    }

    @Synchronized
    fun activeCount(): Int = heldKeys.size

    private fun releaseShortcutInternal(shortcut: ShortcutKey) {
        sender.sendKeyEvent(shortcut.scancode, shortcut.vk, pressed = false, modifiers = shortcut.modifiers)
        for (mod in ShortcutCatalog.modifierKeysFor(shortcut.modifiers).asReversed()) {
            val prev = modifierRefCounts[mod.bit] ?: 0
            if (prev <= 1) {
                modifierRefCounts.remove(mod.bit)
                if (prev == 1) {
                    sender.sendKeyEvent(mod.scancode, mod.vk, pressed = false, modifiers = 0u)
                }
            } else {
                modifierRefCounts[mod.bit] = prev - 1
            }
        }
    }
}

/**
 * Maps Android hardware/ADB [KeyEvent] codes to Windows scancodes/VKs or Unicode text.
 */
object AndroidKeyMapper {

    @Suppress("DEPRECATION")
    fun dispatchKeyEvent(event: KeyEvent, sender: KeyEventSender): Boolean {
        val action = event.action
        if (action == KeyEvent.ACTION_MULTIPLE) {
            val chars = event.characters
            if (!chars.isNullOrEmpty()) {
                for (chunk in ImeCommitHelper.chunkUtf8(chars)) {
                    sender.sendUnicodeText(chunk)
                }
                return true
            }
            return false
        }
        val pressed = when (action) {
            KeyEvent.ACTION_DOWN -> true
            KeyEvent.ACTION_UP -> false
            else -> return false
        }

        val mapped = mapKeyCode(event.keyCode)
        val mods = extractModifiers(event)
        if (mapped != null) {
            sender.sendKeyEvent(mapped.first, mapped.second, pressed, mods)
            return true
        }

        if (pressed) {
            val unicodeChar = event.unicodeChar
            if (unicodeChar != 0 &&
                (unicodeChar and KeyCharacterMap.COMBINING_ACCENT) == 0 &&
                !Character.isISOControl(unicodeChar)
            ) {
                sender.sendUnicodeText(String(Character.toChars(unicodeChar)))
                return true
            }
        }
        return false
    }

    private fun extractModifiers(event: KeyEvent): UByte {
        var mods = 0
        if (event.isCtrlPressed) mods = mods or ShortcutCatalog.MOD_CTRL.toInt()
        if (event.isShiftPressed) mods = mods or ShortcutCatalog.MOD_SHIFT.toInt()
        if (event.isAltPressed) mods = mods or ShortcutCatalog.MOD_ALT.toInt()
        if (event.isMetaPressed) mods = mods or ShortcutCatalog.MOD_WIN.toInt()
        return mods.toUByte()
    }

    fun mapKeyCode(keyCode: Int): Pair<UShort, UShort>? = when (keyCode) {
        KeyEvent.KEYCODE_ESCAPE -> 0x0001u.toUShort() to 0x1Bu.toUShort()
        KeyEvent.KEYCODE_TAB -> 0x000Fu.toUShort() to 0x09u.toUShort()
        KeyEvent.KEYCODE_ENTER, KeyEvent.KEYCODE_NUMPAD_ENTER -> 0x001Cu.toUShort() to 0x0Du.toUShort()
        KeyEvent.KEYCODE_DEL -> 0x000Eu.toUShort() to 0x08u.toUShort()
        KeyEvent.KEYCODE_FORWARD_DEL -> 0xE053u.toUShort() to 0x2Eu.toUShort()
        KeyEvent.KEYCODE_DPAD_UP -> 0xE048u.toUShort() to 0x26u.toUShort()
        KeyEvent.KEYCODE_DPAD_DOWN -> 0xE050u.toUShort() to 0x28u.toUShort()
        KeyEvent.KEYCODE_DPAD_LEFT -> 0xE04Bu.toUShort() to 0x25u.toUShort()
        KeyEvent.KEYCODE_DPAD_RIGHT -> 0xE04Du.toUShort() to 0x27u.toUShort()
        KeyEvent.KEYCODE_MOVE_HOME -> 0xE047u.toUShort() to 0x24u.toUShort()
        KeyEvent.KEYCODE_MOVE_END -> 0xE04Fu.toUShort() to 0x23u.toUShort()
        KeyEvent.KEYCODE_PAGE_UP -> 0xE049u.toUShort() to 0x21u.toUShort()
        KeyEvent.KEYCODE_PAGE_DOWN -> 0xE051u.toUShort() to 0x22u.toUShort()
        KeyEvent.KEYCODE_SPACE -> 0x0039u.toUShort() to 0x20u.toUShort()
        KeyEvent.KEYCODE_CTRL_LEFT -> 0x001Du.toUShort() to 0xA2u.toUShort()
        KeyEvent.KEYCODE_CTRL_RIGHT -> 0xE01Du.toUShort() to 0xA3u.toUShort()
        KeyEvent.KEYCODE_SHIFT_LEFT -> 0x002Au.toUShort() to 0xA0u.toUShort()
        KeyEvent.KEYCODE_SHIFT_RIGHT -> 0x0036u.toUShort() to 0xA1u.toUShort()
        KeyEvent.KEYCODE_ALT_LEFT -> 0x0038u.toUShort() to 0xA4u.toUShort()
        KeyEvent.KEYCODE_ALT_RIGHT -> 0xE038u.toUShort() to 0xA5u.toUShort()
        KeyEvent.KEYCODE_META_LEFT -> 0xE05Bu.toUShort() to 0x5Bu.toUShort()
        KeyEvent.KEYCODE_META_RIGHT -> 0xE05Cu.toUShort() to 0x5Cu.toUShort()
        in KeyEvent.KEYCODE_A..KeyEvent.KEYCODE_Z ->
            ShortcutCatalog.asciiToScancodeVk(('A'.code + (keyCode - KeyEvent.KEYCODE_A)).toChar())
        in KeyEvent.KEYCODE_0..KeyEvent.KEYCODE_9 ->
            ShortcutCatalog.asciiToScancodeVk(('0'.code + (keyCode - KeyEvent.KEYCODE_0)).toChar())
        in KeyEvent.KEYCODE_F1..KeyEvent.KEYCODE_F12 ->
            ShortcutCatalog.functionKeys.getOrNull(keyCode - KeyEvent.KEYCODE_F1)?.let { it.scancode to it.vk }
        else -> null
    }
}
