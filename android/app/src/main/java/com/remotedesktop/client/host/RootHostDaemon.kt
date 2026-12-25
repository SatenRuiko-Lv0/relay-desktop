package com.remotedesktop.client.host

import android.content.ClipData
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.Canvas
import android.graphics.Rect
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.net.LocalSocket
import android.net.LocalSocketAddress
import android.os.Build
import android.os.Bundle
import android.os.IBinder
import android.os.Looper
import android.os.SystemClock
import android.view.InputDevice
import android.view.InputEvent
import android.view.KeyCharacterMap
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.Surface
import dalvik.system.PathClassLoader
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.InputStream
import java.io.OutputStream
import java.lang.reflect.Method
import java.nio.ByteBuffer
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicReference
import kotlin.math.max
import kotlin.math.roundToInt
import kotlin.system.exitProcess

/**
 * Privileged Android Root daemon executed via `su` + `app_process` from the SAME unified APK.
 *
 * Responsibilities:
 * - Connect to [AndroidHostService]'s abstract [LocalSocket] IPC channel.
 * - Capture screen using a 3-tier VirtualDisplay strategy (SurfaceControl -> DisplayManager -> screencap PNG).
 * - Hardware-encode H.264/HEVC ONLY while `streamingActive` (0% standby CPU).
 * - Inject multi-touch, mouse, wheel, keyboard, and clipboard/Unicode input via `InputManagerGlobal` / `InputManager`.
 * - Support screen-off power saving (`SurfaceControl.setDisplayPowerMode` / `DisplayControl`) and Lock/Unlock/Reboot/Shutdown.
 * - Publish low-rate JPEG preview frames when requested by directory preview watchers.
 */
object RootHostDaemon {
    private const val POWER_MODE_OFF = 0
    private const val POWER_MODE_NORMAL = 2
    private const val MAX_PREVIEW_DEFAULT = 128_000

    private val running = AtomicBoolean(true)
    private val streamingActive = AtomicBoolean(false)
    private val encoderRebuildNeeded = AtomicBoolean(false)
    private val idrRequested = AtomicBoolean(false)
    private val screenOffRequested = AtomicBoolean(false)
    private val stateMonitor = Any()
    private val unlockExecutor = Executors.newSingleThreadExecutor { r ->
        Thread(r, "rp-root-unlock").apply { isDaemon = true }
    }
    private val unlocking = AtomicBoolean(false)

    @Volatile
    private var displayControlLoaded = false
    @Volatile
    private var displayControlGetIds: Method? = null
    @Volatile
    private var displayControlGetToken: Method? = null
    @Volatile
    private var surfaceControlSetPowerMode: Method? = null

    private fun wakeWorkerLoops() {
        synchronized(stateMonitor) {
            @Suppress("PLATFORM_CLASS_MAPPED_TO_KOTLIN")
            (stateMonitor as Object).notifyAll()
        }
    }

    private val maxLongEdge = AtomicInteger(1080)
    private val targetFps = AtomicInteger(60)
    private val bitrateKbps = AtomicInteger(6000)
    private val codecTag = AtomicInteger(HostProtocolCodec.CODEC_H264.toInt())

    private val displayWidth = AtomicInteger(1080)
    private val displayHeight = AtomicInteger(2400)
    private val displayRotation = AtomicInteger(0)

    private val previewActive = AtomicBoolean(false)
    private val previewMaxBytes = AtomicInteger(MAX_PREVIEW_DEFAULT)

    private val touchTracker = HostProtocolCodec.TouchStateTracker()
    private val mouseNormX = AtomicInteger(32768)
    private val mouseNormY = AtomicInteger(32768)
    private val mouseLeftDown = AtomicBoolean(false)
    private var mouseDownTimeMs: Long = 0L

    private val outRef = AtomicReference<OutputStream?>(null)
    private var inputMgr: Any? = null
    private var injectMethod: Method? = null

    @JvmStatic
    fun main(args: Array<String>) {
        var exitCode = 0
        try {
            if (args.isEmpty()) {
                System.err.println("RootHostDaemon: missing socket name argument")
                exitCode = 1
                return
            }
            val socketName = args[0]
            if (args.size >= 2) maxLongEdge.set(args[1].toIntOrNull()?.coerceIn(480, 2560) ?: 1080)
            if (args.size >= 3) targetFps.set(args[2].toIntOrNull()?.coerceIn(15, 120) ?: 60)
            if (args.size >= 4) bitrateKbps.set(args[3].toIntOrNull()?.coerceIn(1000, 25000) ?: 6000)
            val noncePath = args.getOrNull(4)?.takeIf { it.isNotBlank() }

            try {
                @Suppress("DEPRECATION")
                if (Looper.myLooper() == null) Looper.prepareMainLooper()
            } catch (_: Throwable) {
                // Best-effort on hidden app_process environment
            }

            initInputInjector()
            refreshDisplayMetrics()

            val socket = LocalSocket()
            try {
                socket.connect(LocalSocketAddress(socketName, LocalSocketAddress.Namespace.ABSTRACT))
            } catch (t: Throwable) {
                System.err.println("RootHostDaemon: socket connect failed: ${t.message}")
                exitCode = 1
                return
            }

            val input: InputStream = socket.inputStream
            val output: OutputStream = socket.outputStream
            outRef.set(output)

            if (noncePath != null) {
                val nonceFile = File(noncePath)
                val nonce = runCatching { nonceFile.readBytes() }.getOrNull()
                runCatching { nonceFile.delete() }
                if (nonce == null || nonce.size != 32) {
                    System.err.println("RootHostDaemon: invalid auth nonce file")
                    runCatching { socket.close() }
                    exitCode = 1
                    return
                }
                sendFrame(HostProtocolCodec.MSG_AUTH_NONCE, nonce)
            }

            sendStatus()
            sendLog("RootHostDaemon ready (${displayWidth.get()}x${displayHeight.get()}, rot=${displayRotation.get()})")

            val encodeThread = Thread({ runEncodeLoop() }, "rp-root-encode").apply {
                isDaemon = true
                start()
            }
            val previewThread = Thread({ runPreviewLoop() }, "rp-root-preview").apply {
                isDaemon = true
                start()
            }
            val monitorThread = Thread({ runDisplayMonitorLoop() }, "rp-root-display").apply {
                isDaemon = true
                start()
            }

            try {
                while (running.get()) {
                    val frame = HostProtocolCodec.readFrame(input) ?: break
                    handleCommand(frame.type, frame.payload)
                }
            } catch (t: Throwable) {
                sendLog("IPC read loop ended: ${t.message}")
            } finally {
                running.set(false)
                streamingActive.set(false)
                previewActive.set(false)
                wakeWorkerLoops()
                if (screenOffRequested.getAndSet(false)) {
                    setDisplayPowerMode(POWER_MODE_NORMAL)
                }
                encodeThread.interrupt()
                previewThread.interrupt()
                monitorThread.interrupt()
                unlockExecutor.shutdownNow()
                runCatching { encodeThread.join(500L) }
                runCatching { socket.close() }
            }
        } finally {
            // Ensure Binder/MediaCodec/non-daemon threads can never keep a zombie UID 0 JVM alive
            exitProcess(exitCode)
        }
    }

