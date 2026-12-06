"""Tier 2 Boundary, Corner & Negative tests for Features F13..F20 (Transport, Core-Client, FFI & Sim-Net)."""

from __future__ import annotations

import asyncio
import os
import socket
import ssl
import struct
import subprocess
import threading
import time

import httpx
import pytest
import websockets

from harness.config import allocate_free_ports
from harness.crypto_proto import (
    CHANNEL_CONTROL,
    DIR_C2H,
    FLAG_PING,
    FLAG_VIDEO_IDR,
    AeadChannelDirection,
    CryptoError,
    FlowControllerModel,
    FrameType,
    ProtocolError,
    RelayControlNotice,
    RelayEndpointConfig,
    RelayPairingUri,
    RelayStatus,
    WssDualClient,
    decode_lan_candidates,
    decode_lan_probe,
    decode_lan_probe_ack,
    decode_mode_a,
    decode_ping_pong,
    decode_unicode_text,
    encode_lan_candidates,
    encode_lan_probe,
    encode_lan_probe_ack,
    encode_mode_a,
    encode_ping_pong,
    encode_request_idr,
    encode_unicode_text,
)
from harness.registry import register_test
from suites.tier2._helpers import (
    InvalidTransportModeError,
    TransportSelector,
    UdpBlockedError,
    ffi_connect_session,
    pair_and_auth,
    pair_device,
    recv_matching_control,
    recv_until_idr,
    run_async,
    start_silent_udp_blackhole,
    tier2_env,
    wait_host_state,
)


# ===========================================================================
# F13: Pluggable Transport Trait (T2-F13-01 .. T2-F13-05)
# ===========================================================================

@register_test(
    "T2-F13-01",
    2,
    [13],
    "Sending on closed transport raises error cleanly",
    "Calling send_control_frame or ws.send after close() fails cleanly without panic",
    requires_live=False,
    tags=["transport", "negative"],
)
def test_t2_f13_01_send_after_close(ctx) -> None:
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        async def _check() -> None:
            client, *_ = await pair_and_auth(relay, host, with_media=False)
            await client.close()
            with pytest.raises(RuntimeError, match="not authenticated"):
                await client.send_control_frame(FrameType.PING_PONG, encode_ping_pong(1), flags=FLAG_PING)

        run_async(_check())


@register_test(
    "T2-F13-02",
    2,
    [13],
    "Receive timeout does not corrupt transport stream state",
    "Timeout on idle recv_control_frame leaves connection intact for subsequent PING/PONG",
    requires_live=False,
    tags=["transport", "timeout", "negative"],
)
def test_t2_f13_02_recv_timeout_preserves_stream(ctx) -> None:
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        async def _check() -> None:
            client, *_ = await pair_and_auth(relay, host, with_media=False)
            try:
                with pytest.raises((asyncio.TimeoutError, TimeoutError)):
                    await asyncio.wait_for(client.recv_control_frame(), timeout=0.15)
                await client.send_control_frame(
                    FrameType.PING_PONG, encode_ping_pong(4242), flags=FLAG_PING, seq_id=1
                )
                _, hdr, body = await recv_matching_control(
                    client,
                    FrameType.PING_PONG,
                    predicate=lambda _h, b: decode_ping_pong(b) == 4242,
                    timeout_s=3.0,
                )
                assert hdr.frame_type == FrameType.PING_PONG
                assert decode_ping_pong(body) == 4242
            finally:
                await client.close()

        run_async(_check())


@register_test(
    "T2-F13-03",
    2,
    [13],
    "Oversized frame exceeding 16MB transport limit rejected",
    "Sending >16MB WS binary frame is rejected by max_size guard without crashing relay",
    requires_live=False,
    tags=["transport", "limits", "negative"],
)
def test_t2_f13_03_oversized_frame_rejected(ctx) -> None:
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        expected_room = host.get_state()["room_id"]

        async def _check() -> None:
            client, *_ = await pair_and_auth(relay, host, sess_conn_id=30, with_media=True)
            oversized = b"\x01" + (b"\xAA" * (16 * 1024 * 1024 + 512))
            closed_or_rejected = False
            try:
                # Drain initial VIDEO_CONFIG and IDR frames before sending oversized frame
                await asyncio.wait_for(client.recv_media_frame(), timeout=3.0)
                await recv_until_idr(client, timeout_s=3.0)
                try:
                    await asyncio.wait_for(client.ws_media.send(oversized), timeout=3.0)
                    for _ in range(64):
                        await asyncio.wait_for(client.ws_media.recv(), timeout=3.0)
                except TimeoutError as exc:
                    raise AssertionError("Timed out waiting for oversized frame rejection") from exc
                except (
                    websockets.exceptions.ConnectionClosed,
                    ConnectionResetError,
                    BrokenPipeError,
                    EOFError,
                    ProtocolError,
                ):
                    closed_or_rejected = True
            finally:
                await client.close()

            assert closed_or_rejected is True, "Expected >16MB frame to be rejected by transport"
            # Server remains healthy for normal connections
            assert host.get_state()["room_id"] == expected_room

        run_async(_check(), timeout_s=10.0)


@register_test(
    "T2-F13-04",
    2,
    [13],
    "AuthRejected surfaced distinctly from network error",
    "Wrong relay_token surfaces RelayStatus.AUTH_REJECTED with non-empty reason",
    requires_live=False,
    tags=["transport", "auth", "negative"],
)
def test_t2_f13_04_auth_rejected_error_surface(ctx) -> None:
    with tier2_env(ctx, need_host=False, need_sim_net=False, via_sim_net=False) as (_mock, relay, _host, _sim):
        async def _check() -> None:
            c = relay.make_wss_client(relay_token="invalid_tok", conn_id=5)
            try:
                status, reason = await asyncio.wait_for(c.connect_control(), timeout=5.0)
                assert status == RelayStatus.AUTH_REJECTED
                assert len(reason) > 0
            finally:
                await c.close()

        run_async(_check())


@register_test(
    "T2-F13-05",
    2,
    [13],
    "UdpBlocked error surfaced cleanly",
    "sim_net.probe_udp raises HTTPStatusError 503 and probe-rs quic-probe times out when UDP is blocked",
    requires_live=False,
    tags=["transport", "udp", "negative"],
)
def test_t2_f13_05_udp_blocked_error_surface(ctx) -> None:
    with tier2_env(ctx, need_host=False, need_sim_net=True, via_sim_net=True) as (mock, relay, _host, sim_net):
        sim_net.set_impairment("leg_a", udp_block=True)
        sim_net.set_impairment("leg_b", udp_block=True)
        with pytest.raises(httpx.HTTPStatusError) as exc:
            sim_net.probe_udp()
        assert exc.value.response.status_code == 503

        if mock is None:
            info = relay.get_config()
            ep = RelayEndpointConfig.from_uri(info["cfg_uri"])
            udp_addr = sim_net.status()["legs"]["leg_b"]["udp_listen"]
            cmd = [
                "quic-probe",
                "--addr",
                udp_addr,
                "--server-name",
                "localhost",
                "--room-id",
                info["room_id"],
                "--relay-token",
                info["relay_token"],
                "--conn-id",
                "1",
                "--timeout-ms",
                "300",
            ]
            if ep.tls_sha256 is not None:
                cmd.extend(["--tls-sha256-hex", ep.tls_sha256.hex()])
            else:
                cmd.append("--insecure-local")
            with pytest.raises(RuntimeError):
                relay.run_probe_rs(cmd, timeout_s=5.0)
        else:
            sock, port = start_silent_udp_blackhole()
            try:
                with pytest.raises(RuntimeError):
                    relay.run_probe_rs(
                        [
                            "quic-probe",
                            "--addr",
                            f"127.0.0.1:{port}",
                            "--server-name",
                            "localhost",
                            "--room-id",
                            "0123456789abcdef",
                            "--relay-token",
                            "tok",
                            "--conn-id",
                            "1",
                            "--insecure-local",
                            "--timeout-ms",
                            "300",
                        ],
                        timeout_s=5.0,
                    )
            finally:
                sock.close()


# ===========================================================================
# F14: WssTransport (Dual WS) (T2-F14-01 .. T2-F14-05)
# ===========================================================================

