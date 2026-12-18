package com.remotedesktop.client.ui

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInHorizontally
import androidx.compose.animation.slideOutHorizontally
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.detectHorizontalDragGestures
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.defaultMinSize
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.Add
import androidx.compose.material.icons.rounded.ArrowDownward
import androidx.compose.material.icons.rounded.ArrowUpward
import androidx.compose.material.icons.rounded.Close
import androidx.compose.material.icons.rounded.ContentCopy
import androidx.compose.material.icons.rounded.ContentCut
import androidx.compose.material.icons.rounded.ContentPaste
import androidx.compose.material.icons.rounded.DeleteOutline
import androidx.compose.material.icons.rounded.FolderOpen
import androidx.compose.material.icons.rounded.Keyboard
import androidx.compose.material.icons.rounded.KeyboardReturn
import androidx.compose.material.icons.rounded.Lock
import androidx.compose.material.icons.rounded.MonitorHeart
import androidx.compose.material.icons.rounded.PowerSettingsNew
import androidx.compose.material.icons.rounded.RestartAlt
import androidx.compose.material.icons.rounded.Save
import androidx.compose.material.icons.rounded.ScreenshotMonitor
import androidx.compose.material.icons.rounded.SelectAll
import androidx.compose.material.icons.rounded.Tune
import androidx.compose.material.icons.rounded.Undo
import androidx.compose.material.icons.rounded.ViewCarousel
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.OutlinedTextFieldDefaults
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.Immutable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.kyant.capsule.ContinuousCapsule
import com.kyant.capsule.ContinuousRoundedRectangle
import com.remotedesktop.client.ui.liquid.LiquidGlassSwitch
import com.remotedesktop.client.ui.liquid.RemoteGlassTileSurface
import com.remotedesktop.client.ui.liquid.RemoteLiquidGlassSurface
import org.json.JSONArray
import org.json.JSONObject

enum class QuickActionKind {
    SHORTCUT_KEY,
    SYSTEM_LOCK,
    SYSTEM_RESTART,
    SYSTEM_SHUTDOWN,
}

@Immutable
data class QuickShortcutItem(
    val id: String,
    val label: String,
    val kind: QuickActionKind = QuickActionKind.SHORTCUT_KEY,
    val scancode: Int = 0,
    val vk: Int = 0,
    val modifiers: Int = 0,
    val enabled: Boolean = true,
    val isCustom: Boolean = false,
)

object QuickShortcutDefaults {
    private val MOD_CTRL = ShortcutCatalog.MOD_CTRL.toInt()
    private val MOD_SHIFT = ShortcutCatalog.MOD_SHIFT.toInt()
    private val MOD_ALT = ShortcutCatalog.MOD_ALT.toInt()
    private val MOD_WIN = ShortcutCatalog.MOD_WIN.toInt()

    val builtInItems: List<QuickShortcutItem> = listOf(
        QuickShortcutItem("sys_lock", "锁定电脑", QuickActionKind.SYSTEM_LOCK, enabled = true),
        QuickShortcutItem("ctrl_c", "复制", QuickActionKind.SHORTCUT_KEY, 0x002E, 0x43, MOD_CTRL, enabled = true),
        QuickShortcutItem("ctrl_v", "粘贴", QuickActionKind.SHORTCUT_KEY, 0x002F, 0x56, MOD_CTRL, enabled = true),
        QuickShortcutItem("ctrl_x", "剪切", QuickActionKind.SHORTCUT_KEY, 0x002D, 0x58, MOD_CTRL, enabled = true),
        QuickShortcutItem("ctrl_a", "全选", QuickActionKind.SHORTCUT_KEY, 0x001E, 0x41, MOD_CTRL, enabled = true),
        QuickShortcutItem("ctrl_z", "撤销", QuickActionKind.SHORTCUT_KEY, 0x002C, 0x5A, MOD_CTRL, enabled = true),
        QuickShortcutItem("task_mgr", "任务管理器", QuickActionKind.SHORTCUT_KEY, 0x0001, 0x1B, MOD_CTRL or MOD_SHIFT, enabled = true),
        QuickShortcutItem("snip", "区域截屏", QuickActionKind.SHORTCUT_KEY, 0x001F, 0x53, MOD_WIN or MOD_SHIFT, enabled = true),
        QuickShortcutItem("sys_restart", "重启电脑", QuickActionKind.SYSTEM_RESTART, enabled = true),
        QuickShortcutItem("sys_shutdown", "关闭电脑", QuickActionKind.SYSTEM_SHUTDOWN, enabled = true),
        QuickShortcutItem("win_osk", "Win 键盘", QuickActionKind.SHORTCUT_KEY, 0x0018, 0x4F, MOD_WIN or MOD_CTRL, enabled = true),
        QuickShortcutItem("ctrl_s", "保存", QuickActionKind.SHORTCUT_KEY, 0x001F, 0x53, MOD_CTRL, enabled = false),
        QuickShortcutItem("alt_tab", "切换窗口", QuickActionKind.SHORTCUT_KEY, 0x000F, 0x09, MOD_ALT, enabled = false),
        QuickShortcutItem("alt_f4", "关闭窗口", QuickActionKind.SHORTCUT_KEY, 0x003E, 0x73, MOD_ALT, enabled = false),
        QuickShortcutItem("win_e", "文件管理", QuickActionKind.SHORTCUT_KEY, 0x0012, 0x45, MOD_WIN, enabled = false),
        QuickShortcutItem("esc", "Esc", QuickActionKind.SHORTCUT_KEY, 0x0001, 0x1B, 0, enabled = false),
    )