    private fun handleCommand(type: Byte, payload: ByteArray) {
        when (type) {
            HostProtocolCodec.CMD_TOUCH -> {
                val pts = HostProtocolCodec.decodeTouch(payload)
                val ops = touchTracker.process(
                    points = pts,
                    displayWidth = displayWidth.get(),
                    displayHeight = displayHeight.get(),
                    eventTimeMs = SystemClock.uptimeMillis(),
                )
                for (op in ops) {
                    injectTouchOp(op)
                }
            }

            HostProtocolCodec.CMD_MOUSE_ABS -> {
                val (nx, ny) = HostProtocolCodec.decodeMouseAbs(payload)
                mouseNormX.set(nx)
                mouseNormY.set(ny)
                if (mouseLeftDown.get()) {
                    injectSingleTouch(MotionEvent.ACTION_MOVE, mouseDownTimeMs, nx, ny)
                }
            }

            HostProtocolCodec.CMD_MOUSE_BUTTON -> {
                val (btn, pressed) = HostProtocolCodec.decodeMouseButton(payload)
                when (btn) {
                    HostProtocolCodec.BTN_LEFT -> {
                        val now = SystemClock.uptimeMillis()
                        if (pressed) {
                            mouseLeftDown.set(true)
                            mouseDownTimeMs = now
                            injectSingleTouch(MotionEvent.ACTION_DOWN, now, mouseNormX.get(), mouseNormY.get())
                        } else if (mouseLeftDown.getAndSet(false)) {
                            injectSingleTouch(MotionEvent.ACTION_UP, mouseDownTimeMs, mouseNormX.get(), mouseNormY.get())
                        }
                    }
                    HostProtocolCodec.BTN_RIGHT -> {
                        if (pressed) {
                            injectKeyTap(HostProtocolCodec.VkToAndroidKeyMapper.KEYCODE_BACK)
                        }
                    }
                    HostProtocolCodec.BTN_MIDDLE -> {
                        if (pressed) {
                            injectKeyTap(HostProtocolCodec.VkToAndroidKeyMapper.KEYCODE_HOME)
                        }
                    }
                }
            }

            HostProtocolCodec.CMD_MOUSE_WHEEL -> {
                val (dx, dy) = HostProtocolCodec.decodeMouseWheel(payload)
                if (dx != 0 || dy != 0) {
                    injectMouseWheel(dx, dy)
                }
            }

            HostProtocolCodec.CMD_KEY -> {
                val k = HostProtocolCodec.decodeKey(payload)
                val keyCode = HostProtocolCodec.VkToAndroidKeyMapper.mapVkToAndroidKeyCode(k.vk)
                if (keyCode != 0) {
                    var meta = 0
                    if ((k.modifiers and 0x01) != 0) meta = meta or KeyEvent.META_SHIFT_ON
                    if ((k.modifiers and 0x02) != 0) meta = meta or KeyEvent.META_CTRL_ON
                    if ((k.modifiers and 0x04) != 0) meta = meta or KeyEvent.META_ALT_ON
                    val now = SystemClock.uptimeMillis()
                    val ev = KeyEvent(
                        now,
                        now,
                        if (k.pressed) KeyEvent.ACTION_DOWN else KeyEvent.ACTION_UP,
                        keyCode,
                        0,
                        meta,
                        KeyCharacterMap.VIRTUAL_KEYBOARD,
                        0,
                        0,
                        InputDevice.SOURCE_KEYBOARD,
                    )
                    injectEvent(ev)
                }
            }

            HostProtocolCodec.CMD_UNICODE -> {
                val text = HostProtocolCodec.decodeUtf8(payload)
                if (text.isNotEmpty()) {
                    injectUnicodeText(text)
                }
            }

            HostProtocolCodec.CMD_REQUEST_IDR -> idrRequested.set(true)

            HostProtocolCodec.CMD_DISPLAY_CONFIG -> {
                val dc = HostProtocolCodec.decodeDisplayConfig(payload)
                var changed = false
                if (dc.maxLongEdge in 480..2560 && dc.maxLongEdge != maxLongEdge.get()) {
                    maxLongEdge.set(dc.maxLongEdge)
                    changed = true
                }
                if (dc.fps in 15..120 && dc.fps != targetFps.get()) {
                    targetFps.set(dc.fps)
                    changed = true
                }
                if (changed) encoderRebuildNeeded.set(true)
            }

            HostProtocolCodec.CMD_QUALITY_CONFIG -> {
                val qc = HostProtocolCodec.decodeQualityConfig(payload)
                var changed = false
                if (qc.bitrateKbps in 800..25000 && qc.bitrateKbps != bitrateKbps.get()) {
                    bitrateKbps.set(qc.bitrateKbps)
                    changed = true
                }
                if (qc.codec.toInt() in 0..1 && qc.codec.toInt() != codecTag.get()) {
                    codecTag.set(qc.codec.toInt())
                    changed = true
                }
                if (changed) encoderRebuildNeeded.set(true)
            }

            HostProtocolCodec.CMD_SCREEN_POWER -> {
                val powerOn = payload.isNotEmpty() && payload[0].toInt() != 0
                screenOffRequested.set(!powerOn)
                setDisplayPowerMode(if (powerOn) POWER_MODE_NORMAL else POWER_MODE_OFF)
                sendStatus()
            }

            HostProtocolCodec.CMD_SYSTEM_ACTION -> {
                val (action, cred) = HostProtocolCodec.decodeSystemAction(payload)
                handleSystemAction(action, cred)
            }

            HostProtocolCodec.CMD_CLIPBOARD -> {
                val text = HostProtocolCodec.decodeUtf8(payload)
                if (text.isNotEmpty()) {
                    setClipboardText(text)
                }
            }

            HostProtocolCodec.CMD_PASTE -> {
                injectKeyTap(HostProtocolCodec.VkToAndroidKeyMapper.KEYCODE_PASTE)
            }

            HostProtocolCodec.CMD_PREVIEW_WATCH -> {
                val pw = HostProtocolCodec.decodePreviewWatch(payload)
                previewActive.set(pw.active)
                if (pw.maxBytes > 16_000) previewMaxBytes.set(pw.maxBytes.coerceAtMost(240_000))
                wakeWorkerLoops()
            }

            HostProtocolCodec.CMD_START_STREAM -> {
                refreshDisplayMetrics()
                streamingActive.set(true)
                idrRequested.set(true)
                encoderRebuildNeeded.set(true)
                wakeWorkerLoops()
            }

            HostProtocolCodec.CMD_STOP_STREAM -> {
                streamingActive.set(false)
                touchTracker.clear()
                mouseLeftDown.set(false)
                wakeWorkerLoops()
            }

            HostProtocolCodec.CMD_SHUTDOWN -> {
                running.set(false)
                streamingActive.set(false)
                previewActive.set(false)
                wakeWorkerLoops()
            }
        }
    }

