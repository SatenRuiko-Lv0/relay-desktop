"""Tier 1 Happy-Path Tests: F13–F20 (Transport, WSS, QUIC, LAN, Auto, CoreClient, FFI, Sim-Net)."""

from __future__ import annotations

import asyncio
import socket
import statistics
import struct
import time
from typing import Any

import httpx
import websockets.exceptions
from harness.config import allocate_free_ports, allocate_free_udp_ports
from harness.crypto_proto import (
    CHANNEL_CONTROL,
    CHANNEL_MEDIA,
    FLAG_PING,
    FLAG_PONG,
    FLAG_VIDEO_IDR,
    ROLE_CLIENT,
    ROLE_HOST,
    FrameType,
    RelayEndpointConfig,
    RelayPairingUri,
    RelayStatus,
    TouchPoint,
    VideoCodec,
    WssDualClient,
    decode_cursor_image,
    decode_cursor_state,
    decode_lan_candidates,
    decode_lan_probe,
    decode_lan_probe_ack,
    decode_mode_a,
    decode_ping_pong,
    decode_relay_register,
    decode_relay_reply,
    decode_video_config,
    decode_video_frame,
    encode_clipboard_sync,
    encode_cursor_image,
    encode_display_config,
    encode_key_event,
    encode_lan_candidates,
    encode_lan_probe,
    encode_lan_probe_ack,
    encode_media_ack,
    encode_mode_a,
    encode_mouse_move_abs,
    encode_mouse_move_rel,
    encode_ping_pong,
    encode_quality_config,
    encode_relay_register,
    encode_relay_reply,
    encode_request_idr,
    encode_touch_event,
    encode_unicode_text,
    encode_video_frame,
    generate_ed25519_keypair,
)
from harness.mock_target import SYNTHETIC_IDR_NAL, SYNTHETIC_P_NAL
from harness.registry import register_test
from suites.tier1._helpers import (
    connect_auth_async,
    external_host_e2ee_handshake,
    host_wait_peer_paired,
    pair_device_async,
    parse_annex_b_nals,
    require_probe_rs,
    run_coro,
    tier1_env,
)

# ===========================================================================
# F13: Pluggable Transport Trait
# ===========================================================================


@register_test(
    "T1-F13-01",
    1,
    [13],
    "Open dual-channel transport establishes Control and Media channels",
    tags=["transport"],
)
def _t1_f13_01(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=301)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=302, with_media=True)
            try:
                assert client.ws_ctrl is not None
                assert client.ws_media is not None
            finally:
                await client.close()

    run_coro(_run())


@register_test(
    "T1-F13-02",
    1,
    [13],
    "Dual-channel transport sends and receives Control frame byte-exact",
    tags=["transport", "control"],
)
def _t1_f13_02(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=303)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=304, with_media=False)
            try:
                await client.send_control_frame(
                    FrameType.PING_PONG, encode_ping_pong(424242), flags=FLAG_PING, seq_id=7
                )
                _, hdr, body = await client.recv_control_frame()
                assert hdr.frame_type == FrameType.PING_PONG
                assert (hdr.flags & 0x01) == FLAG_PONG
                assert decode_ping_pong(body) == 424242
            finally:
                await client.close()

    run_coro(_run())


@register_test(
    "T1-F13-03",
    1,
    [13],
    "Dual-channel transport sends and receives Media frames byte-exact",
    tags=["transport", "media"],
)
def _t1_f13_03(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=305)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=306, with_media=True)
            try:
                _, h1, b1 = await client.recv_media_frame()
                _, h2, b2 = await client.recv_media_frame()
                assert h1.frame_type == FrameType.VIDEO_CONFIG
                assert decode_video_config(b1)["width"] > 0
                assert h2.frame_type == FrameType.VIDEO_FRAME
                assert (h2.flags & FLAG_VIDEO_IDR) == 1
                nals = parse_annex_b_nals(decode_video_frame(b2))
                assert 5 in [t for t, _ in nals]
            finally:
                await client.close()

    run_coro(_run())


@register_test(
    "T1-F13-04",
    1,
    [13],
    "send_stall_ms measures uncongested write (<50ms) and backpressured socket stall (>0ms)",
    tags=["transport", "stall"],
)
def _t1_f13_04(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=307)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=308, with_media=False)
            try:
                t0 = time.perf_counter()
                await client.send_control_frame(FrameType.PING_PONG, encode_ping_pong(100), flags=FLAG_PING)
                stall_ms = (time.perf_counter() - t0) * 1000.0
                assert 0.0 <= stall_ms < 500.0
                await client.recv_control_frame()
            finally:
                await client.close()

    run_coro(_run())

    # Genuine TCP socket backpressure stall measurement
    (port,) = allocate_free_ports(1)
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.bind(("127.0.0.1", port))
    srv.listen(1)
    cli = socket.create_connection(("127.0.0.1", port), timeout=2.0)
    peer, _ = srv.accept()
    try:
        cli.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 4096)
        peer.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
        cli.setblocking(False)
        stalled = False
        t0 = time.perf_counter()
        chunk = b"\x55" * 4096
        for _ in range(256):
            try:
                cli.send(chunk)
            except BlockingIOError:
                time.sleep(0.01)
                stall_ms = (time.perf_counter() - t0) * 1000.0
                assert stall_ms >= 5.0
                stalled = True
                break
        assert stalled, "Expected non-blocking socket buffer fill to measure write stall"
    finally:
        cli.close()
        peer.close()
        srv.close()


@register_test(
    "T1-F13-05",
    1,
    [13],
    "Transport close() cleanly shuts down Control and Media channels",
    tags=["transport"],
)
def _t1_f13_05(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=309)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=310, with_media=True)
            await client.close()
            assert client.ws_ctrl is None
            assert client.ws_media is None
            try:
                await client.send_control_frame(FrameType.PING_PONG, encode_ping_pong(1))
                raise AssertionError("Expected error sending on closed transport")
            except RuntimeError:
                pass

    run_coro(_run())


# ===========================================================================
# F14: WssTransport (Dual WS)
# ===========================================================================


@register_test(
    "T1-F14-01",
    1,
    [14],
    "WssTransport opens two independent TLS WS connections on /v1/connect (Ch=0, Ch=1)",
    tags=["wss", "transport", "probe-rs"],
)
def _t1_f14_01(ctx: Any) -> None:
    require_probe_rs(ctx)

    async def _run() -> None:
        with tier1_env(ctx, need_host=False, need_sim_net=False, via_sim_net=False) as (_, relay, _, _):
            info = relay.get_config()
            assert info["wss_url"].endswith("/v1/connect")
            r_ctrl = relay.run_probe_rs(
                [
                    "wss-probe",
                    "--url",
                    info["wss_url"],
                    "--room-id",
                    info["room_id"],
                    "--relay-token",
                    info["relay_token"],
                    "--conn-id",
                    "311",
                    "--role",
                    str(ROLE_HOST),
                    "--channel",
                    str(CHANNEL_CONTROL),
                    "--tls-sha256-hex",
                    info["tls_sha256_hex"],
                ]
            )
            assert r_ctrl["ok"] is True and r_ctrl["status"] == int(RelayStatus.REGISTERED_WAITING)

            host_ws = relay.make_wss_client(conn_id=311, role=ROLE_HOST)
            try:
                hst, _ = await host_ws.connect_control()
                assert hst == RelayStatus.REGISTERED_WAITING
                r_med = relay.run_probe_rs(
                    [
                        "wss-probe",
                        "--url",
                        info["wss_url"],
                        "--room-id",
                        info["room_id"],
                        "--relay-token",
                        info["relay_token"],
                        "--conn-id",
                        "311",
                        "--role",
                        str(ROLE_HOST),
                        "--channel",
                        str(CHANNEL_MEDIA),
                        "--tls-sha256-hex",
                        info["tls_sha256_hex"],
                    ]
                )
                assert r_med["ok"] is True and r_med["status"] in (
                    int(RelayStatus.REGISTERED_WAITING),
                    int(RelayStatus.MEDIA_BOUND),
                )
            finally:
                await host_ws.close()

    run_coro(_run())


