package com.remotedesktop.client.ui

import android.view.MotionEvent
import androidx.compose.animation.AnimatedContent
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInHorizontally
import androidx.compose.animation.slideOutHorizontally
import androidx.compose.animation.togetherWith
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.displayCutoutPadding
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.Undo
import androidx.compose.material.icons.filled.CheckCircle
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.Computer
import androidx.compose.material.icons.filled.ContentCopy
import androidx.compose.material.icons.filled.ContentCut
import androidx.compose.material.icons.filled.ContentPaste
import androidx.compose.material.icons.filled.Crop
import androidx.compose.material.icons.filled.DesktopWindows
import androidx.compose.material.icons.filled.GridView
import androidx.compose.material.icons.filled.Keyboard
import androidx.compose.material.icons.filled.Lock
import androidx.compose.material.icons.filled.Memory
import androidx.compose.material.icons.filled.PowerSettingsNew
import androidx.compose.material.icons.filled.Save
import androidx.compose.material.icons.filled.SelectAll
import androidx.compose.material.icons.filled.SwapHoriz
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.ExperimentalComposeUiApi
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.CornerRadius
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.pointer.PointerEventPass
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.input.pointer.pointerInteropFilter
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import uniffi.core_client_ffi.FfiOnlineHost
import kotlin.math.abs
import kotlin.math.hypot

/**
 * Decoupled Android UI model for remote host monitors, aligned 1:1 with the upcoming UniFFI
 * `FfiMonitorInfo` contract (`index`, `name`, `left`, `top`, `width`, `height`, `isPrimary`).
 */
data class RemoteDisplayInfo(
    val index: Int,
    val name: String,
    val left: Int = 0,
    val top: Int = 0,
    val width: Int,
    val height: Int,
    val isPrimary: Boolean = false,
)

/** Three vertical trigger zones on the 无界趣连 (`Wujie`) left black-bar strip. */
enum class LeftEdgeZone {
    /** `0.00f ..< 0.28f` — 快捷操作抽屉. */
    TOP_SHORTCUTS,

    /** `0.28f ..< 0.72f` — 设备与显示器抽屉. */
    MIDDLE_DISPLAYS,

    /** `0.72f .. 1.00f` — 电源与系统抽屉. */
    BOTTOM_SYSTEM,
}

/** Disambiguated gesture outcome for touches originating inside the left black-bar strip. */
internal enum class LeftEdgeGesture {
    UNDECIDED,
    SWIPE_RIGHT_DRAWER,
    SWIPE_LEFT_DISMISS,
    SWIPE_VERTICAL_MONITOR,
}

internal data class MonitorSwitchOutcome(
    val nextIndex: Int,
    val changed: Boolean,
    val toastMessage: String,
)

/** Pure, JVM-testable math & gesture classification for the 无界趣连 left black bar. */
internal object WujieLeftEdgeHelper {
    const val TOP_ZONE_END = 0.28f
    const val MIDDLE_ZONE_END = 0.72f
    const val MIN_STRIP_WIDTH_DP = 28f
    const val MAX_STRIP_WIDTH_DP = 64f
    const val HORIZONTAL_AXIS_RATIO = 1.2f
    const val VERTICAL_AXIS_RATIO = 1.3f

    fun classifyZone(yFraction: Float): LeftEdgeZone {
        if (!yFraction.isFinite()) return LeftEdgeZone.MIDDLE_DISPLAYS
        val clamped = yFraction.coerceIn(0f, 1f)
        return when {
            clamped < TOP_ZONE_END -> LeftEdgeZone.TOP_SHORTCUTS
            clamped < MIDDLE_ZONE_END -> LeftEdgeZone.MIDDLE_DISPLAYS
            else -> LeftEdgeZone.BOTTOM_SYSTEM
        }
    }

    fun zoneBoundsFraction(zone: LeftEdgeZone): Pair<Float, Float> = when (zone) {
        LeftEdgeZone.TOP_SHORTCUTS -> 0f to TOP_ZONE_END
        LeftEdgeZone.MIDDLE_DISPLAYS -> TOP_ZONE_END to MIDDLE_ZONE_END
        LeftEdgeZone.BOTTOM_SYSTEM -> MIDDLE_ZONE_END to 1f
    }

    fun classifyGesture(dx: Float, dy: Float, slopPx: Float): LeftEdgeGesture {
        if (!dx.isFinite() || !dy.isFinite()) return LeftEdgeGesture.UNDECIDED
        val safeSlop = if (slopPx.isFinite()) slopPx.coerceAtLeast(1f) else 1f
        if (hypot(dx, dy) < safeSlop) return LeftEdgeGesture.UNDECIDED
        val absDx = abs(dx)
        val absDy = abs(dy)
        return when {
            dx > safeSlop && dx > absDy * HORIZONTAL_AXIS_RATIO -> LeftEdgeGesture.SWIPE_RIGHT_DRAWER
            dx < -safeSlop && absDx > absDy * HORIZONTAL_AXIS_RATIO -> LeftEdgeGesture.SWIPE_LEFT_DISMISS
            absDy > safeSlop && absDy > absDx * VERTICAL_AXIS_RATIO -> LeftEdgeGesture.SWIPE_VERTICAL_MONITOR
            else -> LeftEdgeGesture.UNDECIDED
        }
    }

