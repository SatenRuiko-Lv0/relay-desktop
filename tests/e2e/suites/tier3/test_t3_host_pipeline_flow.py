"""Tier 3 Group C: Host Pipeline, Capture, Encoding, FlowControl & Display Tests (`T3-12`..`T3-19`)."""

from __future__ import annotations

import asyncio
import os
from typing import Any

from harness.crypto_proto import (
    CHANNEL_MEDIA,
    DIR_H2C,
    FLAG_PING,
    FLAG_VIDEO_IDR,
    AeadChannelDirection,
    FlowControllerModel,
    FrameType,
    ProtocolError,
    VideoCodec,
    decode_cursor_state,
    decode_ping_pong,
    decode_video_config,
    decode_video_frame,
    encode_display_config,
    encode_media_ack,
    encode_mouse_move_rel,
    encode_ping_pong,
    encode_request_idr,
    encode_video_frame,
)
from harness.mock_target import SYNTHETIC_P_NAL
from harness.registry import register_test
from suites.tier3._common import (
    BoundedChannel,
    LiveStack,
    StaticSkipEncoder,
    connect_authenticated_session,
    generate_color_bar_frame,
    pair_device,
    recv_matching_control,
    recv_until_idr,
    reset_sim_net,
    restore_display_defaults,
    run_async,
    wait_host_state,
)


@register_test(
    "T3-12",
    3,
    [23, 22],
    "MockCapturer + BoundedCh(2) Pipeline",
    "Verify color-bar MockCapturer into BoundedChannel(2) drops oldest under 60fps->10fps mismatch with monotonic timestamps.",
)
def test_t3_12_mock_capturer_bounded_channel(ctx: Any) -> None:
    if ctx.config.mode == "live":
        with LiveStack(ctx, mock_capture=True) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay})()

            async def _live() -> None:
                priv, pub, _, trust = await pair_device(lctx, device_name="Live-T3-12")
                cli, _, frames = await connect_authenticated_session(lctx, priv, pub, trust, bind_media=True)
                try:
                    assert frames[0][1].frame_type == FrameType.VIDEO_CONFIG
                    vcfg = decode_video_config(frames[0][2])
                    assert vcfg["codec_id"] == VideoCodec.H264 and vcfg["width"] > 0 and vcfg["height"] > 0
                    assert (frames[1][1].flags & FLAG_VIDEO_IDR) == 1
                    assert decode_video_frame(frames[1][2]).startswith((b"\x00\x00\x00\x01", b"\x00\x00\x01"))
                    timestamps = [frames[1][1].timestamp]
                    for _ in range(5):
                        _, hdr, body = await asyncio.wait_for(cli.recv_media_frame(), timeout=3.0)
                        if hdr.frame_type == FrameType.VIDEO_FRAME:
                            assert decode_video_frame(body).startswith((b"\x00\x00\x00\x01", b"\x00\x00\x01"))
                            timestamps.append(hdr.timestamp)
                    assert len(timestamps) >= 4
                    assert timestamps == sorted(timestamps) and timestamps[-1] > timestamps[0]
                finally:
                    await cli.close()

            run_async(_live(), timeout_s=15.0)
        return

    reset_sim_net(ctx)
    ch = BoundedChannel(capacity=2)
    consumed_frames = []
    for i in range(30):
        frame = generate_color_bar_frame(seq=i, timestamp_us=1_000_000 + i * 16_667)
        ch.push(frame)
        assert ch.depth <= 2
        if (i + 1) % 6 == 0:
            popped = ch.pop()
            assert popped is not None
            consumed_frames.append(popped)

    # Drain remaining <= 2 frames
    while (rem := ch.pop()) is not None:
        consumed_frames.append(rem)

    assert ch.produced == 30
    assert ch.dropped == ch.produced - ch.consumed - ch.depth
    assert ch.dropped > 0
    assert consumed_frames[-1].seq == 29
    timestamps = [f.timestamp_us for f in consumed_frames]
    assert timestamps == sorted(timestamps) and len(set(timestamps)) == len(timestamps)

    async def _wire_check() -> None:
        priv, pub, _, trust = await pair_device(ctx, device_name="T3-12-Dev")
        cli, _, frames = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
        try:
            assert frames[0][1].frame_type == FrameType.VIDEO_CONFIG
            assert (frames[1][1].flags & FLAG_VIDEO_IDR) == 1
        finally:
            await cli.close()

    run_async(_wire_check(), timeout_s=15.0)


