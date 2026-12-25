package com.remotedesktop.client.media

import com.remotedesktop.client.bridge.NativeVideoPull
import android.graphics.SurfaceTexture
import android.media.MediaCodec
import android.view.Surface
import android.view.SurfaceHolder
import io.mockk.every
import io.mockk.mockk
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.core_client_ffi.FfiIdrReason
import uniffi.core_client_ffi.FfiVideoCodec
import uniffi.core_client_ffi.FfiVideoConfig
import uniffi.core_client_ffi.FfiVideoFrame
import java.nio.ByteBuffer
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicLong

class MediaPipelineTest {

    private class RecordingFeedback : MediaFeedbackListener {
        val idrRequests = CopyOnWriteArrayList<FfiIdrReason>()
        val acks = CopyOnWriteArrayList<Triple<UInt, UShort, UShort>>()

        override fun requestIdr(reason: FfiIdrReason) {
            idrRequests.add(reason)
        }

        override fun sendMediaAck(lastDecodedSeq: UInt, decodeMs: UShort, recvQueueDepth: UShort) {
            acks.add(Triple(lastDecodedSeq, decodeMs, recvQueueDepth))
        }
    }

    private class FakeCodecAdapter(
        val config: FfiVideoConfig,
        private val dequeueInputBehavior: (callIndex: Int) -> Int = { 0 },
        private val getInputBufferBehavior: ((index: Int, defaultBuf: ByteBuffer) -> ByteBuffer?)? = null,
        private val dequeueOutputBehavior: (callIndex: Int) -> OutputPollResult = { OutputPollResult.TryAgain },
        private val onQueueInput: ((flags: Int, size: Int) -> Unit)? = null,
        private val onStopAndRelease: (() -> Unit)? = null,
        private val onSetOutputSurface: ((Surface) -> Boolean)? = null,
    ) : VideoCodecAdapter {
        private val inputBuf = ByteBuffer.allocate(4096)
        private val dequeueCalls = AtomicInteger(0)
        val dequeueOutCalls = AtomicInteger(0)
        val queuedFrames = CopyOnWriteArrayList<Pair<Int, Int>>() // (flags, size)
        val queuedPayloads = CopyOnWriteArrayList<ByteArray>()
        val renderedOutputs = CopyOnWriteArrayList<Pair<Int, Boolean>>()
        @Volatile
        var released = false

        override fun dequeueInputBuffer(timeoutUs: Long): Int =
            dequeueInputBehavior(dequeueCalls.getAndIncrement())

        override fun getInputBuffer(index: Int): ByteBuffer? =
            if (index >= 0) {
                val custom = getInputBufferBehavior
                if (custom != null) custom(index, inputBuf) else inputBuf
            } else {
                null
            }

        override fun queueInputBuffer(
            index: Int,
            offset: Int,
            size: Int,
            presentationTimeUs: Long,
            flags: Int,
        ) {
            onQueueInput?.invoke(flags, size)
            val copy = ByteArray(size)
            val dup = inputBuf.duplicate()
            dup.position(offset)
            dup.get(copy, 0, size)
            queuedPayloads.add(copy)
            queuedFrames.add(flags to size)
        }

        override fun dequeueOutputBuffer(timeoutUs: Long): OutputPollResult =
            dequeueOutputBehavior(dequeueOutCalls.getAndIncrement())

        override fun releaseOutputBuffer(index: Int, render: Boolean) {
            renderedOutputs.add(index to render)
        }

        override fun setOutputSurface(surface: Surface): Boolean =
            onSetOutputSurface?.invoke(surface) ?: false

        override fun stopAndRelease() {
            onStopAndRelease?.invoke()
            released = true
        }
    }

    private fun mockHolderWithSurface(): Pair<SurfaceHolder, Surface> {
        val surface = mockk<Surface>(relaxed = true)
        val holder = mockk<SurfaceHolder>(relaxed = true)
        every { holder.surface } returns surface
        return holder to surface
    }

    private fun waitUntil(timeoutMs: Long = 2_000L, condition: () -> Boolean) {
        val deadline = System.currentTimeMillis() + timeoutMs
        while (System.currentTimeMillis() < deadline) {
            if (condition()) return
            Thread.sleep(10)
        }
        assertTrue("Condition timed out after ${timeoutMs}ms", condition())
    }

    @Test
    fun `surfaceDestroyed preserves queued VideoConfig for surface recreation`() {
        val feedback = RecordingFeedback()
        val configuredConfigs = CopyOnWriteArrayList<FfiVideoConfig>()
        val adapters = CopyOnWriteArrayList<FakeCodecAdapter>()
        val firstAdapterCreated = CountDownLatch(1)

        val pipeline = MediaPipeline(
            feedback = feedback,
            codecFactory = VideoCodecFactory { cfg, _ ->
                configuredConfigs.add(cfg)
                FakeCodecAdapter(cfg).also {
                    adapters.add(it)
                    firstAdapterCreated.countDown()
                }
            },
            surfaceValidator = { true },
        )

        try {
            val (holder1, _) = mockHolderWithSurface()
            val (holder2, _) = mockHolderWithSurface()

            // Initial surface + 640x480 config
            pipeline.surfaceCreated(holder1)
            pipeline.onVideoConfig(FfiVideoConfig(FfiVideoCodec.H264, 640u, 480u, 30u, ByteArray(0)))
            assertTrue(firstAdapterCreated.await(2, TimeUnit.SECONDS))

            // Queue new 1920x1080 config right before surfaceDestroyed -> must NOT be dropped!
            val newCfg = FfiVideoConfig(FfiVideoCodec.H264, 1920u, 1080u, 60u, ByteArray(0))
            pipeline.onVideoConfig(newCfg)
            pipeline.surfaceDestroyed(holder1)
            pipeline.surfaceCreated(holder2)

            waitUntil { configuredConfigs.lastOrNull()?.width == 1920u.toUShort() }
            assertEquals(1920u.toUShort(), configuredConfigs.last().width)
            assertEquals(1080u.toUShort(), configuredConfigs.last().height)
        } finally {
            pipeline.stop()
        }
    }

    @Test
    fun `awaitingIdrAfterReset drops P-frames after surface recreation, resolution change, and decode error until IDR is queued`() {
        var nowMs = 1_000L
        val feedback = RecordingFeedback()
        val adapters = CopyOnWriteArrayList<FakeCodecAdapter>()
        val codecCreated = AtomicInteger(0)
        var throwOnNextQueue = false

        val pipeline = MediaPipeline(
            feedback = feedback,
            codecFactory = VideoCodecFactory { cfg, _ ->
                codecCreated.incrementAndGet()
                FakeCodecAdapter(
                    config = cfg,
                    onQueueInput = { _, _ ->
                        if (throwOnNextQueue) {
                            throw IllegalStateException("simulated decode failure")
                        }
                    },
                ).also { adapters.add(it) }
            },
            surfaceValidator = { true },
            clockMs = { nowMs },
        )

        try {
            val (holder1, _) = mockHolderWithSurface()
            val (holder2, _) = mockHolderWithSurface()
            val cfg1080 = FfiVideoConfig(FfiVideoCodec.H264, 1920u, 1080u, 60u, ByteArray(0))
            val idrPayload = byteArrayOf(0, 0, 0, 1, 0x65, 1, 2, 3)
            val pPayload = byteArrayOf(0, 0, 0, 1, 0x41, 4, 5, 6)

            pipeline.surfaceCreated(holder1)
            pipeline.onVideoConfig(cfg1080)
            waitUntil { adapters.size == 1 }

            // 1. Fresh codec must drop P-frame (seq 1) from MediaCodec submission and wait for IDR (seq 2)
            pipeline.onVideoFrame(FfiVideoFrame(1u, 100uL, false, pPayload))
            pipeline.onVideoFrame(FfiVideoFrame(2u, 200uL, true, idrPayload))
            waitUntil { adapters[0].queuedFrames.size == 1 }
            assertEquals(MediaCodec.BUFFER_FLAG_KEY_FRAME, adapters[0].queuedFrames[0].first)
            assertTrue("Transport-receipt ACK must cover latest IDR seq", feedback.acks.any { it.first == 2u })

            // 2. Mid-stream resolution change must reset awaitingIdrAfterReset and skip stale P-frames
            val cfg720 = FfiVideoConfig(FfiVideoCodec.H264, 1280u, 720u, 60u, ByteArray(0))
            pipeline.onVideoConfig(cfg720)
            waitUntil { adapters.size == 2 }
            pipeline.onVideoFrame(FfiVideoFrame(3u, 300uL, false, pPayload))
            pipeline.onVideoFrame(FfiVideoFrame(4u, 400uL, true, idrPayload))
            waitUntil { adapters[1].queuedFrames.size == 1 }
            assertEquals(MediaCodec.BUFFER_FLAG_KEY_FRAME, adapters[1].queuedFrames[0].first)

            // 3. Surface recreation must skip P-frames from MediaCodec until new IDR arrives
            pipeline.surfaceDestroyed(holder1)
            pipeline.surfaceCreated(holder2)
            waitUntil { adapters.size == 3 }
            pipeline.onVideoFrame(FfiVideoFrame(5u, 500uL, false, pPayload))
            pipeline.onVideoFrame(FfiVideoFrame(6u, 600uL, true, idrPayload))
            waitUntil { adapters[2].queuedFrames.size == 1 }
            assertEquals(MediaCodec.BUFFER_FLAG_KEY_FRAME, adapters[2].queuedFrames[0].first)

            // 4. Decode error followed by surfaceChanged must still await IDR
            throwOnNextQueue = true
            nowMs += 6_000L
            pipeline.onVideoFrame(FfiVideoFrame(7u, 700uL, false, pPayload))
            waitUntil { adapters[2].released }
            throwOnNextQueue = false

            pipeline.surfaceChanged(holder2, 0, 1280, 720)
            waitUntil { adapters.size == 4 }
            pipeline.onVideoFrame(FfiVideoFrame(8u, 800uL, false, pPayload))
            pipeline.onVideoFrame(FfiVideoFrame(9u, 900uL, true, idrPayload))
            waitUntil { adapters[3].queuedFrames.size == 1 }
            assertEquals(MediaCodec.BUFFER_FLAG_KEY_FRAME, adapters[3].queuedFrames[0].first)
        } finally {
            pipeline.stop()
        }
    }