    /** Returns `+1` for swipe UP (next monitor), `-1` for swipe DOWN (prev monitor), or `0`. */
    fun resolveMonitorSwitchDelta(dy: Float, thresholdPx: Float): Int {
        if (!dy.isFinite() || !thresholdPx.isFinite() || thresholdPx <= 0f) return 0
        return when {
            dy <= -thresholdPx -> 1
            dy >= thresholdPx -> -1
            else -> 0
        }
    }

    fun computeLeftStripWidthDp(fitRectLeftDp: Float): Float {
        if (!fitRectLeftDp.isFinite()) return MIN_STRIP_WIDTH_DP
        return fitRectLeftDp.coerceIn(MIN_STRIP_WIDTH_DP, MAX_STRIP_WIDTH_DP)
    }

    fun resolveDrawerTransition(
        currentDrawer: LeftEdgeZone?,
        touchedZone: LeftEdgeZone,
        gesture: LeftEdgeGesture,
    ): LeftEdgeZone? = when (gesture) {
        LeftEdgeGesture.SWIPE_RIGHT_DRAWER -> touchedZone
        LeftEdgeGesture.SWIPE_LEFT_DISMISS -> null
        else -> currentDrawer
    }

    fun effectiveDisplays(
        reported: List<RemoteDisplayInfo>,
        videoWidth: Int,
        videoHeight: Int,
    ): List<RemoteDisplayInfo> {
        if (reported.isNotEmpty()) return reported
        return listOf(
            RemoteDisplayInfo(
                index = 0,
                name = "显示器 1",
                width = videoWidth.coerceAtLeast(1),
                height = videoHeight.coerceAtLeast(1),
                isPrimary = true,
            )
        )
    }

    fun computeNextMonitor(
        displays: List<RemoteDisplayInfo>,
        activeIndex: Int,
        delta: Int,
    ): MonitorSwitchOutcome {
        if (displays.size <= 1) {
            return MonitorSwitchOutcome(
                nextIndex = displays.firstOrNull()?.index ?: activeIndex.coerceAtLeast(0),
                changed = false,
                toastMessage = "当前主机仅 1 台显示器",
            )
        }
        if (delta == 0) {
            return MonitorSwitchOutcome(
                nextIndex = activeIndex,
                changed = false,
                toastMessage = "",
            )
        }
        val currentPos = displays.indexOfFirst { it.index == activeIndex }.takeIf { it >= 0 } ?: 0
        val nextPos = ((currentPos + delta) % displays.size + displays.size) % displays.size
        val target = displays[nextPos]
        return MonitorSwitchOutcome(
            nextIndex = target.index,
            changed = target.index != activeIndex,
            toastMessage = "已切换至显示器 ${target.index + 1}",
        )
    }
}

private data class DrawerActionItem(
    val shortcut: ShortcutKey,
    val title: String,
    val hint: String,
    val icon: ImageVector,
    val isCaution: Boolean = false,
)

private val wujieTopQuickActions: List<DrawerActionItem> = listOf(
    DrawerActionItem(
        shortcut = ShortcutKey("win_l", "锁定系统", 0x0026u, 0x4Cu, ShortcutCatalog.MOD_WIN),
        title = "锁定系统",
        hint = "Win+L",
        icon = Icons.Default.Lock,
    ),
    DrawerActionItem(
        shortcut = ShortcutKey("ctrl_x", "剪切", 0x002Du, 0x58u, ShortcutCatalog.MOD_CTRL),
        title = "剪切",
        hint = "Ctrl+X",
        icon = Icons.Default.ContentCut,
    ),
    DrawerActionItem(
        shortcut = ShortcutKey("ctrl_c", "复制", 0x002Eu, 0x43u, ShortcutCatalog.MOD_CTRL),
        title = "复制",
        hint = "Ctrl+C",
        icon = Icons.Default.ContentCopy,
    ),
    DrawerActionItem(
        shortcut = ShortcutKey("ctrl_v", "粘贴", 0x002Fu, 0x56u, ShortcutCatalog.MOD_CTRL),
        title = "粘贴",
        hint = "Ctrl+V",
        icon = Icons.Default.ContentPaste,
    ),
    DrawerActionItem(
        shortcut = ShortcutKey("ctrl_a", "全选", 0x001Eu, 0x41u, ShortcutCatalog.MOD_CTRL),
        title = "全选",
        hint = "Ctrl+A",
        icon = Icons.Default.SelectAll,
    ),
    DrawerActionItem(
        shortcut = ShortcutKey("ctrl_z", "撤销", 0x002Cu, 0x5Au, ShortcutCatalog.MOD_CTRL),
        title = "撤销",
        hint = "Ctrl+Z",
        icon = Icons.AutoMirrored.Filled.Undo,
    ),
    DrawerActionItem(
        shortcut = ShortcutKey(
            "task_mgr",
            "任务管理器",
            0x0001u,
            0x1Bu,
            (ShortcutCatalog.MOD_CTRL.toInt() or ShortcutCatalog.MOD_SHIFT.toInt()).toUByte(),
        ),
        title = "任务管理器",
        hint = "Ctrl+Shift+Esc",
        icon = Icons.Default.Memory,
    ),
    DrawerActionItem(
        shortcut = ShortcutKey(
            "snip",
            "窗口截屏",
            0x001Fu,
            0x53u,
            (ShortcutCatalog.MOD_WIN.toInt() or ShortcutCatalog.MOD_SHIFT.toInt()).toUByte(),
        ),
        title = "窗口截屏",
        hint = "Win+Shift+S",
        icon = Icons.Default.Crop,
    ),
    DrawerActionItem(
        shortcut = ShortcutKey("ctrl_s", "保存", 0x001Fu, 0x53u, ShortcutCatalog.MOD_CTRL),
        title = "保存",
        hint = "Ctrl+S",
        icon = Icons.Default.Save,
    ),
)

