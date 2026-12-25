package com.remotedesktop.client.cursor

import uniffi.core_client_ffi.FfiCursorImage
import uniffi.core_client_ffi.FfiCursorState

data class CachedCursorData(
    val cursorHash: ULong,
    val width: Int,
    val height: Int,
    val hotspotX: Int,
    val hotspotY: Int,
    val argbPixels: IntArray,
) {
    override fun equals(other: Any?): Boolean {
        if (this === other) return true
        if (other !is CachedCursorData) return false
        return cursorHash == other.cursorHash &&
            width == other.width &&
            height == other.height &&
            hotspotX == other.hotspotX &&
            hotspotY == other.hotspotY &&
            argbPixels.contentEquals(other.argbPixels)
    }

    override fun hashCode(): Int {
        var result = cursorHash.hashCode()
        result = 31 * result + width
        result = 31 * result + height
        result = 31 * result + hotspotX
        result = 31 * result + hotspotY
        result = 31 * result + argbPixels.contentHashCode()
        return result
    }
}

/**
 * Bounded LRU cursor RGBA cache (entry count + byte budget) with defensive dimension,
 * byte-length, and hotspot validation.
 */
class CursorLruCache(
    val maxEntries: Int = MAX_CACHE_ENTRIES,
    val maxBytes: Long = MAX_CACHE_BYTES,
) {
    companion object {
        const val MAX_CURSOR_DIM = 512
        const val MAX_CACHE_ENTRIES = 64
        const val MAX_CACHE_BYTES = 6L * 1024L * 1024L

        internal fun byteSizeOf(data: CachedCursorData): Long = data.argbPixels.size.toLong() * 4L

        fun validateAndConvert(image: FfiCursorImage): CachedCursorData? {
            val w = image.width.toInt()
            val h = image.height.toInt()
            if (w !in 1..MAX_CURSOR_DIM || h !in 1..MAX_CURSOR_DIM) {
                return null
            }
            val expectedBytes = w.toLong() * h.toLong() * 4L
            if (image.rgba.size.toLong() != expectedBytes) {
                return null
            }
            val hx = image.hotspotX.toInt().coerceIn(0, w - 1)
            val hy = image.hotspotY.toInt().coerceIn(0, h - 1)

            val pixels = IntArray(w * h)
            val rgba = image.rgba
            var src = 0
            for (i in pixels.indices) {
                val r = rgba[src++].toInt() and 0xFF
                val g = rgba[src++].toInt() and 0xFF
                val b = rgba[src++].toInt() and 0xFF
                val a = rgba[src++].toInt() and 0xFF
                pixels[i] = (a shl 24) or (r shl 16) or (g shl 8) or b
            }
            return CachedCursorData(
                cursorHash = image.cursorHash,
                width = w,
                height = h,
                hotspotX = hx,
                hotspotY = hy,
                argbPixels = pixels,
            )
        }
    }

    private val map = LinkedHashMap<ULong, CachedCursorData>(maxEntries.coerceAtLeast(1), 0.75f, true)
    private var totalBytes: Long = 0L

    @Synchronized
    fun put(image: FfiCursorImage): Boolean {
        val converted = validateAndConvert(image) ?: return false
        val newBytes = byteSizeOf(converted)
        if (newBytes > maxBytes) return false
        val prev = map.remove(image.cursorHash)
        if (prev != null) {
            totalBytes = (totalBytes - byteSizeOf(prev)).coerceAtLeast(0L)
        }
        map[image.cursorHash] = converted
        totalBytes += newBytes
        val it = map.entries.iterator()
        while (it.hasNext() && (map.size > maxEntries || totalBytes > maxBytes)) {
            val eldest = it.next()
            totalBytes = (totalBytes - byteSizeOf(eldest.value)).coerceAtLeast(0L)
            it.remove()
        }
        return true
    }

    @Synchronized
    fun get(cursorHash: ULong): CachedCursorData? = map[cursorHash]

    @Synchronized
    fun size(): Int = map.size

    @Synchronized
    fun totalBytes(): Long = totalBytes

    @Synchronized
    fun clear() {
        map.clear()
        totalBytes = 0L
    }
}

data class CursorSnapshot(
    val visible: Boolean = true,
    val normX: Float = 0.5f,
    val normY: Float = 0.5f,
    val cursorHash: ULong = 0u,
    val cachedCursor: CachedCursorData? = null,
)

/**
 * Pure Kotlin state tracker for the 120Hz local cursor overlay.
 *
 * - Supports `CURSOR_IMAGE` arriving before `CURSOR_STATE`.
 * - Applies immediate 0ms local trackpad delta without waiting for host round-trip.
 * - Falls back to default arrow rendering when `cursorHash` misses the cache.
 */