    @Test
    fun `dropped input buffer never emits sendMediaAck and missing IDR triggers DECODE_ERROR IDR request`() {
        var nowMs = 1_000L
        val feedback = RecordingFeedback()
        val adapters = CopyOnWriteArrayList<FakeCodecAdapter>()
        var failDequeue = true

        val pipeline = MediaPipeline(
            feedback = feedback,
            codecFactory = VideoCodecFactory { cfg, _ ->
                FakeCodecAdapter(
                    config = cfg,
                    dequeueInputBehavior = { if (failDequeue) -1 else 0 },
                ).also { adapters.add(it) }
            },
            surfaceValidator = { true },
            clockMs = { nowMs },
        )

        try {
            val (holder, _) = mockHolderWithSurface()
            val cfg = FfiVideoConfig(FfiVideoCodec.H264, 1920u, 1080u, 60u, ByteArray(0))
            val idrPayload = byteArrayOf(0, 0, 0, 1, 0x65, 1, 2, 3)
            val pPayload = byteArrayOf(0, 0, 0, 1, 0x41, 4, 5, 6)

            pipeline.surfaceCreated(holder)
            pipeline.onVideoConfig(cfg)
            waitUntil { adapters.size == 1 }

            // IDR arrives while MediaCodec input buffers stay exhausted (-1): decoder releases
            // wedged codec and emits DECODE_ERROR IDR request while transport-receipt ACK stays alive.
            nowMs += 6_000L
            pipeline.onVideoFrame(FfiVideoFrame(99u, 990uL, true, idrPayload))
            waitUntil { feedback.idrRequests.contains(FfiIdrReason.DECODE_ERROR) && adapters[0].released }
            assertEquals(0, adapters[0].queuedFrames.size)
            assertTrue("Transport-receipt ACK must still report received IDR wire seq", feedback.acks.any { it.first == 99u })

            // Even if dequeue recovers, P-frame (seq 100) must NOT be queued because IDR 99 was missed;
            // next IDR (seq 101) creates a fresh codec adapter cleanly.
            failDequeue = false
            pipeline.onVideoFrame(FfiVideoFrame(100u, 1000uL, false, pPayload))
            pipeline.onVideoFrame(FfiVideoFrame(101u, 1010uL, true, idrPayload))
            waitUntil { adapters.size == 2 && adapters[1].queuedFrames.size == 1 }
            assertEquals(MediaCodec.BUFFER_FLAG_KEY_FRAME, adapters[1].queuedFrames[0].first)
            assertTrue(feedback.acks.any { it.first == 101u })
        } finally {
            pipeline.stop()
        }
    }

    @Test
    fun `cold start IDR before surfaceCreated renders delayed static-desktop output and prepends inline SPS PPS`() {
        val feedback = RecordingFeedback()
        val adapters = CopyOnWriteArrayList<FakeCodecAdapter>()
        val spsPps = byteArrayOf(
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E,
            0, 0, 0, 1, 0x68, 0xCE.toByte(), 0x3C,
        )
        val strippedIdr = byteArrayOf(0, 0, 0, 1, 0x65, 1, 2, 3)

        val pipeline = MediaPipeline(
            feedback = feedback,
            codecFactory = VideoCodecFactory { cfg, _ ->
                // Simulate HW decoder taking 3 retry polls before delivering the first static-desktop frame
                FakeCodecAdapter(
                    config = cfg,
                    dequeueOutputBehavior = { callIdx ->
                        if (callIdx == 3) OutputPollResult.FrameReady(index = 7, size = 128)
                        else OutputPollResult.TryAgain
                    },
                ).also { adapters.add(it) }
            },
            surfaceValidator = { true },
        )

        try {
            val (holder, _) = mockHolderWithSurface()
            pipeline.start()
            pipeline.onVideoConfig(FfiVideoConfig(FfiVideoCodec.H264, 1920u, 1080u, 60u, spsPps))
            pipeline.onVideoFrame(FfiVideoFrame(10u, 1000uL, true, strippedIdr))

            // Surface arrives AFTER config + initial IDR
            pipeline.surfaceCreated(holder)

            // No second frame is ever sent (static desktop) — retry poll must drain & render output 7!
            waitUntil { adapters.isNotEmpty() && adapters[0].renderedOutputs.contains(7 to true) }
            assertEquals(listOf(10u), feedback.acks.map { it.first })
            assertArrayEquals(spsPps + strippedIdr, adapters[0].queuedPayloads.first())
        } finally {
            pipeline.stop()
        }
    }

    @Test
    fun `rotation caches newly arriving IDR during surfaceDestroyed gap, bypasses IDR cooldown, and syncs release`() {
        val nowMs = AtomicLong(1_000L)
        val feedback = RecordingFeedback()
        val adapters = CopyOnWriteArrayList<FakeCodecAdapter>()
        val slowReleaseStarted = CountDownLatch(1)

        val pipeline = MediaPipeline(
            feedback = feedback,
            codecFactory = VideoCodecFactory { cfg, _ ->
                FakeCodecAdapter(
                    config = cfg,
                    onStopAndRelease = {
                        slowReleaseStarted.countDown()
                        try {
                            Thread.sleep(40)
                        } catch (_: InterruptedException) {
                            Thread.currentThread().interrupt()
                        }
                    },
                ).also { adapters.add(it) }
            },
            surfaceValidator = { true },
            clockMs = { nowMs.get() },
            surfaceDestroySyncTimeoutMs = 500L,
        )

        try {
            val (holder1, _) = mockHolderWithSurface()
            val (holder2, _) = mockHolderWithSurface()
            val cfg = FfiVideoConfig(FfiVideoCodec.H264, 1920u, 1080u, 60u, ByteArray(0))
            val idrPayload = byteArrayOf(0, 0, 0, 1, 0x65, 9, 8, 7)

            pipeline.surfaceCreated(holder1)
            pipeline.onVideoConfig(cfg)
            waitUntil { adapters.size == 1 }

            // Trigger an IDR request to prime the 350ms throttle cooldown
            pipeline.onVideoFrame(FfiVideoFrame(1u, 10uL, false, byteArrayOf(0, 0, 0, 1, 0x41, 1)))
            waitUntil { feedback.idrRequests.contains(FfiIdrReason.RECOVERY) }

            // surfaceDestroyed MUST wait for MediaCodec.stopAndRelease() before returning!
            pipeline.surfaceDestroyed(holder1)
            assertTrue("surfaceDestroyed returned before codec stopAndRelease finished", adapters[0].released)

            // Newly arriving IDR during rotation gap (currentSurface == null) MUST be cached and replayed
            pipeline.onVideoFrame(FfiVideoFrame(2u, 20uL, true, idrPayload))

            // Advance clock by only 10ms (well inside 350ms cooldown!) — SURFACE_RECREATED must STILL fire!
            nowMs.addAndGet(10L)
            pipeline.surfaceCreated(holder2)

            waitUntil { feedback.acks.any { it.first == 2u } }
            assertTrue(
                "SURFACE_RECREATED must bypass 350ms cooldown",
                feedback.idrRequests.contains(FfiIdrReason.SURFACE_RECREATED),
            )
        } finally {
            pipeline.stop()
        }
    }

