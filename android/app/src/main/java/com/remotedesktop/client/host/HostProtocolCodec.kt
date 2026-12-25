package com.remotedesktop.client.host

import java.io.ByteArrayOutputStream
import java.io.DataInputStream
import java.io.DataOutputStream
import java.io.EOFException
import java.io.IOException
import java.io.InputStream
import java.io.OutputStream
import java.nio.ByteBuffer
import java.nio.charset.StandardCharsets

/**
 * Length-prefixed binary IPC codec shared between [AndroidHostService] (app process) and
 * [RootHostDaemon] (privileged `su` + `app_process` process).
 *
 * Frame format: `u32 BE len` (counts type + payload) | `u8 type` | `payload[len - 1]`.
 */
object HostProtocolCodec {
    const val MAX_FRAME_BYTES = 4 * 1024 * 1024

    // Daemon -> Service
    const val MSG_VIDEO_CONFIG: Byte = 0x01
    const val MSG_VIDEO_FRAME: Byte = 0x02
    const val MSG_PREVIEW_JPEG: Byte = 0x03
    const val MSG_HOST_STATUS: Byte = 0x04
    const val MSG_HEARTBEAT_ACK: Byte = 0x05
    const val MSG_LOG: Byte = 0x06
    const val MSG_AUTH_NONCE: Byte = 0x07

    // Service -> Daemon
    const val CMD_TOUCH: Byte = 0x10
    const val CMD_MOUSE_ABS: Byte = 0x11
    const val CMD_MOUSE_BUTTON: Byte = 0x12
    const val CMD_MOUSE_WHEEL: Byte = 0x13
    const val CMD_KEY: Byte = 0x14
    const val CMD_UNICODE: Byte = 0x15
    const val CMD_REQUEST_IDR: Byte = 0x16
    const val CMD_DISPLAY_CONFIG: Byte = 0x17
    const val CMD_QUALITY_CONFIG: Byte = 0x18
    const val CMD_SCREEN_POWER: Byte = 0x19
    const val CMD_SYSTEM_ACTION: Byte = 0x1A
    const val CMD_PREVIEW_WATCH: Byte = 0x1B
    const val CMD_START_STREAM: Byte = 0x1C
    const val CMD_STOP_STREAM: Byte = 0x1D
    const val CMD_CLIPBOARD: Byte = 0x1E
    const val CMD_SHUTDOWN: Byte = 0x1F
    const val CMD_PASTE: Byte = 0x20

    // Codec tags
    const val CODEC_H264: Byte = 0
    const val CODEC_HEVC: Byte = 1

    // Touch phase tags
    const val TOUCH_DOWN: Byte = 0
    const val TOUCH_MOVE: Byte = 1
    const val TOUCH_UP: Byte = 2
    const val TOUCH_CANCEL: Byte = 3

    // Mouse button tags
    const val BTN_LEFT: Byte = 0
    const val BTN_RIGHT: Byte = 1
    const val BTN_MIDDLE: Byte = 2

    // Screen state tags
    const val SCREEN_ACTIVE: Byte = 0
    const val SCREEN_LOCKED: Byte = 1
    const val SCREEN_OFF: Byte = 2

    // System action tags
    const val ACTION_LOCK: Byte = 0
    const val ACTION_RESTART: Byte = 1
    const val ACTION_SHUTDOWN: Byte = 2
    const val ACTION_QUERY_LOCK: Byte = 3
    const val ACTION_UNLOCK: Byte = 4

    data class Frame(val type: Byte, val payload: ByteArray)

    data class TouchPointData(
        val id: Int,
        val phase: Byte,
        val normX: Int,
        val normY: Int,
    )

    data class VideoConfigData(
        val codec: Byte,
        val width: Int,
        val height: Int,
        val fps: Int,
        val extradata: ByteArray,
    )

    data class VideoFrameData(
        val timestampUs: Long,
        val isIdr: Boolean,
        val data: ByteArray,
    )

    data class PreviewJpegData(
        val width: Int,
        val height: Int,
        val locked: Boolean,
        val screenState: Byte,
        val jpeg: ByteArray,
    )

    data class HostStatusData(
        val width: Int,
        val height: Int,
        val fps: Int,
        val locked: Boolean,
        val screenState: Byte,
    )

    data class DisplayConfigData(
        val maxLongEdge: Int,
        val fps: Int,
    )

    data class QualityConfigData(
        val bitrateKbps: Int,
        val codec: Byte,
    )