private val wujieBottomSystemActions: List<DrawerActionItem> = listOf(
    DrawerActionItem(
        shortcut = ShortcutKey("win_l_sys", "锁定电脑", 0x0026u, 0x4Cu, ShortcutCatalog.MOD_WIN),
        title = "锁定电脑",
        hint = "Win+L",
        icon = Icons.Default.Lock,
    ),
    DrawerActionItem(
        shortcut = ShortcutKey("win_x_power", "电源菜单", 0x002Du, 0x58u, ShortcutCatalog.MOD_WIN),
        title = "电源菜单",
        hint = "Win+X",
        icon = Icons.Default.PowerSettingsNew,
    ),
    DrawerActionItem(
        shortcut = ShortcutKey(
            "win_osk",
            "Windows 屏幕键盘",
            0x0018u,
            0x4Fu,
            (ShortcutCatalog.MOD_WIN.toInt() or ShortcutCatalog.MOD_CTRL.toInt()).toUByte(),
        ),
        title = "Windows 键盘",
        hint = "Win+Ctrl+O",
        icon = Icons.Default.Keyboard,
    ),
    DrawerActionItem(
        shortcut = ShortcutKey("win_tab_sys", "任务视图", 0x000Fu, 0x09u, ShortcutCatalog.MOD_WIN),
        title = "任务视图",
        hint = "Win+Tab",
        icon = Icons.Default.GridView,
    ),
    DrawerActionItem(
        shortcut = ShortcutKey("alt_tab_sys", "切换窗口", 0x000Fu, 0x09u, ShortcutCatalog.MOD_ALT),
        title = "切换窗口",
        hint = "Alt+Tab",
        icon = Icons.Default.SwapHoriz,
    ),
    DrawerActionItem(
        shortcut = ShortcutKey(
            "task_mgr_sys",
            "安全选项",
            0x0001u,
            0x1Bu,
            (ShortcutCatalog.MOD_CTRL.toInt() or ShortcutCatalog.MOD_SHIFT.toInt()).toUByte(),
        ),
        title = "任务管理器",
        hint = "Ctrl+Shift+Esc",
        icon = Icons.Default.Memory,
    ),
    DrawerActionItem(
        shortcut = ShortcutKey("alt_f4_sys", "关闭当前窗口", 0x003Eu, 0x73u, ShortcutCatalog.MOD_ALT),
        title = "关闭当前窗口",
        hint = "Alt+F4",
        icon = Icons.Default.Close,
        isCaution = true,
    ),
)

/**
 * Pure 无界趣连 (`Wujie`) Left Black-Bar 3-Zone Edge Drawer Strip + Vertical Monitor Swipe:
 *
 * - Draws 2 ultra-subtle horizontal hairlines (`alpha = 0.18f`) splitting the left edge into 3 zones:
 *   - Top (`0.00..0.28`): 快捷操作抽屉
 *   - Middle (`0.28..0.72`): 设备与显示器抽屉
 *   - Bottom (`0.72..1.00`): 电源与系统抽屉
 * - Swiping right (`dx > slop && dx > |dy| * 1.2`) opens or instantaneously switches drawers.
 * - Swiping up/down (`|dy| > slop && |dy| > |dx| * 1.3`) displays a glowing cyan (`#22D3EE`) edge
 *   bar tracking drag progress and switches monitor on release past threshold.
 * - Suppressed while dynamic virtual mouse `右键/左键` left-bar triggers are active.
 * - Shows subtle top-left `拖动` state label strictly during active left-button pointer drag.
 */
