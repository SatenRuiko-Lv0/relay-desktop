package com.remotedesktop.client.ui

/**
 * Pure Kotlin helper for Chinese/Unicode IME direct commit handling.
 *
 * - Ignores composing/pre-edit text so pinyin/stroke candidates are not prematurely sent.
 * - Ignores empty strings.
 * - Chunks payloads at `<= 4096` UTF-8 bytes along valid UTF-16 codepoint boundaries
 *   to satisfy `core-client-ffi` `sendUnicodeText` limits.
 */
object ImeCommitHelper {
    const val MAX_UNICODE_UTF8_BYTES = 4096

    /**
     * Evaluates an IME text-field update. Returns the finalized text to commit if and only if
     * [hasComposition] is false and [text] is non-empty; otherwise returns `null`.
     */
    fun extractFinalizedCommit(text: String, hasComposition: Boolean): String? {
        if (hasComposition || text.isEmpty()) return null
        return text
    }

    /**
     * Splits [text] into non-empty chunks each encoded in `<= maxBytes` UTF-8 bytes,
     * never splitting surrogate pairs or multi-byte UTF-8 sequences.
     */
    fun chunkUtf8(text: String, maxBytes: Int = MAX_UNICODE_UTF8_BYTES): List<String> {
        if (text.isEmpty() || maxBytes <= 0) return emptyList()
        val fullBytes = text.toByteArray(Charsets.UTF_8)
        if (fullBytes.size <= maxBytes) return listOf(text)

        val chunks = ArrayList<String>()
        val sb = StringBuilder()
        var currentBytes = 0
        var i = 0
        while (i < text.length) {
            val cp = text.codePointAt(i)
            val charCount = Character.charCount(cp)
            val cpUtf8Len = utf8Length(cp)

            if (cpUtf8Len > maxBytes) {
                // Unreachable for valid maxBytes >= 4, skip safely
                i += charCount
                continue
            }

            if (currentBytes + cpUtf8Len > maxBytes && sb.isNotEmpty()) {
                chunks.add(sb.toString())
                sb.setLength(0)
                currentBytes = 0
            }

            sb.appendCodePoint(cp)
            currentBytes += cpUtf8Len
            i += charCount
        }
        if (sb.isNotEmpty()) {
            chunks.add(sb.toString())
        }
        return chunks
    }

    private fun utf8Length(codePoint: Int): Int = when {
        codePoint <= 0x7F -> 1
        codePoint <= 0x7FF -> 2
        codePoint <= 0xFFFF -> 3
        else -> 4
    }
}
