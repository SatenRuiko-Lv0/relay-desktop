"""Tier 3 Group A: Crypto, Framing & Zero-Trust Relay Pairwise Tests (`T3-01`..`T3-05`, `T3-31`)."""

from __future__ import annotations

import asyncio
import os
import secrets
from typing import Any

from websockets.exceptions import ConnectionClosed

from harness.crypto_proto import (
    CHANNEL_CONTROL,
    CHANNEL_MEDIA,
    DIR_C2H,
    DIR_H2C,
    ENVELOPE_AEAD,
    FLAG_PING,
    FLAG_PONG,
    FLAG_VIDEO_IDR,
    ROLE_CLIENT,
    AeadChannelDirection,
    CryptoError,
    FrameHeader,
    FrameType,
    ProtocolError,
    RelayControlNotice,
    RelayRegisterPayload,
    RelayStatus,
    compute_auth_hello_transcript,
    compute_device_id,
    decode_mouse_move_rel,
    decode_ping_pong,
    decode_relay_reply,
    decode_video_config,
    decode_video_frame,
    ed25519_sign,
    encode_auth_hello,
    encode_mode_a,
    encode_mouse_move_rel,
    encode_ping_pong,
    encode_relay_register,
    encode_video_config,
    encode_video_frame,
    generate_ed25519_keypair,
    generate_x25519_keypair,
)
from harness.mock_target import SYNTHETIC_IDR_NAL, SYNTHETIC_SPS_PPS
from harness.registry import register_test
from suites.tier3._common import (
    LiveStack,
    connect_authenticated_session,
    next_conn_id,
    open_external_bridge,
    pair_device,
    recv_matching_control,
    reset_sim_net,
    run_async,
    wait_host_state,
)


@register_test(
    "T3-01",
    3,
    [1, 7],
    "Header + AEAD + Replay Protection",
    "Verify 20B BE FrameHeader + Mode B ChaCha20-Poly1305 AEAD, bit-flip header tamper, monotonic replay, and probe-rs parity.",
)
def test_t3_01_header_aead_replay(ctx: Any) -> None:
    if ctx.config.mode == "live":
        assert ctx.config.binaries.probe_rs is not None, "probe-rs binary required in live mode"
        with LiveStack(ctx) as stack:
            _run_t3_01_crypto_and_probe(ctx, stack.relay, stack.host)

            async def _live_wire_reject() -> None:
                lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay})()
                priv, pub, _, trust = await pair_device(lctx, device_name="Live-T3-01")

                # 1. Tampered Mode B frame rejected by live host-daemon -> drops active session
                c1, _, _ = await connect_authenticated_session(lctx, priv, pub, trust, bind_media=False)
                try:
                    await c1.send_control_frame(
                        FrameType.PING_PONG, encode_ping_pong(1001), flags=FLAG_PING, seq_id=1
                    )
                    _, phdr, pbody = await recv_matching_control(
                        c1,
                        FrameType.PING_PONG,
                        predicate=lambda h, b: (h.flags & FLAG_PONG) == FLAG_PONG and decode_ping_pong(b) == 1001,
                    )
                    assert decode_ping_pong(pbody) == 1001
                    assert c1.send_ctrl is not None
                    bad_wire = bytearray(
                        c1.send_ctrl.seal(FrameType.PING_PONG, encode_ping_pong(2002), flags=FLAG_PING, seq_id=2)
                    )
                    bad_wire[12] ^= 0x01
                    await c1.ws_ctrl.send(bytes(bad_wire))
                    try:
                        for _ in range(16):
                            await asyncio.wait_for(c1.recv_control_frame(), timeout=2.0)
                        raise AssertionError("Expected live host-daemon to drop session on tampered Mode B frame")
                    except (RelayControlNotice, ConnectionClosed, ConnectionError, EOFError):
                        pass
                finally:
                    await c1.close()

                # 2. Replayed Mode B frame (duplicate nonce) rejected by live host-daemon
                c2, _, _ = await connect_authenticated_session(lctx, priv, pub, trust, bind_media=False)
                try:
                    assert c2.send_ctrl is not None
                    valid_wire = c2.send_ctrl.seal(
                        FrameType.PING_PONG, encode_ping_pong(3003), flags=FLAG_PING, seq_id=1
                    )
                    await c2.ws_ctrl.send(valid_wire)
                    _, _, pbody2 = await recv_matching_control(
                        c2,
                        FrameType.PING_PONG,
                        predicate=lambda h, b: (h.flags & FLAG_PONG) == FLAG_PONG and decode_ping_pong(b) == 3003,
                    )
                    assert decode_ping_pong(pbody2) == 3003
                    await c2.ws_ctrl.send(valid_wire)  # replay same nonce
                    try:
                        for _ in range(16):
                            await asyncio.wait_for(c2.recv_control_frame(), timeout=2.0)
                        raise AssertionError("Expected live host-daemon to drop session on Mode B replay")
                    except (RelayControlNotice, ConnectionClosed, ConnectionError, EOFError):
                        pass
                finally:
                    await c2.close()

            run_async(_live_wire_reject(), timeout_s=15.0)
        return

    reset_sim_net(ctx)
    _run_t3_01_crypto_and_probe(ctx, ctx.relay, ctx.host)