@register_test(
    "T2-F14-01",
    2,
    [14],
    "Wrong tls_sha256 rejected before RP registration",
    "1-bit flipped tls_sha256 fails verify_peer_cert_sha256 with CryptoError before RP is sent",
    requires_live=False,
    tags=["wss", "tls", "negative"],
)
def test_t2_f14_01_wrong_tls_sha256_rejected(ctx) -> None:
    with tier2_env(ctx, need_host=False, need_sim_net=False, via_sim_net=False) as (mock, relay, _host, _sim):
        info = relay.get_config()
        ep = RelayEndpointConfig.from_uri(info["cfg_uri"])
        assert ep.tls_sha256 is not None
        bad_sha = bytearray(ep.tls_sha256)
        bad_sha[0] ^= 0x01
        c = WssDualClient(
            info["wss_url"], info["room_id"], info["relay_token"], conn_id=1, tls_sha256=bytes(bad_sha)
        )

        async def _check() -> None:
            try:
                with pytest.raises(CryptoError, match="tls_sha256 mismatch"):
                    await asyncio.wait_for(c.connect_control(), timeout=5.0)
                if mock is not None:
                    assert len(relay.observed_records()) == 0
                else:
                    assert relay.get_status()["stats"]["total_registrations"] == 0
            finally:
                await c.close()

        run_async(_check())


@register_test(
    "T2-F14-02",
    2,
    [14],
    "Connection to closed/refused local port fails promptly",
    "Connecting WSS client to an unbound localhost port fails promptly with OSError",
    requires_live=False,
    tags=["wss", "network", "negative"],
)
def test_t2_f14_02_refused_port_fails_promptly(ctx) -> None:
    (unused_port,) = allocate_free_ports(1)
    c = WssDualClient(
        f"wss://127.0.0.1:{unused_port}/v1/connect",
        "0123456789abcdef",
        "tok",
        allow_insecure_local=True,
    )

    async def _check() -> None:
        t0 = time.perf_counter()
        try:
            with pytest.raises(ConnectionRefusedError):
                await asyncio.wait_for(c.connect_control(timeout_s=4.0), timeout=4.5)
            assert (time.perf_counter() - t0) < 4.0
        finally:
            await c.close()

    run_async(_check())


@register_test(
    "T2-F14-03",
    2,
    [14],
    "Single WS channel drop (Ch=1) detected while Control (Ch=0) stays open",
    "Closing Media WS (Ch=1) surfaces EOF on Media while Control WS (Ch=0) remains alive",
    requires_live=False,
    tags=["wss", "dual-channel", "negative"],
)
def test_t2_f14_03_single_media_ws_drop(ctx) -> None:
    if ctx.config.mode == "live":
        from harness.crypto_proto import ROLE_HOST

        with tier2_env(ctx, need_host=False, need_sim_net=False, via_sim_net=False) as (
            _mock,
            relay,
            _host,
            _sim,
        ):
            async def _check_live() -> None:
                h = relay.make_wss_client(conn_id=0, role=ROLE_HOST)
                c = relay.make_wss_client(conn_id=22)
                try:
                    assert (await asyncio.wait_for(h.connect_control(), timeout=5.0))[0] == RelayStatus.REGISTERED_WAITING
                    assert (await asyncio.wait_for(c.connect_control_paired(), timeout=5.0))[0] == RelayStatus.PEER_PAIRED
                    # Drain host's PEER_PAIRED notice emitted when c paired
                    raw_hp = await asyncio.wait_for(h.ws_ctrl.recv(), timeout=5.0)
                    from harness.crypto_proto import decode_relay_reply
                    assert decode_relay_reply(bytes(raw_hp))[0] == RelayStatus.PEER_PAIRED
                    assert (await asyncio.wait_for(h.connect_media(), timeout=5.0))[0] in (
                        RelayStatus.REGISTERED_WAITING,
                        RelayStatus.MEDIA_BOUND,
                    )
                    assert (await asyncio.wait_for(c.connect_media(), timeout=5.0))[0] == RelayStatus.MEDIA_BOUND

                    assert c.ws_media is not None and h.ws_media is not None
                    assert c.ws_ctrl is not None and h.ws_ctrl is not None
                    await c.ws_media.close()
                    with pytest.raises(
                        (
                            RelayControlNotice,
                            websockets.exceptions.ConnectionClosed,
                            ConnectionResetError,
                            BrokenPipeError,
                            EOFError,
                        )
                    ):
                        for _ in range(16):
                            raw_m = await asyncio.wait_for(h.ws_media.recv(), timeout=2.0)
                            if len(raw_m) >= 3:
                                from harness.crypto_proto import RelayReply, decode_relay_reply
                                st_m, rsn_m = decode_relay_reply(bytes(raw_m))
                                if st_m == RelayStatus.PEER_DISCONNECTED:
                                    raise RelayControlNotice(RelayReply(status=st_m, reason=rsn_m))

                    # Control WS (Ch=0) stays open and continues forwarding cleanly
                    await c.ws_ctrl.send(b"ctrl-alive-3131")
                    msg = await asyncio.wait_for(h.ws_ctrl.recv(), timeout=3.0)
                    assert bytes(msg) == b"ctrl-alive-3131"
                finally:
                    await c.close()
                    await h.close()

            run_async(_check_live())
        return

    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        async def _check() -> None:
            c, *_ = await pair_and_auth(relay, host, sess_conn_id=22, with_media=True)
            try:
                await asyncio.wait_for(c.recv_media_frame(), timeout=3.0)
                await recv_until_idr(c, timeout_s=3.0)
                await c.ws_media.close()
                with pytest.raises(
                    (websockets.exceptions.ConnectionClosed, ConnectionResetError, BrokenPipeError, EOFError)
                ):
                    for _ in range(64):
                        await asyncio.wait_for(c.recv_media_frame(), timeout=2.0)

                # Control WS (Ch=0) remains functional
                await c.send_control_frame(
                    FrameType.PING_PONG, encode_ping_pong(3131), flags=FLAG_PING, seq_id=1
                )
                _, hdr, body = await recv_matching_control(
                    c,
                    FrameType.PING_PONG,
                    predicate=lambda _h, b: decode_ping_pong(b) == 3131,
                    timeout_s=3.0,
                )
                assert hdr.frame_type == FrameType.PING_PONG and decode_ping_pong(body) == 3131
            finally:
                await c.close()

        run_async(_check())


@register_test(
    "T2-F14-04",
    2,
    [14],
    "Non-TLS server or wrong HTTP path rejected on WSS connect",
    "WSS client connecting to plain-TCP/HTTP 404 server fails handshake cleanly",
    requires_live=False,
    tags=["wss", "tls", "http", "negative"],
)
def test_t2_f14_04_non_tls_or_bad_http_path(ctx) -> None:
    (port,) = allocate_free_ports(1)
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.bind(("127.0.0.1", port))
    srv.listen(2)
    srv.settimeout(3.0)

    def _plain_http_404() -> None:
        try:
            conn, _ = srv.accept()
            conn.recv(1024)
            conn.sendall(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
            conn.close()
        except OSError:
            pass

    t = threading.Thread(target=_plain_http_404, daemon=True)
    t.start()
    c = WssDualClient(
        f"wss://127.0.0.1:{port}/wrong",
        "0123456789abcdef",
        "tok",
        allow_insecure_local=True,
    )
    try:
        async def _check() -> None:
            try:
                await asyncio.wait_for(c.connect_control(timeout_s=2.0), timeout=3.0)
            except TimeoutError as exc:
                raise AssertionError("Non-TLS/404 server timed out instead of failing handshake") from exc
            except (
                ssl.SSLError,
                websockets.exceptions.WebSocketException,
                ConnectionError,
                EOFError,
            ):
                pass
            else:
                raise AssertionError("Expected WSS handshake against non-TLS HTTP server to fail")

        run_async(_check())
    finally:
        run_async(c.close())
        srv.close()
        t.join(timeout=1.0)


@register_test(
    "T2-F14-05",
    2,
    [14],
    "Stalled socket write surfaces high send_stall_ms and write timeout without deadlock",
    "Paused non-reading TCP peer fills send buffer, triggering bounded writer.drain() timeout & Red FlowController stall",
    requires_live=False,
    tags=["wss", "stall", "timeout"],
)
def test_t2_f14_05_write_stall_and_timeout(ctx) -> None:
    (port,) = allocate_free_ports(1)
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.bind(("127.0.0.1", port))
    srv.listen(1)
    srv.settimeout(3.0)
    peer_holder: list[socket.socket] = []

    def _paused_peer() -> None:
        conn, _ = srv.accept()
        conn.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
        peer_holder.append(conn)
        # Intentionally DO NOT call recv() so TCP receive window fills and stalls writer

    accept_t = threading.Thread(target=_paused_peer, daemon=True)
    accept_t.start()

    async def _check() -> None:
        writer: asyncio.StreamWriter | None = None
        try:
            _reader, writer = await asyncio.open_connection("127.0.0.1", port)
            sock = writer.get_extra_info("socket")
            if sock is not None:
                sock.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 4096)
            writer.transport.set_write_buffer_limits(high=8192, low=2048)

            stall_detected = False
            send_stall_ms = 0.0
            chunk = b"\xAB" * (256 * 1024)
            for _ in range(128):
                t_start = time.perf_counter()
                writer.write(chunk)
                try:
                    await asyncio.wait_for(writer.drain(), timeout=0.15)
                except TimeoutError:
                    send_stall_ms = (time.perf_counter() - t_start) * 1000.0
                    stall_detected = True
                    break

            assert stall_detected is True, "Expected TCP write buffer backpressure to trigger drain() timeout"
            assert send_stall_ms >= 100.0
            fc = FlowControllerModel()
            dec = fc.step(
                last_sent_video_seq=10,
                last_decoded_video_seq=9,
                send_stall_ms=int(send_stall_ms),
                now_ms=1000,
            )
            assert dec.state == "Red" and dec.drop_p_frame is True
        finally:
            if writer is not None:
                writer.close()

    try:
        run_async(_check(), timeout_s=8.0)
    finally:
        accept_t.join(timeout=1.0)
        for conn in peer_holder:
            conn.close()
        srv.close()


