package com.remotedesktop.client.bridge

import com.remotedesktop.client.ui.RemoteDisplayInfo
import io.mockk.every
import io.mockk.mockk
import io.mockk.verify
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.advanceUntilIdle
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicReference
import uniffi.core_client_ffi.FfiDisplayConfig
import uniffi.core_client_ffi.FfiException
import uniffi.core_client_ffi.FfiIdrReason
import uniffi.core_client_ffi.FfiMonitorInfo
import uniffi.core_client_ffi.FfiMonitorList
import uniffi.core_client_ffi.FfiMouseButton
import uniffi.core_client_ffi.FfiPairedHost
import uniffi.core_client_ffi.FfiPairingBundle
import uniffi.core_client_ffi.FfiRelayConfig
import uniffi.core_client_ffi.FfiSessionState
import uniffi.core_client_ffi.FfiSessionStats
import uniffi.core_client_ffi.FfiTransportKind
import uniffi.core_client_ffi.FfiTransportMode
import uniffi.core_client_ffi.FfiVideoCodec
import uniffi.core_client_ffi.FfiVideoConfig
import uniffi.core_client_ffi.FfiVideoFrame
import uniffi.core_client_ffi.SessionControllerInterface

@OptIn(ExperimentalCoroutinesApi::class)
class RustBridgeTest {

    private interface CloseableController : SessionControllerInterface, AutoCloseable

    @Test
    fun `initializes off main thread and auto-pairs plus connects on rp-pair deep link`() = runTest {
        val dispatcher = StandardTestDispatcher(testScheduler)
        val controller = mockk<CloseableController>(relaxed = true)
        val relayCfg = FfiRelayConfig("wss://10.0.2.2:9443/v1/connect", "10.0.2.2:9444", "tok", null, false)
        val bundle = FfiPairingBundle("room-123", "ABC123", ByteArray(32), relayCfg)
        val pairedHost = FfiPairedHost("room-123", ByteArray(32), relayCfg, 1000uL)

        every { controller.deviceId() } returns "deadbeefcafebabe"
        every { controller.listPairedHosts() } returns emptyList() andThen listOf(pairedHost)
        every { controller.transportMode() } returns FfiTransportMode.AUTO
        every { controller.state() } returns FfiSessionState.Disconnected
        every { controller.pairWithBundle("rp-pair://v1/test", any()) } returns pairedHost

        val parser = object : UriParser {
            override fun parseRelayConfig(uri: String): FfiRelayConfig = relayCfg
            override fun parsePairingBundle(uri: String): FfiPairingBundle = bundle
            override fun parseTransportMode(raw: Int): FfiTransportMode = FfiTransportMode.AUTO
        }

        val bridge = RustBridge(
            controllerFactory = SessionControllerFactory { _, _ -> controller },
            uriParser = parser,
            ioDispatcher = dispatcher,
        )

        bridge.handleDeepLink("rp-pair://v1/test", deviceName = "PixelTest")
        bridge.initialize("/tmp/test-dir")
        advanceUntilIdle()

        assertEquals("deadbeefcafebabe", bridge.deviceId.value)
        assertEquals(listOf(pairedHost), bridge.pairedHosts.value)
        verify(exactly = 1) { controller.setCapabilities(any()) }
        verify(exactly = 1) { controller.pairWithBundle("rp-pair://v1/test", "PixelTest") }
        verify(exactly = 1) { controller.connect("room-123") }

        bridge.close()
        advanceUntilIdle()
        verify(atLeast = 1) { controller.disconnect() }
        verify(exactly = 1) { controller.close() }
    }