def _run_t3_01_crypto_and_probe(ctx: Any, relay: Any, host: Any) -> None:
    ctrl_key = os.urandom(32)
    media_key = os.urandom(32)
    tx_ctrl = AeadChannelDirection(ctrl_key, CHANNEL_CONTROL, DIR_C2H, start_nonce=1)
    rx_ctrl = AeadChannelDirection(ctrl_key, CHANNEL_CONTROL, DIR_C2H)
    wrong_dir_rx = AeadChannelDirection(ctrl_key, CHANNEL_CONTROL, DIR_H2C)

    tx_media = AeadChannelDirection(media_key, CHANNEL_MEDIA, DIR_H2C, start_nonce=1)
    rx_media = AeadChannelDirection(media_key, CHANNEL_MEDIA, DIR_H2C)

    w1 = tx_ctrl.seal(FrameType.PING_PONG, encode_ping_pong(101_000), flags=FLAG_PING, seq_id=1, timestamp=1001)
    w2 = tx_ctrl.seal(FrameType.MOUSE_MOVE_REL, encode_mouse_move_rel(-42, 88), flags=0, seq_id=2, timestamp=2002)
    w3 = tx_ctrl.seal(FrameType.PING_PONG, encode_ping_pong(303_000), flags=FLAG_PONG, seq_id=3, timestamp=3003)

    n1, h1, b1 = rx_ctrl.open(w1)
    assert (n1, h1.frame_type, h1.flags, h1.reserved, h1.seq_id, h1.timestamp) == (
        1,
        FrameType.PING_PONG,
        FLAG_PING,
        0,
        1,
        1001,
    )
    assert decode_ping_pong(b1) == 101_000

    # Flip 1 bit inside the encrypted 20B header (offset 10 -> inside encrypted header)
    tampered = bytearray(w2)
    tampered[10] ^= 0x01
    watermark_before = rx_ctrl.max_seen_nonce
    try:
        rx_ctrl.open(bytes(tampered))
        raise AssertionError("Expected CryptoError on 1-bit header tamper")
    except CryptoError:
        pass
    assert rx_ctrl.max_seen_nonce == watermark_before, "Watermark must NOT advance on failed AEAD open"

    # Wrong AAD direction rejected
    try:
        wrong_dir_rx.open(w2)
        raise AssertionError("Expected CryptoError on wrong AAD direction")
    except CryptoError:
        pass

    # Valid frame #2 and #3 succeed
    n2, h2, b2 = rx_ctrl.open(w2)
    assert n2 == 2 and h2.frame_type == FrameType.MOUSE_MOVE_REL and decode_mouse_move_rel(b2) == (-42, 88)
    n3, h3, b3 = rx_ctrl.open(w3)
    assert n3 == 3 and h3.seq_id == 3 and decode_ping_pong(b3) == 303_000

    # Replay of nonce=2 after nonce=3 rejected immediately
    try:
        rx_ctrl.open(w2)
        raise AssertionError("Expected CryptoError on replay nonce=2 after nonce=3")
    except CryptoError:
        pass

    # Media channel roundtrip
    wm1 = tx_media.seal(FrameType.VIDEO_FRAME, encode_video_frame(SYNTHETIC_IDR_NAL), flags=FLAG_VIDEO_IDR, seq_id=77, timestamp=9999)
    mn1, mh1, mb1 = rx_media.open(wm1)
    assert mn1 == 1 and mh1.frame_type == FrameType.VIDEO_FRAME and (mh1.flags & FLAG_VIDEO_IDR) == 1
    assert mb1 == SYNTHETIC_IDR_NAL

    # Mode A forbidden for post-auth / media frames
    try:
        encode_mode_a(FrameType.VIDEO_FRAME, SYNTHETIC_IDR_NAL)
        raise AssertionError("Mode A must reject VIDEO_FRAME")
    except ProtocolError:
        pass

    # Cross-language probe-rs parity when built
    if ctx.config.binaries.probe_rs is not None:
        rs_open = relay.run_probe_rs(
            [
                "aead-roundtrip",
                "--key-hex",
                ctrl_key.hex(),
                "--channel",
                str(CHANNEL_CONTROL),
                "--direction",
                str(DIR_C2H),
                "--open-wire-hex",
                tx_ctrl.seal(FrameType.MOUSE_MOVE_REL, encode_mouse_move_rel(7, -9), seq_id=99, timestamp=4444).hex(),
            ]
        )
        assert rs_open["nonce"] == 4
        assert rs_open["header"]["frame_type"] == int(FrameType.MOUSE_MOVE_REL)
        assert rs_open["header"]["seq_id"] == 99

        rs_seal = relay.run_probe_rs(
            [
                "aead-roundtrip",
                "--key-hex",
                media_key.hex(),
                "--nonce",
                "2",
                "--channel",
                str(CHANNEL_MEDIA),
                "--direction",
                str(DIR_H2C),
                "--frame-type",
                str(int(FrameType.VIDEO_FRAME)),
                "--flags",
                "1",
                "--seq-id",
                "88",
                "--timestamp",
                "5555",
                "--payload-hex",
                SYNTHETIC_IDR_NAL.hex(),
            ]
        )
        rn, rh, rb = rx_media.open(bytes.fromhex(rs_seal["wire_hex"]))
        assert rn == 2 and rh.seq_id == 88 and rb == SYNTHETIC_IDR_NAL


