package com.remotedesktop.client.host

import android.content.Context
import android.content.Intent
import android.os.Build
import android.os.UserManager
import androidx.core.content.ContextCompat
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.flow.updateAndGet
import kotlinx.coroutines.launch

data class AndroidHostUiState(
    val enabled: Boolean = false,
    val running: Boolean = false,
    val rootChecked: Boolean = false,
    val rootAvailable: Boolean = false,
    val rootChecking: Boolean = false,
    val hostName: String = Build.MODEL.orEmpty().ifBlank { "Android-Host" },
    val roomId: String? = null,
    val connectedClient: String? = null,
    val statusText: String = "未启动",
    val bootAutostart: Boolean = false,
    val screenOffOnConnect: Boolean = false,
    val maxLongEdge: Int = 1080,
    val targetFps: Int = 60,
    val bitrateKbps: Int = 6000,
)

/**
 * Process-wide singleton managing Android Root Host preferences, root availability probe,
 * and [AndroidHostService] lifecycle.
 */
object AndroidHostManager {
    private const val PREFS_NAME = "android_host_prefs"
    private const val KEY_ENABLED = "enabled"
    private const val KEY_HOST_NAME = "host_name"
    private const val KEY_ROOM_ID = "room_id"
    private const val KEY_BOOT_AUTOSTART = "boot_autostart"
    private const val KEY_SCREEN_OFF_ON_CONNECT = "screen_off_on_connect"
    private const val KEY_MAX_LONG_EDGE = "max_long_edge"
    private const val KEY_TARGET_FPS = "target_fps"
    private const val KEY_BITRATE_KBPS = "bitrate_kbps"

    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private val _state = MutableStateFlow(AndroidHostUiState())
    val state: StateFlow<AndroidHostUiState> = _state.asStateFlow()

    @Volatile
    private var initialized = false
    private val rootCheckInFlight = AtomicBoolean(false)

    /** Side-effect-free loader safe to invoke from [AndroidHostService.onCreate] on boot/restart. */
    fun ensureLoaded(context: Context): AndroidHostUiState {
        if (initialized) return _state.value
        synchronized(this) {
            if (initialized) return _state.value
            val appCtx = context.applicationContext
            val um = appCtx.getSystemService(UserManager::class.java)
            if (um != null && !um.isUserUnlocked) {
                return _state.value
            }
            val p = appCtx.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            val defaultName = Build.MODEL.orEmpty().ifBlank { "Android-Host" }
            val loaded = AndroidHostUiState(
                enabled = p.getBoolean(KEY_ENABLED, false),
                hostName = p.getString(KEY_HOST_NAME, defaultName).orEmpty().ifBlank { defaultName },
                roomId = p.getString(KEY_ROOM_ID, null)?.takeIf { it.isNotBlank() },
                bootAutostart = p.getBoolean(KEY_BOOT_AUTOSTART, false),
                screenOffOnConnect = p.getBoolean(KEY_SCREEN_OFF_ON_CONNECT, false),
                maxLongEdge = p.getInt(KEY_MAX_LONG_EDGE, 1080).coerceIn(480, 2560),
                targetFps = p.getInt(KEY_TARGET_FPS, 60).coerceIn(15, 120),
                bitrateKbps = p.getInt(KEY_BITRATE_KBPS, 6000).coerceIn(1000, 25000),
            )
            _state.value = loaded
            initialized = true
            return loaded
        }
    }

    fun init(context: Context) {
        val appCtx = context.applicationContext
        val loaded = ensureLoaded(appCtx)
        if (loaded.enabled) {
            startService(appCtx)
        }
    }

    fun isBootAutostartEnabled(context: Context): Boolean {
        val appCtx = context.applicationContext
        val um = appCtx.getSystemService(UserManager::class.java)
        if (um != null && !um.isUserUnlocked) return false
        return runCatching {
            val p = appCtx.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            p.getBoolean(KEY_ENABLED, false) && p.getBoolean(KEY_BOOT_AUTOSTART, false)
        }.getOrDefault(false)
    }