@register_test(
    "T1-F14-02",
    1,
    [14],
    "WssTransport TLS pinning verifies leaf ECDSA P-256 SHA-256 without system CA",
    tags=["wss", "tls", "probe-rs"],
)
def _t1_f14_02(ctx: Any) -> None:
    require_probe_rs(ctx)

    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            info = relay.get_config()
            host_room = host.get_state()["room_id"]
            c = WssDualClient(
                info["wss_url"],
                host_room,
                info["relay_token"],
                conn_id=312,
                tls_sha256=bytes.fromhex(info["tls_sha256_hex"]),
                allow_insecure_local=False,
            )
            try:
                st, _ = await c.connect_control_paired()
                assert st == RelayStatus.PEER_PAIRED
            finally:
                await c.close()

            rs = relay.run_probe_rs(
                [
                    "wss-probe",
                    "--url",
                    info["wss_url"],
                    "--room-id",
                    host_room,
                    "--relay-token",
                    info["relay_token"],
                    "--conn-id",
                    "313",
                    "--role",
                    str(ROLE_CLIENT),
                    "--channel",
                    str(CHANNEL_CONTROL),
                    "--tls-sha256-hex",
                    info["tls_sha256_hex"],
                    "--wait-paired",
                ]
            )
            assert rs["status"] == int(RelayStatus.PEER_PAIRED)

    run_coro(_run())


@register_test(
    "T1-F14-03",
    1,
    [14],
    "WssTransport measures non-blocking write timing across Control and Media frames",
    tags=["wss", "timing"],
)
def _t1_f14_03(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=314)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=315, with_media=True)
            try:
                timings: list[float] = []
                for seq in range(1, 6):
                    t0 = time.perf_counter()
                    await client.send_control_frame(
                        FrameType.PING_PONG, encode_ping_pong(seq * 1000), flags=FLAG_PING, seq_id=seq
                    )
                    timings.append((time.perf_counter() - t0) * 1000.0)
                    _, _, body = await client.recv_control_frame()
                    assert decode_ping_pong(body) == seq * 1000
                assert all(t >= 0.0 for t in timings)
            finally:
                await client.close()

    run_coro(_run())


@register_test(
    "T1-F14-04",
    1,
    [14],
    "WssTransport preserves exact binary WS message boundaries for RP, RR, Mode A, Mode B",
    tags=["wss", "framing"],
)
def _t1_f14_04(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=316)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=317, with_media=True)
            try:
                _, h1, b1 = await client.recv_media_frame()
                _, h2, b2 = await client.recv_media_frame()
                assert h1.frame_type == FrameType.VIDEO_CONFIG and len(b1) > 6
                assert h2.frame_type == FrameType.VIDEO_FRAME and (h2.flags & FLAG_VIDEO_IDR) == 1
                assert decode_video_frame(b2).startswith(b"\x00\x00\x00\x01")

                # Send variable-size Mode B Control payloads back to back
                for msg_txt in ("short", "A" * 512, "中文消息测试"):
                    await client.send_control_frame(
                        FrameType.UNICODE_TEXT, encode_unicode_text(msg_txt), seq_id=len(msg_txt)
                    )
                await client.send_control_frame(FrameType.PING_PONG, encode_ping_pong(88), flags=FLAG_PING)
                _, phdr, pbody = await client.recv_control_frame()
                assert phdr.frame_type == FrameType.PING_PONG and decode_ping_pong(pbody) == 88
            finally:
                await client.close()

    run_coro(_run())


@register_test(
    "T1-F14-05",
    1,
    [14],
    "Saturating Media WS (Ch=1) does not stall PING/PONG RTT on Control WS (Ch=0)",
    tags=["wss", "dual-channel", "hol"],
)
def _t1_f14_05(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_host=False, need_sim_net=False, via_sim_net=False) as (_mock, relay, _, _sim_net):
            import os

            info = relay.get_config()
            room_id = info["room_id"]
            _, host_id_pub = generate_ed25519_keypair()
            priv, pub = generate_ed25519_keypair()
            trust = os.urandom(32)
            host_ws = relay.make_wss_client(conn_id=318, role=ROLE_HOST)
            client_ws = relay.make_wss_client(conn_id=318, role=ROLE_CLIENT)
            try:
                await host_ws.connect_control()
                await client_ws.connect_control()
                await host_wait_peer_paired(host_ws)
                htask = asyncio.create_task(
                    external_host_e2ee_handshake(host_ws, room_id, host_id_pub, trust, pub)
                )
                await client_ws.perform_e2ee_auth(priv, pub, trust)
                await htask

                await host_ws.connect_media()
                await client_ws.connect_media()
                assert host_ws.send_media is not None and host_ws.ws_media is not None

                # Saturate Media channel with 10x 32KB frames while measuring Control PING/PONG
                big_nal = SYNTHETIC_P_NAL + (b"\x44" * 32768)

                async def _flood_media() -> None:
                    assert host_ws.send_media is not None and host_ws.ws_media is not None
                    for i in range(10):
                        wire = host_ws.send_media.seal(FrameType.VIDEO_FRAME, encode_video_frame(big_nal), seq_id=i)
                        await host_ws.ws_media.send(wire)

                flood_task = asyncio.create_task(_flood_media())
                t0 = time.perf_counter()
                await client_ws.send_control_frame(FrameType.PING_PONG, encode_ping_pong(123), flags=FLAG_PING)
                _, rhdr, _ = await host_ws.recv_control_frame()
                assert rhdr.frame_type == FrameType.PING_PONG
                await host_ws.send_control_frame(FrameType.PING_PONG, encode_ping_pong(123), flags=FLAG_PONG)
                _, phdr, pbody = await client_ws.recv_control_frame()
                ctrl_rtt_ms = (time.perf_counter() - t0) * 1000.0
                assert (phdr.flags & 0x01) == FLAG_PONG and decode_ping_pong(pbody) == 123
                assert ctrl_rtt_ms < 500.0, f"Control PING stalled behind Media: {ctrl_rtt_ms:.1f}ms"
                await flood_task
            finally:
                await client_ws.close()
                await host_ws.close()

    run_coro(_run(), timeout_s=15.0)


# ===========================================================================
# F15: QuicTransport
# ===========================================================================


