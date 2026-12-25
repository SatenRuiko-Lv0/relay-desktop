package com.remotedesktop.client.ui

import android.content.ClipData
import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.Context
import android.os.Build
import android.os.SystemClock
import android.util.Log

/**
 * Pure Kotlin bidirectional clipboard anti-loop guard.
 *
 * Prevents echoing host-originated clipboard updates written to Android's clipboard
 * back to the host, and suppresses duplicate outbound/inbound transmissions.
 */
class ClipboardAntiLoopGuard {
    companion object {
        const val MAX_CLIPBOARD_BYTES = 256 * 1024
        private const val FNV_OFFSET_BASIS = 0xcbf29ce484222325UL
        private const val FNV_PRIME = 0x100000001b3UL

        /**
         * Streaming FNV-1a 64-bit hash over UTF-8 code units without allocating a full UTF-8 ByteArray.
         * Produces the exact same digest as hashing `text.toByteArray(Charsets.UTF_8)`.
         */
        fun computeContentHash(text: CharSequence): ULong {
            var hash = FNV_OFFSET_BASIS
            var i = 0
            val len = text.length
            while (i < len) {
                val c = text[i]
                val cp: Int
                if (Character.isHighSurrogate(c) && i + 1 < len && Character.isLowSurrogate(text[i + 1])) {
                    cp = Character.toCodePoint(c, text[i + 1])
                    i += 2
                } else if (Character.isSurrogate(c)) {
                    // Matches UTF-8 encoder replacement byte '?' (0x3F) for unpaired surrogates.
                    hash = (hash xor 0x3FUL) * FNV_PRIME
                    i += 1
                    continue
                } else {
                    cp = c.code
                    i += 1
                }
                when {
                    cp <= 0x7F -> {
                        hash = (hash xor cp.toULong()) * FNV_PRIME
                    }
                    cp <= 0x7FF -> {
                        hash = (hash xor (0xC0 or (cp shr 6)).toULong()) * FNV_PRIME
                        hash = (hash xor (0x80 or (cp and 0x3F)).toULong()) * FNV_PRIME
                    }
                    cp <= 0xFFFF -> {
                        hash = (hash xor (0xE0 or (cp shr 12)).toULong()) * FNV_PRIME
                        hash = (hash xor (0x80 or ((cp shr 6) and 0x3F)).toULong()) * FNV_PRIME
                        hash = (hash xor (0x80 or (cp and 0x3F)).toULong()) * FNV_PRIME
                    }
                    else -> {
                        hash = (hash xor (0xF0 or (cp shr 18)).toULong()) * FNV_PRIME
                        hash = (hash xor (0x80 or ((cp shr 12) and 0x3F)).toULong()) * FNV_PRIME
                        hash = (hash xor (0x80 or ((cp shr 6) and 0x3F)).toULong()) * FNV_PRIME
                        hash = (hash xor (0x80 or (cp and 0x3F)).toULong()) * FNV_PRIME
                    }
                }
            }
            return hash
        }

        /** Computes exact UTF-8 byte length without allocating a ByteArray, stopping once > [maxBytes]. */
        fun utf8LengthExceeds(text: CharSequence, maxBytes: Int = MAX_CLIPBOARD_BYTES): Boolean {
            if (text.length > maxBytes) return true
            var bytes = 0
            var i = 0
            val len = text.length
            while (i < len) {
                val c = text[i]
                if (Character.isHighSurrogate(c) && i + 1 < len && Character.isLowSurrogate(text[i + 1])) {
                    bytes += 4
                    i += 2
                } else if (Character.isSurrogate(c)) {
                    bytes += 1
                    i += 1
                } else {
                    val cp = c.code
                    bytes += when {
                        cp <= 0x7F -> 1
                        cp <= 0x7FF -> 2
                        else -> 3
                    }
                    i += 1
                }
                if (bytes > maxBytes) return true
            }
            return false
        }
    }

    private var lastSyncedContentHash: ULong? = null
    private var lastInboundSeqHash: ULong? = null

    @Synchronized
    fun shouldAcceptInbound(seqHash: ULong, text: String): Boolean {
        if (seqHash != 0uL && lastInboundSeqHash == seqHash) {
            return false
        }
        val contentHash = computeContentHash(text)
        return lastSyncedContentHash != contentHash
    }

    @Synchronized
    fun markInboundApplied(seqHash: ULong, text: String) {
        if (seqHash != 0uL) {
            lastInboundSeqHash = seqHash
        }
        lastSyncedContentHash = computeContentHash(text)
    }

    @Synchronized
    fun onInboundClipboard(seqHash: ULong, text: String): Boolean {
        if (!shouldAcceptInbound(seqHash, text)) {
            return false
        }
        markInboundApplied(seqHash, text)
        return true
    }

    @Synchronized
    fun prepareOutboundCandidate(text: String): ULong? {
        if (text.isEmpty() || utf8LengthExceeds(text)) return null
        val contentHash = computeContentHash(text)
        return if (contentHash == lastSyncedContentHash) null else contentHash
    }

    @Synchronized
    fun commitOutboundHash(contentHash: ULong) {
        lastSyncedContentHash = contentHash
        lastInboundSeqHash = null
    }

    @Synchronized
    fun prepareOutboundClipboard(text: String): ULong? {
        val contentHash = prepareOutboundCandidate(text) ?: return null
        lastSyncedContentHash = contentHash
        lastInboundSeqHash = null
        return contentHash
    }

