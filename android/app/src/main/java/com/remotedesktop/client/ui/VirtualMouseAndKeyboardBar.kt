package com.remotedesktop.client.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.ime
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.Send
import androidx.compose.material.icons.filled.KeyboardHide
import androidx.compose.material.icons.filled.VerticalAlignBottom
import androidx.compose.material.icons.filled.VerticalAlignTop
import androidx.compose.material3.Icon
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.key.Key
import androidx.compose.ui.input.key.KeyEventType
import androidx.compose.ui.input.key.key
import androidx.compose.ui.input.key.onPreviewKeyEvent
import androidx.compose.ui.input.key.type
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.platform.LocalSoftwareKeyboardController
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner

internal const val KEYBOARD_ROW_HEIGHT_DP = 36

/**
 * Result of stepping a direct-commit IME field guarded by a leading zero-width sentinel (`\u200B`)
 * so Android soft keyboards emit a real Backspace diff even when the visible box is empty.
 */
internal sealed interface DirectImeAction {
    data class Commit(val text: String) : DirectImeAction
    data object Backspace : DirectImeAction
    data object KeepComposing : DirectImeAction
}

internal object DirectImeSentinel {
    const val CHAR: Char = '\u200B'
    const val TEXT: String = "\u200B"

    fun idleValue(): TextFieldValue = TextFieldValue(TEXT, selection = TextRange(1))

    fun strip(raw: String): String = raw.replace(TEXT, "")

    fun processChange(
        previousText: String,
        updatedText: String,
        hasComposition: Boolean,
    ): DirectImeAction {
        if (hasComposition) return DirectImeAction.KeepComposing
        val hadSentinel = previousText.contains(CHAR)
        val hasSentinel = updatedText.contains(CHAR)
        val clean = strip(updatedText)
        if (hadSentinel && !hasSentinel && clean.isEmpty() && strip(previousText).isEmpty()) {
            return DirectImeAction.Backspace
        }
        val committed = ImeCommitHelper.extractFinalizedCommit(
            text = clean,
            hasComposition = false,
        )
        return if (committed != null) DirectImeAction.Commit(committed) else DirectImeAction.KeepComposing
    }

    /**
     * Keeps the caret anchored strictly after the zero-width sentinel (`TextRange(1)`) whenever
     * visible text is empty and there is no active IME composition, so tapping left of `\u200B`
     * or clearing pre-edit pinyin never strands the cursor at index 0.
     */
    fun normalizeKeepComposing(updated: TextFieldValue): TextFieldValue {
        return if (strip(updated.text).isEmpty() && updated.composition == null) {
            idleValue()
        } else {
            updated
        }
    }
}

internal object StickyKeyboardCoordinator {
    fun keyboardOptionsFor(stickyActive: Boolean): KeyboardOptions {
        return if (stickyActive) {
            KeyboardOptions(
                keyboardType = KeyboardType.Ascii,
                autoCorrectEnabled = false,
                imeAction = ImeAction.Send,
            )
        } else {
            KeyboardOptions(imeAction = ImeAction.Send)
        }
    }

    /**
     * Immediately consumes a single mappable ASCII letter/digit while sticky modifiers are latched,
     * even if a soft keyboard places that single character into a composing pre-edit span.
     */
    fun tryHandleValueChange(
        updatedText: String,
        hasComposition: Boolean,
        stickyTracker: StickyModifierTracker,
    ): Boolean {
        if (!stickyTracker.hasAnyActive()) return false
        val clean = DirectImeSentinel.strip(updatedText)
        if (clean.length == 1) {
            return stickyTracker.tryConsumeAsciiCombo(clean)
        }
        if (!hasComposition && clean.isNotEmpty()) {
            val trimmed = clean.trim()
            if (trimmed.length == 1 && clean.all { it == trimmed[0] || it == ' ' }) {
                return stickyTracker.tryConsumeAsciiCombo(trimmed)
            }
        }
        return false
    }

    fun commitTextOrCombo(
        text: String,
        stickyTracker: StickyModifierTracker,
        keySender: KeyEventSender,
    ) {
        val clean = DirectImeSentinel.strip(text)
        if (clean.isEmpty()) return
        if (stickyTracker.hasAnyActive()) {
            if (clean.length == 1 && stickyTracker.tryConsumeAsciiCombo(clean)) {
                return
            }
            val trimmed = clean.trim()
            if (trimmed.length == 1 && clean.all { it == trimmed[0] || it == ' ' } &&
                stickyTracker.tryConsumeAsciiCombo(trimmed)
            ) {
                return
            }
            stickyTracker.releaseAll()
        }
        for (chunk in ImeCommitHelper.chunkUtf8(clean)) {
            keySender.sendUnicodeText(chunk)
        }
    }

