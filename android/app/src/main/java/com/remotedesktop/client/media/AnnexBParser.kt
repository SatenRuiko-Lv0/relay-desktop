package com.remotedesktop.client.media

import uniffi.core_client_ffi.FfiVideoCodec
import java.io.ByteArrayOutputStream
import java.nio.ByteBuffer

/**
 * Pure Kotlin Annex-B H.264/HEVC NAL scanner for extracting parameter sets into `csd-0` / `csd-1`
 * and writing normalized frames directly into `MediaCodec` input buffers with zero intermediate copies.
 */
object AnnexBParser {

    data class SpsPps(
        val sps: ByteArray?,
        val pps: ByteArray?,
    ) {
        override fun equals(other: Any?): Boolean {
            if (this === other) return true
            if (other !is SpsPps) return false
            return sps.contentEquals(other.sps) && pps.contentEquals(other.pps)
        }

        override fun hashCode(): Int {
            var result = sps?.contentHashCode() ?: 0
            result = 31 * result + (pps?.contentHashCode() ?: 0)
            return result
        }
    }

    data class HevcSets(
        val vps: ByteArray?,
        val sps: ByteArray?,
        val pps: ByteArray?,
        val csd0: ByteArray?,
    ) {
        override fun equals(other: Any?): Boolean {
            if (this === other) return true
            if (other !is HevcSets) return false
            return vps.contentEquals(other.vps) &&
                sps.contentEquals(other.sps) &&
                pps.contentEquals(other.pps) &&
                csd0.contentEquals(other.csd0)
        }

        override fun hashCode(): Int {
            var result = vps?.contentHashCode() ?: 0
            result = 31 * result + (sps?.contentHashCode() ?: 0)
            result = 31 * result + (pps?.contentHashCode() ?: 0)
            result = 31 * result + (csd0?.contentHashCode() ?: 0)
            return result
        }
    }

    /**
     * Walks Annex-B start codes in [annexB] without allocating slice copies, passing each NAL
     * unit's first body byte offset and exclusive end offset to [visitor]. Returning `false` stops
     * the scan immediately.
     */
    private inline fun forEachNalRange(
        annexB: ByteArray,
        visitor: (bodyStart: Int, bodyEnd: Int) -> Boolean,
    ) {
        val len = annexB.size
        if (len == 0) return
        var i = 0
        var currentBodyStart = -1
        while (i <= len - 3) {
            if (annexB[i] == 0.toByte() && annexB[i + 1] == 0.toByte()) {
                val scLen = if (i <= len - 4 && annexB[i + 2] == 0.toByte() && annexB[i + 3] == 1.toByte()) {
                    4
                } else if (annexB[i + 2] == 1.toByte()) {
                    3
                } else {
                    0
                }
                if (scLen > 0) {
                    if (currentBodyStart in 0 until i) {
                        if (!visitor(currentBodyStart, i)) return
                    }
                    currentBodyStart = i + scLen
                    i += scLen
                    continue
                }
            }
            i++
        }
        if (currentBodyStart in 0 until len) {
            visitor(currentBodyStart, len)
        } else if (currentBodyStart < 0) {
            visitor(0, len)
        }
    }

    private fun trimTrailingZeros(data: ByteArray, start: Int, end: Int): Int {
        var e = end
        while (e > start && data[e - 1] == 0.toByte()) {
            e--
        }
        return e
    }

    private fun isVclNal(codec: FfiVideoCodec, firstByte: Byte): Boolean = when (codec) {
        FfiVideoCodec.H264 -> (firstByte.toInt() and 0x1F) in 1..5
        FfiVideoCodec.HEVC -> ((firstByte.toInt() ushr 1) and 0x3F) in 0..31
        FfiVideoCodec.AV1 -> false
    }

    private fun isAudNal(codec: FfiVideoCodec, firstByte: Byte): Boolean = when (codec) {
        FfiVideoCodec.H264 -> (firstByte.toInt() and 0x1F) == 9
        FfiVideoCodec.HEVC -> ((firstByte.toInt() ushr 1) and 0x3F) == 35
        FfiVideoCodec.AV1 -> false
    }