    @Test
    fun `interleaved concurrent onVideoFrame IDR and surfaceCreated never loses keyframe`() {
        val idrPayload = byteArrayOf(0, 0, 0, 1, 0x65, 1, 2, 3)
        val cfg = FfiVideoConfig(FfiVideoCodec.H264, 1280u, 720u, 60u, ByteArray(0))

        repeat(12) { iter ->
            val feedback = RecordingFeedback()
            val pipeline = MediaPipeline(
                feedback = feedback,
                codecFactory = VideoCodecFactory { c, _ -> FakeCodecAdapter(c) },
                surfaceValidator = { true },
            )
            try {
                val (holder, _) = mockHolderWithSurface()
                pipeline.start()
                pipeline.onVideoConfig(cfg)
                val gate = CountDownLatch(1)
                val t1 = Thread {
                    gate.await()
                    pipeline.onVideoFrame(FfiVideoFrame((iter + 1).toUInt(), 100uL, true, idrPayload))
                }
                val t2 = Thread {
                    gate.await()
                    pipeline.surfaceCreated(holder)
                }
                t1.start()
                t2.start()
                gate.countDown()
                t1.join(1_000L)
                t2.join(1_000L)
                waitUntil { feedback.acks.any { it.first == (iter + 1).toUInt() } }
            } finally {
                pipeline.stop()
            }
        }
    }

    @Test
    fun `resetSession clears decoder-loop activeConfig and awaitingIdrAfterReset on same-resolution reconnect`() {
        val feedback = RecordingFeedback()
        val adapters = CopyOnWriteArrayList<FakeCodecAdapter>()
        val pipeline = MediaPipeline(
            feedback = feedback,
            codecFactory = VideoCodecFactory { cfg, _ -> FakeCodecAdapter(cfg).also { adapters.add(it) } },
            surfaceValidator = { true },
        )

        try {
            val (holder, _) = mockHolderWithSurface()
            val cfg = FfiVideoConfig(FfiVideoCodec.H264, 1920u, 1080u, 60u, ByteArray(0))
            val idr = byteArrayOf(0, 0, 0, 1, 0x65, 1, 2)
            val pFrame = byteArrayOf(0, 0, 0, 1, 0x41, 3, 4)

            pipeline.surfaceCreated(holder)
            pipeline.onVideoConfig(cfg)
            waitUntil { adapters.size == 1 }
            pipeline.onVideoFrame(FfiVideoFrame(1u, 10uL, true, idr))
            waitUntil { adapters[0].queuedFrames.size == 1 }

            // Simulate Reconnecting / Disconnect -> reconnect with IDENTICAL VideoConfig
            pipeline.resetSession()
            waitUntil { adapters[0].released }

            pipeline.onVideoConfig(cfg)
            waitUntil { adapters.size == 2 }
            // First frame of new session is a stale P-frame -> MUST be skipped from MediaCodec until fresh IDR!
            pipeline.onVideoFrame(FfiVideoFrame(2u, 20uL, false, pFrame))
            pipeline.onVideoFrame(FfiVideoFrame(3u, 30uL, true, idr))
            waitUntil { adapters[1].queuedFrames.size == 1 }
            assertEquals(MediaCodec.BUFFER_FLAG_KEY_FRAME, adapters[1].queuedFrames[0].first)
        } finally {
            pipeline.stop()
        }
    }

    @Test
    fun `flooding over 64 P-frames preserves VideoConfig, SurfaceChanged, and IDR while re-arming recovery`() {
        val feedback = RecordingFeedback()
        val adapters = CopyOnWriteArrayList<FakeCodecAdapter>()
        val blockFirstDecode = CountDownLatch(1)
        val enteredFirstDecode = CountDownLatch(1)

        val pipeline = MediaPipeline(
            feedback = feedback,
            codecFactory = VideoCodecFactory { cfg, _ ->
                FakeCodecAdapter(
                    config = cfg,
                    dequeueInputBehavior = { callIdx ->
                        if (adapters.size == 1 && callIdx == 0) {
                            enteredFirstDecode.countDown()
                            blockFirstDecode.await(2, TimeUnit.SECONDS)
                        }
                        0
                    },
                ).also { adapters.add(it) }
            },
            surfaceValidator = { true },
        )

        try {
            val (holder1, _) = mockHolderWithSurface()
            val (holder2, _) = mockHolderWithSurface()
            val cfg1 = FfiVideoConfig(FfiVideoCodec.H264, 1920u, 1080u, 60u, ByteArray(0))
            val cfg2 = FfiVideoConfig(FfiVideoCodec.H264, 1280u, 720u, 60u, ByteArray(0))
            val idr = byteArrayOf(0, 0, 0, 1, 0x65, 1, 2)
            val pFrame = byteArrayOf(0, 0, 0, 1, 0x41, 3, 4)

            pipeline.surfaceCreated(holder1)
            pipeline.onVideoConfig(cfg1)
            pipeline.onVideoFrame(FfiVideoFrame(1u, 10uL, true, idr))
            assertTrue(enteredFirstDecode.await(2, TimeUnit.SECONDS))

            // Flood 80 P-frames first: must be absorbed cleanly without dropping under MAX_QUEUED_FRAMES = 180
            for (seq in 2..81) {
                pipeline.onVideoFrame(FfiVideoFrame(seq.toUInt(), (seq * 10).toULong(), false, pFrame))
            }
            assertTrue("80-frame TCP burst must NOT trigger RECOVERY IDR", feedback.idrRequests.isEmpty())

            // Exceed MAX_QUEUED_FRAMES (180) with 120 more P-frames -> atomic flush + RECOVERY IDR
            for (seq in 82..201) {
                pipeline.onVideoFrame(FfiVideoFrame(seq.toUInt(), (seq * 10).toULong(), false, pFrame))
            }
            // Also queue an IDR (seq 210), a new VideoConfig (720p), a SurfaceChanged, and final IDR (seq 215)
            pipeline.onVideoFrame(FfiVideoFrame(210u, 2100uL, true, idr))
            pipeline.onVideoConfig(cfg2)
            pipeline.surfaceChanged(holder2, 0, 1280, 720)
            pipeline.onVideoFrame(FfiVideoFrame(211u, 2110uL, false, pFrame))
            pipeline.onVideoFrame(FfiVideoFrame(215u, 2150uL, true, idr))

            blockFirstDecode.countDown()

            waitUntil { adapters.size >= 2 && adapters.last().queuedFrames.size == 1 }
            assertTrue("Overflow past MAX_QUEUED_FRAMES must request RECOVERY IDR", feedback.idrRequests.contains(FfiIdrReason.RECOVERY))
            assertTrue("Queued IDR 210 must survive P-frame flood", adapters[0].queuedFrames.count { it.first == MediaCodec.BUFFER_FLAG_KEY_FRAME } >= 2)
            assertEquals("Queued 720p VideoConfig must survive P-frame flood", 1280u.toUShort(), adapters.last().config.width)
            assertEquals("P-frame 211 after new config must be skipped so only IDR 215 enters codec", MediaCodec.BUFFER_FLAG_KEY_FRAME, adapters.last().queuedFrames[0].first)
        } finally {
            blockFirstDecode.countDown()
            pipeline.stop()
        }
    }

    @Test
    fun `zero-frame recovery watchdog fires while connected with valid surface and stops once rendered`() {
        val nowMs = AtomicLong(1_000L)
        val feedback = RecordingFeedback()
        val pipeline = MediaPipeline(
            feedback = feedback,
            codecFactory = VideoCodecFactory { cfg, _ ->
                FakeCodecAdapter(
                    config = cfg,
                    dequeueOutputBehavior = { idx ->
                        if (idx == 0) OutputPollResult.FrameReady(0, 64) else OutputPollResult.TryAgain
                    },
                )
            },
            surfaceValidator = { true },
            clockMs = { nowMs.get() },
            watchdogDelaysMs = longArrayOf(25L, 60L, 120L),
        )

        try {
            val (holder, _) = mockHolderWithSurface()
            pipeline.surfaceCreated(holder)
            pipeline.setSessionConnected(true)

            Thread.sleep(30)
            nowMs.addAndGet(30L)
            waitUntil { feedback.idrRequests.count { it == FfiIdrReason.RECOVERY } >= 1 }

            // Once a frame actually renders, watchdog resets and stops requesting RECOVERY
            pipeline.onVideoConfig(FfiVideoConfig(FfiVideoCodec.H264, 1920u, 1080u, 60u, ByteArray(0)))
            pipeline.onVideoFrame(FfiVideoFrame(1u, 10uL, true, byteArrayOf(0, 0, 0, 1, 0x65, 1)))
            waitUntil { feedback.acks.any { it.first == 1u } }
            val countAfterRender = feedback.idrRequests.count { it == FfiIdrReason.RECOVERY }
            nowMs.addAndGet(500L)
            Thread.sleep(50)
            assertEquals(countAfterRender, feedback.idrRequests.count { it == FfiIdrReason.RECOVERY })
        } finally {
            pipeline.stop()
        }
    }

