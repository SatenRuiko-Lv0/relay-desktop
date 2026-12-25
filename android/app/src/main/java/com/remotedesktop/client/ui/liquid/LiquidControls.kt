// Adapted from Kyant0/AndroidLiquidGlass and KernelSU v3.3.1 (Apache 2.0),
// enhanced with Apple iOS 26 Clear Liquid Glass optics and Q-elastic boundary tugging physics.

package com.remotedesktop.client.ui.liquid

import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.animateOffsetAsState
import androidx.compose.animation.core.spring
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxScope
import androidx.compose.foundation.layout.size
import androidx.compose.material3.MaterialTheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.State
import androidx.compose.runtime.derivedStateOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.dropShadow
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.TransformOrigin
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.graphics.shadow.Shadow
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.pointer.PointerEventPass
import androidx.compose.ui.input.pointer.changedToUpIgnoreConsumed
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.input.pointer.positionChange
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.onClick
import androidx.compose.ui.semantics.role
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.util.fastCoerceIn
import androidx.compose.ui.util.fastFirstOrNull
import com.kyant.capsule.ContinuousCapsule
import com.remotedesktop.client.ui.theme.LocalEnableBlur
import com.remotedesktop.client.ui.theme.LocalEnableLiquidGlass
import com.remotedesktop.client.ui.theme.isInDarkTheme
import top.yukonga.miuix.kmp.blur.Backdrop
import top.yukonga.miuix.kmp.blur.blur
import top.yukonga.miuix.kmp.blur.drawBackdrop
import top.yukonga.miuix.kmp.blur.isRuntimeShaderSupported
import kotlin.math.abs
import kotlin.math.hypot
import kotlin.math.sign

/**
 * Computes asymptotic rubber-band displacement capped smoothly below [maxDisplacement]
 * for juicy Q-elastic over-boundary tugging without hard clamps.
 */
fun asymptoticRubberBand(delta: Float, maxDisplacement: Float): Float {
    if (delta == 0f || maxDisplacement <= 0f) return 0f
    val a = abs(delta)
    return maxDisplacement * (1f - 1f / (1f + a / (maxDisplacement * 1.95f))) * delta.sign
}

private fun Backdrop.isFlatColorBackdrop(): Boolean = when (this) {
    is ColorBackdrop -> true
    is TransformedBackdrop -> wrapped.isFlatColorBackdrop()
    is CombinedBackdrop -> first.isFlatColorBackdrop() && second.isFlatColorBackdrop()
    else -> false
}

@Composable
internal fun isOpticalLiquidGlassActive(backdrop: Backdrop?): Boolean =
    LocalEnableLiquidGlass.current &&
        LocalEnableBlur.current &&
        isRuntimeShaderSupported() &&
        backdrop != null &&
        !backdrop.isFlatColorBackdrop()

/**
 * Crystal-clear Apple iOS 26 Liquid Glass surface with optional juicy Q-elastic 2D boundary tugging:
 * - Spring-coupled liquid follow while dragging
 * - Opposite-edge TransformOrigin anchoring so pulling past bounds creates elongation & necking
 * - Low-damping (0.34f) Q-elastic jelly rebound on release
 */
@Composable
fun LiquidGlassSurface(
    backdrop: Backdrop?,
    modifier: Modifier = Modifier,
    shape: androidx.compose.foundation.shape.CornerBasedShape = ContinuousCapsule,
    tintColor: Color? = null,
    blurRadius: Dp = 3.dp,
    refractionHeight: Dp = 16.dp,
    refractionAmount: Dp = 22.dp,
    chromaticAberration: Float = 0.18f,
    highlightAlpha: Float = 0.90f,
    shadowRadius: Dp = 14.dp,
    darkSurface: Boolean = isInDarkTheme(),
    interactive: Boolean = false,
    elasticDrag: Boolean = false,
    elasticYieldDownward: Boolean = false,
    maxPullX: Dp = 22.dp,
    maxPullY: Dp = 16.dp,
    contentAlignment: Alignment = Alignment.Center,
    content: @Composable BoxScope.() -> Unit,
) {
    LiquidGlassSurfaceImpl(
        backdrop = backdrop,
        modifier = modifier,
        shape = shape,
        tintColor = tintColor,
        blurRadius = blurRadius,
        refractionHeight = refractionHeight,
        refractionAmount = refractionAmount,
        chromaticAberration = chromaticAberration,
        highlightAlpha = highlightAlpha,
        shadowRadius = shadowRadius,
        darkSurface = darkSurface,
        interactive = interactive,
        elasticDrag = elasticDrag,
        elasticYieldDownward = elasticYieldDownward,
        maxPullX = maxPullX,
        maxPullY = maxPullY,
        externalPullTension = null,
        externalInteractiveHighlight = null,
        attachInteractiveHighlightGesture = true,
        contentAlignment = contentAlignment,
        content = content,
    )
}