    /**
     * Returns the byte offset immediately after a leading AUD NAL unit (H.264 type 9 / HEVC type 35)
     * so missing parameter sets are inserted *after* the AUD per H.264 §7.4.1.2.3 / H.265 §7.4.2.4.4.
     * Returns `0` when the frame does not start with an AUD.
     */
    private fun findAudInsertionOffset(data: ByteArray, codec: FfiVideoCodec): Int {
        if (codec == FfiVideoCodec.AV1) return 0
        var offset = 0
        forEachNalRange(data) { bodyStart, bodyEnd ->
            if (bodyEnd > bodyStart && isAudNal(codec, data[bodyStart])) {
                offset = bodyEnd
            }
            false
        }
        return offset
    }

    private fun findAudInsertionOffset(buf: ByteBuffer, len: Int, codec: FfiVideoCodec): Int {
        if (codec == FfiVideoCodec.AV1) return 0
        var offset = 0
        forEachNalRange(buf, len) { bodyStart, bodyEnd ->
            if (bodyEnd > bodyStart && isAudNal(codec, buf.get(bodyStart))) {
                offset = bodyEnd
            }
            false
        }
        return offset
    }

    /**
     * Extracts all H.264 SPS (NAL type 7) and PPS (NAL type 8) parameter sets from [annexB],
     * preserving multiple SPS/PPS units in order with normalized 4-byte Annex-B start codes.
     */
    fun extractSpsPps(annexB: ByteArray): SpsPps {
        var spsOut: ByteArrayOutputStream? = null
        var ppsOut: ByteArrayOutputStream? = null
        forEachNalRange(annexB) { bodyStart, bodyEnd ->
            val trimmedEnd = trimTrailingZeros(annexB, bodyStart, bodyEnd)
            val bodyLen = trimmedEnd - bodyStart
            if (bodyLen > 0) {
                val nalType = annexB[bodyStart].toInt() and 0x1F
                val target = when (nalType) {
                    7 -> spsOut ?: ByteArrayOutputStream().also { spsOut = it }
                    8 -> ppsOut ?: ByteArrayOutputStream().also { ppsOut = it }
                    else -> null
                }
                if (target != null) {
                    target.write(0)
                    target.write(0)
                    target.write(0)
                    target.write(1)
                    target.write(annexB, bodyStart, bodyLen)
                }
            }
            true
        }
        return SpsPps(
            sps = spsOut?.toByteArray(),
            pps = ppsOut?.toByteArray(),
        )
    }

    /**
     * Prepends missing Annex-B SPS/PPS parameter sets from [extradata] directly ahead of an H.264
     * IDR frame payload (after any leading AUD) using a zero-allocation NAL header scan.
     */
    fun prependSpsPpsIfMissing(frameData: ByteArray, extradata: ByteArray): ByteArray {
        val configSets = if (extradata.isEmpty()) SpsPps(null, null) else extractSpsPps(extradata)
        return prependSpsPpsIfMissing(frameData, configSets)
    }