    @Test
    fun `rp-cfg deep link populates importedRelayConfig and listener exceptions never escape`() = runTest {
        val dispatcher = StandardTestDispatcher(testScheduler)
        val controller = mockk<CloseableController>(relaxed = true)
        val relayCfg = FfiRelayConfig("wss://relay.example/v1/connect", null, "tok2", null, false)

        every { controller.deviceId() } returns "0123456789abcdef"
        every { controller.listPairedHosts() } returns emptyList()
        every { controller.transportMode() } returns FfiTransportMode.FORCE_WSS
        every { controller.state() } returns FfiSessionState.Disconnected

        val parser = object : UriParser {
            override fun parseRelayConfig(uri: String): FfiRelayConfig {
                if (uri == "rp-cfg://v1/good") return relayCfg
                throw FfiException.InvalidUri("bad uri")
            }

            override fun parsePairingBundle(uri: String): FfiPairingBundle =
                throw FfiException.InvalidUri("unused")

            override fun parseTransportMode(raw: Int): FfiTransportMode = FfiTransportMode.AUTO
        }

        val bridge = RustBridge(
            controllerFactory = SessionControllerFactory { _, _ -> controller },
            uriParser = parser,
            ioDispatcher = dispatcher,
        )

        // Throwing sink must never unwind out of SessionListener callbacks
        bridge.attachVideoSink(object : VideoEventSink {
            override fun onVideoConfig(config: FfiVideoConfig) {
                throw RuntimeException("boom config")
            }

            override fun onVideoFrame(frame: FfiVideoFrame) {
                throw RuntimeException("boom frame")
            }
        })

        bridge.initialize("/tmp/test-dir")
        advanceUntilIdle()

        bridge.handleDeepLink("rp-cfg://v1/good")
        advanceUntilIdle()
        assertEquals(relayCfg, bridge.importedRelayConfig.value)
        assertNull(bridge.lastError.value)

        bridge.listener.onStateChanged(FfiSessionState.Connected(FfiTransportKind.WSS))
        assertEquals(FfiSessionState.Connected(FfiTransportKind.WSS), bridge.sessionState.value)

        bridge.listener.onVideoConfig(FfiVideoConfig(FfiVideoCodec.H264, 1920u, 1080u, 60u, ByteArray(0)))
        bridge.listener.onVideoFrame(FfiVideoFrame(1u, 1000uL, true, byteArrayOf(0, 0, 0, 1, 0x65)))

        bridge.close()
    }

    @Test
    fun `pairWithCode, transport mode parsing, touch cap, and empty unicode guard work off UI thread`() = runTest {
        val dispatcher = StandardTestDispatcher(testScheduler)
        val controller = mockk<CloseableController>(relaxed = true)
        val relayCfg = FfiRelayConfig("wss://10.0.2.2:9443/v1/connect", null, "tok3", null, true)
        val pairedHost = FfiPairedHost("room-99", ByteArray(32), relayCfg, 2000uL)

        every { controller.deviceId() } returns "abcdef0123456789"
        every { controller.listPairedHosts() } returns emptyList() andThen listOf(pairedHost)
        every { controller.transportMode() } returns FfiTransportMode.AUTO andThen FfiTransportMode.FORCE_QUIC
        every { controller.state() } returns FfiSessionState.Disconnected
        every { controller.pairWithCode(relayCfg, "room-99", "CODE99", null, "Phone") } returns pairedHost

        val parser = object : UriParser {
            override fun parseRelayConfig(uri: String): FfiRelayConfig = relayCfg
            override fun parsePairingBundle(uri: String): FfiPairingBundle =
                throw FfiException.InvalidUri("unused")

            override fun parseTransportMode(raw: Int): FfiTransportMode =
                if (raw == 2) FfiTransportMode.FORCE_QUIC else FfiTransportMode.AUTO
        }

        val bridge = RustBridge(
            controllerFactory = SessionControllerFactory { _, _ -> controller },
            uriParser = parser,
            ioDispatcher = dispatcher,
        )
        bridge.initialize("/tmp/test-dir")
        advanceUntilIdle()

        bridge.pairWithCodeAndConnect(relayCfg, " room-99 ", " CODE99 ", "Phone")
        bridge.setTransportModeRaw(2)
        bridge.sendUnicodeText("")
        bridge.sendUnicodeText("中文")
        val twelvePts = (0 until 12).map {
            uniffi.core_client_ffi.FfiTouchPoint(
                id = it.toUInt(),
                phase = uniffi.core_client_ffi.FfiTouchPhase.MOVE,
                x = 100u,
                y = 200u,
            )
        }
        bridge.sendTouchEvent(twelvePts)
        advanceUntilIdle()

        verify(exactly = 1) { controller.pairWithCode(relayCfg, "room-99", "CODE99", null, "Phone") }
        verify(exactly = 1) { controller.connect("room-99") }
        verify(exactly = 1) { controller.setTransportMode(FfiTransportMode.FORCE_QUIC) }
        verify(exactly = 0) { controller.sendUnicodeText("") }
        verify(exactly = 1) { controller.sendUnicodeText("中文") }
        verify(exactly = 1) { controller.sendTouchEvent(match { it.size == 10 }) }

        bridge.close()
    }