@register_test(
    "T3-02",
    3,
    [2, 10],
    "Relay Handshake + Token Validation",
    "Verify RP\\x01 Postcard handshake, immediate relay_token rotation rejection (0x02), and malformed RP rejection.",
)
def test_t3_02_relay_handshake_token_validation(ctx: Any) -> None:
    if ctx.config.mode == "live":
        exe = ctx.config.binaries.relay_server
        assert exe is not None
        with LiveStack(ctx, with_host=False, via_sim_net=False, with_sim_net=False) as stack:
            info = stack.relay.get_config()
            orig_token = info["relay_token"]

            async def _live_flow() -> None:
                import websockets
                from harness.crypto_proto import make_pinned_ssl_context

                # 1. Valid active bridge stays alive until rotate-token --kick-existing
                h_ws, c_ws, _ = await open_external_bridge(
                    type("Ctx", (), {"relay": stack.relay})(), bind_media=True
                )
                try:
                    new_tok = f"rot_{secrets.token_hex(16)}"
                    stack.relay.rotate_token(new_token=new_tok, kick_existing=True)

                    kicked = False
                    for _ in range(8):
                        try:
                            await asyncio.wait_for(c_ws.recv_control_frame(), timeout=2.0)
                        except RelayControlNotice as notice:
                            assert notice.status in (
                                RelayStatus.REPLACED_BY_NEW_SESSION,
                                RelayStatus.PEER_DISCONNECTED,
                                RelayStatus.AUTH_REJECTED,
                            )
                            try:
                                await asyncio.wait_for(c_ws.ws_ctrl.recv(), timeout=1.0)
                            except (ConnectionClosed, ConnectionError, EOFError):
                                pass
                            kicked = True
                            break
                        except (ConnectionClosed, ConnectionError, EOFError):
                            kicked = True
                            break
                    assert kicked, "Expected active client to be kicked on rotate_token --kick-existing"
                finally:
                    await h_ws.close()
                    await c_ws.close()

                # 2. Old token rejected on BOTH Control and Media
                c_old_ctrl = stack.relay.make_wss_client(relay_token=orig_token, conn_id=next_conn_id())
                try:
                    st_old, _ = await c_old_ctrl.connect_control()
                    assert st_old == RelayStatus.AUTH_REJECTED
                finally:
                    await c_old_ctrl.close()

                c_old_media = stack.relay.make_wss_client(relay_token=orig_token, conn_id=next_conn_id())
                try:
                    st_old_m, _ = await c_old_media.connect_media()
                    assert st_old_m == RelayStatus.AUTH_REJECTED
                finally:
                    await c_old_media.close()

                # 3. New token succeeds on Control and Media
                h2, c2, _ = await open_external_bridge(
                    type("Ctx", (), {"relay": stack.relay})(), bind_media=True
                )
                await h2.close()
                await c2.close()

                # 4. Malformed RP packets (bad magic & trailing Postcard bytes) rejected with AUTH_REJECTED
                ssl_ctx = make_pinned_ssl_context(bytes.fromhex(info["tls_sha256_hex"]))
                async with websockets.connect(info["wss_url"], ssl=ssl_ctx, open_timeout=5.0) as ws_bad:
                    await ws_bad.send(b"XX\x01\x01\x00\x00\x00")
                    st_bad, _ = decode_relay_reply(bytes(await ws_bad.recv()))
                    assert st_bad == RelayStatus.AUTH_REJECTED

                cur_info = stack.relay.get_config()
                good_rp = encode_relay_register(
                    ROLE_CLIENT,
                    CHANNEL_CONTROL,
                    RelayRegisterPayload(cur_info["room_id"], cur_info["relay_token"], next_conn_id()),
                )
                body_len = int.from_bytes(good_rp[5:7], "big") + 2
                trailing_rp = good_rp[:5] + body_len.to_bytes(2, "big") + good_rp[7:] + b"\xDE\xAD"
                async with websockets.connect(cur_info["wss_url"], ssl=ssl_ctx, open_timeout=5.0) as ws_trail:
                    await ws_trail.send(trailing_rp)
                    st_trail, _ = decode_relay_reply(bytes(await ws_trail.recv()))
                    assert st_trail == RelayStatus.AUTH_REJECTED

            run_async(_live_flow(), timeout_s=15.0)
        return

    reset_sim_net(ctx)
    orig_token = ctx.relay.get_config()["relay_token"]
    try:
        async def _flow() -> None:
            # 1. Valid token -> PEER_PAIRED on Control
            priv, pub, _, trust = await pair_device(ctx, device_name="T3-02-Dev")
            c_ok, _, _ = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
            await c_ok.close()

            # 2. Rotate token -> old token immediately gets AUTH_REJECTED on Control and Media
            new_tok = f"rot_{secrets.token_hex(16)}"
            ctx.relay.rotate_token(new_token=new_tok, kick_existing=True)

            c_old_ctrl = ctx.relay.make_wss_client(relay_token=orig_token, conn_id=next_conn_id())
            try:
                st_ctrl, _ = await c_old_ctrl.connect_control()
                assert st_ctrl == RelayStatus.AUTH_REJECTED, f"Expected AUTH_REJECTED, got {st_ctrl}"
            finally:
                await c_old_ctrl.close()

            c_old_media = ctx.relay.make_wss_client(relay_token=orig_token, conn_id=next_conn_id())
            try:
                st_media, _ = await c_old_media.connect_media()
                assert st_media == RelayStatus.AUTH_REJECTED, f"Expected AUTH_REJECTED, got {st_media}"
            finally:
                await c_old_media.close()

            # 3. New token succeeds on Control and Media
            c_new, _, _ = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
            await c_new.close()

            # 4. Malformed RP packets (bad magic & trailing Postcard bytes) rejected with AUTH_REJECTED
            import websockets
            from harness.crypto_proto import make_pinned_ssl_context

            info = ctx.relay.get_config()
            ssl_ctx = make_pinned_ssl_context(bytes.fromhex(info["tls_sha256_hex"]))
            async with websockets.connect(info["wss_url"], ssl=ssl_ctx, open_timeout=5.0) as ws_bad:
                await ws_bad.send(b"XX\x01\x01\x00\x00\x00")
                st_bad, _ = decode_relay_reply(bytes(await ws_bad.recv()))
                assert st_bad == RelayStatus.AUTH_REJECTED

            good_rp = encode_relay_register(
                ROLE_CLIENT, CHANNEL_CONTROL, RelayRegisterPayload(info["room_id"], new_tok, next_conn_id())
            )
            body_len = int.from_bytes(good_rp[5:7], "big") + 2
            trailing_rp = good_rp[:5] + body_len.to_bytes(2, "big") + good_rp[7:] + b"\xDE\xAD"
            async with websockets.connect(info["wss_url"], ssl=ssl_ctx, open_timeout=5.0) as ws_trail:
                await ws_trail.send(trailing_rp)
                st_trail, _ = decode_relay_reply(bytes(await ws_trail.recv()))
                assert st_trail == RelayStatus.AUTH_REJECTED

        run_async(_flow(), timeout_s=15.0)
    finally:
        ctx.relay.rotate_token(new_token=orig_token, kick_existing=False)