    fun triggerRowShortcut(
        shortcut: ShortcutKey,
        stickyTracker: StickyModifierTracker,
        shortcutTracker: ShortcutPressTracker,
    ) {
        if (shortcut.modifiers == 0.toUByte() && stickyTracker.hasAnyActive()) {
            stickyTracker.tapKeyAndConsume(shortcut.scancode, shortcut.vk)
        } else {
            if (stickyTracker.hasAnyActive()) {
                stickyTracker.releaseAll()
            }
            shortcutTracker.triggerTap(shortcut)
        }
    }
}

private const val VK_BACKSPACE: UShort = 0x08u
private const val SC_BACKSPACE: UShort = 0x000Eu
private const val VK_ENTER: UShort = 0x0Du
private const val SC_ENTER: UShort = 0x001Cu

/**
 * Compact 2-row floating keyboard & sticky-modifier strip (`~88 dp` tall excluding system insets):
 * - Applies safe-area insets **inside** the opaque surface so no gap leaks beneath cutouts/bars.
 * - Uses uniform `36.dp` chip height across Row 1 with `← ↑ ↓ →` grouped in natural catalog order.
 * - Keeps a zero-width sentinel in direct-commit mode so soft-keyboard Backspace reliably forwards
 *   `VK_BACK` to Windows when the visible field is empty.
 */