    @Test
    fun `close concurrent with initialize cleans up newly created controller without leaking`() {
        val controller = mockk<CloseableController>(relaxed = true)
        every { controller.deviceId() } returns "race-device"
        every { controller.listPairedHosts() } returns emptyList()
        every { controller.transportMode() } returns FfiTransportMode.AUTO
        every { controller.state() } returns FfiSessionState.Disconnected

        val enterCreate = CountDownLatch(1)
        val allowCreateReturn = CountDownLatch(1)
        val cleanupDone = CountDownLatch(1)
        every { controller.close() } answers { cleanupDone.countDown() }

        val cleanupExecutor = Executors.newSingleThreadExecutor { r ->
            Thread(r, "test-cleanup").apply { isDaemon = true }
        }
        try {
            val bridge = RustBridge(
                controllerFactory = SessionControllerFactory { _, _ ->
                    enterCreate.countDown()
                    allowCreateReturn.await(3, TimeUnit.SECONDS)
                    controller
                },
                uriParser = DefaultUriParser,
                ioDispatcher = kotlinx.coroutines.Dispatchers.IO,
                cleanupExecutor = cleanupExecutor,
            )

            bridge.initialize("/tmp/test-race")
            assertTrue("initialize did not enter factory", enterCreate.await(3, TimeUnit.SECONDS))

            // Close while controllerFactory.create is still in-flight
            bridge.close()
            allowCreateReturn.countDown()

            assertTrue("newly created controller was not cleaned up", cleanupDone.await(3, TimeUnit.SECONDS))
            verify(exactly = 1) { controller.disconnect() }
            verify(exactly = 1) { controller.close() }
        } finally {
            cleanupExecutor.shutdownNow()
        }
    }

    @Test
    fun `close returns immediately without blocking caller thread on slow disconnect`() {
        val controller = mockk<CloseableController>(relaxed = true)
        val initDone = CountDownLatch(1)
        every { controller.deviceId() } returns "slow-close"
        every { controller.listPairedHosts() } returns emptyList()
        every { controller.transportMode() } returns FfiTransportMode.AUTO
        every { controller.state() } answers {
            initDone.countDown()
            FfiSessionState.Disconnected
        }

        val releaseDisconnect = CountDownLatch(1)
        val disconnectThread = AtomicReference<String>()
        val cleanupDone = CountDownLatch(1)

        every { controller.disconnect() } answers {
            disconnectThread.set(Thread.currentThread().name)
            releaseDisconnect.await(3, TimeUnit.SECONDS)
        }
        every { controller.close() } answers {
            cleanupDone.countDown()
        }

        val bridge = RustBridge(
            controllerFactory = SessionControllerFactory { _, _ -> controller },
            uriParser = DefaultUriParser,
            ioDispatcher = kotlinx.coroutines.Dispatchers.IO,
        )

        bridge.initialize("/tmp/test-nonblocking-close")
        assertTrue("initialize did not finish", initDone.await(3, TimeUnit.SECONDS))

        val callerThreadName = Thread.currentThread().name
        val startNs = System.nanoTime()
        bridge.close()
        val closeElapsedMs = (System.nanoTime() - startNs) / 1_000_000L

        assertTrue("close() blocked caller thread for ${closeElapsedMs}ms", closeElapsedMs < 150L)

        releaseDisconnect.countDown()
        assertTrue("background cleanup did not complete", cleanupDone.await(3, TimeUnit.SECONDS))
        assertTrue(
            "disconnect ran on caller thread '$callerThreadName' instead of cleanup thread",
            disconnectThread.get() != callerThreadName,
        )
        verify(exactly = 1) { controller.disconnect() }
        verify(exactly = 1) { controller.close() }
    }

    @Test
    fun `rp-pair deep link retries transient FfiException and succeeds on 3rd attempt`() = runTest {
        val dispatcher = StandardTestDispatcher(testScheduler)
        val controller = mockk<CloseableController>(relaxed = true)
        val relayCfg = FfiRelayConfig("wss://10.0.2.2:9443/v1/connect", "10.0.2.2:9444", "tok", null, false)
        val bundle = FfiPairingBundle("room-retry", "ABC123", ByteArray(32), relayCfg)
        val pairedHost = FfiPairedHost("room-retry", ByteArray(32), relayCfg, 1000uL)

        every { controller.deviceId() } returns "dev-retry"
        every { controller.listPairedHosts() } returns emptyList() andThen listOf(pairedHost)
        every { controller.transportMode() } returns FfiTransportMode.AUTO
        every { controller.state() } returns FfiSessionState.Disconnected
        every { controller.pairWithBundle("rp-pair://v1/retry", "PixelTest") } throws
            FfiException.Timeout("5s timeout") andThenThrows
            FfiException.PeerDisconnected("host disconnected") andThen
            pairedHost

        val parser = object : UriParser {
            override fun parseRelayConfig(uri: String): FfiRelayConfig = relayCfg
            override fun parsePairingBundle(uri: String): FfiPairingBundle = bundle
            override fun parseTransportMode(raw: Int): FfiTransportMode = FfiTransportMode.AUTO
        }

        val bridge = RustBridge(
            controllerFactory = SessionControllerFactory { _, _ -> controller },
            uriParser = parser,
            ioDispatcher = dispatcher,
        )

        bridge.initialize("/tmp/test-retry")
        advanceUntilIdle()

        bridge.handleDeepLink("rp-pair://v1/retry", deviceName = "PixelTest")
        advanceUntilIdle()

        verify(exactly = 3) { controller.pairWithBundle("rp-pair://v1/retry", "PixelTest") }
        verify(exactly = 1) { controller.connect("room-retry") }
        assertEquals("room-retry", bridge.activeRoomId.value)
        assertNull(bridge.lastError.value)

        bridge.close()
    }

