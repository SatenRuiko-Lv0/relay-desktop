// Adapted from Kyant0/AndroidLiquidGlass and KernelSU v3.3.1 (Apache 2.0),
// enhanced with Apple iOS 26 Clear Liquid Glass optics, magnetic detents, and Q-elastic spring rebound.

package com.remotedesktop.client.ui.liquid

import androidx.compose.animation.core.animateDpAsState
import androidx.compose.animation.core.animateOffsetAsState
import androidx.compose.animation.core.spring
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.defaultMinSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.derivedStateOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.drawBehind
import androidx.compose.ui.draw.dropShadow
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.TransformOrigin
import androidx.compose.ui.graphics.drawscope.scale
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.graphics.lerp as lerpColor
import androidx.compose.ui.graphics.shadow.Shadow
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.layout.layout
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.platform.LocalLayoutDirection
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.ProgressBarRangeInfo
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.onClick
import androidx.compose.ui.semantics.progressBarRangeInfo
import androidx.compose.ui.semantics.role
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.setProgress
import androidx.compose.ui.semantics.toggleableState
import androidx.compose.ui.state.ToggleableState
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.LayoutDirection
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.util.fastCoerceIn
import androidx.compose.ui.util.fastRoundToInt
import androidx.compose.ui.util.lerp
import com.kyant.capsule.ContinuousCapsule
import com.remotedesktop.client.ui.theme.appleAccentColor
import com.remotedesktop.client.ui.theme.isInDarkTheme
import kotlinx.coroutines.flow.collectLatest
import top.yukonga.miuix.kmp.blur.Backdrop
import top.yukonga.miuix.kmp.blur.blur
import top.yukonga.miuix.kmp.blur.drawBackdrop
import top.yukonga.miuix.kmp.blur.layerBackdrop
import top.yukonga.miuix.kmp.blur.rememberLayerBackdrop
import kotlin.math.abs
import kotlin.math.hypot
import kotlin.math.roundToInt

private val SliderThumbSheenDarkBrush = Brush.verticalGradient(
    0f to Color.White,
    0.42f to Color.White.copy(alpha = 0.22f),
    1f to Color.White.copy(alpha = 0.64f),
)
private val SliderThumbSheenLightBrush = Brush.verticalGradient(
    0f to Color.White,
    0.42f to Color.White.copy(alpha = 0.20f),
    1f to Color.White.copy(alpha = 0.65f),
)
private val ToggleThumbSheenDarkBrush = Brush.verticalGradient(
    0f to Color.White,
    0.44f to Color.White.copy(alpha = 0.23f),
    1f to Color.White.copy(alpha = 0.60f),
)
private val ToggleThumbSheenLightBrush = Brush.verticalGradient(
    0f to Color.White,
    0.44f to Color.White.copy(alpha = 0.26f),
    1f to Color.White.copy(alpha = 0.64f),
)
private val SteppedThumbSheenDarkBrush = Brush.verticalGradient(
    0f to Color.White,
    0.42f to Color.White.copy(alpha = 0.25f),
    1f to Color.White.copy(alpha = 0.58f),
)
private val SteppedThumbSheenLightBrush = Brush.verticalGradient(
    0f to Color.White,
    0.42f to Color.White.copy(alpha = 0.24f),
    1f to Color.White.copy(alpha = 0.61f),
)
private val FallbackSliderThumbBrush = Brush.verticalGradient(
    listOf(Color.White.copy(alpha = 0.72f), Color.White.copy(alpha = 0.42f)),
)
private val FallbackLightThumbBrush = Brush.verticalGradient(
    listOf(Color.White, Color(0xFFF1F5F9)),
)

/**
 * Authentic iOS 26 Fluid Liquid Glass Slider with Q-elastic boundary tugging and horizontal
 * scroll disambiguation so vertical scrolling inside drawers/lists never collides.
 */