    @Synchronized
    fun reset() {
        lastSyncedContentHash = null
        lastInboundSeqHash = null
    }
}

internal object ClipboardClipExtractor {
    private const val EXTRA_IS_SENSITIVE_COMPAT = "android.content.extra.IS_SENSITIVE"

    fun isSensitive(description: ClipDescription?): Boolean {
        val extras = description?.extras ?: return false
        val key = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            ClipDescription.EXTRA_IS_SENSITIVE
        } else {
            EXTRA_IS_SENSITIVE_COMPAT
        }
        return extras.getBoolean(key, false) || extras.getBoolean(EXTRA_IS_SENSITIVE_COMPAT, false)
    }

    /**
     * Reads plain text safely without invoking `ContentResolver` on `content://` or `file://` URIs,
     * skips sensitive clips (passwords/OTPs), and enforces [ClipboardAntiLoopGuard.MAX_CLIPBOARD_BYTES].
     */
    fun extractSafeText(clip: ClipData?): String? {
        if (clip == null || clip.itemCount <= 0) return null
        if (isSensitive(clip.description)) return null
        val item = clip.getItemAt(0) ?: return null
        val raw: CharSequence = when {
            item.text != null -> item.text
            item.uri != null -> {
                val scheme = item.uri.scheme?.lowercase()
                if (scheme == "http" || scheme == "https") {
                    item.uri.toString()
                } else {
                    return null
                }
            }
            else -> return null
        }
        if (raw.isEmpty() || ClipboardAntiLoopGuard.utf8LengthExceeds(raw)) return null
        return raw.toString()
    }
}

class AndroidClipboardBridge(
    context: Context,
    private val canSend: () -> Boolean = { true },
    private val canAutoSend: () -> Boolean = canSend,
    private val sendClipboardChecked: ((ULong, String) -> Boolean)? = null,
    private val clockMs: () -> Long = { SystemClock.elapsedRealtime() },
    private val onSendClipboard: (ULong, String) -> Unit = { _, _ -> },
) {
    companion object {
        private const val INBOUND_SUPPRESS_WINDOW_MS = 1_500L
    }

    private val appContext = context.applicationContext ?: context
    private val manager = appContext.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager
    val guard = ClipboardAntiLoopGuard()

    private val suppressLock = Any()
    private var suppressedHash: ULong? = null
    private var suppressedUntilMs: Long = 0L

    private var listenerRegistered = false

    private val listener = ClipboardManager.OnPrimaryClipChangedListener {
        pushLocalClipboardIfChanged(fromListener = true)
    }

    @Synchronized
    fun start() {
        if (listenerRegistered) return
        try {
            manager?.addPrimaryClipChangedListener(listener)
            listenerRegistered = true
        } catch (t: Throwable) {
            Log.w("ClipboardBridge", "Failed to register clipboard listener: ${t.message}")
        }
    }

    @Synchronized
    fun stop() {
        if (!listenerRegistered) return
        try {
            manager?.removePrimaryClipChangedListener(listener)
        } catch (_: Throwable) {
        } finally {
            listenerRegistered = false
        }
    }

    fun applyInboundFromHost(seqHash: ULong, text: String) {
        val cm = manager ?: return
        if (ClipboardAntiLoopGuard.utf8LengthExceeds(text)) return
        if (!guard.shouldAcceptInbound(seqHash, text)) return
        val contentHash = ClipboardAntiLoopGuard.computeContentHash(text)
        synchronized(suppressLock) {
            suppressedHash = contentHash
            suppressedUntilMs = clockMs() + INBOUND_SUPPRESS_WINDOW_MS
        }
        try {
            cm.setPrimaryClip(ClipData.newPlainText("RemoteDesktop", text))
            guard.markInboundApplied(seqHash, text)
        } catch (t: Throwable) {
            synchronized(suppressLock) {
                if (suppressedHash == contentHash) {
                    suppressedHash = null
                    suppressedUntilMs = 0L
                }
            }
            Log.w("ClipboardBridge", "Failed to write inbound clipboard: ${t.message}")
        }
    }

    private fun isSuppressedInboundEcho(contentHash: ULong): Boolean = synchronized(suppressLock) {
        val h = suppressedHash ?: return@synchronized false
        val now = clockMs()
        if (now > suppressedUntilMs) {
            suppressedHash = null
            suppressedUntilMs = 0L
            return@synchronized false
        }
        h == contentHash
    }

    fun pushLocalClipboardIfChanged(): Boolean = pushLocalClipboardIfChanged(fromListener = false)

    private fun pushLocalClipboardIfChanged(fromListener: Boolean): Boolean {
        if (!canSend()) return false
        if (fromListener && !canAutoSend()) return false
        val cm = manager ?: return false
        val text = try {
            ClipboardClipExtractor.extractSafeText(cm.primaryClip)
        } catch (_: Throwable) {
            null
        } ?: return false

        val candidateHash = ClipboardAntiLoopGuard.computeContentHash(text)
        if (fromListener && isSuppressedInboundEcho(candidateHash)) {
            return false
        }
        val seqHash = guard.prepareOutboundCandidate(text) ?: return false
        val sent = try {
            if (sendClipboardChecked != null) {
                sendClipboardChecked.invoke(seqHash, text)
            } else {
                onSendClipboard(seqHash, text)
                true
            }
        } catch (_: Throwable) {
            false
        }
        if (!sent || !canSend()) {
            return false
        }
        guard.commitOutboundHash(seqHash)
        return true
    }
}