    @Test
    fun `rp-pair deep link fails immediately on fatal FfiException without retrying`() = runTest {
        val dispatcher = StandardTestDispatcher(testScheduler)
        val controller = mockk<CloseableController>(relaxed = true)
        val relayCfg = FfiRelayConfig("wss://10.0.2.2:9443/v1/connect", null, "tok", null, false)
        val bundle = FfiPairingBundle("room-fatal", "ABC123", ByteArray(32), relayCfg)

        every { controller.deviceId() } returns "dev-fatal"
        every { controller.listPairedHosts() } returns emptyList()
        every { controller.transportMode() } returns FfiTransportMode.AUTO
        every { controller.state() } returns FfiSessionState.Disconnected
        every { controller.pairWithBundle("rp-pair://v1/fatal-code", any()) } throws
            FfiException.PairingFailed("bad pairing code")
        every { controller.pairWithBundle("rp-pair://v1/fatal-auth", any()) } throws
            FfiException.RelayAuthRejected("bad relay token")

        val parser = object : UriParser {
            override fun parseRelayConfig(uri: String): FfiRelayConfig = relayCfg
            override fun parsePairingBundle(uri: String): FfiPairingBundle {
                if (uri == "rp-pair://v1/bad-uri") {
                    throw FfiException.InvalidUri("invalid bundle")
                }
                return bundle
            }

            override fun parseTransportMode(raw: Int): FfiTransportMode = FfiTransportMode.AUTO
        }

        val bridge = RustBridge(
            controllerFactory = SessionControllerFactory { _, _ -> controller },
            uriParser = parser,
            ioDispatcher = dispatcher,
        )

        bridge.initialize("/tmp/test-fatal")
        advanceUntilIdle()

        bridge.handleDeepLink("rp-pair://v1/bad-uri")
        advanceUntilIdle()
        verify(exactly = 0) { controller.pairWithBundle("rp-pair://v1/bad-uri", any()) }
        assertTrue(bridge.lastError.value?.contains("invalid bundle") == true)

        bridge.handleDeepLink("rp-pair://v1/fatal-code")
        advanceUntilIdle()
        verify(exactly = 1) { controller.pairWithBundle("rp-pair://v1/fatal-code", any()) }
        assertTrue(bridge.lastError.value?.contains("bad pairing code") == true)

        bridge.handleDeepLink("rp-pair://v1/fatal-auth")
        advanceUntilIdle()
        verify(exactly = 1) { controller.pairWithBundle("rp-pair://v1/fatal-auth", any()) }
        verify(exactly = 0) { controller.connect(any()) }

        bridge.close()
    }

    @Test
    fun `concurrent handleDeepLink calls serialize cleanly`() {
        val controller = mockk<CloseableController>(relaxed = true)
        val relayCfg = FfiRelayConfig("wss://10.0.2.2:9443/v1/connect", null, "tok", null, false)
        val bundle = FfiPairingBundle("room-serial", "ABC123", ByteArray(32), relayCfg)
        val pairedHost = FfiPairedHost("room-serial", ByteArray(32), relayCfg, 1000uL)

        val initDone = CountDownLatch(1)
        val firstEntered = CountDownLatch(1)
        val allowFirstFinish = CountDownLatch(1)
        val bothFinished = CountDownLatch(2)
        val activeCalls = java.util.concurrent.atomic.AtomicInteger(0)
        val maxConcurrent = java.util.concurrent.atomic.AtomicInteger(0)

        every { controller.deviceId() } returns "dev-serial"
        every { controller.listPairedHosts() } returns emptyList()
        every { controller.transportMode() } returns FfiTransportMode.AUTO
        every { controller.state() } answers {
            initDone.countDown()
            FfiSessionState.Disconnected
        }
        every { controller.pairWithBundle(any(), any()) } answers {
            val cur = activeCalls.incrementAndGet()
            maxConcurrent.accumulateAndGet(cur, Math::max)
            val uri = firstArg<String>()
            if (uri == "rp-pair://v1/one") {
                firstEntered.countDown()
                allowFirstFinish.await(3, TimeUnit.SECONDS)
            }
            activeCalls.decrementAndGet()
            pairedHost
        }
        every { controller.connect("room-serial") } answers {
            bothFinished.countDown()
        }

        val parser = object : UriParser {
            override fun parseRelayConfig(uri: String): FfiRelayConfig = relayCfg
            override fun parsePairingBundle(uri: String): FfiPairingBundle = bundle
            override fun parseTransportMode(raw: Int): FfiTransportMode = FfiTransportMode.AUTO
        }

        val bridge = RustBridge(
            controllerFactory = SessionControllerFactory { _, _ -> controller },
            uriParser = parser,
            ioDispatcher = kotlinx.coroutines.Dispatchers.IO,
        )

        try {
            bridge.initialize("/tmp/test-serial")
            assertTrue("initialize did not finish", initDone.await(3, TimeUnit.SECONDS))

            bridge.handleDeepLink("rp-pair://v1/one")
            assertTrue("first deep link did not start", firstEntered.await(3, TimeUnit.SECONDS))
            bridge.handleDeepLink("rp-pair://v1/two")
            Thread.sleep(50)
            assertEquals(1, activeCalls.get())
            allowFirstFinish.countDown()
            assertTrue("both deep links did not finish", bothFinished.await(3, TimeUnit.SECONDS))
            assertEquals(1, maxConcurrent.get())
        } finally {
            bridge.close()
        }
    }

