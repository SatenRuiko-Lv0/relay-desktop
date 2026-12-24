package com.remotedesktop.client.ui.liquid

import android.view.WindowManager
import androidx.compose.animation.animateColorAsState
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.spring
import androidx.compose.animation.core.tween
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.interaction.InteractionSource
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.interaction.collectIsFocusedAsState
import androidx.compose.foundation.interaction.collectIsPressedAsState
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.defaultMinSize
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.ime
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.union
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.composed
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.drawBehind
import androidx.compose.ui.draw.shadow
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.input.pointer.PointerEventPass
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.PlatformTextStyle
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.VisualTransformation
import androidx.compose.ui.text.style.LineHeightStyle
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.DialogWindowProvider
import com.kyant.capsule.ContinuousCapsule
import com.kyant.capsule.ContinuousRoundedRectangle
import com.remotedesktop.client.ui.icons.GlassIcons
import com.remotedesktop.client.ui.theme.LocalEnableLiquidGlass
import com.remotedesktop.client.ui.theme.appleAccentColor
import com.remotedesktop.client.ui.theme.isInDarkTheme

private val GlassInputShape = ContinuousRoundedRectangle(14.dp)
private val GlassDialogShape = ContinuousRoundedRectangle(28.dp)

/**
 * Cohesive Apple iOS 26 Q-elastic tactile press spring shared across buttons, pills, and cards.
 * When [interactionSource] is omitted, observes pointer down/up passively so `clickable` works untouched.
 */
fun Modifier.liquidPressScale(
    enabled: Boolean = true,
    pressedScale: Float = 0.94f,
    interactionSource: InteractionSource? = null,
): Modifier = composed {
    if (!enabled) return@composed this
    if (interactionSource != null) {
        val pressed by interactionSource.collectIsPressedAsState()
        val scale by animateFloatAsState(
            targetValue = if (pressed) pressedScale else 1f,
            animationSpec = spring(dampingRatio = 0.46f, stiffness = 460f),
            label = "liquidPressScale",
        )
        this.graphicsLayer {
            scaleX = scale
            scaleY = scale
        }
    } else {
        var passivePressed by remember { mutableStateOf(false) }
        val scale by animateFloatAsState(
            targetValue = if (passivePressed) pressedScale else 1f,
            animationSpec = spring(dampingRatio = 0.46f, stiffness = 460f),
            label = "liquidPassivePressScale",
        )
        this
            .pointerInput(enabled) {
                awaitPointerEventScope {
                    while (true) {
                        val downEv = awaitPointerEvent(PointerEventPass.Initial)
                        val down = downEv.changes.firstOrNull { it.pressed } ?: continue
                        passivePressed = true
                        try {
                            while (true) {
                                val ev = awaitPointerEvent(PointerEventPass.Initial)
                                val tracked = ev.changes.firstOrNull { it.id == down.id }
                                if (tracked == null || !tracked.pressed) {
                                    break
                                }
                            }
                        } finally {
                            passivePressed = false
                        }
                    }
                }
            }
            .graphicsLayer {
                scaleX = scale
                scaleY = scale
            }
    }
}

/**
 * Translucent iOS 26 Liquid Glass text input well (`ContinuousRoundedRectangle(14.dp)` +
 * `InnerShadow` + animated focus hairline + optional inline clear icon).
 * Applies caller [modifier] (including layout sizing and `testTag`) directly on [BasicTextField]
 * so Compose semantics (`SetText` / `EditableText`) stay attached cleanly.
 */