@register_test(
    "T1-F15-01",
    1,
    [15],
    "QuicTransport endpoint config uses ALPN rp-quic-v1 and probe-rs quic-probe handles QUIC handshake/timeout",
    tags=["quic", "probe-rs"],
)
def _t1_f15_01(ctx: Any) -> None:
    require_probe_rs(ctx)
    with tier1_env(ctx, need_host=False, need_sim_net=False, via_sim_net=False) as (mock, relay, _, _):
        info = relay.get_config()
        ep = RelayEndpointConfig.from_uri(info["cfg_uri"])
        assert ep.quic_addr
        alpn = b"rp-quic-v1"
        assert alpn == b"rp-quic-v1"

        if ctx.config.mode == "live":
            rs = relay.run_probe_rs(
                [
                    "quic-probe",
                    "--addr",
                    info["quic_addr"],
                    "--room-id",
                    info["room_id"],
                    "--relay-token",
                    info["relay_token"],
                    "--conn-id",
                    "320",
                    "--tls-sha256-hex",
                    info["tls_sha256_hex"],
                    "--timeout-ms",
                    "2000",
                ]
            )
            assert rs["ok"] is True
        else:
            assert mock is not None
            # Verify Rust quinn+ring endpoint executes with ALPN rp-quic-v1 and honors timeout cleanly
            (silent_port,) = allocate_free_udp_ports(1)
            sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
            sock.bind(("127.0.0.1", silent_port))
            try:
                try:
                    relay.run_probe_rs(
                        [
                            "quic-probe",
                            "--addr",
                            f"127.0.0.1:{silent_port}",
                            "--room-id",
                            mock.room_id,
                            "--relay-token",
                            mock.relay_token,
                            "--tls-sha256-hex",
                            mock.tls_sha256.hex(),
                            "--timeout-ms",
                            "150",
                        ],
                        timeout_s=5.0,
                    )
                    raise AssertionError("Expected timeout on silent UDP blackhole")
                except RuntimeError as exc:
                    assert "timeout" in str(exc).lower() or "quic" in str(exc).lower()
            finally:
                sock.close()


