package com.remotedesktop.client

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.media.MediaCodec
import android.os.Looper
import android.view.MotionEvent
import android.view.Surface
import android.view.SurfaceHolder
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.size
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onAllNodesWithTag
import androidx.compose.ui.test.onNodeWithTag
import androidx.compose.ui.unit.dp
import androidx.test.core.app.ApplicationProvider
import com.remotedesktop.client.bridge.RustBridge
import com.remotedesktop.client.bridge.SessionControllerFactory
import com.remotedesktop.client.bridge.UriParser
import com.remotedesktop.client.input.InputMode
import com.remotedesktop.client.input.PointerSample
import com.remotedesktop.client.input.TouchActionType
import com.remotedesktop.client.input.TouchEngine
import com.remotedesktop.client.input.TouchFeedbackEvent
import com.remotedesktop.client.input.TouchFrame
import com.remotedesktop.client.input.TouchInputDispatcher
import com.remotedesktop.client.input.ViewportTransform
import com.remotedesktop.client.media.AnnexBParser
import com.remotedesktop.client.media.MediaFeedbackListener
import com.remotedesktop.client.media.MediaPipeline
import com.remotedesktop.client.media.OutputPollResult
import com.remotedesktop.client.media.VideoCodecAdapter
import com.remotedesktop.client.media.VideoCodecFactory
import com.remotedesktop.client.ui.AndroidClipboardBridge
import com.remotedesktop.client.ui.LeftQuickShortcutEdgeAndRail
import com.remotedesktop.client.ui.QuickShortcutDefaults
import com.remotedesktop.client.ui.SafeEdgeInsets
import com.remotedesktop.client.ui.theme.AppTheme
import com.remotedesktop.client.ui.theme.ThemeMode
import io.mockk.every
import io.mockk.mockk
import io.mockk.verify
import java.nio.ByteBuffer
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicLong
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.advanceUntilIdle
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows
import org.robolectric.annotation.Config
import uniffi.core_client_ffi.FfiAuthRejectCode
import uniffi.core_client_ffi.FfiIdrReason
import uniffi.core_client_ffi.FfiMouseButton
import uniffi.core_client_ffi.FfiOnlineHost
import uniffi.core_client_ffi.FfiPairedHost
import uniffi.core_client_ffi.FfiPairingBundle
import uniffi.core_client_ffi.FfiRelayConfig
import uniffi.core_client_ffi.FfiSessionState
import uniffi.core_client_ffi.FfiTouchPhase
import uniffi.core_client_ffi.FfiTouchPoint
import uniffi.core_client_ffi.FfiTransportMode
import uniffi.core_client_ffi.FfiVideoCodec
import uniffi.core_client_ffi.FfiVideoConfig
import uniffi.core_client_ffi.FfiVideoFrame
import uniffi.core_client_ffi.SessionControllerInterface

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], qualifiers = "w891dp-h411dp-xxhdpi")
class V100DaybreakAuditFixesTest {

    @get:Rule
    val composeRule = createComposeRule()

    private class RecordingFeedback : MediaFeedbackListener {
        val idrRequests = CopyOnWriteArrayList<FfiIdrReason>()
        override fun requestIdr(reason: FfiIdrReason) {
            idrRequests.add(reason)
        }
        override fun sendMediaAck(lastDecodedSeq: UInt, decodeMs: UShort, recvQueueDepth: UShort) = Unit
    }

    private class RecordingCodecAdapter(
        private val capacityBytes: Int = 4096,
        private val dequeueOutputBehavior: (callIndex: Int) -> OutputPollResult = { OutputPollResult.TryAgain },
    ) : VideoCodecAdapter {
        private val inputBuf = ByteBuffer.allocate(capacityBytes)
        private val dequeueOutCalls = AtomicInteger(0)
        val queuedFrames = CopyOnWriteArrayList<Pair<Int, ByteArray>>()
        val renderedOutputs = CopyOnWriteArrayList<Pair<Int, Boolean>>()
        @Volatile
        var released = false

        override fun dequeueInputBuffer(timeoutUs: Long): Int = 0
        override fun getInputBuffer(index: Int): ByteBuffer = inputBuf
        override fun queueInputBuffer(
            index: Int,
            offset: Int,
            size: Int,
            presentationTimeUs: Long,
            flags: Int,
        ) {
            val copy = ByteArray(size)
            val dup = inputBuf.duplicate()
            dup.position(offset)
            dup.get(copy, 0, size)
            queuedFrames.add(flags to copy)
        }

        override fun dequeueOutputBuffer(timeoutUs: Long): OutputPollResult =
            dequeueOutputBehavior(dequeueOutCalls.getAndIncrement())

        override fun releaseOutputBuffer(index: Int, render: Boolean) {
            renderedOutputs.add(index to render)
        }

        override fun stopAndRelease() {
            released = true
        }
    }