class CursorStateModel(
    val cache: CursorLruCache = CursorLruCache(),
    private val clockMs: () -> Long = { System.nanoTime() / 1_000_000L },
) {
    companion object {
        private const val LOCAL_OVERRIDE_WINDOW_MS = 120L
        private const val MAX_OVERRIDE_WINDOW_MS = 600L
        private const val RTT_OVERRIDE_MARGIN_MS = 80.0
    }

    private var visible: Boolean = true
    private var normX: Float = 0.5f
    private var normY: Float = 0.5f
    private var cursorHash: ULong = 0u
    private var lastLocalMoveMs: Long = 0L
    private var localPositionLocked: Boolean = false

    @Volatile
    private var ewmaRttMs: Double = 0.0

    @Volatile
    private var onInvalidate: (() -> Unit)? = null

    @Volatile
    private var onHostJump: ((Float, Float) -> Unit)? = null

    fun setInvalidateListener(listener: (() -> Unit)?) {
        onInvalidate = listener
    }

    fun setHostJumpListener(listener: ((Float, Float) -> Unit)?) {
        onHostJump = listener
    }

    fun updateEwmaRttMs(rttMs: Double) {
        ewmaRttMs = if (rttMs.isFinite() && rttMs > 0.0) rttMs else 0.0
    }

    /**
     * Locks `normX`/`normY` against asynchronous host `CURSOR_STATE` echoes while the Radial
     * Virtual Mouse is expanded so the built-in 10:30 arrow and dispatched click coordinates never
     * split-brain during rapid clicks or edge shifts. `visible` and `cursorHash` still update.
     */
    @Synchronized
    fun setLocalPositionLocked(locked: Boolean) {
        localPositionLocked = locked
        if (locked) {
            lastLocalMoveMs = clockMs()
        }
    }

    internal fun currentOverrideWindowMs(): Long {
        val rtt = ewmaRttMs
        if (!rtt.isFinite() || rtt <= 0.0) return LOCAL_OVERRIDE_WINDOW_MS
        return maxOf(LOCAL_OVERRIDE_WINDOW_MS, (rtt + RTT_OVERRIDE_MARGIN_MS).toLong())
            .coerceAtMost(MAX_OVERRIDE_WINDOW_MS)
    }

    fun onCursorImage(image: FfiCursorImage): Boolean {
        val accepted = cache.put(image)
        val shouldInvalidate = accepted && synchronized(this) { image.cursorHash == cursorHash }
        if (shouldInvalidate) {
            onInvalidate?.invoke()
        }
        return accepted
    }

    fun onCursorState(state: FfiCursorState) {
        val now = clockMs()
        val jumpedTo: Pair<Float, Float>? = synchronized(this) {
            visible = state.visible
            cursorHash = state.cursorHash
            var jump: Pair<Float, Float>? = null
            if (!localPositionLocked &&
                (lastLocalMoveMs == 0L || (now - lastLocalMoveMs) >= currentOverrideWindowMs())
            ) {
                val nextX = (state.x.toFloat() / 65535f).coerceIn(0f, 1f)
                val nextY = (state.y.toFloat() / 65535f).coerceIn(0f, 1f)
                if (kotlin.math.abs(nextX - normX) > 0.002f || kotlin.math.abs(nextY - normY) > 0.002f) {
                    jump = nextX to nextY
                }
                normX = nextX
                normY = nextY
            }
            jump
        }
        // Invoke listeners outside lock to avoid contention with Render/UI onDraw -> snapshot()
        onInvalidate?.invoke()
        jumpedTo?.let { (jx, jy) -> onHostJump?.invoke(jx, jy) }
    }

    fun applyLocalDelta(dxNorm: Float, dyNorm: Float) {
        if (!dxNorm.isFinite() || !dyNorm.isFinite()) return
        synchronized(this) {
            normX = (normX + dxNorm).coerceIn(0f, 1f)
            normY = (normY + dyNorm).coerceIn(0f, 1f)
            lastLocalMoveMs = clockMs()
        }
        onInvalidate?.invoke()
    }

    fun applyLocalAbsolute(newNormX: Float, newNormY: Float) {
        if (!newNormX.isFinite() || !newNormY.isFinite()) return
        synchronized(this) {
            normX = newNormX.coerceIn(0f, 1f)
            normY = newNormY.coerceIn(0f, 1f)
            lastLocalMoveMs = clockMs()
        }
        onInvalidate?.invoke()
    }

    fun resetForNewSession() {
        cache.clear()
        synchronized(this) {
            visible = true
            cursorHash = 0u
            lastLocalMoveMs = 0L
            localPositionLocked = false
            ewmaRttMs = 0.0
        }
        onInvalidate?.invoke()
    }

    @Synchronized
    fun currentNormalizedPos(): Pair<Float, Float> = normX to normY

    @Synchronized
    fun snapshot(): CursorSnapshot {
        val cached = if (cursorHash != 0uL) cache.get(cursorHash) else null
        return CursorSnapshot(
            visible = visible,
            normX = normX,
            normY = normY,
            cursorHash = cursorHash,
            cachedCursor = cached,
        )
    }
}