    @Test
    fun `requestIdrThrottled scales cooldown with ewmaRttMs while preserving SURFACE_RECREATED bypass`() {
        val nowMs = AtomicLong(1_000L)
        val feedback = RecordingFeedback()
        val adapters = CopyOnWriteArrayList<FakeCodecAdapter>()

        val pipeline = MediaPipeline(
            feedback = feedback,
            codecFactory = VideoCodecFactory { cfg, _ ->
                FakeCodecAdapter(config = cfg).also { adapters.add(it) }
            },
            surfaceValidator = { true },
            clockMs = { nowMs.get() },
            watchdogDelaysMs = longArrayOf(60_000L),
        )

        try {
            assertEquals(5_000L, pipeline.currentIdrCooldownMs())
            pipeline.updateEwmaRttMs(-10.0)
            assertEquals(5_000L, pipeline.currentIdrCooldownMs())
            pipeline.updateEwmaRttMs(Double.NaN)
            assertEquals(5_000L, pipeline.currentIdrCooldownMs())
            pipeline.updateEwmaRttMs(500.0)
            assertEquals(5_000L, pipeline.currentIdrCooldownMs())
            pipeline.updateEwmaRttMs(2_000.0)
            assertEquals(6_000L, pipeline.currentIdrCooldownMs())
            pipeline.updateEwmaRttMs(6_000.0)
            assertEquals(12_000L, pipeline.currentIdrCooldownMs())

            pipeline.updateEwmaRttMs(2_000.0)
            val (holder1, _) = mockHolderWithSurface()
            val (holder2, _) = mockHolderWithSurface()
            val cfg = FfiVideoConfig(FfiVideoCodec.H264, 1920u, 1080u, 60u, ByteArray(0))
            val pFrame = byteArrayOf(0, 0, 0, 1, 0x41, 1, 2)

            pipeline.surfaceCreated(holder1)
            pipeline.onVideoConfig(cfg)
            waitUntil { adapters.size == 1 }

            // First P-frame while awaiting IDR triggers RECOVERY at t=1000
            pipeline.onVideoFrame(FfiVideoFrame(1u, 10uL, false, pFrame))
            waitUntil { feedback.idrRequests.count { it == FfiIdrReason.RECOVERY } == 1 }

            // At t=5000 (4000ms elapsed < 6000ms RTT-aware cooldown), must stay throttled
            nowMs.addAndGet(4_000L)
            pipeline.onVideoFrame(FfiVideoFrame(2u, 20uL, false, pFrame))
            Thread.sleep(50)
            assertEquals(1, feedback.idrRequests.count { it == FfiIdrReason.RECOVERY })

            // At t=7000 (6000ms elapsed == cooldown), next RECOVERY IDR is permitted
            nowMs.addAndGet(2_000L)
            pipeline.onVideoFrame(FfiVideoFrame(3u, 30uL, false, pFrame))
            waitUntil { feedback.idrRequests.count { it == FfiIdrReason.RECOVERY } == 2 }

            // Only 10ms later, surface recreation must STILL bypass the 6000ms cooldown immediately
            pipeline.surfaceDestroyed(holder1)
            nowMs.addAndGet(10L)
            pipeline.surfaceCreated(holder2)
            waitUntil { feedback.idrRequests.contains(FfiIdrReason.SURFACE_RECREATED) }
        } finally {
            pipeline.stop()
        }
    }

    @Test
    fun `drainOutputBuffers skips superseded ready frames and renders only latest`() {
        val feedback = RecordingFeedback()
        val adapters = CopyOnWriteArrayList<FakeCodecAdapter>()
        val pipeline = MediaPipeline(
            feedback = feedback,
            codecFactory = VideoCodecFactory { cfg, _ ->
                FakeCodecAdapter(
                    config = cfg,
                    dequeueOutputBehavior = { callIdx ->
                        when (callIdx) {
                            0 -> OutputPollResult.FrameReady(index = 10, size = 64)
                            1 -> OutputPollResult.FrameReady(index = 11, size = 64)
                            2 -> OutputPollResult.FrameReady(index = 12, size = 64)
                            else -> OutputPollResult.TryAgain
                        }
                    },
                ).also { adapters.add(it) }
            },
            surfaceValidator = { true },
        )
        try {
            val (holder, _) = mockHolderWithSurface()
            pipeline.surfaceCreated(holder)
            pipeline.onVideoConfig(FfiVideoConfig(FfiVideoCodec.H264, 1280u, 720u, 30u, ByteArray(0)))
            waitUntil { adapters.size == 1 }
            pipeline.onVideoFrame(FfiVideoFrame(1u, 100uL, true, byteArrayOf(0, 0, 0, 1, 0x65, 1)))
            waitUntil { adapters[0].renderedOutputs.size == 3 && pipeline.firstFrameRenderedFlow.value }
            assertEquals(
                listOf(10 to false, 11 to false, 12 to true),
                adapters[0].renderedOutputs.toList(),
            )
            assertTrue(pipeline.firstFrameRenderedFlow.value)
        } finally {
            pipeline.stop()
        }
    }

    @Test
    fun `P-frame retries dequeueInputBuffer after draining output instead of firing DECODE_ERROR`() {
        val feedback = RecordingFeedback()
        val adapters = CopyOnWriteArrayList<FakeCodecAdapter>()
        val pDequeueCalls = java.util.concurrent.atomic.AtomicInteger(0)
        val idrQueued = java.util.concurrent.atomic.AtomicBoolean(false)
        val pipeline = MediaPipeline(
            feedback = feedback,
            codecFactory = VideoCodecFactory { cfg, _ ->
                FakeCodecAdapter(
                    config = cfg,
                    dequeueInputBehavior = {
                        if (!idrQueued.get()) {
                            idrQueued.set(true)
                            0
                        } else if (pDequeueCalls.getAndIncrement() < 2) {
                            -1
                        } else {
                            1
                        }
                    },
                ).also { adapters.add(it) }
            },
            surfaceValidator = { true },
        )
        try {
            val (holder, _) = mockHolderWithSurface()
            pipeline.surfaceCreated(holder)
            pipeline.onVideoConfig(FfiVideoConfig(FfiVideoCodec.H264, 1280u, 720u, 30u, ByteArray(0)))
            waitUntil { adapters.size == 1 }
            pipeline.onVideoFrame(FfiVideoFrame(1u, 100uL, true, byteArrayOf(0, 0, 0, 1, 0x65, 1)))
            pipeline.onVideoFrame(FfiVideoFrame(2u, 200uL, false, byteArrayOf(0, 0, 0, 1, 0x41, 2)))
            waitUntil { adapters[0].queuedFrames.size == 2 }
            assertTrue("Retried P-frame must NOT emit DECODE_ERROR", feedback.idrRequests.isEmpty())
        } finally {
            pipeline.stop()
        }
    }

