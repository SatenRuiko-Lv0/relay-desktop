// Adapted from Kyant0/AndroidLiquidGlass and KernelSU v3.3.1 (Apache 2.0) for Daybreak Liquid Glass.

package com.remotedesktop.client.ui.liquid

import androidx.compose.animation.core.animateOffsetAsState
import androidx.compose.animation.core.spring
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.material3.LocalContentColor
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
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
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.dropShadow
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.TransformOrigin
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.graphics.shadow.Shadow
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.platform.LocalLayoutDirection
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.onClick
import androidx.compose.ui.semantics.role
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.LayoutDirection
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.util.fastCoerceIn
import androidx.compose.ui.util.lerp
import com.kyant.capsule.ContinuousRoundedRectangle
import com.remotedesktop.client.ui.theme.LocalEnableLiquidGlass
import com.remotedesktop.client.ui.theme.appleAccentColor
import com.remotedesktop.client.ui.theme.isInDarkTheme
import top.yukonga.miuix.kmp.blur.Backdrop
import top.yukonga.miuix.kmp.blur.blur
import top.yukonga.miuix.kmp.blur.drawBackdrop
import top.yukonga.miuix.kmp.blur.layerBackdrop
import top.yukonga.miuix.kmp.blur.rememberLayerBackdrop
import kotlin.math.abs
import kotlin.math.hypot
import kotlin.math.roundToInt

private val SegmentedTrackShape = ContinuousRoundedRectangle(15.dp)
private val SegmentedThumbShape = ContinuousRoundedRectangle(12.dp)

/**
 * Apple iOS 26 Liquid Glass Segmented Control powered by [DampedDragAnimation], sliding optical
 * glass lens thumb, horizontal-scroll-safe gestures, and Q-elastic boundary tugging.
 */
