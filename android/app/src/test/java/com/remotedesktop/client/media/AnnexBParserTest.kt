package com.remotedesktop.client.media

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.core_client_ffi.FfiVideoCodec
import java.nio.ByteBuffer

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

    @Test
    fun `inserts missing parameter sets after leading AUD for H264 and HEVC`() {
        val h264Sps = byteArrayOf(0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E)
        val h264Pps = byteArrayOf(0, 0, 0, 1, 0x68, 0xCE.toByte(), 0x3C)
        val h264Aud = byteArrayOf(0, 0, 0, 1, 0x09, 0xF0.toByte())
        val h264Idr = byteArrayOf(0, 0, 0, 1, 0x65, 0x88.toByte(), 0x01)
        val h264Res = AnnexBParser.prependSpsPpsIfMissing(h264Aud + h264Idr, h264Sps + h264Pps)
        assertArrayEquals(h264Aud + h264Sps + h264Pps + h264Idr, h264Res)

        val dstH264 = ByteBuffer.allocate(64)
        val writtenH264 = AnnexBParser.writeNormalizedFrame(
            frameData = h264Aud + h264Idr,
            codec = FfiVideoCodec.H264,
            isIdr = true,
            cachedSps = h264Sps,
            cachedPps = h264Pps,
            cachedVps = null,
            dst = dstH264,
        )
        assertEquals((h264Aud + h264Sps + h264Pps + h264Idr).size, writtenH264)
        val outH264 = ByteArray(writtenH264)
        dstH264.flip()
        dstH264.get(outH264)
        assertArrayEquals(h264Aud + h264Sps + h264Pps + h264Idr, outH264)

        val hevcVps = byteArrayOf(0, 0, 0, 1, 0x40, 0x01, 0xAA.toByte())
        val hevcSps = byteArrayOf(0, 0, 0, 1, 0x42, 0x01, 0xBB.toByte())
        val hevcPps = byteArrayOf(0, 0, 0, 1, 0x44, 0x01, 0xCC.toByte())
        val hevcAud = byteArrayOf(0, 0, 0, 1, 0x46, 0x01, 0x50)
        val hevcIdr = byteArrayOf(0, 0, 0, 1, 0x26, 0x01, 0x99.toByte())
        val srcBuf = ByteBuffer.allocateDirect(64)
        srcBuf.put(hevcAud + hevcIdr)
        val dstHevc = ByteBuffer.allocate(64)
        val writtenHevc = AnnexBParser.writeNormalizedFrame(
            frameBuf = srcBuf,
            frameLen = hevcAud.size + hevcIdr.size,
            codec = FfiVideoCodec.HEVC,
            isIdr = true,
            cachedSps = hevcSps,
            cachedPps = hevcPps,
            cachedVps = hevcVps,
            dst = dstHevc,
        )
        val outHevc = ByteArray(writtenHevc)
        dstHevc.flip()
        dstHevc.get(outHevc)
        assertArrayEquals(hevcAud + hevcVps + hevcSps + hevcPps + hevcIdr, outHevc)
    }

    @Test
    fun `accepts leading zero byte padding and trims trailing zeros from extracted CSD`() {
        val padded = byteArrayOf(0, 0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E, 0, 0, 0, 0, 1, 0x68, 0xCE.toByte(), 0x3C, 0, 0)
        assertTrue(AnnexBParser.hasStartCode(padded))
        val sets = AnnexBParser.extractSpsPps(padded)
        assertArrayEquals(byteArrayOf(0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E), sets.sps)
        assertArrayEquals(byteArrayOf(0, 0, 0, 1, 0x68, 0xCE.toByte(), 0x3C), sets.pps)
        assertFalse(AnnexBParser.hasStartCode(byteArrayOf(0, 0, 0, 2, 0x67)))
    }

    @Test
    fun `stops IDR parameter set scan at first VCL NAL`() {
        val sps = byteArrayOf(0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E)
        val pps = byteArrayOf(0, 0, 0, 1, 0x68, 0xCE.toByte(), 0x3C)
        // SPS/PPS bytes appearing *after* the IDR slice must NOT prevent prepending ahead of the IDR
        val idrSlice = byteArrayOf(0, 0, 0, 1, 0x65, 0x88.toByte(), 0x01)
        val trailingFake = sps + pps
        val res = AnnexBParser.prependSpsPpsIfMissing(idrSlice + trailingFake, sps + pps)
        assertArrayEquals(sps + pps + idrSlice + trailingFake, res)
    }
}