    private class RecordingTouchDispatcher : TouchInputDispatcher {
        val touchBatches = CopyOnWriteArrayList<List<FfiTouchPoint>>()
        override fun sendMouseMoveRel(dx: Int, dy: Int) = Unit
        override fun sendMouseMoveAbs(x: UShort, y: UShort) = Unit
        override fun sendMouseButton(button: FfiMouseButton, pressed: Boolean) = Unit
        override fun sendMouseWheel(dx: Short, dy: Short) = Unit
        override fun sendTouchEvent(points: List<FfiTouchPoint>) {
            touchBatches.add(points)
        }
        override fun onLocalCursorDelta(dxNorm: Float, dyNorm: Float) = Unit
        override fun onLocalCursorAbs(normX: Float, normY: Float) = Unit
        override fun getLocalCursorNormalized(): Pair<Float, Float> = 0.5f to 0.5f
        override fun onViewportTransformChanged(transform: ViewportTransform) = Unit
        override fun onTouchFeedback(event: TouchFeedbackEvent) = Unit
    }

    private fun waitUntil(timeoutMs: Long = 2_000L, condition: () -> Boolean) {
        val deadline = System.currentTimeMillis() + timeoutMs
        while (System.currentTimeMillis() < deadline) {
            if (condition()) return
            Thread.sleep(10)
        }
        assertTrue("Condition timed out after ${timeoutMs}ms", condition())
    }

    private fun mockHolderWithSurface(): SurfaceHolder {
        val surface = mockk<Surface>(relaxed = true)
        val holder = mockk<SurfaceHolder>(relaxed = true)
        every { holder.surface } returns surface
        return holder
    }