@Composable
private fun LiquidGlassSurfaceImpl(
    backdrop: Backdrop?,
    modifier: Modifier,
    shape: androidx.compose.foundation.shape.CornerBasedShape,
    tintColor: Color?,
    blurRadius: Dp,
    refractionHeight: Dp,
    refractionAmount: Dp,
    chromaticAberration: Float,
    highlightAlpha: Float,
    shadowRadius: Dp,
    darkSurface: Boolean,
    interactive: Boolean,
    elasticDrag: Boolean,
    elasticYieldDownward: Boolean,
    maxPullX: Dp,
    maxPullY: Dp,
    externalPullTension: State<Float>?,
    externalInteractiveHighlight: InteractiveHighlight?,
    attachInteractiveHighlightGesture: Boolean,
    contentAlignment: Alignment,
    content: @Composable BoxScope.() -> Unit,
) {
    val liquidEnabled = isOpticalLiquidGlassActive(backdrop)
    val styleGlass = LocalEnableLiquidGlass.current
    val resolvedTint = tintColor ?: if (darkSurface) {
        when {
            liquidEnabled -> Color(0xFF0A0D13).copy(alpha = 0.15f)
            styleGlass -> Color(0xD6141518)
            else -> MaterialTheme.colorScheme.surfaceContainer
        }
    } else {
        when {
            liquidEnabled -> Color.White.copy(alpha = 0.18f)
            styleGlass -> Color(0xE0FFFFFF)
            else -> MaterialTheme.colorScheme.surfaceContainer
        }
    }
    val fresnelSheen = remember(darkSurface) {
        Brush.verticalGradient(
            0f to Color.White.copy(alpha = if (darkSurface) 0.12f else 0.28f),
            0.36f to Color.Transparent,
            1f to Color.White.copy(alpha = if (darkSurface) 0.04f else 0.10f),
        )
    }
    val highlight = if (liquidEnabled) rememberGravityRotatedHighlight(IosClearSpecular, extraDegrees = -45f) else null
    val animationScope = rememberCoroutineScope()
    val density = LocalDensity.current
    val haptic = LocalHapticFeedback.current
    val needsInteractiveHighlight = liquidEnabled && (interactive || elasticDrag)
    val interactiveHighlight = when {
        externalInteractiveHighlight != null -> externalInteractiveHighlight
        needsInteractiveHighlight -> remember(animationScope) { InteractiveHighlight(animationScope) }
        else -> null
    }

    var dragPressed by remember { mutableStateOf(false) }
    var targetRawPull by remember { mutableStateOf(Offset.Zero) }
    val maxPullXPx = with(density) { maxPullX.toPx() }
    val maxPullYPx = with(density) { maxPullY.toPx() }
    val slopPx = with(density) { 10.dp.toPx() }

    val targetRubberOffset = remember(targetRawPull, maxPullXPx, maxPullYPx) {
        Offset(
            x = asymptoticRubberBand(targetRawPull.x, maxPullXPx),
            y = asymptoticRubberBand(targetRawPull.y, maxPullYPx),
        )
    }
    val rubberOffset by animateOffsetAsState(
        targetValue = if (elasticDrag) targetRubberOffset else Offset.Zero,
        animationSpec = if (dragPressed) {
            spring(dampingRatio = 0.54f, stiffness = 540f)
        } else {
            spring(dampingRatio = 0.34f, stiffness = 300f)
        },
        label = "elasticSurfacePull",
    )
    val internalPullTension = remember(maxPullXPx, maxPullYPx) {
        derivedStateOf {
            val nx = if (maxPullXPx > 0f) abs(rubberOffset.x) / maxPullXPx else 0f
            val ny = if (maxPullYPx > 0f) abs(rubberOffset.y) / maxPullYPx else 0f
            hypot(nx, ny).coerceAtMost(1.35f)
        }
    }
    val pullTensionState = externalPullTension ?: internalPullTension
    val elasticPressScale by animateFloatAsState(
        targetValue = if (elasticDrag && dragPressed) 1.06f else 1f,
        animationSpec = spring(dampingRatio = 0.40f, stiffness = 360f),
        label = "elasticSurfaceScale",
    )

    val elasticTransformModifier = if (elasticDrag) {
        Modifier
            .graphicsLayer {
                val rx = rubberOffset.x
                val ry = rubberOffset.y
                val nx = if (maxPullXPx > 0f) (rx / maxPullXPx).fastCoerceIn(-1.2f, 1.2f) else 0f
                val ny = if (maxPullYPx > 0f) (ry / maxPullYPx).fastCoerceIn(-1.2f, 1.2f) else 0f
                transformOrigin = TransformOrigin(
                    pivotFractionX = (0.5f - nx * 0.34f).fastCoerceIn(0.14f, 0.86f),
                    pivotFractionY = (0.5f - ny * 0.34f).fastCoerceIn(0.14f, 0.86f),
                )
                translationX = rx
                translationY = ry
                scaleX = elasticPressScale * (1f + abs(nx) * 0.095f - abs(ny) * 0.045f)
                scaleY = elasticPressScale * (1f + abs(ny) * 0.115f - abs(nx) * 0.045f)
            }
            .pointerInput(Unit) {
                awaitEachGesture {
                    val down = awaitFirstDown(requireUnconsumed = false, pass = PointerEventPass.Initial)
                    dragPressed = true
                    var totalDrag = Offset.Zero
                    var stolen = false
                    var tugTicked = false
                    var pointerId = down.id
                    while (true) {
                        val event = awaitPointerEvent(PointerEventPass.Initial)
                        val change = event.changes.fastFirstOrNull { it.id == pointerId } ?: break
                        if (change.changedToUpIgnoreConsumed()) {
                            val other = event.changes.fastFirstOrNull { it.pressed }
                            if (other == null) {
                                if (stolen) change.consume()
                                break
                            } else {
                                pointerId = other.id
                                continue
                            }
                        }
                        val delta = change.positionChange()
                        if (delta != Offset.Zero) {
                            totalDrag += delta
                            if (!stolen && hypot(totalDrag.x, totalDrag.y) > slopPx) {
                                if (elasticYieldDownward && totalDrag.y > 0f && totalDrag.y >= abs(totalDrag.x) * 0.35f) {
                                    break
                                }
                                stolen = true
                                haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                            }
                            if (stolen) {
                                change.consume()
                                val nextPull = Offset(
                                    x = (targetRawPull.x + delta.x * 1.25f).coerceIn(-440f, 440f),
                                    y = (targetRawPull.y + delta.y * 1.25f).coerceIn(-360f, 360f),
                                )
                                targetRawPull = nextPull
                                if (!tugTicked && maxPullXPx > 0f && maxPullYPx > 0f &&
                                    hypot(nextPull.x / maxPullXPx, nextPull.y / maxPullYPx) > 1.3f
                                ) {
                                    tugTicked = true
                                    haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                }
                            }
                        }
                    }
                    dragPressed = false
                    targetRawPull = Offset.Zero
                }
            }
    } else {
        Modifier
    }

    val effectiveBlur = if (elasticDrag && dragPressed) (blurRadius * 0.60f) else blurRadius
    val glassModifier = if (liquidEnabled && backdrop != null && highlight != null) {
        Modifier
            .dropShadow(
                shape = shape,
                shadow = Shadow(
                    radius = shadowRadius,
                    color = Color.Black,
                    alpha = if (darkSurface) 0.32f else 0.10f,
                ),
            )
            .drawBackdrop(
                backdrop = backdrop,
                shape = { shape },
                effects = {
                    val tension = pullTensionState.value
                    val pad = maxOf((refractionAmount + 8.dp).toPx(), effectiveBlur.toPx() * 2f, 30.dp.toPx())
                    padding = maxOf(padding, pad)
                    vibrancy(brightness = 0f, contrast = 1.07f, saturation = 1.62f)
                    if (effectiveBlur > 0.2.dp) {
                        blur(effectiveBlur.toPx(), effectiveBlur.toPx())
                    }
                    lens(
                        refractionHeight = (refractionHeight + 5.dp * tension).toPx(),
                        refractionAmount = (refractionAmount + 8.dp * tension).toPx(),
                        depthEffect = true,
                        chromaticAberration = chromaticAberration + 0.32f * tension,
                    )
                },
                highlight = {
                    highlight.value.copy(alpha = (highlightAlpha + 0.10f * pullTensionState.value).coerceAtMost(1f))
                },
                onDrawSurface = {
                    drawRect(resolvedTint)
                    drawRect(fresnelSheen)
                },
            )
            .innerShadow(shape = shape) {
                val tension = pullTensionState.value
                InnerShadow(
                    radius = 3.dp + 3.5.dp * tension,
                    color = Color.Black.copy(alpha = if (darkSurface) 0.20f else 0.08f),
                    alpha = 0.45f + 0.48f * tension,
                )
            }
            .then(
                if (interactiveHighlight != null) {
                    Modifier
                        .clip(shape)
                        .then(interactiveHighlight.modifier)
                        .then(
                            if (attachInteractiveHighlightGesture) interactiveHighlight.gestureModifier
                            else Modifier,
                        )
                } else {
                    Modifier
                },
            )
    } else {
        val borderColor = if (darkSurface) {
            Color.White.copy(alpha = if (styleGlass) 0.24f else 0.12f)
        } else {
            if (styleGlass) Color.White.copy(alpha = 0.90f) else Color.Black.copy(alpha = 0.08f)
        }
        Modifier
            .dropShadow(
                shape = shape,
                shadow = Shadow(
                    radius = shadowRadius,
                    color = Color.Black,
                    alpha = if (darkSurface) 0.26f else 0.10f,
                ),
            )
            .clip(shape)
            .background(resolvedTint, shape)
            .border(0.85.dp, borderColor, shape)
    }

    Box(
        modifier = modifier
            .then(elasticTransformModifier)
            .then(glassModifier),
        contentAlignment = contentAlignment,
        content = content,
    )
}