    /** Overload reusing pre-extracted [configSets] cached once per `VideoConfig`. */
    fun prependSpsPpsIfMissing(frameData: ByteArray, configSets: SpsPps): ByteArray {
        val hasSc = hasStartCode(frameData)
        if (configSets.sps == null && configSets.pps == null) {
            return if (hasSc) frameData else prependStartCode(frameData)
        }

        var hasSps = false
        var hasPps = false
        var audInsertOffset = 0
        var firstNal = true
        forEachNalRange(frameData) { bodyStart, bodyEnd ->
            if (bodyEnd > bodyStart) {
                val nalByte = frameData[bodyStart]
                val nalType = nalByte.toInt() and 0x1F
                if (firstNal && nalType == 9) {
                    audInsertOffset = bodyEnd
                }
                firstNal = false
                if (isVclNal(FfiVideoCodec.H264, nalByte)) {
                    return@forEachNalRange false
                }
                when (nalType) {
                    7 -> hasSps = true
                    8 -> hasPps = true
                }
            }
            !(hasSps && hasPps)
        }
        val spsBytes = if (!hasSps) configSets.sps else null
        val ppsBytes = if (!hasPps) configSets.pps else null
        if (spsBytes == null && ppsBytes == null) {
            return if (hasSc) frameData else prependStartCode(frameData)
        }

        val scExtra = if (hasSc) 0 else 4
        val totalSize = (spsBytes?.size ?: 0) + (ppsBytes?.size ?: 0) + scExtra + frameData.size
        val combined = ByteArray(totalSize)
        var offset = 0
        if (hasSc && audInsertOffset > 0) {
            System.arraycopy(frameData, 0, combined, 0, audInsertOffset)
            offset = audInsertOffset
        }
        if (spsBytes != null) {
            System.arraycopy(spsBytes, 0, combined, offset, spsBytes.size)
            offset += spsBytes.size
        }
        if (ppsBytes != null) {
            System.arraycopy(ppsBytes, 0, combined, offset, ppsBytes.size)
            offset += ppsBytes.size
        }
        if (!hasSc) {
            combined[offset + 3] = 1
            offset += 4
            System.arraycopy(frameData, 0, combined, offset, frameData.size)
        } else {
            System.arraycopy(frameData, audInsertOffset, combined, offset, frameData.size - audInsertOffset)
        }
        return combined
    }

    /**
     * Extracts HEVC VPS (32), SPS (33), and PPS (34) individually as well as combined `VPS+SPS+PPS`
     * bytes with 4-byte Annex-B start codes so both `csd-0` and zero-copy [writeNormalizedFrame]
     * reuse cached slices without intermediate allocation.
     */
    fun extractHevcSets(annexB: ByteArray): HevcSets {
        if (annexB.isEmpty()) return HevcSets(null, null, null, null)
        var vpsOut: ByteArrayOutputStream? = null
        var spsOut: ByteArrayOutputStream? = null
        var ppsOut: ByteArrayOutputStream? = null
        forEachNalRange(annexB) { bodyStart, bodyEnd ->
            val trimmedEnd = trimTrailingZeros(annexB, bodyStart, bodyEnd)
            val bodyLen = trimmedEnd - bodyStart
            if (bodyLen > 1) {
                val nalType = (annexB[bodyStart].toInt() ushr 1) and 0x3F
                val target = when (nalType) {
                    32 -> vpsOut ?: ByteArrayOutputStream().also { vpsOut = it }
                    33 -> spsOut ?: ByteArrayOutputStream().also { spsOut = it }
                    34 -> ppsOut ?: ByteArrayOutputStream().also { ppsOut = it }
                    else -> null
                }
                if (target != null) {
                    target.write(0)
                    target.write(0)
                    target.write(0)
                    target.write(1)
                    target.write(annexB, bodyStart, bodyLen)
                }
            }
            true
        }
        val vps = vpsOut?.toByteArray()
        val sps = spsOut?.toByteArray()
        val pps = ppsOut?.toByteArray()
        val combinedSize = (vps?.size ?: 0) + (sps?.size ?: 0) + (pps?.size ?: 0)
        val csd0 = if (combinedSize > 0) {
            ByteArray(combinedSize).also { out ->
                var pos = 0
                if (vps != null) {
                    System.arraycopy(vps, 0, out, pos, vps.size)
                    pos += vps.size
                }
                if (sps != null) {
                    System.arraycopy(sps, 0, out, pos, sps.size)
                    pos += sps.size
                }
                if (pps != null) {
                    System.arraycopy(pps, 0, out, pos, pps.size)
                }
            }
        } else {
            null
        }
        return HevcSets(vps = vps, sps = sps, pps = pps, csd0 = csd0)
    }