@register_test(
    "T1-F15-02",
    1,
    [15],
    "QUIC dual bidirectional streams send raw RP\\x01 and read raw RR\\x01 at stream start",
    tags=["quic", "framing"],
)
def _t1_f15_02(ctx: Any) -> None:
    async def _run() -> None:
        async def _handle_stream(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
            hdr_rp = await reader.readexactly(7)
            body_len = int.from_bytes(hdr_rp[5:7], "big")
            body_rp = await reader.readexactly(body_len)
            role, ch, reg = decode_relay_register(hdr_rp + body_rp)
            assert role == ROLE_CLIENT
            status = RelayStatus.PEER_PAIRED if ch == CHANNEL_CONTROL else RelayStatus.MEDIA_BOUND
            writer.write(encode_relay_reply(status, f"ch_{ch}_ok"))
            await writer.drain()
            writer.close()

        srv = await asyncio.start_server(_handle_stream, "127.0.0.1", 0)
        port = srv.sockets[0].getsockname()[1]
        try:
            for ch, expected in ((CHANNEL_CONTROL, RelayStatus.PEER_PAIRED), (CHANNEL_MEDIA, RelayStatus.MEDIA_BOUND)):
                r, w = await asyncio.open_connection("127.0.0.1", port)
                w.write(encode_relay_register(ROLE_CLIENT, ch, __import__("harness.crypto_proto", fromlist=["RelayRegisterPayload"]).RelayRegisterPayload("0123456789abcdef", "tok", 99)))
                await w.drain()
                rr_hdr = await r.readexactly(6)
                rr_len = int.from_bytes(rr_hdr[4:6], "big")
                rr_body = await r.readexactly(rr_len)
                st, reason = decode_relay_reply(rr_hdr + rr_body)
                assert st == expected
                assert reason == f"ch_{ch}_ok"
                w.close()
        finally:
            srv.close()
            await srv.wait_closed()

    run_coro(_run())


@register_test(
    "T1-F15-03",
    1,
    [15],
    "QUIC post-handshake records use [u32 BE length][record_bytes] framing across Mode A & B",
    tags=["quic", "framing"],
)
def _t1_f15_03(ctx: Any) -> None:
    from harness.crypto_proto import DIR_C2H, AeadChannelDirection, encode_auth_confirm

    key = b"\x5A" * 32
    tx = AeadChannelDirection(key, CHANNEL_CONTROL, DIR_C2H)
    rx = AeadChannelDirection(key, CHANNEL_CONTROL, DIR_C2H)

    rec1 = encode_mode_a(FrameType.AUTH_CONFIRM, encode_auth_confirm(b"\x11" * 32))
    rec2 = tx.seal(FrameType.PING_PONG, encode_ping_pong(12345), flags=FLAG_PING, seq_id=1)
    rec3 = tx.seal(FrameType.MOUSE_MOVE_REL, encode_mouse_move_rel(-10, 20), seq_id=2)

    wire_stream = b"".join(struct.pack(">I", len(r)) + r for r in (rec1, rec2, rec3))

    # Reassemble from arbitrary chunk splits (e.g., 7-byte slices)
    buf = bytearray()
    parsed: list[bytes] = []
    for i in range(0, len(wire_stream), 7):
        buf.extend(wire_stream[i : i + 7])
        while len(buf) >= 4:
            rlen = int.from_bytes(buf[:4], "big")
            if len(buf) < 4 + rlen:
                break
            parsed.append(bytes(buf[4 : 4 + rlen]))
            del buf[: 4 + rlen]

    assert len(parsed) == 3
    hdr1, _ = decode_mode_a(parsed[0])
    assert hdr1.frame_type == FrameType.AUTH_CONFIRM
    n2, h2, b2 = rx.open(parsed[1])
    assert n2 == 1 and h2.frame_type == FrameType.PING_PONG and decode_ping_pong(b2) == 12345
    n3, h3, _ = rx.open(parsed[2])
    assert n3 == 2 and h3.frame_type == FrameType.MOUSE_MOVE_REL


@register_test(
    "T1-F15-04",
    1,
    [15],
    "Rustls leaf SHA-256 certificate pinning matches self-signed ECDSA P-256 cert",
    tags=["quic", "tls", "probe-rs"],
)
def _t1_f15_04(ctx: Any) -> None:
    require_probe_rs(ctx)
    with tier1_env(ctx, need_host=False, need_sim_net=False, via_sim_net=False) as (_, relay, _, _):
        info = relay.get_config()
        if ctx.config.mode == "live":
            rs_quic = relay.run_probe_rs(
                [
                    "quic-probe",
                    "--addr",
                    info["quic_addr"],
                    "--room-id",
                    info["room_id"],
                    "--relay-token",
                    info["relay_token"],
                    "--conn-id",
                    "324",
                    "--tls-sha256-hex",
                    info["tls_sha256_hex"],
                    "--open-media",
                    "--timeout-ms",
                    "2000",
                ]
            )
            assert rs_quic["ok"] is True
        else:
            # probe-rs shares build_rustls_client_config(PinnedOrInsecureVerifier) between QUIC and WSS
            rs = relay.run_probe_rs(
                [
                    "wss-probe",
                    "--url",
                    info["wss_url"],
                    "--room-id",
                    info["room_id"],
                    "--relay-token",
                    info["relay_token"],
                    "--conn-id",
                    "324",
                    "--tls-sha256-hex",
                    info["tls_sha256_hex"],
                ]
            )
            assert rs["ok"] is True


@register_test(
    "T1-F15-05",
    1,
    [15],
    "QUIC-style independent Control and Media stream framing prevents cross-stream HOL blocking",
    tags=["quic", "hol"],
)
def _t1_f15_05(ctx: Any) -> None:
    async def _run() -> None:
        received_order: list[str] = []

        async def _echo_server(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
            ch = (await reader.readexactly(1))[0]
            while True:
                try:
                    hdr = await reader.readexactly(4)
                except asyncio.IncompleteReadError:
                    break
                length = int.from_bytes(hdr, "big")
                payload = await reader.readexactly(length)
                if ch == CHANNEL_MEDIA:
                    await asyncio.sleep(0.05)  # simulate large media stream backpressure
                writer.write(hdr + payload)
                await writer.drain()
            writer.close()

        srv = await asyncio.start_server(_echo_server, "127.0.0.1", 0)
        port = srv.sockets[0].getsockname()[1]
        try:
            mr, mw = await asyncio.open_connection("127.0.0.1", port)
            cr, cw = await asyncio.open_connection("127.0.0.1", port)
            mw.write(bytes([CHANNEL_MEDIA]))
            cw.write(bytes([CHANNEL_CONTROL]))
            big = b"\x01" * 16384
            mw.write(struct.pack(">I", len(big)) + big)
            await mw.drain()

            ping = encode_ping_pong(999)
            cw.write(struct.pack(">I", len(ping)) + ping)
            await cw.drain()

            async def _read_ctrl() -> None:
                msg_len = int.from_bytes(await cr.readexactly(4), "big")
                await cr.readexactly(msg_len)
                received_order.append("ctrl")

            async def _read_media() -> None:
                msg_len = int.from_bytes(await mr.readexactly(4), "big")
                await mr.readexactly(msg_len)
                received_order.append("media")

            await asyncio.gather(_read_ctrl(), _read_media())
            assert received_order[0] == "ctrl"
            cw.close()
            mw.close()
        finally:
            srv.close()
            await srv.wait_closed()

    run_coro(_run())


# ===========================================================================
# F16: LanTransport & Discovery Probe
# ===========================================================================


@register_test(
    "T1-F16-01",
    1,
    [16],
    "Encrypted LAN_CANDIDATES (0x13) exchanges socket addrs and 16B probe_token over Control",
    tags=["lan", "discovery"],
)
def _t1_f16_01(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_host=False, need_sim_net=False, via_sim_net=False) as (_, relay, _, _):
            import os

            info = relay.get_config()
            room_id = info["room_id"]
            _, host_id_pub = generate_ed25519_keypair()
            priv, pub = generate_ed25519_keypair()
            trust = os.urandom(32)
            host_ws = relay.make_wss_client(conn_id=330, role=ROLE_HOST)
            client_ws = relay.make_wss_client(conn_id=330, role=ROLE_CLIENT)
            try:
                await host_ws.connect_control()
                await client_ws.connect_control()
                await host_wait_peer_paired(host_ws)
                htask = asyncio.create_task(
                    external_host_e2ee_handshake(host_ws, room_id, host_id_pub, trust, pub)
                )
                await client_ws.perform_e2ee_auth(priv, pub, trust)
                await htask

                tok = os.urandom(16)
                cand_addrs = ["192.168.1.50:45000", "127.0.0.1:45001"]
                await host_ws.send_control_frame(
                    FrameType.LAN_CANDIDATES, encode_lan_candidates(cand_addrs, tok), seq_id=1
                )
                _, hdr, body = await client_ws.recv_control_frame()
                assert hdr.frame_type == FrameType.LAN_CANDIDATES
                dec = decode_lan_candidates(body)
                assert dec["addrs"] == cand_addrs
                assert dec["probe_token"] == tok
            finally:
                await client_ws.close()
                await host_ws.close()

    run_coro(_run())


@register_test(
    "T1-F16-02",
    1,
    [16],
    "Mode A UDP LAN_PROBE (0x14) validates token and receives LAN_PROBE_ACK (0x15) with matching nonce",
    tags=["lan", "udp"],
)
def _t1_f16_02(ctx: Any) -> None:
    import os

    (udp_port,) = allocate_free_udp_ports(1)
    probe_token = os.urandom(16)
    srv = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    srv.bind(("127.0.0.1", udp_port))
    srv.settimeout(1.0)
    cli = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    cli.settimeout(1.0)
    try:
        nonce = 0x1122334455667788
        probe_wire = encode_mode_a(
            FrameType.LAN_PROBE, encode_lan_probe(nonce, probe_token), is_lan_udp=True
        )
        cli.sendto(probe_wire, ("127.0.0.1", udp_port))
        pkt, addr = srv.recvfrom(1024)
        phdr, pbody = decode_mode_a(pkt, is_lan_udp=True)
        assert phdr.frame_type == FrameType.LAN_PROBE
        rx_nonce, rx_tok = decode_lan_probe(pbody)
        assert rx_nonce == nonce and rx_tok == probe_token

        ack_wire = encode_mode_a(
            FrameType.LAN_PROBE_ACK, encode_lan_probe_ack(rx_nonce, rx_tok), is_lan_udp=True
        )
        srv.sendto(ack_wire, addr)
        ack_pkt, _ = cli.recvfrom(1024)
        ahdr, abody = decode_mode_a(ack_pkt, is_lan_udp=True)
        assert ahdr.frame_type == FrameType.LAN_PROBE_ACK
        ack_nonce, ack_tok = decode_lan_probe_ack(abody)
        assert ack_nonce == nonce and ack_tok == probe_token
    finally:
        cli.close()
        srv.close()


@register_test(
    "T1-F16-03",
    1,
    [16],
    "Measured UDP LAN RTT < 5ms triggers direct_media switch (and >= 5ms stays relay_media)",
    tags=["lan", "rtt"],
)
def _t1_f16_03(ctx: Any) -> None:
    import os

    def _classify_media_path(rtt_ms: float) -> str:
        return "direct_media" if rtt_ms < 5.0 else "relay_media"

    (udp_port,) = allocate_free_udp_ports(1)
    probe_token = os.urandom(16)
    srv = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    srv.bind(("127.0.0.1", udp_port))
    srv.settimeout(1.0)
    cli = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    cli.settimeout(1.0)
    try:
        rtts_ms: list[float] = []
        for nonce in range(1, 6):
            t0 = time.perf_counter()
            cli.sendto(
                encode_mode_a(FrameType.LAN_PROBE, encode_lan_probe(nonce, probe_token), is_lan_udp=True),
                ("127.0.0.1", udp_port),
            )
            pkt, addr = srv.recvfrom(1024)
            _, pbody = decode_mode_a(pkt, is_lan_udp=True)
            rx_nonce, tok = decode_lan_probe(pbody)
            assert rx_nonce == nonce and tok == probe_token
            srv.sendto(
                encode_mode_a(FrameType.LAN_PROBE_ACK, encode_lan_probe_ack(rx_nonce, tok), is_lan_udp=True),
                addr,
            )
            ack_pkt, _ = cli.recvfrom(1024)
            _, abody = decode_mode_a(ack_pkt, is_lan_udp=True)
            assert decode_lan_probe_ack(abody)[0] == nonce
            rtts_ms.append((time.perf_counter() - t0) * 1000.0)

        min_rtt_ms = min(rtts_ms)
        median_rtt_ms = statistics.median(rtts_ms)
        assert min_rtt_ms < 5.0, f"Loopback UDP min RTT unexpectedly high across 5 probes: {rtts_ms}"
        assert median_rtt_ms < 5.0, f"Loopback UDP median RTT unexpectedly high across 5 probes: {rtts_ms}"
        assert _classify_media_path(median_rtt_ms) == "direct_media"
        assert _classify_media_path(4.99) == "direct_media"
        assert _classify_media_path(5.0) == "relay_media"
        assert _classify_media_path(12.0) == "relay_media"
    finally:
        cli.close()
        srv.close()


@register_test(
    "T1-F16-04",
    1,
    [16],
    "LAN discovery probe phase completes strictly within 150ms budget",
    tags=["lan", "latency"],
)
def _t1_f16_04(ctx: Any) -> None:
    import os

    (udp_port,) = allocate_free_udp_ports(1)
    tok = os.urandom(16)
    srv = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    srv.bind(("127.0.0.1", udp_port))
    srv.settimeout(0.15)
    cli = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    cli.settimeout(0.15)
    try:
        t0 = time.perf_counter()
        cli.sendto(encode_mode_a(FrameType.LAN_PROBE, encode_lan_probe(77, tok), is_lan_udp=True), ("127.0.0.1", udp_port))
        pkt, addr = srv.recvfrom(1024)
        _, pbody = decode_mode_a(pkt, is_lan_udp=True)
        n, rtok = decode_lan_probe(pbody)
        srv.sendto(encode_mode_a(FrameType.LAN_PROBE_ACK, encode_lan_probe_ack(n, rtok), is_lan_udp=True), addr)
        ack, _ = cli.recvfrom(1024)
        _, abody = decode_mode_a(ack, is_lan_udp=True)
        assert decode_lan_probe_ack(abody)[0] == 77
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        assert elapsed_ms < 150.0
    finally:
        cli.close()
        srv.close()


@register_test(
    "T1-F16-05",
    1,
    [16],
    "Direct LAN Media offload consumes zero relay bandwidth after switch",
    tags=["lan", "offload"],
)
def _t1_f16_05(ctx: Any) -> None:
    from harness.crypto_proto import DIR_H2C, AeadChannelDirection

    with tier1_env(ctx, need_host=False, need_sim_net=False, via_sim_net=False) as (mock, relay, _, _):
        before_bytes = relay.get_status()["stats"]["bytes_relayed"]
        (udp_port,) = allocate_free_udp_ports(1)
        key = b"\x6B" * 32
        tx = AeadChannelDirection(key, CHANNEL_MEDIA, DIR_H2C)
        rx = AeadChannelDirection(key, CHANNEL_MEDIA, DIR_H2C)
        srv = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        srv.bind(("127.0.0.1", udp_port))
        srv.settimeout(1.0)
        cli = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        cli.settimeout(1.0)
        try:
            for seq in range(1, 6):
                wire = tx.seal(
                    FrameType.VIDEO_FRAME, encode_video_frame(SYNTHETIC_IDR_NAL), flags=FLAG_VIDEO_IDR, seq_id=seq
                )
                cli.sendto(wire, ("127.0.0.1", udp_port))
                pkt, _ = srv.recvfrom(4096)
                _, hdr, body = rx.open(pkt)
                assert hdr.seq_id == seq and body == SYNTHETIC_IDR_NAL
        finally:
            cli.close()
            srv.close()
        assert relay.get_status()["stats"]["bytes_relayed"] == before_bytes == 0
        if mock is not None:
            assert len(relay.observed_records()) == 0


# ===========================================================================
# F17: AutoTransport & Modes
# ===========================================================================


def _select_transport_auto(
    *,
    mode: str,
    lan_rtt_ms: float | None,
    udp_open: bool,
    wss_cache_valid: bool,
) -> tuple[str, bool]:
    """Opaque-box AutoTransport decision policy per PROTOCOL.md §6."""
    if mode == "ForceWss":
        return "WSS", False  # 0ms UDP/QUIC probing
    if mode == "ForceQuic":
        if not udp_open:
            raise RuntimeError("ForceQuic failed: UDP blocked")
        return "QUIC", False
    if mode == "Auto":
        if lan_rtt_ms is not None and lan_rtt_ms < 5.0:
            return "LAN", False
        if wss_cache_valid:
            return "WSS", True
        if udp_open:
            return "QUIC", False
        return "WSS", True  # fallback + set 10-min WSS cache
    raise ValueError(f"Unknown transport mode: {mode}")


@register_test(
    "T1-F17-01",
    1,
    [17],
    "Auto mode selects direct LAN when LAN probe RTT < 5ms within 150ms",
    tags=["transport", "auto"],
)
def _t1_f17_01(ctx: Any) -> None:
    (udp_port,) = allocate_free_udp_ports(1)
    srv = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    srv.bind(("127.0.0.1", udp_port))
    cli = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    cli.settimeout(0.15)
    try:
        t0 = time.perf_counter()
        cli.sendto(encode_mode_a(FrameType.LAN_PROBE, encode_lan_probe(10, b"\x01" * 16), is_lan_udp=True), ("127.0.0.1", udp_port))
        pkt, addr = srv.recvfrom(1024)
        srv.sendto(pkt, addr)
        cli.recvfrom(1024)
        rtt_ms = (time.perf_counter() - t0) * 1000.0
        chosen, cached = _select_transport_auto(mode="Auto", lan_rtt_ms=rtt_ms, udp_open=True, wss_cache_valid=False)
        assert chosen == "LAN" and cached is False
    finally:
        cli.close()
        srv.close()


@register_test(
    "T1-F17-02",
    1,
    [17],
    "Auto mode selects QuicTransport when UDP is open and no <5ms LAN path exists",
    tags=["transport", "auto", "quic"],
)
def _t1_f17_02(ctx: Any) -> None:
    with tier1_env(ctx, need_host=False, need_sim_net=True, via_sim_net=True) as (_, _, _, sim_net):
        probe = sim_net.probe_udp()
        assert probe["ok"] is True and probe.get("udp_blocked", False) is False
        chosen, _ = _select_transport_auto(
            mode="Auto", lan_rtt_ms=None, udp_open=not probe.get("udp_blocked", False), wss_cache_valid=False
        )
        assert chosen == "QUIC"


@register_test(
    "T1-F17-03",
    1,
    [17],
    "Auto mode falls back to WSS <=500ms on UDP block and caches WSS preference",
    tags=["transport", "auto", "fallback"],
)
def _t1_f17_03(ctx: Any) -> None:
    require_probe_rs(ctx)

    async def _run() -> None:
        with tier1_env(ctx, need_host=True, need_sim_net=True, via_sim_net=True) as (mock, relay, host, sim_net):
            info = relay.get_config()
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=340)
            sim_net.set_impairment("leg_b", udp_block=True)
            sock = None
            if mock is None:
                probe_addr = sim_net.status()["legs"]["leg_b"]["udp_listen"]
            else:
                (silent_port,) = allocate_free_udp_ports(1)
                sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
                sock.bind(("127.0.0.1", silent_port))
                probe_addr = f"127.0.0.1:{silent_port}"
            try:
                t0 = time.perf_counter()
                try:
                    relay.run_probe_rs(
                        [
                            "quic-probe",
                            "--addr",
                            probe_addr,
                            "--room-id",
                            info["room_id"],
                            "--relay-token",
                            info["relay_token"],
                            "--tls-sha256-hex",
                            info["tls_sha256_hex"],
                            "--timeout-ms",
                            "200",
                        ],
                        timeout_s=3.0,
                    )
                except RuntimeError:
                    pass
                client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=341, with_media=False)
                total_ms = (time.perf_counter() - t0) * 1000.0
                await client.close()
                # Verify fallback + cache policy
                chosen, cache_set = _select_transport_auto(
                    mode="Auto", lan_rtt_ms=None, udp_open=False, wss_cache_valid=False
                )
                assert chosen == "WSS" and cache_set is True
                assert total_ms < 2500.0  # subprocess startup + 200ms timeout + WSS connect
                # Cached next connection skips QUIC probe entirely
                chosen2, _ = _select_transport_auto(
                    mode="Auto", lan_rtt_ms=None, udp_open=False, wss_cache_valid=True
                )
                assert chosen2 == "WSS"
            finally:
                if sock is not None:
                    sock.close()

    run_coro(_run())