    @Test
    fun `MED-01 wedged codec with unrenderedInputs past outputDrainWindowMs releases codec and requests recovery IDR without busy-spinning`() {
        val nowMs = AtomicLong(1_000L)
        val feedback = RecordingFeedback()
        val adapters = CopyOnWriteArrayList<FakeCodecAdapter>()
        val createdCount = AtomicInteger(0)

        val pipeline = MediaPipeline(
            feedback = feedback,
            codecFactory = VideoCodecFactory { cfg, _ ->
                val instanceIdx = createdCount.getAndIncrement()
                FakeCodecAdapter(
                    config = cfg,
                    dequeueOutputBehavior = { outCall ->
                        // First codec is wedged (never outputs a frame); second codec renders immediately.
                        if (instanceIdx == 0) {
                            OutputPollResult.TryAgain
                        } else if (outCall == 0) {
                            OutputPollResult.FrameReady(index = 3, size = 128)
                        } else {
                            OutputPollResult.TryAgain
                        }
                    },
                ).also { adapters.add(it) }
            },
            surfaceValidator = { true },
            clockMs = { nowMs.get() },
            outputDrainWindowMs = 60L,
        )

        try {
            val (holder, _) = mockHolderWithSurface()
            val cfg = FfiVideoConfig(FfiVideoCodec.H264, 1920u, 1080u, 60u, ByteArray(0))
            val idrPayload = byteArrayOf(0, 0, 0, 1, 0x65, 1, 2, 3)

            pipeline.surfaceCreated(holder)
            pipeline.setSessionConnected(true)
            pipeline.onVideoConfig(cfg)
            waitUntil { adapters.size == 1 }

            // Queue initial IDR at t=1000ms; decoder absorbs it without producing output (unrenderedInputs=1).
            pipeline.onVideoFrame(FfiVideoFrame(1u, 100uL, true, idrPayload))
            waitUntil { adapters[0].queuedFrames.size == 1 }

            // Inside the 60ms drain window, watchdog must remain deferred (no premature release or IDR).
            nowMs.set(1_030L)
            Thread.sleep(30)
            assertFalse("Codec must not be released while inside outputDrainWindowMs", adapters[0].released)
            assertTrue("Watchdog must not fire while inside outputDrainWindowMs", feedback.idrRequests.isEmpty())

            // Once outputDrainWindowMs expires with no rendered output, codec must be released and RECOVERY fired.
            nowMs.set(1_070L)
            waitUntil { adapters[0].released && feedback.idrRequests.contains(FfiIdrReason.RECOVERY) }
            val outCallsAfterRelease = adapters[0].dequeueOutCalls.get()
            val idrCountAfterRelease = feedback.idrRequests.count { it == FfiIdrReason.RECOVERY }

            // Must NOT busy-spin at MAX_PRIORITY or spam RECOVERY after codec release.
            Thread.sleep(90)
            assertEquals("Released wedged codec must not be polled again", outCallsAfterRelease, adapters[0].dequeueOutCalls.get())
            assertEquals("Watchdog must wait for next stage instead of spamming", idrCountAfterRelease, feedback.idrRequests.count { it == FfiIdrReason.RECOVERY })

            // Fresh recovery IDR recreates a healthy codec and renders first frame cleanly.
            pipeline.onVideoFrame(FfiVideoFrame(2u, 200uL, true, idrPayload))
            waitUntil { adapters.size == 2 && pipeline.firstFrameRenderedFlow.value }
            assertTrue(adapters[1].renderedOutputs.contains(3 to true))
        } finally {
            pipeline.stop()
        }
    }

    @Test
    fun `MED-01 null ByteBuffer from getInputBuffer releases codec and recovers cleanly on next IDR`() {
        val nowMs = AtomicLong(1_000L)
        val feedback = RecordingFeedback()
        val adapters = CopyOnWriteArrayList<FakeCodecAdapter>()
        val createdCount = AtomicInteger(0)

        val pipeline = MediaPipeline(
            feedback = feedback,
            codecFactory = VideoCodecFactory { cfg, _ ->
                val instanceIdx = createdCount.getAndIncrement()
                FakeCodecAdapter(
                    config = cfg,
                    getInputBufferBehavior = { _, buf -> if (instanceIdx == 0) null else buf },
                ).also { adapters.add(it) }
            },
            surfaceValidator = { true },
            clockMs = { nowMs.get() },
        )

        try {
            val (holder, _) = mockHolderWithSurface()
            val cfg = FfiVideoConfig(FfiVideoCodec.H264, 1280u, 720u, 60u, ByteArray(0))
            val idrPayload = byteArrayOf(0, 0, 0, 1, 0x65, 1, 2, 3)
            val pPayload = byteArrayOf(0, 0, 0, 1, 0x41, 4, 5, 6)

            pipeline.surfaceCreated(holder)
            pipeline.onVideoConfig(cfg)
            waitUntil { adapters.size == 1 }

            pipeline.onVideoFrame(FfiVideoFrame(1u, 100uL, true, idrPayload))
            waitUntil { adapters[0].released && feedback.idrRequests.contains(FfiIdrReason.DECODE_ERROR) }

            pipeline.onVideoFrame(FfiVideoFrame(2u, 200uL, false, pPayload))
            pipeline.onVideoFrame(FfiVideoFrame(3u, 300uL, true, idrPayload))
            waitUntil { adapters.size == 2 && adapters[1].queuedFrames.size == 1 }
            assertEquals(MediaCodec.BUFFER_FLAG_KEY_FRAME, adapters[1].queuedFrames[0].first)
        } finally {
            pipeline.stop()
        }
    }

    @Test
    fun `MED-02 discontinuity sentinel with older pre-gap IDR in queue still marks awaiting IDR and requests RECOVERY`() {
        val feedback = RecordingFeedback()
        val adapters = CopyOnWriteArrayList<FakeCodecAdapter>()
        val enteredFirstDecode = CountDownLatch(1)
        val releaseFirstDecode = CountDownLatch(1)

        val pipeline = MediaPipeline(
            feedback = feedback,
            codecFactory = VideoCodecFactory { cfg, _ ->
                FakeCodecAdapter(
                    config = cfg,
                    dequeueInputBehavior = { callIdx ->
                        if (callIdx == 0) {
                            enteredFirstDecode.countDown()
                            releaseFirstDecode.await(2, TimeUnit.SECONDS)
                        }
                        0
                    },
                ).also { adapters.add(it) }
            },
            surfaceValidator = { true },
        )

        try {
            val (holder, _) = mockHolderWithSurface()
            val cfg = FfiVideoConfig(FfiVideoCodec.H264, 1920u, 1080u, 60u, ByteArray(0))
            val idrPayload = byteArrayOf(0, 0, 0, 1, 0x65, 1, 2, 3)
            val pPayload = byteArrayOf(0, 0, 0, 1, 0x41, 4, 5, 6)

            pipeline.surfaceCreated(holder)
            pipeline.onVideoConfig(cfg)
            pipeline.onVideoFrame(FfiVideoFrame(1u, 100uL, true, idrPayload))
            assertTrue(enteredFirstDecode.await(2, TimeUnit.SECONDS))

            // Queue a pre-gap IDR #2 + pre-gap P #3, then arrive a discontinuity sentinel followed by post-gap P #4.
            pipeline.onVideoFrame(FfiVideoFrame(2u, 200uL, true, idrPayload))
            pipeline.onVideoFrame(FfiVideoFrame(3u, 300uL, false, pPayload))
            pipeline.onVideoFrame(FfiVideoFrame(0u, ULong.MAX_VALUE, false, ByteArray(0)))
            pipeline.onVideoFrame(FfiVideoFrame(4u, 400uL, false, pPayload))

            // Even though pre-gap IDR #2 sat in queue, sentinel MUST unconditionally request RECOVERY.
            assertTrue(
                "Discontinuity sentinel must request RECOVERY even when older IDR is queued",
                feedback.idrRequests.contains(FfiIdrReason.RECOVERY),
            )

            releaseFirstDecode.countDown()
            waitUntil { adapters[0].queuedFrames.size == 2 }

            // After pre-gap IDR #2 finishes decoding, tail MarkAwaitingIdr must keep P #5 blocked.
            pipeline.onVideoFrame(FfiVideoFrame(5u, 500uL, false, pPayload))
            Thread.sleep(40)
            assertEquals(
                "Post-gap P-frames must never enter MediaCodec before fresh post-gap IDR",
                2,
                adapters[0].queuedFrames.size,
            )
            assertTrue(adapters[0].queuedFrames.all { it.first == MediaCodec.BUFFER_FLAG_KEY_FRAME })

            // Fresh post-gap IDR #6 and subsequent P #7 resume decoding cleanly.
            pipeline.onVideoFrame(FfiVideoFrame(6u, 600uL, true, idrPayload))
            pipeline.onVideoFrame(FfiVideoFrame(7u, 700uL, false, pPayload))
            waitUntil { adapters[0].queuedFrames.size == 4 }
            assertEquals(MediaCodec.BUFFER_FLAG_KEY_FRAME, adapters[0].queuedFrames[2].first)
            assertEquals(0, adapters[0].queuedFrames[3].first)
        } finally {
            releaseFirstDecode.countDown()
            pipeline.stop()
        }
    }