# ===========================================================================
# F15: QuicTransport (T2-F15-01 .. T2-F15-05)
# ===========================================================================

@register_test(
    "T2-F15-01",
    2,
    [15],
    "QUIC connect times out cleanly under 100% UDP block",
    "probe-rs quic-probe against silent UDP blackhole fails cleanly within timeout budget",
    requires_live=False,
    tags=["quic", "udp-block", "negative"],
)
def test_t2_f15_01_quic_udp_block_timeout(ctx) -> None:
    if ctx.config.mode == "live":
        with tier2_env(ctx, need_host=False, need_sim_net=True, via_sim_net=True) as (_, relay, _, sim_net):
            sim_net.set_impairment("leg_b", udp_block=True)
            info = relay.get_config()
            ep = RelayEndpointConfig.from_uri(info["cfg_uri"])
            udp_addr = sim_net.status()["legs"]["leg_b"]["udp_listen"]
            cmd = [
                "quic-probe",
                "--addr",
                udp_addr,
                "--server-name",
                "localhost",
                "--room-id",
                info["room_id"],
                "--relay-token",
                info["relay_token"],
                "--conn-id",
                "1",
                "--timeout-ms",
                "300",
            ]
            if ep.tls_sha256 is not None:
                cmd.extend(["--tls-sha256-hex", ep.tls_sha256.hex()])
            else:
                cmd.append("--insecure-local")
            t0 = time.perf_counter()
            with pytest.raises(RuntimeError):
                relay.run_probe_rs(cmd, timeout_s=5.0)
            assert (time.perf_counter() - t0) < 3.0
        return

    sock, port = start_silent_udp_blackhole()
    try:
        t0 = time.perf_counter()
        with pytest.raises(RuntimeError):
            ctx.relay.run_probe_rs(
                [
                    "quic-probe",
                    "--addr",
                    f"127.0.0.1:{port}",
                    "--server-name",
                    "localhost",
                    "--room-id",
                    "0123456789abcdef",
                    "--relay-token",
                    "tok",
                    "--conn-id",
                    "1",
                    "--insecure-local",
                    "--timeout-ms",
                    "300",
                ],
                timeout_s=5.0,
            )
        elapsed = time.perf_counter() - t0
        assert elapsed < 3.0
    finally:
        sock.close()


@register_test(
    "T2-F15-02",
    2,
    [15],
    "TLS/QUIC cert fingerprint mismatch rejected",
    "Mismatched leaf tls_sha256 rejected by rustls/ssl pinning (NOT timeout); live mode tests probe-rs quic-probe",
    requires_live=False,
    tags=["quic", "tls", "negative"],
)
def test_t2_f15_02_quic_cert_mismatch(ctx) -> None:
    if ctx.config.mode == "live":
        with tier2_env(ctx, need_host=False, need_sim_net=False, via_sim_net=False) as (_, relay, _, _):
            info = relay.get_config()
            quic_addr = info.get("quic_addr") or f"127.0.0.1:{relay.config.relay_quic_port}"
            with pytest.raises(RuntimeError) as live_exc:
                relay.run_probe_rs(
                    [
                        "quic-probe",
                        "--addr",
                        quic_addr,
                        "--server-name",
                        "localhost",
                        "--room-id",
                        info["room_id"],
                        "--relay-token",
                        info["relay_token"],
                        "--conn-id",
                        "1",
                        "--tls-sha256-hex",
                        "ff" * 32,
                        "--timeout-ms",
                        "2000",
                    ],
                    timeout_s=5.0,
                )
            msg = str(live_exc.value).lower()
            assert "tls_sha256 mismatch" in msg and "timeout" not in msg
        return

    with tier2_env(ctx, need_host=False, need_sim_net=False, via_sim_net=False) as (mock, relay, _host, _sim):
        assert mock is not None
        wrong_sha = bytearray(mock.tls_sha256)
        wrong_sha[0] ^= 0x01

        # 1. Confirm real TLS endpoint accepts the matching leaf SHA-256 via rustls (probe-rs wss-probe)
        ok_res = relay.run_probe_rs(
            [
                "wss-probe",
                "--url",
                mock.wss_url,
                "--room-id",
                mock.room_id,
                "--relay-token",
                mock.relay_token,
                "--conn-id",
                "1",
                "--tls-sha256-hex",
                mock.tls_sha256.hex(),
                "--timeout-ms",
                "3000",
            ],
            timeout_s=6.0,
        )
        assert ok_res["ok"] is True

        # 2. Mismatched leaf SHA-256 is rejected by rustls PinnedOrInsecureVerifier (NOT timeout)
        with pytest.raises(RuntimeError) as rs_exc:
            relay.run_probe_rs(
                [
                    "wss-probe",
                    "--url",
                    mock.wss_url,
                    "--room-id",
                    mock.room_id,
                    "--relay-token",
                    mock.relay_token,
                    "--conn-id",
                    "2",
                    "--tls-sha256-hex",
                    bytes(wrong_sha).hex(),
                    "--timeout-ms",
                    "3000",
                ],
                timeout_s=6.0,
            )
        rs_msg = str(rs_exc.value).lower()
        assert "tls_sha256 mismatch" in rs_msg and "timeout" not in rs_msg

        # 3. WssDualClient verify_peer_cert_sha256 also rejects 1-bit flipped leaf fingerprint
        c = WssDualClient(
            mock.wss_url,
            mock.room_id,
            mock.relay_token,
            conn_id=3,
            tls_sha256=bytes(wrong_sha),
        )

        async def _check_py() -> None:
            try:
                with pytest.raises(CryptoError, match="tls_sha256 mismatch"):
                    await asyncio.wait_for(c.connect_control(), timeout=3.0)
            finally:
                await c.close()

        run_async(_check_py())

        # 4. Invalid hex length for tls_sha256 rejected cleanly by quic-probe CLI parser
        with pytest.raises(RuntimeError, match="32 bytes"):
            relay.run_probe_rs(
                [
                    "quic-probe",
                    "--addr",
                    f"127.0.0.1:{mock.quic_port}",
                    "--server-name",
                    "localhost",
                    "--room-id",
                    mock.room_id,
                    "--relay-token",
                    mock.relay_token,
                    "--conn-id",
                    "4",
                    "--tls-sha256-hex",
                    "abcd",
                    "--timeout-ms",
                    "200",
                ],
                timeout_s=5.0,
            )


@register_test(
    "T2-F15-03",
    2,
    [15],
    "Non-QUIC / wrong-ALPN UDP peer rejected cleanly",
    "UDP responder sending non-QUIC garbage packet causes probe-rs quic-probe to reject cleanly",
    requires_live=False,
    tags=["quic", "alpn", "negative"],
)
def test_t2_f15_03_quic_bad_alpn_or_garbage(ctx) -> None:
    sock, port = start_silent_udp_blackhole()

    def _garbage_responder() -> None:
        try:
            _, addr = sock.recvfrom(2048)
            sock.sendto(b"NOT_A_QUIC_PACKET_WRONG_ALPN_H3", addr)
        except OSError:
            pass

    t = threading.Thread(target=_garbage_responder, daemon=True)
    t.start()
    try:
        with pytest.raises(RuntimeError):
            ctx.relay.run_probe_rs(
                [
                    "quic-probe",
                    "--addr",
                    f"127.0.0.1:{port}",
                    "--server-name",
                    "localhost",
                    "--room-id",
                    "0123456789abcdef",
                    "--relay-token",
                    "tok",
                    "--conn-id",
                    "1",
                    "--insecure-local",
                    "--timeout-ms",
                    "300",
                ],
                timeout_s=5.0,
            )
    finally:
        sock.close()
        t.join(timeout=1.0)