@Composable
fun FloatingKeyboardBar(
    keySender: KeyEventSender,
    directCommitEnabled: Boolean,
    dockedTop: Boolean = false,
    safeInsets: SafeEdgeInsets = SafeEdgeInsets(),
    sidebarReservedEndDp: Dp = 0.dp,
    onToggleDockPosition: () -> Unit = {},
    onClose: () -> Unit,
    stickyModifierTracker: StickyModifierTracker? = null,
    modifier: Modifier = Modifier,
) {
    val haptic = LocalHapticFeedback.current
    val density = LocalDensity.current
    val lifecycleOwner = LocalLifecycleOwner.current
    val keyboardController = LocalSoftwareKeyboardController.current
    val focusRequester = remember { FocusRequester() }
    val ownedStickyTracker = remember(keySender) { StickyModifierTracker(keySender) }
    val stickyTracker = stickyModifierTracker ?: ownedStickyTracker
    val shortcutTracker = remember(keySender) { ShortcutPressTracker(keySender) }

    val activeMask by stickyTracker.activeMaskFlow.collectAsState()
    val stickyActive = activeMask != 0.toUByte()
    var showFnRow by remember { mutableStateOf(false) }
    var imeField by remember(directCommitEnabled) {
        mutableStateOf(if (directCommitEnabled) DirectImeSentinel.idleValue() else TextFieldValue(""))
    }

    val imeVisible = WindowInsets.ime.getBottom(density) > 0

    LaunchedEffect(Unit) {
        runCatching {
            focusRequester.requestFocus()
            keyboardController?.show()
        }
    }

    DisposableEffect(lifecycleOwner, stickyTracker, shortcutTracker) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE || event == Lifecycle.Event.ON_STOP) {
                stickyTracker.releaseAll()
                shortcutTracker.releaseAll()
            }
        }
        lifecycleOwner.lifecycle.addObserver(observer)
        onDispose {
            lifecycleOwner.lifecycle.removeObserver(observer)
        }
    }

    DisposableEffect(keySender, stickyTracker) {
        onDispose {
            stickyTracker.releaseAll()
            shortcutTracker.releaseAll()
            keyboardController?.hide()
        }
    }

    fun sendTap(scancode: UShort, vk: UShort) {
        if (stickyTracker.hasAnyActive()) {
            stickyTracker.tapKeyAndConsume(scancode, vk)
        } else {
            keySender.sendKeyEvent(scancode, vk, true, 0u)
            keySender.sendKeyEvent(scancode, vk, false, 0u)
        }
    }

    fun commitTextOrCombo(text: String) {
        StickyKeyboardCoordinator.commitTextOrCombo(
            text = text,
            stickyTracker = stickyTracker,
            keySender = keySender,
        )
    }

    fun resetField() {
        imeField = if (directCommitEnabled) DirectImeSentinel.idleValue() else TextFieldValue("")
    }

    val visibleText = if (directCommitEnabled) DirectImeSentinel.strip(imeField.text) else imeField.text
    val endInsetInside = if (sidebarReservedEndDp > 0.dp) 0.dp else safeInsets.end
    val topInsetInside = if (dockedTop) safeInsets.top else 0.dp
    val bottomInsetInside = if (!dockedTop && !imeVisible) safeInsets.bottom else 0.dp

    Surface(
        modifier = modifier
            .fillMaxWidth()
            .then(if (!dockedTop) Modifier.imePadding() else Modifier)
            .testTag("FloatingKeyboardBar")
            .pointerInput(Unit) {
                awaitPointerEventScope {
                    while (true) {
                        val ev = awaitPointerEvent()
                        ev.changes.forEach { it.consume() }
                    }
                }
            },
        color = Color(0xF00F172A),
        tonalElevation = 8.dp,
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .padding(
                    start = safeInsets.start + 8.dp,
                    end = endInsetInside + 8.dp,
                    top = topInsetInside + 6.dp,
                    bottom = bottomInsetInside + 6.dp,
                ),
            verticalArrangement = Arrangement.spacedBy(5.dp),
        ) {
            // Row 1: Uniform 36.dp sticky modifiers + F1-12 toggle + PC shortcuts (← ↑ ↓ → grouped)
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .horizontalScroll(rememberScrollState())
                    .testTag("KeyboardStripRow1"),
                horizontalArrangement = Arrangement.spacedBy(5.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                val activeBits = activeMask.toInt()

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
                        },
                    )
                }

                KeyCapChip(
                    label = if (showFnRow) "Fn▲" else "F1-12",
                    highlighted = showFnRow,
                    highlightColor = Color(0xFF4F46E5),
                    onClick = { showFnRow = !showFnRow },
                )

                ShortcutCatalog.keyboardStripShortcuts.forEach { shortcut ->
                    KeyCapChip(
                        label = shortcut.label,
                        highlighted = false,
                        onClick = {
                            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                            StickyKeyboardCoordinator.triggerRowShortcut(
                                shortcut = shortcut,
                                stickyTracker = stickyTracker,
                                shortcutTracker = shortcutTracker,
                            )
                        },
                    )
                }
            }

            if (showFnRow) {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .horizontalScroll(rememberScrollState()),
                    horizontalArrangement = Arrangement.spacedBy(5.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    ShortcutCatalog.functionKeys.forEach { fk ->
                        KeyCapChip(
                            label = fk.label,
                            highlighted = false,
                            onClick = {
                                haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                sendTap(fk.scancode, fk.vk)
                            },
                        )
                    }
                }
            }

            // Row 2: Compact 36.dp direct IME input + dock toggle + Send + Hide
            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(5.dp),
            ) {
                Box(
                    modifier = Modifier
                        .weight(1f)
                        .height(KEYBOARD_ROW_HEIGHT_DP.dp)
                        .clip(RoundedCornerShape(9.dp))
                        .background(Color(0xFF1E293B))
                        .border(1.dp, Color(0xFF334155), RoundedCornerShape(9.dp))
                        .padding(horizontal = 10.dp)
                        .testTag("KeyboardImeInputBox"),
                    contentAlignment = Alignment.CenterStart,
                ) {
                    if (visibleText.isEmpty()) {
                        Text(
                            text = if (stickyActive) {
                                "组合键已激活：输入字母..."
                            } else {
                                "输入中/英文上屏..."
                            },
                            color = Color(0xFF64748B),
                            fontSize = 12.sp,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                    BasicTextField(
                        value = imeField,
                        onValueChange = { updated ->
                            if (StickyKeyboardCoordinator.tryHandleValueChange(
                                    updatedText = updated.text,
                                    hasComposition = updated.composition != null,
                                    stickyTracker = stickyTracker,
                                )
                            ) {
                                resetField()
                                return@BasicTextField
                            }
                            if (directCommitEnabled) {
                                when (
                                    val action = DirectImeSentinel.processChange(
                                        previousText = imeField.text,
                                        updatedText = updated.text,
                                        hasComposition = updated.composition != null,
                                    )
                                ) {
                                    DirectImeAction.Backspace -> {
                                        sendTap(SC_BACKSPACE, VK_BACKSPACE)
                                        imeField = DirectImeSentinel.idleValue()
                                    }

                                    is DirectImeAction.Commit -> {
                                        commitTextOrCombo(action.text)
                                        imeField = DirectImeSentinel.idleValue()
                                    }

                                    DirectImeAction.KeepComposing -> {
                                        imeField = DirectImeSentinel.normalizeKeepComposing(updated)
                                    }
                                }
                            } else {
                                imeField = updated
                            }
                        },
                        singleLine = true,
                        textStyle = TextStyle(color = Color.White, fontSize = 13.sp),
                        cursorBrush = SolidColor(Color(0xFF60A5FA)),
                        keyboardOptions = StickyKeyboardCoordinator.keyboardOptionsFor(stickyActive),
                        keyboardActions = KeyboardActions(
                            onSend = {
                                if (visibleText.isNotEmpty()) {
                                    commitTextOrCombo(visibleText)
                                    resetField()
                                } else {
                                    sendTap(SC_ENTER, VK_ENTER)
                                }
                            }
                        ),
                        modifier = Modifier
                            .fillMaxWidth()
                            .focusRequester(focusRequester)
                            .onPreviewKeyEvent { keyEvent ->
                                if (keyEvent.type == KeyEventType.KeyDown &&
                                    keyEvent.key == Key.Backspace &&
                                    visibleText.isEmpty()
                                ) {
                                    sendTap(SC_BACKSPACE, VK_BACKSPACE)
                                    if (directCommitEnabled) {
                                        imeField = DirectImeSentinel.idleValue()
                                    }
                                    true
                                } else {
                                    false
                                }
                            },
                    )
                }

                CompactBarButton(
                    background = if (dockedTop) Color(0xFF1D4ED8) else Color(0xFF1E293B),
                    borderColor = if (dockedTop) Color(0xFF93C5FD) else Color(0xFF334155),
                    contentDesc = if (dockedTop) "置底键盘" else "置顶键盘",
                    onClick = {
                        haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                        onToggleDockPosition()
                    },
                ) {
                    Icon(
                        imageVector = if (dockedTop) Icons.Default.VerticalAlignBottom else Icons.Default.VerticalAlignTop,
                        contentDescription = null,
                        tint = Color.White,
                        modifier = Modifier.size(16.dp),
                    )
                }

                CompactBarButton(
                    background = Color(0xFF2563EB),
                    borderColor = Color(0xFF3B82F6),
                    contentDesc = "发送",
                    onClick = {
                        if (visibleText.isNotEmpty()) {
                            commitTextOrCombo(visibleText)
                            resetField()
                        } else {
                            sendTap(SC_ENTER, VK_ENTER)
                        }
                    },
                ) {
                    Icon(
                        imageVector = Icons.AutoMirrored.Filled.Send,
                        contentDescription = null,
                        tint = Color.White,
                        modifier = Modifier.size(15.dp),
                    )
                }

                CompactBarButton(
                    background = Color(0xFF334155),
                    borderColor = Color(0xFF475569),
                    contentDesc = "收起键盘",
                    onClick = {
                        stickyTracker.releaseAll()
                        shortcutTracker.releaseAll()
                        keyboardController?.hide()
                        onClose()
                    },
                ) {
                    Icon(
                        imageVector = Icons.Default.KeyboardHide,
                        contentDescription = null,
                        tint = Color.White,
                        modifier = Modifier.size(17.dp),
                    )
                }
            }
        }
    }
}