    @Test
    fun `MediaPipeline recovers from post-first-frame wedged codec and survives oversized frame safely`() {
        val nowMs = AtomicLong(1_000L)
        val feedback = RecordingFeedback()
        val adapters = CopyOnWriteArrayList<RecordingCodecAdapter>()
        val createdCount = AtomicInteger(0)
        val wedged = AtomicBoolean(false)

        val pipeline = MediaPipeline(
            feedback = feedback,
            codecFactory = VideoCodecFactory { _, _ ->
                val idx = createdCount.getAndIncrement()
                val renderedInitial = AtomicBoolean(false)
                RecordingCodecAdapter(
                    capacityBytes = 64,
                    dequeueOutputBehavior = {
                        if (idx == 0) {
                            if (!wedged.get() && renderedInitial.compareAndSet(false, true)) {
                                OutputPollResult.FrameReady(index = 1, size = 64)
                            } else {
                                OutputPollResult.TryAgain
                            }
                        } else if (renderedInitial.compareAndSet(false, true)) {
                            OutputPollResult.FrameReady(index = 2, size = 64)
                        } else {
                            OutputPollResult.TryAgain
                        }
                    },
                ).also { adapters.add(it) }
            },
            surfaceValidator = { true },
            clockMs = { nowMs.get() },
            outputDrainWindowMs = 50L,
        )

        try {
            val holder = mockHolderWithSurface()
            val cfg = FfiVideoConfig(FfiVideoCodec.H264, 1920u, 1080u, 60u, ByteArray(0))
            val idrPayload = byteArrayOf(0, 0, 0, 1, 0x65, 1, 2, 3)
            val pPayload = byteArrayOf(0, 0, 0, 1, 0x41, 4, 5, 6)
            val oversizedP = ByteArray(128) { 0x41 }.apply {
                this[0] = 0; this[1] = 0; this[2] = 0; this[3] = 1
            }

            pipeline.surfaceCreated(holder)
            pipeline.setSessionConnected(true)
            pipeline.onVideoConfig(cfg)

            // Render first IDR so hasRenderedFrame = true (post-first-frame steady state)
            pipeline.onVideoFrame(FfiVideoFrame(1u, 100uL, true, idrPayload))
            waitUntil { pipeline.firstFrameRenderedFlow.value }
            assertFalse(adapters[0].released)

            // Simulate post-first-frame hardware stall: >= 3 P-frames absorbed with zero outputs
            wedged.set(true)
            nowMs.set(1_050L)
            pipeline.onVideoFrame(FfiVideoFrame(2u, 200uL, false, pPayload))
            pipeline.onVideoFrame(FfiVideoFrame(3u, 216uL, false, pPayload))
            pipeline.onVideoFrame(FfiVideoFrame(4u, 233uL, false, pPayload))
            waitUntil { adapters[0].queuedFrames.size == 4 }

            // Advance past outputDrainWindowMs (50ms) -> post-first-frame wedged recovery MUST release adapter 0 & request RECOVERY IDR!
            nowMs.set(1_120L)
            waitUntil { adapters[0].released && feedback.idrRequests.contains(FfiIdrReason.RECOVERY) }

            // Advance past 1500ms stall indicator threshold while waiting for recovery IDR -> renderStalledFlow turns true
            nowMs.set(2_600L)
            waitUntil { pipeline.renderStalledFlow.value }

            // Fresh recovery IDR arrives -> spins up adapter 1, renders output 2, clears renderStalledFlow!
            pipeline.onVideoFrame(FfiVideoFrame(5u, 300uL, true, idrPayload))
            waitUntil { adapters.size == 2 && adapters[1].renderedOutputs.contains(2 to true) && !pipeline.renderStalledFlow.value }

            // Oversized frame exceeding 64-byte MediaCodec input ByteBuffer must return empty buffer (size=0),
            // drop the payload cleanly (zero release/crash loop), and decode subsequent normal IDR on adapter 1!
            pipeline.onVideoFrame(FfiVideoFrame(6u, 350uL, false, oversizedP))
            Thread.sleep(40)
            assertFalse("Oversized frame must drop safely without throwing or releasing healthy codec", adapters[1].released)
            assertEquals(1, adapters[1].queuedFrames.count { it.second.isNotEmpty() })
            assertTrue("Dequeued input buffer must be returned cleanly with size=0", adapters[1].queuedFrames.any { it.second.isEmpty() })

            pipeline.onVideoFrame(FfiVideoFrame(7u, 400uL, true, idrPayload))
            waitUntil { adapters[1].queuedFrames.count { it.second.isNotEmpty() } == 2 }
            assertEquals(2, adapters.size)
        } finally {
            pipeline.stop()
        }
    }

    @Test
    fun `MediaPipeline never destroys healthy 1-frame-pipelined decoder on static desktop pause`() {
        val nowMs = AtomicLong(1_000L)
        val feedback = RecordingFeedback()
        val adapters = CopyOnWriteArrayList<RecordingCodecAdapter>()
        val renderedFirst = AtomicBoolean(false)

        // Simulate a healthy HW decoder that renders the initial IDR and holds 1 subsequent P-frame
        // in its internal 1-frame pipeline while the desktop pauses statically.
        val pipeline = MediaPipeline(
            feedback = feedback,
            codecFactory = VideoCodecFactory { _, _ ->
                RecordingCodecAdapter(
                    capacityBytes = 512,
                    dequeueOutputBehavior = {
                        if (renderedFirst.compareAndSet(false, true)) {
                            OutputPollResult.FrameReady(index = 1, size = 64)
                        } else {
                            OutputPollResult.TryAgain
                        }
                    },
                ).also { adapters.add(it) }
            },
            surfaceValidator = { true },
            clockMs = { nowMs.get() },
            outputDrainWindowMs = 50L,
        )

        try {
            val holder = mockHolderWithSurface()
            val cfg = FfiVideoConfig(FfiVideoCodec.H264, 1728u, 1080u, 60u, ByteArray(0))
            val idrPayload = byteArrayOf(0, 0, 0, 1, 0x65, 1, 2, 3)
            val pPayload = byteArrayOf(0, 0, 0, 1, 0x41, 4, 5, 6)

            pipeline.surfaceCreated(holder)
            pipeline.setSessionConnected(true)
            pipeline.onVideoConfig(cfg)

            // 1. Initial IDR renders cleanly -> hasRenderedFrame = true
            pipeline.onVideoFrame(FfiVideoFrame(1u, 100uL, true, idrPayload))
            waitUntil { pipeline.firstFrameRenderedFlow.value && adapters[0].renderedOutputs.isNotEmpty() }

            // 2. Single P-frame rests in the 1-frame pipeline on a static desktop for 3 seconds:
            //    must NEVER release codec or trigger a RECOVERY IDR storm!
            nowMs.set(1_050L)
            pipeline.onVideoFrame(FfiVideoFrame(2u, 200uL, false, pPayload))
            waitUntil { adapters[0].queuedFrames.size == 2 }
            nowMs.set(4_200L)
            Thread.sleep(150)
            assertFalse("Healthy 1-frame-pipelined decoder must NOT be destroyed on static pause", adapters[0].released)
            assertTrue("Static desktop must NOT trigger RECOVERY IDR storm", feedback.idrRequests.isEmpty())
            assertEquals(1, adapters.size)
        } finally {
            pipeline.stop()
        }
    }