    data class PreviewWatchData(
        val active: Boolean,
        val maxBytes: Int,
        val quality: String,
    )

    @Throws(IOException::class)
    fun writeFrame(out: OutputStream, type: Byte, payload: ByteArray) {
        val total = 1 + payload.size
        if (total > MAX_FRAME_BYTES) {
            throw IOException("IPC frame too large: $total > $MAX_FRAME_BYTES")
        }
        val header = ByteBuffer.allocate(5)
        header.putInt(total)
        header.put(type)
        synchronized(out) {
            out.write(header.array())
            if (payload.isNotEmpty()) {
                out.write(payload)
            }
            out.flush()
        }
    }

    @Throws(IOException::class)
    fun readFrame(input: InputStream): Frame? {
        val dis = if (input is DataInputStream) input else DataInputStream(input)
        val total = try {
            dis.readInt()
        } catch (_: EOFException) {
            return null
        }
        if (total < 1 || total > MAX_FRAME_BYTES) {
            throw IOException("Invalid IPC frame length: $total")
        }
        val type = dis.readByte()
        val payload = ByteArray(total - 1)
        if (payload.isNotEmpty()) {
            dis.readFully(payload)
        }
        return Frame(type, payload)
    }

    fun encodeVideoConfig(cfg: VideoConfigData): ByteArray {
        val buf = ByteArrayOutputStream(12 + cfg.extradata.size)
        val dos = DataOutputStream(buf)
        dos.writeByte(cfg.codec.toInt())
        dos.writeShort(cfg.width.coerceIn(0, 65535))
        dos.writeShort(cfg.height.coerceIn(0, 65535))
        dos.writeByte(cfg.fps.coerceIn(0, 255))
        dos.writeInt(cfg.extradata.size)
        if (cfg.extradata.isNotEmpty()) dos.write(cfg.extradata)
        return buf.toByteArray()
    }

    fun decodeVideoConfig(payload: ByteArray): VideoConfigData {
        val bb = ByteBuffer.wrap(payload)
        val codec = bb.get()
        val w = bb.short.toInt() and 0xFFFF
        val h = bb.short.toInt() and 0xFFFF
        val fps = bb.get().toInt() and 0xFF
        val extraLen = bb.int
        require(extraLen >= 0 && extraLen <= bb.remaining()) { "Invalid extradata length: $extraLen" }
        val extra = ByteArray(extraLen)
        if (extraLen > 0) bb.get(extra)
        return VideoConfigData(codec, w, h, fps, extra)
    }

    fun encodeVideoFrame(frame: VideoFrameData): ByteArray {
        val buf = ByteArray(9 + frame.data.size)
        val bb = ByteBuffer.wrap(buf)
        bb.putLong(frame.timestampUs)
        bb.put(if (frame.isIdr) 1 else 0)
        bb.put(frame.data)
        return buf
    }

    fun decodeVideoFrame(payload: ByteArray): VideoFrameData {
        require(payload.size >= 9) { "VideoFrame payload too short: ${payload.size}" }
        val bb = ByteBuffer.wrap(payload)
        val ts = bb.long
        val isIdr = bb.get().toInt() != 0
        val data = ByteArray(bb.remaining())
        bb.get(data)
        return VideoFrameData(ts, isIdr, data)
    }

    fun encodePreviewJpeg(preview: PreviewJpegData): ByteArray {
        val buf = ByteArray(10 + preview.jpeg.size)
        val bb = ByteBuffer.wrap(buf)
        bb.putShort(preview.width.coerceIn(0, 65535).toShort())
        bb.putShort(preview.height.coerceIn(0, 65535).toShort())
        bb.put(if (preview.locked) 1 else 0)
        bb.put(preview.screenState)
        bb.putInt(preview.jpeg.size)
        if (preview.jpeg.isNotEmpty()) bb.put(preview.jpeg)
        return buf
    }

    fun decodePreviewJpeg(payload: ByteArray): PreviewJpegData {
        require(payload.size >= 10) { "PreviewJpeg payload too short: ${payload.size}" }
        val bb = ByteBuffer.wrap(payload)
        val w = bb.short.toInt() and 0xFFFF
        val h = bb.short.toInt() and 0xFFFF
        val locked = bb.get().toInt() != 0
        val screenState = bb.get()
        val len = bb.int
        require(len >= 0 && len <= bb.remaining()) { "Invalid preview jpeg length: $len" }
        val jpeg = ByteArray(len)
        if (len > 0) bb.get(jpeg)
        return PreviewJpegData(w, h, locked, screenState, jpeg)
    }

