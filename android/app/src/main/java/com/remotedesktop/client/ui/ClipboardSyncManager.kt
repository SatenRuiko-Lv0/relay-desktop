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

    private var lastSyncedContentHash: ULong? = null

    @Synchronized
    fun shouldAcceptInbound(seqHash: ULong, text: String): Boolean {
        val contentHash = computeContentHash(text)
        return lastSyncedContentHash != contentHash
    }

    @Synchronized
    fun markInboundApplied(seqHash: ULong, text: String) {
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
        if (text.isEmpty()) return null
        val contentHash = computeContentHash(text)
        return if (contentHash == lastSyncedContentHash) null else contentHash
    }

    @Synchronized
    fun commitOutboundHash(contentHash: ULong) {
        lastSyncedContentHash = contentHash
    }

    @Synchronized
    fun prepareOutboundClipboard(text: String): ULong? {
        val contentHash = prepareOutboundCandidate(text) ?: return null
        lastSyncedContentHash = contentHash
        return contentHash
    }

    @Synchronized
    fun reset() {
        lastSyncedContentHash = null
    }
}

class AndroidClipboardBridge(
    context: Context,
    private val canSend: () -> Boolean = { true },
    private val sendClipboardChecked: ((ULong, String) -> Boolean)? = null,
    private val onSendClipboard: (ULong, String) -> Unit = { _, _ -> },
) {
    private val appContext = context.applicationContext ?: context
    private val manager = appContext.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager
    val guard = ClipboardAntiLoopGuard()

    @Volatile
    private var suppressingLocalListener = false

    private var listenerRegistered = false

    private val listener = ClipboardManager.OnPrimaryClipChangedListener {
        if (suppressingLocalListener) return@OnPrimaryClipChangedListener
        pushLocalClipboardIfChanged()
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
        if (!guard.shouldAcceptInbound(seqHash, text)) return
        try {
            suppressingLocalListener = true
            cm.setPrimaryClip(ClipData.newPlainText("RemoteDesktop", text))
            guard.markInboundApplied(seqHash, text)
        } catch (t: Throwable) {
            Log.w("ClipboardBridge", "Failed to write inbound clipboard: ${t.message}")
        } finally {
            suppressingLocalListener = false
        }
    }

    fun pushLocalClipboardIfChanged(): Boolean {
        if (!canSend()) return false
        val cm = manager ?: return false
        val text = try {
            cm.primaryClip?.takeIf { it.itemCount > 0 }?.getItemAt(0)?.coerceToText(appContext)?.toString()
        } catch (_: Throwable) {
            null
        } ?: return false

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