    val customKeyChoices: List<Triple<String, Int, Int>> = listOf(
        Triple("Esc", 0x0001, 0x1B),
        Triple("Tab", 0x000F, 0x09),
        Triple("Enter", 0x001C, 0x0D),
        Triple("Space", 0x0039, 0x20),
        Triple("Del", 0xE053, 0x2E),
        Triple("F4", 0x003E, 0x73),
        Triple("F5", 0x003F, 0x74),
        Triple("F11", 0x0057, 0x7A),
        Triple("F12", 0x0058, 0x7B),
        Triple("A", 0x001E, 0x41),
        Triple("C", 0x002E, 0x43),
        Triple("D", 0x0020, 0x44),
        Triple("E", 0x0012, 0x45),
        Triple("F", 0x0021, 0x46),
        Triple("L", 0x0026, 0x4C),
        Triple("P", 0x0019, 0x50),
        Triple("R", 0x0013, 0x52),
        Triple("S", 0x001F, 0x53),
        Triple("T", 0x0014, 0x54),
        Triple("V", 0x002F, 0x56),
        Triple("W", 0x0011, 0x57),
        Triple("X", 0x002D, 0x58),
        Triple("Y", 0x0015, 0x59),
        Triple("Z", 0x002C, 0x5A),
    )

    fun deserialize(raw: String): List<QuickShortcutItem> {
        if (raw.isBlank()) return builtInItems
        return runCatching {
            val arr = JSONArray(raw)
            val parsed = buildList(arr.length()) {
                for (i in 0 until arr.length()) {
                    val obj = arr.getJSONObject(i)
                    val id = obj.optString("id")
                    val label = obj.optString("label")
                    if (id.isBlank() || label.isBlank()) continue
                    val kind = QuickActionKind.entries.find { it.name == obj.optString("kind") }
                        ?: QuickActionKind.SHORTCUT_KEY
                    add(
                        QuickShortcutItem(
                            id = id,
                            label = label,
                            kind = kind,
                            scancode = obj.optInt("scancode", 0),
                            vk = obj.optInt("vk", 0),
                            modifiers = obj.optInt("modifiers", 0),
                            enabled = obj.optBoolean("enabled", true),
                            isCustom = obj.optBoolean("isCustom", false),
                        )
                    )
                }
            }
            if (parsed.isEmpty()) builtInItems else parsed
        }.getOrDefault(builtInItems)
    }

    fun serialize(items: List<QuickShortcutItem>): String {
        val arr = JSONArray()
        for (item in items) {
            arr.put(
                JSONObject()
                    .put("id", item.id)
                    .put("label", item.label)
                    .put("kind", item.kind.name)
                    .put("scancode", item.scancode)
                    .put("vk", item.vk)
                    .put("modifiers", item.modifiers)
                    .put("enabled", item.enabled)
                    .put("isCustom", item.isCustom)
            )
        }
        return arr.toString()
    }