    @Test
    fun `MED-03 dropped P-frames after cached pre-surface IDR arm recovery and request RECOVERY on surfaceCreated`() {
        val feedback = RecordingFeedback()
        val adapters = CopyOnWriteArrayList<FakeCodecAdapter>()
        val cfg = FfiVideoConfig(FfiVideoCodec.H264, 1920u, 1080u, 60u, ByteArray(0))
        val idrPayload = byteArrayOf(0, 0, 0, 1, 0x65, 1, 2, 3)
        val pPayload = byteArrayOf(0, 0, 0, 1, 0x41, 4, 5, 6)

        val pipeline = MediaPipeline(
            feedback = feedback,
            codecFactory = VideoCodecFactory { c, _ -> FakeCodecAdapter(c).also { adapters.add(it) } },
            surfaceValidator = { true },
        )

        try {
            val (holder, _) = mockHolderWithSurface()
            pipeline.start()
            pipeline.onVideoConfig(cfg)

            // Cold start before surfaceCreated: IDR #1 is cached, then P #2 is dropped (breaks GOP chain).
            pipeline.onVideoFrame(FfiVideoFrame(1u, 100uL, true, idrPayload))
            pipeline.onVideoFrame(FfiVideoFrame(2u, 200uL, false, pPayload))

            // Mounting Surface must immediately request RECOVERY and reject reference-broken P #3.
            pipeline.surfaceCreated(holder)
            assertTrue(
                "Cold-start surfaceCreated with dropped pre-surface P-frames must immediately request RECOVERY",
                feedback.idrRequests.contains(FfiIdrReason.RECOVERY),
            )

            pipeline.onVideoFrame(FfiVideoFrame(3u, 300uL, false, pPayload))
            waitUntil { adapters.isNotEmpty() && adapters[0].queuedFrames.size == 1 }
            Thread.sleep(40)
            assertEquals(
                "Reference-broken P #3 must never be submitted to MediaCodec",
                1,
                adapters[0].queuedFrames.size,
            )
            assertEquals(MediaCodec.BUFFER_FLAG_KEY_FRAME, adapters[0].queuedFrames[0].first)

            // Fresh post-recovery IDR #4 + contiguous P #5 both decode cleanly.
            pipeline.onVideoFrame(FfiVideoFrame(4u, 400uL, true, idrPayload))
            pipeline.onVideoFrame(FfiVideoFrame(5u, 500uL, false, pPayload))
            waitUntil { adapters[0].queuedFrames.size == 3 }
            assertEquals(MediaCodec.BUFFER_FLAG_KEY_FRAME, adapters[0].queuedFrames[1].first)
            assertEquals(0, adapters[0].queuedFrames[2].first)
        } finally {
            pipeline.stop()
        }
    }

    @Test
    fun `MED-03 newer pre-surface IDR resets dropped P-frame flag so clean GOP decodes without extra RECOVERY`() {
        val feedback = RecordingFeedback()
        val adapters = CopyOnWriteArrayList<FakeCodecAdapter>()
        val cfg = FfiVideoConfig(FfiVideoCodec.H264, 1920u, 1080u, 60u, ByteArray(0))
        val idrPayload = byteArrayOf(0, 0, 0, 1, 0x65, 1, 2, 3)
        val pPayload = byteArrayOf(0, 0, 0, 1, 0x41, 4, 5, 6)

        val pipeline = MediaPipeline(
            feedback = feedback,
            codecFactory = VideoCodecFactory { c, _ -> FakeCodecAdapter(c).also { adapters.add(it) } },
            surfaceValidator = { true },
        )

        try {
            val (holder, _) = mockHolderWithSurface()
            pipeline.start()
            pipeline.onVideoConfig(cfg)

            pipeline.onVideoFrame(FfiVideoFrame(1u, 100uL, true, idrPayload))
            pipeline.onVideoFrame(FfiVideoFrame(2u, 200uL, false, pPayload))
            // Newer IDR #3 arrives while surface is still null -> resets dropped-P flag!
            pipeline.onVideoFrame(FfiVideoFrame(3u, 300uL, true, idrPayload))

            pipeline.surfaceCreated(holder)
            assertTrue("Clean newer pre-surface IDR should not fire redundant RECOVERY", feedback.idrRequests.isEmpty())

            pipeline.onVideoFrame(FfiVideoFrame(4u, 400uL, false, pPayload))
            waitUntil { adapters.isNotEmpty() && adapters[0].queuedFrames.size == 2 }
            assertEquals(MediaCodec.BUFFER_FLAG_KEY_FRAME, adapters[0].queuedFrames[0].first)
            assertEquals(0, adapters[0].queuedFrames[1].first)
        } finally {
            pipeline.stop()
        }
    }

    @Test
    fun `MED-07 static desktop decays renderedFpsFlow to zero without blocking in queue take`() {
        val nowMs = AtomicLong(1_000L)
        val feedback = RecordingFeedback()
        val pendingOutputs = AtomicInteger(0)
        val nextOutIdx = AtomicInteger(0)

        val pipeline = MediaPipeline(
            feedback = feedback,
            codecFactory = VideoCodecFactory { cfg, _ ->
                FakeCodecAdapter(
                    config = cfg,
                    onQueueInput = { _, _ -> pendingOutputs.incrementAndGet() },
                    dequeueOutputBehavior = {
                        if (pendingOutputs.getAndUpdate { cur -> if (cur > 0) cur - 1 else 0 } > 0) {
                            OutputPollResult.FrameReady(index = nextOutIdx.getAndIncrement(), size = 64)
                        } else {
                            OutputPollResult.TryAgain
                        }
                    },
                )
            },
            surfaceValidator = { true },
            clockMs = { nowMs.get() },
        )

        try {
            val (holder, _) = mockHolderWithSurface()
            val cfg = FfiVideoConfig(FfiVideoCodec.H264, 1920u, 1080u, 60u, ByteArray(0))
            val idrPayload = byteArrayOf(0, 0, 0, 1, 0x65, 1, 2, 3)
            val pPayload = byteArrayOf(0, 0, 0, 1, 0x41, 4, 5, 6)

            pipeline.surfaceCreated(holder)
            pipeline.setSessionConnected(true)
            pipeline.onVideoConfig(cfg)

            // Render frames across >500ms so renderedFpsFlow becomes positive.
            pipeline.onVideoFrame(FfiVideoFrame(1u, 100uL, true, idrPayload))
            waitUntil { pipeline.firstFrameRenderedFlow.value }
            for (i in 2..12) {
                nowMs.addAndGet(50L)
                pipeline.onVideoFrame(FfiVideoFrame(i.toUInt(), (i * 100).toULong(), false, pPayload))
                Thread.sleep(5)
            }
            waitUntil { pipeline.renderedFpsFlow.value > 0.0 }

            // Desktop goes completely static (no new frames). Advancing clock must decay FPS to 0.0.
            val fpsBeforeIdle = pipeline.renderedFpsFlow.value
            assertTrue(fpsBeforeIdle > 0.0)
            nowMs.addAndGet(1_100L)
            waitUntil { pipeline.renderedFpsFlow.value < fpsBeforeIdle }
            if (pipeline.renderedFpsFlow.value > 0.0) {
                nowMs.addAndGet(1_100L)
                waitUntil { pipeline.renderedFpsFlow.value == 0.0 }
            }
            assertEquals(0.0, pipeline.renderedFpsFlow.value, 0.0)
        } finally {
            pipeline.stop()
        }
    }

    @Test
    fun `MED-07 slow within-drain-window unrendered input triggers 1500ms renderStalledFlow and later drains output`() {
        val nowMs = AtomicLong(1_000L)
        val feedback = RecordingFeedback()
        val adapters = CopyOnWriteArrayList<FakeCodecAdapter>()
        val renderedFirst = AtomicBoolean(false)
        val allowSecondOutput = AtomicBoolean(false)
        val emittedSecond = AtomicBoolean(false)

        val pipeline = MediaPipeline(
            feedback = feedback,
            codecFactory = VideoCodecFactory { cfg, _ ->
                FakeCodecAdapter(
                    config = cfg,
                    dequeueOutputBehavior = {
                        if (renderedFirst.compareAndSet(false, true)) {
                            OutputPollResult.FrameReady(index = 1, size = 64)
                        } else if (allowSecondOutput.get() && emittedSecond.compareAndSet(false, true)) {
                            OutputPollResult.FrameReady(index = 2, size = 64)
                        } else {
                            OutputPollResult.TryAgain
                        }
                    },
                ).also { adapters.add(it) }
            },
            surfaceValidator = { true },
            clockMs = { nowMs.get() },
            outputDrainWindowMs = 2_000L,
        )

        try {
            val (holder, _) = mockHolderWithSurface()
            val cfg = FfiVideoConfig(FfiVideoCodec.H264, 1920u, 1080u, 60u, ByteArray(0))
            val idrPayload = byteArrayOf(0, 0, 0, 1, 0x65, 1, 2, 3)
            val pPayload = byteArrayOf(0, 0, 0, 1, 0x41, 4, 5, 6)

            pipeline.surfaceCreated(holder)
            pipeline.setSessionConnected(true)
            pipeline.onVideoConfig(cfg)

            // Render first IDR so hasRenderedFrame=true and needsWatchdog()=false.
            pipeline.onVideoFrame(FfiVideoFrame(1u, 100uL, true, idrPayload))
            waitUntil { pipeline.firstFrameRenderedFlow.value }

            // Queue 1 P-frame (healthy 1-frame HW pipeline resting on static desktop) -> must NOT falsely flag stall.
            nowMs.set(1_050L)
            pipeline.onVideoFrame(FfiVideoFrame(2u, 200uL, false, pPayload))
            waitUntil { adapters[0].queuedFrames.size == 2 }

            nowMs.set(2_600L)
            Thread.sleep(300)
            assertFalse(pipeline.renderStalledFlow.value)

            // Queue 2 more P-frames (inputsSinceLastRender == 3) -> past 1500ms MUST flag renderStalledFlow!
            pipeline.onVideoFrame(FfiVideoFrame(3u, 300uL, false, pPayload))
            pipeline.onVideoFrame(FfiVideoFrame(4u, 400uL, false, pPayload))
            waitUntil { adapters[0].queuedFrames.size == 4 }
            waitUntil { pipeline.renderStalledFlow.value }

            // When MediaCodec finally produces the delayed output inside drain window (without any new input frame),
            // bounded poll MUST drain & render output 2 and clear renderStalledFlow!
            allowSecondOutput.set(true)
            waitUntil { adapters[0].renderedOutputs.contains(2 to true) && !pipeline.renderStalledFlow.value }
        } finally {
            pipeline.stop()
        }
    }