@register_test(
    "T3-03",
    3,
    [12, 7],
    "Relay Dual-Channel Bridging + Zero-Trust Header Opacity",
    "Verify relay bridges Control & Media ciphertext without inspecting 20B headers, and sends 0x04 PeerDisconnected on Host drop.",
)
def test_t3_03_relay_bridging_zero_trust_opacity(ctx: Any) -> None:
    if ctx.config.mode == "live":
        with LiveStack(ctx, via_sim_net=False, with_sim_net=False, with_host=False) as stack:
            async def _live() -> None:
                host_ws, cli_ws, _ = await open_external_bridge(
                    type("Ctx", (), {"relay": stack.relay})(), bind_media=True
                )
                try:
                    # Control C2H: PING_PONG & MOUSE_MOVE_REL
                    await cli_ws.send_control_frame(
                        FrameType.PING_PONG, encode_ping_pong(9988), flags=FLAG_PING, seq_id=1
                    )
                    _, hdr, body = await host_ws.recv_control_frame()
                    assert hdr.frame_type == FrameType.PING_PONG and decode_ping_pong(body) == 9988

                    await cli_ws.send_control_frame(
                        FrameType.MOUSE_MOVE_REL, encode_mouse_move_rel(123, -456), seq_id=2
                    )
                    _, mhdr, mbody = await host_ws.recv_control_frame()
                    assert (
                        mhdr.frame_type == FrameType.MOUSE_MOVE_REL
                        and decode_mouse_move_rel(mbody) == (123, -456)
                    )

                    # Media H2C: VIDEO_CONFIG + VIDEO_FRAME IDR + Mode B ciphertext opacity
                    cfg_bytes = encode_video_config(1, 1920, 1080, 60, SYNTHETIC_SPS_PPS)
                    assert host_ws.send_media is not None
                    wire_cfg = host_ws.send_media.seal(FrameType.VIDEO_CONFIG, cfg_bytes, seq_id=0)
                    wire_idr = host_ws.send_media.seal(
                        FrameType.VIDEO_FRAME,
                        encode_video_frame(SYNTHETIC_IDR_NAL),
                        flags=FLAG_VIDEO_IDR,
                        seq_id=1,
                    )
                    assert len(wire_cfg) == 1 + 8 + FrameHeader.BYTE_LEN + len(cfg_bytes) + 16
                    assert len(wire_idr) == 1 + 8 + FrameHeader.BYTE_LEN + len(SYNTHETIC_IDR_NAL) + 16
                    assert SYNTHETIC_SPS_PPS not in wire_cfg[9:]
                    assert SYNTHETIC_IDR_NAL not in wire_idr[9:]
                    assert b"\x00\x00\x00\x01\x65" not in wire_idr[9:]
                    hdr_cfg = FrameHeader(FrameType.VIDEO_CONFIG, 0, 0, 0, 0, len(cfg_bytes)).pack()
                    hdr_idr = FrameHeader(
                        FrameType.VIDEO_FRAME, FLAG_VIDEO_IDR, 0, 1, 0, len(SYNTHETIC_IDR_NAL)
                    ).pack()
                    assert hdr_cfg not in wire_cfg[9:] and hdr_idr not in wire_idr[9:]

                    await host_ws.ws_media.send(wire_cfg)
                    await host_ws.ws_media.send(wire_idr)

                    _, m1_hdr, m1_body = await cli_ws.recv_media_frame()
                    _, m2_hdr, m2_body = await cli_ws.recv_media_frame()
                    assert m1_hdr.frame_type == FrameType.VIDEO_CONFIG
                    assert decode_video_config(m1_body)["width"] == 1920
                    assert m2_hdr.frame_type == FrameType.VIDEO_FRAME and (m2_hdr.flags & FLAG_VIDEO_IDR) == 1
                    assert decode_video_frame(m2_body) == SYNTHETIC_IDR_NAL

                    status = stack.relay.get_status()
                    assert status["stats"]["bytes_relayed"] > 0

                    # Drop Host Control -> Client receives RR\x01 PEER_DISCONNECTED (0x04)
                    await host_ws.ws_ctrl.close()
                    try:
                        await asyncio.wait_for(cli_ws.recv_control_frame(), timeout=3.0)
                    except RelayControlNotice as notice:
                        assert notice.status == RelayStatus.PEER_DISCONNECTED
                    else:
                        raise AssertionError("Expected RelayControlNotice(PEER_DISCONNECTED) on host close")
                finally:
                    await host_ws.close()
                    await cli_ws.close()

            run_async(_live(), timeout_s=15.0)
        return

    reset_sim_net(ctx)

    async def _flow() -> None:
        host_ws, cli_ws, _ = await open_external_bridge(ctx, bind_media=True)
        try:
            # Control C2H: PING & MOUSE_MOVE_REL
            await cli_ws.send_control_frame(FrameType.PING_PONG, encode_ping_pong(777_111), flags=FLAG_PING, seq_id=1)
            _, h_ping, b_ping = await host_ws.recv_control_frame()
            assert h_ping.frame_type == FrameType.PING_PONG and decode_ping_pong(b_ping) == 777_111

            await cli_ws.send_control_frame(FrameType.MOUSE_MOVE_REL, encode_mouse_move_rel(123, -456), seq_id=2)
            _, h_mouse, b_mouse = await host_ws.recv_control_frame()
            assert h_mouse.frame_type == FrameType.MOUSE_MOVE_REL and decode_mouse_move_rel(b_mouse) == (123, -456)

            # Media H2C: VIDEO_CONFIG + VIDEO_FRAME IDR
            cfg_bytes = encode_video_config(1, 1920, 1080, 60, SYNTHETIC_SPS_PPS)
            assert host_ws.send_media is not None
            wire_cfg = host_ws.send_media.seal(FrameType.VIDEO_CONFIG, cfg_bytes, seq_id=0)
            wire_idr = host_ws.send_media.seal(
                FrameType.VIDEO_FRAME,
                encode_video_frame(SYNTHETIC_IDR_NAL),
                flags=FLAG_VIDEO_IDR,
                seq_id=1,
            )
            assert len(wire_cfg) == 1 + 8 + FrameHeader.BYTE_LEN + len(cfg_bytes) + 16 and len(wire_cfg) > 20
            assert len(wire_idr) == 1 + 8 + FrameHeader.BYTE_LEN + len(SYNTHETIC_IDR_NAL) + 16 and len(wire_idr) > 20
            assert SYNTHETIC_SPS_PPS not in wire_cfg[9:]
            assert SYNTHETIC_IDR_NAL not in wire_idr[9:] and b"\x00\x00\x00\x01\x65" not in wire_idr[9:]
            hdr_cfg = FrameHeader(FrameType.VIDEO_CONFIG, 0, 0, 0, 0, len(cfg_bytes)).pack()
            hdr_idr = FrameHeader(
                FrameType.VIDEO_FRAME, FLAG_VIDEO_IDR, 0, 1, 0, len(SYNTHETIC_IDR_NAL)
            ).pack()
            assert hdr_cfg not in wire_cfg[9:] and hdr_idr not in wire_idr[9:]

            await host_ws.ws_media.send(wire_cfg)
            await host_ws.ws_media.send(wire_idr)

            _, m1_hdr, m1_body = await cli_ws.recv_media_frame()
            _, m2_hdr, m2_body = await cli_ws.recv_media_frame()
            assert m1_hdr.frame_type == FrameType.VIDEO_CONFIG
            assert decode_video_config(m1_body)["width"] == 1920
            assert m2_hdr.frame_type == FrameType.VIDEO_FRAME and (m2_hdr.flags & FLAG_VIDEO_IDR) == 1
            assert decode_video_frame(m2_body) == SYNTHETIC_IDR_NAL

            # Relay observed only Mode B (0x01) opaque ciphertext for post-auth Control & Media
            obs = ctx.relay.observed_records()
            recent_media = [r for r in obs if r["channel"] == CHANNEL_MEDIA][-2:]
            assert len(recent_media) == 2
            for r, plain_hdr in zip(recent_media, (hdr_cfg, hdr_idr)):
                assert r["envelope_kind"] == ENVELOPE_AEAD
                assert r["length"] >= 45
                assert r["preview_hex"].startswith("01")
                # Slice past 1B envelope + 8B nonce (18 hex chars) so nonce bytes cannot collide with 0x65
                ct_hex = r["preview_hex"][18:]
                ct_prefix = bytes.fromhex(ct_hex)
                assert "0000000165" not in ct_hex and "0000000167" not in ct_hex
                assert b"\x00\x00\x00\x01\x65" not in ct_prefix and b"\x00\x00\x00\x01\x67" not in ct_prefix
                assert ct_prefix != plain_hdr[: len(ct_prefix)]

            # Drop Host Control -> Client receives RR\x01 PEER_DISCONNECTED (0x04)
            await host_ws.ws_ctrl.close()
            try:
                await cli_ws.recv_control_frame()
            except RelayControlNotice as notice:
                assert notice.status == RelayStatus.PEER_DISCONNECTED
            else:
                raise AssertionError("Expected RelayControlNotice(PEER_DISCONNECTED)")
        finally:
            await host_ws.close()
            await cli_ws.close()

    run_async(_flow(), timeout_s=15.0)