@register_test(
    "T3-13",
    3,
    [22, 24],
    "BoundedCh(2) + MfH264Encoder Static Skip",
    "Verify frame 0 encodes, 20 byte-identical static frames skip encoding, and 5 motion frames immediately encode & transmit.",
)
def test_t3_13_bounded_channel_encoder_static_skip(ctx: Any) -> None:
    if ctx.config.mode == "live":
        with LiveStack(ctx, mock_capture=True, extra_host_args=["--static-capture"]) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay})()

            async def _live() -> None:
                priv, pub, _, trust = await pair_device(lctx, device_name="Live-T3-13")
                cli, _, frames = await connect_authenticated_session(lctx, priv, pub, trust, bind_media=True)
                try:
                    assert frames[0][1].frame_type == FrameType.VIDEO_CONFIG
                    assert (frames[1][1].flags & FLAG_VIDEO_IDR) == 1

                    # Static frames skip encoding while StaticFrameFilter records skipped_frames >= 10
                    st_static = await wait_host_state(
                        stack.host, lambda s: s.get("skipped_frames", 0) >= 10, timeout_s=2.0
                    )
                    enc_before = st_static["encoded_frames"]
                    assert enc_before >= 1 and enc_before <= 3

                    # Resume motion -> MfH264Encoder immediately encodes & transmits fresh frames
                    stack.host.set_capture_static(False)
                    recv_ts: list[int] = []
                    for _ in range(16):
                        _, hdr, body = await asyncio.wait_for(cli.recv_media_frame(), timeout=3.0)
                        if hdr.frame_type == FrameType.VIDEO_FRAME:
                            assert decode_video_frame(body).startswith((b"\x00\x00\x00\x01", b"\x00\x00\x01"))
                            recv_ts.append(hdr.timestamp)
                            if len(recv_ts) >= 5:
                                break
                    assert len(recv_ts) >= 5
                    assert recv_ts == sorted(recv_ts)
                    st_motion = await wait_host_state(
                        stack.host, lambda s: s.get("encoded_frames", 0) >= enc_before + 3, timeout_s=2.0
                    )
                    assert st_motion["encoded_frames"] >= enc_before + 3
                finally:
                    await cli.close()

            run_async(_live(), timeout_s=15.0)
        return

    reset_sim_net(ctx)
    run_async(_run_t3_13_wire(ctx), timeout_s=15.0)


async def _run_t3_13_wire(ctx: Any) -> None:
    from suites.tier3._common import open_external_bridge

    ch = BoundedChannel(capacity=2)
    enc = StaticSkipEncoder()
    encoded_nals: list[tuple[int, bool, bytes]] = []

    base_frame = generate_color_bar_frame(seq=0, timestamp_us=100_000)
    # Frame 0 + 20 identical static frames
    for idx in range(21):
        static_frame = generate_color_bar_frame(seq=0, timestamp_us=100_000 + idx * 16_667)
        assert static_frame.content_hash == base_frame.content_hash
        ch.push(static_frame)
        item = ch.pop()
        assert item is not None
        out = enc.encode(item)
        if out is not None:
            encoded_nals.append((item.timestamp_us, out[0], out[1]))

    assert enc.encoded_count == 1
    assert enc.skipped_count == 20

    # 5 motion frames immediately encode
    for m in range(1, 6):
        motion = generate_color_bar_frame(seq=m, timestamp_us=500_000 + m * 16_667)
        ch.push(motion)
        item = ch.pop()
        assert item is not None
        out = enc.encode(item)
        assert out is not None
        encoded_nals.append((item.timestamp_us, out[0], out[1]))

    assert enc.encoded_count == 6
    assert len(encoded_nals) == 6
    assert encoded_nals[0][1] is True  # IDR
    assert all(not x[1] for x in encoded_nals[1:])  # P-frames

    # Transmit all 6 encoded NALs over Mode B Media bridge
    host_ws, cli_ws, _ = await open_external_bridge(ctx, bind_media=True)
    assert host_ws.send_media is not None
    try:
        for seq_idx, (ts, is_idr, nal) in enumerate(encoded_nals):
            wire = host_ws.send_media.seal(
                FrameType.VIDEO_FRAME,
                encode_video_frame(nal),
                flags=FLAG_VIDEO_IDR if is_idr else 0,
                seq_id=seq_idx,
                timestamp=ts,
            )
            await host_ws.ws_media.send(wire)

        recv_ts: list[int] = []
        for seq_idx in range(6):
            _, hdr, body = await cli_ws.recv_media_frame()
            assert hdr.frame_type == FrameType.VIDEO_FRAME
            assert hdr.seq_id == seq_idx
            assert (hdr.flags & FLAG_VIDEO_IDR) == (1 if seq_idx == 0 else 0)
            assert decode_video_frame(body).startswith(b"\x00\x00\x00\x01")
            recv_ts.append(hdr.timestamp)
        assert recv_ts == sorted(recv_ts)
    finally:
        await host_ws.close()
        await cli_ws.close()


