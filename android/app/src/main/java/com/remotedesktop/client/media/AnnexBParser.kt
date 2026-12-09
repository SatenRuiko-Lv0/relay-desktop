package com.remotedesktop.client.media

import java.io.ByteArrayOutputStream

/**
 * Pure Kotlin Annex-B H.264/HEVC NAL scanner for extracting parameter sets into `csd-0` / `csd-1`
 * and prepending inline parameter sets before IDR keyframes with zero payload-copy inspection.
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

    fun splitNalUnits(annexB: ByteArray): List<ByteArray> {
        if (annexB.isEmpty()) return emptyList()
        val result = ArrayList<ByteArray>(4)
        forEachNalRange(annexB) { bodyStart, bodyEnd ->
            val bodyLen = bodyEnd - bodyStart
            if (bodyLen > 0) {
                val withStartCode = ByteArray(4 + bodyLen)
                withStartCode[0] = 0
                withStartCode[1] = 0
                withStartCode[2] = 0
                withStartCode[3] = 1
                System.arraycopy(annexB, bodyStart, withStartCode, 4, bodyLen)
                result.add(withStartCode)
            }
            true
        }
        return result
    }

    /**
     * Extracts all H.264 SPS (NAL type 7) and PPS (NAL type 8) parameter sets from [annexB],
     * preserving multiple SPS/PPS units in order with normalized 4-byte Annex-B start codes.
     */
    fun extractSpsPps(annexB: ByteArray): SpsPps {
        var spsOut: ByteArrayOutputStream? = null
        var ppsOut: ByteArrayOutputStream? = null
        forEachNalRange(annexB) { bodyStart, bodyEnd ->
            val bodyLen = bodyEnd - bodyStart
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
     * IDR frame payload using a zero-allocation NAL header scan.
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
        forEachNalRange(frameData) { bodyStart, bodyEnd ->
            if (bodyEnd > bodyStart) {
                when (frameData[bodyStart].toInt() and 0x1F) {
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
        }
        System.arraycopy(frameData, 0, combined, offset, frameData.size)
        return combined
    }

    /**
     * Extracts HEVC VPS (NAL type 32), SPS (33), and PPS (34) units from [annexB] in canonical
     * `VPS + SPS + PPS` order with 4-byte Annex-B start codes for `MediaCodec` `csd-0`.
     */
    fun extractHevcParameterSets(annexB: ByteArray): ByteArray? {
        var vpsOut: ByteArrayOutputStream? = null
        var spsOut: ByteArrayOutputStream? = null
        var ppsOut: ByteArrayOutputStream? = null
        forEachNalRange(annexB) { bodyStart, bodyEnd ->
            val bodyLen = bodyEnd - bodyStart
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
        val combined = ByteArrayOutputStream()
        vpsOut?.toByteArray()?.let { combined.write(it) }
        spsOut?.toByteArray()?.let { combined.write(it) }
        ppsOut?.toByteArray()?.let { combined.write(it) }
        val bytes = combined.toByteArray()
        return if (bytes.isEmpty()) null else bytes
    }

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
        forEachNalRange(frameData) { bodyStart, bodyEnd ->
            if (bodyEnd - bodyStart > 1) {
                when ((frameData[bodyStart].toInt() ushr 1) and 0x3F) {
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
        System.arraycopy(prefixBytes, 0, combined, 0, prefixBytes.size)
        var offset = prefixBytes.size
        if (!hasSc) {
            combined[offset + 3] = 1
            offset += 4
        }
        System.arraycopy(frameData, 0, combined, offset, frameData.size)
        return combined
    }

    private fun prependStartCode(frameData: ByteArray): ByteArray {
        val out = ByteArray(4 + frameData.size)
        out[3] = 1
        System.arraycopy(frameData, 0, out, 4, frameData.size)
        return out
    }

    fun hasStartCode(data: ByteArray): Boolean {
        if (data.size < 4) return false
        return (data[0] == 0.toByte() && data[1] == 0.toByte() && data[2] == 1.toByte()) ||
            (data[0] == 0.toByte() && data[1] == 0.toByte() && data[2] == 0.toByte() && data[3] == 1.toByte())
    }
}