    fun checkRootAccess(onResult: ((Boolean) -> Unit)? = null) {
        if (!rootCheckInFlight.compareAndSet(false, true)) return
        _state.update { it.copy(rootChecking = true) }
        scope.launch {
            var proc: Process? = null
            val ok = try {
                proc = ProcessBuilder("su", "-c", "id").redirectErrorStream(true).start()
                val outBuf = StringBuilder()
                val drainThread = Thread({
                    runCatching {
                        proc.inputStream.bufferedReader().use { r ->
                            val buf = CharArray(256)
                            var total = 0
                            while (total < 4096) {
                                val n = r.read(buf)
                                if (n <= 0) break
                                synchronized(outBuf) { outBuf.append(buf, 0, n) }
                                total += n
                            }
                        }
                    }
                }, "rp-root-check").apply {
                    isDaemon = true
                    start()
                }
                val finished = proc.waitFor(3, TimeUnit.SECONDS)
                if (!finished) {
                    proc.destroyForcibly()
                    runCatching { proc.waitFor(500, TimeUnit.MILLISECONDS) }
                    false
                } else {
                    drainThread.join(300L)
                    val out = synchronized(outBuf) { outBuf.toString() }
                    out.contains("uid=0")
                }
            } catch (_: Throwable) {
                false
            } finally {
                runCatching { proc?.inputStream?.close() }
                runCatching { proc?.outputStream?.close() }
                runCatching { proc?.errorStream?.close() }
                rootCheckInFlight.set(false)
            }
            _state.update {
                it.copy(
                    rootChecking = false,
                    rootChecked = true,
                    rootAvailable = ok,
                )
            }
            onResult?.invoke(ok)
        }
    }

    fun updatePrefs(context: Context, transform: (AndroidHostUiState) -> AndroidHostUiState) {
        val appCtx = context.applicationContext
        val next = synchronized(this) {
            _state.updateAndGet(transform).also { updated ->
                appCtx.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE).edit()
                    .putBoolean(KEY_ENABLED, updated.enabled)
                    .putString(KEY_HOST_NAME, updated.hostName)
                    .putString(KEY_ROOM_ID, updated.roomId)
                    .putBoolean(KEY_BOOT_AUTOSTART, updated.bootAutostart)
                    .putBoolean(KEY_SCREEN_OFF_ON_CONNECT, updated.screenOffOnConnect)
                    .putInt(KEY_MAX_LONG_EDGE, updated.maxLongEdge)
                    .putInt(KEY_TARGET_FPS, updated.targetFps)
                    .putInt(KEY_BITRATE_KBPS, updated.bitrateKbps)
                    .apply()
            }
        }
        @Suppress("UNUSED_VARIABLE")
        val unused = next
    }

    fun startHost(context: Context) {
        val appCtx = context.applicationContext
        updatePrefs(appCtx) { it.copy(enabled = true, statusText = "启动中...") }
        startService(appCtx)
    }

    fun stopHost(context: Context) {
        val appCtx = context.applicationContext
        updatePrefs(appCtx) { it.copy(enabled = false, running = false, connectedClient = null, statusText = "已停止") }
        runCatching { appCtx.stopService(Intent(appCtx, AndroidHostService::class.java)) }
    }

    fun onRelayConfigUpdated(context: Context) {
        val appCtx = context.applicationContext
        if (_state.value.enabled) {
            val intent = Intent(appCtx, AndroidHostService::class.java).apply {
                action = AndroidHostService.ACTION_RESTART_CONTROLLER
            }
            runCatching { ContextCompat.startForegroundService(appCtx, intent) }
        }
    }

    internal fun onServiceRoomId(context: Context, roomId: String) {
        if (roomId.isBlank()) return
        val appCtx = context.applicationContext
        synchronized(this) {
            _state.update { it.copy(roomId = roomId) }
            appCtx.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE).edit()
                .putString(KEY_ROOM_ID, roomId)
                .apply()
        }
    }

    internal fun onServiceState(running: Boolean, connectedClient: String?, statusText: String) {
        _state.update {
            it.copy(
                running = running,
                connectedClient = connectedClient,
                statusText = statusText,
            )
        }
    }

    private fun startService(appCtx: Context) {
        val intent = Intent(appCtx, AndroidHostService::class.java)
        runCatching { ContextCompat.startForegroundService(appCtx, intent) }
            .onFailure { t ->
                _state.update { it.copy(running = false, statusText = "启动失败：${t.message}") }
            }
    }
}
