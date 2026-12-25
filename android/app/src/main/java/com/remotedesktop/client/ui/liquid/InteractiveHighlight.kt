// Adapted from Kyant0/AndroidLiquidGlass and KernelSU v3.3.1 (Apache 2.0).

package com.remotedesktop.client.ui.liquid

import android.graphics.RuntimeShader
import android.os.Build
import androidx.compose.animation.core.Animatable
import androidx.compose.animation.core.VectorConverter
import androidx.compose.animation.core.VisibilityThreshold
import androidx.compose.animation.core.spring
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.drawWithContent
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.BlendMode
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Outline
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.ShaderBrush
import androidx.compose.ui.graphics.Shape
import androidx.compose.ui.graphics.drawscope.DrawScope
import androidx.compose.ui.graphics.drawscope.clipPath
import androidx.compose.ui.graphics.drawscope.clipRect
import androidx.compose.ui.graphics.toArgb
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.unit.LayoutDirection
import androidx.compose.ui.util.fastCoerceIn
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.launch
import top.yukonga.miuix.kmp.blur.isRuntimeShaderSupported

private const val INTERACTIVE_HIGHLIGHT_AGSL = """
layout(color) uniform half4 color;
uniform float radius;
uniform float2 position;

half4 main(float2 coord) {
    float dist = distance(coord, position);
    float intensity = smoothstep(radius, radius * 0.5, dist);
    return color * intensity;
}
"""

class InteractiveHighlight(
    val animationScope: CoroutineScope,
    val position: (size: Size, offset: Offset) -> Offset = { _, offset -> offset },
    val shape: Shape? = null,
) {
    private val pressProgressAnimationSpec = spring(0.5f, 300f, 0.001f)
    private val positionAnimationSpec = spring(0.5f, 300f, Offset.VisibilityThreshold)

    private val pressProgressAnimation = Animatable(0f, 0.001f)
    private val positionAnimation =
        Animatable(Offset.Zero, Offset.VectorConverter, Offset.VisibilityThreshold)
    private val livePosition = mutableStateOf(Offset.Zero)

    private var startPosition = Offset.Zero
    private var isPositionAnimating by mutableStateOf(false)
    private var pressJob: Job? = null
    private var positionJob: Job? = null

    private val shaderSupported: Boolean =
        Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU && isRuntimeShaderSupported()
    private var shaderAttempted: Boolean = false
    private var shader: RuntimeShader? = null
    private var shaderBrush: ShaderBrush? = null
    private var cachedClipSize: Size = Size.Unspecified
    private var cachedClipLayoutDirection: LayoutDirection? = null
    private var cachedClipOutline: Outline? = null
    private val cachedClipPath = Path()

    private fun ensureShader(): RuntimeShader? {
        if (shaderAttempted) return shader
        shaderAttempted = true
        if (shaderSupported) {
            val compiled = runCatching { RuntimeShader(INTERACTIVE_HIGHLIGHT_AGSL) }.getOrNull()
            shader = compiled
            shaderBrush = compiled?.let(::ShaderBrush)
        }
        return shader
    }

    internal fun onPress(downPosition: Offset) {
        startPosition = downPosition
        livePosition.value = downPosition
        isPositionAnimating = false
        positionJob?.cancel()
        pressJob?.cancel()
        pressJob = animationScope.launch {
            pressProgressAnimation.animateTo(1f, pressProgressAnimationSpec)
        }
    }

    internal fun onMove(currentPosition: Offset) {
        if (!shaderSupported) return
        isPositionAnimating = false
        livePosition.value = currentPosition
    }

    internal fun onRelease() {
        pressJob?.cancel()
        pressJob = animationScope.launch {
            pressProgressAnimation.animateTo(0f, pressProgressAnimationSpec)
        }
        if (shaderSupported) {
            val from = livePosition.value
            val to = startPosition
            positionJob?.cancel()
            if (from != to) {
                isPositionAnimating = true
                positionJob = animationScope.launch {
                    positionAnimation.snapTo(from)
                    positionAnimation.animateTo(to, positionAnimationSpec)
                    livePosition.value = to
                    isPositionAnimating = false
                }
            } else {
                livePosition.value = to
                isPositionAnimating = false
            }
        }
    }

    val modifier: Modifier = Modifier.drawWithContent {
        val progress = pressProgressAnimation.value
        if (progress > 0.001f) {
            val drawHighlight: DrawScope.() -> Unit = {
                drawRect(
                    color = Color.White.copy(alpha = 0.06f * progress),
                    blendMode = BlendMode.Plus,
                )
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                    val activeShader = ensureShader()
                    val activeBrush = shaderBrush
                    if (activeShader != null && activeBrush != null) {
                        val rawPos = if (isPositionAnimating) positionAnimation.value else livePosition.value
                        val p = position(size, rawPos)
                        activeShader.setColorUniform("color", Color.White.copy(alpha = 0.14f * progress).toArgb())
                        activeShader.setFloatUniform("radius", (size.minDimension * 1.2f).coerceAtLeast(1f))
                        activeShader.setFloatUniform(
                            "position",
                            p.x.fastCoerceIn(0f, size.width),
                            p.y.fastCoerceIn(0f, size.height),
                        )
                        drawRect(
                            brush = activeBrush,
                            blendMode = BlendMode.Plus,
                        )
                    }
                }
            }
            val clipShape = shape
            if (clipShape != null) {
                if (cachedClipSize != size || cachedClipLayoutDirection != layoutDirection) {
                    val outline = clipShape.createOutline(size, layoutDirection, this)
                    cachedClipOutline = outline
                    cachedClipSize = size
                    cachedClipLayoutDirection = layoutDirection
                    if (outline is Outline.Rounded) {
                        cachedClipPath.reset()
                        cachedClipPath.addRoundRect(outline.roundRect)
                    }
                }
                when (val outline = cachedClipOutline) {
                    is Outline.Rectangle -> clipRect(
                        left = outline.rect.left,
                        top = outline.rect.top,
                        right = outline.rect.right,
                        bottom = outline.rect.bottom,
                        block = drawHighlight,
                    )
                    is Outline.Rounded -> clipPath(cachedClipPath, block = drawHighlight)
                    is Outline.Generic -> clipPath(outline.path, block = drawHighlight)
                    null -> drawHighlight()
                }
            } else {
                drawHighlight()
            }
        }
        drawContent()
    }

    val gestureModifier: Modifier = Modifier.pointerInput(animationScope) {
        inspectDragGestures(
            onDragStart = { down -> onPress(down.position) },
            onDragEnd = { onRelease() },
            onDragCancel = { onRelease() },
        ) { change, _ ->
            onMove(change.position)
        }
    }
}
