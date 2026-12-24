package com.remotedesktop.client.host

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
import java.io.ByteArrayOutputStream
import java.io.InputStream
import java.io.OutputStream
import java.lang.reflect.Method
import java.nio.ByteBuffer
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicReference
import kotlin.math.max
import kotlin.math.min
import kotlin.math.roundToInt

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
        if (args.isEmpty()) {
            System.err.println("RootHostDaemon: missing socket name argument")
            return
        }
        val socketName = args[0]
        if (args.size >= 2) maxLongEdge.set(args[1].toIntOrNull()?.coerceIn(480, 2560) ?: 1080)
        if (args.size >= 3) targetFps.set(args[2].toIntOrNull()?.coerceIn(15, 120) ?: 60)
        if (args.size >= 4) bitrateKbps.set(args[3].toIntOrNull()?.coerceIn(1000, 25000) ?: 6000)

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
            return
        }

        val input: InputStream = socket.inputStream
        val output: OutputStream = socket.outputStream
        outRef.set(output)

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
            if (screenOffRequested.getAndSet(false)) {
                setDisplayPowerMode(POWER_MODE_NORMAL)
            }
            encodeThread.interrupt()
            previewThread.interrupt()
            monitorThread.interrupt()
            runCatching { socket.close() }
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
                val (_, dy) = HostProtocolCodec.decodeMouseWheel(payload)
                if (dy != 0) {
                    val w = displayWidth.get().coerceAtLeast(1)
                    val h = displayHeight.get().coerceAtLeast(1)
                    val sx = ((mouseNormX.get() / 65535f) * w).roundToInt().coerceIn(40, max(40, w - 40))
                    val sy = ((mouseNormY.get() / 65535f) * h).roundToInt().coerceIn(120, max(120, h - 120))
                    val deltaPx = (dy.coerceIn(-480, 480) * (h / 1600f)).roundToInt()
                    val ey = (sy + deltaPx).coerceIn(80, max(80, h - 80))
                    if (ey != sy) {
                        execShell(arrayOf("input", "swipe", "$sx", "$sy", "$sx", "$ey", "120"))
                    }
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

            HostProtocolCodec.CMD_PREVIEW_WATCH -> {
                val pw = HostProtocolCodec.decodePreviewWatch(payload)
                previewActive.set(pw.active)
                if (pw.maxBytes > 16_000) previewMaxBytes.set(pw.maxBytes.coerceAtMost(240_000))
            }

            HostProtocolCodec.CMD_START_STREAM -> {
                refreshDisplayMetrics()
                streamingActive.set(true)
                idrRequested.set(true)
                encoderRebuildNeeded.set(true)
            }

            HostProtocolCodec.CMD_STOP_STREAM -> {
                streamingActive.set(false)
                touchTracker.clear()
                mouseLeftDown.set(false)
            }

            HostProtocolCodec.CMD_SHUTDOWN -> {
                running.set(false)
                streamingActive.set(false)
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
                Thread {
                    runCatching {
                        setDisplayPowerMode(POWER_MODE_NORMAL)
                        injectKeyTap(HostProtocolCodec.VkToAndroidKeyMapper.KEYCODE_WAKEUP)
                        Thread.sleep(300)
                        val w = displayWidth.get().coerceAtLeast(1)
                        val h = displayHeight.get().coerceAtLeast(1)
                        execShell(arrayOf("input", "swipe", "${w / 2}", "${(h * 0.82f).toInt()}", "${w / 2}", "${(h * 0.25f).toInt()}", "220"))
                        Thread.sleep(350)
                        if (cred.isNotEmpty()) {
                            injectUnicodeText(cred)
                            Thread.sleep(150)
                            injectKeyTap(HostProtocolCodec.VkToAndroidKeyMapper.KEYCODE_ENTER)
                        }
                        Thread.sleep(400)
                        sendStatus()
                    }
                }.start()
            }
        }
    }

    private fun runDisplayMonitorLoop() {
        while (running.get()) {
            try {
                Thread.sleep(500)
            } catch (_: InterruptedException) {
                break
            }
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
                try {
                    Thread.sleep(80)
                } catch (_: InterruptedException) {
                    break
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
                val format = MediaFormat.createVideoFormat(mime, encW, encH).apply {
                    setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
                    setInteger(MediaFormat.KEY_BIT_RATE, bitrate)
                    setInteger(MediaFormat.KEY_FRAME_RATE, fps)
                    setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 2)
                    setInteger(MediaFormat.KEY_REPEAT_PREVIOUS_FRAME_AFTER, 100_000)
                    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                        setInteger(MediaFormat.KEY_PRIORITY, 0)
                    }
                    runCatching { setInteger(MediaFormat.KEY_LATENCY, 1) }
                }

                codec = MediaCodec.createEncoderByType(mime)
                codec.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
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
                runCatching { vDisplay?.release() }
                runCatching { codec?.stop() }
                runCatching { codec?.release() }
                runCatching { inputSurface?.release() }
            }
        }
    }

    private fun runPreviewLoop() {
        while (running.get()) {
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
     * 3-tier virtual display setup for Android 8-16 compatibility:
     * 1. `SurfaceControl.createDisplay` + `Transaction`
     * 2. `DisplayManager.createVirtualDisplay(String, int, int, int, Surface)` reflection (scrcpy v3 path)
     * 3. Returns null -> caller uses `screencap -p` -> Surface software fallback
     */
    private fun createVirtualDisplay(width: Int, height: Int, surface: Surface): VirtualDisplayHandle? {
        // Tier 1: SurfaceControl.createDisplay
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

        // Tier 2: DisplayManager.createVirtualDisplay (Android 14/15/16 scrcpy v3 path)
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

    private fun injectUnicodeText(text: String) {
        val asciiSafe = text.all { it.code in 0x20..0x7E }
        if (asciiSafe) {
            val kcm = KeyCharacterMap.load(KeyCharacterMap.VIRTUAL_KEYBOARD)
            val events = kcm.getEvents(text.toCharArray())
            if (events != null) {
                for (ev in events) {
                    ev.source = InputDevice.SOURCE_KEYBOARD
                    injectEvent(ev)
                }
                return
            }
        }
        // Fallback for CJK / Unicode: set clipboard via `cmd clipboard` and paste
        runCatching {
            val ok = execShell(arrayOf("cmd", "clipboard", "set", "text", text))
            if (ok) {
                Thread.sleep(60)
                injectKeyTap(HostProtocolCodec.VkToAndroidKeyMapper.KEYCODE_PASTE)
            }
        }
    }

    private fun setDisplayPowerMode(mode: Int) {
        // Android 14+ DisplayControl
        val ok14 = runCatching {
            val dcCls = Class.forName("com.android.server.display.DisplayControl")
            val getIds = dcCls.getMethod("getPhysicalDisplayIds")
            val getToken = dcCls.getMethod("getPhysicalDisplayToken", Long::class.javaPrimitiveType)
            val scCls = Class.forName("android.view.SurfaceControl")
            val setMode = scCls.getMethod("setDisplayPowerMode", IBinder::class.java, Int::class.javaPrimitiveType)
            val ids = getIds.invoke(null) as LongArray
            for (id in ids) {
                val token = getToken.invoke(null, id) as? IBinder ?: continue
                setMode.invoke(null, token, mode)
            }
            true
        }.getOrDefault(false)
        if (ok14) return

        // Android 10-13 SurfaceControl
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
        return runCatching {
            val proc = ProcessBuilder("screencap", "-p").start()
            val bytes = proc.inputStream.readBytes()
            proc.waitFor()
            if (bytes.size > 16) BitmapFactory.decodeByteArray(bytes, 0, bytes.size) else null
        }.getOrNull()
    }

    private fun execShell(cmd: Array<String>): Boolean = runCatching {
        val p = ProcessBuilder(*cmd).redirectErrorStream(true).start()
        p.inputStream.close()
        p.waitFor() == 0
    }.getOrDefault(false)

    private fun execShellOutput(cmd: Array<String>): String = runCatching {
        val p = ProcessBuilder(*cmd).redirectErrorStream(true).start()
        val s = p.inputStream.bufferedReader().readText()
        p.waitFor()
        s
    }.getOrDefault("")

    private fun computeEncodeDims(srcW: Int, srcH: Int, maxEdge: Int): Pair<Int, Int> {
        val longEdge = max(srcW, srcH)
        val scale = if (longEdge > maxEdge) maxEdge.toFloat() / longEdge else 1f
        val ew = ((srcW * scale).roundToInt() and 1.inv()).coerceAtLeast(2)
        val eh = ((srcH * scale).roundToInt() and 1.inv()).coerceAtLeast(2)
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
