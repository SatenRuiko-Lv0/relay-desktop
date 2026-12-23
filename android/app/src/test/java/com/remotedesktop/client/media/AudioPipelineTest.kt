package com.remotedesktop.client.media

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.core_client_ffi.FfiAudioCodec
import uniffi.core_client_ffi.FfiAudioConfig
import uniffi.core_client_ffi.FfiAudioFrame
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger

class AudioPipelineTest {

    private fun waitUntil(timeoutMs: Long = 2_000L, condition: () -> Boolean) {
        val deadline = System.currentTimeMillis() + timeoutMs
        while (System.currentTimeMillis() < deadline) {
            if (condition()) return
            Thread.sleep(5)
        }
        assertTrue("Condition was not met within ${timeoutMs}ms", condition())
    }

    private class FakeAudioDecoder(
        private val firstPacketGate: CountDownLatch? = null,
        private val firstPacketEntered: CountDownLatch? = null,
    ) : AudioDecoderAdapter {
        val received = CopyOnWriteArrayList<Byte>()
        val flushCount = AtomicInteger(0)
        val releaseCount = AtomicInteger(0)
        private val inputCalls = AtomicInteger(0)

        override fun queueInput(data: ByteArray, ptsUs: Long): Boolean {
            val callIdx = inputCalls.getAndIncrement()
            if (callIdx == 0 && firstPacketEntered != null && firstPacketGate != null) {
                firstPacketEntered.countDown()
                firstPacketGate.await(2, TimeUnit.SECONDS)
            }
            if (data.isNotEmpty()) received.add(data[0])
            return true
        }

        override fun drainOutputPcm(): List<ByteArray> = listOf(byteArrayOf(1, 2))

        override fun flush() {
            flushCount.incrementAndGet()
        }

        override fun stopAndRelease() {
            releaseCount.incrementAndGet()
        }
    }

    private class FakeAudioSink : AudioOutputSink {
        val written = AtomicInteger(0)
        val flushCount = AtomicInteger(0)
        val pauseCount = AtomicInteger(0)
        val playCount = AtomicInteger(0)
        val releaseCount = AtomicInteger(0)
        val events = CopyOnWriteArrayList<String>()

        override fun writePcm16(data: ByteArray, shouldContinue: () -> Boolean) {
            if (shouldContinue()) written.incrementAndGet()
        }

        override fun flush() {
            events.add("flush")
            flushCount.incrementAndGet()
        }

        override fun pause() {
            events.add("pause")
            pauseCount.incrementAndGet()
        }

        override fun play() {
            events.add("play")
            playCount.incrementAndGet()
        }

        override fun release() {
            events.add("release")
            releaseCount.incrementAndGet()
        }
    }

    @Test
    fun `buildOpusHeadCsd0 encodes exact RFC 7845 19-byte header`() {
        val header = buildOpusHeadCsd0(sampleRate = 48_000, channels = 2, preSkipSamples = 312)
        assertEquals(19, header.size)
        val bb = ByteBuffer.wrap(header).order(ByteOrder.LITTLE_ENDIAN)
        val magic = ByteArray(8)
        bb.get(magic)
        assertArrayEquals("OpusHead".toByteArray(Charsets.US_ASCII), magic)
        assertEquals(1, bb.get().toInt() and 0xFF) // version
        assertEquals(2, bb.get().toInt() and 0xFF) // channels
        assertEquals(312, bb.short.toInt() and 0xFFFF) // pre-skip LE
        assertEquals(48_000, bb.int) // input sample rate LE
        assertEquals(0, bb.short.toInt()) // output gain
        assertEquals(0, bb.get().toInt() and 0xFF) // channel mapping family 0
    }

