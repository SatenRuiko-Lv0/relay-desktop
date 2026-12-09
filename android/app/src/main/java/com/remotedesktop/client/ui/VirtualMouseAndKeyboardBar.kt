package com.remotedesktop.client.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.detectDragGestures
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.defaultMinSize
import androidx.compose.foundation.layout.displayCutoutPadding
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.Send
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.DragHandle
import androidx.compose.material.icons.filled.KeyboardHide
import androidx.compose.material.icons.filled.Lock
import androidx.compose.material.icons.filled.LockOpen
import androidx.compose.material.icons.filled.VerticalAlignBottom
import androidx.compose.material.icons.filled.VerticalAlignTop
import androidx.compose.material3.Icon
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.platform.LocalSoftwareKeyboardController
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.remotedesktop.client.input.TouchSettings
import uniffi.core_client_ffi.FfiMouseButton
import kotlin.math.roundToInt

/**
 * UU Remote-style draggable translucent Virtual Mouse Pad:
 * - Left button (supports real press-and-hold alongside screen sliding)
 * - Middle scroll wheel strip (drag vertically for smooth wheel, tap for middle-click)
 * - Right button (supports real press-and-hold for 3D camera orbit / right-drag)
 * - Single-hand Left-Drag Lock toggle so users can drag windows or select text effortlessly
 */
