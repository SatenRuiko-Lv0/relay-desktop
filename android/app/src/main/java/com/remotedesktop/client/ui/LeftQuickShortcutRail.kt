package com.remotedesktop.client.ui

import androidx.activity.compose.BackHandler
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.spring
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInHorizontally
import androidx.compose.animation.slideOutHorizontally
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.gestures.detectDragGesturesAfterLongPress
import androidx.compose.foundation.gestures.detectHorizontalDragGestures
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.gestures.detectVerticalDragGestures
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.interaction.collectIsPressedAsState
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.defaultMinSize
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.rounded.KeyboardReturn
import androidx.compose.material.icons.automirrored.rounded.Undo
import androidx.compose.material.icons.rounded.Add
import androidx.compose.material.icons.rounded.Close
import androidx.compose.material.icons.rounded.ContentCopy
import androidx.compose.material.icons.rounded.ContentCut
import androidx.compose.material.icons.rounded.ContentPaste
import androidx.compose.material.icons.rounded.DragIndicator
import androidx.compose.material.icons.rounded.FolderOpen
import androidx.compose.material.icons.rounded.Keyboard
import androidx.compose.material.icons.rounded.Lock
import androidx.compose.material.icons.rounded.MonitorHeart
import androidx.compose.material.icons.rounded.PowerSettingsNew
import androidx.compose.material.icons.rounded.RestartAlt
import androidx.compose.material.icons.rounded.Save
import androidx.compose.material.icons.rounded.ScreenshotMonitor
import androidx.compose.material.icons.rounded.SelectAll
import androidx.compose.material.icons.rounded.Tune
import androidx.compose.material.icons.rounded.ViewCarousel
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.OutlinedTextFieldDefaults
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.VerticalDivider
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.Immutable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.shadow
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.LayoutCoordinates
import androidx.compose.ui.layout.onGloballyPositioned
import androidx.compose.ui.layout.positionInParent
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.role
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.zIndex
import com.kyant.capsule.ContinuousCapsule
import com.kyant.capsule.ContinuousRoundedRectangle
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

/**
 * Pure list-reordering helper used by manual drag-and-drop sorting in the Quick Shortcut Editor.
 * Bounds-safe: out-of-range or equal indices return [items] untouched while preserving all fields
 * (including any disabled items in the list).
 */
fun reorderQuickShortcutItems(
    items: List<QuickShortcutItem>,
    fromIndex: Int,
    toIndex: Int,
): List<QuickShortcutItem> {
    if (fromIndex !in items.indices || toIndex !in items.indices || fromIndex == toIndex) {
        return items
    }
    val mutable = items.toMutableList()
    val moved = mutable.removeAt(fromIndex)
    mutable.add(toIndex, moved)
    return mutable
}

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

    fun keycapHintFor(item: QuickShortcutItem): String = when (item.kind) {
        QuickActionKind.SYSTEM_LOCK -> "立即锁屏"
        QuickActionKind.SYSTEM_RESTART -> "二次确认"
        QuickActionKind.SYSTEM_SHUTDOWN -> "二次确认"
        QuickActionKind.SHORTCUT_KEY -> when (item.id) {
            "task_mgr" -> "Ctrl+Shift+Esc"
            "win_osk" -> "Win+Ctrl+O"
            else -> buildString {
                if ((item.modifiers and MOD_CTRL) != 0) append("Ctrl+")
                if ((item.modifiers and MOD_SHIFT) != 0) append("Shift+")
                if ((item.modifiers and MOD_ALT) != 0) append("Alt+")
                if ((item.modifiers and MOD_WIN) != 0) append("Win+")
                val keyName = customKeyChoices.firstOrNull { (_, sc, vk) ->
                    sc == item.scancode && vk == item.vk
                }?.first ?: item.label
                append(keyName)
            }
        }
    }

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
            "ctrl_z" -> Icons.AutoMirrored.Rounded.Undo
            "ctrl_s" -> Icons.Rounded.Save
            "task_mgr" -> Icons.Rounded.MonitorHeart
            "snip" -> Icons.Rounded.ScreenshotMonitor
            "win_osk" -> Icons.Rounded.Keyboard
            "alt_tab" -> Icons.Rounded.ViewCarousel
            "alt_f4" -> Icons.Rounded.Close
            "win_e" -> Icons.Rounded.FolderOpen
            else -> Icons.AutoMirrored.Rounded.KeyboardReturn
        }
    }
}

private val DockShape = ContinuousRoundedRectangle(24.dp)
private val DockTileShape = ContinuousRoundedRectangle(15.dp)
private val EditorRowShape = ContinuousRoundedRectangle(14.dp)
private val EditorPanelShape = ContinuousRoundedRectangle(18.dp)