    fun encodeHostStatus(st: HostStatusData): ByteArray {
        val bb = ByteBuffer.allocate(7)
        bb.putShort(st.width.coerceIn(0, 65535).toShort())
        bb.putShort(st.height.coerceIn(0, 65535).toShort())
        bb.put(st.fps.coerceIn(0, 255).toByte())
        bb.put(if (st.locked) 1 else 0)
        bb.put(st.screenState)
        return bb.array()
    }

    fun decodeHostStatus(payload: ByteArray): HostStatusData {
        require(payload.size >= 7) { "HostStatus payload too short: ${payload.size}" }
        val bb = ByteBuffer.wrap(payload)
        return HostStatusData(
            width = bb.short.toInt() and 0xFFFF,
            height = bb.short.toInt() and 0xFFFF,
            fps = bb.get().toInt() and 0xFF,
            locked = bb.get().toInt() != 0,
            screenState = bb.get(),
        )
    }

    fun encodeTouch(points: List<TouchPointData>): ByteArray {
        val capped = points.take(10)
        val bb = ByteBuffer.allocate(1 + capped.size * 9)
        bb.put(capped.size.toByte())
        for (pt in capped) {
            bb.putInt(pt.id)
            bb.put(pt.phase)
            bb.putShort(pt.normX.coerceIn(0, 65535).toShort())
            bb.putShort(pt.normY.coerceIn(0, 65535).toShort())
        }
        return bb.array()
    }

    fun decodeTouch(payload: ByteArray): List<TouchPointData> {
        if (payload.isEmpty()) return emptyList()
        val bb = ByteBuffer.wrap(payload)
        val count = (bb.get().toInt() and 0xFF).coerceAtMost(10)
        val out = ArrayList<TouchPointData>(count)
        repeat(count) {
            if (bb.remaining() < 9) return@repeat
            val id = bb.int
            val phase = bb.get()
            val nx = bb.short.toInt() and 0xFFFF
            val ny = bb.short.toInt() and 0xFFFF
            out.add(TouchPointData(id, phase, nx, ny))
        }
        return out
    }

    fun encodeMouseAbs(x: Int, y: Int): ByteArray {
        val bb = ByteBuffer.allocate(4)
        bb.putShort(x.coerceIn(0, 65535).toShort())
        bb.putShort(y.coerceIn(0, 65535).toShort())
        return bb.array()
    }

    fun decodeMouseAbs(payload: ByteArray): Pair<Int, Int> {
        require(payload.size >= 4)
        val bb = ByteBuffer.wrap(payload)
        return (bb.short.toInt() and 0xFFFF) to (bb.short.toInt() and 0xFFFF)
    }

    fun encodeMouseButton(button: Byte, pressed: Boolean): ByteArray =
        byteArrayOf(button, if (pressed) 1 else 0)

    fun decodeMouseButton(payload: ByteArray): Pair<Byte, Boolean> {
        require(payload.size >= 2)
        return payload[0] to (payload[1].toInt() != 0)
    }

    fun encodeMouseWheel(dx: Int, dy: Int): ByteArray {
        val bb = ByteBuffer.allocate(4)
        bb.putShort(dx.coerceIn(Short.MIN_VALUE.toInt(), Short.MAX_VALUE.toInt()).toShort())
        bb.putShort(dy.coerceIn(Short.MIN_VALUE.toInt(), Short.MAX_VALUE.toInt()).toShort())
        return bb.array()
    }

    fun decodeMouseWheel(payload: ByteArray): Pair<Int, Int> {
        require(payload.size >= 4)
        val bb = ByteBuffer.wrap(payload)
        return bb.short.toInt() to bb.short.toInt()
    }

    fun encodeKey(scancode: Int, vk: Int, pressed: Boolean, modifiers: Int): ByteArray {
        val bb = ByteBuffer.allocate(6)
        bb.putShort(scancode.toShort())
        bb.putShort(vk.toShort())
        bb.put(if (pressed) 1 else 0)
        bb.put(modifiers.toByte())
        return bb.array()
    }

    fun decodeKey(payload: ByteArray): KeyEventData {
        require(payload.size >= 6)
        val bb = ByteBuffer.wrap(payload)
        return KeyEventData(
            scancode = bb.short.toInt() and 0xFFFF,
            vk = bb.short.toInt() and 0xFFFF,
            pressed = bb.get().toInt() != 0,
            modifiers = bb.get().toInt() and 0xFF,
        )
    }