    private fun handleSystemAction(action: Byte, cred: String) {
        when (action) {
            HostProtocolCodec.ACTION_LOCK -> {
                injectKeyTap(HostProtocolCodec.VkToAndroidKeyMapper.KEYCODE_SLEEP)
                Thread.sleep(250)
                sendStatus()
            }

            HostProtocolCodec.ACTION_RESTART -> {
                execShell(arrayOf("reboot"))
            }

            HostProtocolCodec.ACTION_SHUTDOWN -> {
                execShell(arrayOf("reboot", "-p"))
            }

            HostProtocolCodec.ACTION_QUERY_LOCK -> {
                sendStatus()
            }

            HostProtocolCodec.ACTION_UNLOCK -> {
                if (!unlocking.compareAndSet(false, true)) return
                unlockExecutor.execute {
                    try {
                        setDisplayPowerMode(POWER_MODE_NORMAL)
                        injectKeyTap(HostProtocolCodec.VkToAndroidKeyMapper.KEYCODE_WAKEUP)
                        Thread.sleep(300)
                        injectTouchSwipe(
                            startNormX = 32768,
                            startNormY = (0.82f * 65535f).toInt(),
                            endNormX = 32768,
                            endNormY = (0.25f * 65535f).toInt(),
                            durationMs = 220L,
                        )
                        Thread.sleep(350)
                        if (cred.isNotEmpty()) {
                            // Never copy lockscreen credentials into the global clipboard
                            injectAsciiKeysOnly(cred)
                            Thread.sleep(150)
                            injectKeyTap(HostProtocolCodec.VkToAndroidKeyMapper.KEYCODE_ENTER)
                        }
                        Thread.sleep(400)
                        sendStatus()
                    } catch (_: InterruptedException) {
                        Thread.currentThread().interrupt()
                    } catch (t: Throwable) {
                        sendLog("Unlock action failed: ${t.message}")
                    } finally {
                        unlocking.set(false)
                    }
                }
            }
        }
    }

    private fun runDisplayMonitorLoop() {
        while (running.get()) {
            if (!streamingActive.get() && !previewActive.get()) {
                synchronized(stateMonitor) {
                    if (running.get() && !streamingActive.get() && !previewActive.get()) {
                        try {
                            @Suppress("PLATFORM_CLASS_MAPPED_TO_KOTLIN")
                            (stateMonitor as Object).wait()
                        } catch (_: InterruptedException) {
                            break
                        }
                    }
                }
                continue
            }
            try {
                Thread.sleep(500)
            } catch (_: InterruptedException) {
                break
            }
            if (!streamingActive.get() && !previewActive.get()) continue
            val prevW = displayWidth.get()
            val prevH = displayHeight.get()
            val prevRot = displayRotation.get()
            refreshDisplayMetrics()
            if (displayWidth.get() != prevW || displayHeight.get() != prevH || displayRotation.get() != prevRot) {
                encoderRebuildNeeded.set(true)
                sendStatus()
            }
        }
    }