    @Test
    fun `flooding high-rate mouse moves never evicts mouse button UP, requestIdr, or DisplayConfig`() = runTest {
        val dispatcher = StandardTestDispatcher(testScheduler)
        val controller = mockk<CloseableController>(relaxed = true)
        every { controller.deviceId() } returns "dev-reliable"
        every { controller.listPairedHosts() } returns emptyList()
        every { controller.transportMode() } returns FfiTransportMode.AUTO
        every { controller.state() } returns FfiSessionState.Connected(FfiTransportKind.WSS)

        val bridge = RustBridge(
            controllerFactory = SessionControllerFactory { _, _ -> controller },
            uriParser = DefaultUriParser,
            ioDispatcher = dispatcher,
        )
        bridge.initialize("/tmp/test-reliable")
        advanceUntilIdle()

        // Enqueue critical button DOWN/UP, DisplayConfig, and requestIdr amidst a 600-move burst
        // BEFORE the IO dispatcher gets a turn to drain!
        bridge.sendMouseButton(FfiMouseButton.LEFT, true)
        for (i in 0 until 300) {
            bridge.sendMouseMoveAbs((i * 10).toUShort(), 100u)
        }
        val dispCfg = FfiDisplayConfig(1920u, 1080u, 60u, false, false)
        bridge.sendDisplayConfig(dispCfg)
        bridge.requestIdr(FfiIdrReason.RECOVERY)
        bridge.sendMouseButton(FfiMouseButton.LEFT, false)
        for (i in 0 until 300) {
            bridge.sendMouseMoveAbs((i * 10).toUShort(), 200u)
        }

        advanceUntilIdle()

        verify(exactly = 1) { controller.sendMouseButton(FfiMouseButton.LEFT, true) }
        verify(exactly = 1) { controller.sendMouseButton(FfiMouseButton.LEFT, false) }
        verify(exactly = 1) { controller.requestIdr(FfiIdrReason.RECOVERY) }
        verify(exactly = 1) { controller.sendDisplayConfig(dispCfg) }

        bridge.close()
    }

    @Test
    fun `sendMouseClick does not block requestIdr during 45ms hold window`() = runTest {
        val dispatcher = StandardTestDispatcher(testScheduler)
        val controller = mockk<CloseableController>(relaxed = true)
        every { controller.deviceId() } returns "dev-click"
        every { controller.listPairedHosts() } returns emptyList()
        every { controller.transportMode() } returns FfiTransportMode.AUTO
        every { controller.state() } returns FfiSessionState.Connected(FfiTransportKind.WSS)

        val bridge = RustBridge(
            controllerFactory = SessionControllerFactory { _, _ -> controller },
            uriParser = DefaultUriParser,
            ioDispatcher = dispatcher,
        )
        bridge.initialize("/tmp/test-click")
        advanceUntilIdle()

        bridge.sendMouseClick(FfiMouseButton.LEFT, holdMs = 45L)
        bridge.requestIdr(FfiIdrReason.RECOVERY)
        runCurrent()

        // At t=0: DOWN and requestIdr already fired immediately without waiting 45ms; UP not sent yet
        verify(exactly = 1) { controller.sendMouseButton(FfiMouseButton.LEFT, true) }
        verify(exactly = 1) { controller.requestIdr(FfiIdrReason.RECOVERY) }
        verify(exactly = 0) { controller.sendMouseButton(FfiMouseButton.LEFT, false) }

        advanceTimeBy(45L)
        runCurrent()
        verify(exactly = 1) { controller.sendMouseButton(FfiMouseButton.LEFT, false) }

        bridge.close()
    }