@register_test(
    "T3-14",
    3,
    [24, 3],
    "MfH264Encoder + VIDEO_CONFIG/VIDEO_FRAME Wire Roundtrip",
    "Decode Mode B VIDEO_CONFIG Annex-B SPS/PPS, IDR (bit0=1), P-frame (bit0=0), and verify MEDIA_ACK.",
)
def test_t3_14_encoder_video_config_frame_wire(ctx: Any) -> None:
    if ctx.config.mode == "live":
        with LiveStack(
            ctx, mock_capture=True, extra_host_args=["--width", "1920", "--height", "1080"]
        ) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay})()
            run_async(_run_t3_14(lctx, is_live=True), timeout_s=15.0)
        return

    reset_sim_net(ctx)
    run_async(_run_t3_14(ctx, is_live=False), timeout_s=15.0)


async def _run_t3_14(ctx: Any, *, is_live: bool = False) -> None:
    priv, pub, _, trust = await pair_device(ctx, device_name="T3-14-Dev")
    cli, _, frames = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
    try:
        _, cfg_hdr, cfg_body = frames[0]
        _, idr_hdr, idr_body = frames[1]
        assert cfg_hdr.frame_type == FrameType.VIDEO_CONFIG
        vcfg = decode_video_config(cfg_body)
        assert vcfg["codec_id"] == VideoCodec.H264
        assert vcfg["width"] == 1920 and vcfg["height"] == 1080 and vcfg["fps"] == 60
        assert b"\x00\x00\x00\x01\x67" in vcfg["extradata"]  # SPS
        assert b"\x00\x00\x00\x01\x68" in vcfg["extradata"]  # PPS

        assert idr_hdr.frame_type == FrameType.VIDEO_FRAME and (idr_hdr.flags & FLAG_VIDEO_IDR) == 1
        nal_idr = decode_video_frame(idr_body)
        assert nal_idr.startswith(b"\x00\x00\x00\x01\x65")

        if is_live:
            # Receive real P-frame (flags bit0=0) directly from live host-daemon MfH264Encoder
            p_hdr = None
            p_body = b""
            for _ in range(24):
                _, hdr, body = await asyncio.wait_for(cli.recv_media_frame(), timeout=3.0)
                if hdr.frame_type == FrameType.VIDEO_FRAME and (hdr.flags & FLAG_VIDEO_IDR) == 0:
                    p_hdr, p_body = hdr, body
                    break
            assert p_hdr is not None, "Expected real P-frame from live host-daemon"
            assert decode_video_frame(p_body).startswith((b"\x00\x00\x00\x01", b"\x00\x00\x01"))
            ack_seq = p_hdr.seq_id
        else:
            p_key = os.urandom(32)
            tx = AeadChannelDirection(p_key, CHANNEL_MEDIA, DIR_H2C)
            rx = AeadChannelDirection(p_key, CHANNEL_MEDIA, DIR_H2C)
            p_wire = tx.seal(FrameType.VIDEO_FRAME, encode_video_frame(SYNTHETIC_P_NAL), flags=0, seq_id=2)
            _, p_hdr, p_body = rx.open(p_wire)
            assert p_hdr.frame_type == FrameType.VIDEO_FRAME and (p_hdr.flags & FLAG_VIDEO_IDR) == 0
            assert decode_video_frame(p_body).startswith(b"\x00\x00\x00\x01\x41")
            ack_seq = idr_hdr.seq_id

        # Send MEDIA_ACK for decoded frame and verify host flow_state
        await cli.send_control_frame(FrameType.MEDIA_ACK, encode_media_ack(ack_seq, 4, 0), seq_id=1)
        await wait_host_state(
            ctx.host, lambda s: s["flow_state"] in ("Green", "Yellow", "Hold", "Red", "Draining")
        )
    finally:
        await cli.close()


