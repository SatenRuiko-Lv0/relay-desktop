package com.remotedesktop.client.ui

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.util.Log

/**
 * Pure Kotlin bidirectional clipboard anti-loop guard.
 *
 * Prevents echoing host-originated clipboard updates written to Android's clipboard
 * back to the host, and suppresses duplicate outbound/inbound transmissions.
 */
class ClipboardAntiLoopGuard {
    companion object {
        private const val FNV_OFFSET_BASIS = 0xcbf29ce484222325UL
        private const val FNV_PRIME = 0x100000001b3UL

        fun computeContentHash(text: String): ULong {
            var hash = FNV_OFFSET_BASIS
            for (b in text.toByteArray(Charsets.UTF_8)) {
                hash = hash xor (b.toUByte().toULong())
                hash *= FNV_PRIME
            }
            return hash
        }
    }

    private var lastInboundSeqHash: ULong? = null
    private var lastInboundContentHash: ULong? = null
    private var lastOutboundContentHash: ULong? = null

    @Synchronized
    fun onInboundClipboard(seqHash: ULong, text: String): Boolean {
        val contentHash = computeContentHash(text)
        if (lastInboundSeqHash == seqHash && lastInboundContentHash == contentHash) {
            return false
        }
        if (lastOutboundContentHash == contentHash && lastInboundSeqHash == seqHash) {
            return false
        }
        lastInboundSeqHash = seqHash
        lastInboundContentHash = contentHash
        return true
    }

    @Synchronized
    fun prepareOutboundClipboard(text: String): ULong? {
        if (text.isEmpty()) return null
        val contentHash = computeContentHash(text)
        if (contentHash == lastInboundContentHash || contentHash == lastOutboundContentHash) {
            return null
        }
        lastOutboundContentHash = contentHash
        return contentHash
    }
}

class AndroidClipboardBridge(
    context: Context,
    private val onSendClipboard: (ULong, String) -> Unit,
) {
    private val manager = context.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager
    val guard = ClipboardAntiLoopGuard()

    @Volatile
    private var suppressingLocalListener = false

    private val listener = ClipboardManager.OnPrimaryClipChangedListener {
        if (suppressingLocalListener) return@OnPrimaryClipChangedListener
        pushLocalClipboardIfChanged()
    }

    fun start() {
        try {
            manager?.addPrimaryClipChangedListener(listener)
        } catch (t: Throwable) {
            Log.w("ClipboardBridge", "Failed to register clipboard listener: ${t.message}")
        }
    }

    fun stop() {
        try {
            manager?.removePrimaryClipChangedListener(listener)
        } catch (_: Throwable) {
        }
    }

    fun applyInboundFromHost(seqHash: ULong, text: String) {
        if (!guard.onInboundClipboard(seqHash, text)) return
        val cm = manager ?: return
        try {
            suppressingLocalListener = true
            cm.setPrimaryClip(ClipData.newPlainText("RemoteDesktop", text))
        } catch (t: Throwable) {
            Log.w("ClipboardBridge", "Failed to write inbound clipboard: ${t.message}")
        } finally {
            suppressingLocalListener = false
        }
    }

    fun pushLocalClipboardIfChanged(): Boolean {
        val cm = manager ?: return false
        val text = try {
            cm.primaryClip?.takeIf { it.itemCount > 0 }?.getItemAt(0)?.coerceToText(null)?.toString()
        } catch (_: Throwable) {
            null
        } ?: return false

        val seqHash = guard.prepareOutboundClipboard(text) ?: return false
        onSendClipboard(seqHash, text)
        return true
    }
}