    /**
     * Extracts HEVC VPS (NAL type 32), SPS (33), and PPS (34) units from [annexB] in canonical
     * `VPS + SPS + PPS` order with 4-byte Annex-B start codes for `MediaCodec` `csd-0`.
     */
    fun extractHevcParameterSets(annexB: ByteArray): ByteArray? = extractHevcSets(annexB).csd0

    /**
     * Prepends missing Annex-B HEVC VPS (32) / SPS (33) / PPS (34) parameter sets from [extradata]
     * using a zero-allocation NAL header scan.
     */
    fun prependHevcParamsIfMissing(frameData: ByteArray, extradata: ByteArray): ByteArray {
        val configBytes = if (extradata.isEmpty()) null else extractHevcParameterSets(extradata)
        return prependHevcParamsIfMissingCached(frameData, configBytes)
    }

    /** Overload reusing pre-extracted normalized HEVC `VPS+SPS+PPS` bytes cached per `VideoConfig`. */
    fun prependHevcParamsIfMissingCached(frameData: ByteArray, configBytes: ByteArray?): ByteArray {
        val hasSc = hasStartCode(frameData)
        if (configBytes == null || configBytes.isEmpty()) {
            return if (hasSc) frameData else prependStartCode(frameData)
        }

        var hasVps = false
        var hasSps = false
        var hasPps = false
        var audInsertOffset = 0
        var firstNal = true
        forEachNalRange(frameData) { bodyStart, bodyEnd ->
            if (bodyEnd - bodyStart > 1) {
                val nalByte = frameData[bodyStart]
                val nalType = (nalByte.toInt() ushr 1) and 0x3F
                if (firstNal && nalType == 35) {
                    audInsertOffset = bodyEnd
                }
                firstNal = false
                if (isVclNal(FfiVideoCodec.HEVC, nalByte)) {
                    return@forEachNalRange false
                }
                when (nalType) {
                    32 -> hasVps = true
                    33 -> hasSps = true
                    34 -> hasPps = true
                }
            }
            !(hasVps && hasSps && hasPps)
        }
        if (hasVps && hasSps && hasPps) {
            return if (hasSc) frameData else prependStartCode(frameData)
        }

        val prefix = ByteArrayOutputStream()
        forEachNalRange(configBytes) { bodyStart, bodyEnd ->
            val bodyLen = bodyEnd - bodyStart
            if (bodyLen > 1) {
                val nalType = (configBytes[bodyStart].toInt() ushr 1) and 0x3F
                if ((nalType == 32 && !hasVps) || (nalType == 33 && !hasSps) || (nalType == 34 && !hasPps)) {
                    prefix.write(0)
                    prefix.write(0)
                    prefix.write(0)
                    prefix.write(1)
                    prefix.write(configBytes, bodyStart, bodyLen)
                }
            }
            true
        }
        val prefixBytes = prefix.toByteArray()
        if (prefixBytes.isEmpty()) {
            return if (hasSc) frameData else prependStartCode(frameData)
        }
        val scExtra = if (hasSc) 0 else 4
        val combined = ByteArray(prefixBytes.size + scExtra + frameData.size)
        var offset = 0
        if (hasSc && audInsertOffset > 0) {
            System.arraycopy(frameData, 0, combined, 0, audInsertOffset)
            offset = audInsertOffset
        }
        System.arraycopy(prefixBytes, 0, combined, offset, prefixBytes.size)
        offset += prefixBytes.size
        if (!hasSc) {
            combined[offset + 3] = 1
            offset += 4
            System.arraycopy(frameData, 0, combined, offset, frameData.size)
        } else {
            System.arraycopy(frameData, audInsertOffset, combined, offset, frameData.size - audInsertOffset)
        }
        return combined
    }