@register_test(
    "T3-04",
    3,
    [9, 6],
    "Pairing Binding + 2-RTT Session Auth",
    "Verify 1-time pairing code binding, 2nd reuse rejection, 2-RTT 4-key derivation, and wrong trust_secret / untrusted device rejection.",
)
def test_t3_04_pairing_and_2rtt_auth(ctx: Any) -> None:
    if ctx.config.mode == "live":
        with LiveStack(ctx) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay})()
            run_async(_run_t3_04_flow(lctx), timeout_s=15.0)
        return

    reset_sim_net(ctx)
    run_async(_run_t3_04_flow(ctx), timeout_s=15.0)


async def _run_t3_04_flow(ctx: Any) -> None:
    pairing = ctx.host.create_pairing()
    code = pairing["pairing_code"]

    priv, pub = generate_ed25519_keypair()
    dev_id = compute_device_id(pub)

    # 1. Valid pairing succeeds
    c_pair = ctx.relay.make_wss_client(conn_id=next_conn_id())
    try:
        assert (await c_pair.connect_control_paired())[0] == RelayStatus.PEER_PAIRED
        trust = await c_pair.perform_pairing(code, priv, pub, "T3-04-Phone")
    finally:
        await c_pair.close()

    # 2. Second reuse of same 1-time pairing_code must be rejected
    priv2, pub2 = generate_ed25519_keypair()
    c_reuse = ctx.relay.make_wss_client(conn_id=next_conn_id())
    try:
        await c_reuse.connect_control_paired()
        try:
            await c_reuse.perform_pairing(code, priv2, pub2, "T3-04-Reuse")
            raise AssertionError("Expected pairing code reuse to fail")
        except CryptoError:
            pass
    finally:
        await c_reuse.close()

    # 3. 2-RTT auth derives 4 distinct directional keys and lists device in host trust store
    cli, keys, _ = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
    try:
        distinct = {keys.k_h2c_ctrl, keys.k_c2h_ctrl, keys.k_h2c_media, keys.k_c2h_media}
        assert len(distinct) == 4 and all(len(k) == 32 for k in distinct)
        assert any(d["device_id"] == dev_id and not d["revoked"] for d in ctx.host.list_devices())
    finally:
        await cli.close()

    # 4. Wrong trust_secret fails mac_h verification
    c_bad_sec = ctx.relay.make_wss_client(conn_id=next_conn_id())
    try:
        await c_bad_sec.connect_control_paired()
        try:
            await c_bad_sec.perform_e2ee_auth(priv, pub, b"\x00" * 32)
            raise AssertionError("Expected wrong trust_secret to fail")
        except CryptoError:
            pass
    finally:
        await c_bad_sec.close()

    # 5. Untrusted device_id gets AUTH_REJECT
    u_priv, u_pub = generate_ed25519_keypair()
    c_untrusted = ctx.relay.make_wss_client(conn_id=next_conn_id())
    try:
        await c_untrusted.connect_control_paired()
        try:
            await c_untrusted.perform_e2ee_auth(u_priv, u_pub, os.urandom(32))
            raise AssertionError("Expected untrusted device_id AUTH_REJECT")
        except CryptoError as exc:
            assert "AUTH_REJECT" in str(exc)
    finally:
        await c_untrusted.close()