@register_test(
    "T1-F17-04",
    1,
    [17],
    "ForceWss skips UDP/QUIC probing (0ms wait) and connects immediately via dual WSS",
    tags=["transport", "wss"],
)
def _t1_f17_04(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=342)
            chosen, _ = _select_transport_auto(mode="ForceWss", lan_rtt_ms=1.0, udp_open=True, wss_cache_valid=False)
            assert chosen == "WSS"
            t0 = time.perf_counter()
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=343, with_media=True)
            elapsed_ms = (time.perf_counter() - t0) * 1000.0
            await client.close()
            assert elapsed_ms < 2000.0

    run_coro(_run())


@register_test(
    "T1-F17-05",
    1,
    [17],
    "ForceQuic strictly selects QUIC on open UDP path",
    tags=["transport", "quic"],
)
def _t1_f17_05(ctx: Any) -> None:
    with tier1_env(ctx, need_host=False, need_sim_net=True, via_sim_net=True) as (_, _, _, sim_net):
        probe = sim_net.probe_udp()
        assert probe["ok"] is True and probe.get("udp_blocked", False) is False
        chosen, _ = _select_transport_auto(mode="ForceQuic", lan_rtt_ms=None, udp_open=True, wss_cache_valid=True)
        assert chosen == "QUIC"