    @Test
    fun `Reconnecting clears stale videoConfig and notifies videoSink synchronously, plus suppresses superseded connect errors`() = runTest {
        val dispatcher = StandardTestDispatcher(testScheduler)
        val controller = mockk<CloseableController>(relaxed = true)
        every { controller.deviceId() } returns "dev-reconn"
        every { controller.listPairedHosts() } returns emptyList()
        every { controller.transportMode() } returns FfiTransportMode.AUTO
        every { controller.state() } returns FfiSessionState.Disconnected
        every { controller.connect("room-superseded") } throws
            FfiException.Transport("connect superseded by newer request")

        val seenTransitions = CopyOnWriteArrayList<FfiSessionState>()
        val bridge = RustBridge(
            controllerFactory = SessionControllerFactory { _, _ -> controller },
            uriParser = DefaultUriParser,
            ioDispatcher = dispatcher,
        )
        bridge.attachVideoSink(object : VideoEventSink {
            override fun onVideoConfig(config: FfiVideoConfig) = Unit
            override fun onVideoFrame(frame: FfiVideoFrame) = Unit
            override fun onSessionStateTransition(state: FfiSessionState) {
                seenTransitions.add(state)
            }
        })
        bridge.initialize("/tmp/test-reconn")
        advanceUntilIdle()

        val cfg = FfiVideoConfig(FfiVideoCodec.H264, 1920u, 1080u, 60u, ByteArray(0))
        bridge.listener.onVideoConfig(cfg)
        bridge.updateMonitorList(
            listOf(
                RemoteDisplayInfo(0, "Display 1", width = 1920, height = 1080, isPrimary = true),
                RemoteDisplayInfo(1, "Display 2", left = 1920, width = 1920, height = 1080),
            ),
            activeIndex = 1,
        )
        assertEquals(cfg, bridge.videoConfig.value)
        assertEquals(2, bridge.monitors.value.size)
        assertEquals(1, bridge.activeMonitorIndex.value)

        // Rapid state transitions (which StateFlow would conflate) all reach videoSink synchronously
        bridge.listener.onStateChanged(FfiSessionState.Reconnecting(1u, 500uL))
        assertNull(bridge.videoConfig.value)
        assertTrue(bridge.monitors.value.isEmpty())
        assertEquals(0, bridge.activeMonitorIndex.value)
        bridge.listener.onStateChanged(FfiSessionState.Disconnected)
        bridge.listener.onStateChanged(FfiSessionState.Connecting)
        assertEquals(3, seenTransitions.size)

        // Superseded connect errors must never pollute lastError
        bridge.connect("room-superseded")
        advanceUntilIdle()
        assertNull(bridge.lastError.value)
        bridge.listener.onStateChanged(FfiSessionState.Failed("connect superseded by disconnect"))
        assertNull(bridge.lastError.value)

        bridge.close()
    }

    @Test
    fun `concurrent connect, reconnect, and disconnect serialize cleanly`() {
        val controller = mockk<CloseableController>(relaxed = true)
        val initDone = CountDownLatch(1)
        val firstEntered = CountDownLatch(1)
        val releaseFirst = CountDownLatch(1)
        val allDone = CountDownLatch(3)
        val active = AtomicInteger(0)
        val maxConcurrent = AtomicInteger(0)

        every { controller.deviceId() } returns "dev-serial-ops"
        every { controller.listPairedHosts() } returns emptyList()
        every { controller.transportMode() } returns FfiTransportMode.AUTO
        every { controller.state() } answers {
            initDone.countDown()
            FfiSessionState.Disconnected
        }
        every { controller.connect("room-a") } answers {
            val cur = active.incrementAndGet()
            maxConcurrent.accumulateAndGet(cur, Math::max)
            firstEntered.countDown()
            releaseFirst.await(2, TimeUnit.SECONDS)
            active.decrementAndGet()
            allDone.countDown()
        }
        every { controller.reconnect() } answers {
            val cur = active.incrementAndGet()
            maxConcurrent.accumulateAndGet(cur, Math::max)
            active.decrementAndGet()
            allDone.countDown()
        }
        every { controller.disconnect() } answers {
            val cur = active.incrementAndGet()
            maxConcurrent.accumulateAndGet(cur, Math::max)
            active.decrementAndGet()
            allDone.countDown()
        }

        val bridge = RustBridge(
            controllerFactory = SessionControllerFactory { _, _ -> controller },
            uriParser = DefaultUriParser,
            ioDispatcher = kotlinx.coroutines.Dispatchers.IO,
        )
        try {
            bridge.initialize("/tmp/test-serial-ops")
            assertTrue(initDone.await(2, TimeUnit.SECONDS))

            bridge.connect("room-a")
            assertTrue(firstEntered.await(2, TimeUnit.SECONDS))
            bridge.reconnect()
            bridge.disconnect()
            Thread.sleep(40)
            assertEquals(1, active.get())
            releaseFirst.countDown()
            assertTrue(allDone.await(2, TimeUnit.SECONDS))
            assertEquals(1, maxConcurrent.get())
        } finally {
            bridge.close()
        }
    }