/**
 * Crystal-clear circular Liquid Glass action button with juicy Q-elastic teardrop boundary tugging.
 */
@Composable
fun LiquidGlassIconButton(
    onClick: () -> Unit,
    backdrop: Backdrop?,
    contentDescription: String?,
    modifier: Modifier = Modifier,
    size: Dp = 44.dp,
    darkSurface: Boolean = isInDarkTheme(),
    tintColor: Color? = null,
    content: @Composable BoxScope.() -> Unit,
) {
    val density = LocalDensity.current
    val haptic = LocalHapticFeedback.current
    val latestOnClick by rememberUpdatedState(onClick)
    val animationScope = rememberCoroutineScope()
    val liquidEnabled = isOpticalLiquidGlassActive(backdrop)
    val interactiveHighlight = if (liquidEnabled) {
        remember(animationScope) { InteractiveHighlight(animationScope) }
    } else {
        null
    }

    var pressed by remember { mutableStateOf(false) }
    var targetRawPull by remember { mutableStateOf(Offset.Zero) }
    val maxPullPx = with(density) { 18.dp.toPx() }
    val cancelRadiusPx = with(density) { 54.dp.toPx() }

    val targetRubber = remember(targetRawPull, maxPullPx) {
        Offset(
            x = asymptoticRubberBand(targetRawPull.x, maxPullPx),
            y = asymptoticRubberBand(targetRawPull.y, maxPullPx),
        )
    }
    val rubberOffset by animateOffsetAsState(
        targetValue = targetRubber,
        animationSpec = if (pressed) {
            spring(dampingRatio = 0.54f, stiffness = 560f)
        } else {
            spring(dampingRatio = 0.34f, stiffness = 310f)
        },
        label = "glassButtonPull",
    )
    val pullTensionState = remember(maxPullPx) {
        derivedStateOf {
            if (maxPullPx <= 0f) 0f
            else hypot(rubberOffset.x / maxPullPx, rubberOffset.y / maxPullPx).coerceAtMost(1.35f)
        }
    }

    val pressScale by animateFloatAsState(
        targetValue = if (pressed) 1.16f else 1f,
        animationSpec = spring(dampingRatio = 0.40f, stiffness = 380f),
        label = "glassButtonScale",
    )

    LiquidGlassSurfaceImpl(
        backdrop = backdrop,
        shape = ContinuousCapsule,
        tintColor = tintColor,
        blurRadius = if (pressed) 1.4.dp else 2.8.dp,
        refractionHeight = 14.dp,
        refractionAmount = 20.dp,
        chromaticAberration = if (pressed) 0.42f else 0.18f,
        highlightAlpha = if (pressed) 1.0f else 0.90f,
        shadowRadius = 10.dp,
        darkSurface = darkSurface,
        interactive = true,
        elasticDrag = false,
        elasticYieldDownward = false,
        maxPullX = 22.dp,
        maxPullY = 16.dp,
        externalPullTension = pullTensionState,
        externalInteractiveHighlight = interactiveHighlight,
        attachInteractiveHighlightGesture = false,
        contentAlignment = Alignment.Center,
        modifier = modifier
            .size(size)
            .graphicsLayer {
                val nx = if (maxPullPx > 0f) (rubberOffset.x / maxPullPx).fastCoerceIn(-1.2f, 1.2f) else 0f
                val ny = if (maxPullPx > 0f) (rubberOffset.y / maxPullPx).fastCoerceIn(-1.2f, 1.2f) else 0f
                transformOrigin = TransformOrigin(
                    pivotFractionX = (0.5f - nx * 0.34f).fastCoerceIn(0.14f, 0.86f),
                    pivotFractionY = (0.5f - ny * 0.34f).fastCoerceIn(0.14f, 0.86f),
                )
                translationX = rubberOffset.x
                translationY = rubberOffset.y
                scaleX = pressScale * (1f + abs(nx) * 0.18f - abs(ny) * 0.075f)
                scaleY = pressScale * (1f + abs(ny) * 0.18f - abs(nx) * 0.075f)
            }
            .semantics {
                role = Role.Button
                if (contentDescription != null) {
                    this.contentDescription = contentDescription
                }
                onClick {
                    latestOnClick()
                    true
                }
            }
            .pointerInput(interactiveHighlight) {
                var totalDelta = Offset.Zero
                var tugTicked = false
                inspectDragGestures(
                    consumeDrag = false,
                    onDragStart = { down ->
                        pressed = true
                        totalDelta = Offset.Zero
                        tugTicked = false
                        interactiveHighlight?.onPress(down.position)
                    },
                    onDragEnd = {
                        val shouldClick = hypot(totalDelta.x, totalDelta.y) <= cancelRadiusPx
                        pressed = false
                        targetRawPull = Offset.Zero
                        interactiveHighlight?.onRelease()
                        if (shouldClick) {
                            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                            latestOnClick()
                        }
                    },
                    onDragCancel = {
                        pressed = false
                        targetRawPull = Offset.Zero
                        interactiveHighlight?.onRelease()
                    },
                ) { change, dragAmount ->
                    interactiveHighlight?.onMove(change.position)
                    totalDelta += dragAmount
                    if (dragAmount != Offset.Zero) {
                        val nextPull = Offset(
                            x = (targetRawPull.x + dragAmount.x * 1.25f).coerceIn(-360f, 360f),
                            y = (targetRawPull.y + dragAmount.y * 1.25f).coerceIn(-360f, 360f),
                        )
                        targetRawPull = nextPull
                        if (!tugTicked && maxPullPx > 0f &&
                            hypot(nextPull.x / maxPullPx, nextPull.y / maxPullPx) > 1.3f
                        ) {
                            tugTicked = true
                            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                        }
                    }
                }
            },
        content = content,
    )
}