@Composable
fun LiquidSlider(
    value: Float,
    onValueChange: (Float) -> Unit,
    valueRange: ClosedFloatingPointRange<Float>,
    backdrop: Backdrop?,
    modifier: Modifier = Modifier,
    onValueChangeFinished: ((Float) -> Unit)? = null,
    onDragCancel: (() -> Unit)? = null,
    enabled: Boolean = true,
    darkSurface: Boolean = isInDarkTheme(),
    glassFill: Boolean = false,
    accentColor: Color = appleAccentColor(),
    trackColor: Color = if (darkSurface) Color.White.copy(alpha = 0.14f) else Color.Black.copy(alpha = 0.08f),
    contentDescription: String? = null,
) {
    val liquidEnabled = isOpticalLiquidGlassActive(backdrop)
    val trackBackdrop = if (liquidEnabled) rememberLayerBackdrop() else null
    val thumbShape = remember { ContinuousCapsule }
    val thumbHighlight = if (liquidEnabled) rememberGravityRotatedHighlight(IosClearSpecular, extraDegrees = 90f) else null
    val railHighlight = if (liquidEnabled) rememberGravityRotatedHighlight(IosLiquidSpecular, extraDegrees = -45f) else null
    val density = LocalDensity.current
    val haptic = LocalHapticFeedback.current

    val latestValue by rememberUpdatedState(value)
    val latestValueRange by rememberUpdatedState(valueRange)
    val latestEnabled by rememberUpdatedState(enabled)
    val latestOnChange by rememberUpdatedState(onValueChange)
    val latestOnFinished by rememberUpdatedState(onValueChangeFinished)
    val latestOnCancel by rememberUpdatedState(onDragCancel)

    BoxWithConstraints(
        modifier = modifier
            .fillMaxWidth()
            .height(44.dp)
            .graphicsLayer { alpha = if (enabled) 1f else 0.45f }
            .semantics {
                if (contentDescription != null) {
                    this.contentDescription = contentDescription
                }
                val coerced = latestValue.coerceIn(latestValueRange)
                progressBarRangeInfo = ProgressBarRangeInfo(coerced, latestValueRange)
                if (latestEnabled) {
                    setProgress { target ->
                        val next = target.coerceIn(latestValueRange)
                        if (next == latestValue.coerceIn(latestValueRange)) {
                            false
                        } else {
                            latestOnChange(next)
                            latestOnFinished?.invoke(next)
                            true
                        }
                    }
                }
            },
        contentAlignment = Alignment.CenterStart,
    ) {
        val trackWidth = constraints.maxWidth.coerceAtLeast(1)
        val trackHeightPx = with(density) { 44.dp.toPx() }
        val isLtr = LocalLayoutDirection.current == LayoutDirection.Ltr
        val latestTrackWidth by rememberUpdatedState(trackWidth)
        val latestIsLtr by rememberUpdatedState(isLtr)

        val animationScope = rememberCoroutineScope()
        var isDragging by remember { mutableStateOf(false) }
        var dragValue by remember { mutableFloatStateOf(value) }
        var wasAtBound by remember { mutableStateOf(false) }

        var targetRawPull by remember { mutableStateOf(Offset.Zero) }
        val maxPullXPx = with(density) { 20.dp.toPx() }
        val maxPullYPx = with(density) { 14.dp.toPx() }

        val targetRubber = remember(targetRawPull, maxPullXPx, maxPullYPx) {
            Offset(
                x = asymptoticRubberBand(targetRawPull.x, maxPullXPx),
                y = asymptoticRubberBand(targetRawPull.y, maxPullYPx),
            )
        }
        val rubberOffset by animateOffsetAsState(
            targetValue = targetRubber,
            animationSpec = if (isDragging) {
                spring(dampingRatio = 0.56f, stiffness = 560f)
            } else {
                spring(dampingRatio = 0.34f, stiffness = 310f)
            },
            label = "sliderElasticPull",
        )
        val pullTension by remember(maxPullXPx, maxPullYPx) {
            derivedStateOf {
                val nx = if (maxPullXPx > 0f) abs(rubberOffset.x) / maxPullXPx else 0f
                val ny = if (maxPullYPx > 0f) abs(rubberOffset.y) / maxPullYPx else 0f
                hypot(nx, ny).coerceAtMost(1.35f)
            }
        }

        val railHeight by animateDpAsState(
            targetValue = if (isDragging) 11.dp else 6.5.dp,
            animationSpec = spring(dampingRatio = 0.46f, stiffness = 380f),
            label = "liquidSliderRailHeight",
        )

        fun valueAtX(x: Float): Float {
            val range = latestValueRange
            val span = (range.endInclusive - range.start).coerceAtLeast(1e-6f)
            val width = latestTrackWidth.toFloat().coerceAtLeast(1f)
            val ratio = (x / width).coerceIn(0f, 1f)
            return (if (latestIsLtr) range.start + span * ratio else range.endInclusive - span * ratio)
                .coerceIn(range)
        }

        val dampedDragAnimation = remember(animationScope) {
            DampedDragAnimation(
                animationScope = animationScope,
                initialValue = latestValue.coerceIn(latestValueRange),
                valueRange = latestValueRange,
                visibilityThreshold = 0.0005f,
                initialScale = 1f,
                pressedScale = 1.48f,
                consumeDrag = true,
                requireHorizontalLock = true,
                onTap = { pos ->
                    if (!latestEnabled) return@DampedDragAnimation
                    val tapped = valueAtX(pos.x)
                    dragValue = tapped
                    animateToValue(tapped)
                    haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                    latestOnChange(tapped)
                    latestOnFinished?.invoke(tapped)
                },
                onDragStarted = { position ->
                    if (!latestEnabled) return@DampedDragAnimation
                    isDragging = true
                    wasAtBound = false
                    val startVal = valueAtX(position.x)
                    dragValue = startVal
                    updateValue(startVal)
                    latestOnChange(startVal)
                    haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                },
                onDragStopped = {
                    if (!latestEnabled) return@DampedDragAnimation
                    isDragging = false
                    val committed = dragValue.coerceIn(latestValueRange)
                    latestOnChange(committed)
                    latestOnFinished?.invoke(committed)
                    targetRawPull = Offset.Zero
                },
                onDragCancelled = {
                    isDragging = false
                    targetRawPull = Offset.Zero
                    val restored = latestValue.coerceIn(latestValueRange)
                    dragValue = restored
                    updateValue(restored)
                    latestOnCancel?.invoke()
                },
                onDrag = { _, position, _ ->
                    if (!latestEnabled) return@DampedDragAnimation
                    val width = latestTrackWidth.toFloat().coerceAtLeast(1f)
                    val next = valueAtX(position.x)
                    dragValue = next
                    updateValue(next)
                    latestOnChange(next)

                    val overX = when {
                        position.x < 0f -> position.x * 1.35f
                        position.x > width -> (position.x - width) * 1.35f
                        else -> 0f
                    }
                    val overY = (position.y - trackHeightPx * 0.5f) * 0.95f
                    val hitBound = overX != 0f
                    if (hitBound && !wasAtBound) {
                        haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                    }
                    wasAtBound = hitBound
                    targetRawPull = Offset(
                        x = overX.coerceIn(-420f, 420f),
                        y = overY.coerceIn(-300f, 300f),
                    )
                },
            )
        }

        SideEffect {
            dampedDragAnimation.valueRange = valueRange
        }

        LaunchedEffect(dampedDragAnimation) {
            snapshotFlow { latestValue to latestValueRange }
                .collectLatest { (external, range) ->
                    val clamped = external.coerceIn(range)
                    if (!isDragging && clamped != dampedDragAnimation.targetValue) {
                        dragValue = clamped
                        dampedDragAnimation.updateValue(clamped)
                    }
                }
        }

        Box(
            modifier = Modifier
                .fillMaxWidth()
                .height(44.dp)
                .then(if (enabled) dampedDragAnimation.modifier else Modifier),
            contentAlignment = Alignment.CenterStart,
        ) {
            val fillBrush = remember(glassFill, accentColor, darkSurface) {
                if (glassFill) {
                    Brush.horizontalGradient(
                        0f to Color.White.copy(alpha = 0.42f),
                        0.65f to Color.White.copy(alpha = 0.64f),
                        1f to Color.White.copy(alpha = 0.84f),
                    )
                } else {
                    Brush.horizontalGradient(
                        0f to accentColor.copy(alpha = if (darkSurface) 0.48f else 0.44f),
                        0.7f to accentColor.copy(alpha = if (darkSurface) 0.72f else 0.68f),
                        1f to lerpColor(accentColor, Color.White, 0.20f).copy(alpha = 0.84f),
                    )
                }
            }
            val railTopSpecular = remember(glassFill, darkSurface) {
                Brush.verticalGradient(
                    0f to Color.White.copy(alpha = if (glassFill || darkSurface) 0.36f else 0.42f),
                    0.55f to Color.Transparent,
                    1f to Color.Black.copy(alpha = 0.08f),
                )
            }

            Box(
                modifier = Modifier
                    .fillMaxWidth()
                    .graphicsLayer {
                        val nx = if (maxPullXPx > 0f) (rubberOffset.x / maxPullXPx).fastCoerceIn(-1.2f, 1.2f) else 0f
                        val ny = if (maxPullYPx > 0f) (rubberOffset.y / maxPullYPx).fastCoerceIn(-1.2f, 1.2f) else 0f
                        transformOrigin = TransformOrigin(
                            pivotFractionX = when {
                                nx > 0.02f -> 0f
                                nx < -0.02f -> 1f
                                else -> 0.5f
                            },
                            pivotFractionY = 0.5f,
                        )
                        translationX = rubberOffset.x * 0.28f
                        translationY = rubberOffset.y * 0.32f
                        scaleX = 1f + abs(nx) * 0.095f
                        scaleY = 1f - abs(nx) * 0.18f + abs(ny) * 0.06f
                    }
                    .then(if (liquidEnabled && trackBackdrop != null) Modifier.layerBackdrop(trackBackdrop) else Modifier),
                contentAlignment = Alignment.CenterStart,
            ) {
                Box(
                    Modifier
                        .fillMaxWidth()
                        .height(railHeight)
                        .then(
                            if (liquidEnabled && backdrop != null && railHighlight != null) {
                                Modifier.drawBackdrop(
                                    backdrop = backdrop,
                                    shape = { ContinuousCapsule },
                                    effects = {
                                        vibrancy(brightness = 0f, contrast = 1.06f, saturation = 1.50f)
                                        blur(1.8.dp.toPx(), 1.8.dp.toPx())
                                        lens(
                                            refractionHeight = 4.dp.toPx(),
                                            refractionAmount = 7.dp.toPx(),
                                            depthEffect = true,
                                            chromaticAberration = 0f,
                                        )
                                    },
                                    highlight = { railHighlight.value.copy(alpha = if (isDragging) 0.78f else 0.48f) },
                                    onDrawSurface = { drawRect(trackColor) },
                                )
                            } else {
                                Modifier
                                    .clip(ContinuousCapsule)
                                    .background(trackColor)
                            }
                        )
                        .innerShadow(shape = ContinuousCapsule) {
                            InnerShadow(
                                radius = 3.dp,
                                color = Color.Black.copy(alpha = if (darkSurface) 0.30f else 0.14f),
                                alpha = 0.85f,
                            )
                        },
                )

                Box(
                    Modifier
                        .clip(ContinuousCapsule)
                        .background(fillBrush)
                        .background(railTopSpecular)
                        .height(railHeight)
                        .layout { measurable, constraints ->
                            val placeable = measurable.measure(constraints)
                            val w = (constraints.maxWidth * dampedDragAnimation.progress).fastRoundToInt()
                            layout(w.coerceAtLeast(0), placeable.height) {
                                placeable.place(0, 0)
                            }
                        },
                )
            }

            val scaledTrackBackdrop = if (liquidEnabled && trackBackdrop != null) {
                rememberTransformedBackdrop(trackBackdrop) { drawWrapped ->
                    val progress = dampedDragAnimation.pressProgress
                    val sx = lerp(0.90f, 1.0f, progress)
                    val sy = lerp(0.90f, 1.0f, progress)
                    scale(sx, sy) {
                        drawWrapped()
                    }
                }
            } else {
                null
            }
            val combinedThumbBackdrop = if (backdrop != null && scaledTrackBackdrop != null) {
                rememberCombinedBackdrop(backdrop, scaledTrackBackdrop)
            } else {
                null
            }

            val thumbModifier = Modifier.graphicsLayer {
                val baseTx = (-size.width / 2f + trackWidth * dampedDragAnimation.progress)
                    .fastCoerceIn(-size.width / 4f, trackWidth - size.width * 3f / 4f)
                val tx = (if (isLtr) baseTx else -baseTx) + rubberOffset.x
                translationX = tx
                translationY = rubberOffset.y * 0.85f
            }

            if (liquidEnabled && combinedThumbBackdrop != null && thumbHighlight != null) {
                Box(
                    thumbModifier
                        .dropShadow(
                            shape = thumbShape,
                            shadow = Shadow(
                                radius = 9.dp,
                                color = Color.Black,
                                alpha = if (darkSurface) 0.34f else 0.14f,
                            ),
                        )
                        .drawBackdrop(
                            backdrop = combinedThumbBackdrop,
                            shape = { thumbShape },
                            effects = {
                                val progress = dampedDragAnimation.pressProgress
                                val tension = pullTension
                                vibrancy(brightness = 0f, contrast = 1.08f, saturation = 1.65f)
                                val r = lerp(0.7.dp.toPx(), 0f, progress)
                                if (r > 0.25f) blur(r, r)
                                lens(
                                    refractionHeight = lerp(9.dp.toPx(), 14.dp.toPx(), progress) + 4.dp.toPx() * tension,
                                    refractionAmount = lerp(15.dp.toPx(), 23.dp.toPx(), progress) + 7.dp.toPx() * tension,
                                    depthEffect = true,
                                    chromaticAberration = lerp(0.28f, 0.62f, progress) + 0.28f * tension,
                                )
                            },
                            highlight = {
                                thumbHighlight.value.copy(
                                    alpha = (lerp(0.92f, 1.0f, dampedDragAnimation.pressProgress) + 0.08f * pullTension)
                                        .coerceAtMost(1f),
                                )
                            },
                            layerBlock = {
                                val nx = if (maxPullXPx > 0f) abs(rubberOffset.x) / maxPullXPx else 0f
                                val ny = if (maxPullYPx > 0f) abs(rubberOffset.y) / maxPullYPx else 0f
                                scaleX = dampedDragAnimation.scaleX * (1f + nx * 0.22f - ny * 0.09f)
                                scaleY = dampedDragAnimation.scaleY * (1f + ny * 0.20f - nx * 0.09f)
                                val v = dampedDragAnimation.velocity / 10f
                                scaleX /= 1f - (v * 0.75f).fastCoerceIn(-0.24f, 0.24f)
                                scaleY *= 1f - (v * 0.25f).fastCoerceIn(-0.24f, 0.24f)
                            },
                            onDrawSurface = {
                                val p = dampedDragAnimation.pressProgress
                                val sheenBrush = if (darkSurface) SliderThumbSheenDarkBrush else SliderThumbSheenLightBrush
                                val sheenAlpha = lerp(if (darkSurface) 0.22f else 0.34f, 0.08f, p)
                                drawRect(brush = sheenBrush, alpha = sheenAlpha)
                            },
                        )
                        .innerShadow(shape = thumbShape) {
                            val progress = dampedDragAnimation.pressProgress
                            InnerShadow(
                                radius = lerp(3.5f, 7f, progress).dp,
                                color = Color.Black.copy(alpha = if (darkSurface) 0.22f else 0.12f),
                                alpha = lerp(0.55f, 1f, progress),
                            )
                        }
                        .size(38.dp, 22.dp),
                )
            } else {
                val fallbackBorder = Color.White.copy(alpha = if (darkSurface) 0.65f else 0.88f)
                Box(
                    thumbModifier
                        .graphicsLayer {
                            scaleX = dampedDragAnimation.scaleX
                            scaleY = dampedDragAnimation.scaleY
                        }
                        .dropShadow(
                            shape = thumbShape,
                            shadow = Shadow(radius = 5.dp, color = Color.Black, alpha = 0.20f),
                        )
                        .clip(thumbShape)
                        .background(FallbackSliderThumbBrush)
                        .border(1.dp, fallbackBorder, thumbShape)
                        .size(36.dp, 22.dp),
                )
            }
        }
    }
}