@Composable
private fun CompactBarButton(
    background: Color,
    borderColor: Color,
    contentDesc: String,
    onClick: () -> Unit,
    content: @Composable () -> Unit,
) {
    val shape = RoundedCornerShape(9.dp)
    Box(
        modifier = Modifier
            .size(width = 40.dp, height = KEYBOARD_ROW_HEIGHT_DP.dp)
            .clip(shape)
            .background(background)
            .border(1.dp, borderColor, shape)
            .semantics { contentDescription = contentDesc }
            .clickable(onClick = onClick),
        contentAlignment = Alignment.Center,
    ) {
        content()
    }
}

@Composable
private fun KeyCapChip(
    label: String,
    highlighted: Boolean,
    highlightColor: Color = Color(0xFF2563EB),
    onClick: () -> Unit,
) {
    val shape = RoundedCornerShape(8.dp)
    Surface(
        shape = shape,
        color = if (highlighted) highlightColor else Color(0xFF1E293B),
        modifier = Modifier
            .height(KEYBOARD_ROW_HEIGHT_DP.dp)
            .border(
                width = 1.dp,
                color = if (highlighted) Color(0xFF93C5FD) else Color(0xFF334155),
                shape = shape,
            )
            .clickable(onClick = onClick),
    ) {
        Box(
            contentAlignment = Alignment.Center,
            modifier = Modifier.padding(horizontal = 10.dp),
        ) {
            Text(
                text = label,
                color = Color.White,
                fontSize = 12.sp,
                fontWeight = if (highlighted) FontWeight.Bold else FontWeight.Medium,
                maxLines = 1,
                softWrap = false,
            )
        }
    }
}