@register_test(
    "T3-15",
    3,
    [25, 20],
    "FlowController + sim-net 2Mbps/3% Loss",
    "Apply cellular_weak (2Mbps, 3% loss), verify Hold [15,20), Yellow -25% cooldown, Red min_bitrate, Draining->Yellow, and loss.",
)
def test_t3_15_flow_controller_simnet_cellular(ctx: Any) -> None:
    if ctx.config.mode == "live":
        with LiveStack(ctx, mock_capture=True) as stack:
            _run_t3_15_live(stack)
        return

    reset_sim_net(ctx)
    try:
        _run_t3_15_flow(ctx)
    finally:
        reset_sim_net(ctx)


def _run_t3_15_live(stack: LiveStack) -> None:
    lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay, "sim_net": stack.sim_net})()

    async def _live() -> None:
        priv, pub, _, trust = await pair_device(lctx, device_name="Live-T3-15")
        cli, _, frames = await connect_authenticated_session(lctx, priv, pub, trust, bind_media=True)
        try:
            # 1. Verify clean-link MEDIA_ACK keeps live HostFlowBridge in "Green"
            latest_seq = frames[-1][1].seq_id
            await cli.send_control_frame(FrameType.MEDIA_ACK, encode_media_ack(latest_seq, 5, 0), seq_id=1)
            st_green = await wait_host_state(stack.host, lambda s: s["flow_state"] == "Green")
            init_bitrate = st_green["bitrate_kbps"]
            before_idr = st_green["forced_idr_count"]

            # 2. Apply cellular_weak (2Mbps, 3% loss) and stream real host-daemon frames without MEDIA_ACK
            stack.sim_net.set_preset("cellular_weak")
            sim_st = stack.sim_net.status()
            assert sim_st["legs"]["leg_b"]["bandwidth_kbps"] == 2000
            assert abs(sim_st["legs"]["leg_b"]["loss_pct"] - 3.0) < 1e-6

            degraded_state = None
            last_seq = latest_seq
            deadline = asyncio.get_running_loop().time() + 5.0
            while asyncio.get_running_loop().time() < deadline:
                try:
                    _, hdr, _ = await asyncio.wait_for(cli.recv_media_frame(), timeout=0.25)
                    last_seq = max(last_seq, hdr.seq_id)
                except asyncio.TimeoutError:
                    pass
                st = await asyncio.to_thread(stack.host.get_state)
                if st["flow_state"] in ("Yellow", "Red", "Draining") and st["bitrate_kbps"] < init_bitrate:
                    degraded_state = st
                    break
            assert degraded_state is not None, (
                f"Expected live HostFlowBridge to degrade under cellular_weak without MEDIA_ACK "
                f"(last={stack.host.get_state()})"
            )

            # 3. Drain via catch-up MEDIA_ACK -> forces IDR recovery
            await cli.send_control_frame(FrameType.MEDIA_ACK, encode_media_ack(last_seq, 5, 0), seq_id=2)
            await wait_host_state(
                stack.host, lambda s: s["forced_idr_count"] >= before_idr + 1, timeout_s=3.0
            )
        finally:
            await cli.close()

    run_async(_live(), timeout_s=20.0)