    data class KeyEventData(
        val scancode: Int,
        val vk: Int,
        val pressed: Boolean,
        val modifiers: Int,
    )

    fun encodeUtf8(text: String): ByteArray = text.toByteArray(StandardCharsets.UTF_8)

    fun decodeUtf8(payload: ByteArray): String = String(payload, StandardCharsets.UTF_8)

    fun encodeDisplayConfig(maxLongEdge: Int, fps: Int): ByteArray {
        val bb = ByteBuffer.allocate(3)
        bb.putShort(maxLongEdge.coerceIn(0, 65535).toShort())
        bb.put(fps.coerceIn(0, 255).toByte())
        return bb.array()
    }

    fun decodeDisplayConfig(payload: ByteArray): DisplayConfigData {
        require(payload.size >= 3)
        val bb = ByteBuffer.wrap(payload)
        return DisplayConfigData(
            maxLongEdge = bb.short.toInt() and 0xFFFF,
            fps = bb.get().toInt() and 0xFF,
        )
    }

    fun encodeQualityConfig(bitrateKbps: Int, codec: Byte): ByteArray {
        val bb = ByteBuffer.allocate(5)
        bb.putInt(bitrateKbps)
        bb.put(codec)
        return bb.array()
    }

    fun decodeQualityConfig(payload: ByteArray): QualityConfigData {
        require(payload.size >= 5)
        val bb = ByteBuffer.wrap(payload)
        return QualityConfigData(bb.int, bb.get())
    }

    fun encodeSystemAction(action: Byte, credential: String = ""): ByteArray {
        val credBytes = credential.toByteArray(StandardCharsets.UTF_8)
        val bb = ByteBuffer.allocate(1 + credBytes.size)
        bb.put(action)
        if (credBytes.isNotEmpty()) bb.put(credBytes)
        return bb.array()
    }

    fun decodeSystemAction(payload: ByteArray): Pair<Byte, String> {
        require(payload.isNotEmpty())
        val action = payload[0]
        val cred = if (payload.size > 1) {
            String(payload, 1, payload.size - 1, StandardCharsets.UTF_8)
        } else {
            ""
        }
        return action to cred
    }

    fun encodePreviewWatch(active: Boolean, maxBytes: Int, quality: String): ByteArray {
        val qBytes = quality.toByteArray(StandardCharsets.UTF_8)
        val bb = ByteBuffer.allocate(5 + qBytes.size)
        bb.put(if (active) 1 else 0)
        bb.putInt(maxBytes)
        if (qBytes.isNotEmpty()) bb.put(qBytes)
        return bb.array()
    }

    fun decodePreviewWatch(payload: ByteArray): PreviewWatchData {
        require(payload.size >= 5)
        val bb = ByteBuffer.wrap(payload)
        val active = bb.get().toInt() != 0
        val maxBytes = bb.int
        val qBytes = ByteArray(bb.remaining())
        if (qBytes.isNotEmpty()) bb.get(qBytes)
        return PreviewWatchData(active, maxBytes, String(qBytes, StandardCharsets.UTF_8))
    }

    /**
     * Pure-JVM Windows Virtual-Key (`VK_*`) -> Android `KeyEvent.KEYCODE_*` mapper.
     * Constants match `android.view.KeyEvent` exactly so unit tests run without Robolectric.
     */
    object VkToAndroidKeyMapper {
        const val KEYCODE_HOME = 3
        const val KEYCODE_BACK = 4
        const val KEYCODE_0 = 7
        const val KEYCODE_DPAD_UP = 19
        const val KEYCODE_DPAD_DOWN = 20
        const val KEYCODE_DPAD_LEFT = 21
        const val KEYCODE_DPAD_RIGHT = 22
        const val KEYCODE_VOLUME_UP = 24
        const val KEYCODE_VOLUME_DOWN = 25
        const val KEYCODE_POWER = 26
        const val KEYCODE_A = 29
        const val KEYCODE_COMMA = 55
        const val KEYCODE_PERIOD = 56
        const val KEYCODE_ALT_LEFT = 57
        const val KEYCODE_SHIFT_LEFT = 59
        const val KEYCODE_TAB = 61
        const val KEYCODE_SPACE = 62
        const val KEYCODE_ENTER = 66
        const val KEYCODE_DEL = 67
        const val KEYCODE_GRAVE = 68
        const val KEYCODE_MINUS = 69
        const val KEYCODE_EQUALS = 70
        const val KEYCODE_LEFT_BRACKET = 71
        const val KEYCODE_RIGHT_BRACKET = 72
        const val KEYCODE_BACKSLASH = 73
        const val KEYCODE_SEMICOLON = 74
        const val KEYCODE_APOSTROPHE = 75
        const val KEYCODE_SLASH = 76
        const val KEYCODE_ESCAPE = 111
        const val KEYCODE_FORWARD_DEL = 112
        const val KEYCODE_CTRL_LEFT = 113
        const val KEYCODE_MOVE_HOME = 122
        const val KEYCODE_MOVE_END = 123
        const val KEYCODE_VOLUME_MUTE = 164
        const val KEYCODE_APP_SWITCH = 187
        const val KEYCODE_SLEEP = 223
        const val KEYCODE_WAKEUP = 224
        const val KEYCODE_PASTE = 279