@register_test(
    "T3-05",
    3,
    [11, 6],
    "Revocation + Active Session Termination",
    "Pair DevA and DevB, revoke DevA mid-session -> immediate termination + AUTH_REJECT on reconnect while DevB works.",
)
def test_t3_05_revocation_active_session_termination(ctx: Any) -> None:
    if ctx.config.mode == "live":
        with LiveStack(ctx) as stack:
            async def _live() -> None:
                lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay})()
                pa, puba, deva, ta = await pair_device(lctx, device_name="Live-DevA")
                pb, pubb, _, tb = await pair_device(lctx, device_name="Live-DevB")
                ca, _, _ = await connect_authenticated_session(lctx, pa, puba, ta, bind_media=True)
                try:
                    rev_res = stack.host.revoke_device(deva)
                    assert rev_res["revoked"] is True
                    assert any(
                        d["device_id"] == deva and d["revoked"] is True
                        for d in stack.host.list_devices()
                    )

                    deadline = asyncio.get_running_loop().time() + 3.0
                    terminated = False
                    while asyncio.get_running_loop().time() < deadline:
                        rem = max(0.05, deadline - asyncio.get_running_loop().time())
                        try:
                            _, hdr, _ = await asyncio.wait_for(ca.recv_control_frame(), timeout=rem)
                            if hdr.frame_type in (
                                FrameType.AUTH_REJECT,
                                FrameType.PING_PONG,
                                FrameType.LAN_CANDIDATES,
                            ):
                                continue
                        except RelayControlNotice as notice:
                            assert notice.status in (
                                RelayStatus.PEER_DISCONNECTED,
                                RelayStatus.REPLACED_BY_NEW_SESSION,
                            ), f"Unexpected relay notice on revocation: {notice.status}"
                            try:
                                await asyncio.wait_for(ca.ws_ctrl.recv(), timeout=1.0)
                            except (ConnectionClosed, ConnectionError, EOFError):
                                pass
                            terminated = True
                            break
                        except (ConnectionClosed, ConnectionError, EOFError):
                            terminated = True
                            break
                    assert terminated, "Expected active DevA session to terminate on revocation"

                    ca_re = stack.relay.make_wss_client(conn_id=next_conn_id())
                    try:
                        await ca_re.connect_control_paired()
                        try:
                            await ca_re.perform_e2ee_auth(pa, puba, ta)
                            raise AssertionError("Revoked device reconnect must fail")
                        except CryptoError as exc:
                            assert "AUTH_REJECT" in str(exc) or "DeviceRevoked" in str(exc)
                    finally:
                        await ca_re.close()

                    cb, _, _ = await connect_authenticated_session(lctx, pb, pubb, tb, bind_media=True)
                    await cb.send_control_frame(FrameType.PING_PONG, encode_ping_pong(42), flags=FLAG_PING, seq_id=1)
                    _, hdr, body = await recv_matching_control(
                        cb,
                        FrameType.PING_PONG,
                        predicate=lambda h, b: (h.flags & FLAG_PONG) == FLAG_PONG and decode_ping_pong(b) == 42,
                    )
                    assert hdr.frame_type == FrameType.PING_PONG and decode_ping_pong(body) == 42
                    await cb.close()
                finally:
                    await ca.close()

            run_async(_live(), timeout_s=15.0)
        return

    reset_sim_net(ctx)

    async def _flow() -> None:
        pa, puba, deva, ta = await pair_device(ctx, device_name="T3-05-DevA")
        pb, pubb, _, tb = await pair_device(ctx, device_name="T3-05-DevB")

        ca, _, _ = await connect_authenticated_session(ctx, pa, puba, ta, bind_media=True)
        try:
            assert ctx.host.get_state()["active_sessions"] == 1
            res = ctx.host.revoke_device(deva)
            assert res["revoked"] is True

            # Active session WS must terminate immediately
            try:
                await asyncio.wait_for(ca.ws_ctrl.recv(), timeout=2.0)
            except (ConnectionClosed, ConnectionError, EOFError):
                pass
            else:
                raise AssertionError("Expected active DevA socket to close on revocation")
            assert any(d["device_id"] == deva and d["revoked"] for d in ctx.host.list_devices())

            # Reconnect attempt by DevA rejected with AUTH_REJECT (403)
            ca_retry = ctx.relay.make_wss_client(conn_id=next_conn_id())
            try:
                await ca_retry.connect_control()
                try:
                    await ca_retry.perform_e2ee_auth(pa, puba, ta)
                    raise AssertionError("Expected AUTH_REJECT (403) for revoked DevA")
                except CryptoError as exc:
                    assert "403" in str(exc) or "AUTH_REJECT" in str(exc)
            finally:
                await ca_retry.close()

            # DevB remains unaffected and connects cleanly
            cb, _, _ = await connect_authenticated_session(ctx, pb, pubb, tb, bind_media=True)
            try:
                await cb.send_control_frame(FrameType.PING_PONG, encode_ping_pong(555), flags=FLAG_PING, seq_id=1)
                _, hdr, body = await cb.recv_control_frame()
                assert hdr.frame_type == FrameType.PING_PONG and decode_ping_pong(body) == 555
            finally:
                await cb.close()
        finally:
            await ca.close()

    run_async(_flow(), timeout_s=15.0)