@OptIn(ExperimentalComposeUiApi::class)
@Composable
fun WujieLeftEdgePanelsOverlay(
    stripWidthDp: Dp,
    suppressedByMouseTriggers: Boolean,
    showLeftTelemetry: Boolean,
    isPointerDragging: Boolean,
    activeDrawer: LeftEdgeZone?,
    onActiveDrawerChange: (LeftEdgeZone?) -> Unit,
    currentHostName: String,
    activeRoomId: String?,
    displays: List<RemoteDisplayInfo>,
    activeMonitorIndex: Int,
    onlineHosts: List<FfiOnlineHost>,
    keySender: KeyEventSender,
    onSelectMonitor: (Int) -> Unit,
    onSwitchMonitorByDelta: (Int) -> Unit,
    onSwitchHost: (FfiOnlineHost) -> Unit,
    onShowBanner: (String) -> Unit,
    modifier: Modifier = Modifier,
) {
    val density = LocalDensity.current
    val haptic = LocalHapticFeedback.current
    val pressTracker = remember(keySender) { ShortcutPressTracker(keySender) }

    val swipeSlopPx = with(density) { 14.dp.toPx() }
    val monitorSwitchThresholdPx = with(density) { 58.dp.toPx() }
    val pullMaxPx = with(density) { 64.dp.toPx() }

    val latestActiveDrawer by rememberUpdatedState(activeDrawer)
    val latestOnActiveDrawerChange by rememberUpdatedState(onActiveDrawerChange)
    val latestOnSwitchMonitorByDelta by rememberUpdatedState(onSwitchMonitorByDelta)

    var stripHeightPx by remember { mutableFloatStateOf(0f) }
    var touchedZone by remember { mutableStateOf<LeftEdgeZone?>(null) }
    var pullProgress by remember { mutableFloatStateOf(0f) }
    var verticalSwipeDy by remember { mutableFloatStateOf(0f) }
    var verticalSwipeActive by remember { mutableStateOf(false) }

    var pendingConfirmAction by remember { mutableStateOf<DrawerActionItem?>(null) }
    var pendingConfirmHost by remember { mutableStateOf<FfiOnlineHost?>(null) }

    val gestureTracker = remember {
        object {
            var activePointerId: Int = MotionEvent.INVALID_POINTER_ID
            var downRawX: Float = 0f
            var downRawY: Float = 0f
            var zone: LeftEdgeZone = LeftEdgeZone.MIDDLE_DISPLAYS
            var lockedGesture: LeftEdgeGesture = LeftEdgeGesture.UNDECIDED
            var thresholdHapticFired: Boolean = false
            var drawerTriggered: Boolean = false
        }
    }

    fun resetStripGesture() {
        gestureTracker.activePointerId = MotionEvent.INVALID_POINTER_ID
        gestureTracker.lockedGesture = LeftEdgeGesture.UNDECIDED
        gestureTracker.thresholdHapticFired = false
        gestureTracker.drawerTriggered = false
        touchedZone = null
        pullProgress = 0f
        verticalSwipeDy = 0f
        verticalSwipeActive = false
    }

    DisposableEffect(keySender) {
        onDispose {
            pressTracker.releaseAll()
            resetStripGesture()
        }
    }

    LaunchedEffect(suppressedByMouseTriggers) {
        if (suppressedByMouseTriggers) {
            resetStripGesture()
            if (activeDrawer != null) {
                onActiveDrawerChange(null)
            }
        }
    }

    Box(modifier = modifier.fillMaxSize()) {
        // Dismiss scrim behind the open left drawer (strip stays ABOVE scrim for instant zone switch!)
        if (activeDrawer != null && !suppressedByMouseTriggers) {
            Box(
                modifier = Modifier
                    .fillMaxSize()
                    .background(Color.Black.copy(alpha = 0.24f))
                    .clickable(
                        indication = null,
                        interactionSource = remember { MutableInteractionSource() },
                    ) {
                        pressTracker.releaseAll()
                        onActiveDrawerChange(null)
                    },
            )
        }

        // Slide-over drawer positioned right next to the left black bar so all 3 zones remain swipeable
        AnimatedVisibility(
            visible = activeDrawer != null && !suppressedByMouseTriggers,
            enter = slideInHorizontally(
                animationSpec = tween(durationMillis = 170),
                initialOffsetX = { -it },
            ) + fadeIn(animationSpec = tween(durationMillis = 140)),
            exit = slideOutHorizontally(
                animationSpec = tween(durationMillis = 150),
                targetOffsetX = { -it },
            ) + fadeOut(animationSpec = tween(durationMillis = 120)),
            modifier = Modifier
                .align(Alignment.CenterStart)
                .padding(start = stripWidthDp)
                .fillMaxHeight(),
        ) {
            val zoneToRender = activeDrawer ?: LeftEdgeZone.TOP_SHORTCUTS
            val drawerWidth = when (zoneToRender) {
                LeftEdgeZone.TOP_SHORTCUTS -> 206.dp
                LeftEdgeZone.MIDDLE_DISPLAYS -> 244.dp
                LeftEdgeZone.BOTTOM_SYSTEM -> 216.dp
            }
            val panelShape = RoundedCornerShape(topEnd = 16.dp, bottomEnd = 16.dp)
            Surface(
                modifier = Modifier
                    .width(drawerWidth)
                    .fillMaxHeight()
                    .border(0.75.dp, Color.White.copy(alpha = 0.10f), panelShape)
                    .pointerInput(swipeSlopPx) {
                        // Intercept horizontal left-swipe on the drawer itself to dismiss without blocking taps/scroll
                        awaitPointerEventScope {
                            while (true) {
                                val downEv = awaitPointerEvent(PointerEventPass.Initial)
                                val down = downEv.changes.firstOrNull { it.pressed } ?: continue
                                val downId = down.id
                                val startX = down.position.x
                                val startY = down.position.y
                                var dismissed = false
                                while (true) {
                                    val ev = awaitPointerEvent(PointerEventPass.Initial)
                                    val ch = ev.changes.firstOrNull { it.id == downId } ?: break
                                    if (!ch.pressed) {
                                        if (dismissed) ch.consume()
                                        break
                                    }
                                    val dx = ch.position.x - startX
                                    val dy = ch.position.y - startY
                                    if (!dismissed &&
                                        WujieLeftEdgeHelper.classifyGesture(dx, dy, swipeSlopPx * 1.4f) ==
                                        LeftEdgeGesture.SWIPE_LEFT_DISMISS
                                    ) {
                                        dismissed = true
                                        ch.consume()
                                        pressTracker.releaseAll()
                                        latestOnActiveDrawerChange(null)
                                    } else if (dismissed) {
                                        ch.consume()
                                    }
                                }
                            }
                        }
                    },
                shape = panelShape,
                color = Color(0xF2171A21),
                tonalElevation = 8.dp,
            ) {
                AnimatedContent(
                    targetState = zoneToRender,
                    transitionSpec = {
                        fadeIn(tween(110)) togetherWith fadeOut(tween(90))
                    },
                    label = "wujie_left_drawer_content",
                ) { zone ->
                    when (zone) {
                        LeftEdgeZone.TOP_SHORTCUTS -> {
                            WujieShortcutDrawerColumn(
                                header = "快捷操作",
                                items = wujieTopQuickActions,
                                onTrigger = { item ->
                                    haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                    pressTracker.triggerTap(item.shortcut)
                                    onShowBanner("已发送 ${item.title} (${item.hint})")
                                    onActiveDrawerChange(null)
                                },
                            )
                        }

                        LeftEdgeZone.MIDDLE_DISPLAYS -> {
                            WujieDisplaysDrawerColumn(
                                hostName = currentHostName.ifBlank { "当前主机" },
                                activeRoomId = activeRoomId,
                                displays = displays,
                                activeMonitorIndex = activeMonitorIndex,
                                onlineHosts = onlineHosts,
                                onSelectDisplay = { idx ->
                                    haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                    onSelectMonitor(idx)
                                    onActiveDrawerChange(null)
                                },
                                onRequestSwitchHost = { host ->
                                    haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                    pendingConfirmHost = host
                                },
                            )
                        }

                        LeftEdgeZone.BOTTOM_SYSTEM -> {
                            WujieShortcutDrawerColumn(
                                header = "电源与系统",
                                items = wujieBottomSystemActions,
                                onTrigger = { item ->
                                    haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                    if (item.isCaution) {
                                        pendingConfirmAction = item
                                    } else {
                                        pressTracker.triggerTap(item.shortcut)
                                        onShowBanner("已发送 ${item.title} (${item.hint})")
                                        onActiveDrawerChange(null)
                                    }
                                },
                            )
                        }
                    }
                }
            }
        }

        // Left Black-Bar 3-Zone Touch Strip (hairlines + pull highlight + cyan monitor-swipe bar)
        if (!suppressedByMouseTriggers) {
            Box(
                modifier = Modifier
                    .align(Alignment.CenterStart)
                    .width(stripWidthDp)
                    .fillMaxHeight()
                    .semantics { contentDescription = "WujieLeftEdgeStrip" }
                    .onSizeChanged { sz -> stripHeightPx = sz.height.toFloat() }
                    .pointerInteropFilter { event ->
                        when (event.actionMasked) {
                            MotionEvent.ACTION_DOWN,
                            MotionEvent.ACTION_POINTER_DOWN -> {
                                if (gestureTracker.activePointerId != MotionEvent.INVALID_POINTER_ID) {
                                    return@pointerInteropFilter true
                                }
                                val idx = event.actionIndex
                                val h = stripHeightPx.coerceAtLeast(1f)
                                val localY = event.getY(idx)
                                val raw = extractRawScreenPos(event, idx)
                                val zone = WujieLeftEdgeHelper.classifyZone(localY / h)

                                gestureTracker.activePointerId = event.getPointerId(idx)
                                gestureTracker.downRawX = raw.x
                                gestureTracker.downRawY = raw.y
                                gestureTracker.zone = zone
                                gestureTracker.lockedGesture = LeftEdgeGesture.UNDECIDED
                                gestureTracker.thresholdHapticFired = false
                                gestureTracker.drawerTriggered = false

                                touchedZone = zone
                                pullProgress = 0.2f
                                verticalSwipeDy = 0f
                                verticalSwipeActive = false
                                true
                            }

                            MotionEvent.ACTION_MOVE -> {
                                val pid = gestureTracker.activePointerId
                                if (pid == MotionEvent.INVALID_POINTER_ID) return@pointerInteropFilter false
                                val idx = event.findPointerIndex(pid)
                                if (idx < 0) {
                                    resetStripGesture()
                                    return@pointerInteropFilter false
                                }
                                val raw = extractRawScreenPos(event, idx)
                                val dx = raw.x - gestureTracker.downRawX
                                val dy = raw.y - gestureTracker.downRawY

                                if (gestureTracker.lockedGesture == LeftEdgeGesture.UNDECIDED) {
                                    val classified = WujieLeftEdgeHelper.classifyGesture(dx, dy, swipeSlopPx)
                                    if (classified != LeftEdgeGesture.UNDECIDED) {
                                        gestureTracker.lockedGesture = classified
                                    } else {
                                        pullProgress = (0.2f + (dx.coerceAtLeast(0f) / pullMaxPx) * 0.8f)
                                            .coerceIn(0.2f, 1f)
                                    }
                                }

                                when (gestureTracker.lockedGesture) {
                                    LeftEdgeGesture.SWIPE_RIGHT_DRAWER -> {
                                        verticalSwipeActive = false
                                        pullProgress = (0.35f + (dx.coerceAtLeast(0f) / pullMaxPx) * 0.65f)
                                            .coerceIn(0.35f, 1f)
                                        if (!gestureTracker.drawerTriggered) {
                                            gestureTracker.drawerTriggered = true
                                            val next = WujieLeftEdgeHelper.resolveDrawerTransition(
                                                currentDrawer = latestActiveDrawer,
                                                touchedZone = gestureTracker.zone,
                                                gesture = LeftEdgeGesture.SWIPE_RIGHT_DRAWER,
                                            )
                                            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                            latestOnActiveDrawerChange(next)
                                        }
                                    }

                                    LeftEdgeGesture.SWIPE_LEFT_DISMISS -> {
                                        verticalSwipeActive = false
                                        pullProgress = 0f
                                        if (!gestureTracker.drawerTriggered && latestActiveDrawer != null) {
                                            gestureTracker.drawerTriggered = true
                                            pressTracker.releaseAll()
                                            latestOnActiveDrawerChange(null)
                                        }
                                    }

                                    LeftEdgeGesture.SWIPE_VERTICAL_MONITOR -> {
                                        verticalSwipeActive = true
                                        verticalSwipeDy = dy
                                        pullProgress = 0f
                                        val crossed = WujieLeftEdgeHelper.resolveMonitorSwitchDelta(
                                            dy = dy,
                                            thresholdPx = monitorSwitchThresholdPx,
                                        ) != 0
                                        if (crossed && !gestureTracker.thresholdHapticFired) {
                                            gestureTracker.thresholdHapticFired = true
                                            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                        } else if (!crossed) {
                                            gestureTracker.thresholdHapticFired = false
                                        }
                                    }

                                    LeftEdgeGesture.UNDECIDED -> Unit
                                }
                                true
                            }

                            MotionEvent.ACTION_POINTER_UP -> {
                                val pid = event.getPointerId(event.actionIndex)
                                if (pid == gestureTracker.activePointerId) {
                                    if (gestureTracker.lockedGesture == LeftEdgeGesture.SWIPE_VERTICAL_MONITOR) {
                                        val delta = WujieLeftEdgeHelper.resolveMonitorSwitchDelta(
                                            dy = verticalSwipeDy,
                                            thresholdPx = monitorSwitchThresholdPx,
                                        )
                                        if (delta != 0) {
                                            latestOnSwitchMonitorByDelta(delta)
                                        }
                                    }
                                    resetStripGesture()
                                }
                                true
                            }

                            MotionEvent.ACTION_UP -> {
                                val wasActive = gestureTracker.activePointerId != MotionEvent.INVALID_POINTER_ID
                                if (wasActive && gestureTracker.lockedGesture == LeftEdgeGesture.SWIPE_VERTICAL_MONITOR) {
                                    val delta = WujieLeftEdgeHelper.resolveMonitorSwitchDelta(
                                        dy = verticalSwipeDy,
                                        thresholdPx = monitorSwitchThresholdPx,
                                    )
                                    if (delta != 0) {
                                        latestOnSwitchMonitorByDelta(delta)
                                    }
                                }
                                resetStripGesture()
                                wasActive
                            }

                            MotionEvent.ACTION_CANCEL -> {
                                val wasActive = gestureTracker.activePointerId != MotionEvent.INVALID_POINTER_ID
                                resetStripGesture()
                                wasActive
                            }

                            else -> gestureTracker.activePointerId != MotionEvent.INVALID_POINTER_ID
                        }
                    },
            ) {
                Canvas(modifier = Modifier.fillMaxSize()) {
                    val w = size.width
                    val h = size.height
                    if (w <= 0f || h <= 0f) return@Canvas

                    val hairlineY1 = h * WujieLeftEdgeHelper.TOP_ZONE_END
                    val hairlineY2 = h * WujieLeftEdgeHelper.MIDDLE_ZONE_END
                    val hairlineColor = Color.White.copy(alpha = 0.18f)
                    val hairlineStroke = 0.75.dp.toPx()

                    // Soft vertical-zone pull gradient highlight (matching Wujie 52.23s & 56.62s)
                    val highlightZone = touchedZone ?: activeDrawer
                    if (highlightZone != null && !verticalSwipeActive) {
                        val (startFrac, endFrac) = WujieLeftEdgeHelper.zoneBoundsFraction(highlightZone)
                        val zoneTop = h * startFrac
                        val zoneH = h * (endFrac - startFrac)
                        val rightAlpha = if (touchedZone != null) {
                            (0.12f + 0.24f * pullProgress).coerceIn(0.12f, 0.36f)
                        } else {
                            0.14f
                        }
                        drawRect(
                            brush = Brush.horizontalGradient(
                                colors = listOf(
                                    Color.Transparent,
                                    Color.White.copy(alpha = rightAlpha),
                                ),
                                startX = 0f,
                                endX = w,
                            ),
                            topLeft = Offset(0f, zoneTop),
                            size = Size(w, zoneH),
                        )
                    }

                    // Two ultra-subtle horizontal zone divider hairlines
                    drawLine(
                        color = hairlineColor,
                        start = Offset(0f, hairlineY1),
                        end = Offset(w, hairlineY1),
                        strokeWidth = hairlineStroke,
                    )
                    drawLine(
                        color = hairlineColor,
                        start = Offset(0f, hairlineY2),
                        end = Offset(w, hairlineY2),
                        strokeWidth = hairlineStroke,
                    )

                    // Glowing cyan (#22D3EE) vertical edge bar during monitor-switch swipe (frame_74_leftslide.jpg)
                    if (verticalSwipeActive) {
                        val ratio = (abs(verticalSwipeDy) / monitorSwitchThresholdPx).coerceIn(0f, 1.35f)
                        val ready = ratio >= 1f
                        val barMaxH = h * 0.42f
                        val barMinH = 36.dp.toPx().coerceAtMost(barMaxH)
                        val barH = barMinH + (barMaxH - barMinH) * ratio.coerceAtMost(1f)
                        val shift = (verticalSwipeDy / monitorSwitchThresholdPx).coerceIn(-1.2f, 1.2f) * (h * 0.16f)
                        val barTop = (h * 0.5f - barH * 0.5f + shift).coerceIn(12.dp.toPx(), (h - barH - 12.dp.toPx()).coerceAtLeast(0f))

                        val glowW = if (ready) 10.dp.toPx() else 7.dp.toPx()
                        val coreW = if (ready) 4.dp.toPx() else 3.dp.toPx()
                        val cyan = Color(0xFF22D3EE)

                        drawRoundRect(
                            color = cyan.copy(alpha = if (ready) 0.42f else 0.24f),
                            topLeft = Offset((w - glowW - 1.dp.toPx()).coerceAtLeast(0f), barTop - 4.dp.toPx()),
                            size = Size(glowW, barH + 8.dp.toPx()),
                            cornerRadius = CornerRadius(glowW * 0.5f, glowW * 0.5f),
                        )
                        drawRoundRect(
                            color = if (ready) cyan else cyan.copy(alpha = 0.85f),
                            topLeft = Offset((w - coreW - 2.dp.toPx()).coerceAtLeast(0f), barTop),
                            size = Size(coreW, barH),
                            cornerRadius = CornerRadius(coreW * 0.5f, coreW * 0.5f),
                        )
                    }
                }
            }
        }

        // Subtle top-left `拖动` state label strictly while performing an active pointer drag (frame_82_rightslide.jpg)
        AnimatedVisibility(
            visible = isPointerDragging && !suppressedByMouseTriggers && activeDrawer == null,
            enter = fadeIn(tween(90)),
            exit = fadeOut(tween(110)),
            modifier = Modifier
                .align(Alignment.TopStart)
                .statusBarsPadding()
                .padding(top = if (showLeftTelemetry) 114.dp else 12.dp)
                .width(stripWidthDp.coerceAtLeast(42.dp)),
        ) {
            Box(contentAlignment = Alignment.Center) {
                Text(
                    text = "拖动",
                    color = Color(0xFFE2E8F0),
                    fontSize = 11.sp,
                    fontWeight = FontWeight.Medium,
                    maxLines = 1,
                )
            }
        }

        // Inline secondary confirmation dialog for caution actions (e.g. Alt+F4 close window)
        val confirmAction = pendingConfirmAction
        if (confirmAction != null) {
            AlertDialog(
                onDismissRequest = { pendingConfirmAction = null },
                containerColor = Color(0xFF1E232E),
                titleContentColor = Color.White,
                textContentColor = Color(0xFFCBD5E1),
                title = { Text("确认${confirmAction.title}？", fontSize = 15.sp, fontWeight = FontWeight.SemiBold) },
                text = { Text("将向被控电脑发送 ${confirmAction.hint}，未保存的内容可能提示关闭。", fontSize = 13.sp) },
                confirmButton = {
                    TextButton(
                        onClick = {
                            pendingConfirmAction = null
                            pressTracker.triggerTap(confirmAction.shortcut)
                            onShowBanner("已发送 ${confirmAction.title} (${confirmAction.hint})")
                            onActiveDrawerChange(null)
                        },
                    ) {
                        Text("确认发送", color = Color(0xFFF87171), fontWeight = FontWeight.SemiBold)
                    }
                },
                dismissButton = {
                    TextButton(onClick = { pendingConfirmAction = null }) {
                        Text("取消", color = Color(0xFF94A3B8))
                    }
                },
            )
        }

        // Inline secondary confirmation dialog before switching active remote host
        val confirmHost = pendingConfirmHost
        if (confirmHost != null) {
            AlertDialog(
                onDismissRequest = { pendingConfirmHost = null },
                containerColor = Color(0xFF1E232E),
                titleContentColor = Color.White,
                textContentColor = Color(0xFFCBD5E1),
                title = { Text("切换远程主机？", fontSize = 15.sp, fontWeight = FontWeight.SemiBold) },
                text = { Text("将断开当前会话并连接到「${confirmHost.hostName}」。", fontSize = 13.sp) },
                confirmButton = {
                    TextButton(
                        onClick = {
                            pendingConfirmHost = null
                            onActiveDrawerChange(null)
                            onSwitchHost(confirmHost)
                        },
                    ) {
                        Text("切换连接", color = Color(0xFF60A5FA), fontWeight = FontWeight.SemiBold)
                    }
                },
                dismissButton = {
                    TextButton(onClick = { pendingConfirmHost = null }) {
                        Text("取消", color = Color(0xFF94A3B8))
                    }
                },
            )
        }
    }
}

