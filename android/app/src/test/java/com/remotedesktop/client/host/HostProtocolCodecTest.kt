package com.remotedesktop.client.host

import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class HostProtocolCodecTest {

    @Test
    fun `frame write and read roundtrips cleanly and EOF returns null`() {
        val baos = ByteArrayOutputStream()
        val payload = HostProtocolCodec.encodeVideoConfig(
            HostProtocolCodec.VideoConfigData(
                codec = HostProtocolCodec.CODEC_HEVC,
                width = 1080,
                height = 2400,
                fps = 60,
                extradata = byteArrayOf(0, 0, 0, 1, 0x40, 0x01),
            ),
        )
        HostProtocolCodec.writeFrame(baos, HostProtocolCodec.MSG_VIDEO_CONFIG, payload)

        val bais = ByteArrayInputStream(baos.toByteArray())
        val frame = HostProtocolCodec.readFrame(bais)
        assertNotNull(frame)
        assertEquals(HostProtocolCodec.MSG_VIDEO_CONFIG, frame!!.type)
        val decoded = HostProtocolCodec.decodeVideoConfig(frame.payload)
        assertEquals(HostProtocolCodec.CODEC_HEVC, decoded.codec)
        assertEquals(1080, decoded.width)
        assertEquals(2400, decoded.height)
        assertEquals(60, decoded.fps)
        assertArrayEquals(byteArrayOf(0, 0, 0, 1, 0x40, 0x01), decoded.extradata)

        assertNull(HostProtocolCodec.readFrame(bais))
    }

    @Test
    fun `video frame preview status and control codecs roundtrip`() {
        val vf = HostProtocolCodec.decodeVideoFrame(
            HostProtocolCodec.encodeVideoFrame(
                HostProtocolCodec.VideoFrameData(123456L, true, byteArrayOf(1, 2, 3, 4)),
            ),
        )
        assertEquals(123456L, vf.timestampUs)
        assertTrue(vf.isIdr)
        assertArrayEquals(byteArrayOf(1, 2, 3, 4), vf.data)

        val pv = HostProtocolCodec.decodePreviewJpeg(
            HostProtocolCodec.encodePreviewJpeg(
                HostProtocolCodec.PreviewJpegData(480, 960, true, HostProtocolCodec.SCREEN_LOCKED, byteArrayOf(0xFF.toByte(), 0xD8.toByte())),
            ),
        )
        assertEquals(480, pv.width)
        assertEquals(960, pv.height)
        assertTrue(pv.locked)
        assertEquals(HostProtocolCodec.SCREEN_LOCKED, pv.screenState)
        assertEquals(2, pv.jpeg.size)

        val st = HostProtocolCodec.decodeHostStatus(
            HostProtocolCodec.encodeHostStatus(
                HostProtocolCodec.HostStatusData(720, 1600, 30, false, HostProtocolCodec.SCREEN_ACTIVE),
            ),
        )
        assertEquals(720, st.width)
        assertEquals(1600, st.height)
        assertEquals(30, st.fps)

        val (act, cred) = HostProtocolCodec.decodeSystemAction(
            HostProtocolCodec.encodeSystemAction(HostProtocolCodec.ACTION_UNLOCK, "1234"),
        )
        assertEquals(HostProtocolCodec.ACTION_UNLOCK, act)
        assertEquals("1234", cred)
    }

    @Test
    fun `vk to android key mapper handles nav volume power and letters`() {
        val m = HostProtocolCodec.VkToAndroidKeyMapper
        assertEquals(m.KEYCODE_BACK, m.mapVkToAndroidKeyCode(0xA6))
        assertEquals(m.KEYCODE_HOME, m.mapVkToAndroidKeyCode(0xAC))
        assertEquals(m.KEYCODE_APP_SWITCH, m.mapVkToAndroidKeyCode(0x7C))
        assertEquals(m.KEYCODE_VOLUME_DOWN, m.mapVkToAndroidKeyCode(0xAE))
        assertEquals(m.KEYCODE_VOLUME_UP, m.mapVkToAndroidKeyCode(0xAF))
        assertEquals(m.KEYCODE_SLEEP, m.mapVkToAndroidKeyCode(0x5F))
        assertEquals(m.KEYCODE_A, m.mapVkToAndroidKeyCode(0x41))
        assertEquals(m.KEYCODE_0, m.mapVkToAndroidKeyCode(0x30))
        assertEquals(m.KEYCODE_ENTER, m.mapVkToAndroidKeyCode(0x0D))
    }

    @Test
    fun `touch state tracker emits multi-touch down pointer-down move pointer-up up`() {
        val tracker = HostProtocolCodec.TouchStateTracker()
        val op1 = tracker.process(
            listOf(HostProtocolCodec.TouchPointData(1, HostProtocolCodec.TOUCH_DOWN, 0, 0)),
            1001,
            2001,
            10L,
        )
        assertEquals(1, op1.size)
        assertEquals(HostProtocolCodec.TouchStateTracker.ACTION_DOWN, op1[0].action)
        assertEquals(1, tracker.activeCount())

        val op2 = tracker.process(
            listOf(HostProtocolCodec.TouchPointData(2, HostProtocolCodec.TOUCH_DOWN, 65535, 65535)),
            1001,
            2001,
            20L,
        )
        assertEquals(1, op2.size)
        assertEquals(
            HostProtocolCodec.TouchStateTracker.ACTION_POINTER_DOWN or (1 shl 8),
            op2[0].action,
        )
        assertEquals(2, tracker.activeCount())

        val opMove = tracker.process(
            listOf(HostProtocolCodec.TouchPointData(1, HostProtocolCodec.TOUCH_MOVE, 32767, 32767)),
            1001,
            2001,
            30L,
        )
        assertEquals(1, opMove.size)
        assertEquals(HostProtocolCodec.TouchStateTracker.ACTION_MOVE, opMove[0].action)

        val opUp1 = tracker.process(
            listOf(HostProtocolCodec.TouchPointData(2, HostProtocolCodec.TOUCH_UP, 65535, 65535)),
            1001,
            2001,
            40L,
        )
        assertEquals(
            HostProtocolCodec.TouchStateTracker.ACTION_POINTER_UP or (1 shl 8),
            opUp1[0].action,
        )
        assertEquals(1, tracker.activeCount())

        val opUp2 = tracker.process(
            listOf(HostProtocolCodec.TouchPointData(1, HostProtocolCodec.TOUCH_UP, 32767, 32767)),
            1001,
            2001,
            50L,
        )
        assertEquals(HostProtocolCodec.TouchStateTracker.ACTION_UP, opUp2[0].action)
        assertEquals(0, tracker.activeCount())
    }

    @Test
    fun `duplicate touch down emits move instead of invalid pointer down`() {
        val tracker = HostProtocolCodec.TouchStateTracker()
        val firstDown = tracker.process(
            listOf(HostProtocolCodec.TouchPointData(7, HostProtocolCodec.TOUCH_DOWN, 1000, 2000)),
            1080,
            2400,
            100L,
        )
        assertEquals(1, firstDown.size)
        assertEquals(HostProtocolCodec.TouchStateTracker.ACTION_DOWN, firstDown[0].action)

        // Single-pointer duplicate DOWN must become ACTION_MOVE, never ACTION_POINTER_DOWN
        val dupSingle = tracker.process(
            listOf(HostProtocolCodec.TouchPointData(7, HostProtocolCodec.TOUCH_DOWN, 5000, 6000)),
            1080,
            2400,
            110L,
        )
        assertEquals(1, dupSingle.size)
        assertEquals(HostProtocolCodec.TouchStateTracker.ACTION_MOVE, dupSingle[0].action)
        assertEquals(1, tracker.activeCount())

        // Multi-pointer duplicate DOWN must also emit ACTION_MOVE
        tracker.process(
            listOf(HostProtocolCodec.TouchPointData(9, HostProtocolCodec.TOUCH_DOWN, 20000, 30000)),
            1080,
            2400,
            120L,
        )
        val dupMulti = tracker.process(
            listOf(HostProtocolCodec.TouchPointData(9, HostProtocolCodec.TOUCH_DOWN, 25000, 35000)),
            1080,
            2400,
            130L,
        )
        assertEquals(1, dupMulti.size)
        assertEquals(HostProtocolCodec.TouchStateTracker.ACTION_MOVE, dupMulti[0].action)
        assertEquals(2, tracker.activeCount())
    }

    @Test
    fun `clipboard and auth nonce frames roundtrip cleanly`() {
        val baos = ByteArrayOutputStream()
        val nonce = ByteArray(32) { it.toByte() }
        HostProtocolCodec.writeFrame(baos, HostProtocolCodec.MSG_AUTH_NONCE, nonce)
        HostProtocolCodec.writeFrame(
            baos,
            HostProtocolCodec.CMD_CLIPBOARD,
            HostProtocolCodec.encodeUtf8("hello 你好"),
        )
        HostProtocolCodec.writeFrame(baos, HostProtocolCodec.CMD_PASTE, ByteArray(0))
        val bais = ByteArrayInputStream(baos.toByteArray())
        val auth = HostProtocolCodec.readFrame(bais)!!
        assertEquals(HostProtocolCodec.MSG_AUTH_NONCE, auth.type)
        assertArrayEquals(nonce, auth.payload)
        val clip = HostProtocolCodec.readFrame(bais)!!
        assertEquals(HostProtocolCodec.CMD_CLIPBOARD, clip.type)
        assertEquals("hello 你好", HostProtocolCodec.decodeUtf8(clip.payload))
        val paste = HostProtocolCodec.readFrame(bais)!!
        assertEquals(HostProtocolCodec.CMD_PASTE, paste.type)
        assertEquals(0, paste.payload.size)
    }
}