@register_test(
    "T3-31",
    3,
    [12, 6],
    "Relay Exclusive Session Kick + AUTH_CONFIRM Ordering",
    "Unauthenticated client must not kick active DevA; authenticated DevB post-AUTH_CONFIRM replaces DevA with 0x05.",
)
def test_t3_31_exclusive_session_kick_auth_confirm_ordering(ctx: Any) -> None:
    if ctx.config.mode == "live":
        with LiveStack(ctx) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay})()
            run_async(_run_t3_31(lctx), timeout_s=15.0)
        return

    reset_sim_net(ctx)
    run_async(_run_t3_31(ctx), timeout_s=15.0)


async def _run_t3_31(ctx: Any) -> None:
    pa, puba, _, ta = await pair_device(ctx, device_name="T3-31-DevA")
    pb, pubb, _, tb = await pair_device(ctx, device_name="T3-31-DevB")

    dev_a, _, _ = await connect_authenticated_session(ctx, pa, puba, ta, bind_media=True)
    attacker = ctx.relay.make_wss_client(conn_id=next_conn_id())
    dev_b = None
    try:
        # 1. Attacker with valid room_id + relay_token sends untrusted AUTH_HELLO -> must NOT kick DevA
        st_att, _ = await attacker.connect_control_paired()
        assert st_att == RelayStatus.PEER_PAIRED
        atk_priv, atk_pub = generate_ed25519_keypair()
        _, e_atk_pub = generate_x25519_keypair()
        nonce_atk = os.urandom(32)
        sig_atk = ed25519_sign(
            atk_priv,
            compute_auth_hello_transcript(e_atk_pub, nonce_atk, ctx.relay.get_config()["room_id"]),
        )
        hello_atk = encode_auth_hello(
            compute_device_id(atk_pub), atk_pub, e_atk_pub, nonce_atk, "H264", sig_atk
        )
        await attacker.ws_ctrl.send(encode_mode_a(FrameType.AUTH_HELLO, hello_atk))
        await wait_host_state(ctx.host, lambda s: s["active_sessions"] == 1)

        await dev_a.send_control_frame(FrameType.PING_PONG, encode_ping_pong(100), flags=FLAG_PING, seq_id=1)
        _, phdr, pbody = await recv_matching_control(
            dev_a,
            FrameType.PING_PONG,
            predicate=lambda h, b: (h.flags & FLAG_PONG) == FLAG_PONG and decode_ping_pong(b) == 100,
        )
        assert phdr.frame_type == FrameType.PING_PONG and decode_ping_pong(pbody) == 100

        # 2. Authenticated DevB completes AUTH_CONFIRM -> DevA receives REPLACED_BY_NEW_SESSION (0x05)
        dev_b, _, _ = await connect_authenticated_session(ctx, pb, pubb, tb, bind_media=True)
        try:
            for _ in range(16):
                await asyncio.wait_for(dev_a.recv_control_frame(), timeout=3.0)
            raise AssertionError("Expected DevA to receive RelayControlNotice(REPLACED_BY_NEW_SESSION)")
        except RelayControlNotice as notice:
            assert notice.status == RelayStatus.REPLACED_BY_NEW_SESSION

        # DevB now owns the active session
        await wait_host_state(ctx.host, lambda s: s["active_sessions"] == 1)
        await dev_b.send_control_frame(FrameType.PING_PONG, encode_ping_pong(200), flags=FLAG_PING, seq_id=1)
        _, b_hdr, b_body = await recv_matching_control(
            dev_b,
            FrameType.PING_PONG,
            predicate=lambda h, b: (h.flags & FLAG_PONG) == FLAG_PONG and decode_ping_pong(b) == 200,
        )
        assert b_hdr.frame_type == FrameType.PING_PONG and decode_ping_pong(b_body) == 200
    finally:
        await attacker.close()
        await dev_a.close()
        if dev_b is not None:
            await dev_b.close()