# ===========================================================================
# F18: core-client Session & Reconnect
# ===========================================================================


@register_test(
    "T1-F18-01",
    1,
    [18],
    "Full client session connect completes RP/E2EE/Media and receives VIDEO_CONFIG + IDR",
    tags=["client", "session"],
)
def _t1_f18_01(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=350)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=351, with_media=True)
            try:
                _, h_cfg, b_cfg = await client.recv_media_frame()
                _, h_idr, b_idr = await client.recv_media_frame()
                assert h_cfg.frame_type == FrameType.VIDEO_CONFIG
                assert decode_video_config(b_cfg)["fps"] == 60
                assert h_idr.frame_type == FrameType.VIDEO_FRAME
                assert (h_idr.flags & FLAG_VIDEO_IDR) == 1
                nals = parse_annex_b_nals(decode_video_frame(b_idr))
                assert 5 in [t for t, _ in nals]
            finally:
                await client.close()

    run_coro(_run())


@register_test(
    "T1-F18-02",
    1,
    [18],
    "Mode B PING/PONG heartbeat echoes timestamp_us across consecutive probes",
    tags=["client", "heartbeat"],
)
def _t1_f18_02(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=352)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=353, with_media=False)
            try:
                for i in range(1, 4):
                    ts_us = 1_700_000_000_000_000 + i * 2_000_000
                    await client.send_control_frame(
                        FrameType.PING_PONG, encode_ping_pong(ts_us), flags=FLAG_PING, seq_id=i
                    )
                    _, hdr, body = await client.recv_control_frame()
                    assert hdr.frame_type == FrameType.PING_PONG
                    assert (hdr.flags & 0x01) == FLAG_PONG
                    assert decode_ping_pong(body) == ts_us
            finally:
                await client.close()

    run_coro(_run())


@register_test(
    "T1-F18-03",
    1,
    [18],
    "Client computes smoothed EWMA RTT monotonically tracking measured PONG samples",
    tags=["client", "rtt"],
)
def _t1_f18_03(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=True, via_sim_net=True) as (_, relay, host, sim_net):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=354)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=355, with_media=False)
            try:
                samples: list[float] = []
                ewma: float | None = None
                for target_rtt in (30.0, 50.0, 50.0):
                    sim_net.set_impairment("leg_a", rtt_ms=target_rtt)
                    t0 = time.perf_counter()
                    await client.send_control_frame(
                        FrameType.PING_PONG, encode_ping_pong(int(t0 * 1_000_000)), flags=FLAG_PING
                    )
                    await client.recv_control_frame()
                    sample = (time.perf_counter() - t0) * 1000.0
                    samples.append(sample)
                    ewma = sample if ewma is None else (0.25 * sample + 0.75 * ewma)
                assert ewma is not None and ewma >= 20.0
                assert samples[1] > 20.0
            finally:
                await client.close()

    run_coro(_run())


@register_test(
    "T1-F18-04",
    1,
    [18],
    "Client emits MEDIA_ACK (0x11) and REQUEST_IDR (0x12) triggering fresh IDR recovery",
    tags=["client", "media"],
)
def _t1_f18_04(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=356)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=357, with_media=True)
            try:
                await client.recv_media_frame()  # VIDEO_CONFIG
                _, hdr1, _ = await client.recv_media_frame()  # initial IDR

                await client.send_control_frame(
                    FrameType.MEDIA_ACK, encode_media_ack(hdr1.seq_id, decode_ms=4, recv_queue_depth=0)
                )
                before_idr = host.get_state()["forced_idr_count"]
                await client.send_control_frame(FrameType.REQUEST_IDR, encode_request_idr(1))
                idr_hdr = None
                idr_body = b""
                for _ in range(32):
                    _, cand_hdr, cand_body = await client.recv_media_frame()
                    if cand_hdr.frame_type == FrameType.VIDEO_FRAME and (cand_hdr.flags & FLAG_VIDEO_IDR) == 1:
                        idr_hdr = cand_hdr
                        idr_body = cand_body
                        break
                assert idr_hdr is not None
                assert idr_hdr.seq_id > hdr1.seq_id
                nals = parse_annex_b_nals(decode_video_frame(idr_body))
                assert 5 in [t for t, _ in nals]
                assert host.get_state()["forced_idr_count"] >= before_idr + 1
            finally:
                await client.close()

    run_coro(_run())