/**
 * Center-Left Edge Swipe-Out 2-Column Liquid Glass Quick Shortcut Dock + Drag-and-Drop Customizer:
 * - Center-left pull handle avoids colliding with Top-Left telemetry HUD & Bottom-Left monitor pill
 * - Expanded dock renders a clean 2-column Liquid Glass tile grid with keycap hints & Q-elastic press
 * - `锁定电脑` fires immediately (no confirm); `重启电脑` & `关闭电脑` require 2-step confirm
 * - Spacious drag-and-drop editor (`1 · 2 · 3`) replaces clunky ↑/↓ arrows cleanly
 */
@OptIn(ExperimentalFoundationApi::class)
@Composable
fun LeftQuickShortcutEdgeAndRail(
    expanded: Boolean,
    items: List<QuickShortcutItem>,
    safeInsets: SafeEdgeInsets,
    topHandleOffsetDp: Dp = 0.dp,
    onExpandedChange: (Boolean) -> Unit,
    onFireShortcut: (QuickShortcutItem) -> Unit,
    onLockHost: () -> Unit,
    onRestartHost: () -> Unit,
    onShutdownHost: () -> Unit,
    onUpdateItems: (List<QuickShortcutItem>) -> Unit,
    modifier: Modifier = Modifier,
    leftMouseTriggersVisible: Boolean = false,
) {
    @Suppress("UNUSED_VARIABLE")
    val unusedCompatTopOffset = topHandleOffsetDp
    val haptic = LocalHapticFeedback.current
    val density = LocalDensity.current
    val swipeOpenThresholdPx = with(density) { 26.dp.toPx() }
    val swipeCloseThresholdPx = with(density) { 30.dp.toPx() }

    var pendingPowerConfirm by remember { mutableStateOf<QuickActionKind?>(null) }
    var showCustomizeOverlay by remember { mutableStateOf(false) }

    Box(modifier = modifier.fillMaxSize()) {
        // Center-left pull handle (cleanly separated between top-left telemetry HUD and bottom-left monitor pill)
        AnimatedVisibility(
            visible = !expanded && !leftMouseTriggersVisible,
            enter = fadeIn(tween(140)),
            exit = fadeOut(tween(100)),
            modifier = Modifier.align(Alignment.CenterStart),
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
                        .width(4.5.dp)
                        .height(48.dp)
                        .clip(ContinuousCapsule)
                        .background(Color.White.copy(alpha = 0.48f))
                        .border(0.6.dp, Color.White.copy(alpha = 0.72f), ContinuousCapsule),
                )
            }
        }

        // Scrim tap-to-dismiss while dock is expanded
        AnimatedVisibility(
            visible = expanded,
            enter = fadeIn(tween(150)),
            exit = fadeOut(tween(120)),
        ) {
            Box(
                modifier = Modifier
                    .fillMaxSize()
                    .background(Color.Black.copy(alpha = 0.20f))
                    .clickable(
                        interactionSource = remember { MutableInteractionSource() },
                        indication = null,
                        onClick = { onExpandedChange(false) },
                    ),
            )
        }

        // Slide-out 188dp 2-Column Liquid Glass Floating Dock
        AnimatedVisibility(
            visible = expanded,
            enter = slideInHorizontally(
                animationSpec = spring(dampingRatio = 0.72f, stiffness = 420f),
            ) { -it } + fadeIn(tween(150)),
            exit = slideOutHorizontally(tween(150)) { -it } + fadeOut(tween(120)),
            modifier = Modifier
                .align(Alignment.CenterStart)
                .fillMaxHeight()
                .padding(
                    start = safeInsets.start + 8.dp,
                    top = safeInsets.top + 8.dp,
                    bottom = safeInsets.bottom + 8.dp,
                ),
        ) {
            var closeDragPx by remember { mutableFloatStateOf(0f) }
            val activeItems = remember(items) { items.filter { it.enabled } }
            val chunkedRows = remember(activeItems) { activeItems.chunked(2) }

            RemoteLiquidGlassSurface(
                shape = DockShape,
                alphaScale = 0.94f,
                modifier = Modifier
                    .width(192.dp)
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
                        .padding(horizontal = 10.dp, vertical = 10.dp),
                ) {
                    // Top bar: title + circular Edit & Close pills
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.SpaceBetween,
                    ) {
                        Text(
                            text = "快捷操作",
                            color = Color.White,
                            fontSize = 13.sp,
                            fontWeight = FontWeight.SemiBold,
                            maxLines = 1,
                            modifier = Modifier.padding(start = 2.dp),
                        )
                        Row(horizontalArrangement = Arrangement.spacedBy(4.dp)) {
                            Box(
                                modifier = Modifier
                                    .defaultMinSize(minWidth = 44.dp, minHeight = 44.dp)
                                    .clip(CircleShape)
                                    .testTag("CustomizeQuickRailBtn")
                                    .semantics { contentDescription = "编辑快捷操作" }
                                    .clickable { showCustomizeOverlay = true },
                                contentAlignment = Alignment.Center,
                            ) {
                                Box(
                                    modifier = Modifier
                                        .clip(ContinuousCapsule)
                                        .background(Color(0xFF2563EB).copy(alpha = 0.34f))
                                        .border(0.75.dp, Color(0xFF93C5FD).copy(alpha = 0.55f), ContinuousCapsule)
                                        .padding(horizontal = 8.dp, vertical = 5.dp),
                                ) {
                                    Text(
                                        text = "编辑",
                                        color = Color.White,
                                        fontSize = 11.sp,
                                        fontWeight = FontWeight.SemiBold,
                                    )
                                }
                            }
                            Box(
                                modifier = Modifier
                                    .defaultMinSize(minWidth = 44.dp, minHeight = 44.dp)
                                    .clip(CircleShape)
                                    .clickable { onExpandedChange(false) },
                                contentAlignment = Alignment.Center,
                            ) {
                                Box(
                                    modifier = Modifier
                                        .size(28.dp)
                                        .clip(CircleShape)
                                        .background(Color.White.copy(alpha = 0.10f)),
                                    contentAlignment = Alignment.Center,
                                ) {
                                    Icon(
                                        imageVector = Icons.Rounded.Close,
                                        contentDescription = "关闭快捷栏",
                                        tint = Color(0xFFCBD5E1),
                                        modifier = Modifier.size(15.dp),
                                    )
                                }
                            }
                        }
                    }

                    Spacer(Modifier.height(6.dp))

                    // 2-Column Liquid Glass Action Tile Grid
                    Column(
                        modifier = Modifier
                            .weight(1f)
                            .fillMaxWidth()
                            .verticalScroll(rememberScrollState()),
                        verticalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        chunkedRows.forEach { rowItems ->
                            Row(
                                modifier = Modifier.fillMaxWidth(),
                                horizontalArrangement = Arrangement.spacedBy(8.dp),
                            ) {
                                rowItems.forEach { item ->
                                    QuickShortcutDockTile(
                                        item = item,
                                        modifier = Modifier.weight(1f),
                                        onClick = {
                                            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                            when (item.kind) {
                                                QuickActionKind.SYSTEM_LOCK -> {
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
                                        },
                                        onLongClick = {
                                            haptic.performHapticFeedback(HapticFeedbackType.LongPress)
                                            showCustomizeOverlay = true
                                        },
                                    )
                                }
                                if (rowItems.size == 1) {
                                    Spacer(Modifier.weight(1f))
                                }
                            }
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

    if (showCustomizeOverlay) {
        QuickShortcutCustomizeOverlay(
            items = items,
            safeInsets = safeInsets,
            onDismiss = { showCustomizeOverlay = false },
            onSave = { updated ->
                onUpdateItems(updated)
                showCustomizeOverlay = false
            },
        )
    }
}

@OptIn(ExperimentalFoundationApi::class)
@Composable
private fun QuickShortcutDockTile(
    item: QuickShortcutItem,
    modifier: Modifier = Modifier,
    onClick: () -> Unit,
    onLongClick: () -> Unit,
) {
    val isDanger = item.kind == QuickActionKind.SYSTEM_SHUTDOWN ||
        item.kind == QuickActionKind.SYSTEM_RESTART
    val accentTint = when (item.kind) {
        QuickActionKind.SYSTEM_SHUTDOWN -> Color(0xFFEF4444)
        QuickActionKind.SYSTEM_RESTART -> Color(0xFFF59E0B)
        QuickActionKind.SYSTEM_LOCK -> Color(0xFF38BDF8)
        QuickActionKind.SHORTCUT_KEY -> Color(0xFF3B82F6)
    }
    val interactionSource = remember { MutableInteractionSource() }
    val pressed by interactionSource.collectIsPressedAsState()
    val scale by animateFloatAsState(
        targetValue = if (pressed) 0.93f else 1f,
        animationSpec = spring(dampingRatio = 0.42f, stiffness = 420f),
        label = "quickTileBounce",
    )
    val hint = remember(item) { QuickShortcutDefaults.keycapHintFor(item) }

    RemoteGlassTileSurface(
        active = false,
        accentColor = accentTint,
        shape = DockTileShape,
        modifier = modifier
            .graphicsLayer {
                scaleX = scale
                scaleY = scale
            }
            .combinedClickable(
                interactionSource = interactionSource,
                indication = null,
                onClick = onClick,
                onLongClick = onLongClick,
            )
            .padding(horizontal = 6.dp, vertical = 8.dp),
    ) {
        Column(
            modifier = Modifier.fillMaxWidth(),
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.spacedBy(3.dp),
        ) {
            Box(
                modifier = Modifier
                    .size(28.dp)
                    .clip(CircleShape)
                    .background(accentTint.copy(alpha = 0.22f))
                    .border(0.7.dp, accentTint.copy(alpha = 0.45f), CircleShape),
                contentAlignment = Alignment.Center,
            ) {
                Icon(
                    imageVector = QuickShortcutDefaults.iconFor(item),
                    contentDescription = null,
                    tint = if (isDanger) accentTint else Color.White,
                    modifier = Modifier.size(16.dp),
                )
            }
            Text(
                text = item.label,
                color = if (isDanger) accentTint else Color(0xFFF1F5F9),
                fontSize = 11.5.sp,
                fontWeight = FontWeight.Medium,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
            Text(
                text = hint,
                color = Color(0xFF94A3B8),
                fontSize = 9.sp,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun QuickShortcutCustomizeOverlay(
    items: List<QuickShortcutItem>,
    safeInsets: SafeEdgeInsets,
    onDismiss: () -> Unit,
    onSave: (List<QuickShortcutItem>) -> Unit,
) {
    BackHandler(enabled = true) {
        onDismiss()
    }
    val haptic = LocalHapticFeedback.current
    var activeItems by remember(items) { mutableStateOf(items.filter { it.enabled }) }
    var libraryItems by remember(items) { mutableStateOf(items.filterNot { it.enabled }) }
    var customLabel by remember { mutableStateOf("") }
    var useCtrl by remember { mutableStateOf(true) }
    var useShift by remember { mutableStateOf(false) }
    var useAlt by remember { mutableStateOf(false) }
    var useWin by remember { mutableStateOf(false) }
    var selectedKeyIdx by remember { mutableStateOf(0) }

    Box(
        modifier = Modifier
            .fillMaxSize()
            .zIndex(20f)
            .imePadding(),
        contentAlignment = Alignment.Center,
    ) {
        // Scrim sibling (does NOT wrap card in clickable mergeDescendants, keeping TalkBack & child semantics intact)
        Box(
            modifier = Modifier
                .fillMaxSize()
                .background(Color.Black.copy(alpha = 0.56f))
                .clickable(
                    interactionSource = remember { MutableInteractionSource() },
                    indication = null,
                    onClick = onDismiss,
                ),
        )
        Box(
            modifier = Modifier
                .fillMaxSize()
                .padding(
                    start = safeInsets.start + 12.dp,
                    end = safeInsets.end + 12.dp,
                    top = safeInsets.top + 8.dp,
                    bottom = safeInsets.bottom + 8.dp,
                ),
            contentAlignment = Alignment.Center,
        ) {
            RemoteLiquidGlassSurface(
                shape = DockShape,
                alphaScale = 0.98f,
                modifier = Modifier
                    .widthIn(max = 680.dp)
                    .fillMaxWidth(0.94f)
                    .fillMaxHeight(0.90f)
                    .testTag("QuickShortcutCustomizeOverlay")
                    .pointerInput(Unit) {
                        detectTapGestures { /* absorb tap inside card so backdrop scrim doesn't dismiss */ }
                    },
            ) {
            Column(
                modifier = Modifier
                    .fillMaxSize()
                    .padding(horizontal = 14.dp, vertical = 12.dp),
                verticalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                // Top Bar
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                        modifier = Modifier.weight(1f),
                    ) {
                        Text(
                            text = "自定义快捷栏",
                            color = Color.White,
                            fontSize = 16.sp,
                            fontWeight = FontWeight.Bold,
                            maxLines = 1,
                        )
                        Box(
                            modifier = Modifier
                                .clip(ContinuousCapsule)
                                .background(Color(0xFF3B82F6).copy(alpha = 0.20f))
                                .border(0.7.dp, Color(0xFF93C5FD).copy(alpha = 0.40f), ContinuousCapsule)
                                .padding(horizontal = 8.dp, vertical = 3.dp),
                        ) {
                            Text(
                                text = "按住拖拽排序",
                                color = Color(0xFF93C5FD),
                                fontSize = 10.5.sp,
                                fontWeight = FontWeight.Medium,
                            )
                        }
                    }

                    Row(horizontalArrangement = Arrangement.spacedBy(4.dp)) {
                        TextButton(
                            onClick = {
                                activeItems = QuickShortcutDefaults.builtInItems.filter { it.enabled }
                                libraryItems = QuickShortcutDefaults.builtInItems.filterNot { it.enabled }
                            },
                        ) {
                            Text("恢复默认", fontSize = 12.sp, color = Color(0xFF93C5FD))
                        }
                        TextButton(onClick = onDismiss) {
                            Text("取消", fontSize = 12.sp, color = Color(0xFF94A3B8))
                        }
                        Box(
                            modifier = Modifier
                                .defaultMinSize(minWidth = 54.dp, minHeight = 36.dp)
                                .clip(ContinuousCapsule)
                                .background(Color(0xFF2563EB))
                                .border(0.8.dp, Color.White.copy(alpha = 0.42f), ContinuousCapsule)
                                .testTag("QuickCustomizeSaveBtn")
                                .clickable { onSave(activeItems + libraryItems) }
                                .padding(horizontal = 14.dp, vertical = 7.dp),
                            contentAlignment = Alignment.Center,
                        ) {
                            Text("保存", color = Color.White, fontSize = 12.5.sp, fontWeight = FontWeight.Bold)
                        }
                    }
                }

                HorizontalDivider(color = Color.White.copy(alpha = 0.12f))

                BoxWithConstraints(
                    modifier = Modifier
                        .weight(1f)
                        .fillMaxWidth(),
                ) {
                    val twoPane = maxWidth >= 500.dp

                    val enabledPane: @Composable (Modifier, Boolean) -> Unit = { paneMod, independentScroll ->
                        EnabledShortcutsDragListPane(
                            activeItems = activeItems,
                            activeItemsProvider = { activeItems },
                            independentScroll = independentScroll,
                            onReorder = { fromIdx, toIdx ->
                                val next = reorderQuickShortcutItems(activeItems, fromIdx, toIdx)
                                if (next != activeItems) {
                                    activeItems = next
                                    haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                }
                            },
                            onRemove = { item ->
                                activeItems = activeItems.filterNot { it.id == item.id }
                                if (!item.isCustom) {
                                    libraryItems = libraryItems + item.copy(enabled = false)
                                }
                            },
                            modifier = paneMod,
                        )
                    }

                    val libraryPane: @Composable (Modifier, Boolean) -> Unit = { paneMod, independentScroll ->
                        ShortcutLibraryAndCreatorPane(
                            libraryItems = libraryItems,
                            independentScroll = independentScroll,
                            customLabel = customLabel,
                            onCustomLabelChange = { customLabel = it },
                            useCtrl = useCtrl,
                            onToggleCtrl = { useCtrl = !useCtrl },
                            useShift = useShift,
                            onToggleShift = { useShift = !useShift },
                            useAlt = useAlt,
                            onToggleAlt = { useAlt = !useAlt },
                            useWin = useWin,
                            onToggleWin = { useWin = !useWin },
                            selectedKeyIdx = selectedKeyIdx,
                            onSelectKeyIdx = { selectedKeyIdx = it },
                            onAddFromLibrary = { item ->
                                libraryItems = libraryItems.filterNot { it.id == item.id }
                                activeItems = activeItems + item.copy(enabled = true)
                                haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                            },
                            onAddCustom = { newItem ->
                                activeItems = listOf(newItem) + activeItems
                                customLabel = ""
                                haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                            },
                            modifier = paneMod,
                        )
                    }

                    if (twoPane) {
                        Row(
                            modifier = Modifier.fillMaxSize(),
                            horizontalArrangement = Arrangement.spacedBy(12.dp),
                        ) {
                            enabledPane(Modifier.weight(1.1f).fillMaxHeight(), true)
                            VerticalDivider(color = Color.White.copy(alpha = 0.10f))
                            libraryPane(Modifier.weight(0.95f).fillMaxHeight(), true)
                        }
                    } else {
                        Column(
                            modifier = Modifier
                                .fillMaxSize()
                                .verticalScroll(rememberScrollState()),
                            verticalArrangement = Arrangement.spacedBy(12.dp),
                        ) {
                            enabledPane(Modifier.fillMaxWidth(), false)
                            HorizontalDivider(color = Color.White.copy(alpha = 0.12f))
                            libraryPane(Modifier.fillMaxWidth(), false)
                        }
                    }
                }
            }
        }
        }
    }
}

@Composable
private fun EnabledShortcutsDragListPane(
    activeItems: List<QuickShortcutItem>,
    activeItemsProvider: () -> List<QuickShortcutItem>,
    independentScroll: Boolean,
    onReorder: (fromIndex: Int, toIndex: Int) -> Unit,
    onRemove: (QuickShortcutItem) -> Unit,
    modifier: Modifier = Modifier,
) {
    val haptic = LocalHapticFeedback.current
    val currentActiveItemsProvider by rememberUpdatedState(activeItemsProvider)
    val currentOnReorder by rememberUpdatedState(onReorder)
    var draggedId by remember { mutableStateOf<String?>(null) }
    var dragStartSlotTopY by remember { mutableFloatStateOf(0f) }
    var dragStartRootY by remember { mutableFloatStateOf(0f) }
    var dragDeltaFromStartPx by remember { mutableFloatStateOf(0f) }
    val itemBounds = remember { mutableStateMapOf<String, Pair<Float, Float>>() }
    val paneScroll = rememberScrollState()

    fun resetDragState() {
        draggedId = null
        dragStartSlotTopY = 0f
        dragStartRootY = 0f
        dragDeltaFromStartPx = 0f
    }

    LaunchedEffect(activeItems) {
        if (draggedId != null && activeItems.none { it.id == draggedId }) {
            resetDragState()
        }
    }

    Column(
        modifier = modifier,
        verticalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        Text(
            text = "已启用 · 拖拽调整顺序 (1 · 2 · 3)",
            color = Color(0xFF93C5FD),
            fontSize = 12.sp,
            fontWeight = FontWeight.SemiBold,
        )

        if (activeItems.isEmpty()) {
            Box(
                modifier = Modifier
                    .fillMaxWidth()
                    .clip(EditorPanelShape)
                    .background(Color.White.copy(alpha = 0.04f))
                    .padding(16.dp),
                contentAlignment = Alignment.Center,
            ) {
                Text(
                    text = "右侧可从快捷库一键添加常用操作",
                    color = Color(0xFF94A3B8),
                    fontSize = 12.sp,
                )
            }
        } else {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .then(
                        if (independentScroll) {
                            Modifier
                                .weight(1f)
                                .verticalScroll(paneScroll)
                        } else {
                            Modifier
                        }
                    ),
                verticalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                activeItems.forEachIndexed { idx, item ->
                    key(item.id) {
                        val isDragged = draggedId == item.id
                        var bodyVisualCoords by remember { mutableStateOf<LayoutCoordinates?>(null) }
                        var handleVisualCoords by remember { mutableStateOf<LayoutCoordinates?>(null) }
                        val rowScale by animateFloatAsState(
                            targetValue = if (isDragged) 1.03f else 1f,
                            animationSpec = spring(dampingRatio = 0.62f, stiffness = 480f),
                            label = "dragRowScale",
                        )

                        DisposableEffect(item.id) {
                            onDispose {
                                itemBounds.remove(item.id)
                                if (draggedId == item.id) {
                                    resetDragState()
                                }
                            }
                        }

                        fun startDrag(coords: LayoutCoordinates?, startLocalOffset: androidx.compose.ui.geometry.Offset, hapticType: HapticFeedbackType) {
                            if (coords == null || !coords.isAttached) return
                            val myBounds = itemBounds[item.id] ?: return
                            draggedId = item.id
                            dragStartSlotTopY = myBounds.first
                            dragStartRootY = coords.localToRoot(startLocalOffset).y
                            dragDeltaFromStartPx = 0f
                            haptic.performHapticFeedback(hapticType)
                        }

                        fun updateDrag(coords: LayoutCoordinates?, localPos: androidx.compose.ui.geometry.Offset) {
                            if (coords == null || !coords.isAttached) return
                            val curRootY = coords.localToRoot(localPos).y
                            dragDeltaFromStartPx = curRootY - dragStartRootY
                            val list = currentActiveItemsProvider()
                            val curIdx = list.indexOfFirst { it.id == item.id }
                            if (curIdx < 0) return
                            val myBounds = itemBounds[item.id] ?: return
                            val visualCenterY = dragStartSlotTopY + myBounds.second * 0.5f + dragDeltaFromStartPx

                            if (curIdx > 0) {
                                val prevBounds = itemBounds[list[curIdx - 1].id]
                                if (prevBounds != null) {
                                    val prevCenter = prevBounds.first + prevBounds.second * 0.5f
                                    if (visualCenterY < prevCenter) {
                                        currentOnReorder(curIdx, curIdx - 1)
                                        return
                                    }
                                }
                            }
                            if (curIdx < list.lastIndex) {
                                val nextBounds = itemBounds[list[curIdx + 1].id]
                                if (nextBounds != null) {
                                    val nextCenter = nextBounds.first + nextBounds.second * 0.5f
                                    if (visualCenterY > nextCenter) {
                                        currentOnReorder(curIdx, curIdx + 1)
                                    }
                                }
                            }
                        }

                        fun endDrag() {
                            resetDragState()
                        }

                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .zIndex(if (isDragged) 10f else 0f)
                                .onGloballyPositioned { coords ->
                                    if (coords.isAttached) {
                                        itemBounds[item.id] = coords.positionInParent().y to coords.size.height.toFloat()
                                    }
                                }
                                .graphicsLayer {
                                    val currentSlotTop = itemBounds[item.id]?.first ?: dragStartSlotTopY
                                    translationY = if (isDragged) {
                                        dragStartSlotTopY + dragDeltaFromStartPx - currentSlotTop
                                    } else {
                                        0f
                                    }
                                    scaleX = rowScale
                                    scaleY = rowScale
                                }
                                .then(
                                    if (isDragged) {
                                        Modifier.shadow(12.dp, EditorRowShape)
                                    } else {
                                        Modifier
                                    }
                                )
                                .clip(EditorRowShape)
                                .background(
                                    if (isDragged) Color(0xFF2563EB).copy(alpha = 0.28f)
                                    else Color.White.copy(alpha = 0.06f),
                                )
                                .border(
                                    width = if (isDragged) 1.dp else 0.7.dp,
                                    color = if (isDragged) Color(0xFF93C5FD) else Color.White.copy(alpha = 0.12f),
                                    shape = EditorRowShape,
                                )
                                .padding(horizontal = 8.dp, vertical = 4.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(6.dp),
                        ) {
                            // 1 · 2 · 3 Order Badge
                            Box(
                                modifier = Modifier
                                    .size(22.dp)
                                    .clip(CircleShape)
                                    .background(Color(0xFF2563EB).copy(alpha = 0.34f))
                                    .border(0.7.dp, Color(0xFF93C5FD).copy(alpha = 0.55f), CircleShape)
                                    .testTag("QuickOrderBadge_${item.id}"),
                                contentAlignment = Alignment.Center,
                            ) {
                                Text(
                                    text = "${idx + 1}",
                                    color = Color.White,
                                    fontSize = 10.5.sp,
                                    fontWeight = FontWeight.Bold,
                                )
                            }

                            // 6-dot Drag Handle (44dp touch target, sibling to body drag detector)
                            Box(
                                modifier = Modifier
                                    .defaultMinSize(minWidth = 44.dp, minHeight = 44.dp)
                                    .clip(CircleShape)
                                    .onGloballyPositioned { handleVisualCoords = it }
                                    .testTag("QuickDragHandle_${item.id}")
                                    .semantics { contentDescription = "拖拽调整 ${item.label} 顺序" }
                                    .pointerInput(item.id) {
                                        detectVerticalDragGestures(
                                            onDragStart = { offset ->
                                                startDrag(handleVisualCoords, offset, HapticFeedbackType.TextHandleMove)
                                            },
                                            onVerticalDrag = { change, _ ->
                                                change.consume()
                                                updateDrag(handleVisualCoords, change.position)
                                            },
                                            onDragEnd = ::endDrag,
                                            onDragCancel = ::endDrag,
                                        )
                                    },
                                contentAlignment = Alignment.Center,
                            ) {
                                Icon(
                                    imageVector = Icons.Rounded.DragIndicator,
                                    contentDescription = null,
                                    tint = Color(0xFFCBD5E1),
                                    modifier = Modifier.size(18.dp),
                                )
                            }

                            Row(
                                modifier = Modifier
                                    .weight(1f)
                                    .onGloballyPositioned { bodyVisualCoords = it }
                                    .pointerInput(item.id) {
                                        detectDragGesturesAfterLongPress(
                                            onDragStart = { offset ->
                                                startDrag(bodyVisualCoords, offset, HapticFeedbackType.LongPress)
                                            },
                                            onDrag = { change, _ ->
                                                change.consume()
                                                updateDrag(bodyVisualCoords, change.position)
                                            },
                                            onDragEnd = ::endDrag,
                                            onDragCancel = ::endDrag,
                                        )
                                    },
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(6.dp),
                            ) {
                                Icon(
                                    imageVector = QuickShortcutDefaults.iconFor(item),
                                    contentDescription = null,
                                    tint = Color(0xFF93C5FD),
                                    modifier = Modifier.size(16.dp),
                                )

                                Column(modifier = Modifier.weight(1f)) {
                                    Text(
                                        text = item.label,
                                        color = Color.White,
                                        fontSize = 12.5.sp,
                                        fontWeight = FontWeight.Medium,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                    Text(
                                        text = QuickShortcutDefaults.keycapHintFor(item),
                                        color = Color(0xFF94A3B8),
                                        fontSize = 10.sp,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                }
                            }

                            // Remove from active rail (44dp touch target)
                            Box(
                                modifier = Modifier
                                    .defaultMinSize(minWidth = 44.dp, minHeight = 44.dp)
                                    .clip(CircleShape)
                                    .testTag("QuickRemove_${item.id}")
                                    .semantics {
                                        role = Role.Button
                                        contentDescription = "移除 ${item.label}"
                                    }
                                    .clickable { onRemove(item) },
                                contentAlignment = Alignment.Center,
                            ) {
                                Icon(
                                    imageVector = Icons.Rounded.Close,
                                    contentDescription = "移除 ${item.label}",
                                    tint = Color(0xFFF87171),
                                    modifier = Modifier.size(17.dp),
                                )
                            }
                        }
                    }
                }
            }
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun ShortcutLibraryAndCreatorPane(
    libraryItems: List<QuickShortcutItem>,
    independentScroll: Boolean,
    customLabel: String,
    onCustomLabelChange: (String) -> Unit,
    useCtrl: Boolean,
    onToggleCtrl: () -> Unit,
    useShift: Boolean,
    onToggleShift: () -> Unit,
    useAlt: Boolean,
    onToggleAlt: () -> Unit,
    useWin: Boolean,
    onToggleWin: () -> Unit,
    selectedKeyIdx: Int,
    onSelectKeyIdx: (Int) -> Unit,
    onAddFromLibrary: (QuickShortcutItem) -> Unit,
    onAddCustom: (QuickShortcutItem) -> Unit,
    modifier: Modifier = Modifier,
) {
    Column(
        modifier = modifier.then(
            if (independentScroll) Modifier.verticalScroll(rememberScrollState()) else Modifier
        ),
        verticalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        Text(
            text = "快捷库",
            color = Color(0xFF93C5FD),
            fontSize = 12.sp,
            fontWeight = FontWeight.SemiBold,
        )

        if (libraryItems.isEmpty()) {
            Text(
                text = "内置快捷操作已全部添加到左侧",
                color = Color(0xFF94A3B8),
                fontSize = 11.5.sp,
            )
        } else {
            FlowRow(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(6.dp),
                verticalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                libraryItems.forEach { item ->
                    Row(
                        modifier = Modifier
                            .defaultMinSize(minHeight = 36.dp)
                            .clip(ContinuousCapsule)
                            .background(Color.White.copy(alpha = 0.08f))
                            .border(0.7.dp, Color.White.copy(alpha = 0.18f), ContinuousCapsule)
                            .testTag("QuickLibraryAdd_${item.id}")
                            .clickable { onAddFromLibrary(item) }
                            .padding(horizontal = 10.dp, vertical = 6.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(4.dp),
                    ) {
                        Icon(
                            imageVector = Icons.Rounded.Add,
                            contentDescription = null,
                            tint = Color(0xFF60A5FA),
                            modifier = Modifier.size(14.dp),
                        )
                        Text(
                            text = item.label,
                            color = Color.White,
                            fontSize = 11.5.sp,
                            fontWeight = FontWeight.Medium,
                        )
                    }
                }
            }
        }

        Column(
            modifier = Modifier
                .fillMaxWidth()
                .clip(EditorPanelShape)
                .background(Color.White.copy(alpha = 0.06f))
                .border(0.75.dp, Color.White.copy(alpha = 0.14f), EditorPanelShape)
                .padding(10.dp),
            verticalArrangement = Arrangement.spacedBy(6.dp),
        ) {
            Text("新增自定义组合键", fontSize = 12.sp, fontWeight = FontWeight.SemiBold, color = Color(0xFF93C5FD))
            OutlinedTextField(
                value = customLabel,
                onValueChange = { if (it.length <= 10) onCustomLabelChange(it) },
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
                ModToggleChip("Ctrl", useCtrl, onToggleCtrl)
                ModToggleChip("Shift", useShift, onToggleShift)
                ModToggleChip("Alt", useAlt, onToggleAlt)
                ModToggleChip("Win", useWin, onToggleWin)
            }
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .horizontalScroll(rememberScrollState()),
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                QuickShortcutDefaults.customKeyChoices.forEachIndexed { idx, (keyName, _, _) ->
                    ModToggleChip(keyName, selectedKeyIdx == idx) { onSelectKeyIdx(idx) }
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
                        .defaultMinSize(minHeight = 36.dp)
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
                            onAddCustom(
                                QuickShortcutItem(
                                    id = "custom_${System.currentTimeMillis()}",
                                    label = label,
                                    kind = QuickActionKind.SHORTCUT_KEY,
                                    scancode = sc,
                                    vk = vk,
                                    modifiers = mods,
                                    enabled = true,
                                    isCustom = true,
                                )
                            )
                        }
                        .padding(horizontal = 12.dp, vertical = 7.dp),
                ) {
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Icon(Icons.Rounded.Add, contentDescription = null, tint = Color.White, modifier = Modifier.size(14.dp))
                        Spacer(Modifier.width(4.dp))
                        Text("添加到快捷栏", color = Color.White, fontSize = 11.5.sp, fontWeight = FontWeight.SemiBold)
                    }
                }
            }
        }
    }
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
            color = if (selected) Color.White else Color(0xFFCBD5E1),
            fontSize = 11.sp,
            fontWeight = FontWeight.Medium,
        )
    }
}