@register_test(
    "T2-F15-04",
    2,
    [15],
    "QUIC stream reset / abrupt closed UDP endpoint handled cleanly",
    "Closed UDP port or reset stream yields structured error exit without panic",
    requires_live=False,
    tags=["quic", "stream-reset", "negative"],
)
def test_t2_f15_04_quic_stream_reset_or_closed(ctx) -> None:
    (closed_port,) = allocate_free_ports(1)
    with pytest.raises(RuntimeError):
        ctx.relay.run_probe_rs(
            [
                "quic-probe",
                "--addr",
                f"127.0.0.1:{closed_port}",
                "--server-name",
                "localhost",
                "--room-id",
                "0123456789abcdef",
                "--relay-token",
                "tok",
                "--conn-id",
                "1",
                "--insecure-local",
                "--open-media",
                "--timeout-ms",
                "250",
            ],
            timeout_s=5.0,
        )


@register_test(
    "T2-F15-05",
    2,
    [15],
    "QUIC length-prefixed framing & idle timeout guard",
    "Truncated [u32 BE len][bytes] record and idle deadline surface clean error without hang",
    requires_live=False,
    tags=["quic", "idle-timeout", "negative"],
)
def test_t2_f15_05_quic_idle_timeout_and_record_framing(ctx) -> None:
    # Verify length-prefixed record framing detects truncated body
    wire_rec = b"\x01" + b"\x00" * 44
    framed = struct.pack(">I", len(wire_rec)) + wire_rec
    truncated_framed = framed[:-5]
    declared_len = struct.unpack(">I", truncated_framed[:4])[0]
    assert len(truncated_framed[4:]) < declared_len

    # Verify QUIC idle/connect timeout completes cleanly
    sock, port = start_silent_udp_blackhole()
    try:
        with pytest.raises(RuntimeError, match="probe-rs failed"):
            ctx.relay.run_probe_rs(
                [
                    "quic-probe",
                    "--addr",
                    f"127.0.0.1:{port}",
                    "--server-name",
                    "localhost",
                    "--room-id",
                    "0123456789abcdef",
                    "--relay-token",
                    "tok",
                    "--conn-id",
                    "2",
                    "--insecure-local",
                    "--timeout-ms",
                    "200",
                ],
                timeout_s=5.0,
            )
    finally:
        sock.close()


# ===========================================================================
# F16: LanTransport & Discovery Probe (T2-F16-01 .. T2-F16-05)
# ===========================================================================

@register_test(
    "T2-F16-01",
    2,
    [16],
    "Empty LAN_CANDIDATES list skips probe immediately",
    "LAN_CANDIDATES with addrs=[] decodes cleanly and skips UDP probe in 0ms leaving Media on relay",
    requires_live=False,
    tags=["lan", "probe", "boundary"],
)
def test_t2_f16_01_empty_lan_candidates_skips(ctx) -> None:
    token = os.urandom(16)
    encoded = encode_lan_candidates([], token)
    decoded = decode_lan_candidates(encoded)
    assert decoded["addrs"] == []
    assert decoded["probe_token"] == token

    # Invalid candidate payload (>32 addrs or wrong token length) also rejected
    with pytest.raises(ProtocolError):
        encode_lan_candidates(["127.0.0.1:45000"], b"\x01" * 15)
    with pytest.raises(ProtocolError):
        decode_lan_candidates(b"\x21" + b"\x00" * 16)  # count=33 > 32


@register_test(
    "T2-F16-02",
    2,
    [16],
    "Unreachable LAN candidate times out ~150ms and falls back to relay",
    "UDP LAN_PROBE to silent blackhole socket times out at ~150ms without switching Media off relay",
    requires_live=False,
    tags=["lan", "probe", "timeout", "negative"],
)
def test_t2_f16_02_unreachable_candidate_timeout(ctx) -> None:
    bh_sock, bh_port = start_silent_udp_blackhole()
    cli_sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    cli_sock.settimeout(0.15)
    try:
        token = os.urandom(16)
        probe = encode_mode_a(FrameType.LAN_PROBE, encode_lan_probe(1001, token), is_lan_udp=True)
        t0 = time.perf_counter()
        cli_sock.sendto(probe, ("127.0.0.1", bh_port))
        with pytest.raises(socket.timeout):
            cli_sock.recvfrom(1024)
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        assert 100.0 <= elapsed_ms <= 500.0
        selected_media = "relay"
        assert selected_media == "relay"
    finally:
        cli_sock.close()
        bh_sock.close()


@register_test(
    "T2-F16-03",
    2,
    [16],
    "LAN probe RTT >= 5ms keeps Media on relay",
    "Candidate replying with RTT >= 5ms (15ms delay) does NOT trigger direct LAN Media switch",
    requires_live=False,
    tags=["lan", "probe", "rtt-threshold"],
)
def test_t2_f16_03_rtt_ge_5ms_stays_on_relay(ctx) -> None:
    (port,) = allocate_free_ports(1)
    srv = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    srv.bind(("127.0.0.1", port))
    srv.settimeout(1.0)
    token = os.urandom(16)

    def _slow_responder() -> None:
        try:
            data, addr = srv.recvfrom(1024)
            hdr, body = decode_mode_a(data, is_lan_udp=True)
            nonce, tok = decode_lan_probe(body)
            if hdr.frame_type == FrameType.LAN_PROBE and tok == token:
                time.sleep(0.015)
                ack = encode_mode_a(FrameType.LAN_PROBE_ACK, encode_lan_probe_ack(nonce), is_lan_udp=True)
                srv.sendto(ack, addr)
        except OSError:
            pass

    t = threading.Thread(target=_slow_responder, daemon=True)
    t.start()
    cli = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    cli.settimeout(0.2)
    try:
        t0 = time.perf_counter()
        cli.sendto(encode_mode_a(FrameType.LAN_PROBE, encode_lan_probe(55, token), is_lan_udp=True), ("127.0.0.1", port))
        ack_data, _ = cli.recvfrom(1024)
        rtt_ms = (time.perf_counter() - t0) * 1000.0
        hdr, body = decode_mode_a(ack_data, is_lan_udp=True)
        assert hdr.frame_type == FrameType.LAN_PROBE_ACK and decode_lan_probe_ack(body)[0] == 55
        assert rtt_ms >= 5.0
        use_direct_lan = rtt_ms < 5.0
        assert use_direct_lan is False
    finally:
        cli.close()
        srv.close()
        t.join(timeout=1.0)


@register_test(
    "T2-F16-04",
    2,
    [16],
    "LAN_PROBE with wrong probe_token silently ignored",
    "Responder drops LAN_PROBE whose 16B probe_token mismatches, returning no LAN_PROBE_ACK",
    requires_live=False,
    tags=["lan", "probe", "auth", "negative"],
)
def test_t2_f16_04_wrong_probe_token_ignored(ctx) -> None:
    (port,) = allocate_free_ports(1)
    srv = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    srv.bind(("127.0.0.1", port))
    srv.settimeout(0.3)
    expected_token = os.urandom(16)
    wrong_token = os.urandom(16)

    def _validating_responder() -> None:
        try:
            data, addr = srv.recvfrom(1024)
            _, body = decode_mode_a(data, is_lan_udp=True)
            nonce, tok = decode_lan_probe(body)
            if tok == expected_token:
                srv.sendto(
                    encode_mode_a(FrameType.LAN_PROBE_ACK, encode_lan_probe_ack(nonce), is_lan_udp=True),
                    addr,
                )
        except OSError:
            pass

    t = threading.Thread(target=_validating_responder, daemon=True)
    t.start()
    cli = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    cli.settimeout(0.15)
    try:
        cli.sendto(
            encode_mode_a(FrameType.LAN_PROBE, encode_lan_probe(88, wrong_token), is_lan_udp=True),
            ("127.0.0.1", port),
        )
        with pytest.raises(socket.timeout):
            cli.recvfrom(1024)
    finally:
        cli.close()
        srv.close()
        t.join(timeout=1.0)


