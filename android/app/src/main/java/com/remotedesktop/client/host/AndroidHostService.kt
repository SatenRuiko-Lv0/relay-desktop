package com.remotedesktop.client.host

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.net.LocalServerSocket
import android.net.LocalSocket
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.PowerManager
import android.os.SystemClock
import android.util.Log
import androidx.core.app.NotificationCompat
import com.remotedesktop.client.MainActivity
import java.io.File
import java.io.OutputStream
import java.security.MessageDigest
import java.security.SecureRandom
import java.util.UUID
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicReference
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import uniffi.core_client_ffi.AndroidHostController
import uniffi.core_client_ffi.FfiDisplayConfig
import uniffi.core_client_ffi.FfiFecMode
import uniffi.core_client_ffi.FfiHostScreenState
import uniffi.core_client_ffi.FfiIdrReason
import uniffi.core_client_ffi.FfiMouseButton
import uniffi.core_client_ffi.FfiQualityConfig
import uniffi.core_client_ffi.FfiRelayConfig
import uniffi.core_client_ffi.FfiSessionModeConfig
import uniffi.core_client_ffi.FfiSystemAction
import uniffi.core_client_ffi.FfiTouchPhase
import uniffi.core_client_ffi.FfiTouchPoint
import uniffi.core_client_ffi.FfiVideoCodec
import uniffi.core_client_ffi.HostEventListener
import uniffi.core_client_ffi.parseRelayConfig

/**
 * Foreground service (`specialUse`) hosting the Android Root Host inside the same unified APK.
 *
 * Bridges Rust's [AndroidHostController] (Noise-IKpsk2 0-RTT directory + E2EE session host) with
 * the privileged `su` + `app_process` [RootHostDaemon] over a UID-0-verified, nonce-authenticated
 * [LocalServerSocket].
 */
class AndroidHostService : Service(), HostEventListener {
    companion object {
        private const val TAG = "AndroidHostService"
        private const val CHANNEL_ID = "relay_android_host"
        private const val NOTIF_ID = 2041
        const val ACTION_STOP_HOST = "com.remotedesktop.client.host.STOP_HOST"
        const val ACTION_RESTART_CONTROLLER = "com.remotedesktop.client.host.RESTART_CONTROLLER"
        private const val MAX_DAEMON_RESTARTS = 5
        private const val ACCEPT_TIMEOUT_MS = 15_000L
        private const val MAX_ACCEPT_ATTEMPTS = 8
        private const val AUTH_NONCE_BYTES = 32
        private const val AUTH_HANDSHAKE_TIMEOUT_MS = 5_000
        private const val MIN_HEALTHY_UPTIME_MS = 15_000L
        private const val CMD_CHANNEL_CAPACITY = 512
        private const val MAX_CLIPBOARD_BYTES = 64 * 1024
        private const val SHUTDOWN_WRITE_TIMEOUT_MS = 500L
    }

    private data class DaemonCmd(val type: Byte, val payload: ByteArray)

    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private val destroying = AtomicBoolean(false)
    private val daemonRestarts = AtomicInteger(0)
    private val daemonOutRef = AtomicReference<OutputStream?>(null)
    private val controllerLock = Any()
    private val controllerRef = AtomicReference<AndroidHostController?>(null)
    private val serverSocketRef = AtomicReference<LocalServerSocket?>(null)
    private val daemonProcRef = AtomicReference<Process?>(null)
    private val activeClientRef = AtomicReference<String?>(null)
    private val mainHandler = Handler(Looper.getMainLooper())
    private val cmdChannel = Channel<DaemonCmd>(capacity = CMD_CHANNEL_CAPACITY)
    private val shutdownExecutor = Executors.newSingleThreadExecutor { r ->
        Thread(r, "rp-host-shutdown").apply { isDaemon = true }
    }
    private val secureRandom = SecureRandom()

