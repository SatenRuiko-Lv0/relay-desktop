package com.remotedesktop.client.bridge

import java.nio.ByteBuffer

/**
 * JNI bridge for zero-copy Rust -> Android `DirectByteBuffer` video frame pulling.
 *
 * Keeps `isAvailable == false` safely in pure JVM/Robolectric unit tests where the native `.so`
 * is absent, allowing `MediaPipeline` to fall back transparently to UniFFI `onVideoFrame`.
 */
object NativeVideoPull {
    const val STATUS_TIMEOUT: Int = 0
    const val STATUS_FRAME: Int = 1
    const val STATUS_DISCONTINUITY: Int = 2
    const val STATUS_CLOSED: Int = -1
    const val STATUS_BUFFER_TOO_SMALL: Int = -2

    val isAvailable: Boolean = runCatching {
        System.loadLibrary("core_client_ffi")
        true
    }.getOrDefault(false)

    @JvmStatic
    external fun nativePollFrame(
        handle: Long,
        dst: ByteBuffer,
        metaOut: LongArray,
        timeoutMs: Int,
    ): Int
}