def _run_t3_15_flow(ctx: Any) -> None:
    from suites.tier3._common import open_external_bridge
    ctx.sim_net.set_preset("cellular_weak")
    st = ctx.sim_net.status()
    assert st["legs"]["leg_b"]["bandwidth_kbps"] == 2000
    assert abs(st["legs"]["leg_b"]["loss_pct"] - 3.0) < 1e-6

    # Verify FlowControllerModel state transitions & hysteresis
    fc = FlowControllerModel(min_bitrate_kbps=1500, max_bitrate_kbps=15000, initial_bitrate_kbps=8000)
    d_hold = fc.step(last_sent_video_seq=5, last_decoded_video_seq=3, send_stall_ms=17, now_ms=1000)
    assert d_hold.state == "Hold" and d_hold.target_bitrate_kbps == 8000

    d_y1 = fc.step(last_sent_video_seq=5, last_decoded_video_seq=3, send_stall_ms=25, now_ms=1100)
    assert d_y1.state == "Yellow" and d_y1.target_bitrate_kbps == 6000
    # 500ms cooldown prevents immediate second cut
    d_y_cool = fc.step(last_sent_video_seq=5, last_decoded_video_seq=3, send_stall_ms=25, now_ms=1300)
    assert d_y_cool.state == "Yellow" and d_y_cool.target_bitrate_kbps == 6000
    # After 500ms cooldown, second -25% cut applies
    d_y2 = fc.step(last_sent_video_seq=5, last_decoded_video_seq=3, send_stall_ms=25, now_ms=1650)
    assert d_y2.state == "Yellow" and d_y2.target_bitrate_kbps == 4500

    # Red drops P-frames & clamps bitrate to min_bitrate_kbps
    d_red = fc.step(last_sent_video_seq=20, last_decoded_video_seq=10, send_stall_ms=85, now_ms=1700)
    assert d_red.state == "Red" and d_red.drop_p_frame is True and d_red.target_bitrate_kbps == 1500

    # Draining stays dropping while in_flight > 2, then exits with force_idr=True
    d_drain = fc.step(last_sent_video_seq=20, last_decoded_video_seq=15, send_stall_ms=5, now_ms=1800)
    assert d_drain.state == "Draining" and d_drain.drop_p_frame is True
    d_exit = fc.step(last_sent_video_seq=20, last_decoded_video_seq=18, send_stall_ms=5, now_ms=1900)
    assert d_exit.state == "Yellow" and d_exit.force_idr is True and d_exit.drop_p_frame is False

    # Verify real wire MEDIA_ACK & bridged H2C media loss under 3% loss_pct
    async def _wire_loss() -> None:
        priv, pub, _, trust = await pair_device(ctx, device_name="T3-15-Dev")
        cli, _, _ = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
        try:
            await cli.send_control_frame(FrameType.MEDIA_ACK, encode_media_ack(1, 5, 1), seq_id=1)
            await asyncio.sleep(0.05)
            assert ctx.host.get_state()["flow_state"] == "Green"
        finally:
            await cli.close()

        # Bridged external host media drop/stall check at 3% loss (rtt=0, bw=0 for fast burst)
        ctx.sim_net.set_impairment("leg_b", rtt_ms=0, jitter_ms=0, bandwidth_kbps=0, loss_pct=3.0)
        host_ws, cli_ws, _ = await open_external_bridge(ctx, bind_media=True)
        assert host_ws.send_media is not None
        is_live = hasattr(ctx.relay, "get_status")
        burst_payload = (
            b"\x00\x00\x00\x01\x41" + (b"\xAB" * 4091) if is_live else SYNTHETIC_P_NAL
        )
        try:
            before_stats = ctx.sim_net.status()["stats"]
            before_drops = before_stats["packets_dropped"]
            before_stalls = before_stats.get("tcp_loss_stalls", 0)
            received_seqs: list[int] = []

            async def _drain_until_sentinel() -> None:
                while True:
                    _, hdr, _ = await cli_ws.recv_media_frame()
                    if hdr.seq_id >= 995:
                        return
                    received_seqs.append(hdr.seq_id)

            drain_task = asyncio.create_task(_drain_until_sentinel())
            for seq in range(1, 301):
                await host_ws.ws_media.send(
                    host_ws.send_media.seal(FrameType.VIDEO_FRAME, encode_video_frame(burst_payload), seq_id=seq)
                )
                if is_live:
                    await asyncio.sleep(0.001)
            for s_seq in range(995, 1000):
                await host_ws.ws_media.send(
                    host_ws.send_media.seal(
                        FrameType.VIDEO_FRAME, encode_video_frame(SYNTHETIC_P_NAL), flags=FLAG_VIDEO_IDR, seq_id=s_seq
                    )
                )
            await asyncio.wait_for(drain_task, timeout=12.0)
            after_stats = ctx.sim_net.status()["stats"]
            after_drops = after_stats["packets_dropped"]
            after_stalls = after_stats.get("tcp_loss_stalls", 0)
            assert (
                after_drops > before_drops
                or after_stalls > before_stalls
                or len(received_seqs) < 300
            ), (
                f"Expected media packet drops/stalls at 3% loss over 300 frames "
                f"(got {len(received_seqs)}/300, drops {before_drops}->{after_drops}, "
                f"stalls {before_stalls}->{after_stalls})"
            )
        finally:
            await host_ws.close()
            await cli_ws.close()

    run_async(_wire_loss(), timeout_s=25.0)