        fun mapVkToAndroidKeyCode(vk: Int): Int = when (vk) {
            // Android navigation & hardware actions
            0xA6 -> KEYCODE_BACK            // VK_BROWSER_BACK
            0xAC -> KEYCODE_HOME            // VK_BROWSER_HOME
            0x7C -> KEYCODE_APP_SWITCH      // VK_F13 -> Recents
            0xAE -> KEYCODE_VOLUME_DOWN     // VK_VOLUME_DOWN
            0xAF -> KEYCODE_VOLUME_UP       // VK_VOLUME_UP
            0xAD -> KEYCODE_VOLUME_MUTE     // VK_VOLUME_MUTE
            0x5F -> KEYCODE_SLEEP           // VK_SLEEP
            0x1B -> KEYCODE_BACK            // VK_ESCAPE -> Back on Android
            // Core editing / navigation keys
            0x08 -> KEYCODE_DEL
            0x09 -> KEYCODE_TAB
            0x0D -> KEYCODE_ENTER
            0x10, 0xA0, 0xA1 -> KEYCODE_SHIFT_LEFT
            0x11, 0xA2, 0xA3 -> KEYCODE_CTRL_LEFT
            0x12, 0xA4, 0xA5 -> KEYCODE_ALT_LEFT
            0x20 -> KEYCODE_SPACE
            0x23 -> KEYCODE_MOVE_END
            0x24 -> KEYCODE_MOVE_HOME
            0x25 -> KEYCODE_DPAD_LEFT
            0x26 -> KEYCODE_DPAD_UP
            0x27 -> KEYCODE_DPAD_RIGHT
            0x28 -> KEYCODE_DPAD_DOWN
            0x2E -> KEYCODE_FORWARD_DEL
            // Digits 0-9
            in 0x30..0x39 -> KEYCODE_0 + (vk - 0x30)
            // Letters A-Z
            in 0x41..0x5A -> KEYCODE_A + (vk - 0x41)
            // Common US punctuation
            0xBA -> KEYCODE_SEMICOLON
            0xBB -> KEYCODE_EQUALS
            0xBC -> KEYCODE_COMMA
            0xBD -> KEYCODE_MINUS
            0xBE -> KEYCODE_PERIOD
            0xBF -> KEYCODE_SLASH
            0xC0 -> KEYCODE_GRAVE
            0xDB -> KEYCODE_LEFT_BRACKET
            0xDC -> KEYCODE_BACKSLASH
            0xDD -> KEYCODE_RIGHT_BRACKET
            0xDE -> KEYCODE_APOSTROPHE
            else -> 0
        }
    }

    /**
     * Pure-JVM multi-touch state tracker converting normalized `0..65535` touch batches into
     * ordered Android `MotionEvent` actions (`ACTION_DOWN`, `ACTION_POINTER_DOWN`, `ACTION_MOVE`,
     * `ACTION_POINTER_UP`, `ACTION_UP`, `ACTION_CANCEL`).
     */
    class TouchStateTracker {
        companion object {
            const val ACTION_DOWN = 0
            const val ACTION_UP = 1
            const val ACTION_MOVE = 2
            const val ACTION_CANCEL = 3
            const val ACTION_POINTER_DOWN = 5
            const val ACTION_POINTER_UP = 6
            const val ACTION_POINTER_INDEX_SHIFT = 8
        }