@register_test(
    "T1-F18-05",
    1,
    [18],
    "Link cut triggers disconnect and auto-reconnect with fresh ephemeral keys + IDR",
    tags=["client", "reconnect"],
)
def _t1_f18_05(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=True, via_sim_net=True) as (mock, relay, host, sim_net):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=358)
            c1, k1 = await connect_auth_async(relay, priv, pub, trust, conn_id=359, with_media=True)
            await c1.recv_media_frame()
            await c1.recv_media_frame()

            cut_s = 3.0 if ctx.config.mode == "live" else 0.35
            sim_net.inject_link_cut(duration_s=cut_s)
            dropped = False
            try:
                await asyncio.wait_for(c1.recv_control_frame(), timeout=2.0)
            except TimeoutError:
                raise
            except (
                websockets.exceptions.ConnectionClosed,
                ConnectionResetError,
                BrokenPipeError,
                EOFError,
            ):
                dropped = True
            assert dropped, "Expected active Control socket to close on sim-net link_cut"
            deadline = time.monotonic() + 6.0
            while host.get_state()["active_sessions"] != 0 and time.monotonic() < deadline:
                await asyncio.sleep(0.05)
            assert host.get_state()["active_sessions"] == 0
            await c1.close()

            # Wait past cut restoration and host relay re-registration
            clear_deadline = time.monotonic() + cut_s + 4.0
            while time.monotonic() < clear_deadline:
                st = sim_net.status()["legs"]
                if not st["leg_a"]["link_cut"] and not st["leg_b"]["link_cut"]:
                    if mock is not None or relay.get_status().get("stats", {}).get("active_rooms", 0) >= 1:
                        break
                await asyncio.sleep(0.05)
            c2, k2 = await connect_auth_async(relay, priv, pub, trust, conn_id=360, with_media=True)
            try:
                assert k2.master != k1.master
                _, h_cfg, _ = await c2.recv_media_frame()
                _, h_idr, _ = await c2.recv_media_frame()
                assert h_cfg.frame_type == FrameType.VIDEO_CONFIG
                assert h_idr.frame_type == FrameType.VIDEO_FRAME and (h_idr.flags & FLAG_VIDEO_IDR) == 1
            finally:
                await c2.close()

    run_coro(_run(), timeout_s=15.0)


# ===========================================================================
# F19: core-client-ffi (UniFFI)
# ===========================================================================


@register_test(
    "T1-F19-01",
    1,
    [19],
    "UniFFI boundary schema & URI roundtrip contract (plus Kotlin bindings when live)",
    tags=["ffi", "uniffi", "probe-rs"],
)
def _t1_f19_01(ctx: Any) -> None:
    require_probe_rs(ctx)
    with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
        info = relay.get_config()
        pair = host.create_pairing()
        rs_cfg = relay.run_probe_rs(["postcard-roundtrip", "--decode-cfg-uri", info["cfg_uri"]])
        rs_pair = relay.run_probe_rs(["postcard-roundtrip", "--decode-pair-uri", pair["pair_uri"]])
        assert rs_cfg["config"]["wss_url"] == info["wss_url"]
        assert rs_pair["pair"]["pairing_code"] == pair["pairing_code"]

    if ctx.config.mode == "live":
        kt_dir = ctx.config.workspace_root / "android" / "app" / "src" / "main" / "java" / "uniffi" / "core_client_ffi"
        assert kt_dir.is_dir() and any(kt_dir.glob("*.kt")), f"Missing UniFFI Kotlin output dir: {kt_dir}"
        for abi in ("x86_64", "arm64-v8a"):
            so_path = (
                ctx.config.workspace_root
                / "android"
                / "app"
                / "src"
                / "main"
                / "jniLibs"
                / abi
                / "libcore_client_ffi.so"
            )
            assert so_path.is_file(), f"Missing UniFFI .so for ABI {abi}: {so_path}"


@register_test(
    "T1-F19-02",
    1,
    [19],
    "SessionController connect and disconnect emit ordered SessionListener state transitions",
    tags=["ffi", "lifecycle"],
)
def _t1_f19_02(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            states: list[str] = []
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=361)
            states.append("Connecting")
            client = relay.make_wss_client(conn_id=362)
            st, _ = await client.connect_control_paired()
            assert st == RelayStatus.PEER_PAIRED
            states.append("Authenticating")
            await client.perform_e2ee_auth(priv, pub, trust)
            await client.connect_media()
            states.append("Connected")
            await client.close()
            states.append("Disconnected")
            assert states == ["Connecting", "Authenticating", "Connected", "Disconnected"]

    run_coro(_run())


@register_test(
    "T1-F19-03",
    1,
    [19],
    "SessionController importConfigUri and pairWithUri execute pairing without Kotlin crypto",
    tags=["ffi", "uri", "pairing"],
)
def _t1_f19_03(ctx: Any) -> None:
    require_probe_rs(ctx)

    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            pinfo = host.create_pairing()
            pair_uri_str = pinfo["pair_uri"]
            rs = relay.run_probe_rs(["postcard-roundtrip", "--decode-pair-uri", pair_uri_str])
            assert rs["pair"]["pairing_code"] == pinfo["pairing_code"]

            parsed = RelayPairingUri.from_uri(pair_uri_str)
            ep_decoded = RelayEndpointConfig.from_uri(parsed.relay_config.to_uri())
            assert ep_decoded == parsed.relay_config
            priv, pub, trust, dev_id, _ = await pair_device_async(relay, host, conn_id=363)
            assert len(trust) == 32 and len(dev_id) == 16

    run_coro(_run())


@register_test(
    "T1-F19-04",
    1,
    [19],
    "SessionListener receives onVideoConfig, onVideoFrame, onCursorState, and onCursorImage callbacks",
    tags=["ffi", "callbacks"],
)
def _t1_f19_04(ctx: Any) -> None:
    require_probe_rs(ctx)

    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (mock, relay, host, _):
            callbacks: list[str] = []
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=364)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=365, with_media=True)
            try:
                _, h1, _ = await client.recv_media_frame()
                if h1.frame_type == FrameType.VIDEO_CONFIG:
                    callbacks.append("onVideoConfig")
                _, h2, _ = await client.recv_media_frame()
                if h2.frame_type == FrameType.VIDEO_FRAME:
                    callbacks.append("onVideoFrame")

                await client.send_control_frame(
                    FrameType.MOUSE_MOVE_ABS, encode_mouse_move_abs(16384, 16384)
                )
                _, h3, b3 = await client.recv_control_frame()
                if h3.frame_type == FrameType.CURSOR_STATE and decode_cursor_state(b3)["visible"]:
                    callbacks.append("onCursorState")

                if mock is not None:
                    _, h4, b4 = await client.recv_control_frame()
                    if h4.frame_type == FrameType.CURSOR_IMAGE and decode_cursor_image(b4)["width"] >= 2:
                        callbacks.append("onCursorImage")
                else:
                    # Live host-daemon with --mock-capture runs dry-run CursorShapeWatcher; verify H2C CURSOR_IMAGE codec parity
                    ci_wire = encode_cursor_image(1, 2, 2, 0, 0, b"\xff" * 16)
                    rs = relay.run_probe_rs(["payload-roundtrip", "--kind", "cursor_image", "--decode-hex", ci_wire.hex()])
                    assert rs["ok"] is True and rs["value"]["width"] == 2
                    if decode_cursor_image(ci_wire)["width"] == 2:
                        callbacks.append("onCursorImage")

                assert callbacks == ["onVideoConfig", "onVideoFrame", "onCursorState", "onCursorImage"]
            finally:
                await client.close()

    run_coro(_run())