    @Test
    fun `monitor list callback and urgent switch, query, and route cache clear forward through UniFFI`() = runTest {
        val dispatcher = StandardTestDispatcher(testScheduler)
        val controller = mockk<CloseableController>(relaxed = true)
        every { controller.deviceId() } returns "dev-monitors"
        every { controller.listPairedHosts() } returns emptyList()
        every { controller.transportMode() } returns FfiTransportMode.AUTO
        every { controller.state() } returns FfiSessionState.Connected(FfiTransportKind.QUIC_LAN_DIRECT)

        val bridge = RustBridge(
            controllerFactory = SessionControllerFactory { _, _ -> controller },
            uriParser = DefaultUriParser,
            ioDispatcher = dispatcher,
        )
        bridge.initialize("/tmp/test-monitors")
        advanceUntilIdle()

        bridge.listener.onMonitorList(
            FfiMonitorList(
                monitors = listOf(
                    FfiMonitorInfo(0u, "Main", 0, 0, 2560u, 1600u, true),
                    FfiMonitorInfo(1u, "Left", -1920, 0, 1920u, 1080u, false),
                ),
                activeIndex = 1u,
            )
        )
        assertEquals(2, bridge.monitors.value.size)
        assertEquals(-1920, bridge.monitors.value[1].left)
        assertEquals(1, bridge.activeMonitorIndex.value)

        bridge.requestMonitorList()
        bridge.switchMonitor(0)
        bridge.clearRouteCache()
        advanceUntilIdle()

        assertEquals(0, bridge.activeMonitorIndex.value)
        verify(exactly = 1) { controller.requestMonitorList() }
        verify(exactly = 1) { controller.switchMonitor(0u) }
        verify(exactly = 1) { controller.clearRouteCache() }

        bridge.reconnect()
        advanceUntilIdle()
        verify(exactly = 2) { controller.clearRouteCache() }
        verify(exactly = 1) { controller.reconnect() }

        bridge.close()
    }

    @Test
    fun `stats StateFlow surfaces ewmaRttMs from onStats and resets on disconnect`() = runTest {
        val dispatcher = StandardTestDispatcher(testScheduler)
        val controller = mockk<CloseableController>(relaxed = true)
        every { controller.deviceId() } returns "dev-stats"
        every { controller.listPairedHosts() } returns emptyList()
        every { controller.transportMode() } returns FfiTransportMode.AUTO
        every { controller.state() } returns FfiSessionState.Connected(FfiTransportKind.TCP_RELAY)

        val bridge = RustBridge(
            controllerFactory = SessionControllerFactory { _, _ -> controller },
            uriParser = DefaultUriParser,
            ioDispatcher = dispatcher,
        )
        bridge.initialize("/tmp/test-stats")
        advanceUntilIdle()

        assertEquals(0.0, bridge.stats.value.ewmaRttMs, 0.0)

        bridge.listener.onStats(
            FfiSessionStats(
                ewmaRttMs = 487.5,
                lastRttMs = 515u,
                minRttMs = 156u,
                activeTransport = FfiTransportKind.TCP_RELAY,
                rxBitrateKbps = 6400u,
                rxFps = 59.8,
                rxVideoFrames = 1200u,
                rxBytes = 500_000uL,
                txBytes = 25_000uL,
                reconnectCount = 0u,
            )
        )
        assertEquals(487.5, bridge.stats.value.ewmaRttMs, 0.001)
        assertEquals(515uL, bridge.stats.value.lastRttMs)
        assertEquals(156uL, bridge.stats.value.minRttMs)

        bridge.listener.onStateChanged(FfiSessionState.Disconnected)
        assertEquals(0.0, bridge.stats.value.ewmaRttMs, 0.0)

        bridge.close()
    }