        data class PointerSnapshot(val id: Int, val x: Float, val y: Float)

        data class TouchDispatchOp(
            val action: Int,
            val downTimeMs: Long,
            val eventTimeMs: Long,
            val pointers: List<PointerSnapshot>,
        )

        private val activePointers = LinkedHashMap<Int, PointerSnapshot>()
        private var currentDownTimeMs: Long = 0L

        fun activeCount(): Int = activePointers.size

        fun clear() {
            activePointers.clear()
            currentDownTimeMs = 0L
        }

        fun process(
            points: List<TouchPointData>,
            displayWidth: Int,
            displayHeight: Int,
            eventTimeMs: Long,
        ): List<TouchDispatchOp> {
            val w = displayWidth.coerceAtLeast(1).toFloat()
            val h = displayHeight.coerceAtLeast(1).toFloat()
            val ops = ArrayList<TouchDispatchOp>()
            var needsMove = false

            for (pt in points) {
                val px = (pt.normX.coerceIn(0, 65535) / 65535f) * (w - 1f).coerceAtLeast(0f)
                val py = (pt.normY.coerceIn(0, 65535) / 65535f) * (h - 1f).coerceAtLeast(0f)
                when (pt.phase) {
                    TOUCH_DOWN -> {
                        if (activePointers.containsKey(pt.id)) {
                            // Duplicate DOWN for an already-active pointer: treat as MOVE rather
                            // than emitting an invalid ACTION_POINTER_DOWN (even with 1 pointer).
                            activePointers[pt.id] = PointerSnapshot(pt.id, px, py)
                            needsMove = true
                        } else {
                            val wasEmpty = activePointers.isEmpty()
                            activePointers[pt.id] = PointerSnapshot(pt.id, px, py)
                            if (wasEmpty) {
                                currentDownTimeMs = eventTimeMs
                                ops.add(
                                    TouchDispatchOp(
                                        action = ACTION_DOWN,
                                        downTimeMs = currentDownTimeMs,
                                        eventTimeMs = eventTimeMs,
                                        pointers = activePointers.values.toList(),
                                    ),
                                )
                            } else {
                                val idx = activePointers.keys.indexOf(pt.id)
                                ops.add(
                                    TouchDispatchOp(
                                        action = ACTION_POINTER_DOWN or (idx shl ACTION_POINTER_INDEX_SHIFT),
                                        downTimeMs = currentDownTimeMs,
                                        eventTimeMs = eventTimeMs,
                                        pointers = activePointers.values.toList(),
                                    ),
                                )
                            }
                        }
                    }

                    TOUCH_MOVE -> {
                        if (activePointers.containsKey(pt.id)) {
                            activePointers[pt.id] = PointerSnapshot(pt.id, px, py)
                            needsMove = true
                        }
                    }

                    TOUCH_UP -> {
                        if (activePointers.containsKey(pt.id)) {
                            val idx = activePointers.keys.indexOf(pt.id)
                            activePointers[pt.id] = PointerSnapshot(pt.id, px, py)
                            val snapshot = activePointers.values.toList()
                            val action = if (snapshot.size == 1) {
                                ACTION_UP
                            } else {
                                ACTION_POINTER_UP or (idx shl ACTION_POINTER_INDEX_SHIFT)
                            }
                            ops.add(
                                TouchDispatchOp(
                                    action = action,
                                    downTimeMs = currentDownTimeMs,
                                    eventTimeMs = eventTimeMs,
                                    pointers = snapshot,
                                ),
                            )
                            activePointers.remove(pt.id)
                            if (activePointers.isEmpty()) currentDownTimeMs = 0L
                        }
                    }

                    TOUCH_CANCEL -> {
                        if (activePointers.isNotEmpty()) {
                            ops.add(
                                TouchDispatchOp(
                                    action = ACTION_CANCEL,
                                    downTimeMs = currentDownTimeMs,
                                    eventTimeMs = eventTimeMs,
                                    pointers = activePointers.values.toList(),
                                ),
                            )
                            activePointers.clear()
                            currentDownTimeMs = 0L
                        }
                    }
                }
            }

            if (needsMove && activePointers.isNotEmpty()) {
                ops.add(
                    TouchDispatchOp(
                        action = ACTION_MOVE,
                        downTimeMs = currentDownTimeMs,
                        eventTimeMs = eventTimeMs,
                        pointers = activePointers.values.toList(),
                    ),
                )
            }
            return ops
        }
    }
}
