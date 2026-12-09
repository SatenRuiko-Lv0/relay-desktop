package com.remotedesktop.client.media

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
        private val dequeueOutputBehavior: (callIndex: Int) -> OutputPollResult = { OutputPollResult.TryAgain },
        private val onQueueInput: ((flags: Int, size: Int) -> Unit)? = null,
        private val onStopAndRelease: (() -> Unit)? = null,
    ) : VideoCodecAdapter {
        private val inputBuf = ByteBuffer.allocate(4096)
        private val dequeueCalls = AtomicInteger(0)
        private val dequeueOutCalls = AtomicInteger(0)
        val queuedFrames = CopyOnWriteArrayList<Pair<Int, Int>>() // (flags, size)
        val queuedPayloads = CopyOnWriteArrayList<ByteArray>()
        val renderedOutputs = CopyOnWriteArrayList<Pair<Int, Boolean>>()
        @Volatile
        var released = false

        override fun dequeueInputBuffer(timeoutUs: Long): Int =
            dequeueInputBehavior(dequeueCalls.getAndIncrement())

        override fun getInputBuffer(index: Int): ByteBuffer? =
            if (index >= 0) inputBuf else null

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

            // 1. Fresh codec must drop P-frame (seq 1) and wait for IDR (seq 2)
            pipeline.onVideoFrame(FfiVideoFrame(1u, 100uL, false, pPayload))
            pipeline.onVideoFrame(FfiVideoFrame(2u, 200uL, true, idrPayload))
            waitUntil { feedback.acks.any { it.first == 2u } }
            assertFalse("P-frame before first IDR must not be acked", feedback.acks.any { it.first == 1u })
            assertEquals(1, adapters[0].queuedFrames.size)
            assertEquals(MediaCodec.BUFFER_FLAG_KEY_FRAME, adapters[0].queuedFrames[0].first)

            // 2. Mid-stream resolution change must reset awaitingIdrAfterReset and drop stale P-frames
            val cfg720 = FfiVideoConfig(FfiVideoCodec.H264, 1280u, 720u, 60u, ByteArray(0))
            pipeline.onVideoConfig(cfg720)
            waitUntil { adapters.size == 2 }
            pipeline.onVideoFrame(FfiVideoFrame(3u, 300uL, false, pPayload))
            pipeline.onVideoFrame(FfiVideoFrame(4u, 400uL, true, idrPayload))
            waitUntil { feedback.acks.any { it.first == 4u } }
            assertFalse("Stale P-frame after config change must not be acked", feedback.acks.any { it.first == 3u })

            // 3. Surface recreation must drop P-frames until new IDR arrives
            pipeline.surfaceDestroyed(holder1)
            pipeline.surfaceCreated(holder2)
            waitUntil { adapters.size == 3 }
            pipeline.onVideoFrame(FfiVideoFrame(5u, 500uL, false, pPayload))
            pipeline.onVideoFrame(FfiVideoFrame(6u, 600uL, true, idrPayload))
            waitUntil { feedback.acks.any { it.first == 6u } }
            assertFalse("P-frame after surface recreation must not be acked", feedback.acks.any { it.first == 5u })

            // 4. Decode error followed by surfaceChanged must still await IDR
            throwOnNextQueue = true
            nowMs += 1_000L
            pipeline.onVideoFrame(FfiVideoFrame(7u, 700uL, false, pPayload))
            waitUntil { adapters[2].released }
            throwOnNextQueue = false

            pipeline.surfaceChanged(holder2, 0, 1280, 720)
            waitUntil { adapters.size == 4 }
            pipeline.onVideoFrame(FfiVideoFrame(8u, 800uL, false, pPayload))
            pipeline.onVideoFrame(FfiVideoFrame(9u, 900uL, true, idrPayload))
            waitUntil { feedback.acks.any { it.first == 9u } }
            assertFalse("P-frame after decode error + surfaceChanged must not be acked", feedback.acks.any { it.first == 8u })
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

            // IDR arrives while MediaCodec input buffers are exhausted (-1)
            nowMs += 1_000L
            pipeline.onVideoFrame(FfiVideoFrame(99u, 990uL, true, idrPayload))
            waitUntil { feedback.idrRequests.contains(FfiIdrReason.DECODE_ERROR) }
            assertTrue("Dropped IDR must NEVER emit sendMediaAck", feedback.acks.isEmpty())
            assertEquals(0, adapters[0].queuedFrames.size)

            // Even if dequeue recovers, P-frame (seq 100) must be dropped because IDR 99 was missed
            failDequeue = false
            pipeline.onVideoFrame(FfiVideoFrame(100u, 1000uL, false, pPayload))
            pipeline.onVideoFrame(FfiVideoFrame(101u, 1010uL, true, idrPayload))
            waitUntil { feedback.acks.any { it.first == 101u } }
            assertFalse("P-frame after missed IDR must not be acked", feedback.acks.any { it.first == 100u })
            assertEquals(listOf(101u), feedback.acks.map { it.first })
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
            pipeline.onVideoFrame(FfiVideoFrame(1u, 10uL, true, idr))
            waitUntil { feedback.acks.any { it.first == 1u } }

            // Simulate Reconnecting / Disconnect -> reconnect with IDENTICAL VideoConfig
            pipeline.resetSession()
            waitUntil { adapters[0].released }

            pipeline.onVideoConfig(cfg)
            waitUntil { adapters.size == 2 }
            // First frame of new session is a stale P-frame -> MUST be dropped until fresh IDR!
            pipeline.onVideoFrame(FfiVideoFrame(2u, 20uL, false, pFrame))
            pipeline.onVideoFrame(FfiVideoFrame(3u, 30uL, true, idr))
            waitUntil { feedback.acks.any { it.first == 3u } }
            assertFalse("Stale P-frame after resetSession must not be acked", feedback.acks.any { it.first == 2u })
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

            // Flood 80 P-frames while decoder thread is stalled on frame 1
            for (seq in 2..81) {
                pipeline.onVideoFrame(FfiVideoFrame(seq.toUInt(), (seq * 10).toULong(), false, pFrame))
            }
            // Also queue an IDR (seq 90), a new VideoConfig (720p), a SurfaceChanged, and final IDR (seq 95)
            pipeline.onVideoFrame(FfiVideoFrame(90u, 900uL, true, idr))
            pipeline.onVideoConfig(cfg2)
            pipeline.surfaceChanged(holder2, 0, 1280, 720)
            pipeline.onVideoFrame(FfiVideoFrame(91u, 910uL, false, pFrame))
            pipeline.onVideoFrame(FfiVideoFrame(95u, 950uL, true, idr))

            blockFirstDecode.countDown()

            waitUntil { feedback.acks.any { it.first == 95u } }
            assertTrue("Mid-GOP prune must request RECOVERY IDR", feedback.idrRequests.contains(FfiIdrReason.RECOVERY))
            assertTrue("Queued IDR 90 must survive P-frame flood", feedback.acks.any { it.first == 90u })
            assertEquals("Queued 720p VideoConfig must survive P-frame flood", 1280u.toUShort(), adapters.last().config.width)
            assertFalse("P-frame 91 after new config must be dropped until IDR 95", feedback.acks.any { it.first == 91u })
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
            assertEquals(350L, pipeline.currentIdrCooldownMs())
            pipeline.updateEwmaRttMs(-10.0)
            assertEquals(350L, pipeline.currentIdrCooldownMs())
            pipeline.updateEwmaRttMs(Double.NaN)
            assertEquals(350L, pipeline.currentIdrCooldownMs())
            pipeline.updateEwmaRttMs(150.0)
            assertEquals(350L, pipeline.currentIdrCooldownMs())
            pipeline.updateEwmaRttMs(500.0)
            assertEquals(750L, pipeline.currentIdrCooldownMs())
            pipeline.updateEwmaRttMs(1_200.0)
            assertEquals(1_500L, pipeline.currentIdrCooldownMs())

            pipeline.updateEwmaRttMs(500.0)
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

            // At t=1400 (400ms elapsed: > 350ms default, < 750ms RTT-aware cooldown), must stay throttled
            nowMs.addAndGet(400L)
            pipeline.onVideoFrame(FfiVideoFrame(2u, 20uL, false, pFrame))
            Thread.sleep(50)
            assertEquals(1, feedback.idrRequests.count { it == FfiIdrReason.RECOVERY })

            // At t=1750 (750ms elapsed == cooldown), next RECOVERY IDR is permitted
            nowMs.addAndGet(350L)
            pipeline.onVideoFrame(FfiVideoFrame(3u, 30uL, false, pFrame))
            waitUntil { feedback.idrRequests.count { it == FfiIdrReason.RECOVERY } == 2 }

            // Only 10ms later, surface recreation must STILL bypass the 750ms cooldown immediately
            pipeline.surfaceDestroyed(holder1)
            nowMs.addAndGet(10L)
            pipeline.surfaceCreated(holder2)
            waitUntil { feedback.idrRequests.contains(FfiIdrReason.SURFACE_RECREATED) }
        } finally {
            pipeline.stop()
        }
    }
}