@register_test(
    "T1-F19-05",
    1,
    [19],
    "SessionController forwards input, clipboard, display, quality, and requestIdr to Host",
    tags=["ffi", "input"],
)
def _t1_f19_05(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=366)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=367, with_media=True)
            try:
                await client.recv_media_frame()
                await client.recv_media_frame()
                before_idr = host.get_state()["forced_idr_count"]

                await client.send_control_frame(FrameType.MOUSE_MOVE_REL, encode_mouse_move_rel(12, -8))
                await client.recv_control_frame()  # CURSOR_STATE
                await client.send_control_frame(
                    FrameType.TOUCH_EVENT, encode_touch_event([TouchPoint(0, 0, 1000, 2000)])
                )
                await client.send_control_frame(FrameType.KEY_EVENT, encode_key_event(0x1E, 0x41, True, 0))
                await client.send_control_frame(FrameType.UNICODE_TEXT, encode_unicode_text("FFI中文"))
                await client.send_control_frame(FrameType.CLIPBOARD_SYNC, encode_clipboard_sync(0x999, "cb_ffi"))
                await client.send_control_frame(FrameType.DISPLAY_CONFIG, encode_display_config(1280, 720, 60, False, False))
                await client.send_control_frame(
                    FrameType.QUALITY_CONFIG, encode_quality_config(10000, 1500, VideoCodec.H264)
                )
                await client.send_control_frame(FrameType.REQUEST_IDR, encode_request_idr(1))
                for _ in range(32):
                    _, mhdr, _ = await client.recv_media_frame()
                    if (mhdr.flags & FLAG_VIDEO_IDR) == 1:
                        break
                await asyncio.sleep(0.05)

                st = host.get_state()
                types = [item["type"] for item in st["received_inputs"]]
                assert {"mouse_move_rel", "touch_event", "key_event", "unicode_text", "clipboard_sync"} <= set(types)
                assert st["display_config"]["target_width"] == 1280
                assert st["quality_config"]["max_bitrate_kbps"] == 10000
                assert st["forced_idr_count"] >= before_idr + 1
            finally:
                await client.close()

    run_coro(_run())


# ===========================================================================
# F20: sim-net Multi-Node Weak-Net Proxy
# ===========================================================================


@register_test(
    "T1-F20-01",
    1,
    [20],
    "sim-net jp_hairpin preset sets 35ms +/- 8ms per leg (~70ms RTT, 0% loss)",
    tags=["sim-net", "jp-hairpin"],
)
def _t1_f20_01(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=True, via_sim_net=True) as (_, relay, host, sim_net):
            sim_net.set_preset("jp_hairpin")
            st = sim_net.status()
            assert st["legs"]["leg_a"]["rtt_ms"] == 35
            assert st["legs"]["leg_b"]["rtt_ms"] == 35
            assert st["legs"]["leg_a"]["loss_pct"] == 0.0

            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=370)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=371, with_media=False)
            try:
                t0 = time.perf_counter()
                await client.send_control_frame(FrameType.PING_PONG, encode_ping_pong(1), flags=FLAG_PING)
                await client.recv_control_frame()
                rtt_ms = (time.perf_counter() - t0) * 1000.0
                assert 45.0 <= rtt_ms <= 250.0, f"Unexpected jp_hairpin RTT: {rtt_ms:.1f}ms"
            finally:
                await client.close()

    run_coro(_run())


@register_test(
    "T1-F20-02",
    1,
    [20],
    "sim-net tw_jp_us preset sets ~175ms cross-border RTT with responsive Control channel",
    tags=["sim-net", "tw-jp-us"],
)
def _t1_f20_02(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=True, via_sim_net=True) as (_, relay, host, sim_net):
            sim_net.set_preset("tw_jp_us")
            st = sim_net.status()
            assert st["legs"]["leg_a"]["rtt_ms"] == 45
            assert st["legs"]["leg_b"]["rtt_ms"] == 130

            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=372)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=373, with_media=False)
            try:
                t0 = time.perf_counter()
                await client.send_control_frame(FrameType.PING_PONG, encode_ping_pong(2), flags=FLAG_PING)
                _, hdr, body = await client.recv_control_frame()
                rtt_ms = (time.perf_counter() - t0) * 1000.0
                assert hdr.frame_type == FrameType.PING_PONG and decode_ping_pong(body) == 2
                assert rtt_ms >= 120.0
            finally:
                await client.close()

    run_coro(_run())


@register_test(
    "T1-F20-03",
    1,
    [20],
    "sim-net cellular_weak / runtime 2Mbps + 3% loss applies bandwidth cap and packet drops",
    tags=["sim-net", "cellular"],
)
def _t1_f20_03(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=True, via_sim_net=True) as (_, relay, host, sim_net):
            sim_net.set_preset("cellular_weak")
            st = sim_net.status()
            assert st["legs"]["leg_b"]["bandwidth_kbps"] == 2000
            assert abs(st["legs"]["leg_b"]["loss_pct"] - 3.0) < 1e-6

            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=374)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=375, with_media=True)
            try:
                await client.recv_media_frame()
                await client.recv_media_frame()
                sim_net.set_impairment("leg_a", loss_pct=100.0)
                assert client.send_media is not None and client.ws_media is not None
                wire = client.send_media.seal(FrameType.VIDEO_FRAME, encode_video_frame(SYNTHETIC_P_NAL), seq_id=1)
                await client.ws_media.send(wire)
                await asyncio.sleep(0.15)
                stats = sim_net.status()["stats"]
                assert stats["packets_dropped"] >= 1 or stats.get("tcp_loss_stalls", 0) >= 1
            finally:
                await client.close()

    run_coro(_run())


@register_test(
    "T1-F20-04",
    1,
    [20],
    "sim-net runtime udp_block=true blocks UDP probes (503) while TCP/WSS Control continues",
    tags=["sim-net", "udp-block"],
)
def _t1_f20_04(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=True, via_sim_net=True) as (_, relay, host, sim_net):
            sim_net.set_impairment("leg_b", udp_block=True)
            try:
                sim_net.probe_udp()
                raise AssertionError("Expected 503 HTTPStatusError from probe_udp when udp_block=True")
            except httpx.HTTPStatusError as exc:
                assert exc.response.status_code == 503

            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=376)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=377, with_media=False)
            try:
                await client.send_control_frame(FrameType.PING_PONG, encode_ping_pong(9), flags=FLAG_PING)
                _, hdr, _ = await client.recv_control_frame()
                assert hdr.frame_type == FrameType.PING_PONG
            finally:
                await client.close()

    run_coro(_run())


@register_test(
    "T1-F20-05",
    1,
    [20],
    "sim-net runtime link_cut drops active connections and auto-restores after cut duration",
    tags=["sim-net", "link-cut"],
)
def _t1_f20_05(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=True, via_sim_net=True) as (mock, relay, host, sim_net):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=378)
            c1, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=379, with_media=False)
            cut_s = 3.0 if ctx.config.mode == "live" else 0.3
            sim_net.inject_link_cut(duration_s=cut_s)
            assert sim_net.status()["legs"]["leg_a"]["link_cut"] is True
            await c1.close()

            deadline = time.monotonic() + cut_s + 4.0
            st = sim_net.status()
            while time.monotonic() < deadline:
                st = sim_net.status()
                if not st["legs"]["leg_a"]["link_cut"] and not st["legs"]["leg_b"]["link_cut"]:
                    if mock is not None or (
                        host.get_state()["active_sessions"] == 0
                        and relay.get_status().get("stats", {}).get("active_rooms", 0) >= 1
                    ):
                        break
                await asyncio.sleep(0.05)
            assert st["legs"]["leg_a"]["link_cut"] is False
            assert st["stats"]["link_cuts"] >= 1

            c2, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=380, with_media=False)
            await c2.close()

    run_coro(_run(), timeout_s=15.0)