@Composable
fun FloatingVirtualMousePad(
    containerWidthPx: Float,
    containerHeightPx: Float,
    touchSettings: TouchSettings,
    onSendMouseButton: (FfiMouseButton, Boolean) -> Unit,
    onSendMouseWheel: (Short, Short) -> Unit,
    onClose: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val density = LocalDensity.current
    val haptic = LocalHapticFeedback.current
    val padWidthDp = 166.dp
    val padHeightDp = 128.dp
    val padWpx = with(density) { padWidthDp.toPx() }
    val padHpx = with(density) { padHeightDp.toPx() }
    val marginPx = with(density) { 12.dp.toPx() }

    var offset by remember {
        mutableStateOf(
            Offset(
                x = marginPx,
                y = (containerHeightPx - padHpx - marginPx * 4f).coerceAtLeast(marginPx),
            )
        )
    }

    LaunchedEffect(containerWidthPx, containerHeightPx) {
        val maxX = (containerWidthPx - padWpx - marginPx).coerceAtLeast(marginPx)
        val maxY = (containerHeightPx - padHpx - marginPx).coerceAtLeast(marginPx)
        offset = Offset(
            x = offset.x.coerceIn(marginPx, maxX),
            y = offset.y.coerceIn(marginPx, maxY),
        )
    }

    var leftHeld by remember { mutableStateOf(false) }
    var leftLocked by remember { mutableStateOf(false) }
    var rightHeld by remember { mutableStateOf(false) }
    var scrollAccum by remember { mutableFloatStateOf(0f) }

    DisposableEffect(Unit) {
        onDispose {
            if (leftHeld || leftLocked) {
                onSendMouseButton(FfiMouseButton.LEFT, false)
            }
            if (rightHeld) {
                onSendMouseButton(FfiMouseButton.RIGHT, false)
            }
        }
    }

    Surface(
        modifier = modifier
            .offset { IntOffset(offset.x.roundToInt(), offset.y.roundToInt()) }
            .size(padWidthDp, padHeightDp)
            .border(1.dp, Color(0x6660A5FA), RoundedCornerShape(16.dp))
            .pointerInput(Unit) {
                // Consume background touches so the pad never leaks through to the remote screen
                awaitPointerEventScope {
                    while (true) {
                        val ev = awaitPointerEvent()
                        ev.changes.forEach { it.consume() }
                    }
                }
            },
        shape = RoundedCornerShape(16.dp),
        color = Color(0xC80F172A),
        tonalElevation = 6.dp,
    ) {
        Column(
            modifier = Modifier.padding(6.dp),
            verticalArrangement = Arrangement.spacedBy(5.dp),
        ) {
            // Top drag handle bar + close button
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .height(22.dp)
                    .pointerInput(containerWidthPx, containerHeightPx) {
                        detectDragGestures { change, dragAmount ->
                            change.consume()
                            val maxX = (containerWidthPx - padWpx - marginPx).coerceAtLeast(marginPx)
                            val maxY = (containerHeightPx - padHpx - marginPx).coerceAtLeast(marginPx)
                            offset = Offset(
                                x = (offset.x + dragAmount.x).coerceIn(marginPx, maxX),
                                y = (offset.y + dragAmount.y).coerceIn(marginPx, maxY),
                            )
                        }
                    },
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.SpaceBetween,
            ) {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(4.dp),
                ) {
                    Icon(
                        imageVector = Icons.Default.DragHandle,
                        contentDescription = "拖动虚拟鼠标",
                        tint = Color(0xFF94A3B8),
                        modifier = Modifier.size(16.dp),
                    )
                    Text(
                        text = "虚拟鼠标",
                        color = Color(0xFFCBD5E1),
                        fontSize = 10.sp,
                        fontWeight = FontWeight.Medium,
                    )
                }
                Box(
                    modifier = Modifier
                        .size(20.dp)
                        .clip(RoundedCornerShape(6.dp))
                        .clickable { onClose() },
                    contentAlignment = Alignment.Center,
                ) {
                    Icon(
                        imageVector = Icons.Default.Close,
                        contentDescription = "关闭虚拟鼠标",
                        tint = Color(0xFF94A3B8),
                        modifier = Modifier.size(14.dp),
                    )
                }
            }

            // Main L / Wheel / R mouse body
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .weight(1f),
                horizontalArrangement = Arrangement.spacedBy(5.dp),
            ) {
                // Left Mouse Button (supports hold while moving cursor with other hand)
                Box(
                    modifier = Modifier
                        .weight(1f)
                        .fillMaxHeight()
                        .clip(RoundedCornerShape(10.dp))
                        .background(
                            when {
                                leftLocked -> Color(0xCCDC2626)
                                leftHeld -> Color(0xCC2563EB)
                                else -> Color(0xFF1E293B)
                            }
                        )
                        .border(
                            1.dp,
                            if (leftHeld || leftLocked) Color(0xFF93C5FD) else Color(0xFF334155),
                            RoundedCornerShape(10.dp),
                        )
                        .pointerInput(Unit) {
                            awaitPointerEventScope {
                                while (true) {
                                    val event = awaitPointerEvent()
                                    val anyPressed = event.changes.any { it.pressed }
                                    event.changes.forEach { it.consume() }
                                    if (anyPressed && !leftHeld) {
                                        leftHeld = true
                                        haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                        if (leftLocked) {
                                            leftLocked = false
                                        } else {
                                            onSendMouseButton(FfiMouseButton.LEFT, true)
                                        }
                                    } else if (!anyPressed && leftHeld) {
                                        leftHeld = false
                                        if (!leftLocked) {
                                            onSendMouseButton(FfiMouseButton.LEFT, false)
                                        }
                                    }
                                }
                            }
                        },
                    contentAlignment = Alignment.Center,
                ) {
                    Text(
                        text = if (leftLocked) "左·锁" else "左键",
                        color = Color.White,
                        fontSize = 12.sp,
                        fontWeight = FontWeight.SemiBold,
                    )
                }

                // Middle Wheel Strip (drag to scroll, tap for middle click)
                Box(
                    modifier = Modifier
                        .width(34.dp)
                        .fillMaxHeight()
                        .clip(RoundedCornerShape(10.dp))
                        .background(Color(0xFF172033))
                        .border(1.dp, Color(0xFF334155), RoundedCornerShape(10.dp))
                        .pointerInput(touchSettings.naturalScroll, touchSettings.scrollSpeed) {
                            detectTapGestures(
                                onTap = {
                                    haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                    onSendMouseButton(FfiMouseButton.MIDDLE, true)
                                    onSendMouseButton(FfiMouseButton.MIDDLE, false)
                                }
                            )
                        }
                        .pointerInput(touchSettings.naturalScroll, touchSettings.scrollSpeed) {
                            detectDragGestures(
                                onDragEnd = { scrollAccum = 0f },
                                onDragCancel = { scrollAccum = 0f },
                                onDrag = { change, dragAmount ->
                                    change.consume()
                                    val sign = if (touchSettings.naturalScroll) 1f else -1f
                                    scrollAccum += dragAmount.y * touchSettings.scrollSpeed * 1.8f * sign
                                    val emit = scrollAccum.roundToInt()
                                    if (emit != 0) {
                                        scrollAccum -= emit
                                        onSendMouseWheel(
                                            0,
                                            emit.coerceIn(Short.MIN_VALUE.toInt(), Short.MAX_VALUE.toInt()).toShort(),
                                        )
                                    }
                                },
                            )
                        },
                    contentAlignment = Alignment.Center,
                ) {
                    Column(
                        horizontalAlignment = Alignment.CenterHorizontally,
                        verticalArrangement = Arrangement.spacedBy(3.dp),
                    ) {
                        repeat(4) {
                            Box(
                                modifier = Modifier
                                    .width(14.dp)
                                    .height(2.dp)
                                    .clip(RoundedCornerShape(1.dp))
                                    .background(Color(0xFF64748B)),
                            )
                        }
                        Text(
                            text = "滚",
                            color = Color(0xFF94A3B8),
                            fontSize = 9.sp,
                        )
                    }
                }

                // Right Mouse Button (supports press-and-hold for 3D camera orbit / right-drag)
                Box(
                    modifier = Modifier
                        .weight(1f)
                        .fillMaxHeight()
                        .clip(RoundedCornerShape(10.dp))
                        .background(if (rightHeld) Color(0xCCD97706) else Color(0xFF1E293B))
                        .border(
                            1.dp,
                            if (rightHeld) Color(0xFFFCD34D) else Color(0xFF334155),
                            RoundedCornerShape(10.dp),
                        )
                        .pointerInput(Unit) {
                            awaitPointerEventScope {
                                while (true) {
                                    val event = awaitPointerEvent()
                                    val anyPressed = event.changes.any { it.pressed }
                                    event.changes.forEach { it.consume() }
                                    if (anyPressed && !rightHeld) {
                                        rightHeld = true
                                        haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                        onSendMouseButton(FfiMouseButton.RIGHT, true)
                                    } else if (!anyPressed && rightHeld) {
                                        rightHeld = false
                                        onSendMouseButton(FfiMouseButton.RIGHT, false)
                                    }
                                }
                            }
                        },
                    contentAlignment = Alignment.Center,
                ) {
                    Text(
                        text = "右键",
                        color = Color.White,
                        fontSize = 12.sp,
                        fontWeight = FontWeight.SemiBold,
                    )
                }
            }

            // Bottom single-hand Left Drag Lock toggle
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .height(24.dp)
                    .clip(RoundedCornerShape(8.dp))
                    .background(if (leftLocked) Color(0x99DC2626) else Color(0xFF1E293B))
                    .clickable {
                        haptic.performHapticFeedback(HapticFeedbackType.LongPress)
                        leftLocked = !leftLocked
                        onSendMouseButton(FfiMouseButton.LEFT, leftLocked)
                    }
                    .padding(horizontal = 8.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.Center,
            ) {
                Icon(
                    imageVector = if (leftLocked) Icons.Default.Lock else Icons.Default.LockOpen,
                    contentDescription = null,
                    tint = if (leftLocked) Color.White else Color(0xFF94A3B8),
                    modifier = Modifier.size(12.dp),
                )
                Spacer(Modifier.width(4.dp))
                Text(
                    text = if (leftLocked) "已锁定左键拖拽（点此松开）" else "锁定左键拖拽",
                    color = if (leftLocked) Color.White else Color(0xFFCBD5E1),
                    fontSize = 10.sp,
                )
            }
        }
    }
}