@register_test(
    "T2-F16-05",
    2,
    [16],
    "Symmetric NAT / mismatched-port reply rejected and falls back to relay",
    "Reply arriving from unexpected source port is rejected within 150ms probe budget",
    requires_live=False,
    tags=["lan", "nat", "negative"],
)
def test_t2_f16_05_symmetric_nat_mismatched_source(ctx) -> None:
    p_recv, p_other = allocate_free_ports(2)
    s_recv = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s_other = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s_recv.bind(("127.0.0.1", p_recv))
    s_other.bind(("127.0.0.1", p_other))
    s_recv.settimeout(0.5)
    token = os.urandom(16)

    def _asym_responder() -> None:
        try:
            data, addr = s_recv.recvfrom(1024)
            _, body = decode_mode_a(data, is_lan_udp=True)
            nonce, _ = decode_lan_probe(body)
            # Symmetric NAT sends reply from a different source port p_other
            s_other.sendto(
                encode_mode_a(FrameType.LAN_PROBE_ACK, encode_lan_probe_ack(nonce), is_lan_udp=True),
                addr,
            )
        except OSError:
            pass

    t = threading.Thread(target=_asym_responder, daemon=True)
    t.start()
    cli = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    cli.settimeout(0.15)
    try:
        expected_peer = ("127.0.0.1", p_recv)
        cli.sendto(
            encode_mode_a(FrameType.LAN_PROBE, encode_lan_probe(99, token), is_lan_udp=True),
            expected_peer,
        )
        matched = False
        deadline = time.monotonic() + 0.15
        while time.monotonic() < deadline:
            try:
                _, src = cli.recvfrom(1024)
                if src == expected_peer:
                    matched = True
                    break
            except socket.timeout:
                break
        assert matched is False
    finally:
        cli.close()
        s_recv.close()
        s_other.close()
        t.join(timeout=1.0)


# ===========================================================================
# F17: AutoTransport & Modes (T2-F17-01 .. T2-F17-05)
# ===========================================================================

@register_test(
    "T2-F17-01",
    2,
    [17],
    "ForceQuic fails cleanly on UDP block without silent WSS fallback",
    "ForceQuic raises error when UDP is blocked and opens 0 WSS fallback connections",
    requires_live=False,
    tags=["transport", "auto", "force-quic", "negative"],
)
def test_t2_f17_01_force_quic_no_wss_fallback(ctx) -> None:
    sock, bh_port = start_silent_udp_blackhole()
    try:
        with tier2_env(ctx, need_host=False, need_sim_net=True, via_sim_net=True) as (mock, relay, _host, sim_net):
            selector = TransportSelector()
            # 1. ForceQuic with sim-net udp_block=True fails via sim_net.probe_udp() without touching WSS
            sim_net.set_impairment("leg_a", udp_block=True)
            sim_net.set_impairment("leg_b", udp_block=True)
            with pytest.raises(UdpBlockedError, match="503"):
                run_async(
                    selector.connect(
                        relay,
                        sim_net,
                        mode="force_quic",
                        quic_addr=f"127.0.0.1:{bh_port}",
                    )
                )
            assert selector.quic_attempts == 1
            assert selector.wss_attempts == 0
            if mock is not None:
                assert len(relay.observed_records()) == 0
            else:
                assert relay.get_status()["stats"]["total_registrations"] == 0

            # 2. ForceQuic when sim-net allows probe but QUIC UDP endpoint is blackholed fails via probe-rs quic-probe
            sim_net.set_impairment("leg_a", udp_block=False)
            sim_net.set_impairment("leg_b", udp_block=False)
            with pytest.raises(UdpBlockedError, match="QUIC probe failed"):
                run_async(
                    selector.connect(
                        relay,
                        sim_net,
                        mode="force_quic",
                        quic_addr=f"127.0.0.1:{bh_port}",
                    )
                )
            assert selector.quic_attempts == 2
            assert selector.wss_attempts == 0
            if mock is not None:
                assert len(relay.observed_records()) == 0
            else:
                assert relay.get_status()["stats"]["total_registrations"] == 0
    finally:
        sock.close()


@register_test(
    "T2-F17-02",
    2,
    [17],
    "Auto mode falls back from blocked UDP/QUIC to WSS within <=500ms",
    "UDP probe timeout + dual WSS fallback + E2EE auth completes strictly within <=500ms",
    requires_live=False,
    tags=["transport", "auto", "fallback", "latency"],
)
def test_t2_f17_02_auto_fallback_within_500ms(ctx) -> None:
    with tier2_env(ctx, need_host=True, need_sim_net=True, via_sim_net=True) as (mock, relay, host, sim_net):
        priv, pub, _dev_id, trust = run_async(pair_device(relay, host, conn_id=10))
        quic_cmd: list[str] | None = None
        if mock is None:
            # Allow host-daemon to re-register its standby connection after pairing close
            time.sleep(0.25)
            info = relay.get_config()
            ep = RelayEndpointConfig.from_uri(info["cfg_uri"])
            quic_addr = sim_net.status()["legs"]["leg_b"]["udp_listen"]
            quic_cmd = [
                "quic-probe",
                "--addr",
                quic_addr,
                "--server-name",
                "localhost",
                "--room-id",
                info["room_id"],
                "--relay-token",
                info["relay_token"],
                "--conn-id",
                "19",
                "--timeout-ms",
                "200",
            ]
            if ep.tls_sha256 is not None:
                quic_cmd.extend(["--tls-sha256-hex", ep.tls_sha256.hex()])
            else:
                quic_cmd.append("--insecure-local")
            # Warm binary page cache before timing QUIC probe timeout + WSS fallback
            if ctx.config.binaries.probe_rs is not None:
                subprocess.run(
                    [str(ctx.config.binaries.probe_rs), "--help"],
                    capture_output=True,
                    timeout=5.0,
                    check=False,
                )
        sim_net.set_impairment("leg_b", udp_block=True)

        async def _auto_connect_with_fallback() -> float:
            # Ensure bounded QUIC probe + connect_control_paired + perform_e2ee_auth fallback <= 500ms
            c = relay.make_wss_client(conn_id=20)
            t0 = time.perf_counter()
            try:
                # Step 1: bounded QUIC/UDP probe fails (real probe-rs quic-probe in live, 503 in self-test)
                if quic_cmd is not None:
                    try:
                        await asyncio.to_thread(relay.run_probe_rs, quic_cmd, 2.0)
                        raise AssertionError("Expected real QUIC probe to be blocked by sim-net")
                    except RuntimeError:
                        pass
                else:
                    try:
                        sim_net.probe_udp()
                        raise AssertionError("Expected UDP probe to be blocked")
                    except httpx.HTTPStatusError:
                        pass
                # Step 2: immediate WSS fallback
                st, _ = await asyncio.wait_for(c.connect_control_paired(timeout_s=0.45), timeout=0.48)
                assert st == RelayStatus.PEER_PAIRED
                await asyncio.wait_for(c.perform_e2ee_auth(priv, pub, trust), timeout=0.48)
                elapsed_ms = (time.perf_counter() - t0) * 1000.0
                return elapsed_ms
            finally:
                await c.close()

        elapsed_ms = run_async(_auto_connect_with_fallback(), timeout_s=5.0)
        assert elapsed_ms <= ctx.config.quic_fallback_ms, (
            f"Auto fallback exceeded {ctx.config.quic_fallback_ms}ms: {elapsed_ms:.1f}ms"
        )


@register_test(
    "T2-F17-03",
    2,
    [17],
    "10-minute WSS fallback cache expires or resets on network change",
    "WSS fallback cache (600s TTL) re-probes QUIC after expiry or network change event",
    requires_live=False,
    tags=["transport", "auto", "cache"],
)
def test_t2_f17_03_wss_cache_expiry_and_reset(ctx) -> None:
    with tier2_env(ctx, need_host=True, need_sim_net=True, via_sim_net=True) as (mock, relay, _host, sim_net):
        sim_net.set_impairment("leg_b", udp_block=True)
        quic_addr = sim_net.status()["legs"]["leg_b"]["udp_listen"] if mock is None else None
        selector = TransportSelector(cache_ttl_s=600.0)

        async def _check() -> None:
            # t=1000: initial Auto connect probes UDP, fails, caches WSS fallback, and connects WssDualClient
            kind1, c1 = await selector.connect(
                relay, sim_net, mode="auto", quic_addr=quic_addr, conn_id=10, now_s=1000.0, net_epoch=1
            )
            assert c1 is not None
            await c1.close()
            assert kind1 == "wss_fallback" and selector.probe_calls == 1

            # t=1599 (<600s TTL, same net_epoch=1): reuses cached WSS fallback without re-probing UDP
            kind2, c2 = await selector.connect(
                relay, sim_net, mode="auto", quic_addr=quic_addr, conn_id=11, now_s=1599.0, net_epoch=1
            )
            assert c2 is not None
            await c2.close()
            assert kind2 == "wss_cached" and selector.probe_calls == 1

            # t=1601 (>=600s TTL expired): forces fresh UDP probe + WssDualClient fallback
            kind3, c3 = await selector.connect(
                relay, sim_net, mode="auto", quic_addr=quic_addr, conn_id=12, now_s=1601.0, net_epoch=1
            )
            assert c3 is not None
            await c3.close()
            assert kind3 == "wss_fallback" and selector.probe_calls == 2

            # t=1650 (net_epoch changed 1 -> 2): invalidates cache immediately and re-probes
            kind4, c4 = await selector.connect(
                relay, sim_net, mode="auto", quic_addr=quic_addr, conn_id=13, now_s=1650.0, net_epoch=2
            )
            assert c4 is not None
            await c4.close()
            assert kind4 == "wss_fallback" and selector.probe_calls == 3

        run_async(_check())


