package com.remotedesktop.client.media

import java.io.ByteArrayOutputStream

/**
 * Pure Kotlin Annex-B H.264 NAL parser for extracting SPS (NAL type 7) and PPS (NAL type 8)
 * parameter sets into `csd-0` and `csd-1` ByteArrays and ensuring inline parameter sets before
 * IDR slices for Android [android.media.MediaCodec].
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

    fun splitNalUnits(annexB: ByteArray): List<ByteArray> {
        if (annexB.isEmpty()) return emptyList()
        val starts = ArrayList<Pair<Int, Int>>() // (startCodeIndex, nalBodyIndex)
        var i = 0
        while (i <= annexB.size - 3) {
            if (annexB[i] == 0.toByte() && annexB[i + 1] == 0.toByte()) {
                if (i <= annexB.size - 4 && annexB[i + 2] == 0.toByte() && annexB[i + 3] == 1.toByte()) {
                    starts.add(i to (i + 4))
                    i += 4
                    continue
                } else if (annexB[i + 2] == 1.toByte()) {
                    starts.add(i to (i + 3))
                    i += 3
                    continue
                }
            }
            i++
        }

        if (starts.isEmpty()) {
            // Raw single NAL without start code
            return listOf(byteArrayOf(0, 0, 0, 1) + annexB)
        }

        val result = ArrayList<ByteArray>(starts.size)
        for (idx in starts.indices) {
            val bodyStart = starts[idx].second
            val nextStart = if (idx + 1 < starts.size) starts[idx + 1].first else annexB.size
            if (bodyStart < nextStart) {
                val nalBody = annexB.copyOfRange(bodyStart, nextStart)
                // Always normalize to 4-byte Annex-B start code for MediaCodec CSD compatibility
                val withStartCode = ByteArray(4 + nalBody.size)
                withStartCode[0] = 0
                withStartCode[1] = 0
                withStartCode[2] = 0
                withStartCode[3] = 1
                System.arraycopy(nalBody, 0, withStartCode, 4, nalBody.size)
                result.add(withStartCode)
            }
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
        for (nal in splitNalUnits(annexB)) {
            if (nal.size <= 4) continue
            val nalType = nal[4].toInt() and 0x1F
            when (nalType) {
                7 -> {
                    val out = spsOut ?: ByteArrayOutputStream().also { spsOut = it }
                    out.write(nal)
                }

                8 -> {
                    val out = ppsOut ?: ByteArrayOutputStream().also { ppsOut = it }
                    out.write(nal)
                }
            }
        }
        return SpsPps(
            sps = spsOut?.toByteArray(),
            pps = ppsOut?.toByteArray(),
        )
    }

    /**
     * Prepends missing Annex-B SPS/PPS parameter sets from [extradata] directly ahead of an H.264
     * IDR frame payload so strict OEM hardware decoders never drop/black-screen stripped IDRs.
     */
    fun prependSpsPpsIfMissing(frameData: ByteArray, extradata: ByteArray): ByteArray {
        val normalizedFrame = if (hasStartCode(frameData)) {
            frameData
        } else {
            byteArrayOf(0, 0, 0, 1) + frameData
        }
        if (extradata.isEmpty()) return normalizedFrame

        val configSets = extractSpsPps(extradata)
        if (configSets.sps == null && configSets.pps == null) return normalizedFrame

        var hasSps = false
        var hasPps = false
        for (nal in splitNalUnits(normalizedFrame)) {
            if (nal.size <= 4) continue
            when (nal[4].toInt() and 0x1F) {
                7 -> hasSps = true
                8 -> hasPps = true
            }
            if (hasSps && hasPps) break
        }
        val needSps = !hasSps && configSets.sps != null
        val needPps = !hasPps && configSets.pps != null
        if (!needSps && !needPps) return normalizedFrame

        val spsBytes = if (needSps) configSets.sps else null
        val ppsBytes = if (needPps) configSets.pps else null
        val totalSize = (spsBytes?.size ?: 0) + (ppsBytes?.size ?: 0) + normalizedFrame.size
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
        System.arraycopy(normalizedFrame, 0, combined, offset, normalizedFrame.size)
        return combined
    }

    /**
     * Extracts HEVC VPS (NAL type 32), SPS (33), and PPS (34) units from [annexB] and concatenates
     * them in canonical `VPS + SPS + PPS` order with 4-byte Annex-B start codes as expected by
     * Android `MediaCodec` (`MIMETYPE_VIDEO_HEVC`) in `csd-0`.
     */
    fun extractHevcParameterSets(annexB: ByteArray): ByteArray? {
        var vpsOut: ByteArrayOutputStream? = null
        var spsOut: ByteArrayOutputStream? = null
        var ppsOut: ByteArrayOutputStream? = null
        for (nal in splitNalUnits(annexB)) {
            if (nal.size <= 5) continue
            val nalType = (nal[4].toInt() ushr 1) and 0x3F
            when (nalType) {
                32 -> (vpsOut ?: ByteArrayOutputStream().also { vpsOut = it }).write(nal)
                33 -> (spsOut ?: ByteArrayOutputStream().also { spsOut = it }).write(nal)
                34 -> (ppsOut ?: ByteArrayOutputStream().also { ppsOut = it }).write(nal)
            }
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
     * ahead of an HEVC IRAP (IDR/CRA) frame payload for strict OEM hardware decoders.
     */
    fun prependHevcParamsIfMissing(frameData: ByteArray, extradata: ByteArray): ByteArray {
        val normalizedFrame = if (hasStartCode(frameData)) {
            frameData
        } else {
            byteArrayOf(0, 0, 0, 1) + frameData
        }
        if (extradata.isEmpty()) return normalizedFrame

        val configBytes = extractHevcParameterSets(extradata) ?: return normalizedFrame

        var hasVps = false
        var hasSps = false
        var hasPps = false
        for (nal in splitNalUnits(normalizedFrame)) {
            if (nal.size <= 5) continue
            when ((nal[4].toInt() ushr 1) and 0x3F) {
                32 -> hasVps = true
                33 -> hasSps = true
                34 -> hasPps = true
            }
            if (hasVps && hasSps && hasPps) return normalizedFrame
        }

        val prefix = ByteArrayOutputStream()
        for (nal in splitNalUnits(configBytes)) {
            if (nal.size <= 5) continue
            val nalType = (nal[4].toInt() ushr 1) and 0x3F
            if ((nalType == 32 && !hasVps) || (nalType == 33 && !hasSps) || (nalType == 34 && !hasPps)) {
                prefix.write(nal)
            }
        }
        val prefixBytes = prefix.toByteArray()
        if (prefixBytes.isEmpty()) return normalizedFrame
        val combined = ByteArray(prefixBytes.size + normalizedFrame.size)
        System.arraycopy(prefixBytes, 0, combined, 0, prefixBytes.size)
        System.arraycopy(normalizedFrame, 0, combined, prefixBytes.size, normalizedFrame.size)
        return combined
    }

    fun hasStartCode(data: ByteArray): Boolean {
        if (data.size < 4) return false
        return (data[0] == 0.toByte() && data[1] == 0.toByte() && data[2] == 1.toByte()) ||
            (data[0] == 0.toByte() && data[1] == 0.toByte() && data[2] == 0.toByte() && data[3] == 1.toByte())
    }
}