/**
 * UU Remote-style compact floating bottom keyboard & sticky-modifier strip:
 * - Floats directly above the Android soft keyboard (`imePadding()`) without hiding the remote screen
 * - Sticky modifiers (`Ctrl` / `Alt` / `Shift` / `Win`) latch for 1 keypress and auto-release
 * - Quick PC keys (`Esc`, `Tab`, `⌫`, `Del`, arrows, `Ctrl+C/V/Z/A/S`, `Alt+Tab`, `Win+D`, `F1–F12`)
 * - Integrated direct Chinese IME input field that auto-opens the system soft keyboard
 */
@Composable
fun FloatingKeyboardBar(
    keySender: KeyEventSender,
    directCommitEnabled: Boolean,
    dockedTop: Boolean = false,
    onToggleDockPosition: () -> Unit = {},
    onClose: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val haptic = LocalHapticFeedback.current
    val keyboardController = LocalSoftwareKeyboardController.current
    val focusRequester = remember { FocusRequester() }
    val stickyTracker = remember(keySender) { StickyModifierTracker(keySender) }
    val shortcutTracker = remember(keySender) { ShortcutPressTracker(keySender) }

    var stickyTick by remember { mutableIntStateOf(0) }
    var showFnRow by remember { mutableStateOf(false) }
    var imeField by remember { mutableStateOf(TextFieldValue("")) }

    val pinnedUpShortcut = remember {
        ShortcutCatalog.keyboardStripShortcuts.first { it.id == "up" }
    }
    val pinnedDownShortcut = remember {
        ShortcutCatalog.keyboardStripShortcuts.first { it.id == "down" }
    }
    val scrollableStripShortcuts = remember {
        ShortcutCatalog.keyboardStripShortcuts.filterNot { it.id == "up" || it.id == "down" }
    }

    LaunchedEffect(Unit) {
        runCatching {
            focusRequester.requestFocus()
            keyboardController?.show()
        }
    }

    DisposableEffect(keySender) {
        onDispose {
            stickyTracker.releaseAll()
            shortcutTracker.releaseAll()
            keyboardController?.hide()
        }
    }

    fun commitTextOrCombo(text: String) {
        if (text.isEmpty()) return
        if (stickyTracker.tryConsumeAsciiCombo(text)) {
            stickyTick++
            return
        }
        for (chunk in ImeCommitHelper.chunkUtf8(text)) {
            keySender.sendUnicodeText(chunk)
        }
    }

    val safeInsetsModifier = if (dockedTop) {
        Modifier
            .statusBarsPadding()
            .displayCutoutPadding()
    } else {
        Modifier
            .imePadding()
            .navigationBarsPadding()
            .displayCutoutPadding()
    }

    Surface(
        modifier = modifier
            .fillMaxWidth()
            .then(safeInsetsModifier)
            .pointerInput(Unit) {
                awaitPointerEventScope {
                    while (true) {
                        val ev = awaitPointerEvent()
                        ev.changes.forEach { it.consume() }
                    }
                }
            },
        color = Color(0xE80F172A),
        tonalElevation = 8.dp,
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .padding(horizontal = 8.dp, vertical = 6.dp),
            verticalArrangement = Arrangement.spacedBy(6.dp),
        ) {
            // Row 1: Sticky modifiers + pinned ↑/↓ arrows + F-key toggle + quick PC keys
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .horizontalScroll(rememberScrollState()),
                horizontalArrangement = Arrangement.spacedBy(5.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                // Force recomposition when sticky state changes
                val activeBits = stickyTick.let { stickyTracker.activeMask().toInt() }

                listOf(
                    "Ctrl" to ShortcutCatalog.LCTRL,
                    "Alt" to ShortcutCatalog.LALT,
                    "Shift" to ShortcutCatalog.LSHIFT,
                    "Win" to ShortcutCatalog.LWIN,
                ).forEach { (label, mod) ->
                    val active = (activeBits and mod.bit.toInt()) != 0
                    KeyCapChip(
                        label = label,
                        highlighted = active,
                        highlightColor = Color(0xFF2563EB),
                        onClick = {
                            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                            stickyTracker.toggle(mod)
                            stickyTick++
                        },
                    )
                }

                listOf(pinnedUpShortcut, pinnedDownShortcut).forEach { arrow ->
                    KeyCapChip(
                        label = arrow.label,
                        highlighted = false,
                        minTouchTarget = true,
                        onClick = {
                            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                            if (stickyTracker.hasAnyActive()) {
                                stickyTracker.tapKeyAndConsume(arrow.scancode, arrow.vk)
                                stickyTick++
                            } else {
                                shortcutTracker.triggerTap(arrow)
                            }
                        },
                    )
                }

                KeyCapChip(
                    label = if (showFnRow) "Fn▲" else "F1-12",
                    highlighted = showFnRow,
                    highlightColor = Color(0xFF4F46E5),
                    onClick = { showFnRow = !showFnRow },
                )

                scrollableStripShortcuts.forEach { shortcut ->
                    KeyCapChip(
                        label = shortcut.label,
                        highlighted = false,
                        onClick = {
                            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                            if (shortcut.modifiers == 0.toUByte() && stickyTracker.hasAnyActive()) {
                                stickyTracker.tapKeyAndConsume(shortcut.scancode, shortcut.vk)
                                stickyTick++
                            } else {
                                shortcutTracker.triggerTap(shortcut)
                            }
                        },
                    )
                }
            }

            // Optional Row 1b: F1..F12
            if (showFnRow) {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .horizontalScroll(rememberScrollState()),
                    horizontalArrangement = Arrangement.spacedBy(5.dp),
                ) {
                    ShortcutCatalog.functionKeys.forEach { fk ->
                        KeyCapChip(
                            label = fk.label,
                            highlighted = false,
                            onClick = {
                                haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                if (stickyTracker.hasAnyActive()) {
                                    stickyTracker.tapKeyAndConsume(fk.scancode, fk.vk)
                                    stickyTick++
                                } else {
                                    shortcutTracker.triggerTap(fk)
                                }
                            },
                        )
                    }
                }
            }

            // Row 2: Compact Chinese IME direct input + Send + Hide keyboard
            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                Box(
                    modifier = Modifier
                        .weight(1f)
                        .height(38.dp)
                        .clip(RoundedCornerShape(10.dp))
                        .background(Color(0xFF1E293B))
                        .border(1.dp, Color(0xFF334155), RoundedCornerShape(10.dp))
                        .padding(horizontal = 10.dp),
                    contentAlignment = Alignment.CenterStart,
                ) {
                    if (imeField.text.isEmpty()) {
                        Text(
                            text = if (stickyTracker.hasAnyActive()) {
                                "组合键已激活：输入字母触发快捷键..."
                            } else {
                                "输入中文/英文直接上屏到电脑..."
                            },
                            color = Color(0xFF64748B),
                            fontSize = 12.sp,
                        )
                    }
                    BasicTextField(
                        value = imeField,
                        onValueChange = { updated ->
                            if (stickyTracker.hasAnyActive() &&
                                updated.composition == null &&
                                updated.text.length == 1
                            ) {
                                if (stickyTracker.tryConsumeAsciiCombo(updated.text)) {
                                    stickyTick++
                                    imeField = TextFieldValue("")
                                    return@BasicTextField
                                }
                            }
                            if (directCommitEnabled) {
                                val committed = ImeCommitHelper.extractFinalizedCommit(
                                    text = updated.text,
                                    hasComposition = updated.composition != null,
                                )
                                if (committed != null) {
                                    commitTextOrCombo(committed)
                                    imeField = TextFieldValue("")
                                } else {
                                    imeField = updated
                                }
                            } else {
                                imeField = updated
                            }
                        },
                        singleLine = true,
                        textStyle = TextStyle(color = Color.White, fontSize = 13.sp),
                        cursorBrush = SolidColor(Color(0xFF60A5FA)),
                        keyboardOptions = KeyboardOptions(imeAction = ImeAction.Send),
                        keyboardActions = KeyboardActions(
                            onSend = {
                                if (imeField.text.isNotEmpty()) {
                                    commitTextOrCombo(imeField.text)
                                    imeField = TextFieldValue("")
                                } else {
                                    // Pressing Send on empty field sends Enter key to PC
                                    keySender.sendKeyEvent(0x001Cu, 0x0Du, true, 0u)
                                    keySender.sendKeyEvent(0x001Cu, 0x0Du, false, 0u)
                                }
                            }
                        ),
                        modifier = Modifier
                            .fillMaxWidth()
                            .focusRequester(focusRequester),
                    )
                }

                Box(
                    modifier = Modifier
                        .defaultMinSize(minWidth = 48.dp, minHeight = 48.dp)
                        .clip(RoundedCornerShape(10.dp))
                        .background(if (dockedTop) Color(0xFF1D4ED8) else Color(0xFF1E293B))
                        .border(
                            1.dp,
                            if (dockedTop) Color(0xFF93C5FD) else Color(0xFF334155),
                            RoundedCornerShape(10.dp),
                        )
                        .semantics {
                            contentDescription = if (dockedTop) "置底键盘" else "置顶键盘"
                        }
                        .clickable {
                            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                            onToggleDockPosition()
                        }
                        .padding(horizontal = 8.dp),
                    contentAlignment = Alignment.Center,
                ) {
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(3.dp),
                    ) {
                        Icon(
                            imageVector = if (dockedTop) Icons.Default.VerticalAlignBottom else Icons.Default.VerticalAlignTop,
                            contentDescription = null,
                            tint = Color.White,
                            modifier = Modifier.size(15.dp),
                        )
                        Text(
                            text = if (dockedTop) "置底" else "置顶",
                            color = Color.White,
                            fontSize = 11.sp,
                            fontWeight = FontWeight.SemiBold,
                        )
                    }
                }

                Box(
                    modifier = Modifier
                        .defaultMinSize(minWidth = 48.dp, minHeight = 48.dp)
                        .clip(RoundedCornerShape(10.dp))
                        .background(Color(0xFF2563EB))
                        .clickable {
                            if (imeField.text.isNotEmpty()) {
                                commitTextOrCombo(imeField.text)
                                imeField = TextFieldValue("")
                            } else {
                                keySender.sendKeyEvent(0x001Cu, 0x0Du, true, 0u)
                                keySender.sendKeyEvent(0x001Cu, 0x0Du, false, 0u)
                            }
                        }
                        .padding(horizontal = 10.dp),
                    contentAlignment = Alignment.Center,
                ) {
                    Icon(
                        imageVector = Icons.AutoMirrored.Filled.Send,
                        contentDescription = "发送",
                        tint = Color.White,
                        modifier = Modifier.size(16.dp),
                    )
                }

                Box(
                    modifier = Modifier
                        .defaultMinSize(minWidth = 48.dp, minHeight = 48.dp)
                        .clip(RoundedCornerShape(10.dp))
                        .background(Color(0xFF334155))
                        .clickable {
                            stickyTracker.releaseAll()
                            keyboardController?.hide()
                            onClose()
                        }
                        .padding(horizontal = 10.dp),
                    contentAlignment = Alignment.Center,
                ) {
                    Icon(
                        imageVector = Icons.Default.KeyboardHide,
                        contentDescription = "收起键盘",
                        tint = Color.White,
                        modifier = Modifier.size(18.dp),
                    )
                }
            }
        }
    }
}

@Composable
private fun KeyCapChip(
    label: String,
    highlighted: Boolean,
    highlightColor: Color = Color(0xFF2563EB),
    minTouchTarget: Boolean = false,
    onClick: () -> Unit,
) {
    Surface(
        shape = RoundedCornerShape(8.dp),
        color = if (highlighted) highlightColor else Color(0xFF1E293B),
        modifier = Modifier
            .then(
                if (minTouchTarget) Modifier.defaultMinSize(minWidth = 48.dp, minHeight = 48.dp)
                else Modifier.defaultMinSize(minHeight = 36.dp)
            )
            .border(
                width = 1.dp,
                color = if (highlighted) Color(0xFF93C5FD) else Color(0xFF334155),
                shape = RoundedCornerShape(8.dp),
            )
            .clickable(onClick = onClick),
    ) {
        Box(
            contentAlignment = Alignment.Center,
            modifier = Modifier.padding(horizontal = 10.dp, vertical = 7.dp),
        ) {
            Text(
                text = label,
                color = Color.White,
                fontSize = 12.sp,
                fontWeight = if (highlighted) FontWeight.Bold else FontWeight.Medium,
            )
        }
    }
}