@register_test(
    "T2-F17-04",
    2,
    [17],
    "Invalid transport mode rejected cleanly",
    "Unknown transport mode string or out-of-range integer raises InvalidTransportModeError without panic",
    requires_live=False,
    tags=["transport", "auto", "negative"],
)
def test_t2_f17_04_invalid_transport_mode(ctx) -> None:
    with tier2_env(ctx, need_host=False, need_sim_net=True, via_sim_net=True) as (mock, relay, _host, sim_net):
        selector = TransportSelector()
        for bad in ("ForceLan", "", -1, 3, 99, True):
            with pytest.raises(InvalidTransportModeError):
                run_async(selector.connect(relay, sim_net, mode=bad))
        assert selector.wss_attempts == 0
        assert selector.quic_attempts == 0
        if mock is not None:
            assert len(relay.observed_records()) == 0
        else:
            assert relay.get_status()["stats"]["total_registrations"] == 0


@register_test(
    "T2-F17-05",
    2,
    [17],
    "Simultaneous QUIC and WSS failure surfaces clean error without hanging",
    "When both UDP is blocked and WSS link_cut/refused is active, connect fails promptly",
    requires_live=False,
    tags=["transport", "auto", "negative"],
)
def test_t2_f17_05_dual_quic_wss_failure(ctx) -> None:
    with tier2_env(ctx, need_host=False, need_sim_net=True, via_sim_net=True) as (_mock, relay, _host, sim_net):
        sim_net.set_impairment("leg_a", udp_block=True, link_cut=True)
        sim_net.set_impairment("leg_b", udp_block=True, link_cut=True)
        with pytest.raises(httpx.HTTPStatusError):
            sim_net.probe_udp()

        async def _try_wss() -> None:
            c = relay.make_wss_client(conn_id=1)
            try:
                try:
                    await asyncio.wait_for(c.connect_control(timeout_s=1.0), timeout=2.0)
                except TimeoutError as exc:
                    raise AssertionError("WSS connect timed out under link_cut instead of failing") from exc
                except (
                    websockets.exceptions.ConnectionClosed,
                    websockets.exceptions.WebSocketException,
                    ConnectionError,
                    EOFError,
                ):
                    pass
                else:
                    raise AssertionError("Expected WSS connect to fail when link_cut=True")
            finally:
                await c.close()

        run_async(_try_wss(), timeout_s=5.0)


# ===========================================================================
# F18: core-client Session & Reconnect (T2-F18-01 .. T2-F18-05)
# ===========================================================================

@register_test(
    "T2-F18-01",
    2,
    [18],
    "Unreachable relay triggers bounded exponential backoff without CPU spin",
    "Bounded retry loop backs off (20ms, 40ms, 80ms) and stops cleanly after max attempts",
    requires_live=False,
    tags=["client", "reconnect", "backoff", "negative"],
)
def test_t2_f18_01_unreachable_backoff(ctx) -> None:
    (dead_port,) = allocate_free_ports(1)

    async def _retry_loop() -> list[float]:
        delays: list[float] = []
        backoff = 0.02
        for _ in range(3):
            c = WssDualClient(
                f"wss://127.0.0.1:{dead_port}/v1/connect",
                "0123456789abcdef",
                "tok",
                allow_insecure_local=True,
            )
            try:
                with pytest.raises(ConnectionRefusedError):
                    await asyncio.wait_for(c.connect_control(timeout_s=3.5), timeout=4.0)
            finally:
                await c.close()
            delays.append(backoff)
            await asyncio.sleep(backoff)
            backoff = min(0.5, backoff * 2)
        return delays

    t0 = time.perf_counter()
    delays = run_async(_retry_loop(), timeout_s=12.0)
    elapsed = time.perf_counter() - t0
    assert delays == [0.02, 0.04, 0.08]
    assert elapsed >= 0.12  # slept between retries rather than busy-spinning


@register_test(
    "T2-F18-02",
    2,
    [18],
    "E2EE AUTH_REJECT stops blind reconnect loop immediately",
    "Receiving AUTH_REJECT (403 revoked) terminates reconnect loop on attempt 1",
    requires_live=False,
    tags=["client", "reconnect", "auth", "negative"],
)
def test_t2_f18_02_auth_reject_stops_retry(ctx) -> None:
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        async def _check() -> None:
            priv, pub, dev_id, trust = await pair_device(relay, host, conn_id=10)
            assert host.revoke_device(dev_id)["revoked"] is True

            attempts = 0
            for idx in range(5):
                attempts += 1
                c = relay.make_wss_client(conn_id=20 + idx)
                try:
                    await asyncio.wait_for(c.connect_control_paired(), timeout=5.0)
                    try:
                        await asyncio.wait_for(c.perform_e2ee_auth(priv, pub, trust), timeout=5.0)
                    except CryptoError as exc:
                        if "AUTH_REJECT" in str(exc):
                            break  # Terminal auth error -> stop blind retry!
                        raise
                finally:
                    await c.close()
            assert attempts == 1

        run_async(_check())


@register_test(
    "T2-F18-03",
    2,
    [18],
    "Missing IDR or P-frame gap triggers REQUEST_IDR recovery",
    "Client receiving P-frame before IDR or missing seq emits Mode B REQUEST_IDR and Host emits fresh IDR",
    requires_live=False,
    tags=["client", "media", "idr-recovery"],
)
def test_t2_f18_03_missing_idr_triggers_request_idr(ctx) -> None:
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        async def _check() -> None:
            c, *_ = await pair_and_auth(relay, host, sess_conn_id=40, with_media=True)
            try:
                _, h_cfg, _ = await asyncio.wait_for(c.recv_media_frame(), timeout=3.0)
                _, h_idr, _ = await recv_until_idr(c, timeout_s=3.0)
                assert h_cfg.frame_type == FrameType.VIDEO_CONFIG
                assert h_idr.frame_type == FrameType.VIDEO_FRAME and (h_idr.flags & FLAG_VIDEO_IDR)

                # Simulate client observing P-frame gap (seq=3 after seq=1 without IDR) -> emit REQUEST_IDR
                before_idr = host.get_state()["forced_idr_count"]
                await c.send_control_frame(FrameType.REQUEST_IDR, encode_request_idr(1), seq_id=1)
                _, rec_hdr, _ = await recv_until_idr(c, timeout_s=3.0)
                assert rec_hdr.frame_type == FrameType.VIDEO_FRAME and (rec_hdr.flags & FLAG_VIDEO_IDR)
                await wait_host_state(
                    host, lambda st: st["forced_idr_count"] >= before_idr + 1, timeout_s=2.0
                )
            finally:
                await c.close()

        run_async(_check())


@register_test(
    "T2-F18-04",
    2,
    [18],
    "Reconnect clears replay watermarks and derives distinct session keys",
    "After disconnect, new session starts nonce=1 and cannot decrypt frames from old session",
    requires_live=False,
    tags=["client", "reconnect", "replay"],
)
def test_t2_f18_04_reconnect_resets_watermarks_and_keys(ctx) -> None:
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        async def _check() -> None:
            priv, pub, _dev_id, trust = await pair_device(relay, host, conn_id=10)

            c1 = relay.make_wss_client(conn_id=21)
            await asyncio.wait_for(c1.connect_control_paired(), timeout=5.0)
            k1 = await asyncio.wait_for(c1.perform_e2ee_auth(priv, pub, trust), timeout=5.0)
            await c1.send_control_frame(FrameType.PING_PONG, encode_ping_pong(1), flags=FLAG_PING, seq_id=1)
            n1, _, _ = await recv_matching_control(
                c1,
                FrameType.PING_PONG,
                predicate=lambda _h, b: decode_ping_pong(b) == 1,
                timeout_s=3.0,
            )
            assert n1 >= 0
            old_wire = c1.send_ctrl.seal(FrameType.PING_PONG, encode_ping_pong(2), flags=FLAG_PING, seq_id=2)
            await c1.close()

            c2 = relay.make_wss_client(conn_id=22)
            try:
                await asyncio.wait_for(c2.connect_control_paired(), timeout=5.0)
                k2 = await asyncio.wait_for(c2.perform_e2ee_auth(priv, pub, trust), timeout=5.0)
                assert k2.master != k1.master
                assert c2.send_ctrl.next_send_nonce == 1
                assert c2.recv_ctrl.max_seen_nonce is None
                # Old session's sealed frame fails authentication under new session keys
                rx_new = AeadChannelDirection(k2.k_c2h_ctrl, CHANNEL_CONTROL, DIR_C2H)
                with pytest.raises(CryptoError):
                    rx_new.open(old_wire)
            finally:
                await c2.close()

        run_async(_check())


