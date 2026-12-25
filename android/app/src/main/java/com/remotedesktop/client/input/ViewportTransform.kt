package com.remotedesktop.client.input

import kotlin.math.max
import kotlin.math.roundToInt

data class NormalizedPoint(
    val normX: Float,
    val normY: Float,
    val u16X: UShort,
    val u16Y: UShort,
)

data class RectFCompat(
    val left: Float,
    val top: Float,
    val width: Float,
    val height: Float,
)

data class SurfaceViewTransform(
    val layoutWidthPx: Float,
    val layoutHeightPx: Float,
    val pivotX: Float,
    val pivotY: Float,
    val scaleX: Float,
    val scaleY: Float,
    val translationX: Float,
    val translationY: Float,
) {
    /**
     * Computes container screen coordinate for a point `(nx, ny)` in `[0, 1]` inside
     * the top-left-anchored `SurfaceView` of size `(layoutWidthPx, layoutHeightPx)`.
     */
    fun localNormalizedToScreen(nx: Float, ny: Float): Pair<Float, Float> {
        val localX = nx * layoutWidthPx
        val localY = ny * layoutHeightPx
        val sx = (localX - pivotX) * scaleX + pivotX + translationX
        val sy = (localY - pivotY) * scaleY + pivotY + translationY
        return sx to sy
    }
}

/**
 * Exact affine matrix parameters for a `fillMaxSize()` `TextureView` (`setScale(scaleX, scaleY)`
 * followed by `postTranslate(translateX, translateY)`).
 *
 * Unlike `SurfaceView` view translations—which some OEM SurfaceFlinger HWC layers misalign or
 * clamp—`TextureView.setTransform(Matrix)` runs directly inside GPU texture sampling and maps
 * every normalized frame point `(nx, ny)` 1:1 with [ViewportTransform.normalizedToScreen].
 */
data class TextureViewTransform(
    val scaleX: Float,
    val scaleY: Float,
    val translateX: Float,
    val translateY: Float,
) {
    fun mapNormalized(
        nx: Float,
        ny: Float,
        viewWidth: Float,
        viewHeight: Float,
    ): Pair<Float, Float> {
        val rawX = nx * viewWidth
        val rawY = ny * viewHeight
        return (rawX * scaleX + translateX) to (rawY * scaleY + translateY)
    }
}

/**
 * Pure Kotlin viewport zoom/pan transform & inverse coordinate mapper.
 *
 * Maps Android screen coordinates `(screenX, screenY)` through the inverse of:
 * 1) Viewport zoom & pan `(scale in [1.0f, 5.0f], panX, panY)` around viewport center
 * 2) Aspect-fit video rectangle inside `(viewWidth, viewHeight)`
 * BEFORE clamping normalized coordinates to `[0f, 1f]` and scaling to `0..=65535` (`UShort`).
 */