@Composable
fun LiquidSegmentedControl(
    options: List<String>,
    selectedIndex: Int,
    onSelect: (Int) -> Unit,
    backdrop: Backdrop?,
    modifier: Modifier = Modifier,
    darkSurface: Boolean = isInDarkTheme(),
    accentColor: Color = appleAccentColor(),
) {
    if (options.isEmpty()) return
    val count = options.size
    val liquidStyle = LocalEnableLiquidGlass.current
    val activeGlass = isOpticalLiquidGlassActive(backdrop)
    val density = LocalDensity.current
    val haptic = LocalHapticFeedback.current
    val isLtr = LocalLayoutDirection.current == LayoutDirection.Ltr
    val animationScope = rememberCoroutineScope()

    val trackBg = if (liquidStyle) {
        if (darkSurface) Color.White.copy(alpha = 0.06f) else Color.Black.copy(alpha = 0.05f)
    } else {
        MaterialTheme.colorScheme.surfaceContainerHigh
    }
    val trackRim = if (darkSurface) Color.White.copy(alpha = 0.14f) else Color.White.copy(alpha = 0.78f)
    val inactiveColor = MaterialTheme.colorScheme.onSurfaceVariant

    val labelsBackdrop = if (activeGlass) rememberLayerBackdrop() else null
    var unboundedTotalWidthPx by remember { mutableFloatStateOf(0f) }
    var slotWidthPx by remember { mutableFloatStateOf(0f) }
    var totalWidthPx by remember { mutableFloatStateOf(0f) }
    var isDragging by remember { mutableStateOf(false) }
    var currentIndex by remember { mutableIntStateOf(selectedIndex.coerceIn(0, count - 1)) }
    var pendingTarget by remember { mutableFloatStateOf(currentIndex.toFloat()) }
    var lastHapticTab by remember { mutableIntStateOf(currentIndex) }
    var targetRawPull by remember { mutableStateOf(Offset.Zero) }

    val latestOnSelect by rememberUpdatedState(onSelect)
    val latestCount by rememberUpdatedState(count)
    val latestIsLtr by rememberUpdatedState(isLtr)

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
            spring(dampingRatio = 0.35f, stiffness = 310f)
        },
        label = "segmentedElasticPull",
    )
    val pullTension by remember(maxPullXPx, maxPullYPx) {
        derivedStateOf {
            val nx = if (maxPullXPx > 0f) abs(rubberOffset.x) / maxPullXPx else 0f
            val ny = if (maxPullYPx > 0f) abs(rubberOffset.y) / maxPullYPx else 0f
            hypot(nx, ny).coerceAtMost(1.25f)
        }
    }

    fun indexAt(positionX: Float): Int {
        if (slotWidthPx <= 0f) return currentIndex
        val padPx = with(density) { 3.5.dp.toPx() }
        val logicalX = if (latestIsLtr) positionX else totalWidthPx - positionX
        return ((logicalX - padPx) / slotWidthPx).toInt().coerceIn(0, latestCount - 1)
    }

    val dampedDragAnimation = remember(animationScope) {
        DampedDragAnimation(
            animationScope = animationScope,
            initialValue = currentIndex.toFloat(),
            valueRange = 0f..(count - 1).coerceAtLeast(1).toFloat(),
            visibilityThreshold = 0.001f,
            initialScale = 1f,
            pressedScale = 1.12f,
            consumeDrag = true,
            requireHorizontalLock = true,
            onTap = { pos ->
                val idx = indexAt(pos.x)
                if (idx != currentIndex) {
                    currentIndex = idx
                    pendingTarget = idx.toFloat()
                    lastHapticTab = idx
                    haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                    latestOnSelect(idx)
                }
                animateToValue(idx.toFloat())
            },
            onDragStarted = { pos ->
                isDragging = true
                val idx = indexAt(pos.x)
                pendingTarget = idx.toFloat()
                lastHapticTab = idx
                updateValue(idx.toFloat())
            },
            onDragStopped = {
                isDragging = false
                val targetIndex = pendingTarget.roundToInt().coerceIn(0, latestCount - 1)
                if (currentIndex != targetIndex) {
                    currentIndex = targetIndex
                    haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                    latestOnSelect(targetIndex)
                }
                pendingTarget = targetIndex.toFloat()
                updateValue(targetIndex.toFloat())
                targetRawPull = Offset.Zero
            },
            onDragCancelled = {
                isDragging = false
                pendingTarget = currentIndex.toFloat()
                updateValue(currentIndex.toFloat())
                targetRawPull = Offset.Zero
            },
            onDrag = { _, _, dragAmount ->
                if (slotWidthPx > 0f && (dragAmount.x != 0f || dragAmount.y != 0f)) {
                    val maxTab = (latestCount - 1).toFloat()
                    val deltaTabs = dragAmount.x / slotWidthPx * if (latestIsLtr) 1f else -1f
                    val unclamped = pendingTarget + deltaTabs
                    val clamped = unclamped.coerceIn(0f, maxTab)
                    val crossedTab = clamped.roundToInt().coerceIn(0, latestCount - 1)
                    if (crossedTab != lastHapticTab) {
                        lastHapticTab = crossedTab
                        haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                    }
                    pendingTarget = clamped
                    updateValue(clamped)

                    val beyondBound = unclamped < 0f || unclamped > maxTab
                    val extraPullX = if (beyondBound) dragAmount.x * 1.25f else dragAmount.x * 0.16f
                    val extraPullY = dragAmount.y * 0.75f
                    targetRawPull = Offset(
                        x = (targetRawPull.x + extraPullX).coerceIn(-300f, 300f),
                        y = (targetRawPull.y + extraPullY).coerceIn(-220f, 220f),
                    )
                }
            },
        )
    }

    SideEffect {
        dampedDragAnimation.valueRange = 0f..(count - 1).coerceAtLeast(1).toFloat()
    }

    LaunchedEffect(selectedIndex, count) {
        val clampedIdx = selectedIndex.coerceIn(0, count - 1)
        if (currentIndex != clampedIdx) {
            currentIndex = clampedIdx
            pendingTarget = clampedIdx.toFloat()
            lastHapticTab = clampedIdx
            dampedDragAnimation.animateToValue(clampedIdx.toFloat())
        }
    }

    fun activateOption(idx: Int) {
        if (idx !in 0 until count) return
        if (currentIndex != idx) {
            currentIndex = idx
            pendingTarget = idx.toFloat()
            lastHapticTab = idx
            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
            latestOnSelect(idx)
        }
        dampedDragAnimation.animateToValue(idx.toFloat())
    }

    val thumbHighlight = if (activeGlass) rememberGravityRotatedHighlight(IosClearSpecular, extraDegrees = 90f) else null
    val combinedBackdrop = if (activeGlass && backdrop != null && labelsBackdrop != null) {
        rememberCombinedBackdrop(backdrop, labelsBackdrop)
    } else {
        null
    }

    BoxWithConstraints(
        modifier = modifier
            .fillMaxWidth()
            .graphicsLayer {
                val rx = rubberOffset.x
                val ry = rubberOffset.y
                val nx = if (maxPullXPx > 0f) (rx / maxPullXPx).fastCoerceIn(-1.1f, 1.1f) else 0f
                val ny = if (maxPullYPx > 0f) (ry / maxPullYPx).fastCoerceIn(-1.1f, 1.1f) else 0f
                transformOrigin = TransformOrigin(
                    pivotFractionX = (0.5f - nx * 0.34f).fastCoerceIn(0.14f, 0.86f),
                    pivotFractionY = 0.5f,
                )
                translationX = rx * 0.35f
                translationY = ry * 0.30f
                scaleX = 1f + abs(nx) * 0.04f
                scaleY = 1f - abs(nx) * 0.04f + abs(ny) * 0.05f
            }
            .clip(SegmentedTrackShape)
            .background(trackBg)
            .border(0.8.dp, trackRim, SegmentedTrackShape),
        contentAlignment = Alignment.CenterStart,
    ) {
        val measuredTotalPx = if (constraints.hasBoundedWidth) {
            constraints.maxWidth.toFloat().coerceAtLeast(0f)
        } else {
            unboundedTotalWidthPx
        }
        val measuredInnerPx = (measuredTotalPx - with(density) { 7.dp.toPx() }).coerceAtLeast(0f)
        val measuredSlotPx = (measuredInnerPx / count).coerceAtLeast(0f)
        SideEffect {
            totalWidthPx = measuredTotalPx
            slotWidthPx = measuredSlotPx
        }
        val activeSlotPx = if (measuredSlotPx > 0f) measuredSlotPx else slotWidthPx
        if (activeSlotPx > 0f) {
            val slotWidthDp = with(density) { activeSlotPx.toDp() }
            if (activeGlass && combinedBackdrop != null && thumbHighlight != null) {
                Box(
                    Modifier
                        .padding(horizontal = 3.5.dp)
                        .graphicsLayer {
                            val progressOffset = dampedDragAnimation.value * activeSlotPx
                            val baseTx = if (isLtr) progressOffset else -progressOffset
                            translationX = baseTx + rubberOffset.x * 0.55f
                            translationY = rubberOffset.y * 0.55f
                        }
                        .dropShadow(
                            shape = SegmentedThumbShape,
                            shadow = Shadow(
                                radius = 6.dp,
                                color = Color.Black,
                                alpha = if (darkSurface) 0.24f else 0.10f,
                            ),
                        )
                        .drawBackdrop(
                            backdrop = combinedBackdrop,
                            shape = { SegmentedThumbShape },
                            effects = {
                                val p = dampedDragAnimation.pressProgress
                                blur(1.4.dp.toPx(), 1.4.dp.toPx())
                                lens(
                                    refractionHeight = lerp(6.dp.toPx(), 10.dp.toPx(), p) + 2.dp.toPx() * pullTension,
                                    refractionAmount = lerp(9.dp.toPx(), 15.dp.toPx(), p) + 4.dp.toPx() * pullTension,
                                    depthEffect = true,
                                    chromaticAberration = lerp(0.14f, 0.42f, p),
                                )
                            },
                            highlight = { thumbHighlight.value.copy(alpha = lerp(0.68f, 1.0f, dampedDragAnimation.pressProgress)) },
                            layerBlock = {
                                scaleX = dampedDragAnimation.scaleX
                                scaleY = dampedDragAnimation.scaleY
                                val v = dampedDragAnimation.velocity / 12f
                                scaleX /= 1f - (v * 0.55f).fastCoerceIn(-0.18f, 0.18f)
                                scaleY *= 1f - (v * 0.20f).fastCoerceIn(-0.18f, 0.18f)
                            },
                            onDrawSurface = {
                                drawRect(
                                    if (darkSurface) Color.White.copy(alpha = 0.16f) else Color.White.copy(alpha = 0.80f),
                                )
                            },
                        )
                        .innerShadow(shape = SegmentedThumbShape) {
                            InnerShadow(
                                radius = 3.dp,
                                color = Color.Black.copy(alpha = if (darkSurface) 0.20f else 0.08f),
                                alpha = 0.55f,
                            )
                        }
                        .width(slotWidthDp)
                        .height(36.dp),
                )
            } else {
                val selectedFill = if (liquidStyle) {
                    if (darkSurface) Color.White.copy(alpha = 0.16f) else Color.White.copy(alpha = 0.92f)
                } else {
                    MaterialTheme.colorScheme.surfaceContainer
                }
                Box(
                    Modifier
                        .padding(horizontal = 3.5.dp)
                        .graphicsLayer {
                            val progressOffset = dampedDragAnimation.value * activeSlotPx
                            val baseTx = if (isLtr) progressOffset else -progressOffset
                            translationX = baseTx + rubberOffset.x * 0.45f
                            translationY = rubberOffset.y * 0.45f
                            scaleX = dampedDragAnimation.scaleX
                            scaleY = dampedDragAnimation.scaleY
                        }
                        .dropShadow(
                            shape = SegmentedThumbShape,
                            shadow = Shadow(
                                radius = if (darkSurface) 4.dp else 6.dp,
                                color = Color.Black,
                                alpha = if (darkSurface) 0.18f else 0.08f,
                            ),
                        )
                        .clip(SegmentedThumbShape)
                        .background(selectedFill)
                        .border(
                            0.8.dp,
                            Color.White.copy(alpha = if (darkSurface) 0.30f else 0.95f),
                            SegmentedThumbShape,
                        )
                        .width(slotWidthDp)
                        .height(36.dp),
                )
            }
        }

        if (activeGlass && labelsBackdrop != null) {
            CompositionLocalProvider(LocalContentColor provides accentColor) {
                Row(
                    Modifier
                        .clearAndSetSemantics {}
                        .alpha(0f)
                        .layerBackdrop(labelsBackdrop)
                        .fillMaxWidth()
                        .padding(3.5.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    options.forEach { label ->
                        Box(
                            modifier = Modifier
                                .weight(1f)
                                .height(36.dp)
                                .padding(horizontal = 4.dp),
                            contentAlignment = Alignment.Center,
                        ) {
                            Text(
                                text = label,
                                color = accentColor,
                                fontSize = 12.5.sp,
                                fontWeight = FontWeight.SemiBold,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                        }
                    }
                }
            }
        }

        Row(
            modifier = Modifier
                .fillMaxWidth()
                .onSizeChanged { size ->
                    val w = size.width.toFloat().coerceAtLeast(0f)
                    if (w != unboundedTotalWidthPx) {
                        unboundedTotalWidthPx = w
                    }
                }
                .selectableGroup()
                .then(dampedDragAnimation.modifier)
                .padding(3.5.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            options.forEachIndexed { idx, label ->
                val isSelected = idx == selectedIndex
                Box(
                    modifier = Modifier
                        .weight(1f)
                        .height(36.dp)
                        .clip(SegmentedThumbShape)
                        .semantics {
                            role = Role.Tab
                            selected = isSelected
                            onClick {
                                activateOption(idx)
                                true
                            }
                        }
                        .padding(horizontal = 4.dp),
                    contentAlignment = Alignment.Center,
                ) {
                    Text(
                        text = label,
                        color = if (isSelected) accentColor else inactiveColor,
                        fontSize = 12.5.sp,
                        fontWeight = if (isSelected) FontWeight.SemiBold else FontWeight.Medium,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
            }
        }
    }
}