    @Test
    fun `AnnexBParser writeNormalizedFrame zero-copy matches legacy output and guards capacity`() {
        val dst = ByteBuffer.allocate(512)

        // 1) H.264 IDR (stripped 4-byte Annex-B, stripped raw without start code, and inline SPS+PPS)
        val h264Sps = byteArrayOf(0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E)
        val h264Pps = byteArrayOf(0, 0, 0, 1, 0x68, 0xCE.toByte(), 0x3C, 0x80.toByte())
        val h264Extra = h264Sps + h264Pps
        val h264IdrStripped = byteArrayOf(0, 0, 0, 1, 0x65, 0x88.toByte(), 0x01, 0x02)
        val h264IdrRaw = byteArrayOf(0x65, 0x88.toByte(), 0x01, 0x02)
        val h264IdrInline = h264Extra + h264IdrStripped

        for (frame in listOf(h264IdrStripped, h264IdrRaw, h264IdrInline)) {
            val expected = AnnexBParser.prependSpsPpsIfMissing(frame, h264Extra)
            dst.clear()
            val n = AnnexBParser.writeNormalizedFrame(
                frameData = frame,
                codec = FfiVideoCodec.H264,
                isIdr = true,
                cachedSps = h264Sps,
                cachedPps = h264Pps,
                cachedVps = null,
                dst = dst,
            )
            assertEquals(expected.size, n)
            dst.flip()
            val actual = ByteArray(n)
            dst.get(actual)
            assertArrayEquals(expected, actual)
        }

        // 2) H.264 P-frame (with start code and raw without start code)
        val pWithCode = byteArrayOf(0, 0, 0, 1, 0x41, 0x11, 0x22)
        val pRaw = byteArrayOf(0x41, 0x11, 0x22)
        for (pFrame in listOf(pWithCode, pRaw)) {
            val expectedP = if (AnnexBParser.hasStartCode(pFrame)) pFrame else byteArrayOf(0, 0, 0, 1) + pFrame
            dst.clear()
            val n = AnnexBParser.writeNormalizedFrame(
                frameData = pFrame,
                codec = FfiVideoCodec.H264,
                isIdr = false,
                cachedSps = h264Sps,
                cachedPps = h264Pps,
                cachedVps = null,
                dst = dst,
            )
            assertEquals(expectedP.size, n)
            dst.flip()
            val actual = ByteArray(n)
            dst.get(actual)
            assertArrayEquals(expectedP, actual)
        }

        // 3) HEVC IDR (stripped + raw + inline VPS/SPS/PPS)
        val hevcVps = byteArrayOf(0, 0, 0, 1, 0x40, 0x01, 0xAA.toByte(), 0xBB.toByte())
        val hevcSps = byteArrayOf(0, 0, 0, 1, 0x42, 0x01, 0xCC.toByte(), 0xDD.toByte())
        val hevcPps = byteArrayOf(0, 0, 0, 1, 0x44, 0x01, 0xEE.toByte())
        val hevcParams = hevcVps + hevcSps + hevcPps
        val hevcIdrStripped = byteArrayOf(0, 0, 0, 1, 0x26, 0x01, 0x99.toByte(), 0x88.toByte())
        val hevcIdrRaw = byteArrayOf(0x26, 0x01, 0x99.toByte(), 0x88.toByte())
        val hevcIdrInline = hevcParams + hevcIdrStripped

        for (frame in listOf(hevcIdrStripped, hevcIdrRaw, hevcIdrInline)) {
            val expected = AnnexBParser.prependHevcParamsIfMissing(frame, hevcParams)
            dst.clear()
            val n = AnnexBParser.writeNormalizedFrame(
                frameData = frame,
                codec = FfiVideoCodec.HEVC,
                isIdr = true,
                cachedSps = hevcSps,
                cachedPps = hevcPps,
                cachedVps = hevcVps,
                dst = dst,
            )
            assertEquals(expected.size, n)
            dst.flip()
            val actual = ByteArray(n)
            dst.get(actual)
            assertArrayEquals(expected, actual)
        }

        // 4) Small capacity returns -1 safely without throwing
        val tiny = ByteBuffer.allocate(8)
        assertEquals(
            -1,
            AnnexBParser.writeNormalizedFrame(
                frameData = h264IdrStripped,
                codec = FfiVideoCodec.H264,
                isIdr = true,
                cachedSps = h264Sps,
                cachedPps = h264Pps,
                cachedVps = null,
                dst = tiny,
            ),
        )
    }