/**
 * Crystal-clear iOS 26 Liquid Glass Toggle with Q-elastic boundary tugging, jelly bounce,
 * and horizontal drag disambiguation so vertical LazyColumn swipes never accidentally toggle.
 */
@Composable
fun LiquidToggle(
    checked: Boolean,
    onCheckedChange: (Boolean) -> Unit,
    backdrop: Backdrop?,
    modifier: Modifier = Modifier,
    enabled: Boolean = true,
    darkSurface: Boolean = isInDarkTheme(),
    accentColor: Color = appleAccentColor(),
) {
    val liquidEnabled = isOpticalLiquidGlassActive(backdrop)
    val trackColor = if (darkSurface) {
        Color.White.copy(alpha = 0.15f)
    } else {
        Color(0xFF64748B).copy(alpha = 0.34f)
    }
    val trackBorderColor = if (darkSurface) {
        Color.White.copy(alpha = 0.20f)
    } else {
        Color(0xFF475569).copy(alpha = 0.26f)
    }

    val density = LocalDensity.current
    val haptic = LocalHapticFeedback.current
    val isLtr = LocalLayoutDirection.current == LayoutDirection.Ltr
    val dragWidth = with(density) { 22.dp.toPx() }
    val animationScope = rememberCoroutineScope()
    val latestChecked by rememberUpdatedState(checked)
    val latestEnabled by rememberUpdatedState(enabled)
    val latestOnChange by rememberUpdatedState(onCheckedChange)
    val latestIsLtr by rememberUpdatedState(isLtr)

    var didDrag by remember { mutableStateOf(false) }
    var isHolding by remember { mutableStateOf(false) }
    var fraction by remember { mutableFloatStateOf(if (checked) 1f else 0f) }

    var targetRawPull by remember { mutableStateOf(Offset.Zero) }
    val maxPullXPx = with(density) { 12.dp.toPx() }
    val maxPullYPx = with(density) { 9.dp.toPx() }

    val targetRubber = remember(targetRawPull, maxPullXPx, maxPullYPx) {
        Offset(
            x = asymptoticRubberBand(targetRawPull.x, maxPullXPx),
            y = asymptoticRubberBand(targetRawPull.y, maxPullYPx),
        )
    }
    val rubberOffset by animateOffsetAsState(
        targetValue = targetRubber,
        animationSpec = if (isHolding) {
            spring(dampingRatio = 0.54f, stiffness = 560f)
        } else {
            spring(dampingRatio = 0.34f, stiffness = 310f)
        },
        label = "toggleElasticPull",
    )
    val pullTension by remember(maxPullXPx, maxPullYPx) {
        derivedStateOf {
            val nx = if (maxPullXPx > 0f) abs(rubberOffset.x) / maxPullXPx else 0f
            val ny = if (maxPullYPx > 0f) abs(rubberOffset.y) / maxPullYPx else 0f
            hypot(nx, ny).coerceAtMost(1.35f)
        }
    }

    val dampedDragAnimation = remember(animationScope) {
        DampedDragAnimation(
            animationScope = animationScope,
            initialValue = if (latestChecked) 1f else 0f,
            valueRange = 0f..1f,
            visibilityThreshold = 0.001f,
            initialScale = 1f,
            pressedScale = 1.46f,
            consumeDrag = true,
            requireHorizontalLock = true,
            onTap = {
                isHolding = false
                if (!latestEnabled) return@DampedDragAnimation
                val next = !latestChecked
                fraction = if (next) 1f else 0f
                didDrag = false
                animateToValue(fraction)
                haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                latestOnChange(next)
            },
            onDragStarted = {
                isHolding = true
                didDrag = false
                fraction = if (latestChecked) 1f else 0f
            },
            onDragStopped = {
                isHolding = false
                if (!latestEnabled) return@DampedDragAnimation
                val next = if (didDrag) fraction >= 0.5f else !latestChecked
                val changed = next != latestChecked
                if (changed) {
                    haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                }
                fraction = if (next) 1f else 0f
                didDrag = false
                updateValue(fraction)
                if (changed) {
                    latestOnChange(next)
                }
                targetRawPull = Offset.Zero
            },
            onDragCancelled = {
                isHolding = false
                fraction = if (latestChecked) 1f else 0f
                didDrag = false
                updateValue(fraction)
                targetRawPull = Offset.Zero
            },
            onDrag = { _, _, dragAmount ->
                if (!latestEnabled) return@DampedDragAnimation
                if (!didDrag && abs(dragAmount.x) > 1.5f) {
                    didDrag = true
                }
                val delta = dragAmount.x / dragWidth
                val unclamped = if (latestIsLtr) fraction + delta else fraction - delta
                val clamped = unclamped.fastCoerceIn(0f, 1f)
                fraction = clamped
                updateValue(clamped)

                val pullX = if (unclamped < 0f || unclamped > 1f) dragAmount.x * 1.3f else -targetRawPull.x * 0.28f
                val pullY = dragAmount.y * 1.0f
                targetRawPull = Offset(
                    x = (targetRawPull.x + pullX).coerceIn(-240f, 240f),
                    y = (targetRawPull.y + pullY).coerceIn(-200f, 200f),
                )
            },
        )
    }

    LaunchedEffect(checked) {
        val target = if (checked) 1f else 0f
        if (target != fraction && !didDrag) {
            fraction = target
            dampedDragAnimation.animateToValue(target)
        }
    }

    val trackBackdrop = if (liquidEnabled) rememberLayerBackdrop() else null
    val thumbHighlight = if (liquidEnabled) rememberGravityRotatedHighlight(IosClearSpecular, extraDegrees = 90f) else null
    val scaledTrackBackdrop = if (liquidEnabled && trackBackdrop != null) {
        rememberTransformedBackdrop(trackBackdrop) { drawWrapped ->
            val progress = dampedDragAnimation.pressProgress
            val sx = lerp(0.86f, 0.92f, progress)
            val sy = lerp(0.86f, 0.92f, progress)
            scale(sx, sy) { drawWrapped() }
        }
    } else {
        null
    }
    val combinedBackdrop = if (backdrop != null && scaledTrackBackdrop != null) {
        rememberCombinedBackdrop(backdrop, scaledTrackBackdrop)
    } else {
        null
    }
    val pillShape = remember { ContinuousCapsule }

    Box(
        modifier = modifier
            .graphicsLayer { alpha = if (enabled) 1f else 0.45f }
            .semantics {
                role = Role.Switch
                toggleableState = ToggleableState(latestChecked)
                onClick {
                    if (!latestEnabled) {
                        false
                    } else {
                        val next = !latestChecked
                        fraction = if (next) 1f else 0f
                        dampedDragAnimation.animateToValue(fraction)
                        haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                        latestOnChange(next)
                        true
                    }
                }
            }
            .then(if (enabled) dampedDragAnimation.modifier else Modifier),
        contentAlignment = Alignment.CenterStart,
    ) {
        Box(
            Modifier
                .graphicsLayer {
                    val nx = if (maxPullXPx > 0f) (rubberOffset.x / maxPullXPx).fastCoerceIn(-1.2f, 1.2f) else 0f
                    val ny = if (maxPullYPx > 0f) (rubberOffset.y / maxPullYPx).fastCoerceIn(-1.2f, 1.2f) else 0f
                    transformOrigin = TransformOrigin(
                        pivotFractionX = (0.5f - nx * 0.35f).fastCoerceIn(0.15f, 0.85f),
                        pivotFractionY = 0.5f,
                    )
                    translationX = rubberOffset.x * 0.38f
                    translationY = rubberOffset.y * 0.34f
                    scaleX = 1f + abs(nx) * 0.12f - abs(ny) * 0.05f
                    scaleY = 1f + abs(ny) * 0.10f - abs(nx) * 0.06f
                }
                .then(if (liquidEnabled && trackBackdrop != null) Modifier.layerBackdrop(trackBackdrop) else Modifier)
                .clip(pillShape)
                .drawBehind {
                    drawRect(
                        lerpColor(
                            trackColor,
                            accentColor.copy(alpha = 0.54f),
                            dampedDragAnimation.value.coerceIn(0f, 1f),
                        ),
                    )
                }
                .innerShadow(shape = pillShape) {
                    InnerShadow(
                        radius = 3.dp,
                        color = Color.Black.copy(alpha = if (darkSurface) 0.32f else 0.14f),
                        alpha = 0.80f,
                    )
                }
                .border(0.75.dp, trackBorderColor, pillShape)
                .size(56.dp, 28.dp),
        )

        val thumbPositionModifier = Modifier.graphicsLayer {
            val f = dampedDragAnimation.value.coerceIn(0f, 1f)
            val pad = 2.dp.toPx()
            val baseTx = if (isLtr) lerp(pad, pad + dragWidth, f) else lerp(-pad, -(pad + dragWidth), f)
            translationX = baseTx + rubberOffset.x * 0.90f
            translationY = rubberOffset.y * 0.80f
        }

        if (liquidEnabled && combinedBackdrop != null && thumbHighlight != null) {
            Box(
                thumbPositionModifier
                    .dropShadow(
                        shape = pillShape,
                        shadow = Shadow(radius = 6.dp, color = Color.Black, alpha = if (darkSurface) 0.28f else 0.14f),
                    )
                    .drawBackdrop(
                        backdrop = combinedBackdrop,
                        shape = { pillShape },
                        effects = {
                            val progress = dampedDragAnimation.pressProgress
                            val tension = pullTension
                            vibrancy(brightness = 0f, contrast = 1.08f, saturation = 1.62f)
                            val r = lerp(0.6.dp.toPx(), 0f, progress)
                            if (r > 0.2f) blur(r, r)
                            lens(
                                refractionHeight = lerp(7.dp.toPx(), 11.dp.toPx(), progress) + 3.dp.toPx() * tension,
                                refractionAmount = lerp(12.dp.toPx(), 18.dp.toPx(), progress) + 4.dp.toPx() * tension,
                                depthEffect = true,
                                chromaticAberration = lerp(0.24f, 0.56f, progress) + 0.24f * tension,
                            )
                        },
                        highlight = {
                            thumbHighlight.value.copy(
                                alpha = (lerp(0.92f, 1.0f, dampedDragAnimation.pressProgress) + 0.08f * pullTension)
                                    .coerceAtMost(1f),
                            )
                        },
                        layerBlock = {
                            val nx = if (maxPullXPx > 0f) abs(rubberOffset.x) / maxPullXPx else 0f
                            val ny = if (maxPullYPx > 0f) abs(rubberOffset.y) / maxPullYPx else 0f
                            scaleX = dampedDragAnimation.scaleX * (1f + nx * 0.20f - ny * 0.08f)
                            scaleY = dampedDragAnimation.scaleY * (1f + ny * 0.18f - nx * 0.08f)
                            val v = dampedDragAnimation.velocity / 40f
                            scaleX /= 1f - (v * 0.75f).fastCoerceIn(-0.24f, 0.24f)
                            scaleY *= 1f - (v * 0.25f).fastCoerceIn(-0.24f, 0.24f)
                        },
                        onDrawSurface = {
                            val p = dampedDragAnimation.pressProgress
                            val sheenBrush = if (darkSurface) ToggleThumbSheenDarkBrush else ToggleThumbSheenLightBrush
                            val sheenAlpha = lerp(if (darkSurface) 0.30f else 0.44f, 0.10f, p)
                            drawRect(brush = sheenBrush, alpha = sheenAlpha)
                        },
                    )
                    .innerShadow(shape = pillShape) {
                        val progress = dampedDragAnimation.pressProgress
                        InnerShadow(
                            radius = lerp(2.5f, 5.5f, progress).dp,
                            color = Color.Black.copy(alpha = if (darkSurface) 0.22f else 0.12f),
                            alpha = lerp(0.50f, 1f, progress),
                        )
                    }
                    .size(30.dp, 24.dp),
            )
        } else {
            Box(
                thumbPositionModifier
                    .graphicsLayer {
                        scaleX = dampedDragAnimation.scaleX
                        scaleY = dampedDragAnimation.scaleY
                    }
                    .dropShadow(
                        shape = pillShape,
                        shadow = Shadow(radius = 4.dp, color = Color.Black, alpha = 0.18f),
                    )
                    .clip(pillShape)
                    .background(FallbackLightThumbBrush)
                    .border(0.9.dp, Color.White.copy(alpha = 0.90f), pillShape)
                    .size(30.dp, 24.dp),
            )
        }
    }
}