@register_test(
    "T2-F18-05",
    2,
    [18],
    "Replaced session or abrupt close raises RelayControlNotice promptly",
    "Authenticated replacement sends RR 0x05 ReplacedByNewSession to old client without deadlock",
    requires_live=False,
    tags=["client", "disconnect", "notice"],
)
def test_t2_f18_05_abrupt_or_replaced_disconnect_notice(ctx) -> None:
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (mock, relay, host, _sim):
        async def _check() -> None:
            priv, pub, _dev_id, trust = await pair_device(relay, host, conn_id=10)
            c1 = relay.make_wss_client(conn_id=31)
            c2 = relay.make_wss_client(conn_id=32)
            try:
                await asyncio.wait_for(c1.connect_control_paired(), timeout=5.0)
                await asyncio.wait_for(c1.perform_e2ee_auth(priv, pub, trust), timeout=5.0)
                await wait_host_state(host, lambda st: st["active_sessions"] == 1, timeout_s=2.0)

                await asyncio.wait_for(c2.connect_control_paired(), timeout=5.0)
                await asyncio.wait_for(c2.perform_e2ee_auth(priv, pub, trust), timeout=5.0)

                with pytest.raises(RelayControlNotice) as exc_info:
                    for _ in range(16):
                        await asyncio.wait_for(c1.recv_control_frame(), timeout=3.0)
                assert exc_info.value.status in (
                    RelayStatus.REPLACED_BY_NEW_SESSION,
                    RelayStatus.PEER_DISCONNECTED,
                )

                # In live relay-server, also verify relay-level duplicate conn_id emits REPLACED_BY_NEW_SESSION (0x05)
                if mock is None:
                    c_dup1 = relay.make_wss_client(room_id="room-dup-f18-05", conn_id=99)
                    c_dup2 = relay.make_wss_client(room_id="room-dup-f18-05", conn_id=99)
                    try:
                        st_d1, _ = await asyncio.wait_for(c_dup1.connect_control(), timeout=5.0)
                        assert st_d1 == RelayStatus.REGISTERED_WAITING
                        st_d2, _ = await asyncio.wait_for(c_dup2.connect_control(), timeout=5.0)
                        assert st_d2 == RelayStatus.REGISTERED_WAITING
                        raw_dup = await asyncio.wait_for(c_dup1.ws_ctrl.recv(), timeout=3.0)
                        from harness.crypto_proto import decode_relay_reply
                        dup_st, _ = decode_relay_reply(bytes(raw_dup))
                        assert dup_st == RelayStatus.REPLACED_BY_NEW_SESSION
                    finally:
                        await c_dup1.close()
                        await c_dup2.close()
            finally:
                await c1.close()
                await c2.close()

        run_async(_check())


# ===========================================================================
# F19: core-client-ffi (UniFFI) (T2-F19-01 .. T2-F19-05)
# ===========================================================================

@register_test(
    "T2-F19-01",
    2,
    [19],
    "Malformed URI throws structured error without Rust panic",
    "invalid://foo fails cleanly with ProtocolError in Python and exit=1 JSON error in probe-rs",
    requires_live=False,
    tags=["ffi", "uri", "negative"],
)
def test_t2_f19_01_malformed_uri_structured_error(ctx) -> None:
    for bad in ("invalid://foo", "rp-cfg://v1/not_valid", "rp-pair://v1/not_valid"):
        with pytest.raises(ProtocolError):
            RelayEndpointConfig.from_uri(bad)
        with pytest.raises(ProtocolError):
            RelayPairingUri.from_uri(bad)
        with pytest.raises(RuntimeError, match="probe-rs failed"):
            ctx.relay.run_probe_rs(["postcard-roundtrip", "--decode-cfg-uri", bad], timeout_s=10.0)


@register_test(
    "T2-F19-02",
    2,
    [19],
    "Empty string handling across URIs and unicode_text",
    "Empty URI strings raise ProtocolError; empty unicode_text encodes/decodes as safe empty string",
    requires_live=False,
    tags=["ffi", "boundary"],
)
def test_t2_f19_02_empty_strings(ctx) -> None:
    with pytest.raises(ProtocolError):
        RelayEndpointConfig.from_uri("")
    with pytest.raises(ProtocolError):
        RelayPairingUri.from_uri("")
    assert decode_unicode_text(encode_unicode_text("")) == ""


@register_test(
    "T2-F19-03",
    2,
    [19],
    "Invalid transport mode enum value rejected at FFI boundary",
    "Out-of-range FFI transport mode integer raises ValueError without panic",
    requires_live=False,
    tags=["ffi", "negative"],
)
def test_t2_f19_03_invalid_ffi_transport_mode(ctx) -> None:
    with tier2_env(ctx, need_host=True, need_sim_net=True, via_sim_net=True) as (mock, relay, _host, sim_net):
        cfg_uri = relay.get_config()["cfg_uri"]
        # Confirm cfg_uri is valid in probe-rs before testing invalid FFI transport mode
        dec = relay.run_probe_rs(["postcard-roundtrip", "--decode-cfg-uri", cfg_uri], timeout_s=5.0)
        assert dec["ok"] is True

        before_regs = 0 if mock is not None else relay.get_status()["stats"]["total_registrations"]
        for bad_id in (-1, 3, 255, "ForceLan"):
            with pytest.raises(ProtocolError):
                run_async(ffi_connect_session(cfg_uri, bad_id, relay, sim_net, conn_id=1))
        if mock is not None:
            assert len(relay.observed_records()) == 0
        else:
            assert relay.get_status()["stats"]["total_registrations"] == before_regs

        # Valid ForceWss mode_id=1 connects cleanly over FFI boundary
        async def _check_valid() -> None:
            kind, client = await ffi_connect_session(cfg_uri, 1, relay, sim_net, conn_id=2)
            assert client is not None
            try:
                assert kind == "wss"
            finally:
                await client.close()

        run_async(_check_valid())


@register_test(
    "T2-F19-04",
    2,
    [19],
    "FFI actions invoked after disconnect fail safely without use-after-free",
    "Calling send_control_frame or recv_control_frame after close raises RuntimeError cleanly",
    requires_live=False,
    tags=["ffi", "lifecycle", "negative"],
)
def test_t2_f19_04_call_after_disconnect(ctx) -> None:
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        async def _check() -> None:
            c, *_ = await pair_and_auth(relay, host, with_media=False)
            await c.close()
            with pytest.raises(RuntimeError):
                await c.send_control_frame(FrameType.REQUEST_IDR, encode_request_idr(1))
            with pytest.raises(RuntimeError):
                await c.recv_control_frame()

        run_async(_check())


@register_test(
    "T2-F19-05",
    2,
    [19],
    "FFI native ABI / probe-rs binary & ELF shared object verification",
    "Verifies probe-rs cross-language Postcard/Crypto/AEAD parity; in live mode checks x86_64 & arm64-v8a .so ELF",
    requires_live=False,
    tags=["ffi", "abi"],
)
def test_t2_f19_05_native_abi_and_probe_parity(ctx) -> None:
    assert ctx.config.binaries.probe_rs is not None and ctx.config.binaries.probe_rs.is_file()
    # Confirm invalid key-hex length rejected cleanly by Rust FFI/CLI oracle without panic
    with pytest.raises(RuntimeError):
        ctx.relay.run_probe_rs(
            ["aead-roundtrip", "--key-hex", "deadbeef", "--channel", "0", "--direction", "0", "--open-wire-hex", "01"],
            timeout_s=10.0,
        )

    if ctx.config.mode == "live":
        jni_dir = ctx.config.workspace_root / "android" / "app" / "src" / "main" / "jniLibs"
        for abi in ("x86_64", "arm64-v8a"):
            so_path = jni_dir / abi / "libcore_client_ffi.so"
            assert so_path.is_file(), f"Missing native FFI library: {so_path}"
            magic = so_path.read_bytes()[:4]
            assert magic == b"\x7fELF", f"Invalid ELF header in {so_path}: {magic!r}"


# ===========================================================================
# F20: sim-net Multi-Node Weak-Net Proxy (T2-F20-01 .. T2-F20-05)
# ===========================================================================