    fun iconFor(item: QuickShortcutItem): ImageVector = when (item.kind) {
        QuickActionKind.SYSTEM_LOCK -> Icons.Rounded.Lock
        QuickActionKind.SYSTEM_RESTART -> Icons.Rounded.RestartAlt
        QuickActionKind.SYSTEM_SHUTDOWN -> Icons.Rounded.PowerSettingsNew
        QuickActionKind.SHORTCUT_KEY -> when (item.id) {
            "ctrl_c" -> Icons.Rounded.ContentCopy
            "ctrl_v" -> Icons.Rounded.ContentPaste
            "ctrl_x" -> Icons.Rounded.ContentCut
            "ctrl_a" -> Icons.Rounded.SelectAll
            "ctrl_z" -> Icons.Rounded.Undo
            "ctrl_s" -> Icons.Rounded.Save
            "task_mgr" -> Icons.Rounded.MonitorHeart
            "snip" -> Icons.Rounded.ScreenshotMonitor
            "win_osk" -> Icons.Rounded.Keyboard
            "alt_tab" -> Icons.Rounded.ViewCarousel
            "alt_f4" -> Icons.Rounded.Close
            "win_e" -> Icons.Rounded.FolderOpen
            else -> Icons.Rounded.KeyboardReturn
        }
    }
}

/**
 * Wujie-inspired (`无界趣连`) Upper-Left Edge Horizontal Swipe-Out Customizable Liquid Glass
 * Quick Shortcut Rail:
 * - Subtle translucent crystal pull handle tucked at the upper-left edge (zero desktop overlap).
 * - Swiping right from the left edge (or tapping the handle) slides out a frosted Liquid Glass
 *   vertical rail containing one-tap PC shortcuts, immediate `锁定电脑` (no confirmation),
 *   2-step-confirmed `重启电脑` / `关闭电脑`, and an inline `自定义` shortcut editor!
 */