    @Test
    fun `beginSurfaceHandoff parks live codec on dummy surface and reattaches with zero rebuild`() {
        val nowMs = AtomicLong(1_000L)
        val feedback = RecordingFeedback()
        val createCount = AtomicInteger(0)
        val surfaceSwitches = CopyOnWriteArrayList<Surface>()
        val dummySurface = mockk<Surface>(relaxed = true)
        val nextSurface = mockk<Surface>(relaxed = true)
        val nextHolder = mockk<SurfaceHolder>(relaxed = true)
        every { nextHolder.surface } returns nextSurface
        val previewTex = mockk<SurfaceTexture>(relaxed = true)
        val adapters = CopyOnWriteArrayList<FakeCodecAdapter>()

        val pipeline = MediaPipeline(
            feedback = feedback,
            codecFactory = VideoCodecFactory { cfg, _ ->
                createCount.incrementAndGet()
                FakeCodecAdapter(
                    config = cfg,
                    onSetOutputSurface = { s ->
                        surfaceSwitches.add(s)
                        true
                    },
                ).also { adapters.add(it) }
            },
            surfaceValidator = { true },
            clockMs = { nowMs.get() },
            handoffDummySurfaceProvider = { dummySurface },
        )

        try {
            val cfg = FfiVideoConfig(FfiVideoCodec.H264, 832u, 1024u, 12u, ByteArray(0))
            val idrPayload = byteArrayOf(0, 0, 0, 1, 0x65, 1, 2, 3)

            pipeline.onSurfaceTextureAvailable(previewTex, 832, 1024)
            pipeline.setSessionConnected(true)
            pipeline.onVideoConfig(cfg)
            pipeline.onVideoFrame(FfiVideoFrame(1u, 100uL, true, idrPayload))
            waitUntil { adapters.isNotEmpty() && adapters[0].queuedFrames.size == 1 }

            // Arm handoff window, destroy TextureView surface, then attach SurfaceView surface.
            pipeline.beginSurfaceHandoff(1_500L)
            pipeline.onSurfaceTextureDestroyed(previewTex)
            assertFalse(adapters[0].released)
            assertTrue(surfaceSwitches.contains(dummySurface))

            nowMs.set(1_200L)
            pipeline.surfaceCreated(nextHolder)
            waitUntil { surfaceSwitches.contains(nextSurface) }

            assertEquals(1, createCount.get())
            assertFalse(adapters[0].released)
            assertEquals(dummySurface, surfaceSwitches[0])
            assertEquals(nextSurface, surfaceSwitches[1])
        } finally {
            pipeline.stop()
        }
    }

    @Test
    fun `attachDirectPull handles buffer resize frame delivery discontinuity recovery and close`() {
        val feedback = RecordingFeedback()
        val adapters = CopyOnWriteArrayList<FakeCodecAdapter>()
        val nextOutId = AtomicInteger(1)
        val pipeline = MediaPipeline(
            feedback = feedback,
            codecFactory = VideoCodecFactory { cfg, _ ->
                FakeCodecAdapter(
                    config = cfg,
                    dequeueOutputBehavior = { _ ->
                        val pending = adapters.firstOrNull()?.queuedFrames?.size ?: 0
                        val current = nextOutId.get()
                        if (current <= pending) {
                            OutputPollResult.FrameReady(nextOutId.getAndIncrement(), 64)
                        } else {
                            OutputPollResult.TryAgain
                        }
                    },
                ).also { adapters.add(it) }
            },
            surfaceValidator = { true },
            clockMs = { 1_000L },
        )

        val step = AtomicInteger(0)
        val observedResizedCap = AtomicInteger(0)
        val idr1 = byteArrayOf(0, 0, 0, 1, 0x65, 1, 2, 3, 4)
        val pGap = byteArrayOf(0, 0, 0, 1, 0x41, 5, 6, 7)
        val idr2 = byteArrayOf(0, 0, 0, 1, 0x65, 9, 8, 7, 6)
        val postGapReady = CountDownLatch(1)
        val closeGate = CountDownLatch(1)

        try {
            val (holder, _) = mockHolderWithSurface()
            val cfg = FfiVideoConfig(FfiVideoCodec.H264, 1920u, 1080u, 60u, ByteArray(0))
            pipeline.surfaceCreated(holder)
            pipeline.setSessionConnected(true)
            pipeline.onVideoConfig(cfg)

            pipeline.attachDirectPull(
                queueHandle = 42L,
                pollFn = { _, dst, metaOut, _ ->
                when (step.getAndIncrement()) {
                    0 -> {
                        // Force growth above initial 2 MiB slot and retry the same head frame.
                        metaOut[3] = (MediaPipeline.INITIAL_DIRECT_BUFFER_BYTES + 512).toLong()
                        NativeVideoPull.STATUS_BUFFER_TOO_SMALL
                    }
                    1 -> {
                        observedResizedCap.set(dst.capacity())
                        dst.put(idr1)
                        metaOut[0] = 10L
                        metaOut[1] = 100L
                        metaOut[2] = 1L
                        metaOut[3] = idr1.size.toLong()
                        NativeVideoPull.STATUS_FRAME
                    }
                    2 -> {
                        metaOut[0] = 10L
                        NativeVideoPull.STATUS_DISCONTINUITY
                    }
                    3 -> {
                        // Post-discontinuity P-frame must be dropped until next IDR arrives.
                        dst.put(pGap)
                        metaOut[0] = 11L
                        metaOut[1] = 200L
                        metaOut[2] = 0L
                        metaOut[3] = pGap.size.toLong()
                        NativeVideoPull.STATUS_FRAME
                    }
                    4 -> {
                        postGapReady.await(2, TimeUnit.SECONDS)
                        dst.put(idr2)
                        metaOut[0] = 12L
                        metaOut[1] = 300L
                        metaOut[2] = 1L
                        metaOut[3] = idr2.size.toLong()
                        NativeVideoPull.STATUS_FRAME
                    }
                    else -> {
                        closeGate.await(2, TimeUnit.SECONDS)
                        NativeVideoPull.STATUS_CLOSED
                    }
                }
            },
            )

            waitUntil {
                pipeline.firstFrameRenderedFlow.value &&
                    observedResizedCap.get() > MediaPipeline.INITIAL_DIRECT_BUFFER_BYTES &&
                    feedback.idrRequests.contains(FfiIdrReason.RECOVERY)
            }
            assertTrue(feedback.acks.any { it.first == 10u })
            assertEquals(1, adapters[0].queuedFrames.size)

            // Wait briefly so post-gap P-frame is processed and verified dropped before delivering idr2.
            Thread.sleep(60)
            assertEquals(1, adapters[0].queuedFrames.size)

            postGapReady.countDown()
            waitUntil { adapters[0].queuedFrames.size == 2 }
            assertArrayEquals(idr1, adapters[0].queuedPayloads[0])
            assertArrayEquals(idr2, adapters[0].queuedPayloads[1])
            assertTrue(feedback.acks.any { it.first == 12u })

            closeGate.countDown()
            pipeline.detachDirectPull()
        } finally {
            postGapReady.countDown()
            closeGate.countDown()
            pipeline.stop()
        }
    }