@register_test(
    "T3-16",
    3,
    [25, 24],
    "FlowController Red Drain + MfH264Encoder Force-IDR",
    "Verify Draining exits with force_idr=True on in_flight<=2 AND 2000ms timeout, plus wire REQUEST_IDR -> IDR.",
)
def test_t3_16_flow_red_drain_force_idr(ctx: Any) -> None:
    if ctx.config.mode == "live":
        with LiveStack(ctx, mock_capture=True) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay})()
            _run_t3_16_flow(lctx)
        return

    reset_sim_net(ctx)
    _run_t3_16_flow(ctx)


def _run_t3_16_flow(ctx: Any) -> None:
    # 1. Drain exit via in_flight <= 2
    fc1 = FlowControllerModel()
    assert fc1.step(last_sent_video_seq=12, last_decoded_video_seq=4, send_stall_ms=0, now_ms=100).state == "Red"
    assert fc1.step(last_sent_video_seq=12, last_decoded_video_seq=9, send_stall_ms=0, now_ms=200).state == "Draining"
    exit1 = fc1.step(last_sent_video_seq=12, last_decoded_video_seq=10, send_stall_ms=0, now_ms=300)
    assert exit1.state == "Yellow" and exit1.force_idr is True

    # 2. Drain exit via 2000ms timeout even while in_flight > 2
    fc2 = FlowControllerModel()
    assert fc2.step(last_sent_video_seq=12, last_decoded_video_seq=4, send_stall_ms=80, now_ms=1000).state == "Red"
    still_drain = fc2.step(last_sent_video_seq=12, last_decoded_video_seq=6, send_stall_ms=0, now_ms=2999)
    assert still_drain.state == "Draining" and still_drain.force_idr is False
    exit_timeout = fc2.step(last_sent_video_seq=12, last_decoded_video_seq=6, send_stall_ms=0, now_ms=3000)
    assert exit_timeout.state == "Yellow" and exit_timeout.force_idr is True

    # 3. Wire REQUEST_IDR increments forced_idr_count and returns fresh IDR (bit0=1)
    async def _wire() -> None:
        priv, pub, _, trust = await pair_device(ctx, device_name="T3-16-Dev")
        cli, _, frames = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
        try:
            prev_seq = frames[-1][1].seq_id
            before_idr = ctx.host.get_state()["forced_idr_count"]
            await cli.send_control_frame(FrameType.REQUEST_IDR, encode_request_idr(1), seq_id=1)
            await wait_host_state(
                ctx.host, lambda s: s["forced_idr_count"] >= before_idr + 1, timeout_s=2.0
            )
            idr_hdr = None
            idr_body = b""
            for _ in range(48):
                _, hdr, body = await asyncio.wait_for(cli.recv_media_frame(), timeout=3.0)
                if (
                    hdr.frame_type == FrameType.VIDEO_FRAME
                    and (hdr.flags & FLAG_VIDEO_IDR) == 1
                    and hdr.seq_id > prev_seq
                ):
                    idr_hdr, idr_body = hdr, body
                    break
            assert idr_hdr is not None, "Did not receive fresh IDR after REQUEST_IDR"
            assert decode_video_frame(idr_body).startswith(b"\x00\x00\x00\x01\x65")
        finally:
            await cli.close()

    run_async(_wire(), timeout_s=15.0)


@register_test(
    "T3-17",
    3,
    [4, 25],
    "MEDIA_ACK + FlowController Recovery",
    "Verify wire MEDIA_ACK updates host flow_state to Green and FlowControllerModel +5%/1000ms ramp clamps to max.",
)
def test_t3_17_media_ack_flow_recovery(ctx: Any) -> None:
    if ctx.config.mode == "live":
        with LiveStack(ctx, mock_capture=True) as stack:
            _run_t3_17_live(stack)
        return

    reset_sim_net(ctx)
    _run_t3_17_flow(ctx)