    private var wakeLock: PowerManager.WakeLock? = null
    private var wifiLock: WifiManager.WifiLock? = null
    private var daemonJob: Job? = null
    private var cmdWriterJob: Job? = null

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        AndroidHostManager.ensureLoaded(applicationContext)
        ensureNotificationChannel()
        startForeground(NOTIF_ID, buildNotification("正在启动被控端..."))
        cmdWriterJob = scope.launch { drainDaemonCommands() }
        daemonJob = scope.launch { startAll() }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            ACTION_STOP_HOST -> {
                AndroidHostManager.stopHost(applicationContext)
                stopSelf()
                return START_NOT_STICKY
            }
            ACTION_RESTART_CONTROLLER -> {
                scope.launch { startController() }
            }
        }
        return START_STICKY
    }

    override fun onDestroy() {
        destroying.set(true)
        daemonJob?.cancel()
        cmdWriterJob?.cancel()
        cmdChannel.close()

        // Synchronously flush CMD_SHUTDOWN before closing socket / killing daemon
        val outForShutdown = daemonOutRef.get()
        if (outForShutdown != null) {
            val f = shutdownExecutor.submit {
                runCatching { HostProtocolCodec.writeFrame(outForShutdown, HostProtocolCodec.CMD_SHUTDOWN, ByteArray(0)) }
            }
            runCatching { f.get(SHUTDOWN_WRITE_TIMEOUT_MS, TimeUnit.MILLISECONDS) }
        }
        shutdownExecutor.shutdownNow()

        synchronized(controllerLock) {
            controllerRef.getAndSet(null)?.let { ctrl ->
                runCatching { ctrl.stop() }
                runCatching { ctrl.close() }
            }
        }
        runCatching { daemonOutRef.getAndSet(null)?.close() }
        runCatching { serverSocketRef.getAndSet(null)?.close() }
        daemonProcRef.getAndSet(null)?.let { proc ->
            runCatching { proc.destroyForcibly() }
            runCatching { proc.waitFor(1, TimeUnit.SECONDS) }
            runCatching { proc.inputStream.close() }
            runCatching { proc.outputStream.close() }
            runCatching { proc.errorStream.close() }
        }
        releaseLocks()
        scope.cancel()
        AndroidHostManager.onServiceState(false, null, "已停止")
        super.onDestroy()
    }

    private suspend fun startAll() {
        startController()
        runDaemonSupervisorLoop()
    }

    private fun startController() {
        synchronized(controllerLock) {
            if (destroying.get()) return
            val relayCfg = loadSavedRelayConfig()
            if (relayCfg == null) {
                controllerRef.getAndSet(null)?.let { old ->
                    runCatching { old.stop() }
                    runCatching { old.close() }
                }
                if (activeClientRef.getAndSet(null) != null) {
                    sendDaemonCmd(HostProtocolCodec.CMD_STOP_STREAM, ByteArray(0))
                    releaseLocks()
                }
                val msg = "未配置中继节点，请在设置中先配置 VPS 接入码"
                AndroidHostManager.onServiceState(false, null, msg)
                updateNotification(msg)
                return
            }
            val st = AndroidHostManager.state.value
            val storageDir = File(filesDir, "relay_desktop").apply { mkdirs() }.absolutePath
            val existing = controllerRef.get()
            val ctrl = existing ?: runCatching {
                AndroidHostController(storageDir, this)
            }.onFailure { t ->
                Log.e(TAG, "Failed to init AndroidHostController", t)
                AndroidHostManager.onServiceState(false, null, "初始化失败：${t.message}")
                updateNotification("初始化失败")
            }.getOrNull() ?: return

            if (existing == null) {
                controllerRef.set(ctrl)
                AndroidHostManager.onServiceRoomId(applicationContext, ctrl.roomId())
            }

            val corePrefs = getSharedPreferences("relay_desktop_core_prefs", Context.MODE_PRIVATE)
            val p2pEnabled = corePrefs.getBoolean("p2p_enabled", true)
            val fecMode = when (corePrefs.getString("fec_mode", "auto")?.lowercase()) {
                "off", "none" -> FfiFecMode.OFF
                "always", "aggressive" -> FfiFecMode.ALWAYS
                else -> FfiFecMode.AUTO
            }

            runCatching {
                ctrl.start(
                    relayConfig = relayCfg,
                    hostName = st.hostName.ifBlank { Build.MODEL ?: "Android-Host" },
                    width = 1080u,
                    height = 2400u,
                    fps = st.targetFps.coerceIn(15, 120).toUByte(),
                    fecMode = fecMode,
                    p2pEnabled = p2pEnabled,
                )
                updateNotification("被控端待机中 · ${st.hostName}")
            }.onFailure { t ->
                Log.e(TAG, "Failed to start AndroidHostController", t)
                AndroidHostManager.onServiceState(false, null, "连接中继失败：${t.message}")
                updateNotification("连接中继失败")
            }
        }
    }

    private fun loadSavedRelayConfig(): FfiRelayConfig? {
        val cfgFile = File(filesDir, "relay_desktop/relay_config.txt")
        if (!cfgFile.exists()) return null
        val raw = runCatching { cfgFile.readText().trim() }.getOrNull().orEmpty()
        if (raw.isEmpty()) return null
        return runCatching { parseRelayConfig(raw) }.getOrNull()
    }

    private data class DaemonSessionResult(val connected: Boolean, val uptimeMs: Long)

    private suspend fun runDaemonSupervisorLoop() {
        var backoffMs = 1_000L
        while (!destroying.get() && scope.isActive) {
            val result = runSingleDaemonSession()
            if (destroying.get()) break
            if (result.connected && result.uptimeMs >= MIN_HEALTHY_UPTIME_MS) {
                daemonRestarts.set(0)
                backoffMs = 1_000L
            }
            val attempt = daemonRestarts.incrementAndGet()
            if (attempt > MAX_DAEMON_RESTARTS) {
                AndroidHostManager.onServiceState(
                    controllerRef.get()?.isRunning() == true,
                    activeClientRef.get(),
                    "Root 采集进程多次退出，请检查 Root 授权",
                )
                updateNotification("Root 采集异常，请检查授权")
                break
            }
            Log.w(TAG, "RootHostDaemon exited (connected=${result.connected}, uptime=${result.uptimeMs}ms); restart $attempt/$MAX_DAEMON_RESTARTS in ${backoffMs}ms")
            delay(backoffMs)
            backoffMs = (backoffMs * 2L).coerceAtMost(10_000L)
        }
    }

    private fun preparePrivateIpcDir(): File {
        val dir = File(filesDir, "host_ipc")
        if (!dir.exists()) dir.mkdirs()
        // Enforce 0700 so only this app UID and root (uid=0) can traverse or read nonce files
        dir.setReadable(false, false)
        dir.setReadable(true, true)
        dir.setWritable(false, false)
        dir.setWritable(true, true)
        dir.setExecutable(false, false)
        dir.setExecutable(true, true)
        return dir
    }

    private fun writePrivateNonceFile(ipcDir: File, socketName: String, nonce: ByteArray): File {
        val f = File(ipcDir, "$socketName.nonce")
        f.writeBytes(nonce)
        f.setReadable(false, false)
        f.setReadable(true, true)
        f.setWritable(false, false)
        f.setWritable(true, true)
        return f
    }

    private fun escapeShellSingleQuoted(value: String): String =
        value.replace("'", "'\\''")

    private fun runSingleDaemonSession(): DaemonSessionResult {
        val socketName = "rp_host_${UUID.randomUUID().toString().replace("-", "")}"
        val expectedNonce = ByteArray(AUTH_NONCE_BYTES).also { secureRandom.nextBytes(it) }
        val ipcDir = preparePrivateIpcDir()
        val nonceFile = runCatching { writePrivateNonceFile(ipcDir, socketName, expectedNonce) }.getOrNull()
            ?: return DaemonSessionResult(false, 0L)
        val server = runCatching { LocalServerSocket(socketName) }.getOrNull() ?: run {
            runCatching { nonceFile.delete() }
            return DaemonSessionResult(false, 0L)
        }
        serverSocketRef.set(server)
        var clientSocket: LocalSocket? = null
        var proc: Process? = null
        var connected = false
        var connectedAtMs = 0L
        val acceptDone = AtomicBoolean(false)

        try {
            val st = AndroidHostManager.state.value
            val escapedApk = escapeShellSingleQuoted(applicationInfo.sourceDir)
            val escapedNoncePath = escapeShellSingleQuoted(nonceFile.absolutePath)
            val cmd = "CLASSPATH='$escapedApk' exec app_process /system/bin ${RootHostDaemon::class.java.name} " +
                "$socketName ${st.maxLongEdge} ${st.targetFps} ${st.bitrateKbps} '$escapedNoncePath'"
            proc = ProcessBuilder("su", "-c", cmd)
                .redirectErrorStream(true)
                .start()
            daemonProcRef.set(proc)

            // Drain daemon stdout/stderr on helper thread so pipe never stalls
            val procRef = proc
            val logThread = Thread({
                runCatching {
                    procRef.inputStream.bufferedReader().useLines { lines ->
                        lines.forEach { line -> Log.d(TAG, "[daemon] $line") }
                    }
                }
            }, "rp-host-log-drain").apply {
                isDaemon = true
                start()
            }

            // Race server.accept() against early su/app_process exit and overall timeout
            val deadlineMs = SystemClock.elapsedRealtime() + ACCEPT_TIMEOUT_MS
            val acceptWatchdog = Thread({
                while (!acceptDone.get() && !destroying.get()) {
                    if (!procRef.isAlive || SystemClock.elapsedRealtime() >= deadlineMs) {
                        Log.w(TAG, "RootHostDaemon accept aborted (alive=${procRef.isAlive}, destroying=${destroying.get()})")
                        runCatching { server.close() }
                        break
                    }
                    try {
                        Thread.sleep(150L)
                    } catch (_: InterruptedException) {
                        break
                    }
                }
            }, "rp-host-accept-watchdog").apply {
                isDaemon = true
                start()
            }

            // Accept loop enforcing peerCredentials.uid == 0 and closing server immediately after root connects
            var acceptedSocket: LocalSocket? = null
            var attempts = 0
            while (!destroying.get() && attempts < MAX_ACCEPT_ATTEMPTS && SystemClock.elapsedRealtime() < deadlineMs) {
                attempts++
                val candidate = server.accept()
                val peerUid = runCatching { candidate.peerCredentials?.uid }.getOrNull()
                if (peerUid != 0) {
                    Log.w(TAG, "Rejected unauthorized IPC connection from uid=$peerUid")
                    runCatching { candidate.close() }
                    continue
                }
                acceptedSocket = candidate
                break
            }
            acceptDone.set(true)
            acceptWatchdog.interrupt()
            runCatching { server.close() }
            serverSocketRef.compareAndSet(server, null)

            clientSocket = acceptedSocket ?: return DaemonSessionResult(false, 0L)

            // Verify 256-bit nonce read from private 0600 file inside 0700 filesDir/host_ipc
            val input = clientSocket.inputStream
            clientSocket.soTimeout = AUTH_HANDSHAKE_TIMEOUT_MS
            val authFrame = HostProtocolCodec.readFrame(input)
            if (authFrame == null ||
                authFrame.type != HostProtocolCodec.MSG_AUTH_NONCE ||
                !MessageDigest.isEqual(authFrame.payload, expectedNonce)
            ) {
                Log.w(TAG, "Rejected RootHostDaemon connection due to invalid auth nonce")
                return DaemonSessionResult(false, 0L)
            }
            clientSocket.soTimeout = 0
            runCatching { nonceFile.delete() }

            connected = true
            connectedAtMs = SystemClock.elapsedRealtime()
            val out = clientSocket.outputStream
            daemonOutRef.set(out)

            if (activeClientRef.get() != null) {
                sendDaemonCmd(HostProtocolCodec.CMD_START_STREAM, ByteArray(0))
                if (st.screenOffOnConnect) {
                    sendDaemonCmd(HostProtocolCodec.CMD_SCREEN_POWER, byteArrayOf(0))
                }
            }

            while (!destroying.get()) {
                val frame = HostProtocolCodec.readFrame(input) ?: break
                handleDaemonFrame(frame.type, frame.payload)
            }
            logThread.interrupt()
        } catch (t: Throwable) {
            if (!destroying.get()) {
                Log.w(TAG, "Daemon session error: ${t.message}")
            }
        } finally {
            acceptDone.set(true)
            daemonOutRef.set(null)
            runCatching { clientSocket?.close() }
            runCatching { server.close() }
            serverSocketRef.compareAndSet(server, null)
            runCatching { nonceFile.delete() }
            if (proc != null) {
                runCatching { proc.destroyForcibly() }
                runCatching { proc.waitFor(1, TimeUnit.SECONDS) }
                runCatching { proc.inputStream.close() }
                runCatching { proc.outputStream.close() }
                runCatching { proc.errorStream.close() }
                daemonProcRef.compareAndSet(proc, null)
            }
        }
        val uptimeMs = if (connected && connectedAtMs > 0L) {
            (SystemClock.elapsedRealtime() - connectedAtMs).coerceAtLeast(0L)
        } else {
            0L
        }
        return DaemonSessionResult(connected, uptimeMs)
    }

    private fun handleDaemonFrame(type: Byte, payload: ByteArray) {
        val ctrl = controllerRef.get() ?: return
        when (type) {
            HostProtocolCodec.MSG_VIDEO_CONFIG -> {
                val cfg = HostProtocolCodec.decodeVideoConfig(payload)
                val codec = if (cfg.codec == HostProtocolCodec.CODEC_HEVC) {
                    FfiVideoCodec.HEVC
                } else {
                    FfiVideoCodec.H264
                }
                runCatching {
                    ctrl.sendVideoConfig(
                        codec = codec,
                        width = cfg.width.coerceIn(2, 65535).toUShort(),
                        height = cfg.height.coerceIn(2, 65535).toUShort(),
                        fps = cfg.fps.coerceIn(1, 240).toUByte(),
                        extradata = cfg.extradata,
                    )
                }
            }

            HostProtocolCodec.MSG_VIDEO_FRAME -> {
                val vf = HostProtocolCodec.decodeVideoFrame(payload)
                runCatching {
                    ctrl.sendVideoFrame(
                        timestampUs = vf.timestampUs.coerceAtLeast(0L).toULong(),
                        isIdr = vf.isIdr,
                        data = vf.data,
                    )
                }
            }

            HostProtocolCodec.MSG_PREVIEW_JPEG -> {
                val pv = HostProtocolCodec.decodePreviewJpeg(payload)
                runCatching {
                    ctrl.publishPreviewJpeg(
                        width = pv.width.coerceIn(0, 65535).toUShort(),
                        height = pv.height.coerceIn(0, 65535).toUShort(),
                        locked = pv.locked,
                        screenState = mapScreenState(pv.screenState),
                        jpegBytes = pv.jpeg,
                    )
                }
            }

            HostProtocolCodec.MSG_HOST_STATUS -> {
                val hs = HostProtocolCodec.decodeHostStatus(payload)
                val mapped = mapScreenState(hs.screenState)
                runCatching {
                    ctrl.updateHostStatus(
                        width = hs.width.coerceIn(2, 65535).toUShort(),
                        height = hs.height.coerceIn(2, 65535).toUShort(),
                        fps = hs.fps.coerceIn(1, 240).toUByte(),
                        locked = hs.locked,
                        screenState = mapped,
                    )
                }
                runCatching {
                    ctrl.sendHostLockState(
                        locked = hs.locked,
                        serviceReady = true,
                        statusHint = if (hs.locked) "手机已锁屏" else null,
                    )
                }
            }

            HostProtocolCodec.MSG_LOG -> {
                Log.i(TAG, "[RootDaemon] ${HostProtocolCodec.decodeUtf8(payload)}")
            }
        }
    }

    private fun mapScreenState(raw: Byte): FfiHostScreenState = when (raw) {
        HostProtocolCodec.SCREEN_LOCKED -> FfiHostScreenState.LOCKED
        HostProtocolCodec.SCREEN_OFF -> FfiHostScreenState.SCREEN_OFF
        else -> FfiHostScreenState.ACTIVE
    }

    private suspend fun drainDaemonCommands() {
        for (cmd in cmdChannel) {
            if (destroying.get()) break
            val out = daemonOutRef.get() ?: continue
            runCatching { HostProtocolCodec.writeFrame(out, cmd.type, cmd.payload) }
        }
    }

    private fun sendDaemonCmd(type: Byte, payload: ByteArray) {
        if (destroying.get() || daemonOutRef.get() == null) return
        val res = cmdChannel.trySend(DaemonCmd(type, payload))
        if (res.isFailure) {
            Log.w(TAG, "Dropped IPC command type=0x${(type.toInt() and 0xFF).toString(16)}: channel full or closed")
        }
    }

    // -------------------------------------------------------------------------
    // HostEventListener (called by Rust callback dispatcher)
    // -------------------------------------------------------------------------

    override fun onHostStateChanged(running: Boolean, connectedClient: String?, statusText: String) {
        val prev = activeClientRef.getAndSet(connectedClient)
        AndroidHostManager.onServiceState(running, connectedClient, statusText)
        updateNotification(
            when {
                connectedClient != null -> "控制中 · $connectedClient"
                running -> "被控端待机中 · ${AndroidHostManager.state.value.hostName}"
                else -> statusText
            },
        )
        if (prev == null && connectedClient != null) {
            acquireLocks()
            sendDaemonCmd(HostProtocolCodec.CMD_START_STREAM, ByteArray(0))
            if (AndroidHostManager.state.value.screenOffOnConnect) {
                sendDaemonCmd(HostProtocolCodec.CMD_SCREEN_POWER, byteArrayOf(0))
            }
        } else if (prev != null && connectedClient == null) {
            sendDaemonCmd(HostProtocolCodec.CMD_STOP_STREAM, ByteArray(0))
            if (AndroidHostManager.state.value.screenOffOnConnect) {
                sendDaemonCmd(HostProtocolCodec.CMD_SCREEN_POWER, byteArrayOf(1))
            }
            releaseLocks()
        }
    }

    override fun onInputTouch(points: List<FfiTouchPoint>) {
        val mapped = points.map { pt ->
            val phase = when (pt.phase) {
                FfiTouchPhase.DOWN -> HostProtocolCodec.TOUCH_DOWN
                FfiTouchPhase.MOVE -> HostProtocolCodec.TOUCH_MOVE
                FfiTouchPhase.UP -> HostProtocolCodec.TOUCH_UP
                FfiTouchPhase.CANCEL -> HostProtocolCodec.TOUCH_CANCEL
            }
            HostProtocolCodec.TouchPointData(
                id = pt.id.toInt(),
                phase = phase,
                normX = pt.x.toInt(),
                normY = pt.y.toInt(),
            )
        }
        sendDaemonCmd(HostProtocolCodec.CMD_TOUCH, HostProtocolCodec.encodeTouch(mapped))
    }

    override fun onInputMouseAbs(x: UShort, y: UShort) {
        sendDaemonCmd(HostProtocolCodec.CMD_MOUSE_ABS, HostProtocolCodec.encodeMouseAbs(x.toInt(), y.toInt()))
    }

    override fun onInputMouseButton(button: FfiMouseButton, pressed: Boolean) {
        val tag = when (button) {
            FfiMouseButton.LEFT -> HostProtocolCodec.BTN_LEFT
            FfiMouseButton.RIGHT -> HostProtocolCodec.BTN_RIGHT
            FfiMouseButton.MIDDLE -> HostProtocolCodec.BTN_MIDDLE
            FfiMouseButton.X1, FfiMouseButton.X2 -> return
        }
        sendDaemonCmd(HostProtocolCodec.CMD_MOUSE_BUTTON, HostProtocolCodec.encodeMouseButton(tag, pressed))
    }

    override fun onInputMouseWheel(dx: Short, dy: Short) {
        sendDaemonCmd(HostProtocolCodec.CMD_MOUSE_WHEEL, HostProtocolCodec.encodeMouseWheel(dx.toInt(), dy.toInt()))
    }

    override fun onInputKey(scancode: UShort, vk: UShort, pressed: Boolean, modifiers: UByte) {
        sendDaemonCmd(
            HostProtocolCodec.CMD_KEY,
            HostProtocolCodec.encodeKey(scancode.toInt(), vk.toInt(), pressed, modifiers.toInt()),
        )
    }

    private fun setAppClipboardText(text: String): Boolean {
        val writeBlock = {
            runCatching {
                val cm = applicationContext.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager
                    ?: return@runCatching false
                cm.setPrimaryClip(ClipData.newPlainText("relay", text))
                true
            }.getOrDefault(false)
        }
        if (Looper.myLooper() === Looper.getMainLooper()) {
            return writeBlock()
        }
        val okRef = AtomicBoolean(false)
        val latch = CountDownLatch(1)
        val posted = mainHandler.post {
            try {
                okRef.set(writeBlock())
            } finally {
                latch.countDown()
            }
        }
        if (!posted) return false
        runCatching { latch.await(300L, TimeUnit.MILLISECONDS) }
        return okRef.get()
    }

    override fun onInputUnicode(text: String) {
        if (text.isEmpty()) return
        val asciiSafe = text.all { it.code in 0x20..0x7E }
        if (asciiSafe) {
            sendDaemonCmd(HostProtocolCodec.CMD_UNICODE, HostProtocolCodec.encodeUtf8(text))
            return
        }
        // Write clipboard from the app process (valid UID/package on Android 14-16), then paste via root
        if (setAppClipboardText(text)) {
            sendDaemonCmd(HostProtocolCodec.CMD_PASTE, ByteArray(0))
        } else {
            sendDaemonCmd(HostProtocolCodec.CMD_UNICODE, HostProtocolCodec.encodeUtf8(text))
        }
    }

    override fun onClipboard(seqHash: ULong, text: String) {
        if (text.isEmpty()) return
        val bytes = HostProtocolCodec.encodeUtf8(text)
        if (bytes.size > MAX_CLIPBOARD_BYTES) {
            Log.d(TAG, "Ignoring oversized clipboard seq=$seqHash bytes=${bytes.size}")
            return
        }
        if (!setAppClipboardText(text)) {
            sendDaemonCmd(HostProtocolCodec.CMD_CLIPBOARD, bytes)
        }
    }

    override fun onRequestIdr(reason: FfiIdrReason) {
        sendDaemonCmd(HostProtocolCodec.CMD_REQUEST_IDR, ByteArray(0))
    }

    override fun onDisplayConfig(config: FfiDisplayConfig) {
        val longEdge = maxOf(config.targetWidth.toInt(), config.targetHeight.toInt()).let {
            if (it in 480..2560) it else AndroidHostManager.state.value.maxLongEdge
        }
        val fps = config.fps.toInt().let { if (it in 15..120) it else AndroidHostManager.state.value.targetFps }
        sendDaemonCmd(HostProtocolCodec.CMD_DISPLAY_CONFIG, HostProtocolCodec.encodeDisplayConfig(longEdge, fps))
    }

    override fun onQualityConfig(config: FfiQualityConfig) {
        val codecByte = if (config.preferCodec == FfiVideoCodec.HEVC) {
            HostProtocolCodec.CODEC_HEVC
        } else {
            HostProtocolCodec.CODEC_H264
        }
        sendDaemonCmd(
            HostProtocolCodec.CMD_QUALITY_CONFIG,
            HostProtocolCodec.encodeQualityConfig(config.maxBitrateKbps.toInt().coerceIn(800, 25000), codecByte),
        )
    }

    override fun onSessionMode(config: FfiSessionModeConfig) {
        // Ignored on Android single-screen host
    }

    override fun onSystemAction(action: FfiSystemAction) {
        val payload = when (action) {
            is FfiSystemAction.LockScreen -> HostProtocolCodec.encodeSystemAction(HostProtocolCodec.ACTION_LOCK)
            is FfiSystemAction.Restart -> HostProtocolCodec.encodeSystemAction(HostProtocolCodec.ACTION_RESTART)
            is FfiSystemAction.Shutdown -> HostProtocolCodec.encodeSystemAction(HostProtocolCodec.ACTION_SHUTDOWN)
            is FfiSystemAction.QueryLockState -> HostProtocolCodec.encodeSystemAction(HostProtocolCodec.ACTION_QUERY_LOCK)
            is FfiSystemAction.UnlockScreen -> HostProtocolCodec.encodeSystemAction(
                HostProtocolCodec.ACTION_UNLOCK,
                action.credential,
            )
        }
        sendDaemonCmd(HostProtocolCodec.CMD_SYSTEM_ACTION, payload)
    }

    override fun onPreviewWatchChanged(active: Boolean, maxBytes: UInt, quality: String) {
        sendDaemonCmd(
            HostProtocolCodec.CMD_PREVIEW_WATCH,
            HostProtocolCodec.encodePreviewWatch(active, maxBytes.toInt(), quality),
        )
    }

    // -------------------------------------------------------------------------
    // Locks & Foreground Notification
    // -------------------------------------------------------------------------

    private fun acquireLocks() {
        runCatching {
            val pm = getSystemService(Context.POWER_SERVICE) as PowerManager
            wakeLock = pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "relaydesktop:android_host").apply {
                setReferenceCounted(false)
                acquire()
            }
        }
        runCatching {
            val wm = applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
            val mode = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                WifiManager.WIFI_MODE_FULL_LOW_LATENCY
            } else {
                @Suppress("DEPRECATION")
                WifiManager.WIFI_MODE_FULL_HIGH_PERF
            }
            wifiLock = wm.createWifiLock(mode, "relaydesktop:android_host_wifi").apply {
                setReferenceCounted(false)
                acquire()
            }
        }
    }

    private fun releaseLocks() {
        runCatching { wakeLock?.takeIf { it.isHeld }?.release() }
        wakeLock = null
        runCatching { wifiLock?.takeIf { it.isHeld }?.release() }
        wifiLock = null
    }

    private fun ensureNotificationChannel() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            val nm = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
            if (nm.getNotificationChannel(CHANNEL_ID) == null) {
                nm.createNotificationChannel(
                    NotificationChannel(
                        CHANNEL_ID,
                        "Android 被控端服务",
                        NotificationManager.IMPORTANCE_LOW,
                    ).apply {
                        description = "在后台保持本机作为 Root 远程被控端在线"
                    },
                )
            }
        }
    }

    private fun buildNotification(text: String): Notification {
        val openIntent = PendingIntent.getActivity(
            this,
            0,
            Intent(this, MainActivity::class.java),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
        val stopIntent = PendingIntent.getService(
            this,
            1,
            Intent(this, AndroidHostService::class.java).apply { action = ACTION_STOP_HOST },
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
        return NotificationCompat.Builder(this, CHANNEL_ID)
            .setSmallIcon(android.R.drawable.stat_sys_data_bluetooth)
            .setContentTitle("Relay Desktop 被控端")
            .setContentText(text)
            .setOngoing(true)
            .setContentIntent(openIntent)
            .addAction(0, "停止", stopIntent)
            .build()
    }

    private fun updateNotification(text: String) {
        runCatching {
            val nm = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
            nm.notify(NOTIF_ID, buildNotification(text))
        }
    }
}