/**
 * Authentic Apple iOS 26 Discrete Notched Liquid Glass Slider with embedded circular step dots,
 * magnetic detent snapping, horizontal-scroll-safe gestures, and Q-elastic boundary tugging.
 */
@Composable
fun LiquidSteppedSlider(
    steps: List<Int>,
    selectedValue: Int,
    onValueSelected: (Int) -> Unit,
    backdrop: Backdrop?,
    modifier: Modifier = Modifier,
    stepLabel: (Int) -> String = { "$it" },
    enabled: Boolean = true,
    darkSurface: Boolean = isInDarkTheme(),
    accentColor: Color = appleAccentColor(),
    compact: Boolean = false,
    trackTestTag: String? = null,
) {
    if (steps.size < 2) return
    val liquidEnabled = isOpticalLiquidGlassActive(backdrop)
    val trackBackdrop = if (liquidEnabled) rememberLayerBackdrop() else null
    val thumbShape = remember { ContinuousCapsule }
    val thumbHighlight = if (liquidEnabled) rememberGravityRotatedHighlight(IosClearSpecular, extraDegrees = 90f) else null
    val railHighlight = if (liquidEnabled) rememberGravityRotatedHighlight(IosLiquidSpecular, extraDegrees = -45f) else null
    val density = LocalDensity.current
    val haptic = LocalHapticFeedback.current
    val isLtr = LocalLayoutDirection.current == LayoutDirection.Ltr
    val colors = MaterialTheme.colorScheme

    val lastIndex = steps.lastIndex
    val selectedIndex = steps.indexOf(selectedValue).coerceIn(0, lastIndex)
    val latestSteps by rememberUpdatedState(steps)
    val latestSelectedIndex by rememberUpdatedState(selectedIndex)
    val latestEnabled by rememberUpdatedState(enabled)
    val latestOnSelected by rememberUpdatedState(onValueSelected)
    val latestIsLtr by rememberUpdatedState(isLtr)

    val thumbWidthDp = if (compact) 32.dp else 42.dp
    val thumbHeightDp = if (compact) 20.dp else 26.dp
    val sliderBoxHeightDp = if (compact) 32.dp else 44.dp
    val trackPadH = if (compact) 10.dp else 13.dp
    val thumbWidthPx = with(density) { thumbWidthDp.toPx() }
    val edgeInsetPx = thumbWidthPx * 0.5f
    val latestEdgeInsetPx by rememberUpdatedState(edgeInsetPx)
    val sliderCenterYPx = with(density) { sliderBoxHeightDp.toPx() * 0.5f }
    val latestSliderCenterYPx by rememberUpdatedState(sliderCenterYPx)

    Column(
        modifier = modifier
            .fillMaxWidth()
            .graphicsLayer { alpha = if (enabled) 1f else 0.45f },
        verticalArrangement = Arrangement.spacedBy(if (compact) 1.dp else 2.dp),
    ) {
        BoxWithConstraints(
            modifier = Modifier
                .fillMaxWidth()
                .height(sliderBoxHeightDp),
            contentAlignment = Alignment.CenterStart,
        ) {
            val totalWidthPx = constraints.maxWidth.toFloat().coerceAtLeast(thumbWidthPx + 1f)
            val spanPx = (totalWidthPx - thumbWidthPx).coerceAtLeast(1f)
            val latestTotalWidthPx by rememberUpdatedState(totalWidthPx)
            val latestSpanPx by rememberUpdatedState(spanPx)

            val animationScope = rememberCoroutineScope()
            var isDragging by remember { mutableStateOf(false) }
            var currentStepIndex by remember { mutableIntStateOf(selectedIndex) }
            var lastEmittedStepIndex by remember { mutableIntStateOf(selectedIndex) }
            var wasAtBound by remember { mutableStateOf(false) }

            var targetRawPull by remember { mutableStateOf(Offset.Zero) }
            val maxPullXPx = with(density) { 14.dp.toPx() }
            val maxPullYPx = with(density) { 8.dp.toPx() }

            val targetRubber = remember(targetRawPull, maxPullXPx, maxPullYPx) {
                Offset(
                    x = asymptoticRubberBand(targetRawPull.x, maxPullXPx),
                    y = asymptoticRubberBand(targetRawPull.y, maxPullYPx),
                )
            }
            val rubberOffset by animateOffsetAsState(
                targetValue = targetRubber,
                animationSpec = if (isDragging) {
                    spring(dampingRatio = 0.56f, stiffness = 560f)
                } else {
                    spring(dampingRatio = 0.36f, stiffness = 320f)
                },
                label = "steppedElasticPull",
            )
            val pullTension by remember(maxPullXPx, maxPullYPx) {
                derivedStateOf {
                    val nx = if (maxPullXPx > 0f) abs(rubberOffset.x) / maxPullXPx else 0f
                    val ny = if (maxPullYPx > 0f) abs(rubberOffset.y) / maxPullYPx else 0f
                    hypot(nx, ny).coerceAtMost(1.25f)
                }
            }

            val railHeight by animateDpAsState(
                targetValue = if (compact) {
                    if (isDragging) 9.dp else 7.dp
                } else {
                    if (isDragging) 11.dp else 8.5.dp
                },
                animationSpec = spring(dampingRatio = 0.50f, stiffness = 400f),
                label = "steppedRailHeight",
            )

            fun rawStepAtX(x: Float): Float {
                val maxIdx = latestSteps.lastIndex.coerceAtLeast(1).toFloat()
                val rawRatio = ((x - latestEdgeInsetPx) / latestSpanPx).coerceIn(0f, 1f)
                val logicalRatio = if (latestIsLtr) rawRatio else 1f - rawRatio
                return logicalRatio * maxIdx
            }

            fun applyDetentMagnet(rawStep: Float): Float {
                val maxIdx = latestSteps.lastIndex.coerceAtLeast(1)
                val nearest = rawStep.roundToInt().coerceIn(0, maxIdx)
                val delta = rawStep - nearest
                val eased = delta * (0.48f + 0.52f * (abs(delta) * 2f).coerceIn(0f, 1f))
                return (nearest + eased).coerceIn(0f, maxIdx.toFloat())
            }

            val dampedDragAnimation = remember(animationScope) {
                DampedDragAnimation(
                    animationScope = animationScope,
                    initialValue = latestSelectedIndex.toFloat(),
                    valueRange = 0f..lastIndex.toFloat(),
                    visibilityThreshold = 0.001f,
                    initialScale = 1f,
                    pressedScale = 1.44f,
                    consumeDrag = true,
                    requireHorizontalLock = true,
                    onTap = { position ->
                        if (!latestEnabled) return@DampedDragAnimation
                        val nearest = rawStepAtX(position.x).roundToInt().coerceIn(0, latestSteps.lastIndex)
                        if (nearest != currentStepIndex) {
                            currentStepIndex = nearest
                            lastEmittedStepIndex = nearest
                            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                            latestOnSelected(latestSteps[nearest])
                        }
                        animateToValue(nearest.toFloat())
                    },
                    onDragStarted = { position ->
                        if (!latestEnabled) return@DampedDragAnimation
                        isDragging = true
                        wasAtBound = false
                        val raw = rawStepAtX(position.x)
                        val nearest = raw.roundToInt().coerceIn(0, latestSteps.lastIndex)
                        if (nearest != currentStepIndex) {
                            currentStepIndex = nearest
                            lastEmittedStepIndex = nearest
                            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                            latestOnSelected(latestSteps[nearest])
                        } else {
                            lastEmittedStepIndex = currentStepIndex
                        }
                        updateValue(nearest.toFloat())
                    },
                    onDragStopped = {
                        if (!latestEnabled) return@DampedDragAnimation
                        isDragging = false
                        val committed = currentStepIndex.coerceIn(0, latestSteps.lastIndex)
                        animateToValue(committed.toFloat())
                        if (committed != lastEmittedStepIndex) {
                            lastEmittedStepIndex = committed
                            latestOnSelected(latestSteps[committed])
                        }
                        targetRawPull = Offset.Zero
                    },
                    onDragCancelled = {
                        isDragging = false
                        val restored = latestSelectedIndex.coerceIn(0, latestSteps.lastIndex)
                        currentStepIndex = restored
                        lastEmittedStepIndex = restored
                        updateValue(restored.toFloat())
                        targetRawPull = Offset.Zero
                    },
                    onDrag = { _, position, _ ->
                        if (!latestEnabled) return@DampedDragAnimation
                        val raw = rawStepAtX(position.x)
                        val nearest = raw.roundToInt().coerceIn(0, latestSteps.lastIndex)
                        if (nearest != currentStepIndex) {
                            currentStepIndex = nearest
                            lastEmittedStepIndex = nearest
                            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                            latestOnSelected(latestSteps[nearest])
                        }
                        updateValue(applyDetentMagnet(raw))

                        val inset = latestEdgeInsetPx
                        val overX = when {
                            position.x < inset -> (position.x - inset) * 1.15f
                            position.x > latestTotalWidthPx - inset ->
                                (position.x - (latestTotalWidthPx - inset)) * 1.15f
                            else -> 0f
                        }
                        val overY = (position.y - latestSliderCenterYPx) * 0.65f
                        val hitBound = overX != 0f
                        if (hitBound && !wasAtBound) {
                            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                        }
                        wasAtBound = hitBound
                        targetRawPull = Offset(
                            x = overX.coerceIn(-280f, 280f),
                            y = overY.coerceIn(-180f, 180f),
                        )
                    },
                )
            }

            SideEffect {
                dampedDragAnimation.valueRange = 0f..lastIndex.toFloat()
            }

            LaunchedEffect(selectedIndex) {
                if (!isDragging && selectedIndex != currentStepIndex) {
                    currentStepIndex = selectedIndex
                    lastEmittedStepIndex = selectedIndex
                    dampedDragAnimation.animateToValue(selectedIndex.toFloat())
                }
            }

            val trackColor = if (darkSurface) Color.White.copy(alpha = 0.14f) else Color.Black.copy(alpha = 0.085f)
            val tickColor = if (darkSurface) Color.White.copy(alpha = 0.34f) else Color.Black.copy(alpha = 0.22f)

            Box(
                modifier = Modifier
                    .fillMaxWidth()
                    .height(sliderBoxHeightDp)
                    .then(if (trackTestTag != null) Modifier.testTag(trackTestTag) else Modifier)
                    .then(if (enabled) dampedDragAnimation.modifier else Modifier),
                contentAlignment = Alignment.CenterStart,
            ) {
                Box(
                    modifier = Modifier
                        .fillMaxWidth()
                        .height(if (compact) 18.dp else 22.dp)
                        .graphicsLayer {
                            val nx = if (maxPullXPx > 0f) (rubberOffset.x / maxPullXPx).fastCoerceIn(-1.1f, 1.1f) else 0f
                            val ny = if (maxPullYPx > 0f) (rubberOffset.y / maxPullYPx).fastCoerceIn(-1.1f, 1.1f) else 0f
                            transformOrigin = TransformOrigin(
                                pivotFractionX = when {
                                    nx > 0.02f -> 0f
                                    nx < -0.02f -> 1f
                                    else -> 0.5f
                                },
                                pivotFractionY = 0.5f,
                            )
                            translationX = rubberOffset.x * 0.26f
                            translationY = rubberOffset.y * 0.24f
                            scaleX = 1f + abs(nx) * 0.06f
                            scaleY = 1f - abs(nx) * 0.10f + abs(ny) * 0.04f
                        }
                        .then(if (liquidEnabled && trackBackdrop != null) Modifier.layerBackdrop(trackBackdrop) else Modifier),
                    contentAlignment = Alignment.CenterStart,
                ) {
                    Box(
                        Modifier
                            .fillMaxWidth()
                            .padding(horizontal = trackPadH)
                            .height(railHeight)
                            .then(
                                if (liquidEnabled && backdrop != null && railHighlight != null) {
                                    Modifier.drawBackdrop(
                                        backdrop = backdrop,
                                        shape = { ContinuousCapsule },
                                        effects = {
                                            vibrancy(brightness = 0f, contrast = 1.06f, saturation = 1.48f)
                                            blur(1.6.dp.toPx(), 1.6.dp.toPx())
                                            lens(
                                                refractionHeight = 3.5.dp.toPx(),
                                                refractionAmount = 6.dp.toPx(),
                                                depthEffect = true,
                                                chromaticAberration = 0f,
                                            )
                                        },
                                        highlight = { railHighlight.value.copy(alpha = if (isDragging) 0.80f else 0.50f) },
                                        onDrawSurface = { drawRect(trackColor) },
                                    )
                                } else {
                                    Modifier
                                        .clip(ContinuousCapsule)
                                        .background(trackColor)
                                }
                            )
                            .innerShadow(shape = ContinuousCapsule) {
                                InnerShadow(
                                    radius = 2.5.dp,
                                    color = Color.Black.copy(alpha = if (darkSurface) 0.30f else 0.14f),
                                    alpha = 0.82f,
                                )
                            },
                    )

                    steps.forEachIndexed { idx, _ ->
                        val fraction = idx.toFloat() / lastIndex.toFloat()
                        val isActiveDot = idx == currentStepIndex
                        val dotSizeDp = if (compact) {
                            if (isActiveDot) 4.2.dp else 3.4.dp
                        } else {
                            if (isActiveDot) 5.dp else 4.2.dp
                        }
                        val dotSizePx = with(density) { dotSizeDp.toPx() }
                        Box(
                            modifier = Modifier
                                .graphicsLayer {
                                    val centerOffset = edgeInsetPx + fraction * spanPx
                                    translationX = if (isLtr) {
                                        centerOffset - dotSizePx * 0.5f
                                    } else {
                                        -(centerOffset - dotSizePx * 0.5f)
                                    }
                                }
                                .size(dotSizeDp)
                                .clip(CircleShape)
                                .background(
                                    if (isActiveDot) accentColor.copy(alpha = 0.92f)
                                    else tickColor,
                                ),
                        )
                    }
                }

                val scaledTrackBackdrop = if (liquidEnabled && trackBackdrop != null) {
                    rememberTransformedBackdrop(trackBackdrop) { drawWrapped ->
                        val progress = dampedDragAnimation.pressProgress
                        val sx = lerp(0.90f, 1.0f, progress)
                        val sy = lerp(0.90f, 1.0f, progress)
                        scale(sx, sy) { drawWrapped() }
                    }
                } else {
                    null
                }
                val combinedThumbBackdrop = if (backdrop != null && scaledTrackBackdrop != null) {
                    rememberCombinedBackdrop(backdrop, scaledTrackBackdrop)
                } else {
                    null
                }

                val thumbModifier = Modifier.graphicsLayer {
                    val p = dampedDragAnimation.progress.coerceIn(0f, 1f)
                    val baseTx = if (isLtr) p * spanPx else -p * spanPx
                    translationX = baseTx + rubberOffset.x * 0.92f
                    translationY = rubberOffset.y * 0.70f
                }

                if (liquidEnabled && combinedThumbBackdrop != null && thumbHighlight != null) {
                    Box(
                        thumbModifier
                            .dropShadow(
                                shape = thumbShape,
                                shadow = Shadow(
                                    radius = 9.dp,
                                    color = Color.Black,
                                    alpha = if (darkSurface) 0.34f else 0.14f,
                                ),
                            )
                            .drawBackdrop(
                                backdrop = combinedThumbBackdrop,
                                shape = { thumbShape },
                                effects = {
                                    val progress = dampedDragAnimation.pressProgress
                                    val tension = pullTension
                                    vibrancy(brightness = 0f, contrast = 1.08f, saturation = 1.65f)
                                    val r = lerp(0.7.dp.toPx(), 0f, progress)
                                    if (r > 0.25f) blur(r, r)
                                    lens(
                                        refractionHeight = lerp(9.dp.toPx(), 14.dp.toPx(), progress) + 3.5.dp.toPx() * tension,
                                        refractionAmount = lerp(15.dp.toPx(), 23.dp.toPx(), progress) + 6.dp.toPx() * tension,
                                        depthEffect = true,
                                        chromaticAberration = lerp(0.28f, 0.62f, progress) + 0.24f * tension,
                                    )
                                },
                                highlight = {
                                    thumbHighlight.value.copy(
                                        alpha = (lerp(0.92f, 1.0f, dampedDragAnimation.pressProgress) + 0.08f * pullTension)
                                            .coerceAtMost(1f),
                                    )
                                },
                                layerBlock = {
                                    val nx = if (maxPullXPx > 0f) abs(rubberOffset.x) / maxPullXPx else 0f
                                    val ny = if (maxPullYPx > 0f) abs(rubberOffset.y) / maxPullYPx else 0f
                                    scaleX = dampedDragAnimation.scaleX * (1f + nx * 0.16f - ny * 0.06f)
                                    scaleY = dampedDragAnimation.scaleY * (1f + ny * 0.14f - nx * 0.06f)
                                    val v = dampedDragAnimation.velocity / 10f
                                    scaleX /= 1f - (v * 0.55f).fastCoerceIn(-0.18f, 0.18f)
                                    scaleY *= 1f - (v * 0.20f).fastCoerceIn(-0.18f, 0.18f)
                                },
                                onDrawSurface = {
                                    val p = dampedDragAnimation.pressProgress
                                    val sheenBrush = if (darkSurface) SteppedThumbSheenDarkBrush else SteppedThumbSheenLightBrush
                                    val sheenAlpha = lerp(if (darkSurface) 0.24f else 0.36f, 0.08f, p)
                                    drawRect(brush = sheenBrush, alpha = sheenAlpha)
                                },
                            )
                            .innerShadow(shape = thumbShape) {
                                val progress = dampedDragAnimation.pressProgress
                                InnerShadow(
                                    radius = lerp(3.2f, 6.5f, progress).dp,
                                    color = Color.Black.copy(alpha = if (darkSurface) 0.22f else 0.12f),
                                    alpha = lerp(0.55f, 1f, progress),
                                )
                            }
                            .size(thumbWidthDp, thumbHeightDp),
                    )
                } else {
                    val fallbackBorder = Color.White.copy(alpha = if (darkSurface) 0.65f else 0.88f)
                    Box(
                        thumbModifier
                            .graphicsLayer {
                                scaleX = dampedDragAnimation.scaleX
                                scaleY = dampedDragAnimation.scaleY
                            }
                            .dropShadow(
                                shape = thumbShape,
                                shadow = Shadow(radius = 5.dp, color = Color.Black, alpha = 0.20f),
                            )
                            .clip(thumbShape)
                            .background(FallbackLightThumbBrush)
                            .border(1.dp, fallbackBorder, thumbShape)
                            .size(thumbWidthDp, thumbHeightDp),
                    )
                }
            }
        }

        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            steps.forEachIndexed { idx, stepValue ->
                val isSelected = idx == selectedIndex
                Box(
                    modifier = Modifier
                        .defaultMinSize(minWidth = thumbWidthDp, minHeight = 28.dp)
                        .clip(ContinuousCapsule)
                        .clickable(
                            enabled = enabled,
                            interactionSource = remember { MutableInteractionSource() },
                            indication = null,
                        ) {
                            if (stepValue != selectedValue) {
                                haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                onValueSelected(stepValue)
                            }
                        }
                        .padding(horizontal = 4.dp, vertical = 3.dp),
                    contentAlignment = Alignment.Center,
                ) {
                    Text(
                        text = stepLabel(stepValue),
                        color = if (isSelected) accentColor else colors.onSurfaceVariant,
                        fontSize = if (compact) 11.sp else 11.5.sp,
                        fontWeight = if (isSelected) FontWeight.Bold else FontWeight.Medium,
                        style = TextStyle(fontFeatureSettings = "tnum"),
                    )
                }
            }
        }
    }
}