    /**
     * Writes [frameData] directly into [dst] with normalized Annex-B 4-byte start code and any
     * missing cached parameter sets (`VPS`/`SPS`/`PPS` for HEVC, `SPS`/`PPS` for H.264) prepended
     * ahead of IDR keyframes with ZERO intermediate `ByteArray` or `ByteArrayOutputStream` allocation.
     *
     * Returns the exact number of bytes written, `0` when [frameData] is empty, or `-1` when the
     * normalized frame exceeds [dst.remaining].
     */
    fun writeNormalizedFrame(
        frameData: ByteArray,
        codec: FfiVideoCodec,
        isIdr: Boolean,
        cachedSps: ByteArray?,
        cachedPps: ByteArray?,
        cachedVps: ByteArray?,
        dst: ByteBuffer,
    ): Int {
        if (frameData.isEmpty()) return 0
        val hasSc = hasStartCode(frameData)
        val scExtra = if (hasSc || codec == FfiVideoCodec.AV1) 0 else 4

        var vpsPrefix: ByteArray? = null
        var spsPrefix: ByteArray? = null
        var ppsPrefix: ByteArray? = null
        var audInsertOffset = 0

        if (isIdr) {
            when (codec) {
                FfiVideoCodec.H264 -> {
                    if (cachedSps != null || cachedPps != null) {
                        var hasSps = false
                        var hasPps = false
                        var firstNal = true
                        forEachNalRange(frameData) { bodyStart, bodyEnd ->
                            if (bodyEnd > bodyStart) {
                                val nalByte = frameData[bodyStart]
                                val nalType = nalByte.toInt() and 0x1F
                                if (firstNal && nalType == 9) audInsertOffset = bodyEnd
                                firstNal = false
                                if (isVclNal(FfiVideoCodec.H264, nalByte)) {
                                    return@forEachNalRange false
                                }
                                when (nalType) {
                                    7 -> hasSps = true
                                    8 -> hasPps = true
                                }
                            }
                            !(hasSps && hasPps)
                        }
                        if (!hasSps && cachedSps != null && cachedSps.isNotEmpty()) spsPrefix = cachedSps
                        if (!hasPps && cachedPps != null && cachedPps.isNotEmpty()) ppsPrefix = cachedPps
                    }
                }

                FfiVideoCodec.HEVC -> {
                    if (cachedVps != null || cachedSps != null || cachedPps != null) {
                        var hasVps = false
                        var hasSps = false
                        var hasPps = false
                        var firstNal = true
                        forEachNalRange(frameData) { bodyStart, bodyEnd ->
                            if (bodyEnd - bodyStart > 1) {
                                val nalByte = frameData[bodyStart]
                                val nalType = (nalByte.toInt() ushr 1) and 0x3F
                                if (firstNal && nalType == 35) audInsertOffset = bodyEnd
                                firstNal = false
                                if (isVclNal(FfiVideoCodec.HEVC, nalByte)) {
                                    return@forEachNalRange false
                                }
                                when (nalType) {
                                    32 -> hasVps = true
                                    33 -> hasSps = true
                                    34 -> hasPps = true
                                }
                            }
                            !(hasVps && hasSps && hasPps)
                        }
                        if (!hasVps && cachedVps != null && cachedVps.isNotEmpty()) vpsPrefix = cachedVps
                        if (!hasSps && cachedSps != null && cachedSps.isNotEmpty()) spsPrefix = cachedSps
                        if (!hasPps && cachedPps != null && cachedPps.isNotEmpty()) ppsPrefix = cachedPps
                    }
                }

                FfiVideoCodec.AV1 -> Unit
            }
        }

        val vpsLen = vpsPrefix?.let { it.size + (if (hasStartCode(it)) 0 else 4) } ?: 0
        val spsLen = spsPrefix?.let { it.size + (if (hasStartCode(it)) 0 else 4) } ?: 0
        val ppsLen = ppsPrefix?.let { it.size + (if (hasStartCode(it)) 0 else 4) } ?: 0
        val totalLen = vpsLen + spsLen + ppsLen + scExtra + frameData.size
        if (totalLen > dst.remaining()) return -1

        val hasInject = vpsPrefix != null || spsPrefix != null || ppsPrefix != null
        val splitAt = if (hasSc && hasInject && audInsertOffset > 0) audInsertOffset else 0
        if (splitAt > 0) {
            dst.put(frameData, 0, splitAt)
        }
        writePrefixedUnitIfPresent(dst, vpsPrefix)
        writePrefixedUnitIfPresent(dst, spsPrefix)
        writePrefixedUnitIfPresent(dst, ppsPrefix)
        if (!hasSc && codec != FfiVideoCodec.AV1) {
            writeStartCode4(dst)
        }
        dst.put(frameData, splitAt, frameData.size - splitAt)
        return totalLen
    }