@Composable
private fun WujieShortcutDrawerColumn(
    header: String,
    items: List<DrawerActionItem>,
    onTrigger: (DrawerActionItem) -> Unit,
) {
    Column(
        modifier = Modifier
            .fillMaxSize()
            .statusBarsPadding()
            .navigationBarsPadding()
            .displayCutoutPadding()
            .verticalScroll(rememberScrollState())
            .padding(horizontal = 10.dp, vertical = 14.dp),
        verticalArrangement = Arrangement.spacedBy(2.dp),
    ) {
        Text(
            text = header,
            color = Color(0xFF94A3B8),
            fontSize = 11.5.sp,
            fontWeight = FontWeight.Medium,
            modifier = Modifier.padding(horizontal = 10.dp, vertical = 4.dp),
        )
        items.forEach { item ->
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .clip(RoundedCornerShape(10.dp))
                    .clickable { onTrigger(item) }
                    .padding(horizontal = 10.dp, vertical = 11.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                Icon(
                    imageVector = item.icon,
                    contentDescription = item.title,
                    tint = if (item.isCaution) Color(0xFFF87171) else Color(0xFFE2E8F0),
                    modifier = Modifier.size(19.dp),
                )
                Column(modifier = Modifier.weight(1f)) {
                    Text(
                        text = item.title,
                        color = if (item.isCaution) Color(0xFFFCA5A5) else Color(0xFFF8FAFC),
                        fontSize = 13.sp,
                        fontWeight = FontWeight.Medium,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                    Text(
                        text = item.hint,
                        color = Color(0xFF64748B),
                        fontSize = 10.sp,
                        maxLines = 1,
                    )
                }
            }
        }
    }
}

@Composable
private fun WujieDisplaysDrawerColumn(
    hostName: String,
    activeRoomId: String?,
    displays: List<RemoteDisplayInfo>,
    activeMonitorIndex: Int,
    onlineHosts: List<FfiOnlineHost>,
    onSelectDisplay: (Int) -> Unit,
    onRequestSwitchHost: (FfiOnlineHost) -> Unit,
) {
    val otherHosts = remember(onlineHosts, activeRoomId) {
        onlineHosts.filter { activeRoomId == null || it.roomId != activeRoomId }
    }

    Column(
        modifier = Modifier
            .fillMaxSize()
            .statusBarsPadding()
            .navigationBarsPadding()
            .displayCutoutPadding()
            .verticalScroll(rememberScrollState())
            .padding(horizontal = 12.dp, vertical = 14.dp),
        verticalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        // Host header (matching Wujie middle zone left_zone_56.jpg)
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .padding(horizontal = 4.dp, vertical = 2.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Icon(
                imageVector = Icons.Default.DesktopWindows,
                contentDescription = null,
                tint = Color(0xFFE2E8F0),
                modifier = Modifier.size(18.dp),
            )
            Text(
                text = "$hostName (${displays.size}屏)",
                color = Color.White,
                fontSize = 13.sp,
                fontWeight = FontWeight.SemiBold,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                modifier = Modifier.weight(1f),
            )
        }

        // Clickable display cards (`显示器 1`, `显示器 2`, ...)
        displays.forEach { display ->
            val selected = display.index == activeMonitorIndex || (displays.size == 1 && display.index == 0)
            val cardShape = RoundedCornerShape(12.dp)
            val displayLabel = "显示器 ${display.index + 1}"
            val primarySuffix = if (display.isPrimary) " · 主屏" else ""
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .clip(cardShape)
                    .background(if (selected) Color(0xFF25324B) else Color(0xFF232732))
                    .border(
                        width = if (selected) 1.dp else 0.6.dp,
                        color = if (selected) Color(0xFF3B82F6) else Color.White.copy(alpha = 0.08f),
                        shape = cardShape,
                    )
                    .clickable { onSelectDisplay(display.index) }
                    .padding(horizontal = 10.dp, vertical = 10.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Box(
                    modifier = Modifier
                        .clip(RoundedCornerShape(5.dp))
                        .background(Color(0xFF2563EB))
                        .padding(horizontal = 6.dp, vertical = 2.dp),
                ) {
                    Text(
                        text = "Windows",
                        color = Color.White,
                        fontSize = 9.5.sp,
                        fontWeight = FontWeight.SemiBold,
                        maxLines = 1,
                    )
                }
                Column(modifier = Modifier.weight(1f)) {
                    Text(
                        text = if (display.name.isNotBlank() && display.name != displayLabel) {
                            "$displayLabel · ${display.name}"
                        } else {
                            displayLabel
                        },
                        color = Color.White,
                        fontSize = 12.sp,
                        fontWeight = if (selected) FontWeight.SemiBold else FontWeight.Medium,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                    Text(
                        text = "${display.width}×${display.height}$primarySuffix",
                        color = Color(0xFF94A3B8),
                        fontSize = 10.sp,
                        maxLines = 1,
                    )
                }
                if (selected) {
                    Icon(
                        imageVector = Icons.Default.CheckCircle,
                        contentDescription = "当前显示器",
                        tint = Color(0xFF3B82F6),
                        modifier = Modifier.size(16.dp),
                    )
                }
            }
        }

        if (displays.size > 1) {
            Text(
                text = "提示：左侧黑边上下滑动可快速切屏",
                color = Color(0xFF64748B),
                fontSize = 10.sp,
                modifier = Modifier.padding(horizontal = 4.dp),
            )
        }

        // Other online hosts (only shown when > 1 host is online)
        if (otherHosts.isNotEmpty()) {
            Spacer(Modifier.height(2.dp))
            HorizontalDivider(color = Color(0xFF2D3342))
            Text(
                text = "其他在线主机 (${otherHosts.size})",
                color = Color(0xFF94A3B8),
                fontSize = 11.sp,
                fontWeight = FontWeight.Medium,
                modifier = Modifier.padding(horizontal = 4.dp),
            )
            otherHosts.forEach { host ->
                val hostShape = RoundedCornerShape(12.dp)
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .clip(hostShape)
                        .background(Color(0xFF232732))
                        .border(0.6.dp, Color.White.copy(alpha = 0.08f), hostShape)
                        .clickable { onRequestSwitchHost(host) }
                        .padding(horizontal = 10.dp, vertical = 10.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    Icon(
                        imageVector = Icons.Default.Computer,
                        contentDescription = null,
                        tint = Color(0xFF34D399),
                        modifier = Modifier.size(17.dp),
                    )
                    Column(modifier = Modifier.weight(1f)) {
                        Text(
                            text = host.hostName,
                            color = Color(0xFFF1F5F9),
                            fontSize = 12.sp,
                            fontWeight = FontWeight.Medium,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                        Text(
                            text = "在线 · 点击切换",
                            color = Color(0xFF34D399),
                            fontSize = 10.sp,
                        )
                    }
                }
            }
        }
    }
}