    @Test
    fun `sendMouseClick with holdMs zero enqueues synchronous DOWN then UP for rapid double-click`() = runTest {
        val dispatcher = StandardTestDispatcher(testScheduler)
        val controller = mockk<CloseableController>(relaxed = true)
        val events = CopyOnWriteArrayList<Pair<FfiMouseButton, Boolean>>()
        every { controller.deviceId() } returns "dev-dblclick"
        every { controller.listPairedHosts() } returns emptyList()
        every { controller.transportMode() } returns FfiTransportMode.AUTO
        every { controller.state() } returns FfiSessionState.Connected(FfiTransportKind.WSS)
        every { controller.sendMouseButton(any(), any()) } answers {
            events.add(firstArg<FfiMouseButton>() to secondArg<Boolean>())
        }

        val bridge = RustBridge(
            controllerFactory = SessionControllerFactory { _, _ -> controller },
            uriParser = DefaultUriParser,
            ioDispatcher = dispatcher,
        )
        bridge.initialize("/tmp/test-dblclick")
        advanceUntilIdle()

        bridge.sendMouseClick(FfiMouseButton.LEFT, holdMs = 0L)
        bridge.sendMouseClick(FfiMouseButton.LEFT, holdMs = 0L)
        runCurrent()

        assertEquals(
            listOf(
                FfiMouseButton.LEFT to true,
                FfiMouseButton.LEFT to false,
                FfiMouseButton.LEFT to true,
                FfiMouseButton.LEFT to false,
            ),
            events.toList(),
        )

        bridge.close()
    }

    @Test
    fun `rapid second click or press flushes pending delayed UP synchronously without scrambling order`() = runTest {
        val dispatcher = StandardTestDispatcher(testScheduler)
        val controller = mockk<CloseableController>(relaxed = true)
        val events = CopyOnWriteArrayList<Pair<FfiMouseButton, Boolean>>()
        every { controller.deviceId() } returns "dev-flush"
        every { controller.listPairedHosts() } returns emptyList()
        every { controller.transportMode() } returns FfiTransportMode.AUTO
        every { controller.state() } returns FfiSessionState.Connected(FfiTransportKind.WSS)
        every { controller.sendMouseButton(any(), any()) } answers {
            events.add(firstArg<FfiMouseButton>() to secondArg<Boolean>())
        }

        val bridge = RustBridge(
            controllerFactory = SessionControllerFactory { _, _ -> controller },
            uriParser = DefaultUriParser,
            ioDispatcher = dispatcher,
        )
        bridge.initialize("/tmp/test-flush")
        advanceUntilIdle()

        // 1. Rapid second click during 45ms hold flushes first UP before second DOWN
        bridge.sendMouseClick(FfiMouseButton.LEFT, holdMs = 45L)
        runCurrent()
        assertEquals(listOf(FfiMouseButton.LEFT to true), events.toList())

        advanceTimeBy(15L)
        bridge.sendMouseClick(FfiMouseButton.LEFT, holdMs = 45L)
        runCurrent()
        assertEquals(
            listOf(
                FfiMouseButton.LEFT to true,
                FfiMouseButton.LEFT to false,
                FfiMouseButton.LEFT to true,
            ),
            events.toList(),
        )

        // Advance past both 45ms windows: only one UP fires for click #2 (cancelled click #1 must not fire twice)
        advanceTimeBy(60L)
        runCurrent()
        assertEquals(
            listOf(
                FfiMouseButton.LEFT to true,
                FfiMouseButton.LEFT to false,
                FfiMouseButton.LEFT to true,
                FfiMouseButton.LEFT to false,
            ),
            events.toList(),
        )

        // 2. Press (drag DOWN) during 45ms hold flushes pending UP first and suppresses delayed UP
        events.clear()
        bridge.sendMouseClick(FfiMouseButton.LEFT, holdMs = 45L)
        runCurrent()
        advanceTimeBy(10L)
        bridge.sendMouseButton(FfiMouseButton.LEFT, true)
        runCurrent()
        advanceTimeBy(60L)
        runCurrent()
        assertEquals(
            listOf(
                FfiMouseButton.LEFT to true,
                FfiMouseButton.LEFT to false,
                FfiMouseButton.LEFT to true,
            ),
            events.toList(),
        )
        bridge.sendMouseButton(FfiMouseButton.LEFT, false)
        runCurrent()
        assertEquals(
            listOf(
                FfiMouseButton.LEFT to true,
                FfiMouseButton.LEFT to false,
                FfiMouseButton.LEFT to true,
                FfiMouseButton.LEFT to false,
            ),
            events.toList(),
        )

        // 3. Explicit release during 45ms hold cancels delayed UP without duplicate release
        events.clear()
        bridge.sendMouseClick(FfiMouseButton.LEFT, holdMs = 45L)
        runCurrent()
        advanceTimeBy(10L)
        bridge.sendMouseButton(FfiMouseButton.LEFT, false)
        runCurrent()
        advanceTimeBy(60L)
        runCurrent()
        assertEquals(
            listOf(
                FfiMouseButton.LEFT to true,
                FfiMouseButton.LEFT to false,
            ),
            events.toList(),
        )

        bridge.close()
    }
}
