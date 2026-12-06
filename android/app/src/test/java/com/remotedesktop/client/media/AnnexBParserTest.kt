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
}
