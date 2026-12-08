package com.remotedesktop.client.media

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Test

class AnnexBParserTest {

    @Test
    fun `extracts SPS and PPS from 4-byte and 3-byte Annex-B streams`() {
        val extradata4 = byteArrayOf(
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E,
            0, 0, 0, 1, 0x68, 0xCE.toByte(), 0x3C, 0x80.toByte(),
        )
        val res4 = AnnexBParser.extractSpsPps(extradata4)
        assertNotNull(res4.sps)
        assertNotNull(res4.pps)
        assertArrayEquals(byteArrayOf(0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E), res4.sps)
        assertArrayEquals(byteArrayOf(0, 0, 0, 1, 0x68, 0xCE.toByte(), 0x3C, 0x80.toByte()), res4.pps)

        val extradata3 = byteArrayOf(
            0, 0, 1, 0x67, 0x4D, 0x40,
            0, 0, 1, 0x68, 0xEE.toByte(), 0x3C,
        )
        val res3 = AnnexBParser.extractSpsPps(extradata3)
        assertArrayEquals(byteArrayOf(0, 0, 0, 1, 0x67, 0x4D, 0x40), res3.sps)
        assertArrayEquals(byteArrayOf(0, 0, 0, 1, 0x68, 0xEE.toByte(), 0x3C), res3.pps)
    }

    @Test
    fun `returns nulls for empty extradata`() {
        val empty = AnnexBParser.extractSpsPps(ByteArray(0))
        assertNull(empty.sps)
        assertNull(empty.pps)
    }

    @Test
    fun `preserves multiple SPS and PPS parameter sets in order`() {
        val multi = byteArrayOf(
            0, 0, 1, 0x67, 0x42, 0x01,
            0, 0, 0, 1, 0x67, 0x4D, 0x02,
            0, 0, 1, 0x68, 0xCE.toByte(), 0x01,
            0, 0, 0, 1, 0x68, 0xEE.toByte(), 0x02,
        )
        val res = AnnexBParser.extractSpsPps(multi)
        assertArrayEquals(
            byteArrayOf(
                0, 0, 0, 1, 0x67, 0x42, 0x01,
                0, 0, 0, 1, 0x67, 0x4D, 0x02,
            ),
            res.sps,
        )
        assertArrayEquals(
            byteArrayOf(
                0, 0, 0, 1, 0x68, 0xCE.toByte(), 0x01,
                0, 0, 0, 1, 0x68, 0xEE.toByte(), 0x02,
            ),
            res.pps,
        )
    }

    @Test
    fun `prependSpsPpsIfMissing injects missing parameter sets without duplicating inline ones`() {
        val extradata = byteArrayOf(
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E,
            0, 0, 0, 1, 0x68, 0xCE.toByte(), 0x3C,
        )
        val strippedIdr = byteArrayOf(0, 0, 0, 1, 0x65, 0x88.toByte(), 0x01)
        val prepended = AnnexBParser.prependSpsPpsIfMissing(strippedIdr, extradata)
        assertArrayEquals(extradata + strippedIdr, prepended)

        // Calling again on an IDR that already contains inline SPS+PPS must be a no-op
        val idempotent = AnnexBParser.prependSpsPpsIfMissing(prepended, extradata)
        assertArrayEquals(prepended, idempotent)

        // Raw IDR without Annex-B start code gets normalized before prepending
        val rawIdr = byteArrayOf(0x65, 0x88.toByte(), 0x01)
        assertArrayEquals(extradata + strippedIdr, AnnexBParser.prependSpsPpsIfMissing(rawIdr, extradata))

        // Only missing PPS is injected when SPS is already inline
        val spsOnlyIdr = byteArrayOf(0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E, 0, 0, 0, 1, 0x65, 0x01)
        val withMissingPps = AnnexBParser.prependSpsPpsIfMissing(spsOnlyIdr, extradata)
        assertArrayEquals(
            byteArrayOf(0, 0, 0, 1, 0x68, 0xCE.toByte(), 0x3C) + spsOnlyIdr,
            withMissingPps,
        )
    }

    @Test
    fun `extractHevcParameterSets orders VPS SPS PPS for MediaCodec csd-0 and prepends missing`() {
        val vps = byteArrayOf(0, 0, 0, 1, 0x40, 0x01, 0xAA.toByte(), 0xBB.toByte())
        val sps = byteArrayOf(0, 0, 0, 1, 0x42, 0x01, 0xCC.toByte(), 0xDD.toByte())
        val pps = byteArrayOf(0, 0, 0, 1, 0x44, 0x01, 0xEE.toByte())
        // Deliberately scrambled + 3-byte start codes + AUD (type 35 = 0x46 0x01)
        val scrambled = byteArrayOf(
            0, 0, 0, 1, 0x46, 0x01, 0x50,
            0, 0, 1, 0x44, 0x01, 0xEE.toByte(),
            0, 0, 1, 0x40, 0x01, 0xAA.toByte(), 0xBB.toByte(),
            0, 0, 1, 0x42, 0x01, 0xCC.toByte(), 0xDD.toByte(),
        )
        val csd0 = AnnexBParser.extractHevcParameterSets(scrambled)
        assertNotNull(csd0)
        assertArrayEquals(vps + sps + pps, csd0)

        val strippedIdr = byteArrayOf(0, 0, 0, 1, 0x26, 0x01, 0x99.toByte(), 0x88.toByte())
        val prepended = AnnexBParser.prependHevcParamsIfMissing(strippedIdr, csd0!!)
        assertArrayEquals(vps + sps + pps + strippedIdr, prepended)

        // Idempotent when already inline
        assertArrayEquals(prepended, AnnexBParser.prependHevcParamsIfMissing(prepended, csd0))
    }
}