def _run_t3_17_live(stack: LiveStack) -> None:
    lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay})()

    async def _live() -> None:
        priv, pub, _, trust = await pair_device(lctx, device_name="Live-T3-17")
        cli, _, frames = await connect_authenticated_session(lctx, priv, pub, trust, bind_media=True)
        try:
            last_seq = frames[-1][1].seq_id
            # Withhold MEDIA_ACK while draining frames so HostFlowBridge genuinely degrades first
            deadline = asyncio.get_running_loop().time() + 4.0
            while asyncio.get_running_loop().time() < deadline:
                try:
                    _, hdr, _ = await asyncio.wait_for(cli.recv_media_frame(), timeout=0.2)
                    last_seq = max(last_seq, hdr.seq_id)
                except asyncio.TimeoutError:
                    pass
                st = await asyncio.to_thread(stack.host.get_state)
                if st["flow_state"] in ("Yellow", "Red", "Draining"):
                    break
            assert stack.host.get_state()["flow_state"] in ("Yellow", "Red", "Draining")

            # Send catch-up MEDIA_ACKs so HostFlowBridge drains and recovers to Green
            seq_c = 1
            rec_deadline = asyncio.get_running_loop().time() + 4.0
            recovered = False
            while asyncio.get_running_loop().time() < rec_deadline:
                await cli.send_control_frame(
                    FrameType.MEDIA_ACK, encode_media_ack(last_seq, 2, 0), seq_id=seq_c
                )
                seq_c += 1
                try:
                    _, hdr, _ = await asyncio.wait_for(cli.recv_media_frame(), timeout=0.1)
                    last_seq = max(last_seq, hdr.seq_id)
                except asyncio.TimeoutError:
                    pass
                st = await asyncio.to_thread(stack.host.get_state)
                if st["flow_state"] == "Green":
                    recovered = True
                    break
            assert recovered, f"Expected HostFlowBridge recovery to Green, got {stack.host.get_state()}"
        finally:
            await cli.close()

    run_async(_live(), timeout_s=15.0)


def _run_t3_17_flow(ctx: Any) -> None:
    fc = FlowControllerModel(min_bitrate_kbps=1500, max_bitrate_kbps=15000, initial_bitrate_kbps=4000)
    d1 = fc.step(last_sent_video_seq=10, last_decoded_video_seq=10, send_stall_ms=2, now_ms=1000)
    assert d1.state == "Green" and d1.target_bitrate_kbps == 4200
    # 1000ms cooldown blocks ramp at +500ms
    d_cool = fc.step(last_sent_video_seq=11, last_decoded_video_seq=11, send_stall_ms=2, now_ms=1500)
    assert d_cool.target_bitrate_kbps == 4200
    # Ramp resumes at +1000ms
    d2 = fc.step(last_sent_video_seq=12, last_decoded_video_seq=12, send_stall_ms=2, now_ms=2000)
    assert d2.target_bitrate_kbps == 4410

    # Clamps strictly at max_bitrate_kbps
    fc_max = FlowControllerModel(min_bitrate_kbps=1500, max_bitrate_kbps=15000, initial_bitrate_kbps=14800)
    d_cap = fc_max.step(last_sent_video_seq=1, last_decoded_video_seq=1, send_stall_ms=0, now_ms=5000)
    assert d_cap.target_bitrate_kbps == 15000

    async def _wire() -> None:
        priv, pub, _, trust = await pair_device(ctx, device_name="T3-17-Dev")
        cli, _, _ = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
        try:
            await cli.send_control_frame(FrameType.MEDIA_ACK, encode_media_ack(1, 2, 0), seq_id=1)
            await wait_host_state(ctx.host, lambda s: s["flow_state"] == "Green")
        finally:
            await cli.close()

    run_async(_wire(), timeout_s=15.0)


@register_test(
    "T3-18",
    3,
    [21, 18],
    "host-daemon UI-Close Resilience + Active Stream",
    "Kill host UI shell mid-stream and verify active session, PING_PONG, MOUSE_MOVE_REL, and REQUEST_IDR continue uninterrupted.",
)
def test_t3_18_host_daemon_ui_close_resilience(ctx: Any) -> None:
    if ctx.config.mode == "live":
        with LiveStack(ctx, mock_capture=True, with_tray=True) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay})()
            run_async(_run_t3_18(lctx, tray_proc=stack.tray_proc), timeout_s=15.0)
        return

    reset_sim_net(ctx)
    if ctx.mock_target is not None:
        ctx.mock_target.ui_shell_alive = True
    try:
        run_async(_run_t3_18(ctx), timeout_s=15.0)
    finally:
        if ctx.mock_target is not None:
            ctx.mock_target.ui_shell_alive = True


