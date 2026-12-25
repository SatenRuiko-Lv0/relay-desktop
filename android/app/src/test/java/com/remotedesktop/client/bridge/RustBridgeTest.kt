package com.remotedesktop.client.bridge

import com.remotedesktop.client.ui.RemoteDisplayInfo
import io.mockk.every
import io.mockk.mockk
import io.mockk.verify
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.UnconfinedTestDispatcher
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.advanceUntilIdle
import kotlinx.coroutines.test.resetMain
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import kotlinx.coroutines.test.setMain
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicReference
import uniffi.core_client_ffi.FfiAuthRejectCode
import uniffi.core_client_ffi.FfiDirectPathKind
import uniffi.core_client_ffi.FfiDisplayConfig
import uniffi.core_client_ffi.FfiException
import uniffi.core_client_ffi.FfiHostLockState
import uniffi.core_client_ffi.FfiHostScreenState
import uniffi.core_client_ffi.FfiIdrReason
import uniffi.core_client_ffi.FfiMonitorInfo
import uniffi.core_client_ffi.FfiMonitorList
import uniffi.core_client_ffi.FfiMouseButton
import uniffi.core_client_ffi.FfiOnlineHost
import uniffi.core_client_ffi.FfiPairedHost
import uniffi.core_client_ffi.FfiPairingBundle
import uniffi.core_client_ffi.FfiRelayConfig
import uniffi.core_client_ffi.FfiSessionMode
import uniffi.core_client_ffi.FfiSessionModeConfig
import uniffi.core_client_ffi.FfiSessionState
import uniffi.core_client_ffi.FfiSessionStats
import uniffi.core_client_ffi.FfiSystemAction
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
        val relayCfg = FfiRelayConfig("wss://10.0.2.2:9443/v1/connect", "10.0.2.2:9444", "tok", null, false, null)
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
        val relayCfg = FfiRelayConfig("wss://relay.example/v1/connect", null, "tok2", null, false, null)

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
        val relayCfg = FfiRelayConfig("wss://10.0.2.2:9443/v1/connect", null, "tok3", null, true, null)
        val pairedHost = FfiPairedHost("room-99", ByteArray(32), relayCfg, 2000uL)

        every { controller.deviceId() } returns "abcdef0123456789"
        every { controller.listPairedHosts() } returns emptyList() andThen listOf(pairedHost)
        every { controller.transportMode() } returns FfiTransportMode.FORCE_QUIC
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
        val relayCfg = FfiRelayConfig("wss://10.0.2.2:9443/v1/connect", "10.0.2.2:9444", "tok", null, false, null)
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
        val relayCfg = FfiRelayConfig("wss://10.0.2.2:9443/v1/connect", null, "tok", null, false, null)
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
        val relayCfg = FfiRelayConfig("wss://10.0.2.2:9443/v1/connect", null, "tok", null, false, null)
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
                directPath = FfiDirectPathKind.NONE,
                directControlActive = false,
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

    @Test
    fun `MED-05 AuthRejected UNKNOWN_DEVICE never silently reconnects stale lastAutoEnrollHost on another room`() = runTest {
        val dispatcher = StandardTestDispatcher(testScheduler)
        val controller = mockk<CloseableController>(relaxed = true)
        val relayCfg = FfiRelayConfig("wss://relay.example:9443/v1/connect", null, "tok", null, false, null)
        val hostA = FfiOnlineHost(
            roomId = "room-a",
            hostName = "Office-PC",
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
        val pairedHostA = FfiPairedHost("room-a", ByteArray(32), relayCfg, 1000uL)

        every { controller.deviceId() } returns "dev-med05"
        every { controller.listPairedHosts() } returns emptyList()
        every { controller.transportMode() } returns FfiTransportMode.AUTO
        every { controller.state() } returns FfiSessionState.Disconnected
        every { controller.saveRelayConfigUri("rp-cfg://v1/relay") } returns relayCfg
        every { controller.discoverOnlineHosts(relayCfg) } returns listOf(hostA)
        every { controller.connectOnlineHost(any(), any(), any(), any(), any()) } returns pairedHostA

        val parser = object : UriParser {
            override fun parseRelayConfig(uri: String): FfiRelayConfig = relayCfg
            override fun parsePairingBundle(uri: String): FfiPairingBundle =
                throw FfiException.InvalidUri("unused")
            override fun parseTransportMode(raw: Int): FfiTransportMode = FfiTransportMode.AUTO
        }

        val bridge = RustBridge(
            controllerFactory = SessionControllerFactory { _, _ -> controller },
            uriParser = parser,
            ioDispatcher = dispatcher,
        )
        bridge.initialize("/tmp/test-med05")
        advanceUntilIdle()

        // 1. Connect to online host A (sets lastAutoEnrollHost = hostA)
        bridge.saveRelayConfigUri("rp-cfg://v1/relay")
        advanceUntilIdle()
        bridge.connectOnlineHost(hostA)
        advanceUntilIdle()
        bridge.listener.onStateChanged(FfiSessionState.Connected(FfiTransportKind.WSS))
        verify(exactly = 1) {
            controller.connectOnlineHost(relayCfg, "room-a", hostA.hostIdPubHex, any(), false)
        }

        // 2. Same-host AuthRejected(UNKNOWN_DEVICE) while activeRoomId == room-a MUST auto-re-enroll once.
        bridge.listener.onStateChanged(FfiSessionState.AuthRejected(FfiAuthRejectCode.UNKNOWN_DEVICE, "unknown"))
        advanceUntilIdle()
        verify(exactly = 1) {
            controller.connectOnlineHost(relayCfg, "room-a", hostA.hostIdPubHex, any(), true)
        }
        bridge.listener.onStateChanged(FfiSessionState.Connected(FfiTransportKind.WSS))

        // 3. Disconnect and manually connect to room-b -> lastAutoEnrollHost must be cleared!
        bridge.disconnect()
        bridge.connect("room-b")
        advanceUntilIdle()

        // 4. room-b rejects with UNKNOWN_DEVICE -> must surface error and NEVER reconnect to hostA!
        bridge.listener.onStateChanged(FfiSessionState.AuthRejected(FfiAuthRejectCode.UNKNOWN_DEVICE, "revoked on B"))
        advanceUntilIdle()
        verify(exactly = 1) {
            controller.connectOnlineHost(relayCfg, "room-a", hostA.hostIdPubHex, any(), true)
        }
        assertTrue(bridge.lastError.value?.contains("认证被拒绝") == true)

        // 5. Also verify clearSavedRelayConfig clears lastAutoEnrollHost
        bridge.connectOnlineHost(hostA)
        advanceUntilIdle()
        bridge.listener.onStateChanged(FfiSessionState.Connected(FfiTransportKind.WSS))
        bridge.clearSavedRelayConfig()
        advanceUntilIdle()
        bridge.listener.onStateChanged(FfiSessionState.AuthRejected(FfiAuthRejectCode.UNKNOWN_DEVICE, "cleared"))
        advanceUntilIdle()
        verify(exactly = 1) {
            controller.connectOnlineHost(relayCfg, "room-a", hostA.hostIdPubHex, any(), true)
        }
        assertTrue(bridge.lastError.value?.contains("认证被拒绝") == true)

        bridge.close()
    }

    @Test
    fun `MED-06 superseded connect error is excluded from transient retries and ignored across deep link, importUri, and pairWithCode`() = runTest {
        val dispatcher = StandardTestDispatcher(testScheduler)
        val controller = mockk<CloseableController>(relaxed = true)
        val relayCfg = FfiRelayConfig("wss://10.0.2.2:9443/v1/connect", null, "tok", null, false, null)
        val dlHost = FfiPairedHost("room-dl", ByteArray(32), relayCfg, 1000uL)
        val impHost = FfiPairedHost("room-imp", ByteArray(32), relayCfg, 1000uL)
        val codeHost = FfiPairedHost("room-code", ByteArray(32), relayCfg, 1000uL)

        every { controller.deviceId() } returns "dev-med06"
        every { controller.listPairedHosts() } returns emptyList()
        every { controller.transportMode() } returns FfiTransportMode.AUTO
        every { controller.state() } returns FfiSessionState.Disconnected
        every { controller.pairWithBundle("rp-pair://v1/dl", any()) } returns dlHost
        every { controller.pairWithBundle("rp-pair://v1/imp", any()) } returns impHost
        every { controller.pairWithCode(relayCfg, "room-code", "123456", null, any()) } returns codeHost
        every { controller.connect("room-dl") } throws FfiException.Transport("connect superseded by disconnect")
        every { controller.connect("room-imp") } throws FfiException.Transport("connect superseded by newer request")
        every { controller.connect("room-code") } throws FfiException.Transport("Connect Superseded")

        val parser = object : UriParser {
            override fun parseRelayConfig(uri: String): FfiRelayConfig = relayCfg
            override fun parsePairingBundle(uri: String): FfiPairingBundle =
                FfiPairingBundle("room-dl", "CODE1", ByteArray(32), relayCfg)
            override fun parseTransportMode(raw: Int): FfiTransportMode = FfiTransportMode.AUTO
        }

        val bridge = RustBridge(
            controllerFactory = SessionControllerFactory { _, _ -> controller },
            uriParser = parser,
            ioDispatcher = dispatcher,
        )
        bridge.initialize("/tmp/test-med06")
        advanceUntilIdle()

        assertFalse(bridge.isTransientDeepLinkError(FfiException.Transport("connect superseded by newer request")))
        assertTrue(bridge.isTransientDeepLinkError(FfiException.Transport("connection reset by peer")))

        bridge.confirmAndProcessDeepLink("rp-pair://v1/dl")
        advanceUntilIdle()
        verify(exactly = 1) { controller.connect("room-dl") }
        assertNull("Superseded deep-link connect must not set lastError", bridge.lastError.value)

        bridge.importUri("rp-pair://v1/imp")
        advanceUntilIdle()
        verify(exactly = 1) { controller.connect("room-imp") }
        assertNull("Superseded importUri connect must not set lastError", bridge.lastError.value)

        bridge.pairWithCodeAndConnect(relayCfg, "room-code", "123456")
        advanceUntilIdle()
        verify(exactly = 1) { controller.connect("room-code") }
        assertNull("Superseded pairWithCodeAndConnect must not set lastError", bridge.lastError.value)

        bridge.close()
    }

    @Test
    fun `MED-06 confirmAndProcessDeepLink serializes connect under sessionOpMutex and aborts if user disconnects during pairing`() {
        val controller = mockk<CloseableController>(relaxed = true)
        val relayCfg = FfiRelayConfig("wss://10.0.2.2:9443/v1/connect", null, "tok", null, false, null)
        val bundleA = FfiPairingBundle("room-dl-serial", "CODE", ByteArray(32), relayCfg)
        val hostSerial = FfiPairedHost("room-dl-serial", ByteArray(32), relayCfg, 1000uL)
        val hostAborted = FfiPairedHost("room-dl-aborted", ByteArray(32), relayCfg, 1000uL)

        val initDone = CountDownLatch(1)
        val connectAEntered = CountDownLatch(1)
        val releaseConnectA = CountDownLatch(1)
        val pairSerialDone = CountDownLatch(1)
        val connectSerialDone = CountDownLatch(1)
        val activeConnects = AtomicInteger(0)
        val maxConcurrentConnects = AtomicInteger(0)

        val pairAbortedEntered = CountDownLatch(1)
        val releasePairAborted = CountDownLatch(1)
        val disconnectDone = CountDownLatch(1)

        every { controller.deviceId() } returns "dev-med06-serial"
        every { controller.listPairedHosts() } returns emptyList()
        every { controller.transportMode() } returns FfiTransportMode.AUTO
        every { controller.state() } answers {
            initDone.countDown()
            FfiSessionState.Disconnected
        }
        every { controller.connect("room-manual") } answers {
            val cur = activeConnects.incrementAndGet()
            maxConcurrentConnects.accumulateAndGet(cur, Math::max)
            connectAEntered.countDown()
            releaseConnectA.await(2, TimeUnit.SECONDS)
            activeConnects.decrementAndGet()
        }
        every { controller.pairWithBundle("rp-pair://v1/serial", any()) } answers {
            pairSerialDone.countDown()
            hostSerial
        }
        every { controller.connect("room-dl-serial") } answers {
            val cur = activeConnects.incrementAndGet()
            maxConcurrentConnects.accumulateAndGet(cur, Math::max)
            activeConnects.decrementAndGet()
            connectSerialDone.countDown()
        }
        every { controller.pairWithBundle("rp-pair://v1/aborted", any()) } answers {
            pairAbortedEntered.countDown()
            releasePairAborted.await(2, TimeUnit.SECONDS)
            hostAborted
        }
        every { controller.disconnect() } answers {
            disconnectDone.countDown()
        }

        val parser = object : UriParser {
            override fun parseRelayConfig(uri: String): FfiRelayConfig = relayCfg
            override fun parsePairingBundle(uri: String): FfiPairingBundle = bundleA
            override fun parseTransportMode(raw: Int): FfiTransportMode = FfiTransportMode.AUTO
        }

        val bridge = RustBridge(
            controllerFactory = SessionControllerFactory { _, _ -> controller },
            uriParser = parser,
            ioDispatcher = kotlinx.coroutines.Dispatchers.IO,
        )

        try {
            bridge.initialize("/tmp/test-med06-serial")
            assertTrue(initDone.await(2, TimeUnit.SECONDS))

            // 1. Deep-link connect MUST wait behind in-flight connect("room-manual") via sessionOpMutex.
            bridge.connect("room-manual")
            assertTrue(connectAEntered.await(2, TimeUnit.SECONDS))

            bridge.confirmAndProcessDeepLink("rp-pair://v1/serial")
            assertTrue(pairSerialDone.await(2, TimeUnit.SECONDS))
            Thread.sleep(50)
            assertEquals("Deep-link connect must not run concurrently with connect()", 1, activeConnects.get())

            releaseConnectA.countDown()
            assertTrue(connectSerialDone.await(2, TimeUnit.SECONDS))
            assertEquals(1, maxConcurrentConnects.get())

            // 2. If user disconnects while deep-link pairing is in flight, stale deep-link must NOT hijack session.
            bridge.confirmAndProcessDeepLink("rp-pair://v1/aborted")
            assertTrue(pairAbortedEntered.await(2, TimeUnit.SECONDS))
            bridge.disconnect()
            assertTrue(disconnectDone.await(2, TimeUnit.SECONDS))
            releasePairAborted.countDown()
            Thread.sleep(100)

            verify(exactly = 0) { controller.connect("room-dl-aborted") }
            assertNull(bridge.lastError.value)
        } finally {
            releaseConnectA.countDown()
            releasePairAborted.countDown()
            bridge.close()
        }
    }

    @Test
    fun `UI-01 previewDeepLinkUri parses rp-cfg and rp-pair without side effects or leaking secrets`() = runTest {
        val dispatcher = StandardTestDispatcher(testScheduler)
        val controller = mockk<CloseableController>(relaxed = true)
        val relayCfg = FfiRelayConfig(
            wssUrl = "wss://user:secretpass@relay.example.com:9443/v1/connect?token=LEAK_QUERY_TOKEN",
            quicAddr = "relay.example.com:9444",
            relayToken = "SUPER_SECRET_RELAY_TOKEN",
            tlsSha256 = null,
            allowInsecureLocal = false,
            noisePub = null,
        )
        val bundle = FfiPairingBundle(
            roomId = "room-42",
            pairingCode = "SECRET_ONE_TIME_CODE",
            hostIdPub = ByteArray(32),
            relayConfig = relayCfg,
        )

        every { controller.deviceId() } returns "dev-preview"
        every { controller.listPairedHosts() } returns emptyList()
        every { controller.transportMode() } returns FfiTransportMode.AUTO
        every { controller.state() } returns FfiSessionState.Disconnected

        val parser = object : UriParser {
            override fun parseRelayConfig(uri: String): FfiRelayConfig {
                if (uri == "rp-cfg://v1/valid") return relayCfg
                throw FfiException.InvalidUri("bad cfg")
            }

            override fun parsePairingBundle(uri: String): FfiPairingBundle {
                if (uri == "rp-pair://v1/valid") return bundle
                throw FfiException.InvalidUri("bad pair")
            }

            override fun parseTransportMode(raw: Int): FfiTransportMode = FfiTransportMode.AUTO
        }

        val bridge = RustBridge(
            controllerFactory = SessionControllerFactory { _, _ -> controller },
            uriParser = parser,
            ioDispatcher = dispatcher,
        )
        bridge.initialize("/tmp/test-preview")
        advanceUntilIdle()

        val cfgPreview = bridge.previewDeepLinkUri("rp-cfg://v1/valid")
        assertNotNull(cfgPreview)
        assertEquals("relay_cfg", cfgPreview!!.kind)
        assertEquals("导入 VPS 中继配置", cfgPreview.title)
        assertTrue(cfgPreview.summary.contains("wss://relay.example.com:9443"))
        assertTrue(cfgPreview.summary.contains("relay.example.com:9444"))
        assertFalse(cfgPreview.summary.contains("SUPER_SECRET_RELAY_TOKEN"))
        assertFalse(cfgPreview.summary.contains("LEAK_QUERY_TOKEN"))
        assertFalse(cfgPreview.summary.contains("secretpass"))

        val pairPreview = bridge.previewDeepLinkUri("rp-pair://v1/valid")
        assertNotNull(pairPreview)
        assertEquals("pairing", pairPreview!!.kind)
        assertEquals("接受一次性配对连接", pairPreview.title)
        assertTrue(pairPreview.summary.contains("room-42"))
        assertTrue(pairPreview.summary.contains("wss://relay.example.com:9443"))
        assertFalse(pairPreview.summary.contains("SECRET_ONE_TIME_CODE"))
        assertFalse(pairPreview.summary.contains("SUPER_SECRET_RELAY_TOKEN"))

        // Invalid or unsupported URIs return null safely without mutating error state.
        assertNull(bridge.previewDeepLinkUri(""))
        assertNull(bridge.previewDeepLinkUri("https://evil.example/phish"))
        assertNull(bridge.previewDeepLinkUri("rp-cfg://v1/invalid"))
        assertNull(bridge.previewDeepLinkUri("rp-pair://v1/invalid"))

        // Preview MUST NOT persist config, pair, connect, or mutate bridge state!
        verify(exactly = 0) { controller.saveRelayConfigUri(any()) }
        verify(exactly = 0) { controller.pairWithBundle(any(), any()) }
        verify(exactly = 0) { controller.connect(any()) }
        verify(exactly = 0) { controller.discoverOnlineHosts(any()) }
        assertNull(bridge.importedRelayConfig.value)
        assertNull(bridge.savedRelayUri.value)
        assertNull(bridge.activeRoomId.value)
        assertNull(bridge.lastError.value)

        // Confirming afterwards persists config and discovers hosts cleanly.
        bridge.confirmAndProcessDeepLink("rp-cfg://v1/valid")
        advanceUntilIdle()
        verify(exactly = 1) { controller.saveRelayConfigUri("rp-cfg://v1/valid") }
        verify(exactly = 1) { controller.discoverOnlineHosts(relayCfg) }
        assertEquals(relayCfg, bridge.importedRelayConfig.value)
        assertEquals("rp-cfg://v1/valid", bridge.savedRelayUri.value)

        bridge.close()
    }

    @Test
    fun `rp-udp deep link preview saveRelayAddrAndKey and fecMode persistence work cleanly`() = runTest {
        val prefMap = mutableMapOf<String, String?>()
        val editor = mockk<android.content.SharedPreferences.Editor>(relaxed = true)
        every { editor.putString(any(), any()) } answers {
            prefMap[firstArg()] = secondArg()
            editor
        }
        val prefs = mockk<android.content.SharedPreferences>(relaxed = true)
        every { prefs.getString(any(), any()) } answers {
            prefMap[firstArg()] ?: secondArg()
        }
        every { prefs.edit() } returns editor
        val dispatcher = StandardTestDispatcher(testScheduler)
        val controller = mockk<CloseableController>(relaxed = true)
        val noiseCfg = FfiRelayConfig(
            wssUrl = "udp://jp.example.com:9444",
            quicAddr = "jp.example.com:9444",
            relayToken = "ab".repeat(32),
            tlsSha256 = null,
            allowInsecureLocal = false,
            noisePub = ByteArray(32) { 0x11 },
        )
        val savedRec = uniffi.core_client_ffi.FfiSavedRelayConfig(
            uri = "rp-udp://v1/jp.example.com:9444#fakekey",
            addr = "jp.example.com:9444",
            keyUri = "rp-key://v1/fakekey",
            config = noiseCfg,
        )
        every { controller.deviceId() } returns "dev-noise"
        every { controller.listPairedHosts() } returns emptyList()
        every { controller.transportMode() } returns FfiTransportMode.FORCE_QUIC
        every { controller.state() } returns FfiSessionState.Disconnected
        every { controller.saveRelayAddrAndKey("jp.example.com:9444", "rp-key://v1/fakekey") } returns noiseCfg
        every { controller.loadSavedRelayConfig() } returns savedRec
        every { controller.discoverOnlineHosts(noiseCfg) } returns emptyList()

        val parser = object : UriParser {
            override fun parseRelayConfig(uri: String): FfiRelayConfig = noiseCfg
            override fun parsePairingBundle(uri: String): FfiPairingBundle = error("unused")
            override fun parseTransportMode(raw: Int): FfiTransportMode = FfiTransportMode.NOISE_UDP
        }

        val bridge = RustBridge(
            controllerFactory = SessionControllerFactory { _, _ -> controller },
            uriParser = parser,
            ioDispatcher = dispatcher,
            prefs = prefs,
        )
        bridge.initialize("/tmp/test-noise-bridge")
        advanceUntilIdle()
        assertEquals(uniffi.core_client_ffi.FfiFecMode.AUTO, bridge.fecMode.value)

        val preview = bridge.previewDeepLinkUri("rp-udp://v1/jp.example.com:9444#fakekey")
        assertNotNull(preview)
        assertEquals("relay_cfg", preview!!.kind)
        assertTrue(preview.summary.contains("UDP 0-RTT: jp.example.com:9444"))

        bridge.setFecMode(uniffi.core_client_ffi.FfiFecMode.ALWAYS)
        advanceUntilIdle()
        assertEquals("always", prefs.getString("fec_mode", null))
        verify { controller.setFecMode(uniffi.core_client_ffi.FfiFecMode.ALWAYS) }

        bridge.saveRelayAddrAndKey("jp.example.com:9444", "rp-key://v1/fakekey")
        advanceUntilIdle()
        assertEquals("jp.example.com:9444", bridge.savedRelayAddr.value)
        assertEquals("rp-key://v1/fakekey", bridge.savedRelayKeyUri.value)
        assertEquals(noiseCfg, bridge.importedRelayConfig.value)
        bridge.close()
    }

    @Test
    fun `directory watch starts stops cleanly and screen_off clears cached preview bitmap`() = runTest {
        val dispatcher = StandardTestDispatcher(testScheduler)
        val controller = mockk<CloseableController>(relaxed = true)
        val relayCfg = FfiRelayConfig("wss://relay.example:9443/v1/connect", null, "tok", null, false, null)
        every { controller.deviceId() } returns "dev-watch"
        every { controller.listPairedHosts() } returns emptyList()
        every { controller.transportMode() } returns FfiTransportMode.AUTO
        every { controller.state() } returns FfiSessionState.Disconnected
        every { controller.saveRelayConfigUri("rp-cfg://v1/watch") } returns relayCfg
        every { controller.discoverOnlineHosts(relayCfg) } returns emptyList()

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
        bridge.initialize("/tmp/test-watch-dir")
        bridge.saveRelayConfigUri("rp-cfg://v1/watch")
        advanceUntilIdle()

        bridge.startDirectoryWatch()
        advanceUntilIdle()
        verify(exactly = 1) { controller.startDirectoryWatch(relayCfg, any()) }

        // Sending SCREEN_OFF clears any stale bitmap immediately
        bridge.applyHostPreviewUpdate(
            uniffi.core_client_ffi.FfiHostPreview(
                roomId = "room-w",
                screenState = uniffi.core_client_ffi.FfiHostScreenState.SCREEN_OFF,
                locked = true,
                width = 640u,
                height = 360u,
                capturedAtMs = 2000uL,
                jpegBytes = ByteArray(0),
            ),
        )
        val offState = bridge.hostPreviews.value["room-w"]
        assertNotNull(offState)
        assertNull(offState!!.bitmap)
        assertEquals(uniffi.core_client_ffi.FfiHostScreenState.SCREEN_OFF, offState.screenState)
        assertTrue(offState.locked)

        // LOCKED metadata-only after an ACTIVE state never leaks stale unlocked pixels
        bridge.applyHostPreviewUpdate(
            uniffi.core_client_ffi.FfiHostPreview(
                roomId = "room-w",
                screenState = uniffi.core_client_ffi.FfiHostScreenState.LOCKED,
                locked = true,
                width = 640u,
                height = 360u,
                capturedAtMs = 3000uL,
                jpegBytes = ByteArray(0),
            ),
        )
        val lockedMetaState = bridge.hostPreviews.value["room-w"]
        assertNotNull(lockedMetaState)
        assertNull(lockedMetaState!!.bitmap)
        assertEquals(uniffi.core_client_ffi.FfiHostScreenState.LOCKED, lockedMetaState.screenState)

        bridge.stopDirectoryWatch()
        verify(atLeast = 1) { controller.stopDirectoryWatch() }
        bridge.close()
    }

    @Test
    fun `executeOutOfSessionSystemAction reuses active live preview via in-place upgrade and refreshes directory`() = runTest {
        val dispatcher = StandardTestDispatcher(testScheduler)
        val mainDispatcher = UnconfinedTestDispatcher(testScheduler)
        Dispatchers.setMain(mainDispatcher)
        try {
            val controller = mockk<CloseableController>(relaxed = true)
            val relayCfg = FfiRelayConfig("wss://198.51.100.10:9443/v1/connect", null, "tok", null, false, null)
            val host = FfiOnlineHost(
                roomId = "room-lock-preview",
                hostName = "WorkPC",
                hostIdPubHex = "aa".repeat(32),
                width = 2560u,
                height = 1600u,
                fps = 60u,
                inSession = false,
                activeClientName = null,
                onlineSinceMs = 1_000uL,
                locked = false,
                screenState = FfiHostScreenState.ACTIVE,
                platform = "windows",
            )
            every { controller.deviceId() } returns "dev-lock-prev"
            every { controller.listPairedHosts() } returns emptyList()
            every { controller.transportMode() } returns FfiTransportMode.AUTO
            every { controller.state() } returns FfiSessionState.Disconnected
            every { controller.saveRelayConfigUri("rp-cfg://v1/relay") } returns relayCfg
            every { controller.discoverOnlineHosts(relayCfg) } returns listOf(host)

            val parser = object : UriParser {
                override fun parseRelayConfig(uri: String): FfiRelayConfig = relayCfg
                override fun parsePairingBundle(uri: String): FfiPairingBundle =
                    FfiPairingBundle("room-lock-preview", "CODE", ByteArray(32), relayCfg)
                override fun parseTransportMode(raw: Int): FfiTransportMode = FfiTransportMode.AUTO
            }
            val bridge = RustBridge(
                controllerFactory = SessionControllerFactory { _, _ -> controller },
                uriParser = parser,
                ioDispatcher = dispatcher,
            )
            bridge.initialize("/tmp/test-lock-prev")
            advanceUntilIdle()
            bridge.saveRelayConfigUri("rp-cfg://v1/relay")
            advanceUntilIdle()

            // Start active live preview on the same host
            bridge.refreshOnlineHosts()
            advanceUntilIdle()
            bridge.startLivePreviewStream(host, "hd", true)
            advanceUntilIdle()
            bridge.listener.onStateChanged(FfiSessionState.Connected(FfiTransportKind.TCP_RELAY))
            advanceUntilIdle()
            assertTrue(bridge.isPreviewSession.value)

            every { controller.sendSystemAction(FfiSystemAction.LockScreen) } answers {
                bridge.listener.onHostLockState(
                    FfiHostLockState(locked = true, serviceReady = true, statusHint = null, uipiBlockedSeq = 0u)
                )
            }
            var resultOk: Boolean? = null
            var resultMsg = ""
            bridge.executeOutOfSessionSystemAction(host, FfiSystemAction.LockScreen) { ok, msg ->
                resultOk = ok
                resultMsg = msg
            }
            advanceTimeBy(1_000L)
            advanceUntilIdle()

            assertEquals("Expected LockScreen fast-path to succeed ($resultMsg)", true, resultOk)
            verify(exactly = 1) { controller.sendSystemAction(FfiSystemAction.LockScreen) }
            verify(exactly = 0) {
                controller.connectOnlineHost(any(), any(), any(), any(), any())
            }
            verify(exactly = 0) { controller.disconnect() }
            assertTrue("Live preview session must remain connected for instant locked thumbnail", bridge.isPreviewSession.value)
            assertFalse(bridge.videoDualAtlas.value)
            assertTrue(bridge.onlineHosts.value.first { it.roomId == host.roomId }.locked)
            assertEquals(FfiHostScreenState.LOCKED, bridge.onlineHosts.value.first { it.roomId == host.roomId }.screenState)
            assertFalse(bridge.silentActionInProgress.value)

            // Unlock directly over the same live preview connection
            every { controller.sendSystemAction(FfiSystemAction.UnlockScreen("1234")) } answers {
                bridge.listener.onHostLockState(
                    FfiHostLockState(locked = false, serviceReady = true, statusHint = null, uipiBlockedSeq = 0u)
                )
            }
            var unlockOk: Boolean? = null
            bridge.executeOutOfSessionSystemAction(host, FfiSystemAction.UnlockScreen("1234")) { ok, _ ->
                unlockOk = ok
            }
            advanceTimeBy(1_000L)
            advanceUntilIdle()

            assertEquals(true, unlockOk)
            verify(exactly = 1) { controller.sendSystemAction(FfiSystemAction.UnlockScreen("1234")) }
            verify(exactly = 0) { controller.disconnect() }
            assertFalse(bridge.onlineHosts.value.first { it.roomId == host.roomId }.locked)
            assertEquals(FfiHostScreenState.ACTIVE, bridge.onlineHosts.value.first { it.roomId == host.roomId }.screenState)
            bridge.close()
        } finally {
            Dispatchers.resetMain()
        }
    }

    @Test
    fun `executeOutOfSessionSystemAction tears down stale session before cold-connecting for lock screen`() = runTest {
        val dispatcher = StandardTestDispatcher(testScheduler)
        val mainDispatcher = UnconfinedTestDispatcher(testScheduler)
        Dispatchers.setMain(mainDispatcher)
        try {
            val controller = mockk<CloseableController>(relaxed = true)
            val relayCfg = FfiRelayConfig("wss://198.51.100.10:9443/v1/connect", null, "tok", null, false, null)
            val hostA = FfiOnlineHost(
                "room-other",
                "OtherPC",
                "bb".repeat(32),
                1920u,
                1080u,
                60u,
                false,
                null,
                1_000uL,
                false,
                FfiHostScreenState.ACTIVE,
                "windows",
            )
            val hostB = FfiOnlineHost(
                "room-target",
                "TargetPC",
                "cc".repeat(32),
                2560u,
                1600u,
                60u,
                false,
                null,
                1_000uL,
                false,
                FfiHostScreenState.ACTIVE,
                "windows",
            )
            every { controller.deviceId() } returns "dev-lock-cold"
            every { controller.listPairedHosts() } returns emptyList()
            every { controller.transportMode() } returns FfiTransportMode.AUTO
            every { controller.state() } returns FfiSessionState.Disconnected
            every { controller.saveRelayConfigUri("rp-cfg://v1/relay") } returns relayCfg
            every { controller.discoverOnlineHosts(relayCfg) } returns listOf(hostA, hostB)

            val parser = object : UriParser {
                override fun parseRelayConfig(uri: String): FfiRelayConfig = relayCfg
                override fun parsePairingBundle(uri: String): FfiPairingBundle =
                    FfiPairingBundle("room-target", "CODE", ByteArray(32), relayCfg)
                override fun parseTransportMode(raw: Int): FfiTransportMode = FfiTransportMode.AUTO
            }
            val bridge = RustBridge(
                controllerFactory = SessionControllerFactory { _, _ -> controller },
                uriParser = parser,
                ioDispatcher = dispatcher,
            )
            bridge.initialize("/tmp/test-lock-cold")
            advanceUntilIdle()
            bridge.saveRelayConfigUri("rp-cfg://v1/relay")
            advanceUntilIdle()

            // Active live preview is on hostA (different from hostB!)
            bridge.startLivePreviewStream(hostA, "hd", false)
            advanceUntilIdle()
            bridge.listener.onStateChanged(FfiSessionState.Connected(FfiTransportKind.TCP_RELAY))
            advanceUntilIdle()

            every { controller.disconnect() } answers {
                bridge.listener.onStateChanged(FfiSessionState.Disconnected)
            }
            every {
                controller.connectOnlineHost(relayCfg, hostB.roomId, hostB.hostIdPubHex, any(), false)
            } answers {
                bridge.listener.onStateChanged(FfiSessionState.Connecting)
                bridge.listener.onStateChanged(FfiSessionState.Connected(FfiTransportKind.TCP_RELAY))
                FfiPairedHost(hostB.roomId, ByteArray(32), relayCfg, 1_000uL)
            }

            var resultOk: Boolean? = null
            var resultMsg = ""
            bridge.executeOutOfSessionSystemAction(hostB, FfiSystemAction.LockScreen) { ok, msg ->
                resultOk = ok
                resultMsg = msg
            }
            advanceTimeBy(1_500L)
            advanceUntilIdle()

            assertEquals(
                "Expected cold-connect LockScreen to succeed (msg=$resultMsg err=${bridge.lastError.value} state=${bridge.sessionState.value} preview=${bridge.isPreviewSession.value})",
                true,
                resultOk,
            )
            verify(exactly = 1) {
                controller.connectOnlineHost(relayCfg, hostB.roomId, hostB.hostIdPubHex, any(), false)
            }
            verify(exactly = 1) { controller.sendSystemAction(FfiSystemAction.LockScreen) }
            bridge.close()
        } finally {
            Dispatchers.resetMain()
        }
    }

    @Test
    fun `unsolicited onHostLockState during live preview updates onlineHosts lock state and clears dual atlas immediately`() = runTest {
        val dispatcher = StandardTestDispatcher(testScheduler)
        val mainDispatcher = UnconfinedTestDispatcher(testScheduler)
        Dispatchers.setMain(mainDispatcher)
        try {
            val controller = mockk<CloseableController>(relaxed = true)
            val relayCfg = FfiRelayConfig("wss://198.51.100.10:9443/v1/connect", null, "tok", null, false, null)
            val host = FfiOnlineHost(
                "room-unsolicited-lock",
                "LocalPC",
                "dd".repeat(32),
                2560u,
                1600u,
                60u,
                false,
                null,
                1_000uL,
                false,
                FfiHostScreenState.ACTIVE,
                "windows",
            )
            every { controller.deviceId() } returns "dev-unsolicited-lock"
            every { controller.listPairedHosts() } returns emptyList()
            every { controller.transportMode() } returns FfiTransportMode.AUTO
            every { controller.state() } returns FfiSessionState.Disconnected
            every { controller.saveRelayConfigUri("rp-cfg://v1/relay") } returns relayCfg
            every { controller.discoverOnlineHosts(relayCfg) } returns listOf(host)
            every { controller.isVideoDualAtlas() } returns true

            val parser = object : UriParser {
                override fun parseRelayConfig(uri: String): FfiRelayConfig = relayCfg
                override fun parsePairingBundle(uri: String): FfiPairingBundle =
                    FfiPairingBundle(host.roomId, "CODE", ByteArray(32), relayCfg)
                override fun parseTransportMode(raw: Int): FfiTransportMode = FfiTransportMode.AUTO
            }
            val bridge = RustBridge(
                controllerFactory = SessionControllerFactory { _, _ -> controller },
                uriParser = parser,
                ioDispatcher = dispatcher,
            )
            bridge.initialize("/tmp/test-unsolicited-lock")
            advanceUntilIdle()
            bridge.saveRelayConfigUri("rp-cfg://v1/relay")
            advanceUntilIdle()
            bridge.refreshOnlineHosts()
            advanceUntilIdle()

            bridge.startLivePreviewStream(host, "hd", true)
            advanceUntilIdle()
            bridge.listener.onStateChanged(FfiSessionState.Connected(FfiTransportKind.TCP_RELAY))
            bridge.listener.onVideoConfig(
                FfiVideoConfig(
                    codec = FfiVideoCodec.H264,
                    width = 832u,
                    height = 1004u,
                    fps = 12u,
                    extradata = ByteArray(0),
                )
            )
            advanceUntilIdle()
            assertTrue(bridge.videoDualAtlas.value)
            assertFalse(bridge.onlineHosts.value.first { it.roomId == host.roomId }.locked)

            // Host pushes LockScreen transition locally without phone calling executeOutOfSessionSystemAction
            bridge.listener.onHostLockState(
                FfiHostLockState(locked = true, serviceReady = true, statusHint = null, uipiBlockedSeq = 0u)
            )
            advanceUntilIdle()
            assertTrue(bridge.hostLockState.value.locked)
            assertFalse(bridge.videoDualAtlas.value)
            assertTrue(bridge.onlineHosts.value.first { it.roomId == host.roomId }.locked)
            assertEquals(FfiHostScreenState.LOCKED, bridge.onlineHosts.value.first { it.roomId == host.roomId }.screenState)

            // Host unlocks locally -> onlineHosts immediately returns to ACTIVE
            bridge.listener.onHostLockState(
                FfiHostLockState(locked = false, serviceReady = true, statusHint = null, uipiBlockedSeq = 0u)
            )
            advanceUntilIdle()
            assertFalse(bridge.hostLockState.value.locked)
            assertFalse(bridge.onlineHosts.value.first { it.roomId == host.roomId }.locked)
            assertEquals(FfiHostScreenState.ACTIVE, bridge.onlineHosts.value.first { it.roomId == host.roomId }.screenState)
            bridge.close()
        } finally {
            Dispatchers.resetMain()
        }
    }

    @Test
    fun `stale preview capturedAtMs does not overwrite newer preview state`() = runTest {
        val dispatcher = StandardTestDispatcher(testScheduler)
        val controller = mockk<CloseableController>(relaxed = true)
        every { controller.deviceId() } returns "dev"
        every { controller.listPairedHosts() } returns emptyList()
        every { controller.transportMode() } returns FfiTransportMode.FORCE_QUIC
        every { controller.state() } returns FfiSessionState.Disconnected

        val bridge = RustBridge(
            controllerFactory = SessionControllerFactory { _, _ -> controller },
            uriParser = mockk(relaxed = true),
            ioDispatcher = dispatcher,
        )
        bridge.initialize("/tmp/test-dir")
        advanceUntilIdle()

        bridge.applyHostPreviewUpdate(
            uniffi.core_client_ffi.FfiHostPreview(
                roomId = "room-ts",
                screenState = FfiHostScreenState.ACTIVE,
                locked = false,
                width = 1920u,
                height = 1080u,
                capturedAtMs = 2000uL,
                jpegBytes = ByteArray(0),
            ),
        )
        bridge.applyHostPreviewUpdate(
            uniffi.core_client_ffi.FfiHostPreview(
                roomId = "room-ts",
                screenState = FfiHostScreenState.SCREEN_OFF,
                locked = true,
                width = 1280u,
                height = 720u,
                capturedAtMs = 1000uL,
                jpegBytes = ByteArray(0),
            ),
        )
        val snap = bridge.hostPreviews.value["room-ts"]!!
        assertEquals(2000L, snap.capturedAtMs)
        assertEquals(FfiHostScreenState.ACTIVE, snap.screenState)
        assertFalse(snap.locked)
        bridge.close()
    }

    @Test
    fun `disconnect clears queued inputs and stopDirectoryWatch cancels pending start`() = runTest {
        val dispatcher = StandardTestDispatcher(testScheduler)
        val controller = mockk<CloseableController>(relaxed = true)
        val relayCfg = FfiRelayConfig("wss://relay.example/v1/connect", null, "tok", null, false, null)
        every { controller.deviceId() } returns "dev"
        every { controller.listPairedHosts() } returns emptyList()
        every { controller.transportMode() } returns FfiTransportMode.FORCE_QUIC
        every { controller.state() } returns FfiSessionState.Disconnected

        val bridge = RustBridge(
            controllerFactory = SessionControllerFactory { _, _ -> controller },
            uriParser = object : UriParser {
                override fun parseRelayConfig(uri: String): FfiRelayConfig = relayCfg
                override fun parsePairingBundle(uri: String): FfiPairingBundle = error("unused")
                override fun parseTransportMode(raw: Int): FfiTransportMode = FfiTransportMode.AUTO
            },
            ioDispatcher = dispatcher,
        )
        bridge.initialize("/tmp/test-dir")
        advanceUntilIdle()
        bridge.saveRelayConfigUri("rp-cfg://v1/relay")
        advanceUntilIdle()

        // Queue startDirectoryWatch and stop before ioDispatcher executes start
        bridge.startDirectoryWatch()
        bridge.stopDirectoryWatch()
        advanceUntilIdle()
        verify(exactly = 0) { controller.startDirectoryWatch(any(), any()) }

        // Queue input + urgent control, then transition to Disconnected before drain executes
        bridge.sendKeyEvent(30u, 65u, true, 0u)
        bridge.sendDisplayConfig(FfiDisplayConfig(1920u, 1080u, 60u, false, false))
        bridge.listener.onStateChanged(FfiSessionState.Disconnected)
        advanceUntilIdle()
        verify(exactly = 0) { controller.sendKeyEvent(any(), any(), any(), any()) }
        verify(exactly = 0) { controller.sendDisplayConfig(any()) }

        bridge.close()
    }

    @Test
    fun `describeBridgeError maps blank FfiException messages to readable Chinese errors`() {
        assertEquals(
            "当前会话已被新连接替换，请重试",
            describeBridgeError(FfiException.ReplacedByNewSession(), "fallback"),
        )
        assertEquals(
            "连接已断开，请重试",
            describeBridgeError(FfiException.NotConnected(), "fallback"),
        )
        assertEquals(
            "custom detail",
            describeBridgeError(IllegalStateException("  custom detail  "), "fallback"),
        )
        assertEquals(
            "fallback",
            describeBridgeError(IllegalStateException("   "), "fallback"),
        )
    }
}