@Composable
fun LiquidGlassTextField(
    value: String,
    onValueChange: (String) -> Unit,
    modifier: Modifier = Modifier,
    placeholder: String = "",
    singleLine: Boolean = true,
    maxLines: Int = if (singleLine) 1 else 4,
    visualTransformation: VisualTransformation = VisualTransformation.None,
    keyboardOptions: KeyboardOptions = KeyboardOptions.Default,
    keyboardActions: KeyboardActions = KeyboardActions.Default,
    darkSurface: Boolean = isInDarkTheme(),
    accentColor: Color = appleAccentColor(),
    showClearButton: Boolean = true,
    enabled: Boolean = true,
    textStyle: TextStyle = TextStyle.Default,
) {
    val liquid = LocalEnableLiquidGlass.current
    val interactionSource = remember { MutableInteractionSource() }
    val focused by interactionSource.collectIsFocusedAsState()

    val wellColor = if (darkSurface) {
        Color.White.copy(alpha = if (focused) 0.085f else 0.06f)
    } else {
        Color.Black.copy(alpha = if (focused) 0.055f else 0.04f)
    }
    val borderColor by animateColorAsState(
        targetValue = when {
            focused && darkSurface -> Color.White.copy(alpha = 0.44f)
            focused -> accentColor.copy(alpha = 0.62f)
            darkSurface -> Color.White.copy(alpha = 0.16f)
            else -> Color.Black.copy(alpha = 0.11f)
        },
        animationSpec = tween(160),
        label = "liquidTextFieldBorder",
    )

    val textColor = if (darkSurface) Color.White else Color(0xFF111827)
    val hintColor = if (darkSurface) Color(0xFFA1A1AA) else Color(0xFF636366)
    val mergedStyle = textStyle.merge(
        TextStyle(
            color = textColor,
            fontSize = if (textStyle.fontSize.value > 0f) textStyle.fontSize else 13.5.sp,
        ),
    )

    BasicTextField(
        value = value,
        onValueChange = onValueChange,
        modifier = modifier,
        enabled = enabled,
        singleLine = singleLine,
        maxLines = maxLines,
        textStyle = mergedStyle,
        cursorBrush = SolidColor(if (darkSurface) Color.White else accentColor),
        visualTransformation = visualTransformation,
        keyboardOptions = keyboardOptions,
        keyboardActions = keyboardActions,
        interactionSource = interactionSource,
        decorationBox = { innerTextField ->
            Row(
                modifier = Modifier
                    .defaultMinSize(minHeight = 46.dp)
                    .clip(GlassInputShape)
                    .background(wellColor)
                    .then(
                        if (liquid) {
                            Modifier.innerShadow(shape = GlassInputShape) {
                                InnerShadow(
                                    radius = 2.5.dp,
                                    color = Color.Black.copy(alpha = if (darkSurface) 0.34f else 0.10f),
                                    alpha = 0.72f,
                                )
                            }
                        } else {
                            Modifier
                        }
                    )
                    .border(
                        width = if (focused) 1.1.dp else 0.8.dp,
                        color = borderColor,
                        shape = GlassInputShape,
                    )
                    .padding(horizontal = 13.dp, vertical = 11.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Box(
                    modifier = Modifier.weight(1f),
                    contentAlignment = if (singleLine) Alignment.CenterStart else Alignment.TopStart,
                ) {
                    if (value.isEmpty() && placeholder.isNotEmpty()) {
                        Text(
                            text = placeholder,
                            color = hintColor,
                            fontSize = mergedStyle.fontSize,
                            maxLines = if (singleLine) 1 else 2,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                    innerTextField()
                }
                if (showClearButton && enabled && focused && value.isNotEmpty()) {
                    Box(
                        modifier = Modifier
                            .size(22.dp)
                            .clip(CircleShape)
                            .background(
                                if (darkSurface) Color.White.copy(alpha = 0.14f) else Color.Black.copy(alpha = 0.08f),
                            )
                            .liquidPressScale(pressedScale = 0.88f)
                            .semantics { contentDescription = "清空输入" }
                            .clickable(
                                interactionSource = remember { MutableInteractionSource() },
                                indication = null,
                            ) { onValueChange("") },
                        contentAlignment = Alignment.Center,
                    ) {
                        Icon(
                            imageVector = GlassIcons.Close,
                            contentDescription = null,
                            tint = hintColor,
                            modifier = Modifier.size(12.dp),
                        )
                    }
                }
            }
        },
    )
}

/**
 * Floating iOS 26 neutral clear Liquid Glass modal dialog replacing stock boxy Material 3 `AlertDialog`.
 */
@OptIn(ExperimentalLayoutApi::class)
@Composable
fun LiquidGlassDialog(
    onDismissRequest: () -> Unit,
    title: String,
    modifier: Modifier = Modifier,
    darkSurface: Boolean = true,
    compactTopAligned: Boolean = false,
    maxWidthDp: Dp = 420.dp,
    headerTrailing: (@Composable () -> Unit)? = null,
    confirmButton: @Composable (() -> Unit)? = null,
    dismissButton: @Composable (() -> Unit)? = null,
    content: @Composable ColumnScope.() -> Unit,
) {
    val liquid = LocalEnableLiquidGlass.current
    val fillBrush = remember(darkSurface, liquid) {
        if (!liquid) {
            val solid = if (darkSurface) Color(0xF5141518) else Color(0xF8FFFFFF)
            Brush.verticalGradient(listOf(solid, solid))
        } else if (darkSurface) {
            Brush.verticalGradient(
                0f to Color(0xE016171C),
                0.5f to Color(0xDE101115),
                1f to Color(0xE60B0C0F),
            )
        } else {
            Brush.verticalGradient(
                0f to Color(0xEEFFFFFF),
                1f to Color(0xE4F5F5F7),
            )
        }
    }
    val rimBrush = remember(darkSurface, liquid) {
        if (darkSurface) {
            Brush.linearGradient(
                0f to Color.White.copy(alpha = 0.36f),
                0.45f to Color.White.copy(alpha = 0.10f),
                1f to Color.White.copy(alpha = 0.24f),
            )
        } else {
            Brush.linearGradient(
                0f to Color.White,
                0.5f to Color.White.copy(alpha = 0.60f),
                1f to Color.White.copy(alpha = 0.92f),
            )
        }
    }
    val sheenBrush = remember(darkSurface) {
        Brush.verticalGradient(
            0f to Color.White.copy(alpha = if (darkSurface) 0.11f else 0.45f),
            0.25f to Color.Transparent,
        )
    }

    Dialog(
        onDismissRequest = onDismissRequest,
        properties = DialogProperties(
            usePlatformDefaultWidth = false,
            decorFitsSystemWindows = false,
        ),
    ) {
        val dialogWindow = (LocalView.current.parent as? DialogWindowProvider)?.window
        @Suppress("DEPRECATION")
        SideEffect {
            dialogWindow?.setSoftInputMode(WindowManager.LayoutParams.SOFT_INPUT_ADJUST_RESIZE)
        }
        val imeBottomPx = WindowInsets.ime.getBottom(LocalDensity.current)
        val isCompactHeight = LocalConfiguration.current.screenHeightDp < 500
        val alignTop = compactTopAligned || (isCompactHeight && imeBottomPx > 0)

        Box(
            modifier = Modifier
                .fillMaxSize()
                .background(Color.Black.copy(alpha = if (darkSurface) 0.48f else 0.32f))
                .clickable(
                    interactionSource = remember { MutableInteractionSource() },
                    indication = null,
                    onClick = onDismissRequest,
                )
                .windowInsetsPadding(WindowInsets.safeDrawing.union(WindowInsets.ime))
                .padding(
                    horizontal = if (alignTop) 16.dp else 20.dp,
                    vertical = if (alignTop) 8.dp else 12.dp,
                ),
            contentAlignment = if (alignTop) Alignment.TopCenter else Alignment.Center,
        ) {
            Column(
                modifier = modifier
                    .widthIn(min = 280.dp, max = maxWidthDp)
                    .fillMaxWidth(0.92f)
                    .shadow(
                        elevation = 24.dp,
                        shape = GlassDialogShape,
                        ambientColor = Color.Black.copy(alpha = 0.55f),
                        spotColor = Color.Black.copy(alpha = 0.65f),
                    )
                    .clip(GlassDialogShape)
                    .background(fillBrush)
                    .drawBehind {
                        if (liquid) {
                            drawRect(brush = sheenBrush)
                        }
                    }
                    .then(
                        if (liquid) {
                            Modifier.innerShadow(shape = GlassDialogShape) {
                                InnerShadow(
                                    radius = 3.dp,
                                    color = Color.White.copy(alpha = if (darkSurface) 0.14f else 0.35f),
                                    alpha = 0.55f,
                                )
                            }
                        } else {
                            Modifier
                        }
                    )
                    .border(0.95.dp, rimBrush, GlassDialogShape)
                    .clickable(
                        interactionSource = remember { MutableInteractionSource() },
                        indication = null,
                        onClick = {},
                    )
                    .padding(
                        horizontal = if (compactTopAligned) 16.dp else 20.dp,
                        vertical = if (compactTopAligned) 12.dp else 18.dp,
                    ),
                verticalArrangement = Arrangement.spacedBy(if (compactTopAligned) 8.dp else 12.dp),
            ) {
                if (headerTrailing != null) {
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.SpaceBetween,
                    ) {
                        Text(
                            text = title,
                            color = if (darkSurface) Color.White else Color(0xFF111827),
                            fontSize = if (compactTopAligned) 15.sp else 17.sp,
                            fontWeight = FontWeight.Bold,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                            modifier = Modifier.weight(1f, fill = false),
                        )
                        headerTrailing()
                    }
                } else {
                    Text(
                        text = title,
                        color = if (darkSurface) Color.White else Color(0xFF111827),
                        fontSize = if (compactTopAligned) 15.sp else 17.sp,
                        fontWeight = FontWeight.Bold,
                    )
                }

                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .weight(1f, fill = false)
                        .verticalScroll(rememberScrollState()),
                    verticalArrangement = Arrangement.spacedBy(10.dp),
                    content = content,
                )

                if (dismissButton != null && confirmButton == null) {
                    Box(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(top = 4.dp),
                    ) {
                        dismissButton()
                    }
                } else if (dismissButton != null || confirmButton != null) {
                    FlowRow(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(top = 4.dp),
                        horizontalArrangement = Arrangement.spacedBy(8.dp, Alignment.End),
                        verticalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        dismissButton?.invoke()
                        confirmButton?.invoke()
                    }
                }
            }
        }
    }
}

/**
 * Cohesive Q-elastic Liquid Glass pill action button used inside dialogs and glass sheets.
 */
@Composable
fun LiquidGlassActionButton(
    label: String,
    onClick: () -> Unit,
    modifier: Modifier = Modifier,
    enabled: Boolean = true,
    primary: Boolean = false,
    destructive: Boolean = false,
    darkSurface: Boolean = isInDarkTheme(),
    accentColor: Color = appleAccentColor(),
) {
    val interactionSource = remember { MutableInteractionSource() }
    val bgColor = when {
        !enabled && darkSurface -> Color.White.copy(alpha = 0.04f)
        !enabled -> Color.Black.copy(alpha = 0.03f)
        destructive -> Color(0xFFEF4444).copy(alpha = if (darkSurface) 0.22f else 0.14f)
        primary && darkSurface -> Color.White.copy(alpha = 0.20f)
        primary -> Color.White.copy(alpha = 0.92f)
        darkSurface -> Color.White.copy(alpha = 0.08f)
        else -> Color.Black.copy(alpha = 0.05f)
    }
    val rimColor = when {
        !enabled -> Color.White.copy(alpha = 0.08f)
        destructive -> Color(0xFFF87171).copy(alpha = 0.45f)
        primary && darkSurface -> Color.White.copy(alpha = 0.45f)
        primary -> accentColor.copy(alpha = 0.28f)
        darkSurface -> Color.White.copy(alpha = 0.16f)
        else -> Color.Black.copy(alpha = 0.08f)
    }
    val textColor = when {
        !enabled -> (if (darkSurface) Color.White else Color.Black).copy(alpha = 0.35f)
        destructive -> if (darkSurface) Color(0xFFFCA5A5) else MaterialTheme.colorScheme.error
        primary && darkSurface -> Color.White
        primary -> accentColor
        darkSurface -> Color(0xFFD4D4D8)
        else -> Color(0xFF3F3F46)
    }

    Box(
        modifier = modifier
            .defaultMinSize(minHeight = 40.dp)
            .liquidPressScale(enabled = enabled, interactionSource = interactionSource)
            .clip(ContinuousCapsule)
            .background(bgColor)
            .border(0.8.dp, rimColor, ContinuousCapsule)
            .clickable(
                enabled = enabled,
                role = Role.Button,
                interactionSource = interactionSource,
                indication = null,
                onClick = onClick,
            )
            .padding(horizontal = 16.dp, vertical = 9.dp),
        contentAlignment = Alignment.Center,
    ) {
        Text(
            text = label,
            color = textColor,
            fontSize = 13.sp,
            fontWeight = if (primary || destructive) FontWeight.SemiBold else FontWeight.Medium,
            maxLines = 1,
            textAlign = TextAlign.Center,
            style = TextStyle(
                lineHeight = 16.sp,
                platformStyle = PlatformTextStyle(includeFontPadding = false),
                lineHeightStyle = LineHeightStyle(
                    alignment = LineHeightStyle.Alignment.Center,
                    trim = LineHeightStyle.Trim.Both,
                ),
            ),
        )
    }
}
