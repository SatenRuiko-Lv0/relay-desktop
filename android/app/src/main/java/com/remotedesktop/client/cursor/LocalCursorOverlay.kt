package com.remotedesktop.client.cursor

import android.content.Context
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.Path
import android.os.Looper
import android.util.LruCache
import android.view.Choreographer
import android.view.MotionEvent
import android.view.View
import com.remotedesktop.client.input.ViewportTransform
import java.util.concurrent.atomic.AtomicBoolean

/**
 * 120Hz Choreographer-paced local cursor overlay rendered cleanly above `RemoteSurfaceView`.
 *
 * - Converts cached ARGB pixels into LRU-64 Android [Bitmap] instances keyed by `cursorHash`.
 * - Draws fallback vector pointer on cache miss.
 * - Hides cursor completely when `visible == false`.
 * - Applies hotspot subtraction and aligns with current [ViewportTransform].
 */
class LocalCursorOverlayView(
    context: Context,
    private val model: CursorStateModel,
    private val viewportTransformProvider: () -> ViewportTransform,
) : View(context) {

    companion object {
        const val MAX_BITMAP_CACHE_BYTES = 6 * 1024 * 1024

        /**
         * Computes cursor draw scale from [ViewportTransform] video-to-screen ratio and zoom,
         * clamped within readable dp bounds across DPIs and custom cursor sizes.
         */
        internal fun computeCursorDrawScale(
            vp: ViewportTransform,
            cursorWidthPx: Int,
            density: Float,
        ): Float {
            val safeDensity = if (density.isFinite() && density > 0f) density else 2f
            val fit = vp.aspectFitRect()
            val videoW = vp.videoWidth.takeIf { it.isFinite() && it > 0f } ?: fit.width
            val zoom = vp.scale.takeIf { it.isFinite() && it > 0f } ?: 1f
            val rawScale = (fit.width / videoW) * zoom
            val fallbackBase = safeDensity / 2f
            val bounded = if (rawScale.isFinite() && rawScale > 0f) {
                rawScale.coerceIn(fallbackBase * 0.75f, fallbackBase * 2.5f)
            } else {
                fallbackBase.coerceIn(0.85f, 2.0f)
            }
            val safeW = cursorWidthPx.coerceAtLeast(1)
            val minByDp = (12f * safeDensity) / safeW
            val maxByDp = (56f * safeDensity) / safeW
            return bounded.coerceIn(minOf(minByDp, maxByDp), maxOf(minByDp, maxByDp))
        }
    }

    init {
        contentDescription = "LocalCursorOverlay"
        importantForAccessibility = IMPORTANT_FOR_ACCESSIBILITY_YES
        isClickable = false
        isFocusable = false
        setWillNotDraw(false)
    }

    private data class CachedBitmapEntry(
        val data: CachedCursorData,
        val bitmap: Bitmap,
    )

    // Byte-capped LRU; never call bitmap.recycle() manually because RenderThread may still draw it.
    private val bitmapCache = object : LruCache<ULong, CachedBitmapEntry>(MAX_BITMAP_CACHE_BYTES) {
        override fun sizeOf(key: ULong, value: CachedBitmapEntry): Int {
            val bytes = if (!value.bitmap.isRecycled) value.bitmap.allocationByteCount else 1
            return bytes.coerceAtLeast(1)
        }
    }

    private val bitmapPaint = Paint(Paint.FILTER_BITMAP_FLAG or Paint.ANTI_ALIAS_FLAG)
    private val fallbackFillPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = Color.BLACK
        style = Paint.Style.FILL
    }
    private val fallbackPressedFillPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = Color.rgb(59, 130, 246) // Wujie sky-blue press highlight (#3B82F6)
        style = Paint.Style.FILL
    }
    private val fallbackStrokePaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = Color.WHITE
        style = Paint.Style.STROKE
        strokeWidth = 3.2f
        strokeJoin = Paint.Join.ROUND
    }
    private val fallbackPath = Path()
    private var lastCursorHashSeen: ULong = 0uL

    @Volatile
    private var buttonPressedHighlight: Boolean = false

    fun setButtonPressedHighlight(pressed: Boolean) {
        if (buttonPressedHighlight != pressed) {
            buttonPressedHighlight = pressed
            requestCursorRedraw()
        }
    }

    private val dirty = AtomicBoolean(true)
    private val frameScheduled = AtomicBoolean(false)

    @Volatile
    private var attached = false

    @Volatile
    private var uiChoreographer: Choreographer? = null

    private val frameCallback = object : Choreographer.FrameCallback {
        override fun doFrame(frameTimeNanos: Long) {
            frameScheduled.set(false)
            if (!attached) return
            if (dirty.compareAndSet(true, false)) {
                invalidate()
            }
            if (dirty.get()) {
                scheduleNextFrameOnMain()
            }
        }
    }

    private fun scheduleNextFrameOnMain() {
        if (!attached) return
        val choreo = uiChoreographer ?: return
        if (frameScheduled.compareAndSet(false, true)) {
            choreo.postFrameCallback(frameCallback)
        }
    }

    fun requestCursorRedraw() {
        if (!attached) return
        if (Looper.myLooper() === Looper.getMainLooper()) {
            dirty.set(true)
            scheduleNextFrameOnMain()
        } else if (dirty.compareAndSet(false, true)) {
            postInvalidateOnAnimation()
        }
    }

    /** Immediately invalidates on the main looper for zero-frame-lag trackpad transform sync. */
    fun invalidateNow() {
        if (!attached) return
        if (Looper.myLooper() === Looper.getMainLooper()) {
            dirty.set(false)
            invalidate()
        } else {
            requestCursorRedraw()
        }
    }

    override fun onAttachedToWindow() {
        super.onAttachedToWindow()
        attached = true
        uiChoreographer = Choreographer.getInstance()
        dirty.set(true)
        model.setInvalidateListener { requestCursorRedraw() }
        scheduleNextFrameOnMain()
    }

    override fun onDetachedFromWindow() {
        attached = false
        frameScheduled.set(false)
        model.setInvalidateListener(null)
        uiChoreographer?.removeFrameCallback(frameCallback)
        uiChoreographer = null
        bitmapCache.evictAll()
        super.onDetachedFromWindow()
    }

    override fun onTouchEvent(event: MotionEvent?): Boolean {
        // Never intercept touch events intended for TouchEngine
        return false
    }

    override fun onDraw(canvas: Canvas) {
        super.onDraw(canvas)
        dirty.set(false)
        val snap = model.snapshot()
        if (snap.cursorHash == 0uL && lastCursorHashSeen != 0uL) {
            bitmapCache.evictAll()
        }
        lastCursorHashSeen = snap.cursorHash
        if (!snap.visible) return

        val vp = viewportTransformProvider()
        val (sx, sy) = vp.normalizedToScreen(snap.normX, snap.normY)
        if (!sx.isFinite() || !sy.isFinite()) return

        val density = resources.displayMetrics.density
        val cached = snap.cachedCursor
        if (cached != null && !buttonPressedHighlight) {
            var entry = bitmapCache.get(cached.cursorHash)
            var bmp = entry?.bitmap
            if (entry == null || entry.data !== cached || bmp == null || bmp.isRecycled ||
                bmp.width != cached.width || bmp.height != cached.height
            ) {
                bmp = Bitmap.createBitmap(
                    cached.argbPixels,
                    cached.width,
                    cached.height,
                    Bitmap.Config.ARGB_8888,
                )
                bitmapCache.put(cached.cursorHash, CachedBitmapEntry(cached, bmp))
            }
            val scale = computeCursorDrawScale(vp, cached.width, density)
            canvas.save()
            canvas.translate(sx, sy)
            canvas.scale(scale, scale)
            canvas.drawBitmap(bmp, -cached.hotspotX.toFloat(), -cached.hotspotY.toFloat(), bitmapPaint)
            canvas.restore()
        } else {
            drawFallbackCursor(canvas, sx, sy, pressed = buttonPressedHighlight)
        }
    }

    private fun drawFallbackCursor(canvas: Canvas, x: Float, y: Float, pressed: Boolean) {
        val density = resources.displayMetrics.density.coerceIn(1f, 3.5f)
        val scale = density * 0.85f
        fallbackStrokePaint.strokeWidth = (1.15f * density).coerceIn(1.5f, 4.5f)
        fallbackPath.reset()
        fallbackPath.moveTo(x, y)
        fallbackPath.lineTo(x, y + 20f * scale)
        fallbackPath.lineTo(x + 5.5f * scale, y + 15f * scale)
        fallbackPath.lineTo(x + 9.5f * scale, y + 23f * scale)
        fallbackPath.lineTo(x + 12.5f * scale, y + 21.5f * scale)
        fallbackPath.lineTo(x + 8.5f * scale, y + 13.5f * scale)
        fallbackPath.lineTo(x + 15f * scale, y + 13.5f * scale)
        fallbackPath.close()
        // Crisp white halo stroke first, then jet-black (or Wujie sky-blue when pressed) fill
        canvas.drawPath(fallbackPath, fallbackStrokePaint)
        canvas.drawPath(fallbackPath, if (pressed) fallbackPressedFillPaint else fallbackFillPaint)
    }
}