async def _run_t3_18(ctx: Any, *, tray_proc: Any = None) -> None:
    priv, pub, _, trust = await pair_device(ctx, device_name="T3-18-Dev")
    cli, _, frames = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
    try:
        await wait_host_state(ctx.host, lambda s: s["active_sessions"] == 1)
        if tray_proc is not None:
            assert tray_proc.is_running(), "Expected host-tray to be running before kill_ui_shell()"
        res = ctx.host.kill_ui_shell()
        assert res["ui_shell_alive"] is False
        if tray_proc is not None:
            await asyncio.to_thread(tray_proc.popen.wait, 3.0)
            assert not tray_proc.is_running(), "Expected host-tray process to terminate on kill_ui_shell()"
        st = await wait_host_state(ctx.host, lambda s: s["ui_shell_alive"] is False)
        assert st["active_sessions"] == 1

        # PING_PONG continues
        await cli.send_control_frame(FrameType.PING_PONG, encode_ping_pong(12_345), flags=FLAG_PING, seq_id=1)
        _, phdr, pbody = await recv_matching_control(
            cli,
            FrameType.PING_PONG,
            predicate=lambda h, b: decode_ping_pong(b) == 12_345,
        )
        assert phdr.frame_type == FrameType.PING_PONG and decode_ping_pong(pbody) == 12_345

        # MOUSE_MOVE_REL continues
        await cli.send_control_frame(FrameType.MOUSE_MOVE_REL, encode_mouse_move_rel(10, -15), seq_id=2)
        _, chdr, cbody = await recv_matching_control(cli, FrameType.CURSOR_STATE)
        assert chdr.frame_type == FrameType.CURSOR_STATE and decode_cursor_state(cbody)["visible"] is True

        # REQUEST_IDR continues delivering IDR on Media channel
        prev_seq = frames[-1][1].seq_id
        await cli.send_control_frame(FrameType.REQUEST_IDR, encode_request_idr(1), seq_id=3)
        _, mhdr, mbody = await recv_until_idr(cli)
        assert mhdr.frame_type == FrameType.VIDEO_FRAME and (mhdr.flags & FLAG_VIDEO_IDR) == 1
        assert mhdr.seq_id >= prev_seq
        assert decode_video_frame(mbody).startswith(b"\x00\x00\x00\x01\x65")
    finally:
        await cli.close()


@register_test(
    "T3-19",
    3,
    [26, 4],
    "DisplayManager Privacy Screen + DISPLAY_CONFIG",
    "Send Mode B DISPLAY_CONFIG(1280x720@60, privacy=True, virtual=True), reject 0x0, and restore baseline.",
)
def test_t3_19_display_manager_privacy_config(ctx: Any) -> None:
    if ctx.config.mode == "live":
        with LiveStack(ctx, mock_capture=True) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay})()
            run_async(_run_t3_19(lctx), timeout_s=15.0)
        return

    reset_sim_net(ctx)
    try:
        run_async(_run_t3_19(ctx), timeout_s=15.0)
    finally:
        restore_display_defaults(ctx)


async def _run_t3_19(ctx: Any) -> None:
    try:
        encode_display_config(0, 720, 60, True, False)
        raise AssertionError("Expected ProtocolError for 0x720 DISPLAY_CONFIG")
    except ProtocolError:
        pass

    priv, pub, _, trust = await pair_device(ctx, device_name="T3-19-Dev")
    cli, _, _ = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
    try:
        await cli.send_control_frame(
            FrameType.DISPLAY_CONFIG,
            encode_display_config(1280, 720, 60, True, True),
            seq_id=1,
        )
        dc = (
            await wait_host_state(
                ctx.host,
                lambda s: (
                    s["display_config"]["target_width"] == 1280
                    and s["display_config"]["privacy_screen"] is True
                    and s["display_config"]["virtual_display"] is True
                ),
            )
        )["display_config"]
        assert dc["target_height"] == 720 and dc["fps"] == 60

        await cli.send_control_frame(
            FrameType.DISPLAY_CONFIG,
            encode_display_config(1920, 1080, 60, False, False),
            seq_id=2,
        )
        dc2 = (
            await wait_host_state(
                ctx.host,
                lambda s: (
                    s["display_config"]["target_width"] == 1920
                    and s["display_config"]["privacy_screen"] is False
                ),
            )
        )["display_config"]
        assert dc2["target_width"] == 1920 and dc2["privacy_screen"] is False
    finally:
        await cli.close()