@Composable
fun LeftQuickShortcutEdgeAndRail(
    expanded: Boolean,
    items: List<QuickShortcutItem>,
    safeInsets: SafeEdgeInsets,
    topHandleOffsetDp: androidx.compose.ui.unit.Dp,
    onExpandedChange: (Boolean) -> Unit,
    onFireShortcut: (QuickShortcutItem) -> Unit,
    onLockHost: () -> Unit,
    onRestartHost: () -> Unit,
    onShutdownHost: () -> Unit,
    onUpdateItems: (List<QuickShortcutItem>) -> Unit,
    modifier: Modifier = Modifier,
    leftMouseTriggersVisible: Boolean = false,
) {
    val haptic = LocalHapticFeedback.current
    val density = LocalDensity.current
    val swipeOpenThresholdPx = with(density) { 26.dp.toPx() }
    val swipeCloseThresholdPx = with(density) { 30.dp.toPx() }

    var pendingPowerConfirm by remember { mutableStateOf<QuickActionKind?>(null) }
    var showCustomizeDialog by remember { mutableStateOf(false) }

    Box(modifier = modifier.fillMaxSize()) {
        // Subtle upper-left edge swipe handle (hidden when rail is expanded or left virtual mouse triggers are shown)
        AnimatedVisibility(
            visible = !expanded && !leftMouseTriggersVisible,
            enter = fadeIn(tween(140)),
            exit = fadeOut(tween(100)),
            modifier = Modifier
                .align(Alignment.TopStart)
                .padding(top = topHandleOffsetDp),
        ) {
            var dragAccumPx by remember { mutableFloatStateOf(0f) }
            Box(
                modifier = Modifier
                    .width(28.dp)
                    .height(84.dp)
                    .testTag("LeftQuickRailHandle")
                    .semantics { contentDescription = "展开左侧快捷栏" }
                    .clickable(
                        interactionSource = remember { MutableInteractionSource() },
                        indication = null,
                        onClick = {
                            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                            onExpandedChange(true)
                        },
                    )
                    .pointerInput(Unit) {
                        detectHorizontalDragGestures(
                            onDragStart = { dragAccumPx = 0f },
                            onHorizontalDrag = { _, dragAmount ->
                                dragAccumPx += dragAmount
                                if (dragAccumPx >= swipeOpenThresholdPx) {
                                    dragAccumPx = 0f
                                    haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                    onExpandedChange(true)
                                }
                            },
                            onDragEnd = { dragAccumPx = 0f },
                            onDragCancel = { dragAccumPx = 0f },
                        )
                    },
                contentAlignment = Alignment.CenterStart,
            ) {
                Box(
                    modifier = Modifier
                        .padding(start = 3.dp)
                        .width(5.dp)
                        .height(48.dp)
                        .clip(ContinuousCapsule)
                        .background(Color.White.copy(alpha = 0.48f))
                        .border(0.6.dp, Color.White.copy(alpha = 0.72f), ContinuousCapsule),
                )
            }
        }

        // Scrim tap-to-dismiss while rail is expanded
        AnimatedVisibility(
            visible = expanded,
            enter = fadeIn(tween(150)),
            exit = fadeOut(tween(120)),
        ) {
            Box(
                modifier = Modifier
                    .fillMaxSize()
                    .background(Color.Black.copy(alpha = 0.18f))
                    .clickable(
                        interactionSource = remember { MutableInteractionSource() },
                        indication = null,
                        onClick = { onExpandedChange(false) },
                    ),
            )
        }

        // Slide-out Liquid Glass Shortcut Rail
        AnimatedVisibility(
            visible = expanded,
            enter = slideInHorizontally(tween(190)) { -it } + fadeIn(tween(150)),
            exit = slideOutHorizontally(tween(150)) { -it } + fadeOut(tween(120)),
            modifier = Modifier
                .align(Alignment.CenterStart)
                .fillMaxHeight()
                .padding(
                    start = 8.dp,
                    top = safeInsets.top + 8.dp,
                    bottom = safeInsets.bottom + 8.dp,
                ),
        ) {
            var closeDragPx by remember { mutableFloatStateOf(0f) }
            val activeItems = remember(items) { items.filter { it.enabled } }

            RemoteLiquidGlassSurface(
                shape = ContinuousRoundedRectangle(24.dp),
                modifier = Modifier
                    .width(96.dp)
                    .fillMaxHeight()
                    .testTag("LeftQuickShortcutRail")
                    .pointerInput(Unit) {
                        detectHorizontalDragGestures(
                            onDragStart = { closeDragPx = 0f },
                            onHorizontalDrag = { _, dragAmount ->
                                closeDragPx += dragAmount
                                if (closeDragPx <= -swipeCloseThresholdPx) {
                                    closeDragPx = 0f
                                    onExpandedChange(false)
                                }
                            },
                            onDragEnd = { closeDragPx = 0f },
                            onDragCancel = { closeDragPx = 0f },
                        )
                    },
            ) {
                Column(
                    modifier = Modifier
                        .fillMaxSize()
                        .padding(horizontal = 8.dp, vertical = 10.dp),
                    horizontalAlignment = Alignment.CenterHorizontally,
                ) {
                    Text(
                        text = "快捷栏",
                        color = Color.White.copy(alpha = 0.85f),
                        fontSize = 11.sp,
                        fontWeight = FontWeight.SemiBold,
                        maxLines = 1,
                    )
                    Spacer(Modifier.height(8.dp))

                    Column(
                        modifier = Modifier
                            .weight(1f)
                            .fillMaxWidth()
                            .verticalScroll(rememberScrollState()),
                        verticalArrangement = Arrangement.spacedBy(8.dp),
                        horizontalAlignment = Alignment.CenterHorizontally,
                    ) {
                        activeItems.forEach { item ->
                            val isDanger = item.kind == QuickActionKind.SYSTEM_SHUTDOWN ||
                                item.kind == QuickActionKind.SYSTEM_RESTART
                            val accentTint = when (item.kind) {
                                QuickActionKind.SYSTEM_SHUTDOWN -> Color(0xFFEF4444)
                                QuickActionKind.SYSTEM_RESTART -> Color(0xFFF59E0B)
                                QuickActionKind.SYSTEM_LOCK -> Color(0xFF38BDF8)
                                QuickActionKind.SHORTCUT_KEY -> Color(0xFF3B82F6)
                            }
                            RemoteGlassTileSurface(
                                active = false,
                                accentColor = accentTint,
                                shape = ContinuousRoundedRectangle(15.dp),
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .clickable {
                                        haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                        when (item.kind) {
                                            QuickActionKind.SYSTEM_LOCK -> {
                                                // User requirement: Lock Screen fires immediately with NO confirm dialog!
                                                onLockHost()
                                                onExpandedChange(false)
                                            }
                                            QuickActionKind.SYSTEM_RESTART -> {
                                                pendingPowerConfirm = QuickActionKind.SYSTEM_RESTART
                                            }
                                            QuickActionKind.SYSTEM_SHUTDOWN -> {
                                                pendingPowerConfirm = QuickActionKind.SYSTEM_SHUTDOWN
                                            }
                                            QuickActionKind.SHORTCUT_KEY -> {
                                                onFireShortcut(item)
                                                onExpandedChange(false)
                                            }
                                        }
                                    }
                                    .padding(vertical = 8.dp, horizontal = 4.dp),
                            ) {
                                Column(
                                    modifier = Modifier.fillMaxWidth(),
                                    horizontalAlignment = Alignment.CenterHorizontally,
                                    verticalArrangement = Arrangement.spacedBy(4.dp),
                                ) {
                                    Icon(
                                        imageVector = QuickShortcutDefaults.iconFor(item),
                                        contentDescription = item.label,
                                        tint = if (isDanger) accentTint else Color.White,
                                        modifier = Modifier.size(19.dp),
                                    )
                                    Text(
                                        text = item.label,
                                        color = if (isDanger) accentTint else Color(0xFFE5ECFF),
                                        fontSize = 10.5.sp,
                                        fontWeight = FontWeight.Medium,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                        textAlign = TextAlign.Center,
                                    )
                                }
                            }
                        }
                    }

                    Spacer(Modifier.height(8.dp))
                    HorizontalDivider(color = Color.White.copy(alpha = 0.14f))
                    Spacer(Modifier.height(8.dp))

                    RemoteGlassTileSurface(
                        active = true,
                        accentColor = Color(0xFF3B82F6),
                        shape = ContinuousCapsule,
                        modifier = Modifier
                            .fillMaxWidth()
                            .testTag("CustomizeQuickRailBtn")
                            .clickable {
                                showCustomizeDialog = true
                            }
                            .padding(vertical = 7.dp),
                    ) {
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.Center,
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Icon(
                                imageVector = Icons.Rounded.Tune,
                                contentDescription = "自定义",
                                tint = Color.White,
                                modifier = Modifier.size(14.dp),
                            )
                            Spacer(Modifier.width(4.dp))
                            Text(
                                text = "自定义",
                                color = Color.White,
                                fontSize = 11.sp,
                                fontWeight = FontWeight.SemiBold,
                            )
                        }
                    }
                }
            }
        }
    }

    // Mandatory 2-step confirmation dialog for Restart / Shutdown (NEVER for LockScreen!)
    val confirmKind = pendingPowerConfirm
    if (confirmKind != null) {
        val isShutdown = confirmKind == QuickActionKind.SYSTEM_SHUTDOWN
        AlertDialog(
            onDismissRequest = { pendingPowerConfirm = null },
            containerColor = Color(0xF2151C2B),
            titleContentColor = Color.White,
            textContentColor = Color(0xFFCBD5E1),
            title = {
                Text(
                    text = if (isShutdown) "确认关闭远程电脑？" else "确认重启远程电脑？",
                    fontWeight = FontWeight.Bold,
                    fontSize = 17.sp,
                )
            },
            text = {
                Text(
                    text = if (isShutdown) {
                        "电脑将立即执行关机操作，未保存的文档可能丢失，且关机后无法直接重连。确定要关机吗？"
                    } else {
                        "电脑将立即执行重启操作，远控连接会暂时断开，请确认已保存当前工作。"
                    },
                    fontSize = 13.sp,
                    lineHeight = 19.sp,
                )
            },
            confirmButton = {
                TextButton(
                    onClick = {
                        pendingPowerConfirm = null
                        onExpandedChange(false)
                        if (isShutdown) onShutdownHost() else onRestartHost()
                    },
                ) {
                    Text(
                        text = if (isShutdown) "确认关机" else "确认重启",
                        color = if (isShutdown) Color(0xFFF87171) else Color(0xFFFBBF24),
                        fontWeight = FontWeight.Bold,
                    )
                }
            },
            dismissButton = {
                TextButton(onClick = { pendingPowerConfirm = null }) {
                    Text("取消", color = Color(0xFF94A3B8))
                }
            },
        )
    }

    if (showCustomizeDialog) {
        QuickShortcutCustomizeDialog(
            items = items,
            onDismiss = { showCustomizeDialog = false },
            onSave = { updated ->
                onUpdateItems(updated)
                showCustomizeDialog = false
            },
        )
    }
}