data class ViewportTransform(
    val viewWidth: Float = 1080f,
    val viewHeight: Float = 1920f,
    val videoWidth: Float = 1920f,
    val videoHeight: Float = 1080f,
    val scale: Float = MIN_SCALE,
    val panX: Float = 0f,
    val panY: Float = 0f,
    /** Temporary 2D screen-space edge shift used by the Wujie radial virtual mouse near all 4 edges. */
    val horizontalOffsetPx: Float = 0f,
    val verticalOffsetPx: Float = 0f,
    /** Optional horizontal safe-zone insets reserving space for persistent left/right landscape bars. */
    val contentInsetLeftPx: Float = 0f,
    val contentInsetRightPx: Float = 0f,
) {
    companion object {
        const val MIN_SCALE = 1.0f
        const val MAX_SCALE = 5.0f
    }

    private fun computeAspectFitRect(
        vw: Float,
        vh: Float,
        rw: Float,
        rh: Float,
        insetLeftPx: Float = 0f,
        insetRightPx: Float = 0f,
    ): RectFCompat {
        val viewAspect = vw / vh
        val videoAspect = rw / rh

        val defaultFitW: Float
        val defaultFitH: Float
        if (videoAspect > viewAspect) {
            defaultFitW = vw
            defaultFitH = vw / videoAspect
        } else {
            defaultFitH = vh
            defaultFitW = vh * videoAspect
        }
        val defaultLeft = (vw - defaultFitW) * 0.5f
        val defaultTop = (vh - defaultFitH) * 0.5f

        val safeL = if (insetLeftPx.isFinite()) insetLeftPx.coerceIn(0f, vw * 0.40f) else 0f
        val safeR = if (insetRightPx.isFinite()) insetRightPx.coerceIn(0f, vw * 0.40f) else 0f
        if ((safeL <= 0f && safeR <= 0f) ||
            (defaultLeft >= safeL - 0.5f && (defaultLeft + defaultFitW) <= (vw - safeR) + 0.5f)
        ) {
            return RectFCompat(
                left = defaultLeft,
                top = defaultTop,
                width = max(1f, defaultFitW),
                height = max(1f, defaultFitH),
            )
        }

        val availW = max(1f, vw - safeL - safeR)
        val availAspect = availW / vh
        val fitW: Float
        val fitH: Float
        if (videoAspect > availAspect) {
            fitW = availW
            fitH = availW / videoAspect
        } else {
            fitH = vh
            fitW = vh * videoAspect
        }
        val left = safeL + (availW - fitW) * 0.5f
        val top = (vh - fitH) * 0.5f
        return RectFCompat(left = left, top = top, width = max(1f, fitW), height = max(1f, fitH))
    }

    fun aspectFitRect(): RectFCompat {
        val vw = if (viewWidth.isFinite() && viewWidth > 0f) viewWidth else 1f
        val vh = if (viewHeight.isFinite() && viewHeight > 0f) viewHeight else 1f
        val rw = if (videoWidth.isFinite() && videoWidth > 0f) videoWidth else vw
        val rh = if (videoHeight.isFinite() && videoHeight > 0f) videoHeight else vh
        val safeL = if (contentInsetLeftPx.isFinite()) contentInsetLeftPx.coerceAtLeast(0f) else 0f
        val safeR = if (contentInsetRightPx.isFinite()) contentInsetRightPx.coerceAtLeast(0f) else 0f
        return computeAspectFitRect(vw, vh, rw, rh, safeL, safeR)
    }

    fun clamped(): ViewportTransform {
        val safeViewW = if (viewWidth.isFinite() && viewWidth > 0f) viewWidth else 1f
        val safeViewH = if (viewHeight.isFinite() && viewHeight > 0f) viewHeight else 1f
        val safeVidW = if (videoWidth.isFinite() && videoWidth > 0f) videoWidth else 1920f
        val safeVidH = if (videoHeight.isFinite() && videoHeight > 0f) videoHeight else 1080f
        val safeScale = if (scale.isFinite()) scale.coerceIn(MIN_SCALE, MAX_SCALE) else MIN_SCALE
        val safeInsetL = if (contentInsetLeftPx.isFinite()) contentInsetLeftPx.coerceAtLeast(0f) else 0f
        val safeInsetR = if (contentInsetRightPx.isFinite()) contentInsetRightPx.coerceAtLeast(0f) else 0f

        val base = computeAspectFitRect(safeViewW, safeViewH, safeVidW, safeVidH, safeInsetL, safeInsetR)
        val maxPanY = max(0f, (base.height * safeScale - safeViewH) * 0.5f)

        val safePanX = if (safeScale <= MIN_SCALE + 1e-4f || !panX.isFinite()) {
            0f
        } else {
            val cx = safeViewW * 0.5f
            val zoomedLeft0 = cx + (base.left - cx) * safeScale
            val zoomedRight0 = cx + (base.left + base.width - cx) * safeScale
            if (zoomedLeft0 >= 0f && zoomedRight0 <= safeViewW) {
                0f
            } else {
                val minPanX = (safeViewW - zoomedRight0).coerceAtMost(0f)
                val maxPanX = (-zoomedLeft0).coerceAtLeast(0f)
                panX.coerceIn(minPanX, maxPanX)
            }
        }
        val safePanY = if (safeScale <= MIN_SCALE + 1e-4f || !panY.isFinite()) {
            0f
        } else {
            panY.coerceIn(-maxPanY, maxPanY)
        }

        val safeHorizontalOffset = if (horizontalOffsetPx.isFinite()) horizontalOffsetPx else 0f
        val safeVerticalOffset = if (verticalOffsetPx.isFinite()) verticalOffsetPx else 0f

        if (viewWidth == safeViewW &&
            viewHeight == safeViewH &&
            videoWidth == safeVidW &&
            videoHeight == safeVidH &&
            scale == safeScale &&
            panX == safePanX &&
            panY == safePanY &&
            horizontalOffsetPx == safeHorizontalOffset &&
            verticalOffsetPx == safeVerticalOffset &&
            contentInsetLeftPx == safeInsetL &&
            contentInsetRightPx == safeInsetR
        ) {
            return this
        }

        return copy(
            viewWidth = safeViewW,
            viewHeight = safeViewH,
            videoWidth = safeVidW,
            videoHeight = safeVidH,
            scale = safeScale,
            panX = safePanX,
            panY = safePanY,
            horizontalOffsetPx = safeHorizontalOffset,
            verticalOffsetPx = safeVerticalOffset,
            contentInsetLeftPx = safeInsetL,
            contentInsetRightPx = safeInsetR,
        )
    }

    fun withEdgeOffsets(offsetXPx: Float, offsetYPx: Float): ViewportTransform {
        val safeX = if (offsetXPx.isFinite()) offsetXPx else 0f
        val safeY = if (offsetYPx.isFinite()) offsetYPx else 0f
        return copy(horizontalOffsetPx = safeX, verticalOffsetPx = safeY).clamped()
    }

    fun withVerticalOffset(offsetPx: Float): ViewportTransform {
        val safeOffset = if (offsetPx.isFinite()) offsetPx else 0f
        return copy(verticalOffsetPx = safeOffset).clamped()
    }

    fun withViewportAndVideo(
        viewWidth: Float,
        viewHeight: Float,
        videoWidth: Float,
        videoHeight: Float,
        contentInsetLeftPx: Float = this.contentInsetLeftPx,
        contentInsetRightPx: Float = this.contentInsetRightPx,
    ): ViewportTransform = copy(
        viewWidth = viewWidth,
        viewHeight = viewHeight,
        videoWidth = videoWidth,
        videoHeight = videoHeight,
        contentInsetLeftPx = contentInsetLeftPx,
        contentInsetRightPx = contentInsetRightPx,
    ).clamped()

    fun applyZoomAndPan(
        focusX: Float,
        focusY: Float,
        zoomFactor: Float,
        panDeltaX: Float,
        panDeltaY: Float,
    ): ViewportTransform {
        val current = clamped()
        if (!focusX.isFinite() || !focusY.isFinite() ||
            !zoomFactor.isFinite() || zoomFactor <= 0f ||
            !panDeltaX.isFinite() || !panDeltaY.isFinite()
        ) {
            return current
        }

        val newScale = (current.scale * zoomFactor).coerceIn(MIN_SCALE, MAX_SCALE)
        if (newScale <= MIN_SCALE + 1e-4f) {
            return current.copy(scale = MIN_SCALE, panX = 0f, panY = 0f)
        }

        val cx = current.viewWidth * 0.5f
        val cy = current.viewHeight * 0.5f
        val anchorOffsetX = (focusX - current.horizontalOffsetPx - cx - current.panX) / current.scale
        val anchorOffsetY = (focusY - current.verticalOffsetPx - cy - current.panY) / current.scale

        val newPanX = (focusX + panDeltaX - current.horizontalOffsetPx) - cx - anchorOffsetX * newScale
        val newPanY = (focusY + panDeltaY - current.verticalOffsetPx) - cy - anchorOffsetY * newScale

        return current.copy(
            scale = newScale,
            panX = newPanX,
            panY = newPanY,
        ).clamped()
    }

    fun resetZoom(): ViewportTransform = copy(scale = MIN_SCALE, panX = 0f, panY = 0f).clamped()

    /**
     * Pans the zoomed viewport by screen-space deltas `(dx, dy)` while respecting clamped bounds.
     */
    fun panBy(dx: Float, dy: Float): ViewportTransform {
        val current = clamped()
        if (current.scale <= MIN_SCALE + 1e-4f || !dx.isFinite() || !dy.isFinite()) {
            return current
        }
        return current.copy(
            panX = current.panX + dx,
            panY = current.panY + dy,
        ).clamped()
    }

    /**
     * UU Remote-style cursor-follow auto-pan: when zoomed in (`scale > 1.05x`), if the cursor's
     * normalized position `(normX, normY)` drifts outside the inner viewport safe-zone margin,
     * smoothly shifts `panX/panY` just enough to keep the pointer comfortably in view.
     */
    fun ensureNormalizedPointVisible(
        normX: Float,
        normY: Float,
        marginFraction: Float = 0.14f,
    ): ViewportTransform {
        val current = clamped()
        if (current.scale <= MIN_SCALE + 0.05f || !normX.isFinite() || !normY.isFinite()) {
            return current
        }
        val (sx, sy) = current.normalizedToUnliftedScreen(normX, normY)
        val marginX = (current.viewWidth * marginFraction.coerceIn(0.05f, 0.35f))
        val marginY = (current.viewHeight * marginFraction.coerceIn(0.05f, 0.35f))
        var shiftX = 0f
        var shiftY = 0f
        if (sx < marginX) {
            shiftX = marginX - sx
        } else if (sx > current.viewWidth - marginX) {
            shiftX = (current.viewWidth - marginX) - sx
        }
        if (sy < marginY) {
            shiftY = marginY - sy
        } else if (sy > current.viewHeight - marginY) {
            shiftY = (current.viewHeight - marginY) - sy
        }
        if (shiftX == 0f && shiftY == 0f) return current
        return current.panBy(shiftX, shiftY)
    }

    /**
     * Returns `true` when `(screenX, screenY)` falls inside the currently rendered remote desktop
     * video area (accounting for aspect-fit letterbox black bars, zoom, pan, and edge/IME shifts).
     */
    fun isScreenPointInsideVideo(screenX: Float, screenY: Float): Boolean {
        if (!screenX.isFinite() || !screenY.isFinite()) return false
        val current = clamped()
        val rect = current.aspectFitRect()
        val cx = current.viewWidth * 0.5f
        val cy = current.viewHeight * 0.5f

        val unscaledX = (screenX - current.horizontalOffsetPx - cx - current.panX) / current.scale + cx
        val unscaledY = (screenY - current.verticalOffsetPx - cy - current.panY) / current.scale + cy
        val rawNormX = (unscaledX - rect.left) / rect.width
        val rawNormY = (unscaledY - rect.top) / rect.height
        return rawNormX.isFinite() && rawNormY.isFinite() &&
            rawNormX in 0f..1f && rawNormY in 0f..1f
    }

    /**
     * Applies inverse viewport transform & aspect-fit mapping BEFORE clamping to `[0, 1]`
     * and normalizing to `0..=65535` (`UShort`).
     */
    fun screenToNormalized(screenX: Float, screenY: Float): NormalizedPoint {
        val current = clamped()
        val rect = current.aspectFitRect()
        val cx = current.viewWidth * 0.5f
        val cy = current.viewHeight * 0.5f

        val safeX = if (screenX.isFinite()) screenX else cx
        val safeY = if (screenY.isFinite()) screenY else cy

        val unscaledX = (safeX - current.horizontalOffsetPx - cx - current.panX) / current.scale + cx
        val unscaledY = (safeY - current.verticalOffsetPx - cy - current.panY) / current.scale + cy

        // Inverse mapping happens BEFORE clamping
        val rawNormX = (unscaledX - rect.left) / rect.width
        val rawNormY = (unscaledY - rect.top) / rect.height

        val clampedX = if (rawNormX.isFinite()) rawNormX.coerceIn(0f, 1f) else 0f
        val clampedY = if (rawNormY.isFinite()) rawNormY.coerceIn(0f, 1f) else 0f

        val u16X = (clampedX * 65535f).roundToInt().coerceIn(0, 65535).toUShort()
        val u16Y = (clampedY * 65535f).roundToInt().coerceIn(0, 65535).toUShort()
        return NormalizedPoint(clampedX, clampedY, u16X, u16Y)
    }

    fun normalizedToScreen(normX: Float, normY: Float): Pair<Float, Float> {
        val current = clamped()
        val rect = current.aspectFitRect()
        val cx = current.viewWidth * 0.5f
        val cy = current.viewHeight * 0.5f

        val nx = if (normX.isFinite()) normX.coerceIn(0f, 1f) else 0.5f
        val ny = if (normY.isFinite()) normY.coerceIn(0f, 1f) else 0.5f

        val baseX = rect.left + nx * rect.width
        val baseY = rect.top + ny * rect.height

        val sx = (baseX - cx) * current.scale + cx + current.panX + current.horizontalOffsetPx
        val sy = (baseY - cy) * current.scale + cy + current.panY + current.verticalOffsetPx
        return sx to sy
    }

    /** Returns the un-shifted screen coordinate (excluding temporary 2D edge offsets). */
    fun normalizedToUnliftedScreen(normX: Float, normY: Float): Pair<Float, Float> {
        val (sx, sy) = normalizedToScreen(normX, normY)
        val safeOffsetX = if (horizontalOffsetPx.isFinite()) horizontalOffsetPx else 0f
        val safeOffsetY = if (verticalOffsetPx.isFinite()) verticalOffsetPx else 0f
        return (sx - safeOffsetX) to (sy - safeOffsetY)
    }

    /**
     * Computes exact `SurfaceView` layout dimensions (`layoutWidthPx x layoutHeightPx`)
     * anchored at container `(0, 0)` plus `View` transform properties (`pivot = (0, 0)`)
     * so every normalized video point `(nx, ny)` maps 1:1 to [normalizedToScreen].
     */
    fun surfaceViewTransform(): SurfaceViewTransform {
        val current = clamped()
        val rect = current.aspectFitRect()
        val (originX, originY) = current.normalizedToScreen(0f, 0f)
        return SurfaceViewTransform(
            layoutWidthPx = rect.width,
            layoutHeightPx = rect.height,
            pivotX = 0f,
            pivotY = 0f,
            scaleX = current.scale,
            scaleY = current.scale,
            translationX = originX,
            translationY = originY,
        )
    }

    /**
     * Computes exact `TextureView.setTransform(Matrix)` parameters (`setScale` + `postTranslate`)
     * for a `fillMaxSize()` `TextureView` so every normalized point `(nx, ny)` renders at exact
     * [normalizedToScreen] coordinates across all aspect ratios, zoom levels, and OEM displays.
     */
    fun textureViewTransform(): TextureViewTransform {
        val current = clamped()
        val rect = current.aspectFitRect()
        val (originX, originY) = current.normalizedToScreen(0f, 0f)
        return TextureViewTransform(
            scaleX = (rect.width * current.scale) / current.viewWidth,
            scaleY = (rect.height * current.scale) / current.viewHeight,
            translateX = originX,
            translateY = originY,
        )
    }
}