    private fun writePrefixedUnitIfPresent(dst: ByteBuffer, unit: ByteArray?) {
        if (unit == null) return
        if (!hasStartCode(unit)) {
            writeStartCode4(dst)
        }
        dst.put(unit)
    }

    private fun writeStartCode4(dst: ByteBuffer) {
        dst.put(0)
        dst.put(0)
        dst.put(0)
        dst.put(1)
    }

    private fun prependStartCode(frameData: ByteArray): ByteArray {
        val out = ByteArray(4 + frameData.size)
        out[3] = 1
        System.arraycopy(frameData, 0, out, 4, frameData.size)
        return out
    }

    fun hasStartCode(data: ByteArray): Boolean {
        if (data.size < 3) return false
        var i = 0
        while (i < data.size && data[i] == 0.toByte()) i++
        return i >= 2 && i < data.size && data[i] == 1.toByte()
    }

    private inline fun forEachNalRange(
        buf: ByteBuffer,
        len: Int,
        visitor: (bodyStart: Int, bodyEnd: Int) -> Boolean,
    ) {
        if (len <= 0) return
        var i = 0
        var currentBodyStart = -1
        while (i <= len - 3) {
            if (buf.get(i) == 0.toByte() && buf.get(i + 1) == 0.toByte()) {
                val scLen = if (i <= len - 4 && buf.get(i + 2) == 0.toByte() && buf.get(i + 3) == 1.toByte()) {
                    4
                } else if (buf.get(i + 2) == 1.toByte()) {
                    3
                } else {
                    0
                }
                if (scLen > 0) {
                    if (currentBodyStart in 0 until i) {
                        if (!visitor(currentBodyStart, i)) return
                    }
                    currentBodyStart = i + scLen
                    i += scLen
                    continue
                }
            }
            i++
        }
        if (currentBodyStart in 0 until len) {
            visitor(currentBodyStart, len)
        } else if (currentBodyStart < 0) {
            visitor(0, len)
        }
    }

    fun hasStartCode(buf: ByteBuffer, len: Int): Boolean {
        if (len < 3) return false
        var i = 0
        while (i < len && buf.get(i) == 0.toByte()) i++
        return i >= 2 && i < len && buf.get(i) == 1.toByte()
    }