    @Test
    fun `TouchEngine DIRECT_TOUCH zoomEnabled unlocks 1-finger follow-up, guards disable mid-pinch, cancels orphaned UP pointers, and ignores actionIndex ge 10`() {
        val dispatcher = RecordingTouchDispatcher()
        val engine = TouchEngine(
            dispatcher = dispatcher,
            initialTransform = ViewportTransform(2400f, 1080f, 1920f, 1080f),
            touchSlopPx = 24f,
            density = 3f,
        )
        engine.setInputMode(InputMode.DIRECT_TOUCH)
        engine.setZoomEnabled(true)

        // 1) Pinch then lift 1 finger (POINTER_UP) -> exit pinch zoom cleanly, suppress remaining move until UP,
        // and subsequent single-finger tap MUST work!
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 100L, listOf(PointerSample(0, 800f, 540f))))
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_DOWN,
                1,
                110L,
                listOf(PointerSample(0, 800f, 540f), PointerSample(1, 1000f, 540f)),
            ),
        )
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.MOVE,
                0,
                126L,
                listOf(PointerSample(0, 700f, 540f), PointerSample(1, 1100f, 540f)),
            ),
        )
        assertTrue(engine.viewportTransform.scale > 1.1f)
        dispatcher.touchBatches.clear()

        // Lift finger 1 while finger 0 stays down -> remaining single finger move suppressed until final UP
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_UP,
                1,
                140L,
                listOf(PointerSample(0, 700f, 540f), PointerSample(1, 1100f, 540f)),
            ),
        )
        engine.onTouchFrame(TouchFrame(TouchActionType.MOVE, 0, 150L, listOf(PointerSample(0, 720f, 540f))))
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 160L, listOf(PointerSample(0, 720f, 540f))))
        assertTrue("Suppressed residual single-finger move/up after pinch must NOT leak touch", dispatcher.touchBatches.isEmpty())

        // Follow-up single-finger tap MUST NOT be stranded!
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 200L, listOf(PointerSample(0, 1200f, 540f))))
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 220L, listOf(PointerSample(0, 1200f, 540f))))
        assertEquals(2, dispatcher.touchBatches.size)
        assertEquals(FfiTouchPhase.DOWN, dispatcher.touchBatches[0][0].phase)
        assertEquals(FfiTouchPhase.UP, dispatcher.touchBatches[1][0].phase)

        // 2) Disabling zoomEnabled mid-pinch ignores remaining moves until UP (zero spurious DOWN)
        dispatcher.touchBatches.clear()
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 300L, listOf(PointerSample(0, 900f, 540f))))
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_DOWN,
                1,
                310L,
                listOf(PointerSample(0, 900f, 540f), PointerSample(1, 1100f, 540f)),
            ),
        )
        dispatcher.touchBatches.clear() // ignore initial finger-0 DOWN + pinch CANCEL
        engine.setZoomEnabled(false)
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.MOVE,
                0,
                326L,
                listOf(PointerSample(0, 910f, 540f), PointerSample(1, 1120f, 540f)),
            ),
        )
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 340L, listOf(PointerSample(0, 910f, 540f))))
        assertTrue("No spurious DOWN/MOVE allowed after setZoomEnabled(false) mid-pinch", dispatcher.touchBatches.isEmpty())

        // 3) UP emits CANCEL for any orphaned active pointers missing from final pointer list
        dispatcher.touchBatches.clear()
        engine.onTouchFrame(TouchFrame(TouchActionType.DOWN, 0, 400L, listOf(PointerSample(10, 500f, 400f))))
        engine.onTouchFrame(
            TouchFrame(
                TouchActionType.POINTER_DOWN,
                1,
                410L,
                listOf(PointerSample(10, 500f, 400f), PointerSample(11, 700f, 400f)),
            ),
        )
        // Abrupt ACTION_UP reporting only pointer 10 -> orphaned pointer 11 must receive CANCEL!
        dispatcher.touchBatches.clear()
        engine.onTouchFrame(TouchFrame(TouchActionType.UP, 0, 420L, listOf(PointerSample(10, 500f, 400f))))
        assertEquals(1, dispatcher.touchBatches.size)
        val upBatch = dispatcher.touchBatches[0]
        assertTrue(upBatch.any { it.id == 10u && it.phase == FfiTouchPhase.UP })
        assertTrue(upBatch.any { it.id == 11u && it.phase == FfiTouchPhase.CANCEL })

        // 4) actionIndex >= 10 (11th pointer) via onAndroidMotionEvent must NOT cancel active pointers 0..9
        dispatcher.touchBatches.clear()
        val downProps = arrayOf(MotionEvent.PointerProperties().apply { id = 0; toolType = MotionEvent.TOOL_TYPE_FINGER })
        val downCoords = arrayOf(MotionEvent.PointerCoords().apply { x = 600f; y = 400f })
        val evDown = MotionEvent.obtain(500L, 500L, MotionEvent.ACTION_DOWN, 1, downProps, downCoords, 0, 0, 1f, 1f, 0, 0, 0, 0)
        engine.onAndroidMotionEvent(evDown)
        evDown.recycle()

        val elevenProps = Array(11) { idx -> MotionEvent.PointerProperties().apply { id = idx; toolType = MotionEvent.TOOL_TYPE_FINGER } }
        val elevenCoords = Array(11) { idx -> MotionEvent.PointerCoords().apply { x = 500f + idx * 40f; y = 400f } }
        val pDown10Action = MotionEvent.ACTION_POINTER_DOWN or (10 shl MotionEvent.ACTION_POINTER_INDEX_SHIFT)
        val evExtra = MotionEvent.obtain(500L, 510L, pDown10Action, 11, elevenProps, elevenCoords, 0, 0, 1f, 1f, 0, 0, 0, 0)
        dispatcher.touchBatches.clear()
        assertTrue(engine.onAndroidMotionEvent(evExtra))
        evExtra.recycle()
        assertTrue("11th pointer ACTION_POINTER_DOWN (actionIndex=10) must be ignored without cancelling active fingers", dispatcher.touchBatches.isEmpty())
    }

    @Test
    fun `LeftQuickRailHandle hides when leftMouseTriggersVisible is true`() {
        var leftMouseTriggersVisible by mutableStateOf(false)

        composeRule.setContent {
            AppTheme(themeMode = ThemeMode.DARK, useMonet = false, enableFloatingBottomBar = false) {
                Box(modifier = Modifier.size(891.dp, 411.dp)) {
                    LeftQuickShortcutEdgeAndRail(
                        expanded = false,
                        items = QuickShortcutDefaults.builtInItems,
                        safeInsets = SafeEdgeInsets(),
                        topHandleOffsetDp = 120.dp,
                        leftMouseTriggersVisible = leftMouseTriggersVisible,
                        onExpandedChange = {},
                        onFireShortcut = {},
                        onLockHost = {},
                        onRestartHost = {},
                        onShutdownHost = {},
                        onUpdateItems = {},
                    )
                }
            }
        }

        composeRule.onNodeWithTag("LeftQuickRailHandle").assertIsDisplayed()

        leftMouseTriggersVisible = true
        composeRule.waitForIdle()
        assertTrue(
            "LeftQuickRailHandle must hide when left mouse triggers are shown",
            composeRule.onAllNodesWithTag("LeftQuickRailHandle").fetchSemanticsNodes().isEmpty(),
        )

        leftMouseTriggersVisible = false
        composeRule.waitForIdle()
        composeRule.onNodeWithTag("LeftQuickRailHandle").assertIsDisplayed()
    }

    @OptIn(ExperimentalCoroutinesApi::class)
    @Test
    fun `RustBridge ignores stale AuthRejected after disconnect and ClipboardBridge skips hash commit on failed send`() = runTest {
        val dispatcher = StandardTestDispatcher(testScheduler)
        val controller = mockk<SessionControllerInterface>(relaxed = true)
        val relayCfg = FfiRelayConfig("wss://10.0.2.2:9443/v1/connect", null, "tok", null, false, null)
        val onlineHost = FfiOnlineHost(
            roomId = "room-alpha",
            hostName = "AlphaPC",
            hostIdPubHex = "aa".repeat(32),
            width = 1920u,
            height = 1080u,
            fps = 60u,
            inSession = false,
            activeClientName = null,
            onlineSinceMs = 1000uL,
            locked = false,
            screenState = uniffi.core_client_ffi.FfiHostScreenState.ACTIVE,
            platform = "windows",
        )
        val pairedAlpha = FfiPairedHost("room-alpha", ByteArray(32), relayCfg, 1000uL)

        every { controller.deviceId() } returns "dev-race"
        every { controller.listPairedHosts() } returns listOf(pairedAlpha)
        every { controller.transportMode() } returns FfiTransportMode.AUTO
        every { controller.state() } returns FfiSessionState.Disconnected
        every { controller.saveRelayConfigUri("rp-cfg://v1/relay") } returns relayCfg
        every { controller.discoverOnlineHosts(relayCfg) } returns listOf(onlineHost)
        every { controller.connectOnlineHost(any(), any(), any(), any(), any()) } returns pairedAlpha

        val parser = object : UriParser {
            override fun parseRelayConfig(uri: String): FfiRelayConfig = relayCfg
            override fun parsePairingBundle(uri: String): FfiPairingBundle = error("unused")
            override fun parseTransportMode(raw: Int): FfiTransportMode = FfiTransportMode.AUTO
        }

        val bridge = RustBridge(
            controllerFactory = SessionControllerFactory { _, _ -> controller },
            uriParser = parser,
            ioDispatcher = dispatcher,
        )
        bridge.initialize("/tmp/test-dir")
        bridge.saveRelayConfigUri("rp-cfg://v1/relay")
        advanceUntilIdle()

        // Connect to onlineHost, advance so lastAutoEnrollHost & sessionOpGen settle,
        // then fire AuthRejected BEFORE disconnect() executes on ioDispatcher!
        bridge.connectOnlineHost(onlineHost)
        advanceUntilIdle()
        verify(exactly = 1) { controller.connectOnlineHost(any(), "room-alpha", any(), any(), forceEnroll = false) }

        bridge.listener.onStateChanged(FfiSessionState.AuthRejected(FfiAuthRejectCode.UNKNOWN_DEVICE, "needs enroll"))
        bridge.disconnect()
        advanceUntilIdle()

        verify(exactly = 0) { controller.connectOnlineHost(any(), any(), any(), any(), forceEnroll = true) }
        bridge.close()
        advanceUntilIdle()

        // Clipboard bridge does not commit hash when send fails, allowing retry on restore
        val ctx = ApplicationProvider.getApplicationContext<Context>()
        val cm = ctx.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        cm.setPrimaryClip(ClipData.newPlainText("test", "hello-v100"))
        var allowSend = false
        val sentPayloads = mutableListOf<String>()
        val clipBridge = AndroidClipboardBridge(
            context = ctx,
            canSend = { true },
            sendClipboardChecked = { _, text ->
                if (!allowSend) false else {
                    sentPayloads.add(text)
                    true
                }
            },
        )
        assertFalse(clipBridge.pushLocalClipboardIfChanged())
        assertTrue(sentPayloads.isEmpty())

        allowSend = true
        assertTrue(clipBridge.pushLocalClipboardIfChanged())
        assertEquals(listOf("hello-v100"), sentPayloads)
        Shadows.shadowOf(Looper.getMainLooper()).idle()
    }
}