@Composable
private fun QuickShortcutCustomizeDialog(
    items: List<QuickShortcutItem>,
    onDismiss: () -> Unit,
    onSave: (List<QuickShortcutItem>) -> Unit,
) {
    var working by remember(items) { mutableStateOf(items) }
    var customLabel by remember { mutableStateOf("") }
    var useCtrl by remember { mutableStateOf(true) }
    var useShift by remember { mutableStateOf(false) }
    var useAlt by remember { mutableStateOf(false) }
    var useWin by remember { mutableStateOf(false) }
    var selectedKeyIdx by remember { mutableStateOf(0) }

    AlertDialog(
        onDismissRequest = onDismiss,
        containerColor = Color(0xF5141B29),
        titleContentColor = Color.White,
        textContentColor = Color(0xFFE2E8F0),
        title = {
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text("自定义左侧快捷栏", fontSize = 16.sp, fontWeight = FontWeight.Bold)
                TextButton(onClick = { working = QuickShortcutDefaults.builtInItems }) {
                    Text("恢复默认", fontSize = 12.sp, color = Color(0xFF60A5FA))
                }
            }
        },
        text = {
            Column(
                modifier = Modifier
                    .widthIn(min = 320.dp)
                    .heightIn(max = 260.dp)
                    .verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                // Add custom hotkey builder
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .clip(ContinuousRoundedRectangle(14.dp))
                        .background(Color.White.copy(alpha = 0.06f))
                        .border(0.75.dp, Color.White.copy(alpha = 0.14f), ContinuousRoundedRectangle(14.dp))
                        .padding(10.dp),
                    verticalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    Text("新增自定义组合键", fontSize = 12.sp, fontWeight = FontWeight.SemiBold, color = Color(0xFF93C5FD))
                    OutlinedTextField(
                        value = customLabel,
                        onValueChange = { if (it.length <= 10) customLabel = it },
                        placeholder = { Text("名称（如 刷新 / 查找）", fontSize = 12.sp, color = Color(0xFF94A3B8)) },
                        singleLine = true,
                        colors = OutlinedTextFieldDefaults.colors(
                            focusedTextColor = Color.White,
                            unfocusedTextColor = Color.White,
                            focusedBorderColor = Color(0xFF60A5FA),
                            unfocusedBorderColor = Color.White.copy(alpha = 0.22f),
                        ),
                        modifier = Modifier.fillMaxWidth(),
                    )
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        ModToggleChip("Ctrl", useCtrl) { useCtrl = !useCtrl }
                        ModToggleChip("Shift", useShift) { useShift = !useShift }
                        ModToggleChip("Alt", useAlt) { useAlt = !useAlt }
                        ModToggleChip("Win", useWin) { useWin = !useWin }
                    }
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .horizontalScroll(rememberScrollState()),
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        QuickShortcutDefaults.customKeyChoices.forEachIndexed { idx, (keyName, _, _) ->
                            ModToggleChip(keyName, selectedKeyIdx == idx) { selectedKeyIdx = idx }
                        }
                    }
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.End,
                    ) {
                        RemoteGlassTileSurface(
                            active = true,
                            accentColor = Color(0xFF2563EB),
                            shape = ContinuousCapsule,
                            modifier = Modifier
                                .clickable {
                                    val (kName, sc, vk) = QuickShortcutDefaults.customKeyChoices[selectedKeyIdx]
                                    var mods = 0
                                    if (useCtrl) mods = mods or ShortcutCatalog.MOD_CTRL.toInt()
                                    if (useShift) mods = mods or ShortcutCatalog.MOD_SHIFT.toInt()
                                    if (useAlt) mods = mods or ShortcutCatalog.MOD_ALT.toInt()
                                    if (useWin) mods = mods or ShortcutCatalog.MOD_WIN.toInt()
                                    val autoName = buildString {
                                        if (useCtrl) append("Ctrl+")
                                        if (useShift) append("Shift+")
                                        if (useAlt) append("Alt+")
                                        if (useWin) append("Win+")
                                        append(kName)
                                    }
                                    val label = customLabel.trim().ifEmpty { autoName }
                                    val newItem = QuickShortcutItem(
                                        id = "custom_${System.currentTimeMillis()}",
                                        label = label,
                                        kind = QuickActionKind.SHORTCUT_KEY,
                                        scancode = sc,
                                        vk = vk,
                                        modifiers = mods,
                                        enabled = true,
                                        isCustom = true,
                                    )
                                    working = listOf(newItem) + working
                                    customLabel = ""
                                }
                                .padding(horizontal = 12.dp, vertical = 6.dp),
                        ) {
                            Row(verticalAlignment = Alignment.CenterVertically) {
                                Icon(Icons.Rounded.Add, contentDescription = null, tint = Color.White, modifier = Modifier.size(14.dp))
                                Spacer(Modifier.width(4.dp))
                                Text("添加到快捷栏", color = Color.White, fontSize = 11.5.sp, fontWeight = FontWeight.SemiBold)
                            }
                        }
                    }
                }

                // Existing items enable / reorder / delete list
                working.forEachIndexed { idx, item ->
                    key(item.id) {
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .clip(ContinuousRoundedRectangle(12.dp))
                                .background(Color.White.copy(alpha = 0.05f))
                                .padding(horizontal = 10.dp, vertical = 4.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(2.dp),
                        ) {
                            Icon(
                                imageVector = QuickShortcutDefaults.iconFor(item),
                                contentDescription = null,
                                tint = Color(0xFF93C5FD),
                                modifier = Modifier.size(16.dp),
                            )
                            Spacer(Modifier.width(4.dp))
                            Text(
                                text = item.label,
                                color = Color.White,
                                fontSize = 12.5.sp,
                                modifier = Modifier.weight(1f),
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                            if (idx > 0) {
                                Box(
                                    modifier = Modifier
                                        .defaultMinSize(minWidth = 44.dp, minHeight = 44.dp)
                                        .clip(CircleShape)
                                        .clickable {
                                            val m = working.toMutableList()
                                            val prev = m[idx - 1]
                                            m[idx - 1] = m[idx]
                                            m[idx] = prev
                                            working = m
                                        },
                                    contentAlignment = Alignment.Center,
                                ) {
                                    Icon(
                                        imageVector = Icons.Rounded.ArrowUpward,
                                        contentDescription = "上移",
                                        tint = Color(0xFF94A3B8),
                                        modifier = Modifier.size(18.dp),
                                    )
                                }
                            }
                            if (idx < working.lastIndex) {
                                Box(
                                    modifier = Modifier
                                        .defaultMinSize(minWidth = 44.dp, minHeight = 44.dp)
                                        .clip(CircleShape)
                                        .clickable {
                                            val m = working.toMutableList()
                                            val next = m[idx + 1]
                                            m[idx + 1] = m[idx]
                                            m[idx] = next
                                            working = m
                                        },
                                    contentAlignment = Alignment.Center,
                                ) {
                                    Icon(
                                        imageVector = Icons.Rounded.ArrowDownward,
                                        contentDescription = "下移",
                                        tint = Color(0xFF94A3B8),
                                        modifier = Modifier.size(18.dp),
                                    )
                                }
                            }
                            if (item.isCustom) {
                                Box(
                                    modifier = Modifier
                                        .defaultMinSize(minWidth = 44.dp, minHeight = 44.dp)
                                        .clip(CircleShape)
                                        .clickable {
                                            working = working.filterNot { it.id == item.id }
                                        },
                                    contentAlignment = Alignment.Center,
                                ) {
                                    Icon(
                                        imageVector = Icons.Rounded.DeleteOutline,
                                        contentDescription = "删除",
                                        tint = Color(0xFFF87171),
                                        modifier = Modifier.size(18.dp),
                                    )
                                }
                            }
                            LiquidGlassSwitch(
                                checked = item.enabled,
                                onCheckedChange = { on ->
                                    working = working.map { if (it.id == item.id) it.copy(enabled = on) else it }
                                },
                                darkGlass = true,
                            )
                        }
                    }
                }
            }
        },
        confirmButton = {
            TextButton(onClick = { onSave(working) }) {
                Text("保存", color = Color(0xFF60A5FA), fontWeight = FontWeight.Bold)
            }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) {
                Text("取消", color = Color(0xFF94A3B8))
            }
        },
    )
}

@Composable
private fun ModToggleChip(
    label: String,
    selected: Boolean,
    onClick: () -> Unit,
) {
    Box(
        modifier = Modifier
            .clip(CircleShape)
            .background(if (selected) Color(0xFF2563EB) else Color.White.copy(alpha = 0.08f))
            .border(
                0.7.dp,
                if (selected) Color.White.copy(alpha = 0.45f) else Color.White.copy(alpha = 0.16f),
                CircleShape,
            )
            .clickable(onClick = onClick)
            .padding(horizontal = 9.dp, vertical = 4.dp),
    ) {
        Text(
            text = label,
            color = Color.White,
            fontSize = 11.sp,
            fontWeight = if (selected) FontWeight.SemiBold else FontWeight.Normal,
        )
    }
}