    @Test
    fun `stale surface destroy callbacks after new surface attaches do not clear active surface`() {
        val feedback = RecordingFeedback()
        val adapters = CopyOnWriteArrayList<FakeCodecAdapter>()
        val pipeline = MediaPipeline(
            feedback = feedback,
            codecFactory = VideoCodecFactory { cfg, _ ->
                FakeCodecAdapter(cfg).also { adapters.add(it) }
            },
            surfaceValidator = { true },
            clockMs = { 1_000L },
        )
        try {
            val texOld = mockk<SurfaceTexture>(relaxed = true)
            val (holderNew, _) = mockHolderWithSurface()
            val cfg = FfiVideoConfig(FfiVideoCodec.H264, 1280u, 720u, 60u, ByteArray(0))
            val idr = byteArrayOf(0, 0, 0, 1, 0x65, 1, 2, 3)

            pipeline.onSurfaceTextureAvailable(texOld, 800, 600)
            pipeline.setSessionConnected(true)
            pipeline.onVideoConfig(cfg)
            pipeline.surfaceCreated(holderNew)

            // Outgoing TextureView destroy arrives late — must NOT clear holderNew.
            pipeline.onSurfaceTextureDestroyed(texOld)
            pipeline.onVideoFrame(FfiVideoFrame(1u, 100uL, true, idr))
            waitUntil { adapters.isNotEmpty() && adapters.last().queuedFrames.size == 1 }
            assertFalse(adapters.last().released)

            // Stale SurfaceHolder destroy also must NOT clear holderNew.
            val (staleHolder, _) = mockHolderWithSurface()
            pipeline.surfaceDestroyed(staleHolder)
            pipeline.onVideoFrame(FfiVideoFrame(2u, 200uL, false, byteArrayOf(0, 0, 0, 1, 0x41, 4, 5)))
            waitUntil { adapters.last().queuedFrames.size == 2 }
            assertFalse(adapters.last().released)
        } finally {
            pipeline.stop()
        }
    }

    @Test
    fun `parkedOnDummy codec releases automatically after handoff deadline with no frames`() {
        val nowMs = AtomicLong(1_000L)
        val feedback = RecordingFeedback()
        val dummySurface = mockk<Surface>(relaxed = true)
        val tex = mockk<SurfaceTexture>(relaxed = true)
        val adapters = CopyOnWriteArrayList<FakeCodecAdapter>()
        val pipeline = MediaPipeline(
            feedback = feedback,
            codecFactory = VideoCodecFactory { cfg, _ ->
                FakeCodecAdapter(cfg, onSetOutputSurface = { true }).also { adapters.add(it) }
            },
            surfaceValidator = { true },
            clockMs = { nowMs.get() },
            handoffDummySurfaceProvider = { dummySurface },
        )
        try {
            val cfg = FfiVideoConfig(FfiVideoCodec.H264, 960u, 540u, 12u, ByteArray(0))
            pipeline.onSurfaceTextureAvailable(tex, 960, 540)
            pipeline.setSessionConnected(true)
            pipeline.onVideoConfig(cfg)
            pipeline.onVideoFrame(FfiVideoFrame(1u, 100uL, true, byteArrayOf(0, 0, 0, 1, 0x65, 1, 2, 3)))
            waitUntil { adapters.isNotEmpty() && adapters[0].queuedFrames.size == 1 }

            pipeline.beginSurfaceHandoff(100L)
            pipeline.onSurfaceTextureDestroyed(tex)
            assertFalse(adapters[0].released)

            // Advance past handoff deadline with zero incoming frames.
            nowMs.set(1_200L)
            waitUntil { adapters[0].released }
        } finally {
            pipeline.stop()
        }
    }

    @Test
    fun `adaptive playback VideoConfig change drops P-frames until fresh IDR arrives`() {
        val feedback = RecordingFeedback()
        val trackedAdapters = CopyOnWriteArrayList<FakeCodecAdapter>()
        val adaptivePipeline = MediaPipeline(
            feedback = feedback,
            codecFactory = VideoCodecFactory { cfg, _ ->
                val base = FakeCodecAdapter(cfg)
                trackedAdapters.add(base)
                object : VideoCodecAdapter by base {
                    override val supportsAdaptivePlayback: Boolean = true
                    override val adaptiveMaxWidth: Int = 2560
                    override val adaptiveMaxHeight: Int = 1600
                }
            },
            surfaceValidator = { true },
            clockMs = { 1_000L },
        )
        try {
            val (holder, _) = mockHolderWithSurface()
            val cfg1 = FfiVideoConfig(FfiVideoCodec.H264, 1280u, 720u, 60u, ByteArray(0))
            val cfg2 = FfiVideoConfig(FfiVideoCodec.H264, 1920u, 1080u, 60u, ByteArray(0))
            val idr = byteArrayOf(0, 0, 0, 1, 0x65, 1, 2, 3)
            val pFrame = byteArrayOf(0, 0, 0, 1, 0x41, 4, 5, 6)

            adaptivePipeline.setSessionConnected(true)
            adaptivePipeline.surfaceCreated(holder)
            adaptivePipeline.onVideoConfig(cfg1)
            adaptivePipeline.onVideoFrame(FfiVideoFrame(1u, 100uL, true, idr))
            waitUntil { trackedAdapters.isNotEmpty() && trackedAdapters[0].queuedFrames.size == 1 }

            // Adaptive-playback config switch reuses the codec instance without tearing it down,
            // AND must drop non-IDR frames until a fresh IDR arrives.
            adaptivePipeline.onVideoConfig(cfg2)
            adaptivePipeline.onVideoFrame(FfiVideoFrame(2u, 200uL, false, pFrame))
            Thread.sleep(60L)
            assertEquals(1, trackedAdapters.size)
            assertEquals(1, trackedAdapters[0].queuedFrames.size)

            adaptivePipeline.onVideoFrame(FfiVideoFrame(3u, 300uL, true, idr))
            waitUntil { trackedAdapters[0].queuedFrames.size == 2 }
            assertEquals(1, trackedAdapters.size)
            assertEquals(MediaCodec.BUFFER_FLAG_KEY_FRAME, trackedAdapters[0].queuedFrames[1].first)
        } finally {
            adaptivePipeline.stop()
        }
    }

    @Test
    fun `detachDirectPull cancels stale session permanently across rapid re-attach`() {
        val feedback = RecordingFeedback()
        val pipeline = MediaPipeline(
            feedback = feedback,
            codecFactory = VideoCodecFactory { cfg, _ -> FakeCodecAdapter(cfg) },
            surfaceValidator = { true },
            clockMs = { 1_000L },
        )
        val oldExited = CountDownLatch(1)
        val oldEntered = CountDownLatch(1)
        val releaseOld = CountDownLatch(1)
        val oldPollCalls = AtomicInteger(0)
        val newPollCalls = AtomicInteger(0)
        try {
            pipeline.attachDirectPull(
                queueHandle = 1L,
                pollFn = { _, _, _, _ ->
                    oldPollCalls.incrementAndGet()
                    oldEntered.countDown()
                    releaseOld.await(2, TimeUnit.SECONDS)
                    NativeVideoPull.STATUS_TIMEOUT
                },
            )
            assertTrue(oldEntered.await(2, TimeUnit.SECONDS))

            // Detach times out at 250ms while old thread is stuck; immediately attach handle 2.
            pipeline.detachDirectPull()
            pipeline.attachDirectPull(
                queueHandle = 2L,
                pollFn = { _, _, _, _ ->
                    newPollCalls.incrementAndGet()
                    Thread.sleep(20L)
                    NativeVideoPull.STATUS_TIMEOUT
                },
            )
            waitUntil { newPollCalls.get() >= 1 }

            // Release old thread -> it MUST observe its own cancel token and exit without re-polling handle 1.
            releaseOld.countDown()
            Thread.sleep(100L)
            oldExited.countDown()
            assertEquals(1, oldPollCalls.get())
        } finally {
            releaseOld.countDown()
            pipeline.stop()
        }
    }

    @Test
    fun `onSurfaceTextureDestroyed defers Surface release when a newer Surface is active`() {
        val feedback = RecordingFeedback()
        val releasedOnThread = java.util.concurrent.atomic.AtomicReference<Thread?>(null)
        val releasedLatch = CountDownLatch(1)
        val fakeTex = mockk<SurfaceTexture>(relaxed = true)
        val texSurface = mockk<Surface>(relaxed = true)
        every { texSurface.release() } answers {
            releasedOnThread.set(Thread.currentThread())
            releasedLatch.countDown()
        }
        val (newHolder, _) = mockHolderWithSurface()
        val callerThread = Thread.currentThread()
        val pipeline = MediaPipeline(
            feedback = feedback,
            codecFactory = VideoCodecFactory { cfg, _ -> FakeCodecAdapter(cfg) },
            surfaceValidator = { true },
            clockMs = { 1_000L },
            surfaceFactory = { texSurface },
        )
        try {
            pipeline.onSurfaceTextureAvailable(fakeTex, 640, 480)
            // Switch active surface to a new SurfaceView before old TextureView destroys
            pipeline.surfaceCreated(newHolder)
            pipeline.onSurfaceTextureDestroyed(fakeTex)
            assertTrue("Expected deferred Surface.release()", releasedLatch.await(2, TimeUnit.SECONDS))
            val releaseThread = releasedOnThread.get()
            assertTrue("Surface.release() must not run on caller thread", releaseThread !== callerThread)
            assertEquals("MediaDecoderThread", releaseThread?.name)
        } finally {
            pipeline.stop()
        }
    }
}