    private fun runEncodeLoop() {
        while (running.get()) {
            if (!streamingActive.get()) {
                synchronized(stateMonitor) {
                    if (running.get() && !streamingActive.get()) {
                        try {
                            @Suppress("PLATFORM_CLASS_MAPPED_TO_KOTLIN")
                            (stateMonitor as Object).wait()
                        } catch (_: InterruptedException) {
                            break
                        }
                    }
                }
                continue
            }

            val srcW = displayWidth.get().coerceAtLeast(2)
            val srcH = displayHeight.get().coerceAtLeast(2)
            val (encW, encH) = computeEncodeDims(srcW, srcH, maxLongEdge.get())
            val fps = targetFps.get().coerceIn(15, 120)
            val bitrate = bitrateKbps.get().coerceIn(800, 25000) * 1000
            val useHevc = codecTag.get() == HostProtocolCodec.CODEC_HEVC.toInt()
            val mime = if (useHevc) MediaFormat.MIMETYPE_VIDEO_HEVC else MediaFormat.MIMETYPE_VIDEO_AVC

            encoderRebuildNeeded.set(false)
            idrRequested.set(false)

            var codec: MediaCodec? = null
            var inputSurface: Surface? = null
            var vDisplay: VirtualDisplayHandle? = null
            var swThread: Thread? = null
            val swRunning = AtomicBoolean(false)

            try {
                val baseFormat = MediaFormat.createVideoFormat(mime, encW, encH).apply {
                    setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
                    setInteger(MediaFormat.KEY_BIT_RATE, bitrate)
                    setInteger(MediaFormat.KEY_FRAME_RATE, fps)
                    setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 5)
                    setInteger(MediaFormat.KEY_REPEAT_PREVIOUS_FRAME_AFTER, 100_000)
                    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                        setInteger(MediaFormat.KEY_PRIORITY, 0)
                    }
                }

                codec = MediaCodec.createEncoderByType(mime)
                val encInfo = runCatching { codec.codecInfo }.getOrNull()
                val encNameLower = encInfo?.name?.lowercase().orEmpty()
                val supportsCbr = runCatching {
                    encInfo?.getCapabilitiesForType(mime)?.encoderCapabilities
                        ?.isBitrateModeSupported(MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR) == true
                }.getOrDefault(false)

                val tunedFormat = MediaFormat.createVideoFormat(mime, encW, encH).apply {
                    setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
                    setInteger(MediaFormat.KEY_BIT_RATE, bitrate)
                    setInteger(MediaFormat.KEY_FRAME_RATE, fps)
                    setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 5)
                    setInteger(MediaFormat.KEY_REPEAT_PREVIOUS_FRAME_AFTER, 100_000)
                    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                        setInteger(MediaFormat.KEY_PRIORITY, 0)
                    }
                    runCatching { setInteger(MediaFormat.KEY_LATENCY, 1) }
                    runCatching { setInteger(MediaFormat.KEY_OPERATING_RATE, fps) }
                    if (supportsCbr) {
                        runCatching {
                            setInteger(
                                MediaFormat.KEY_BITRATE_MODE,
                                MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR,
                            )
                        }
                    }
                    if (encNameLower.contains("qti") || encNameLower.contains("qcom")) {
                        runCatching { setInteger("vendor.qti-ext-enc-low-latency.enable", 1) }
                    }
                }
                try {
                    codec.configure(tunedFormat, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
                } catch (_: Throwable) {
                    // Release the faulted instance and recreate cleanly before configuring baseFormat
                    runCatching { codec?.release() }
                    val fallbackCodec = MediaCodec.createEncoderByType(mime)
                    codec = fallbackCodec
                    fallbackCodec.configure(baseFormat, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
                }
                inputSurface = codec.createInputSurface()
                codec.start()

                vDisplay = createVirtualDisplay(encW, encH, inputSurface)
                if (vDisplay == null) {
                    sendLog("VirtualDisplay unavailable, using screencap->Surface fallback")
                    swRunning.set(true)
                    val targetSurface = inputSurface
                    swThread = Thread({
                        while (swRunning.get() && running.get() && streamingActive.get() && !encoderRebuildNeeded.get()) {
                            val t0 = SystemClock.elapsedRealtime()
                            runCatching {
                                val bmp = captureScreencapBitmap()
                                if (bmp != null) {
                                    val canvas = targetSurface.lockCanvas(null)
                                    try {
                                        canvas.drawBitmap(bmp, null, Rect(0, 0, encW, encH), null)
                                    } finally {
                                        targetSurface.unlockCanvasAndPost(canvas)
                                    }
                                    bmp.recycle()
                                }
                            }
                            val elapsed = SystemClock.elapsedRealtime() - t0
                            val sleepMs = (1000L / fps.coerceAtMost(15)) - elapsed
                            if (sleepMs > 0) Thread.sleep(sleepMs)
                        }
                    }, "rp-root-swcap").apply {
                        isDaemon = true
                        start()
                    }
                }

                var extradata = ByteArray(0)
                var configSent = false
                val bufferInfo = MediaCodec.BufferInfo()
                val codecByte = if (useHevc) HostProtocolCodec.CODEC_HEVC else HostProtocolCodec.CODEC_H264

                while (running.get() && streamingActive.get() && !encoderRebuildNeeded.get()) {
                    if (idrRequested.getAndSet(false)) {
                        val b = Bundle().apply {
                            putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0)
                        }
                        runCatching { codec.setParameters(b) }
                    }

                    val idx = codec.dequeueOutputBuffer(bufferInfo, 25_000)
                    when {
                        idx == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED -> {
                            extradata = extractCsdBytes(codec.outputFormat)
                            if (extradata.isNotEmpty()) {
                                sendVideoConfig(codecByte, encW, encH, fps, extradata)
                                configSent = true
                            }
                        }

                        idx >= 0 -> {
                            try {
                                val outBuf = codec.getOutputBuffer(idx) ?: continue
                                if (bufferInfo.size > 0) {
                                    outBuf.position(bufferInfo.offset)
                                    outBuf.limit(bufferInfo.offset + bufferInfo.size)
                                    val chunk = ByteArray(bufferInfo.size)
                                    outBuf.get(chunk)

                                    val isConfig = (bufferInfo.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG) != 0
                                    val isKey = (bufferInfo.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME) != 0

                                    if (isConfig) {
                                        extradata = chunk
                                        sendVideoConfig(codecByte, encW, encH, fps, extradata)
                                        configSent = true
                                    } else {
                                        if (!configSent) {
                                            sendVideoConfig(codecByte, encW, encH, fps, extradata)
                                            configSent = true
                                        }
                                        val payloadData = if (isKey && extradata.isNotEmpty() && !startsWithCsd(chunk, extradata)) {
                                            extradata + chunk
                                        } else {
                                            chunk
                                        }
                                        sendVideoFrame(bufferInfo.presentationTimeUs, isKey, payloadData)
                                    }
                                }
                            } finally {
                                codec.releaseOutputBuffer(idx, false)
                            }
                        }
                    }
                }
            } catch (t: Throwable) {
                sendLog("Encode loop error ($mime ${encW}x${encH}): ${t.message}")
                if (useHevc) {
                    codecTag.set(HostProtocolCodec.CODEC_H264.toInt())
                }
                runCatching { Thread.sleep(400) }
            } finally {
                swRunning.set(false)
                swThread?.interrupt()
                runCatching { swThread?.join(500L) }
                runCatching { vDisplay?.release() }
                runCatching { codec?.stop() }
                runCatching { codec?.release() }
                runCatching { inputSurface?.release() }
            }
        }
    }

    private fun runPreviewLoop() {
        while (running.get()) {
            if (!previewActive.get() || streamingActive.get()) {
                synchronized(stateMonitor) {
                    if (running.get() && (!previewActive.get() || streamingActive.get())) {
                        try {
                            @Suppress("PLATFORM_CLASS_MAPPED_TO_KOTLIN")
                            (stateMonitor as Object).wait()
                        } catch (_: InterruptedException) {
                            break
                        }
                    }
                }
                continue
            }
            try {
                Thread.sleep(1500)
            } catch (_: InterruptedException) {
                break
            }
            if (!previewActive.get() || streamingActive.get()) continue
            runCatching {
                val bmp = captureScreencapBitmap() ?: return@runCatching
                val maxBytes = previewMaxBytes.get()
                val scale = if (bmp.width > 480) 480f / bmp.width else 1f
                val scaled = if (scale < 1f) {
                    Bitmap.createScaledBitmap(
                        bmp,
                        (bmp.width * scale).roundToInt().coerceAtLeast(2),
                        (bmp.height * scale).roundToInt().coerceAtLeast(2),
                        true,
                    ).also { bmp.recycle() }
                } else {
                    bmp
                }
                var quality = 70
                var jpeg = ByteArray(0)
                val baos = ByteArrayOutputStream()
                while (quality >= 25) {
                    baos.reset()
                    scaled.compress(Bitmap.CompressFormat.JPEG, quality, baos)
                    jpeg = baos.toByteArray()
                    if (jpeg.size <= maxBytes) break
                    quality -= 15
                }
                val pw = scaled.width
                val ph = scaled.height
                scaled.recycle()
                if (jpeg.isNotEmpty() && jpeg.size <= maxBytes) {
                    val locked = queryDeviceLocked()
                    val state = when {
                        screenOffRequested.get() -> HostProtocolCodec.SCREEN_OFF
                        locked -> HostProtocolCodec.SCREEN_LOCKED
                        else -> HostProtocolCodec.SCREEN_ACTIVE
                    }
                    sendFrame(
                        HostProtocolCodec.MSG_PREVIEW_JPEG,
                        HostProtocolCodec.encodePreviewJpeg(
                            HostProtocolCodec.PreviewJpegData(pw, ph, locked, state, jpeg),
                        ),
                    )
                }
            }
        }
    }

    private interface VirtualDisplayHandle {
        fun release()
    }

    /**
     * Multi-tier virtual display creation across Android 8–16:
     * 1. `DisplayManager.createVirtualDisplay(String, int, int, int, Surface)` (verified on SDK 34–36)
     * 2. Legacy `SurfaceControl.createDisplay` strictly gated to Android 8–13 (`SDK_INT < 34`)
     * 3. Returns null -> caller uses `screencap -p` -> Surface software fallback
     */
    private fun createVirtualDisplay(width: Int, height: Int, surface: Surface): VirtualDisplayHandle? {
        runCatching {
            val dmCls = Class.forName("android.hardware.display.DisplayManager")
            val method = dmCls.getMethod(
                "createVirtualDisplay",
                String::class.java,
                Int::class.javaPrimitiveType,
                Int::class.javaPrimitiveType,
                Int::class.javaPrimitiveType,
                Surface::class.java,
            )
            val vd = method.invoke(null, "relay-android-host", width, height, 0, surface)
                ?: error("createVirtualDisplay returned null")
            val releaseMethod = vd.javaClass.getMethod("release")
            return object : VirtualDisplayHandle {
                override fun release() {
                    runCatching { releaseMethod.invoke(vd) }
                }
            }
        }

        if (Build.VERSION.SDK_INT < 34) {
            runCatching {
                val scCls = Class.forName("android.view.SurfaceControl")
                val createDisplay = scCls.getMethod("createDisplay", String::class.java, Boolean::class.javaPrimitiveType)
                val displayToken = createDisplay.invoke(null, "relay-android-host", false) as IBinder
                val openTx = scCls.getMethod("openTransaction")
                val closeTx = scCls.getMethod("closeTransaction")
                val setSurface = scCls.getMethod("setDisplaySurface", IBinder::class.java, Surface::class.java)
                val setProjection = scCls.getMethod(
                    "setDisplayProjection",
                    IBinder::class.java,
                    Int::class.javaPrimitiveType,
                    Rect::class.java,
                    Rect::class.java,
                )
                val setLayerStack = scCls.getMethod("setDisplayLayerStack", IBinder::class.java, Int::class.javaPrimitiveType)
                val srcW = displayWidth.get()
                val srcH = displayHeight.get()

                openTx.invoke(null)
                try {
                    setSurface.invoke(null, displayToken, surface)
                    setProjection.invoke(null, displayToken, 0, Rect(0, 0, srcW, srcH), Rect(0, 0, width, height))
                    setLayerStack.invoke(null, displayToken, 0)
                } finally {
                    closeTx.invoke(null)
                }

                val destroyDisplay = scCls.getMethod("destroyDisplay", IBinder::class.java)
                return object : VirtualDisplayHandle {
                    override fun release() {
                        runCatching { destroyDisplay.invoke(null, displayToken) }
                    }
                }
            }
        }
        return null
    }

    private fun initInputInjector() {
        val candidates = listOf(
            "android.hardware.input.InputManagerGlobal",
            "android.hardware.input.InputManager",
        )
        for (clsName in candidates) {
            val ok = runCatching {
                val cls = Class.forName(clsName)
                val getInstance = cls.getDeclaredMethod("getInstance")
                val mgr = getInstance.invoke(null) ?: return@runCatching false
                val m = cls.getMethod("injectInputEvent", InputEvent::class.java, Int::class.javaPrimitiveType)
                inputMgr = mgr
                injectMethod = m
                true
            }.getOrDefault(false)
            if (ok) break
        }
    }

    private fun injectEvent(ev: InputEvent) {
        val mgr = inputMgr ?: return
        val m = injectMethod ?: return
        runCatching { m.invoke(mgr, ev, 0) }
    }

    private fun injectKeyTap(keyCode: Int) {
        val now = SystemClock.uptimeMillis()
        injectEvent(KeyEvent(now, now, KeyEvent.ACTION_DOWN, keyCode, 0, 0, KeyCharacterMap.VIRTUAL_KEYBOARD, 0, 0, InputDevice.SOURCE_KEYBOARD))
        injectEvent(KeyEvent(now, now + 10, KeyEvent.ACTION_UP, keyCode, 0, 0, KeyCharacterMap.VIRTUAL_KEYBOARD, 0, 0, InputDevice.SOURCE_KEYBOARD))
    }

    private fun injectSingleTouch(action: Int, downTimeMs: Long, normX: Int, normY: Int) {
        val w = displayWidth.get().coerceAtLeast(1)
        val h = displayHeight.get().coerceAtLeast(1)
        val px = (normX.coerceIn(0, 65535) / 65535f) * (w - 1).coerceAtLeast(0)
        val py = (normY.coerceIn(0, 65535) / 65535f) * (h - 1).coerceAtLeast(0)
        val op = HostProtocolCodec.TouchStateTracker.TouchDispatchOp(
            action = action,
            downTimeMs = downTimeMs,
            eventTimeMs = SystemClock.uptimeMillis(),
            pointers = listOf(HostProtocolCodec.TouchStateTracker.PointerSnapshot(0, px, py)),
        )
        injectTouchOp(op)
    }

    private fun injectTouchOp(op: HostProtocolCodec.TouchStateTracker.TouchDispatchOp) {
        val count = op.pointers.size
        if (count == 0) return
        val props = Array(count) { i ->
            MotionEvent.PointerProperties().apply {
                id = op.pointers[i].id
                toolType = MotionEvent.TOOL_TYPE_FINGER
            }
        }
        val coords = Array(count) { i ->
            MotionEvent.PointerCoords().apply {
                x = op.pointers[i].x
                y = op.pointers[i].y
                pressure = 1.0f
                size = 0.05f
            }
        }
        val ev = MotionEvent.obtain(
            op.downTimeMs,
            op.eventTimeMs,
            op.action,
            count,
            props,
            coords,
            0,
            0,
            1.0f,
            1.0f,
            0,
            0,
            InputDevice.SOURCE_TOUCHSCREEN,
            0,
        )
        try {
            injectEvent(ev)
        } finally {
            ev.recycle()
        }
    }

    private fun injectMouseWheel(dx: Int, dy: Int) {
        val w = displayWidth.get().coerceAtLeast(1)
        val h = displayHeight.get().coerceAtLeast(1)
        val px = (mouseNormX.get().coerceIn(0, 65535) / 65535f) * (w - 1).coerceAtLeast(0)
        val py = (mouseNormY.get().coerceIn(0, 65535) / 65535f) * (h - 1).coerceAtLeast(0)
        val now = SystemClock.uptimeMillis()
        val props = arrayOf(
            MotionEvent.PointerProperties().apply {
                id = 0
                toolType = MotionEvent.TOOL_TYPE_MOUSE
            },
        )
        val coords = arrayOf(
            MotionEvent.PointerCoords().apply {
                x = px
                y = py
                setAxisValue(MotionEvent.AXIS_HSCROLL, (dx.coerceIn(-480, 480) / 120f))
                setAxisValue(MotionEvent.AXIS_VSCROLL, (dy.coerceIn(-480, 480) / 120f))
            },
        )
        val ev = MotionEvent.obtain(
            now,
            now,
            MotionEvent.ACTION_SCROLL,
            1,
            props,
            coords,
            0,
            0,
            1.0f,
            1.0f,
            0,
            0,
            InputDevice.SOURCE_MOUSE,
            0,
        )
        try {
            injectEvent(ev)
        } finally {
            ev.recycle()
        }
    }

    private fun injectTouchSwipe(startNormX: Int, startNormY: Int, endNormX: Int, endNormY: Int, durationMs: Long) {
        val downTime = SystemClock.uptimeMillis()
        injectSingleTouch(MotionEvent.ACTION_DOWN, downTime, startNormX, startNormY)
        val steps = 8
        val stepSleep = (durationMs / steps).coerceAtLeast(10L)
        for (i in 1..steps) {
            Thread.sleep(stepSleep)
            val t = i.toFloat() / steps.toFloat()
            val nx = (startNormX + (endNormX - startNormX) * t).roundToInt().coerceIn(0, 65535)
            val ny = (startNormY + (endNormY - startNormY) * t).roundToInt().coerceIn(0, 65535)
            injectSingleTouch(MotionEvent.ACTION_MOVE, downTime, nx, ny)
        }
        injectSingleTouch(MotionEvent.ACTION_UP, downTime, endNormX, endNormY)
    }

    private fun injectAsciiKeysOnly(text: String): Boolean {
        if (!text.all { it.code in 0x20..0x7E }) return false
        val kcm = KeyCharacterMap.load(KeyCharacterMap.VIRTUAL_KEYBOARD)
        val events = kcm.getEvents(text.toCharArray()) ?: return false
        for (ev in events) {
            ev.source = InputDevice.SOURCE_KEYBOARD
            injectEvent(ev)
        }
        return true
    }

    private fun injectUnicodeText(text: String) {
        if (injectAsciiKeysOnly(text)) return
        // CJK / Unicode user text: set clipboard via IClipboard Binder (fallback to cmd clipboard on pre-34) and paste
        if (setClipboardText(text)) {
            Thread.sleep(60)
            injectKeyTap(HostProtocolCodec.VkToAndroidKeyMapper.KEYCODE_PASTE)
        }
    }

    private fun setClipboardText(text: String): Boolean {
        val binderOk = runCatching {
            val smCls = Class.forName("android.os.ServiceManager")
            val getService = smCls.getMethod("getService", String::class.java)
            val binder = getService.invoke(null, "clipboard") as? IBinder ?: return@runCatching false
            val stubCls = Class.forName("android.content.IClipboard\$Stub")
            val asInterface = stubCls.getMethod("asInterface", IBinder::class.java)
            val iClipboard = asInterface.invoke(null, binder) ?: return@runCatching false
            val clip = ClipData.newPlainText("relay", text)
            val methods = iClipboard.javaClass.methods.filter { it.name == "setPrimaryClip" }
            // UID 0 fallback tries "android" first (avoids SDK 34-36 SecurityException on "com.android.shell")
            for (callingPkg in listOf("android", "com.android.shell")) {
                for (m in methods) {
                    val p = m.parameterTypes
                    val args: Array<Any?> = when {
                        p.size == 2 && p[0] == ClipData::class.java && p[1] == String::class.java ->
                            arrayOf(clip, callingPkg)
                        p.size == 3 && p[0] == ClipData::class.java && p[1] == String::class.java && p[2] == Int::class.javaPrimitiveType ->
                            arrayOf(clip, callingPkg, 0)
                        p.size == 4 && p[0] == ClipData::class.java && p[1] == String::class.java && p[2] == String::class.java && p[3] == Int::class.javaPrimitiveType ->
                            arrayOf(clip, callingPkg, null, 0)
                        p.size == 5 && p[0] == ClipData::class.java && p[1] == String::class.java && p[2] == String::class.java && p[3] == Int::class.javaPrimitiveType && p[4] == Int::class.javaPrimitiveType ->
                            arrayOf(clip, callingPkg, null, 0, 0)
                        else -> continue
                    }
                    val ok = runCatching { m.invoke(iClipboard, *args) }.isSuccess
                    if (ok) return@runCatching true
                }
            }
            false
        }.getOrDefault(false)
        if (binderOk) return true
        // Fallback only on older Android where `cmd clipboard` exists
        if (Build.VERSION.SDK_INT < 34) {
            return execShell(arrayOf("cmd", "clipboard", "set", "text", text))
        }
        return false
    }

    @android.annotation.SuppressLint("BlockedPrivateApi") // Runs in UID 0 app_process root daemon (hidden APIs exempt).
    private fun ensureDisplayControlLoaded(): Boolean {
        if (displayControlLoaded) return displayControlGetIds != null && displayControlGetToken != null && surfaceControlSetPowerMode != null
        synchronized(this) {
            if (displayControlLoaded) return displayControlGetIds != null && displayControlGetToken != null && surfaceControlSetPowerMode != null
            runCatching {
                val scCls = Class.forName("android.view.SurfaceControl")
                surfaceControlSetPowerMode = scCls.getMethod("setDisplayPowerMode", IBinder::class.java, Int::class.javaPrimitiveType)
                val dcCls = runCatching {
                    Class.forName("com.android.server.display.DisplayControl")
                }.getOrElse {
                    // Android 14–16 keeps DisplayControl in services.jar; register libandroid_servers
                    // into the *loaded class's* classloader namespace so JNI natives resolve cleanly.
                    val loader: ClassLoader = runCatching {
                        val factoryCls = Class.forName("com.android.internal.os.ClassLoaderFactory")
                        val create = factoryCls.getMethod(
                            "createClassLoader",
                            String::class.java,
                            String::class.java,
                            String::class.java,
                            ClassLoader::class.java,
                            Int::class.javaPrimitiveType,
                            Boolean::class.javaPrimitiveType,
                            String::class.java,
                        )
                        create.invoke(
                            null,
                            "/system/framework/services.jar",
                            null,
                            null,
                            ClassLoader.getSystemClassLoader(),
                            0,
                            true,
                            null,
                        ) as ClassLoader
                    }.getOrElse {
                        PathClassLoader("/system/framework/services.jar", ClassLoader.getSystemClassLoader())
                    }
                    val loadedCls = loader.loadClass("com.android.server.display.DisplayControl")
                    runCatching {
                        val loadLib0 = Runtime::class.java.getDeclaredMethod(
                            "loadLibrary0",
                            Class::class.java,
                            String::class.java,
                        ).apply { isAccessible = true }
                        loadLib0.invoke(Runtime.getRuntime(), loadedCls, "android_servers")
                    }.onFailure {
                        runCatching { System.loadLibrary("android_servers") }
                    }
                    loadedCls
                }
                displayControlGetIds = dcCls.getMethod("getPhysicalDisplayIds")
                displayControlGetToken = dcCls.getMethod("getPhysicalDisplayToken", Long::class.javaPrimitiveType)
            }.onFailure { t ->
                sendLog("DisplayControl unavailable: ${t.message}")
            }
            displayControlLoaded = true
        }
        return displayControlGetIds != null && displayControlGetToken != null && surfaceControlSetPowerMode != null
    }

    private fun setDisplayPowerMode(mode: Int) {
        // Android 14–16 DisplayControl (loaded from /system/framework/services.jar)
        if (ensureDisplayControlLoaded()) {
            val ok14 = runCatching {
                val getIds = displayControlGetIds ?: return@runCatching false
                val getToken = displayControlGetToken ?: return@runCatching false
                val setMode = surfaceControlSetPowerMode ?: return@runCatching false
                val ids = getIds.invoke(null) as LongArray
                for (id in ids) {
                    val token = getToken.invoke(null, id) as? IBinder ?: continue
                    setMode.invoke(null, token, mode)
                }
                ids.isNotEmpty()
            }.getOrDefault(false)
            if (ok14) return
        }

        // Legacy Android 10–13 SurfaceControl fallback (removed in SDK 36)
        if (Build.VERSION.SDK_INT < 34) {
            runCatching {
                val scCls = Class.forName("android.view.SurfaceControl")
                val setMode = scCls.getMethod("setDisplayPowerMode", IBinder::class.java, Int::class.javaPrimitiveType)
                val getIds = scCls.getMethod("getPhysicalDisplayIds")
                val getToken = scCls.getMethod("getPhysicalDisplayToken", Long::class.javaPrimitiveType)
                val ids = getIds.invoke(null) as LongArray
                for (id in ids) {
                    val token = getToken.invoke(null, id) as? IBinder ?: continue
                    setMode.invoke(null, token, mode)
                }
            }.onFailure {
                runCatching {
                    val scCls = Class.forName("android.view.SurfaceControl")
                    val getBuiltIn = scCls.getMethod("getBuiltInDisplay", Int::class.javaPrimitiveType)
                    val setMode = scCls.getMethod("setDisplayPowerMode", IBinder::class.java, Int::class.javaPrimitiveType)
                    val token = getBuiltIn.invoke(null, 0) as? IBinder ?: return@onFailure
                    setMode.invoke(null, token, mode)
                }
            }
        }
    }

    private fun refreshDisplayMetrics() {
        val got = runCatching {
            val dmgCls = Class.forName("android.hardware.display.DisplayManagerGlobal")
            val mgr = dmgCls.getMethod("getInstance").invoke(null) ?: return@runCatching false
            val info = dmgCls.getMethod("getDisplayInfo", Int::class.javaPrimitiveType).invoke(mgr, 0)
                ?: return@runCatching false
            val cls = info.javaClass
            val w = cls.getField("logicalWidth").getInt(info)
            val h = cls.getField("logicalHeight").getInt(info)
            val rot = cls.getField("rotation").getInt(info)
            if (w >= 100 && h >= 100) {
                displayWidth.set(w)
                displayHeight.set(h)
                displayRotation.set(rot)
                return@runCatching true
            }
            false
        }.getOrDefault(false)

        if (!got) {
            runCatching {
                val out = execShellOutput(arrayOf("wm", "size"))
                val m = Regex("""(\d+)x(\d+)""").findAll(out).lastOrNull()
                if (m != null) {
                    displayWidth.set(m.groupValues[1].toInt())
                    displayHeight.set(m.groupValues[2].toInt())
                }
            }
        }
    }

    private fun queryDeviceLocked(): Boolean {
        return runCatching {
            val out = execShellOutput(arrayOf("dumpsys", "window", "policy"))
            out.contains("showing=true") || out.contains("mDreamingLockscreen=true")
        }.getOrDefault(false)
    }

    private fun captureScreencapBitmap(): Bitmap? {
        var proc: Process? = null
        return try {
            proc = ProcessBuilder("screencap", "-p").redirectErrorStream(false).start()
            val out = ByteArrayOutputStream()
            val drain = Thread({
                runCatching {
                    val buf = ByteArray(16 * 1024)
                    val ins = proc.inputStream
                    while (out.size() < 16 * 1024 * 1024) {
                        val n = ins.read(buf)
                        if (n <= 0) break
                        out.write(buf, 0, n)
                    }
                }
            }, "rp-root-screencap-drain").apply {
                isDaemon = true
                start()
            }
            val finished = proc.waitFor(5, TimeUnit.SECONDS)
            if (!finished) {
                proc.destroyForcibly()
                runCatching { proc.waitFor(500, TimeUnit.MILLISECONDS) }
                return null
            }
            drain.join(300L)
            val bytes = out.toByteArray()
            if (bytes.size > 16) BitmapFactory.decodeByteArray(bytes, 0, bytes.size) else null
        } catch (_: Throwable) {
            null
        } finally {
            runCatching { proc?.inputStream?.close() }
            runCatching { proc?.outputStream?.close() }
            runCatching { proc?.errorStream?.close() }
        }
    }

    private fun execShell(cmd: Array<String>, timeoutMs: Long = 5_000L): Boolean {
        var p: Process? = null
        return try {
            p = ProcessBuilder(*cmd).redirectErrorStream(true).start()
            // Drain instead of closing early to prevent SIGPIPE in child
            val drain = Thread({
                runCatching {
                    val buf = ByteArray(1024)
                    while (p.inputStream.read(buf) >= 0) {
                        // discard
                    }
                }
            }, "rp-root-sh-drain").apply {
                isDaemon = true
                start()
            }
            val finished = p.waitFor(timeoutMs, TimeUnit.MILLISECONDS)
            if (!finished) {
                p.destroyForcibly()
                runCatching { p.waitFor(500, TimeUnit.MILLISECONDS) }
                false
            } else {
                drain.join(200L)
                p.exitValue() == 0
            }
        } catch (_: Throwable) {
            false
        } finally {
            runCatching { p?.inputStream?.close() }
            runCatching { p?.outputStream?.close() }
            runCatching { p?.errorStream?.close() }
        }
    }

    private fun execShellOutput(cmd: Array<String>, timeoutMs: Long = 5_000L): String {
        var p: Process? = null
        return try {
            p = ProcessBuilder(*cmd).redirectErrorStream(true).start()
            val sb = StringBuilder()
            val drain = Thread({
                runCatching {
                    p.inputStream.bufferedReader().use { r ->
                        val buf = CharArray(1024)
                        var total = 0
                        while (total < 256 * 1024) {
                            val n = r.read(buf)
                            if (n <= 0) break
                            synchronized(sb) { sb.append(buf, 0, n) }
                            total += n
                        }
                    }
                }
            }, "rp-root-shout-drain").apply {
                isDaemon = true
                start()
            }
            val finished = p.waitFor(timeoutMs, TimeUnit.MILLISECONDS)
            if (!finished) {
                p.destroyForcibly()
                runCatching { p.waitFor(500, TimeUnit.MILLISECONDS) }
                ""
            } else {
                drain.join(200L)
                synchronized(sb) { sb.toString() }
            }
        } catch (_: Throwable) {
            ""
        } finally {
            runCatching { p?.inputStream?.close() }
            runCatching { p?.outputStream?.close() }
            runCatching { p?.errorStream?.close() }
        }
    }

    private fun computeEncodeDims(srcW: Int, srcH: Int, maxEdge: Int): Pair<Int, Int> {
        val longEdge = max(srcW, srcH)
        val scale = if (longEdge > maxEdge) maxEdge.toFloat() / longEdge else 1f
        val minDim = if (maxEdge >= 128 && srcW >= 128 && srcH >= 128) 128 else 2
        val ew = ((srcW * scale).roundToInt() and 1.inv()).coerceAtLeast(minDim)
        val eh = ((srcH * scale).roundToInt() and 1.inv()).coerceAtLeast(minDim)
        return ew to eh
    }

    private fun extractCsdBytes(format: MediaFormat): ByteArray {
        val baos = ByteArrayOutputStream()
        for (key in listOf("csd-0", "csd-1", "csd-2")) {
            val bb: ByteBuffer = format.getByteBuffer(key) ?: continue
            val dup = bb.duplicate()
            val arr = ByteArray(dup.remaining())
            dup.get(arr)
            baos.write(arr)
        }
        return baos.toByteArray()
    }

    private fun startsWithCsd(frame: ByteArray, csd: ByteArray): Boolean {
        if (frame.size < csd.size) return false
        for (i in csd.indices) {
            if (frame[i] != csd[i]) return false
        }
        return true
    }

    private fun sendVideoConfig(codec: Byte, w: Int, h: Int, fps: Int, extra: ByteArray) {
        sendFrame(
            HostProtocolCodec.MSG_VIDEO_CONFIG,
            HostProtocolCodec.encodeVideoConfig(HostProtocolCodec.VideoConfigData(codec, w, h, fps, extra)),
        )
    }

    private fun sendVideoFrame(tsUs: Long, isIdr: Boolean, data: ByteArray) {
        sendFrame(
            HostProtocolCodec.MSG_VIDEO_FRAME,
            HostProtocolCodec.encodeVideoFrame(HostProtocolCodec.VideoFrameData(tsUs, isIdr, data)),
        )
    }

    private fun sendStatus() {
        val locked = queryDeviceLocked()
        val state = when {
            screenOffRequested.get() -> HostProtocolCodec.SCREEN_OFF
            locked -> HostProtocolCodec.SCREEN_LOCKED
            else -> HostProtocolCodec.SCREEN_ACTIVE
        }
        sendFrame(
            HostProtocolCodec.MSG_HOST_STATUS,
            HostProtocolCodec.encodeHostStatus(
                HostProtocolCodec.HostStatusData(
                    width = displayWidth.get(),
                    height = displayHeight.get(),
                    fps = targetFps.get(),
                    locked = locked,
                    screenState = state,
                ),
            ),
        )
    }

    private fun sendLog(msg: String) {
        sendFrame(HostProtocolCodec.MSG_LOG, HostProtocolCodec.encodeUtf8(msg))
    }

    private fun sendFrame(type: Byte, payload: ByteArray) {
        val out = outRef.get() ?: return
        runCatching { HostProtocolCodec.writeFrame(out, type, payload) }
    }
}