    /**
     * Zero-copy overload reading directly from a pooled `DirectByteBuffer` (`0..frameLen`) and
     * writing into MediaCodec's input `ByteBuffer` without allocating any intermediate `ByteArray`.
     */
    fun writeNormalizedFrame(
        frameBuf: ByteBuffer,
        frameLen: Int,
        codec: FfiVideoCodec,
        isIdr: Boolean,
        cachedSps: ByteArray?,
        cachedPps: ByteArray?,
        cachedVps: ByteArray?,
        dst: ByteBuffer,
    ): Int {
        if (frameLen <= 0) return 0
        val hasSc = hasStartCode(frameBuf, frameLen)
        val scExtra = if (hasSc || codec == FfiVideoCodec.AV1) 0 else 4

        var vpsPrefix: ByteArray? = null
        var spsPrefix: ByteArray? = null
        var ppsPrefix: ByteArray? = null
        var audInsertOffset = 0

        if (isIdr) {
            when (codec) {
                FfiVideoCodec.H264 -> {
                    if (cachedSps != null || cachedPps != null) {
                        var hasSps = false
                        var hasPps = false
                        var firstNal = true
                        forEachNalRange(frameBuf, frameLen) { bodyStart, bodyEnd ->
                            if (bodyEnd > bodyStart) {
                                val nalByte = frameBuf.get(bodyStart)
                                val nalType = nalByte.toInt() and 0x1F
                                if (firstNal && nalType == 9) audInsertOffset = bodyEnd
                                firstNal = false
                                if (isVclNal(FfiVideoCodec.H264, nalByte)) {
                                    return@forEachNalRange false
                                }
                                when (nalType) {
                                    7 -> hasSps = true
                                    8 -> hasPps = true
                                }
                            }
                            !(hasSps && hasPps)
                        }
                        if (!hasSps && cachedSps != null && cachedSps.isNotEmpty()) spsPrefix = cachedSps
                        if (!hasPps && cachedPps != null && cachedPps.isNotEmpty()) ppsPrefix = cachedPps
                    }
                }

                FfiVideoCodec.HEVC -> {
                    if (cachedVps != null || cachedSps != null || cachedPps != null) {
                        var hasVps = false
                        var hasSps = false
                        var hasPps = false
                        var firstNal = true
                        forEachNalRange(frameBuf, frameLen) { bodyStart, bodyEnd ->
                            if (bodyEnd - bodyStart > 1) {
                                val nalByte = frameBuf.get(bodyStart)
                                val nalType = (nalByte.toInt() ushr 1) and 0x3F
                                if (firstNal && nalType == 35) audInsertOffset = bodyEnd
                                firstNal = false
                                if (isVclNal(FfiVideoCodec.HEVC, nalByte)) {
                                    return@forEachNalRange false
                                }
                                when (nalType) {
                                    32 -> hasVps = true
                                    33 -> hasSps = true
                                    34 -> hasPps = true
                                }
                            }
                            !(hasVps && hasSps && hasPps)
                        }
                        if (!hasVps && cachedVps != null && cachedVps.isNotEmpty()) vpsPrefix = cachedVps
                        if (!hasSps && cachedSps != null && cachedSps.isNotEmpty()) spsPrefix = cachedSps
                        if (!hasPps && cachedPps != null && cachedPps.isNotEmpty()) ppsPrefix = cachedPps
                    }
                }

                FfiVideoCodec.AV1 -> Unit
            }
        }

        val vpsLen = vpsPrefix?.let { it.size + (if (hasStartCode(it)) 0 else 4) } ?: 0
        val spsLen = spsPrefix?.let { it.size + (if (hasStartCode(it)) 0 else 4) } ?: 0
        val ppsLen = ppsPrefix?.let { it.size + (if (hasStartCode(it)) 0 else 4) } ?: 0
        val totalLen = vpsLen + spsLen + ppsLen + scExtra + frameLen
        if (totalLen > dst.remaining()) return -1

        val hasInject = vpsPrefix != null || spsPrefix != null || ppsPrefix != null
        val splitAt = if (hasSc && hasInject && audInsertOffset > 0) audInsertOffset else 0

        val prevPos = frameBuf.position()
        val prevLimit = frameBuf.limit()
        try {
            if (splitAt > 0) {
                frameBuf.position(0)
                frameBuf.limit(splitAt)
                dst.put(frameBuf)
            }
            writePrefixedUnitIfPresent(dst, vpsPrefix)
            writePrefixedUnitIfPresent(dst, spsPrefix)
            writePrefixedUnitIfPresent(dst, ppsPrefix)
            if (!hasSc && codec != FfiVideoCodec.AV1) {
                writeStartCode4(dst)
            }
            frameBuf.position(splitAt)
            frameBuf.limit(frameLen)
            dst.put(frameBuf)
        } finally {
            frameBuf.limit(prevLimit)
            frameBuf.position(prevPos)
        }
        return totalLen
    }
}