    @Test
    fun `bounded audio queue sheds oldest packets and retains newest 8`() {
        val gate = CountDownLatch(1)
        val entered = CountDownLatch(1)
        val decoders = CopyOnWriteArrayList<FakeAudioDecoder>()
        val sinks = CopyOnWriteArrayList<FakeAudioSink>()
        val pipeline = AudioPipeline { _, _ ->
            val d = FakeAudioDecoder(gate, entered)
            val s = FakeAudioSink()
            decoders.add(d)
            sinks.add(s)
            d to s
        }
        try {
            pipeline.onAudioConfig(FfiAudioConfig(FfiAudioCodec.OPUS, 48_000u, 2u))
            waitUntil { decoders.size == 1 }

            // Packet 0 blocks the worker inside queueInput; packets 1..20 overflow MAX_QUEUED_AUDIO_PACKETS (8).
            pipeline.onAudioFrame(FfiAudioFrame(0u, 0uL, byteArrayOf(0)))
            assertTrue(entered.await(2, TimeUnit.SECONDS))

            for (i in 1..20) {
                pipeline.onAudioFrame(FfiAudioFrame(i.toUInt(), i.toULong() * 20_000uL, byteArrayOf(i.toByte())))
            }
            assertEquals(AudioPipeline.MAX_QUEUED_AUDIO_PACKETS, pipeline.queuedPacketCountForTest())

            gate.countDown()
            waitUntil { decoders[0].received.size == 1 + AudioPipeline.MAX_QUEUED_AUDIO_PACKETS }
            assertEquals(
                listOf<Byte>(0, 13, 14, 15, 16, 17, 18, 19, 20),
                decoders[0].received.toList(),
            )
            waitUntil { sinks[0].written.get() == 9 }
        } finally {
            gate.countDown()
            pipeline.stop()
        }
    }

    @Test
    fun `setMuted drops queued packets flushes pauses and resumes on unmute`() {
        val decoders = CopyOnWriteArrayList<FakeAudioDecoder>()
        val sinks = CopyOnWriteArrayList<FakeAudioSink>()
        val pipeline = AudioPipeline { _, _ ->
            val d = FakeAudioDecoder()
            val s = FakeAudioSink()
            decoders.add(d)
            sinks.add(s)
            d to s
        }
        try {
            pipeline.onAudioConfig(FfiAudioConfig(FfiAudioCodec.OPUS, 48_000u, 2u))
            waitUntil { decoders.size == 1 }

            pipeline.setMuted(true)
            waitUntil { decoders[0].flushCount.get() >= 1 && sinks[0].flushCount.get() >= 1 && sinks[0].pauseCount.get() >= 1 }
            val firstPauseIdx = sinks[0].events.indexOf("pause")
            val firstFlushIdx = sinks[0].events.indexOf("flush")
            assertTrue("expected pause strictly before flush, got ${sinks[0].events}", firstPauseIdx in 0 until firstFlushIdx)

            pipeline.onAudioFrame(FfiAudioFrame(1u, 100uL, byteArrayOf(9)))
            Thread.sleep(60)
            assertEquals(0, pipeline.queuedPacketCountForTest())
            assertEquals(0, decoders[0].received.size)

            pipeline.setMuted(false)
            waitUntil { sinks[0].playCount.get() >= 1 }
            pipeline.onAudioFrame(FfiAudioFrame(2u, 200uL, byteArrayOf(7)))
            waitUntil { decoders[0].received.contains(7.toByte()) && sinks[0].written.get() >= 1 }
        } finally {
            pipeline.stop()
        }
    }

    @Test
    fun `resetSession releases decoder and sink and recreates on next config`() {
        val decoders = CopyOnWriteArrayList<FakeAudioDecoder>()
        val sinks = CopyOnWriteArrayList<FakeAudioSink>()
        val pipeline = AudioPipeline { _, _ ->
            val d = FakeAudioDecoder()
            val s = FakeAudioSink()
            decoders.add(d)
            sinks.add(s)
            d to s
        }
        try {
            // Early frame before explicit onAudioConfig lazily configures default 48kHz stereo.
            pipeline.onAudioFrame(FfiAudioFrame(1u, 0uL, byteArrayOf(3)))
            waitUntil { decoders.size == 1 && decoders[0].received.contains(3.toByte()) }

            pipeline.resetSession()
            waitUntil { decoders[0].releaseCount.get() == 1 && sinks[0].releaseCount.get() == 1 }

            pipeline.onAudioConfig(FfiAudioConfig(FfiAudioCodec.OPUS, 48_000u, 2u))
            waitUntil { decoders.size == 2 }
        } finally {
            pipeline.stop()
        }
    }
}
