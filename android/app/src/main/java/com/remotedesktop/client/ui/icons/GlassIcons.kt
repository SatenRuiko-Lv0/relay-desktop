// Adapted from QP-Gallery GlassIcons (Apache 2.0) with cohesive Apple SF-Symbols stroke geometry.

package com.remotedesktop.client.ui.icons

import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.StrokeJoin
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.graphics.vector.path
import androidx.compose.ui.unit.dp

/**
 * Unified Apple SF-Symbols-inspired vector glyphs crafted specifically for Liquid Glass UI:
 * uniform 1.85dp rounded strokes, rounded joins, airy negative space, and crisp optical balance.
 */
object GlassIcons {

    private val strokeBrush = SolidColor(Color.White)
    private const val W = 1.85f

    private inline fun icon(name: String, block: ImageVector.Builder.() -> Unit): ImageVector =
        ImageVector.Builder(
            name = name,
            defaultWidth = 24.dp,
            defaultHeight = 24.dp,
            viewportWidth = 24f,
            viewportHeight = 24f,
        ).apply(block).build()

    // -------------------------------------------------------------------------
    // Navigation & Shell
    // -------------------------------------------------------------------------

    /** Thin-bezel smartphone + home pill (SF Symbols: iphone) for Android hosts. */
    val Smartphone: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("Smartphone") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(8.0f, 3.0f)
                horizontalLineTo(16.0f)
                curveTo(17.2f, 3.0f, 18.0f, 3.8f, 18.0f, 5.0f)
                verticalLineTo(19.0f)
                curveTo(18.0f, 20.2f, 17.2f, 21.0f, 16.0f, 21.0f)
                horizontalLineTo(8.0f)
                curveTo(6.8f, 21.0f, 6.0f, 20.2f, 6.0f, 19.0f)
                verticalLineTo(5.0f)
                curveTo(6.0f, 3.8f, 6.8f, 3.0f, 8.0f, 3.0f)
                close()
                moveTo(10.5f, 18.2f)
                horizontalLineTo(13.5f)
            }
        }
    }

    /** Thin-bezel monitor + clean stand (SF Symbols: display). */
    val Display: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("Display") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(5.5f, 4.5f)
                horizontalLineTo(18.5f)
                curveTo(19.9f, 4.5f, 20.8f, 5.4f, 20.8f, 6.8f)
                verticalLineTo(14.5f)
                curveTo(20.8f, 15.9f, 19.9f, 16.8f, 18.5f, 16.8f)
                horizontalLineTo(5.5f)
                curveTo(4.1f, 16.8f, 3.2f, 15.9f, 3.2f, 14.5f)
                verticalLineTo(6.8f)
                curveTo(3.2f, 5.4f, 4.1f, 4.5f, 5.5f, 4.5f)
                close()
                moveTo(12.0f, 16.8f)
                verticalLineTo(19.8f)
                moveTo(8.4f, 19.8f)
                horizontalLineTo(15.6f)
            }
        }
    }

    /** Layered dual-monitor outline (SF Symbols: display.2) for `屏1/1` & `屏1/2`. */
    val DisplayMulti: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("DisplayMulti") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                // Back monitor outline peeking top-right
                moveTo(8.0f, 4.2f)
                horizontalLineTo(18.6f)
                curveTo(19.8f, 4.2f, 20.6f, 5.0f, 20.6f, 6.2f)
                verticalLineTo(12.6f)
                // Front monitor
                moveTo(5.4f, 7.2f)
                horizontalLineTo(15.8f)
                curveTo(17.0f, 7.2f, 17.8f, 8.0f, 17.8f, 9.2f)
                verticalLineTo(15.4f)
                curveTo(17.8f, 16.6f, 17.0f, 17.4f, 15.8f, 17.4f)
                horizontalLineTo(5.4f)
                curveTo(4.2f, 17.4f, 3.4f, 16.6f, 3.4f, 15.4f)
                verticalLineTo(9.2f)
                curveTo(3.4f, 8.0f, 4.2f, 7.2f, 5.4f, 7.2f)
                close()
                moveTo(10.6f, 17.4f)
                verticalLineTo(19.9f)
                moveTo(7.4f, 19.9f)
                horizontalLineTo(13.8f)
            }
        }
    }

    /** SF Symbols clock.arrow.circlepath. */
    val History: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("History") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(4.5f, 12.0f)
                arcTo(7.5f, 7.5f, 0f, true, true, 6.8f, 17.4f)
                moveTo(4.5f, 7.8f)
                verticalLineTo(12.0f)
                horizontalLineTo(8.5f)
                moveTo(12.0f, 8.2f)
                verticalLineTo(12.2f)
                lineTo(14.8f, 13.8f)
            }
        }
    }

    /** Clean SF Symbols gearshape optically inset inside 24x24 to match Display & History. */
    val Settings: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("Settings") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(14.34f, 12.0f)
                arcTo(2.34f, 2.34f, 0f, true, true, 9.66f, 12.0f)
                arcTo(2.34f, 2.34f, 0f, true, true, 14.34f, 12.0f)
                close()
            }
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                // Uniformly scaled 0.78x around (12, 12) and symmetrized so ink stays within ~3.8..20.2.
                moveTo(17.77f, 14.34f)
                arcTo(1.29f, 1.29f, 0f, false, false, 18.03f, 15.76f)
                lineTo(18.08f, 15.81f)
                arcTo(1.56f, 1.56f, 0f, false, true, 15.87f, 18.01f)
                lineTo(15.82f, 17.97f)
                arcTo(1.29f, 1.29f, 0f, false, false, 14.40f, 17.71f)
                arcTo(1.29f, 1.29f, 0f, false, false, 13.62f, 18.89f)
                verticalLineTo(19.02f)
                arcTo(1.56f, 1.56f, 0f, false, true, 10.50f, 19.02f)
                verticalLineTo(18.95f)
                arcTo(1.29f, 1.29f, 0f, false, false, 9.66f, 17.77f)
                arcTo(1.29f, 1.29f, 0f, false, false, 8.24f, 18.03f)
                lineTo(8.19f, 18.08f)
                arcTo(1.56f, 1.56f, 0f, false, true, 5.99f, 15.87f)
                lineTo(6.03f, 15.82f)
                arcTo(1.29f, 1.29f, 0f, false, false, 6.29f, 14.40f)
                arcTo(1.29f, 1.29f, 0f, false, false, 5.11f, 13.62f)
                horizontalLineTo(4.98f)
                arcTo(1.56f, 1.56f, 0f, false, true, 4.98f, 10.50f)
                horizontalLineTo(5.05f)
                arcTo(1.29f, 1.29f, 0f, false, false, 6.23f, 9.66f)
                arcTo(1.29f, 1.29f, 0f, false, false, 5.97f, 8.24f)
                lineTo(5.92f, 8.19f)
                arcTo(1.56f, 1.56f, 0f, false, true, 8.13f, 5.99f)
                lineTo(8.18f, 6.03f)
                arcTo(1.29f, 1.29f, 0f, false, false, 9.60f, 6.29f)
                horizontalLineTo(9.66f)
                arcTo(1.29f, 1.29f, 0f, false, false, 10.44f, 5.11f)
                verticalLineTo(4.98f)
                arcTo(1.56f, 1.56f, 0f, false, true, 13.56f, 4.98f)
                verticalLineTo(5.05f)
                arcTo(1.29f, 1.29f, 0f, false, false, 14.34f, 6.23f)
                arcTo(1.29f, 1.29f, 0f, false, false, 15.76f, 5.97f)
                lineTo(15.81f, 5.92f)
                arcTo(1.56f, 1.56f, 0f, false, true, 18.01f, 8.13f)
                lineTo(17.97f, 8.18f)
                arcTo(1.29f, 1.29f, 0f, false, false, 17.71f, 9.60f)
                verticalLineTo(9.66f)
                arcTo(1.29f, 1.29f, 0f, false, false, 18.89f, 10.44f)
                horizontalLineTo(19.02f)
                arcTo(1.56f, 1.56f, 0f, false, true, 19.02f, 13.56f)
                horizontalLineTo(18.95f)
                arcTo(1.29f, 1.29f, 0f, false, false, 17.77f, 14.34f)
                close()
            }
        }
    }

    /** Sleek outlined key (SF Symbols: key). */
    val Key: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("Key") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(11.6f, 12.0f)
                arcTo(3.9f, 3.9f, 0f, true, true, 3.8f, 12.0f)
                arcTo(3.9f, 3.9f, 0f, true, true, 11.6f, 12.0f)
                close()
                moveTo(11.6f, 12.0f)
                horizontalLineTo(20.2f)
                moveTo(16.6f, 12.0f)
                verticalLineTo(15.2f)
                moveTo(19.6f, 12.0f)
                verticalLineTo(14.5f)
            }
        }
    }

    /** Outlined clipboard with top clip (SF Symbols: doc.on.clipboard). */
    val ClipboardPaste: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("ClipboardPaste") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(9.0f, 4.8f)
                horizontalLineTo(6.8f)
                curveTo(5.6f, 4.8f, 4.8f, 5.6f, 4.8f, 6.8f)
                verticalLineTo(18.2f)
                curveTo(4.8f, 19.4f, 5.6f, 20.2f, 6.8f, 20.2f)
                horizontalLineTo(17.2f)
                curveTo(18.4f, 20.2f, 19.2f, 19.4f, 19.2f, 18.2f)
                verticalLineTo(6.8f)
                curveTo(19.2f, 5.6f, 18.4f, 4.8f, 17.2f, 4.8f)
                horizontalLineTo(15.0f)
                moveTo(9.6f, 3.6f)
                horizontalLineTo(14.4f)
                curveTo(15.0f, 3.6f, 15.4f, 4.0f, 15.4f, 4.6f)
                verticalLineTo(5.8f)
                curveTo(15.4f, 6.4f, 15.0f, 6.8f, 14.4f, 6.8f)
                horizontalLineTo(9.6f)
                curveTo(9.0f, 6.8f, 8.6f, 6.4f, 8.6f, 5.8f)
                verticalLineTo(4.6f)
                curveTo(8.6f, 4.0f, 9.0f, 3.6f, 9.6f, 3.6f)
                close()
                moveTo(8.5f, 11.4f)
                horizontalLineTo(15.5f)
                moveTo(8.5f, 15.2f)
                horizontalLineTo(13.5f)
            }
        }
    }

    /** SF Symbols arrow.clockwise. */
    val Refresh: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("Refresh") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(19.4f, 12.0f)
                arcTo(7.4f, 7.4f, 0f, true, true, 17.2f, 6.8f)
                moveTo(17.5f, 4.0f)
                verticalLineTo(7.3f)
                horizontalLineTo(14.2f)
            }
        }
    }

    /** Clean outlined play triangle with soft rounded vertex balance (SF Symbols: play). */
    val Play: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("Play") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(7.4f, 5.8f)
                curveTo(7.4f, 5.1f, 8.2f, 4.7f, 8.8f, 5.1f)
                lineTo(18.0f, 11.2f)
                curveTo(18.6f, 11.6f, 18.6f, 12.4f, 18.0f, 12.8f)
                lineTo(8.8f, 18.9f)
                curveTo(8.2f, 19.3f, 7.4f, 18.9f, 7.4f, 18.2f)
                close()
            }
        }
    }

    /** SF Symbols trash. */
    val Trash: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("Trash") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(4.5f, 6.8f)
                horizontalLineTo(19.5f)
                moveTo(9.2f, 6.8f)
                verticalLineTo(5.0f)
                curveTo(9.2f, 4.3f, 9.8f, 3.8f, 10.5f, 3.8f)
                horizontalLineTo(13.5f)
                curveTo(14.2f, 3.8f, 14.8f, 4.3f, 14.8f, 5.0f)
                verticalLineTo(6.8f)
                moveTo(6.5f, 6.8f)
                lineTo(7.4f, 18.2f)
                curveTo(7.5f, 19.3f, 8.4f, 20.2f, 9.5f, 20.2f)
                horizontalLineTo(14.5f)
                curveTo(15.6f, 20.2f, 16.5f, 19.3f, 16.6f, 18.2f)
                lineTo(17.5f, 6.8f)
                moveTo(10.2f, 10.8f)
                verticalLineTo(16.2f)
                moveTo(13.8f, 10.8f)
                verticalLineTo(16.2f)
            }
        }
    }

    /** SF Symbols xmark. */
    val Close: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("Close") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = 2.0f,
                strokeLineCap = StrokeCap.Round,
            ) {
                moveTo(6.5f, 6.5f)
                lineTo(17.5f, 17.5f)
                moveTo(17.5f, 6.5f)
                lineTo(6.5f, 17.5f)
            }
        }
    }

    /** SF Symbols plus. */
    val Plus: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("Plus") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = 2.0f,
                strokeLineCap = StrokeCap.Round,
            ) {
                moveTo(12.0f, 5.2f)
                verticalLineTo(18.8f)
                moveTo(5.2f, 12.0f)
                horizontalLineTo(18.8f)
            }
        }
    }

    /** SF Symbols checkmark. */
    val Check: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("Check") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = 2.0f,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(5.5f, 12.5f)
                lineTo(9.8f, 16.8f)
                lineTo(18.5f, 7.5f)
            }
        }
    }

    /** SF Symbols checkmark.circle (airy outline circle + checkmark). */
    val CheckCircle: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("CheckCircle") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(20.2f, 12.0f)
                arcTo(8.2f, 8.2f, 0f, true, true, 3.8f, 12.0f)
                arcTo(8.2f, 8.2f, 0f, true, true, 20.2f, 12.0f)
                close()
                moveTo(8.4f, 12.2f)
                lineTo(10.9f, 14.7f)
                lineTo(15.8f, 9.5f)
            }
        }
    }

    /** SF Symbols circle (airy outline ring). */
    val CircleOutline: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("CircleOutline") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
            ) {
                moveTo(20.2f, 12.0f)
                arcTo(8.2f, 8.2f, 0f, true, true, 3.8f, 12.0f)
                arcTo(8.2f, 8.2f, 0f, true, true, 20.2f, 12.0f)
                close()
            }
        }
    }

    val ChevronLeft: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("ChevronLeft") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = 2.0f,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(14.5f, 6.2f)
                lineTo(8.5f, 12.0f)
                lineTo(14.5f, 17.8f)
            }
        }
    }

    val ChevronRight: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("ChevronRight") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = 2.0f,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(9.5f, 6.5f)
                lineTo(15.0f, 12.0f)
                lineTo(9.5f, 17.5f)
            }
        }
    }

    /** Airy outlined shield (SF Symbols: shield) for GeoIP firewall. */
    val Shield: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("Shield") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(12.0f, 3.8f)
                lineTo(18.6f, 6.4f)
                verticalLineTo(11.6f)
                curveTo(18.6f, 15.8f, 15.8f, 19.0f, 12.0f, 20.4f)
                curveTo(8.2f, 19.0f, 5.4f, 15.8f, 5.4f, 11.6f)
                verticalLineTo(6.4f)
                close()
            }
        }
    }

    /** Concentric signal arcs for P2P / Direct network path (SF Symbols: wifi / antenna). */
    val NetworkDirect: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("NetworkDirect") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
            ) {
                moveTo(4.5f, 9.8f)
                curveTo(8.7f, 5.8f, 15.3f, 5.8f, 19.5f, 9.8f)
                moveTo(7.4f, 13.0f)
                curveTo(10.0f, 10.4f, 14.0f, 10.4f, 16.6f, 13.0f)
            }
            path(fill = strokeBrush) {
                moveTo(13.4f, 17.2f)
                arcTo(1.4f, 1.4f, 0f, true, true, 10.6f, 17.2f)
                arcTo(1.4f, 1.4f, 0f, true, true, 13.4f, 17.2f)
                close()
            }
        }
    }

    /** SF Symbols link. */
    val Link: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("Link") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(10.2f, 13.8f)
                lineTo(13.8f, 10.2f)
                moveTo(9.0f, 15.0f)
                lineTo(7.2f, 16.8f)
                curveTo(5.8f, 18.2f, 5.8f, 18.2f, 7.2f, 19.6f)
                curveTo(8.6f, 21.0f, 8.6f, 21.0f, 10.0f, 19.6f)
                lineTo(11.8f, 17.8f)
                moveTo(15.0f, 9.0f)
                lineTo(16.8f, 7.2f)
                curveTo(18.2f, 5.8f, 18.2f, 5.8f, 16.8f, 4.4f)
                curveTo(15.4f, 3.0f, 15.4f, 3.0f, 14.0f, 4.4f)
                lineTo(12.2f, 6.2f)
            }
        }
    }

    // -------------------------------------------------------------------------
    // Settings & Liquid Glass Feature Icons
    // -------------------------------------------------------------------------

    /** Crisp stroked droplet (SF Symbols: drop). */
    val LiquidDrop: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("LiquidDrop") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(12.0f, 3.6f)
                curveTo(12.0f, 3.6f, 6.0f, 10.2f, 6.0f, 14.4f)
                arcTo(6.0f, 6.0f, 0f, true, false, 18.0f, 14.4f)
                curveTo(18.0f, 10.2f, 12.0f, 3.6f, 12.0f, 3.6f)
                close()
                moveTo(9.2f, 14.6f)
                arcTo(2.8f, 2.8f, 0f, false, false, 11.4f, 17.2f)
            }
        }
    }

    /** Airy layered translucency rings for Blur setting. */
    val BlurLayers: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("BlurLayers") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
            ) {
                moveTo(15.5f, 10.0f)
                arcTo(5.5f, 5.5f, 0f, true, true, 4.5f, 10.0f)
                arcTo(5.5f, 5.5f, 0f, true, true, 15.5f, 10.0f)
                close()
                moveTo(19.5f, 14.0f)
                arcTo(5.5f, 5.5f, 0f, true, true, 8.5f, 14.0f)
                arcTo(5.5f, 5.5f, 0f, true, true, 19.5f, 14.0f)
                close()
            }
        }
    }

    /** Floating dock capsule icon. */
    val FloatingDock: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("FloatingDock") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(6.0f, 4.5f)
                horizontalLineTo(18.0f)
                curveTo(19.4f, 4.5f, 20.5f, 5.6f, 20.5f, 7.0f)
                verticalLineTo(17.0f)
                curveTo(20.5f, 18.4f, 19.4f, 19.5f, 18.0f, 19.5f)
                horizontalLineTo(6.0f)
                curveTo(4.6f, 19.5f, 3.5f, 18.4f, 3.5f, 17.0f)
                verticalLineTo(7.0f)
                curveTo(3.5f, 5.6f, 4.6f, 4.5f, 6.0f, 4.5f)
                close()
                moveTo(8.5f, 15.2f)
                horizontalLineTo(15.5f)
            }
        }
    }

    /** SF Symbols sparkles. */
    val Sparkles: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("Sparkles") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = 1.75f,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(12.0f, 3.5f)
                lineTo(13.8f, 9.2f)
                lineTo(19.5f, 11.0f)
                lineTo(13.8f, 12.8f)
                lineTo(12.0f, 18.5f)
                lineTo(10.2f, 12.8f)
                lineTo(4.5f, 11.0f)
                lineTo(10.2f, 9.2f)
                close()
                moveTo(18.2f, 15.8f)
                lineTo(18.9f, 17.8f)
                lineTo(20.9f, 18.5f)
                lineTo(18.9f, 19.2f)
                lineTo(18.2f, 21.2f)
                lineTo(17.5f, 19.2f)
                lineTo(15.5f, 18.5f)
                lineTo(17.5f, 17.8f)
                close()
            }
        }
    }

    /** Clean rotated landscape frame + curved rotation arc. */
    val ScreenRotate: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("ScreenRotate") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                // Landscape rounded frame
                moveTo(6.2f, 7.6f)
                horizontalLineTo(17.8f)
                curveTo(19.0f, 7.6f, 19.8f, 8.4f, 19.8f, 9.6f)
                verticalLineTo(15.6f)
                curveTo(19.8f, 16.8f, 19.0f, 17.6f, 17.8f, 17.6f)
                horizontalLineTo(6.2f)
                curveTo(5.0f, 17.6f, 4.2f, 16.8f, 4.2f, 15.6f)
                verticalLineTo(9.6f)
                curveTo(4.2f, 8.4f, 5.0f, 7.6f, 6.2f, 7.6f)
                close()
                // Subtle top rotation arrow
                moveTo(8.5f, 4.6f)
                curveTo(10.6f, 3.6f, 13.4f, 3.6f, 15.5f, 4.6f)
                moveTo(13.6f, 3.2f)
                lineTo(15.8f, 4.8f)
                lineTo(13.6f, 5.8f)
            }
        }
    }

    /** SF Symbols gauge (network telemetry). */
    val Gauge: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("Gauge") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(5.6f, 17.4f)
                arcTo(8.2f, 8.2f, 0f, true, true, 18.4f, 17.4f)
                moveTo(12.0f, 13.6f)
                lineTo(15.8f, 9.8f)
            }
            path(fill = strokeBrush) {
                moveTo(13.2f, 14.0f)
                arcTo(1.2f, 1.2f, 0f, true, true, 10.8f, 14.0f)
                arcTo(1.2f, 1.2f, 0f, true, true, 13.2f, 14.0f)
                close()
            }
        }
    }

    /** Clean Apple Magic-Mouse-style rounded capsule outline with tiny vertical scroll pill inside. */
    val Mouse: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("Mouse") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(12.0f, 3.8f)
                curveTo(15.2f, 3.8f, 17.4f, 5.9f, 17.4f, 9.2f)
                verticalLineTo(14.8f)
                curveTo(17.4f, 18.1f, 15.2f, 20.2f, 12.0f, 20.2f)
                curveTo(8.8f, 20.2f, 6.6f, 18.1f, 6.6f, 14.8f)
                verticalLineTo(9.2f)
                curveTo(6.6f, 5.9f, 8.8f, 3.8f, 12.0f, 3.8f)
                close()
                moveTo(12.0f, 7.6f)
                verticalLineTo(10.6f)
            }
        }
    }

    // -------------------------------------------------------------------------
    // Remote Desktop Sidebar, Drawer & Quick Shortcuts
    // -------------------------------------------------------------------------

    /** SF Symbols slider.horizontal.3 with hollow circular knobs for 操作. */
    val Sliders: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("Sliders") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
            ) {
                // Row 1 (knob at x = 8.5)
                moveTo(4.0f, 6.5f); horizontalLineTo(6.7f)
                moveTo(10.3f, 6.5f); horizontalLineTo(20.0f)
                moveTo(10.3f, 6.5f)
                arcTo(1.8f, 1.8f, 0f, true, true, 6.7f, 6.5f)
                arcTo(1.8f, 1.8f, 0f, true, true, 10.3f, 6.5f)
                // Row 2 (knob at x = 15.5)
                moveTo(4.0f, 12.0f); horizontalLineTo(13.7f)
                moveTo(17.3f, 12.0f); horizontalLineTo(20.0f)
                moveTo(17.3f, 12.0f)
                arcTo(1.8f, 1.8f, 0f, true, true, 13.7f, 12.0f)
                arcTo(1.8f, 1.8f, 0f, true, true, 17.3f, 12.0f)
                // Row 3 (knob at x = 10.5)
                moveTo(4.0f, 17.5f); horizontalLineTo(8.7f)
                moveTo(12.3f, 17.5f); horizontalLineTo(20.0f)
                moveTo(12.3f, 17.5f)
                arcTo(1.8f, 1.8f, 0f, true, true, 8.7f, 17.5f)
                arcTo(1.8f, 1.8f, 0f, true, true, 12.3f, 17.5f)
            }
        }
    }

    /** Airy rounded keyboard outline with refined keycaps for 键盘. */
    val Keyboard: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("Keyboard") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(5.2f, 5.8f)
                horizontalLineTo(18.8f)
                curveTo(20.0f, 5.8f, 20.8f, 6.6f, 20.8f, 7.8f)
                verticalLineTo(16.2f)
                curveTo(20.8f, 17.4f, 20.0f, 18.2f, 18.8f, 18.2f)
                horizontalLineTo(5.2f)
                curveTo(4.0f, 18.2f, 3.2f, 17.4f, 3.2f, 16.2f)
                verticalLineTo(7.8f)
                curveTo(3.2f, 6.6f, 4.0f, 5.8f, 5.2f, 5.8f)
                close()
                // Spacebar
                moveTo(8.2f, 15.0f)
                horizontalLineTo(15.8f)
            }
            for (x in listOf(6.8f, 10.2f, 13.8f, 17.2f)) {
                path(fill = strokeBrush) {
                    moveTo(x + 0.9f, 9.6f)
                    arcTo(0.9f, 0.9f, 0f, true, true, x - 0.9f, 9.6f)
                    arcTo(0.9f, 0.9f, 0f, true, true, x + 0.9f, 9.6f)
                    close()
                }
            }
            for (x in listOf(8.2f, 12.0f, 15.8f)) {
                path(fill = strokeBrush) {
                    moveTo(x + 0.9f, 12.3f)
                    arcTo(0.9f, 0.9f, 0f, true, true, x - 0.9f, 12.3f)
                    arcTo(0.9f, 0.9f, 0f, true, true, x + 0.9f, 12.3f)
                    close()
                }
            }
        }
    }

    /** Sleek thin macwindow / show-desktop outline for 桌面. */
    val Desktop: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("Desktop") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(5.4f, 4.8f)
                horizontalLineTo(18.6f)
                curveTo(19.9f, 4.8f, 20.8f, 5.7f, 20.8f, 7.0f)
                verticalLineTo(17.0f)
                curveTo(20.8f, 18.3f, 19.9f, 19.2f, 18.6f, 19.2f)
                horizontalLineTo(5.4f)
                curveTo(4.1f, 19.2f, 3.2f, 18.3f, 3.2f, 17.0f)
                verticalLineTo(7.0f)
                curveTo(3.2f, 5.7f, 4.1f, 4.8f, 5.4f, 4.8f)
                close()
                // Clean taskbar line near bottom edge
                moveTo(6.8f, 16.0f)
                horizontalLineTo(17.2f)
            }
        }
    }

    /** SF Symbols square.grid.2x2 rounded squares for 窗口. */
    val WindowsGrid: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("WindowsGrid") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                for ((x, y) in listOf(4.2f to 4.2f, 13.6f to 4.2f, 4.2f to 13.6f, 13.6f to 13.6f)) {
                    moveTo(x + 1.6f, y)
                    horizontalLineTo(x + 4.6f)
                    curveTo(x + 5.6f, y, x + 6.2f, y + 0.6f, x + 6.2f, y + 1.6f)
                    verticalLineTo(y + 4.6f)
                    curveTo(x + 6.2f, y + 5.6f, x + 5.6f, y + 6.2f, x + 4.6f, y + 6.2f)
                    horizontalLineTo(x + 1.6f)
                    curveTo(x + 0.6f, y + 6.2f, x, y + 5.6f, x, y + 4.6f)
                    verticalLineTo(y + 1.6f)
                    curveTo(x, y + 0.6f, x + 0.6f, y, x + 1.6f, y)
                    close()
                }
            }
        }
    }

    /** Airy rounded padlock (SF Symbols: lock). */
    val Lock: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("Lock") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(7.2f, 10.6f)
                horizontalLineTo(16.8f)
                curveTo(18.0f, 10.6f, 18.8f, 11.4f, 18.8f, 12.6f)
                verticalLineTo(18.2f)
                curveTo(18.8f, 19.4f, 18.0f, 20.2f, 16.8f, 20.2f)
                horizontalLineTo(7.2f)
                curveTo(6.0f, 20.2f, 5.2f, 19.4f, 5.2f, 18.2f)
                verticalLineTo(12.6f)
                curveTo(5.2f, 11.4f, 6.0f, 10.6f, 7.2f, 10.6f)
                close()
                moveTo(8.4f, 10.6f)
                verticalLineTo(7.8f)
                curveTo(8.4f, 5.6f, 9.9f, 4.0f, 12.0f, 4.0f)
                curveTo(14.1f, 4.0f, 15.6f, 5.6f, 15.6f, 7.8f)
                verticalLineTo(10.6f)
            }
        }
    }

    /** Open padlock (SF Symbols: lock.open). */
    val Unlock: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("Unlock") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(7.2f, 10.6f)
                horizontalLineTo(16.8f)
                curveTo(18.0f, 10.6f, 18.8f, 11.4f, 18.8f, 12.6f)
                verticalLineTo(18.2f)
                curveTo(18.8f, 19.4f, 18.0f, 20.2f, 16.8f, 20.2f)
                horizontalLineTo(7.2f)
                curveTo(6.0f, 20.2f, 5.2f, 19.4f, 5.2f, 18.2f)
                verticalLineTo(12.6f)
                curveTo(5.2f, 11.4f, 6.0f, 10.6f, 7.2f, 10.6f)
                close()
                moveTo(8.4f, 10.6f)
                verticalLineTo(7.8f)
                curveTo(8.4f, 5.6f, 9.9f, 4.0f, 12.0f, 4.0f)
                curveTo(13.8f, 4.0f, 15.0f, 5.1f, 15.4f, 6.6f)
            }
        }
    }

    /** Thin counter-clockwise arrow (SF Symbols: arrow.counterclockwise). */
    val Restart: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("Restart") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(4.6f, 12.0f)
                arcTo(7.4f, 7.4f, 0f, true, false, 6.8f, 6.8f)
                moveTo(6.5f, 4.0f)
                verticalLineTo(7.3f)
                horizontalLineTo(9.8f)
            }
        }
    }

    /** Thin SF power arc + vertical stem (SF Symbols: power). */
    val Power: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("Power") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
            ) {
                moveTo(12.0f, 3.8f)
                verticalLineTo(11.4f)
                moveTo(16.8f, 6.4f)
                arcTo(7.6f, 7.6f, 0f, true, true, 7.2f, 6.4f)
            }
        }
    }

    /** SF Symbols doc.on.doc. */
    val Copy: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("Copy") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(11.0f, 9.5f)
                horizontalLineTo(17.5f)
                curveTo(18.6f, 9.5f, 19.5f, 10.4f, 19.5f, 11.5f)
                verticalLineTo(18.0f)
                curveTo(19.5f, 19.1f, 18.6f, 20.0f, 17.5f, 20.0f)
                horizontalLineTo(11.0f)
                curveTo(9.9f, 20.0f, 9.0f, 19.1f, 9.0f, 18.0f)
                verticalLineTo(11.5f)
                curveTo(9.0f, 10.4f, 9.9f, 9.5f, 11.0f, 9.5f)
                close()
                moveTo(6.5f, 15.0f)
                horizontalLineTo(6.0f)
                curveTo(4.9f, 15.0f, 4.0f, 14.1f, 4.0f, 13.0f)
                verticalLineTo(6.0f)
                curveTo(4.0f, 4.9f, 4.9f, 4.0f, 6.0f, 4.0f)
                horizontalLineTo(13.0f)
                curveTo(14.1f, 4.0f, 15.0f, 4.9f, 15.0f, 6.0f)
                verticalLineTo(6.5f)
            }
        }
    }

    /** Clean thin scissors (SF Symbols: scissors). */
    val Cut: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("Cut") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(8.8f, 16.8f)
                arcTo(2.4f, 2.4f, 0f, true, true, 4.0f, 16.8f)
                arcTo(2.4f, 2.4f, 0f, true, true, 8.8f, 16.8f)
                close()
                moveTo(8.8f, 7.2f)
                arcTo(2.4f, 2.4f, 0f, true, true, 4.0f, 7.2f)
                arcTo(2.4f, 2.4f, 0f, true, true, 8.8f, 7.2f)
                close()
                moveTo(8.2f, 8.6f)
                lineTo(19.2f, 17.8f)
                moveTo(8.2f, 15.4f)
                lineTo(19.2f, 6.2f)
            }
        }
    }

    /** SF Symbols checkmark.square. */
    val SelectAll: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("SelectAll") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(6.2f, 4.2f)
                horizontalLineTo(17.8f)
                curveTo(19.0f, 4.2f, 19.8f, 5.0f, 19.8f, 6.2f)
                verticalLineTo(17.8f)
                curveTo(19.8f, 19.0f, 19.0f, 19.8f, 17.8f, 19.8f)
                horizontalLineTo(6.2f)
                curveTo(5.0f, 19.8f, 4.2f, 19.0f, 4.2f, 17.8f)
                verticalLineTo(6.2f)
                curveTo(4.2f, 5.0f, 5.0f, 4.2f, 6.2f, 4.2f)
                close()
                moveTo(8.2f, 12.3f)
                lineTo(10.8f, 14.9f)
                lineTo(15.8f, 9.3f)
            }
        }
    }

    /** SF Symbols arrow.uturn.backward. */
    val Undo: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("Undo") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(8.8f, 13.8f)
                lineTo(4.6f, 9.6f)
                lineTo(8.8f, 5.4f)
                moveTo(5.2f, 9.6f)
                horizontalLineTo(14.5f)
                curveTo(17.3f, 9.6f, 19.4f, 11.7f, 19.4f, 14.4f)
                curveTo(19.4f, 17.1f, 17.3f, 19.0f, 14.5f, 19.0f)
                horizontalLineTo(9.8f)
            }
        }
    }

    /** SF Symbols square.and.arrow.down for Save. */
    val Save: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("Save") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(12.0f, 4.0f)
                verticalLineTo(14.2f)
                moveTo(8.6f, 10.8f)
                lineTo(12.0f, 14.2f)
                lineTo(15.4f, 10.8f)
                moveTo(7.4f, 10.6f)
                horizontalLineTo(6.2f)
                curveTo(5.0f, 10.6f, 4.2f, 11.4f, 4.2f, 12.6f)
                verticalLineTo(18.0f)
                curveTo(4.2f, 19.2f, 5.0f, 20.0f, 6.2f, 20.0f)
                horizontalLineTo(17.8f)
                curveTo(19.0f, 20.0f, 19.8f, 19.2f, 19.8f, 18.0f)
                verticalLineTo(12.6f)
                curveTo(19.8f, 11.4f, 19.0f, 10.6f, 17.8f, 10.6f)
                horizontalLineTo(16.6f)
            }
        }
    }

    /** Heartbeat pulse inside rounded square for Task Manager. */
    val Activity: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("Activity") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(6.2f, 4.2f)
                horizontalLineTo(17.8f)
                curveTo(19.0f, 4.2f, 19.8f, 5.0f, 19.8f, 6.2f)
                verticalLineTo(17.8f)
                curveTo(19.8f, 19.0f, 19.0f, 19.8f, 17.8f, 19.8f)
                horizontalLineTo(6.2f)
                curveTo(5.0f, 19.8f, 4.2f, 19.0f, 4.2f, 17.8f)
                verticalLineTo(6.2f)
                curveTo(4.2f, 5.0f, 5.0f, 4.2f, 6.2f, 4.2f)
                close()
                moveTo(6.8f, 12.2f)
                horizontalLineTo(9.0f)
                lineTo(10.8f, 8.6f)
                lineTo(13.2f, 15.6f)
                lineTo(15.0f, 12.2f)
                horizontalLineTo(17.2f)
            }
        }
    }

    /** Clean corner viewfinder brackets (SF Symbols: viewfinder) for Screenshot. */
    val Screenshot: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("Screenshot") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(4.2f, 8.2f); verticalLineTo(5.8f)
                curveTo(4.2f, 4.8f, 4.8f, 4.2f, 5.8f, 4.2f); horizontalLineTo(8.2f)
                moveTo(15.8f, 4.2f); horizontalLineTo(18.2f)
                curveTo(19.2f, 4.2f, 19.8f, 4.8f, 19.8f, 5.8f); verticalLineTo(8.2f)
                moveTo(19.8f, 15.8f); verticalLineTo(18.2f)
                curveTo(19.8f, 19.2f, 19.2f, 19.8f, 18.2f, 19.8f); horizontalLineTo(15.8f)
                moveTo(8.2f, 19.8f); horizontalLineTo(5.8f)
                curveTo(4.8f, 19.8f, 4.2f, 19.2f, 4.2f, 18.2f); verticalLineTo(15.8f)
                moveTo(14.5f, 12.0f)
                arcTo(2.5f, 2.5f, 0f, true, true, 9.5f, 12.0f)
                arcTo(2.5f, 2.5f, 0f, true, true, 14.5f, 12.0f)
                close()
            }
        }
    }

    /** SF Symbols folder. */
    val Folder: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("Folder") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(3.5f, 7.0f)
                curveTo(3.5f, 5.7f, 4.5f, 4.8f, 5.8f, 4.8f)
                horizontalLineTo(9.3f)
                lineTo(11.2f, 7.0f)
                horizontalLineTo(18.2f)
                curveTo(19.5f, 7.0f, 20.5f, 8.0f, 20.5f, 9.3f)
                verticalLineTo(16.9f)
                curveTo(20.5f, 18.2f, 19.5f, 19.2f, 18.2f, 19.2f)
                horizontalLineTo(5.8f)
                curveTo(4.5f, 19.2f, 3.5f, 18.2f, 3.5f, 16.9f)
                close()
            }
        }
    }

    /** SF Symbols return key. */
    val ReturnKey: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("ReturnKey") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(18.8f, 6.0f)
                verticalLineTo(12.2f)
                curveTo(18.8f, 13.8f, 17.6f, 14.8f, 16.0f, 14.8f)
                horizontalLineTo(5.8f)
                moveTo(9.4f, 11.2f)
                lineTo(5.4f, 14.8f)
                lineTo(9.4f, 18.4f)
            }
        }
    }

    /** Refined 2x3 spaced circular dots for Drag Handle. */
    val DragHandle: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("DragHandle") {
            for (cx in listOf(9.0f, 15.0f)) {
                for (cy in listOf(6.5f, 12.0f, 17.5f)) {
                    path(fill = strokeBrush) {
                        moveTo(cx + 1.25f, cy)
                        arcTo(1.25f, 1.25f, 0f, true, true, cx - 1.25f, cy)
                        arcTo(1.25f, 1.25f, 0f, true, true, cx + 1.25f, cy)
                        close()
                    }
                }
            }
        }
    }

    /** Door + outward arrow (SF Symbols: rectangle.portrait.and.arrow.right). */
    val Disconnect: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("Disconnect") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(11.6f, 19.6f)
                horizontalLineTo(6.4f)
                curveTo(5.2f, 19.6f, 4.4f, 18.8f, 4.4f, 17.6f)
                verticalLineTo(6.4f)
                curveTo(4.4f, 5.2f, 5.2f, 4.4f, 6.4f, 4.4f)
                horizontalLineTo(11.6f)
                moveTo(16.2f, 8.6f)
                lineTo(19.6f, 12.0f)
                lineTo(16.2f, 15.4f)
                moveTo(19.4f, 12.0f)
                horizontalLineTo(10.0f)
            }
        }
    }

    /** Magnifying glass with `+` (SF Symbols: plus.magnifyingglass). */
    val Zoom: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("Zoom") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
            ) {
                moveTo(16.8f, 10.8f)
                arcTo(6.0f, 6.0f, 0f, true, true, 4.8f, 10.8f)
                arcTo(6.0f, 6.0f, 0f, true, true, 16.8f, 10.8f)
                close()
                moveTo(15.3f, 15.3f)
                lineTo(19.6f, 19.6f)
                moveTo(8.3f, 10.8f)
                horizontalLineTo(13.3f)
                moveTo(10.8f, 8.3f)
                verticalLineTo(13.3f)
            }
        }
    }

    val Eye: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("Eye") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(2.8f, 12.0f)
                curveTo(4.9f, 7.8f, 8.2f, 5.8f, 12.0f, 5.8f)
                curveTo(15.8f, 5.8f, 19.1f, 7.8f, 21.2f, 12.0f)
                curveTo(19.1f, 16.2f, 15.8f, 18.2f, 12.0f, 18.2f)
                curveTo(8.2f, 18.2f, 4.9f, 16.2f, 2.8f, 12.0f)
                close()
                moveTo(14.8f, 12.0f)
                arcTo(2.8f, 2.8f, 0f, true, true, 9.2f, 12.0f)
                arcTo(2.8f, 2.8f, 0f, true, true, 14.8f, 12.0f)
                close()
            }
        }
    }

    val EyeSlash: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("EyeSlash") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(3.5f, 3.5f)
                lineTo(20.5f, 20.5f)
                moveTo(10.6f, 6.0f)
                curveTo(11.1f, 5.9f, 11.5f, 5.8f, 12.0f, 5.8f)
                curveTo(15.8f, 5.8f, 19.1f, 7.8f, 21.2f, 12.0f)
                curveTo(20.3f, 13.7f, 19.2f, 15.1f, 17.8f, 16.1f)
                moveTo(14.1f, 17.9f)
                curveTo(13.4f, 18.1f, 12.7f, 18.2f, 12.0f, 18.2f)
                curveTo(8.2f, 18.2f, 4.9f, 16.2f, 2.8f, 12.0f)
                curveTo(3.8f, 10.0f, 5.2f, 8.4f, 6.9f, 7.3f)
            }
        }
    }

    /** Crisp 4-way crosshair move arrows for radial virtual mouse wheel center. */
    val MoveCrosshair: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("MoveCrosshair") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(12.0f, 4.0f); verticalLineTo(20.0f)
                moveTo(4.0f, 12.0f); horizontalLineTo(20.0f)
                moveTo(9.4f, 6.6f); lineTo(12.0f, 4.0f); lineTo(14.6f, 6.6f)
                moveTo(9.4f, 17.4f); lineTo(12.0f, 20.0f); lineTo(14.6f, 17.4f)
                moveTo(6.6f, 9.4f); lineTo(4.0f, 12.0f); lineTo(6.6f, 14.6f)
                moveTo(17.4f, 9.4f); lineTo(20.0f, 12.0f); lineTo(17.4f, 14.6f)
            }
        }
    }

    val ArrowUp: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("ArrowUp") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(12.0f, 18.4f); verticalLineTo(5.6f)
                moveTo(6.8f, 10.8f); lineTo(12.0f, 5.6f); lineTo(17.2f, 10.8f)
            }
        }
    }

    val ArrowDown: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("ArrowDown") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(12.0f, 5.6f); verticalLineTo(18.4f)
                moveTo(6.8f, 13.2f); lineTo(12.0f, 18.4f); lineTo(17.2f, 13.2f)
            }
        }
    }

    val SendArrow: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("SendArrow") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(19.6f, 4.4f)
                lineTo(10.6f, 13.4f)
                moveTo(19.6f, 4.4f)
                lineTo(13.8f, 19.6f)
                lineTo(10.6f, 13.4f)
                lineTo(4.4f, 10.2f)
                close()
            }
        }
    }

    /** Three clean horizontal dots (SF Symbols: ellipsis) for the left-side `更多` quick-actions pill. */
    val MoreHoriz: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("MoreHoriz") {
            path(fill = strokeBrush) {
                // Left dot (cx=5.8, cy=12, r=1.7)
                moveTo(5.8f - 1.7f, 12f)
                arcTo(1.7f, 1.7f, 0f, true, true, 5.8f + 1.7f, 12f)
                arcTo(1.7f, 1.7f, 0f, true, true, 5.8f - 1.7f, 12f)
                close()
                // Center dot (cx=12, cy=12, r=1.7)
                moveTo(12f - 1.7f, 12f)
                arcTo(1.7f, 1.7f, 0f, true, true, 12f + 1.7f, 12f)
                arcTo(1.7f, 1.7f, 0f, true, true, 12f - 1.7f, 12f)
                close()
                // Right dot (cx=18.2, cy=12, r=1.7)
                moveTo(18.2f - 1.7f, 12f)
                arcTo(1.7f, 1.7f, 0f, true, true, 18.2f + 1.7f, 12f)
                arcTo(1.7f, 1.7f, 0f, true, true, 18.2f - 1.7f, 12f)
                close()
            }
        }
    }

    val KeyboardHide: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("KeyboardHide") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(5.2f, 5.0f)
                horizontalLineTo(18.8f)
                curveTo(19.9f, 5.0f, 20.6f, 5.7f, 20.6f, 6.8f)
                verticalLineTo(12.6f)
                curveTo(20.6f, 13.7f, 19.9f, 14.4f, 18.8f, 14.4f)
                horizontalLineTo(5.2f)
                curveTo(4.1f, 14.4f, 3.4f, 13.7f, 3.4f, 12.6f)
                verticalLineTo(6.8f)
                curveTo(3.4f, 5.7f, 4.1f, 5.0f, 5.2f, 5.0f)
                close()
                moveTo(8.5f, 11.4f); horizontalLineTo(15.5f)
                moveTo(8.8f, 17.6f); lineTo(12.0f, 20.6f); lineTo(15.2f, 17.6f)
            }
        }
    }

    /** SF Symbols speaker.wave.2. */
    val Volume: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("Volume") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(4.0f, 9.6f)
                horizontalLineTo(7.3f)
                lineTo(11.6f, 6.0f)
                verticalLineTo(18.0f)
                lineTo(7.3f, 14.4f)
                horizontalLineTo(4.0f)
                curveTo(3.4f, 14.4f, 3.0f, 14.0f, 3.0f, 13.4f)
                verticalLineTo(10.6f)
                curveTo(3.0f, 10.0f, 3.4f, 9.6f, 4.0f, 9.6f)
                close()
                moveTo(15.2f, 9.2f)
                curveTo(16.6f, 10.7f, 16.6f, 13.3f, 15.2f, 14.8f)
                moveTo(18.0f, 6.8f)
                curveTo(20.6f, 9.6f, 20.6f, 14.4f, 18.0f, 17.2f)
            }
        }
    }

    /** SF Symbols speaker.slash. */
    val VolumeMute: ImageVector by lazy(LazyThreadSafetyMode.NONE) {
        icon("VolumeMute") {
            path(
                stroke = strokeBrush,
                strokeLineWidth = W,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            ) {
                moveTo(4.0f, 9.6f)
                horizontalLineTo(7.3f)
                lineTo(11.6f, 6.0f)
                verticalLineTo(18.0f)
                lineTo(7.3f, 14.4f)
                horizontalLineTo(4.0f)
                curveTo(3.4f, 14.4f, 3.0f, 14.0f, 3.0f, 13.4f)
                verticalLineTo(10.6f)
                curveTo(3.0f, 10.0f, 3.4f, 9.6f, 4.0f, 9.6f)
                close()
                moveTo(15.5f, 9.6f)
                lineTo(20.3f, 14.4f)
                moveTo(20.3f, 9.6f)
                lineTo(15.5f, 14.4f)
            }
        }
    }

    /** Complete catalog used by smoke tests to ensure every vector initializes cleanly. */
    val allIcons: List<Pair<String, ImageVector>> by lazy {
        listOf(
            "Display" to Display,
            "DisplayMulti" to DisplayMulti,
            "History" to History,
            "Settings" to Settings,
            "Key" to Key,
            "ClipboardPaste" to ClipboardPaste,
            "Refresh" to Refresh,
            "Play" to Play,
            "Trash" to Trash,
            "Close" to Close,
            "Plus" to Plus,
            "Check" to Check,
            "CheckCircle" to CheckCircle,
            "CircleOutline" to CircleOutline,
            "ChevronLeft" to ChevronLeft,
            "ChevronRight" to ChevronRight,
            "Shield" to Shield,
            "NetworkDirect" to NetworkDirect,
            "Link" to Link,
            "LiquidDrop" to LiquidDrop,
            "BlurLayers" to BlurLayers,
            "FloatingDock" to FloatingDock,
            "Sparkles" to Sparkles,
            "ScreenRotate" to ScreenRotate,
            "Gauge" to Gauge,
            "Mouse" to Mouse,
            "Sliders" to Sliders,
            "Keyboard" to Keyboard,
            "Desktop" to Desktop,
            "WindowsGrid" to WindowsGrid,
            "Lock" to Lock,
            "Unlock" to Unlock,
            "Restart" to Restart,
            "Power" to Power,
            "Copy" to Copy,
            "Cut" to Cut,
            "SelectAll" to SelectAll,
            "Undo" to Undo,
            "Save" to Save,
            "Activity" to Activity,
            "Screenshot" to Screenshot,
            "Folder" to Folder,
            "ReturnKey" to ReturnKey,
            "DragHandle" to DragHandle,
            "Disconnect" to Disconnect,
            "Zoom" to Zoom,
            "Eye" to Eye,
            "EyeSlash" to EyeSlash,
            "MoveCrosshair" to MoveCrosshair,
            "ArrowUp" to ArrowUp,
            "ArrowDown" to ArrowDown,
            "SendArrow" to SendArrow,
            "KeyboardHide" to KeyboardHide,
            "MoreHoriz" to MoreHoriz,
            "Volume" to Volume,
            "VolumeMute" to VolumeMute,
            "Smartphone" to Smartphone,
        )
    }
}