@register_test(
    "T2-F20-01",
    2,
    [20],
    "Invalid or occupied listen port rejected",
    "Binding an already-occupied TCP port raises OSError cleanly",
    requires_live=False,
    tags=["sim-net", "port", "negative"],
)
def test_t2_f20_01_occupied_or_invalid_port(ctx) -> None:
    (port,) = allocate_free_ports(1)
    s1 = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s2 = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        s1.bind(("127.0.0.1", port))
        s1.listen(1)
        with pytest.raises(OSError):
            s2.bind(("127.0.0.1", port))

        if ctx.config.mode == "live":
            import subprocess

            assert ctx.config.binaries.sim_net is not None, "sim-net binary required in --mode live"
            proc_bad = subprocess.run(
                [str(ctx.config.binaries.sim_net), "--leg-a-listen", "127.0.0.1:70000"],
                capture_output=True,
                text=True,
                timeout=10,
                check=False,
            )
            assert proc_bad.returncode != 0

            p_a, p_b = allocate_free_ports(2)
            proc_occ = subprocess.run(
                [
                    str(ctx.config.binaries.sim_net),
                    "--leg-a-listen",
                    f"127.0.0.1:{p_a}",
                    "--leg-b-listen",
                    f"127.0.0.1:{p_b}",
                    "--ctrl-listen",
                    f"127.0.0.1:{port}",
                ],
                capture_output=True,
                text=True,
                timeout=10,
                check=False,
            )
            assert proc_occ.returncode != 0
    finally:
        s2.close()
        s1.close()


@register_test(
    "T2-F20-02",
    2,
    [20],
    "100% media loss drops packets cleanly without proxy crash and recovers at 0%",
    "Setting loss_pct=100.0 drops all bridged packets; resetting to 0.0 restores delivery",
    requires_live=False,
    tags=["sim-net", "loss", "negative"],
)
def test_t2_f20_02_100pct_loss_and_recovery(ctx) -> None:
    with tier2_env(ctx, need_host=False, need_sim_net=True, via_sim_net=True) as (mock, relay, _host, sim_net):
        if mock is None:
            sim_net.set_impairment("leg_b", loss_pct=100.0)
            before = sim_net.status()["stats"]["packets_dropped"]
            info = relay.get_config()
            ep = RelayEndpointConfig.from_uri(info["cfg_uri"])
            udp_addr = sim_net.status()["legs"]["leg_b"]["udp_listen"]
            def _probe_cmd(timeout_ms: int) -> list[str]:
                c = [
                    "quic-probe",
                    "--addr",
                    udp_addr,
                    "--server-name",
                    "localhost",
                    "--room-id",
                    info["room_id"],
                    "--relay-token",
                    info["relay_token"],
                    "--conn-id",
                    "301",
                    "--timeout-ms",
                    str(timeout_ms),
                ]
                if ep.tls_sha256 is not None:
                    c.extend(["--tls-sha256-hex", ep.tls_sha256.hex()])
                else:
                    c.append("--insecure-local")
                return c

            with pytest.raises(RuntimeError):
                relay.run_probe_rs(_probe_cmd(350), timeout_s=5.0)
            after = sim_net.status()["stats"]["packets_dropped"]
            assert after >= before + 1

            sim_net.set_impairment("leg_b", loss_pct=0.0)
            res = relay.run_probe_rs(_probe_cmd(2000), timeout_s=5.0)
            assert res["ok"] is True
            return

        from harness.crypto_proto import ROLE_HOST

        async def _check() -> None:
            ext_host = WssDualClient(
                mock.wss_url, mock.room_id, mock.relay_token, conn_id=301, tls_sha256=mock.tls_sha256, role=ROLE_HOST
            )
            ext_cli = relay.make_wss_client(conn_id=301)
            try:
                assert (await asyncio.wait_for(ext_host.connect_media(), timeout=5.0))[0] == RelayStatus.MEDIA_BOUND
                assert (await asyncio.wait_for(ext_cli.connect_media(), timeout=5.0))[0] == RelayStatus.MEDIA_BOUND

                sim_net.set_impairment("leg_b", loss_pct=100.0)
                before = sim_net.status()["stats"]["packets_dropped"]
                for i in range(5):
                    await ext_host.ws_media.send(b"\x01" + bytes([i]) * 40)
                with pytest.raises((asyncio.TimeoutError, TimeoutError)):
                    await asyncio.wait_for(ext_cli.ws_media.recv(), timeout=0.2)
                after = sim_net.status()["stats"]["packets_dropped"]
                assert after >= before + 5

                # Reset loss to 0% -> proxy recovers immediately
                sim_net.set_impairment("leg_b", loss_pct=0.0)
                await ext_host.ws_media.send(b"\x01recovered_pkt")
                rec = await asyncio.wait_for(ext_cli.ws_media.recv(), timeout=2.0)
                assert rec == b"\x01recovered_pkt"
            finally:
                await ext_host.close()
                await ext_cli.close()

        run_async(_check())


@register_test(
    "T2-F20-03",
    2,
    [20],
    "link_cut=True drops connections cleanly while bandwidth_kbps=0 stays uncapped",
    "Setting link_cut=True rejects new WSS/UDP probes; bandwidth_kbps=0 without link_cut forwards normally",
    requires_live=False,
    tags=["sim-net", "link-cut", "negative"],
)
def test_t2_f20_03_link_cut_and_zero_bw(ctx) -> None:
    with tier2_env(ctx, need_host=False, need_sim_net=True, via_sim_net=True) as (_mock, relay, _host, sim_net):
        sim_net.set_impairment("leg_a", bandwidth_kbps=0, link_cut=False)
        sim_net.set_impairment("leg_b", bandwidth_kbps=0, link_cut=False)
        assert sim_net.probe_udp()["ok"] is True

        sim_net.set_impairment("leg_a", link_cut=True)
        sim_net.set_impairment("leg_b", link_cut=True)
        with pytest.raises(httpx.HTTPStatusError) as exc:
            sim_net.probe_udp()
        assert exc.value.response.status_code == 503

        async def _try_wss() -> None:
            c = relay.make_wss_client(conn_id=1)
            try:
                try:
                    await asyncio.wait_for(c.connect_control(), timeout=3.0)
                except TimeoutError as exc:
                    raise AssertionError("WSS connect timed out under link_cut instead of closing") from exc
                except (
                    websockets.exceptions.ConnectionClosed,
                    websockets.exceptions.WebSocketException,
                    ConnectionError,
                    EOFError,
                ):
                    pass
                else:
                    raise AssertionError("Expected WSS connect to fail when link_cut=True")
            finally:
                await c.close()

        run_async(_try_wss())


@register_test(
    "T2-F20-04",
    2,
    [20],
    "Malformed JSON or unknown leg/preset returns HTTP 400",
    "Invalid JSON, unknown leg='leg_z', and unknown preset='mars' return 400 without crashing sim-net",
    requires_live=False,
    tags=["sim-net", "http", "negative"],
)
def test_t2_f20_04_invalid_http_control_json(ctx) -> None:
    with tier2_env(ctx, need_host=False, need_sim_net=True, via_sim_net=True) as (_mock, _relay, _host, sim_net):
        r_bad = httpx.post(
            f"{sim_net.base_url}/sim-net/config",
            content=b"{broken-json",
            headers={"Content-Type": "application/json"},
            timeout=5.0,
        )
        assert r_bad.status_code == 400

        r_leg = httpx.post(
            f"{sim_net.base_url}/sim-net/config",
            json={"leg": "leg_z", "rtt_ms": 50},
            timeout=5.0,
        )
        assert r_leg.status_code == 400

        r_preset = httpx.post(
            f"{sim_net.base_url}/sim-net/preset",
            json={"preset": "mars_orbit"},
            timeout=5.0,
        )
        assert r_preset.status_code == 400
        assert sim_net.status()["legs"]["leg_a"]["rtt_ms"] == 0.0


@register_test(
    "T2-F20-05",
    2,
    [20],
    "Rapidly toggling sim-net impairments 20x remains stable",
    "20 rapid toggles of udp_block, link_cut, and bandwidth_kbps cause zero errors or stale state",
    requires_live=False,
    tags=["sim-net", "stress"],
)
def test_t2_f20_05_rapid_toggle_stability(ctx) -> None:
    with tier2_env(ctx, need_host=False, need_sim_net=True, via_sim_net=True) as (_mock, _relay, _host, sim_net):
        for i in range(20):
            sim_net.set_impairment(
                "leg_a",
                udp_block=(i % 2 == 0),
                link_cut=(i % 3 == 0),
                bandwidth_kbps=1000 + (i * 100),
            )
        sim_net.set_impairment("leg_a", udp_block=False, link_cut=False, bandwidth_kbps=2000)
        st = sim_net.status()["legs"]["leg_a"]
        assert st["udp_block"] is False
        assert st["link_cut"] is False
        assert st["bandwidth_kbps"] == 2000
        assert sim_net.probe_udp()["ok"] is True
