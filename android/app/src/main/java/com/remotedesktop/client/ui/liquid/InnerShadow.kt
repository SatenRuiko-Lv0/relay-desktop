// Adapted from Kyant0/AndroidLiquidGlass and KernelSU v3.3.1 (Apache 2.0).

package com.remotedesktop.client.ui.liquid

import androidx.compose.runtime.Immutable
import androidx.compose.runtime.Stable
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.BlendMode
import androidx.compose.ui.graphics.BlurEffect
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Outline
import androidx.compose.ui.graphics.Paint
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.Shape
import androidx.compose.ui.graphics.TileMode
import androidx.compose.ui.graphics.drawOutline
import androidx.compose.ui.graphics.drawscope.ContentDrawScope
import androidx.compose.ui.graphics.drawscope.DrawScope
import androidx.compose.ui.graphics.layer.CompositingStrategy
import androidx.compose.ui.graphics.layer.GraphicsLayer
import androidx.compose.ui.graphics.layer.drawLayer
import androidx.compose.ui.node.DrawModifierNode
import androidx.compose.ui.node.ModifierNodeElement
import androidx.compose.ui.node.invalidateDraw
import androidx.compose.ui.node.requireGraphicsContext
import androidx.compose.ui.platform.InspectorInfo
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.DpOffset
import androidx.compose.ui.unit.LayoutDirection
import androidx.compose.ui.unit.dp
import top.yukonga.miuix.kmp.shader.isRenderEffectSupported

@Immutable
data class InnerShadow(
    val radius: Dp = 24.dp,
    val offset: DpOffset = DpOffset(0.dp, radius),
    val color: Color = Color.Black.copy(alpha = 0.15f),
    val alpha: Float = 1f,
    val blendMode: BlendMode = DrawScope.DefaultBlendMode,
) {
    companion object {
        @Stable
        val Default: InnerShadow = InnerShadow()
    }
}

fun Modifier.innerShadow(
    shape: Shape,
    shadow: () -> InnerShadow?,
): Modifier = this then InnerShadowElement(shape, shadow)

private class InnerShadowElement(
    val shape: Shape,
    val shadow: () -> InnerShadow?,
) : ModifierNodeElement<InnerShadowNode>() {

    override fun create(): InnerShadowNode = InnerShadowNode(shape, shadow)

    override fun update(node: InnerShadowNode) {
        if (node.shape != shape) {
            node.invalidateGeometryCache()
        }
        node.shape = shape
        node.shadow = shadow
        node.invalidateDraw()
    }

    override fun InspectorInfo.inspectableProperties() {
        name = "innerShadow"
        properties["shape"] = shape
        properties["shadow"] = shadow
    }

    override fun equals(other: Any?): Boolean {
        if (this === other) return true
        if (other !is InnerShadowElement) return false
        return shape == other.shape && shadow == other.shadow
    }

    override fun hashCode(): Int = 31 * shape.hashCode() + shadow.hashCode()
}

private class InnerShadowNode(
    var shape: Shape,
    var shadow: () -> InnerShadow?,
) : Modifier.Node(), DrawModifierNode {

    override val shouldAutoInvalidate: Boolean = false

    private var shadowLayer: GraphicsLayer? = null
    private val paint = Paint()
    private val clipPath = Path()
    private var cachedOutline: Outline? = null
    private var cachedSize: Size = Size.Unspecified
    private var cachedLayoutDirection: LayoutDirection? = null
    private var cachedShape: Shape? = null
    private var prevRadius = Float.NaN
    private var prevOffsetX = Float.NaN
    private var prevOffsetY = Float.NaN
    private var prevColor = Color.Unspecified
    private var layerDirty = true

    fun invalidateGeometryCache() {
        cachedOutline = null
        cachedSize = Size.Unspecified
        cachedLayoutDirection = null
        cachedShape = null
        layerDirty = true
    }

    override fun ContentDrawScope.draw() {
        if (size.width <= 0f || size.height <= 0f) {
            drawContent()
            return
        }
        drawContent()

        if (!isRenderEffectSupported()) return
        val current = shadow() ?: return
        if (current.alpha <= 0.001f) return
        val layer = shadowLayer ?: return

        val radius = current.radius.toPx()
        val offsetX = current.offset.x.toPx()
        val offsetY = current.offset.y.toPx()

        val geometryChanged = cachedOutline == null ||
            cachedSize != size ||
            cachedLayoutDirection != layoutDirection ||
            cachedShape != shape
        val outline = if (geometryChanged) {
            shape.createOutline(size, layoutDirection, this).also { created ->
                clipPath.reset()
                when (created) {
                    is Outline.Rectangle -> clipPath.addRect(created.rect)
                    is Outline.Rounded -> clipPath.addRoundRect(created.roundRect)
                    is Outline.Generic -> clipPath.addPath(created.path)
                }
                cachedOutline = created
                cachedSize = size
                cachedLayoutDirection = layoutDirection
                cachedShape = shape
                layerDirty = true
            }
        } else {
            cachedOutline!!
        }

        if (prevRadius != radius) {
            layer.renderEffect = if (radius > 0f) BlurEffect(radius, radius, TileMode.Decal) else null
            prevRadius = radius
            layerDirty = true
        }
        val paramsChanged = prevOffsetX != offsetX ||
            prevOffsetY != offsetY ||
            prevColor != current.color

        layer.alpha = current.alpha
        layer.blendMode = current.blendMode

        if (layerDirty || paramsChanged) {
            paint.color = current.color
            layer.record {
                drawContext.canvas.let { canvas ->
                    canvas.save()
                    canvas.clipPath(clipPath)
                    canvas.drawOutline(outline, paint)
                    canvas.translate(offsetX, offsetY)
                    canvas.drawOutline(outline, ShadowMaskPaint)
                    canvas.translate(-offsetX, -offsetY)
                    canvas.restore()
                }
            }
            prevOffsetX = offsetX
            prevOffsetY = offsetY
            prevColor = current.color
            layerDirty = false
        }

        drawContext.canvas.let { canvas ->
            canvas.save()
            canvas.clipPath(clipPath)
            drawLayer(layer)
            canvas.restore()
        }
    }

    override fun onAttach() {
        invalidateGeometryCache()
        prevRadius = Float.NaN
        prevOffsetX = Float.NaN
        prevOffsetY = Float.NaN
        prevColor = Color.Unspecified
        if (isRenderEffectSupported()) {
            shadowLayer = requireGraphicsContext().createGraphicsLayer().apply {
                compositingStrategy = CompositingStrategy.Offscreen
            }
        }
    }

    override fun onDetach() {
        invalidateGeometryCache()
        prevRadius = Float.NaN
        prevOffsetX = Float.NaN
        prevOffsetY = Float.NaN
        prevColor = Color.Unspecified
        shadowLayer?.let { layer ->
            requireGraphicsContext().releaseGraphicsLayer(layer)
            shadowLayer = null
        }
    }
}

private val ShadowMaskPaint: Paint = Paint().apply {
    blendMode = BlendMode.Clear
}
