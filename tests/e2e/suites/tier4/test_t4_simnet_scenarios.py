"""Tier 4 Explicit Sim-Net Real-World Scenarios (`T4-01` .. `T4-05`)."""

from __future__ import annotations

import asyncio
import ssl
import statistics
import subprocess
import time
from typing import Any

import httpx
from websockets.exceptions import ConnectionClosed, WebSocketException

from harness.crypto_proto import (
    FLAG_PING,
    FLAG_PONG,
    FLAG_VIDEO_IDR,
    FlowControllerModel,
    FrameType,
    RelayEndpointConfig,
    RelayStatus,
    VideoCodec,
    decode_cursor_state,
    decode_ping_pong,
    decode_video_config,
    decode_video_frame,
    encode_media_ack,
    encode_mouse_move_rel,
    encode_ping_pong,
    encode_request_idr,
    encode_video_frame,
)
from harness.mock_target import SYNTHETIC_P_NAL
from harness.registry import register_test
from suites.tier4._common import (
    LiveStack,
    LocalCursorCacheModel,
    connect_authenticated_session,
    next_conn_id,
    open_external_bridge,
    pair_device,
    recv_matching_control,
    recv_until_idr,
    reset_sim_net,
    run_async,
    wait_host_state,
    wait_link_cut_clear,
)


@register_test(
    "T4-01",
    4,
    [20, 14, 18, 29],
    "Same-Node JP Hairpin Simulation",
    "Apply jp_hairpin (35ms+-8ms on legs A & B), verify ~70ms RTT, 0% loss, cursor sync, and Green FlowController.",
    tags=["no_android_avd"],
)
def test_t4_01_jp_hairpin_simulation(ctx: Any) -> None:
    if ctx.config.mode == "live":
        with LiveStack(ctx, mock_capture=True) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay, "sim_net": stack.sim_net})()
            _run_t4_01(lctx, is_live=True)
        return

    reset_sim_net(ctx)
    try:
        _run_t4_01(ctx, is_live=False)
    finally:
        reset_sim_net(ctx)


def _run_t4_01(ctx: Any, *, is_live: bool | None = None) -> None:
    live = is_live if is_live is not None else hasattr(ctx.relay, "get_status")
    ctx.sim_net.set_preset("jp_hairpin")
    st = ctx.sim_net.status()
    assert st["legs"]["leg_a"]["rtt_ms"] == 35 and st["legs"]["leg_b"]["rtt_ms"] == 35
    drops_before = st["stats"]["packets_dropped"]

    async def _flow() -> None:
        priv, pub, _, trust = await pair_device(ctx, device_name="T4-01-JP")
        cli, _, frames = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
        try:
            assert frames[0][1].frame_type == FrameType.VIDEO_CONFIG
            vcfg = decode_video_config(frames[0][2])
            assert vcfg["codec_id"] == VideoCodec.H264 and vcfg["width"] > 0 and vcfg["height"] > 0
            assert (frames[1][1].flags & FLAG_VIDEO_IDR) == 1

            latest_seq = frames[-1][1].seq_id
            stop_media = asyncio.Event()

            async def _drain_media() -> None:
                nonlocal latest_seq
                while not stop_media.is_set():
                    try:
                        _, mhdr, _ = await asyncio.wait_for(cli.recv_media_frame(), timeout=0.1)
                        latest_seq = max(latest_seq, mhdr.seq_id)
                    except asyncio.TimeoutError:
                        continue

            drain_task = asyncio.create_task(_drain_media()) if live else None
            rtts: list[float] = []
            prev_xy: tuple[int, int] | None = None
            try:
                for i in range(10):
                    ts = 10_000 + i
                    t0 = time.perf_counter()
                    await cli.send_control_frame(FrameType.PING_PONG, encode_ping_pong(ts), flags=FLAG_PING, seq_id=i + 1)
                    _, phdr, pbody = await recv_matching_control(
                        cli,
                        FrameType.PING_PONG,
                        predicate=lambda h, b, expected_ts=ts: (
                            (h.flags & FLAG_PONG) == FLAG_PONG and decode_ping_pong(b) == expected_ts
                        ),
                    )
                    rtts.append((time.perf_counter() - t0) * 1000.0)
                    assert phdr.frame_type == FrameType.PING_PONG and decode_ping_pong(pbody) == ts

                    await cli.send_control_frame(FrameType.MOUSE_MOVE_REL, encode_mouse_move_rel(5, -3), seq_id=100 + i)
                    exp_x = 32768 + 5 * (i + 1) if live else 32768 + 5
                    exp_y = 32768 - 3 * (i + 1) if live else 32768 - 3
                    _, chdr, cbody = await recv_matching_control(
                        cli,
                        FrameType.CURSOR_STATE,
                        predicate=lambda _h, b, ex=exp_x, ey=exp_y: (
                            decode_cursor_state(b)["visible"] is True
                            and decode_cursor_state(b)["x"] == ex
                            and decode_cursor_state(b)["y"] == ey
                        ),
                    )
                    assert chdr.frame_type == FrameType.CURSOR_STATE
                    cs = decode_cursor_state(cbody)
                    assert cs["visible"] is True and (cs["x"], cs["y"]) == (exp_x, exp_y)
                    if live and prev_xy is not None:
                        assert cs["x"] > prev_xy[0] and cs["y"] < prev_xy[1]
                    prev_xy = (cs["x"], cs["y"])

                    if live and (i % 2 == 1):
                        await cli.send_control_frame(
                            FrameType.MEDIA_ACK, encode_media_ack(latest_seq, 3, 0), seq_id=150 + i
                        )
            finally:
                stop_media.set()
                if drain_task is not None:
                    await drain_task

            ack_seq_id = 200
            green_deadline = asyncio.get_running_loop().time() + 4.0
            host_st: dict[str, Any] = {}
            while asyncio.get_running_loop().time() < green_deadline:
                await cli.send_control_frame(
                    FrameType.MEDIA_ACK, encode_media_ack(latest_seq, 3, 0), seq_id=ack_seq_id
                )
                ack_seq_id += 1
                if live:
                    try:
                        _, mhdr, _ = await asyncio.wait_for(cli.recv_media_frame(), timeout=0.08)
                        latest_seq = max(latest_seq, mhdr.seq_id)
                    except asyncio.TimeoutError:
                        pass
                else:
                    await asyncio.sleep(0.05)
                host_st = await asyncio.to_thread(ctx.host.get_state)
                if (
                    any(x.get("type") == "mouse_move_rel" for x in host_st["received_inputs"])
                    and host_st["flow_state"] == "Green"
                ):
                    break

            max_med_ms = 165.0 if live else 125.0
            med = statistics.median(rtts)
            assert 45.0 <= med <= max_med_ms, (
                f"JP hairpin median RTT out of [45,{max_med_ms:.0f}]ms: {med:.1f}ms"
            )
            assert host_st.get("flow_state") == "Green", f"Expected Green flow_state, got {host_st}"
            assert ctx.sim_net.status()["stats"]["packets_dropped"] == drops_before
        finally:
            await cli.close()

    run_async(_flow(), timeout_s=20.0)


@register_test(
    "T4-02",
    4,
    [20, 14, 18, 29],
    "Cross-Border TW<->JP<->US Simulation",
    "Apply tw_jp_us (~180ms RTT + 0.5%/1% loss), verify Control unblocked during Media flood and 0ms local cursor update.",
    tags=["no_android_avd"],
)
def test_t4_02_cross_border_tw_jp_us(ctx: Any) -> None:
    if ctx.config.mode == "live":
        with LiveStack(ctx, mock_capture=True) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay, "sim_net": stack.sim_net})()
            _run_t4_02_live(lctx)
        return

    reset_sim_net(ctx)
    try:
        _run_t4_02(ctx)
    finally:
        reset_sim_net(ctx)


def _run_t4_02_live(ctx: Any) -> None:
    ctx.sim_net.set_preset("tw_jp_us")
    st = ctx.sim_net.status()
    assert st["legs"]["leg_a"]["rtt_ms"] == 45 and st["legs"]["leg_b"]["rtt_ms"] == 130

    async def _flow() -> None:
        priv, pub, _, trust = await pair_device(ctx, device_name="T4-02-Cross")
        cli, _, _ = await connect_authenticated_session(
            ctx, priv, pub, trust, bind_media=True, consume_initial_media=False
        )
        cursor = LocalCursorCacheModel()
        media_frames: list[int] = []
        latest_media_seq = 0
        seen_vcfg = False
        seen_idr = False
        ctrl_done = asyncio.Event()
        enough_media = asyncio.Event()

        async def _media_drain() -> None:
            nonlocal seen_vcfg, seen_idr, latest_media_seq
            try:
                while not (ctrl_done.is_set() and enough_media.is_set() and seen_vcfg and seen_idr):
                    try:
                        _, mhdr, mbody = await asyncio.wait_for(cli.recv_media_frame(), timeout=0.5)
                    except asyncio.TimeoutError:
                        continue
                    latest_media_seq = max(latest_media_seq, mhdr.seq_id)
                    if mhdr.frame_type == FrameType.VIDEO_CONFIG:
                        vcfg = decode_video_config(mbody)
                        assert vcfg["codec_id"] == VideoCodec.H264 and vcfg["width"] > 0
                        seen_vcfg = True
                    elif mhdr.frame_type == FrameType.VIDEO_FRAME:
                        assert decode_video_frame(mbody).startswith((b"\x00\x00\x00\x01", b"\x00\x00\x01"))
                        if mhdr.flags & FLAG_VIDEO_IDR:
                            seen_idr = True
                        media_frames.append(mhdr.seq_id)
                        if len(media_frames) >= 15 and seen_vcfg and seen_idr:
                            enough_media.set()
            except (asyncio.CancelledError, ConnectionClosed, ConnectionError, EOFError):
                return

        # Request fresh VIDEO_CONFIG + IDR after high-RTT Media bind completes
        await cli.send_control_frame(FrameType.REQUEST_IDR, encode_request_idr(1), seq_id=999)
        drain_task = asyncio.create_task(_media_drain())
        try:
            rtts: list[float] = []
            for i in range(6):
                t_cur = time.perf_counter()
                cursor.apply_local_delta(100, 50)
                assert (time.perf_counter() - t_cur) * 1000.0 < 5.0

                ts = 20_000 + i
                t0 = time.perf_counter()
                await cli.send_control_frame(FrameType.PING_PONG, encode_ping_pong(ts), flags=FLAG_PING, seq_id=i + 1)
                _, phdr, pbody = await recv_matching_control(
                    cli,
                    FrameType.PING_PONG,
                    predicate=lambda h, b, expected_ts=ts: (
                        (h.flags & FLAG_PONG) == FLAG_PONG and decode_ping_pong(b) == expected_ts
                    ),
                )
                rtts.append((time.perf_counter() - t0) * 1000.0)
                assert phdr.frame_type == FrameType.PING_PONG and decode_ping_pong(pbody) == ts

                await cli.send_control_frame(FrameType.MOUSE_MOVE_REL, encode_mouse_move_rel(10, -5), seq_id=100 + i)
                ex = 32768 + 10 * (i + 1)
                ey = 32768 - 5 * (i + 1)
                _, chdr, cbody = await recv_matching_control(
                    cli,
                    FrameType.CURSOR_STATE,
                    predicate=lambda _h, b, ex=ex, ey=ey: (
                        decode_cursor_state(b)["visible"] is True
                        and decode_cursor_state(b)["x"] == ex
                        and decode_cursor_state(b)["y"] == ey
                    ),
                )
                assert chdr.frame_type == FrameType.CURSOR_STATE
                cs = decode_cursor_state(cbody)
                assert (cs["x"], cs["y"]) == (ex, ey)

                if latest_media_seq > 0:
                    await cli.send_control_frame(
                        FrameType.MEDIA_ACK, encode_media_ack(latest_media_seq, 3, 0), seq_id=150 + i
                    )

            ctrl_done.set()
            ack_seq_id = 200
            wait_deadline = asyncio.get_running_loop().time() + 12.0
            while not (enough_media.is_set() and seen_vcfg and seen_idr):
                if asyncio.get_running_loop().time() >= wait_deadline:
                    raise TimeoutError(
                        f"Timed out waiting for >=15 H.264 frames (got={len(media_frames)}, "
                        f"vcfg={seen_vcfg}, idr={seen_idr})"
                    )
                if latest_media_seq > 0:
                    await cli.send_control_frame(
                        FrameType.MEDIA_ACK, encode_media_ack(latest_media_seq, 3, 0), seq_id=ack_seq_id
                    )
                    ack_seq_id += 1
                await asyncio.sleep(0.1)
            await asyncio.wait_for(drain_task, timeout=5.0)

            med = statistics.median(rtts)
            assert 110.0 <= med <= 350.0, f"Control RTT out of expected ~175ms cross-border band: {med:.1f}ms"
            assert len(media_frames) >= 15
            await wait_host_state(
                ctx.host,
                lambda s: sum(1 for x in s["received_inputs"] if x.get("type") == "mouse_move_rel") >= 6,
            )
        finally:
            ctrl_done.set()
            if not drain_task.done():
                drain_task.cancel()
                try:
                    await drain_task
                except (asyncio.CancelledError, ConnectionClosed, ConnectionError, EOFError):
                    pass
            await cli.close()

    run_async(_flow(), timeout_s=25.0)


def _run_t4_02(ctx: Any) -> None:
    ctx.sim_net.set_preset("tw_jp_us")
    st = ctx.sim_net.status()
    assert st["legs"]["leg_a"]["rtt_ms"] == 45 and st["legs"]["leg_b"]["rtt_ms"] == 130

    async def _flow() -> None:
        host_ws, cli_ws, _ = await open_external_bridge(ctx, bind_media=True)
        assert host_ws.send_media is not None
        cursor = LocalCursorCacheModel()

        async def _host_ctrl() -> None:
            for _ in range(6):
                _, hdr, body = await host_ws.recv_control_frame()
                if hdr.frame_type == FrameType.PING_PONG:
                    await host_ws.send_control_frame(FrameType.PING_PONG, body, flags=FLAG_PONG, seq_id=hdr.seq_id)

        async def _media_stream() -> None:
            payload = b"\x00\x00\x00\x01\x41" + (b"\x77" * 8187)  # 8KB frames
            for seq in range(1, 21):
                wire = host_ws.send_media.seal(FrameType.VIDEO_FRAME, encode_video_frame(payload), seq_id=seq)
                await host_ws.ws_media.send(wire)
            # Trailing sentinels to finish clean drain even under 1.5% loss
            for s_seq in range(995, 1000):
                await host_ws.ws_media.send(
                    host_ws.send_media.seal(
                        FrameType.VIDEO_FRAME, encode_video_frame(SYNTHETIC_P_NAL), flags=FLAG_VIDEO_IDR, seq_id=s_seq
                    )
                )

        async def _media_recv(received: list[int]) -> None:
            while True:
                _, hdr, _ = await cli_ws.recv_media_frame()
                if hdr.seq_id >= 995:
                    return
                received.append(hdr.seq_id)

        received: list[int] = []
        ctrl_task = asyncio.create_task(_host_ctrl())
        media_tx = asyncio.create_task(_media_stream())
        media_rx = asyncio.create_task(_media_recv(received))
        try:
            rtts: list[float] = []
            for i in range(6):
                # 0ms immediate local cursor overlay update while network RTT is ~175ms
                t_cur = time.perf_counter()
                cursor.apply_local_delta(100, 50)
                assert (time.perf_counter() - t_cur) * 1000.0 < 5.0

                ts = 20_000 + i
                t0 = time.perf_counter()
                await cli_ws.send_control_frame(FrameType.PING_PONG, encode_ping_pong(ts), flags=FLAG_PING, seq_id=i + 1)
                _, phdr, pbody = await cli_ws.recv_control_frame()
                rtt_ms = (time.perf_counter() - t0) * 1000.0
                assert phdr.frame_type == FrameType.PING_PONG and decode_ping_pong(pbody) == ts
                rtts.append(rtt_ms)

            med = statistics.median(rtts)
            assert 110.0 <= med <= 320.0, f"Control RTT out of expected ~175ms cross-border band: {med:.1f}ms"
            await asyncio.wait_for(asyncio.gather(ctrl_task, media_tx, media_rx), timeout=12.0)
            assert len(received) >= 15
        finally:
            for t in (ctrl_task, media_tx, media_rx):
                if not t.done():
                    t.cancel()
                    try:
                        await t
                    except (asyncio.CancelledError, ConnectionClosed, ConnectionError, EOFError):
                        pass
            await host_ws.close()
            await cli_ws.close()

    run_async(_flow(), timeout_s=20.0)


@register_test(
    "T4-03",
    4,
    [20, 25, 24, 3],
    "Cellular Weak-Net Degradation",
    "Dynamically inject cellular_weak (2Mbps + 3% loss), verify bitrate drop, P-frame skip, IDR drain/recovery, and loss.",
)
def test_t4_03_cellular_weak_net_degradation(ctx: Any) -> None:
    if ctx.config.mode == "live":
        with LiveStack(ctx, mock_capture=True) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay, "sim_net": stack.sim_net})()
            _run_t4_03_live(lctx)
        return

    reset_sim_net(ctx)
    try:
        _run_t4_03(ctx)
    finally:
        reset_sim_net(ctx)


def _run_t4_03_live(ctx: Any) -> None:
    async def _wire() -> None:
        # 1. Start in Green steady state on clean link
        priv, pub, _, trust = await pair_device(ctx, device_name="T4-03-Cell")
        cli, _, frames = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
        try:
            latest_seq = frames[-1][1].seq_id
            await cli.send_control_frame(FrameType.MEDIA_ACK, encode_media_ack(latest_seq, 5, 0), seq_id=1)
            st_green = await wait_host_state(ctx.host, lambda s: s["flow_state"] == "Green")
            init_bitrate = st_green["bitrate_kbps"]
            before_idr = st_green["forced_idr_count"]

            # 2. Dynamically apply cellular_weak (2Mbps, 3% loss) and withhold MEDIA_ACK -> HostFlowBridge degrades
            ctx.sim_net.set_preset("cellular_weak")
            st = ctx.sim_net.status()
            assert st["legs"]["leg_b"]["bandwidth_kbps"] == 2000 and abs(st["legs"]["leg_b"]["loss_pct"] - 3.0) < 1e-6

            degraded_state = None
            last_seq = latest_seq
            deadline = asyncio.get_running_loop().time() + 6.0
            while asyncio.get_running_loop().time() < deadline:
                try:
                    _, hdr, _ = await asyncio.wait_for(cli.recv_media_frame(), timeout=0.25)
                    last_seq = max(last_seq, hdr.seq_id)
                except asyncio.TimeoutError:
                    pass
                hst = await asyncio.to_thread(ctx.host.get_state)
                if hst["flow_state"] in ("Yellow", "Red", "Draining") and hst["bitrate_kbps"] < init_bitrate:
                    degraded_state = hst
                    break
            assert degraded_state is not None, (
                f"Expected live HostFlowBridge to degrade under cellular_weak without MEDIA_ACK "
                f"(last={ctx.host.get_state()})"
            )

            weak_rtts: list[float] = []
            for i in range(3):
                ts = 100 + i
                t0 = time.perf_counter()
                await cli.send_control_frame(FrameType.PING_PONG, encode_ping_pong(ts), flags=FLAG_PING, seq_id=10 + i)
                _, phdr, pbody = await recv_matching_control(
                    cli,
                    FrameType.PING_PONG,
                    predicate=lambda h, b, expected_ts=ts: (
                        (h.flags & FLAG_PONG) == FLAG_PONG and decode_ping_pong(b) == expected_ts
                    ),
                )
                weak_rtts.append((time.perf_counter() - t0) * 1000.0)
                assert phdr.frame_type == FrameType.PING_PONG and decode_ping_pong(pbody) == ts
            weak_med = statistics.median(weak_rtts)

            # 3. Drain via catch-up MEDIA_ACK + REQUEST_IDR -> forced_idr_count increments and fresh IDR arrives
            await cli.send_control_frame(FrameType.MEDIA_ACK, encode_media_ack(last_seq, 5, 0), seq_id=20)
            await wait_host_state(
                ctx.host, lambda s: s["forced_idr_count"] >= before_idr + 1, timeout_s=4.0
            )
            await cli.send_control_frame(FrameType.REQUEST_IDR, encode_request_idr(1), seq_id=21)
            _, idr_hdr, idr_body = await recv_until_idr(cli)
            assert idr_hdr.frame_type == FrameType.VIDEO_FRAME and (idr_hdr.flags & FLAG_VIDEO_IDR) == 1
            assert decode_video_frame(idr_body).startswith(b"\x00\x00\x00\x01\x65")
        finally:
            await cli.close()

        # 4. Verify 3% packet loss genuinely drops/stalls media frames via sim-net
        ctx.sim_net.set_impairment("leg_b", rtt_ms=0, jitter_ms=0, bandwidth_kbps=0, loss_pct=3.0)
        host_ws, cli_ws, _ = await open_external_bridge(ctx, bind_media=True)
        assert host_ws.send_media is not None
        burst_payload = b"\x00\x00\x00\x01\x41" + (b"\xAB" * 4091)
        try:
            before_stats = ctx.sim_net.status()["stats"]
            drops_before = before_stats["packets_dropped"]
            stalls_before = before_stats.get("tcp_loss_stalls", 0)
            received: list[int] = []

            async def _drain() -> None:
                while True:
                    _, mhdr, _ = await cli_ws.recv_media_frame()
                    if mhdr.seq_id >= 995:
                        return
                    received.append(mhdr.seq_id)

            drain_task = asyncio.create_task(_drain())
            for seq in range(1, 301):
                await host_ws.ws_media.send(
                    host_ws.send_media.seal(FrameType.VIDEO_FRAME, encode_video_frame(burst_payload), seq_id=seq)
                )
                await asyncio.sleep(0.001)
            for s_seq in range(995, 1000):
                await host_ws.ws_media.send(
                    host_ws.send_media.seal(
                        FrameType.VIDEO_FRAME, encode_video_frame(SYNTHETIC_P_NAL), flags=FLAG_VIDEO_IDR, seq_id=s_seq
                    )
                )
            await asyncio.wait_for(drain_task, timeout=12.0)
            after_stats = ctx.sim_net.status()["stats"]
            drops_after = after_stats["packets_dropped"]
            stalls_after = after_stats.get("tcp_loss_stalls", 0)
            assert (
                drops_after > drops_before
                or stalls_after > stalls_before
                or len(received) < 300
            )
        finally:
            await host_ws.close()
            await cli_ws.close()

        # 5. Reset sim-net -> Green recovery & low RTT
        reset_sim_net(ctx)
        cli2, _, f2 = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
        try:
            last_rec_seq = f2[-1][1].seq_id
            ack_idx = 100
            rec_deadline = asyncio.get_running_loop().time() + 4.0
            recovered = False
            while asyncio.get_running_loop().time() < rec_deadline:
                await cli2.send_control_frame(
                    FrameType.MEDIA_ACK, encode_media_ack(last_rec_seq, 2, 0), seq_id=ack_idx
                )
                ack_idx += 1
                try:
                    _, mhdr, _ = await asyncio.wait_for(cli2.recv_media_frame(), timeout=0.1)
                    last_rec_seq = max(last_rec_seq, mhdr.seq_id)
                except asyncio.TimeoutError:
                    pass
                hst = await asyncio.to_thread(ctx.host.get_state)
                if hst["flow_state"] == "Green":
                    recovered = True
                    break
            assert recovered, f"Expected HostFlowBridge recovery to Green, got {ctx.host.get_state()}"

            rec_rtts: list[float] = []
            for i in range(3):
                ts = 42 + i
                t0 = time.perf_counter()
                await cli2.send_control_frame(FrameType.PING_PONG, encode_ping_pong(ts), flags=FLAG_PING, seq_id=1 + i)
                _, phdr, pbody = await recv_matching_control(
                    cli2,
                    FrameType.PING_PONG,
                    predicate=lambda h, b, expected_ts=ts: (
                        (h.flags & FLAG_PONG) == FLAG_PONG and decode_ping_pong(b) == expected_ts
                    ),
                )
                rec_rtts.append((time.perf_counter() - t0) * 1000.0)
                assert phdr.frame_type == FrameType.PING_PONG and decode_ping_pong(pbody) == ts
            rec_ms = statistics.median(rec_rtts)
            assert rec_ms < 100.0, f"Expected post-reset recovery RTT < 100ms, got {rec_ms:.1f}ms"
            assert rec_ms < weak_med, (
                f"Expected recovery RTT ({rec_ms:.1f}ms) < cellular_weak RTT ({weak_med:.1f}ms)"
            )
        finally:
            await cli2.close()

    run_async(_wire(), timeout_s=30.0)


def _run_t4_03(ctx: Any) -> None:
    # 1. Start in Green steady state, then dynamically transition to cellular_weak
    fc = FlowControllerModel(min_bitrate_kbps=1500, max_bitrate_kbps=15000, initial_bitrate_kbps=8000)
    assert fc.step(last_sent_video_seq=2, last_decoded_video_seq=2, send_stall_ms=2, now_ms=100).state == "Green"

    ctx.sim_net.set_preset("cellular_weak")
    st = ctx.sim_net.status()
    assert st["legs"]["leg_b"]["bandwidth_kbps"] == 2000 and abs(st["legs"]["leg_b"]["loss_pct"] - 3.0) < 1e-6

    # Congestion escalation: Yellow (-25%) -> Red (1500kbps, drop P-frame) -> Draining -> force_idr -> Yellow
    y1 = fc.step(last_sent_video_seq=10, last_decoded_video_seq=5, send_stall_ms=25, now_ms=1000)
    assert y1.state == "Yellow" and y1.target_bitrate_kbps < 8000
    r1 = fc.step(last_sent_video_seq=20, last_decoded_video_seq=10, send_stall_ms=90, now_ms=1200)
    assert r1.state == "Red" and r1.target_bitrate_kbps == 1500 and r1.drop_p_frame is True
    d1 = fc.step(last_sent_video_seq=20, last_decoded_video_seq=16, send_stall_ms=10, now_ms=1500)
    assert d1.state == "Draining" and d1.drop_p_frame is True
    rec = fc.step(last_sent_video_seq=20, last_decoded_video_seq=19, send_stall_ms=5, now_ms=1800)
    assert rec.state == "Yellow" and rec.force_idr is True and rec.drop_p_frame is False

    async def _wire() -> None:
        # 2. Wire IDR recovery + MEDIA_ACK under cellular_weak
        priv, pub, _, trust = await pair_device(ctx, device_name="T4-03-Cell")
        cli, _, _ = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
        try:
            await cli.send_control_frame(FrameType.REQUEST_IDR, encode_request_idr(1), seq_id=1)
            _, hdr, body = await recv_until_idr(cli)
            assert hdr.frame_type == FrameType.VIDEO_FRAME and (hdr.flags & FLAG_VIDEO_IDR) == 1
            assert decode_video_frame(body).startswith(b"\x00\x00\x00\x01\x65")
            await cli.send_control_frame(FrameType.MEDIA_ACK, encode_media_ack(hdr.seq_id, 6, 0), seq_id=2)
            weak_rtts: list[float] = []
            for i in range(3):
                ts = 100 + i
                t0 = time.perf_counter()
                await cli.send_control_frame(
                    FrameType.PING_PONG, encode_ping_pong(ts), flags=FLAG_PING, seq_id=3 + i
                )
                _, phdr, pbody = await recv_matching_control(
                    cli,
                    FrameType.PING_PONG,
                    predicate=lambda h, b, expected_ts=ts: (
                        (h.flags & FLAG_PONG) == FLAG_PONG and decode_ping_pong(b) == expected_ts
                    ),
                )
                weak_rtts.append((time.perf_counter() - t0) * 1000.0)
                assert phdr.frame_type == FrameType.PING_PONG and decode_ping_pong(pbody) == ts
            weak_med = statistics.median(weak_rtts)
        finally:
            await cli.close()

        # 3. Verify 3% packet loss genuinely drops/stalls media frames via external bridge
        ctx.sim_net.set_impairment("leg_b", rtt_ms=0, jitter_ms=0, bandwidth_kbps=0, loss_pct=3.0)
        host_ws, cli_ws, _ = await open_external_bridge(ctx, bind_media=True)
        assert host_ws.send_media is not None
        try:
            before_stats = ctx.sim_net.status()["stats"]
            drops_before = before_stats["packets_dropped"]
            stalls_before = before_stats.get("tcp_loss_stalls", 0)
            received: list[int] = []

            async def _drain() -> None:
                while True:
                    _, mhdr, _ = await cli_ws.recv_media_frame()
                    if mhdr.seq_id >= 995:
                        return
                    received.append(mhdr.seq_id)

            drain_task = asyncio.create_task(_drain())
            for seq in range(1, 301):
                await host_ws.ws_media.send(
                    host_ws.send_media.seal(FrameType.VIDEO_FRAME, encode_video_frame(SYNTHETIC_P_NAL), seq_id=seq)
                )
            for s_seq in range(995, 1000):
                await host_ws.ws_media.send(
                    host_ws.send_media.seal(
                        FrameType.VIDEO_FRAME, encode_video_frame(SYNTHETIC_P_NAL), flags=FLAG_VIDEO_IDR, seq_id=s_seq
                    )
                )
            await asyncio.wait_for(drain_task, timeout=12.0)
            after_stats = ctx.sim_net.status()["stats"]
            drops_after = after_stats["packets_dropped"]
            stalls_after = after_stats.get("tcp_loss_stalls", 0)
            assert (
                drops_after > drops_before
                or stalls_after > stalls_before
                or len(received) < 300
            )
        finally:
            await host_ws.close()
            await cli_ws.close()

        # 4. Recover to steady state -> latency stabilizes low
        reset_sim_net(ctx)
        cli2, _, _ = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
        try:
            rec_rtts: list[float] = []
            for i in range(3):
                ts = 42 + i
                t0 = time.perf_counter()
                await cli2.send_control_frame(
                    FrameType.PING_PONG, encode_ping_pong(ts), flags=FLAG_PING, seq_id=1 + i
                )
                _, phdr, pbody = await recv_matching_control(
                    cli2,
                    FrameType.PING_PONG,
                    predicate=lambda h, b, expected_ts=ts: (
                        (h.flags & FLAG_PONG) == FLAG_PONG and decode_ping_pong(b) == expected_ts
                    ),
                )
                rec_rtts.append((time.perf_counter() - t0) * 1000.0)
                assert phdr.frame_type == FrameType.PING_PONG and decode_ping_pong(pbody) == ts
            rec_ms = statistics.median(rec_rtts)
            assert rec_ms < 50.0, f"Expected post-reset recovery RTT < 50ms, got {rec_ms:.1f}ms"
            assert rec_ms < weak_med, (
                f"Expected recovery RTT ({rec_ms:.1f}ms) < cellular_weak RTT ({weak_med:.1f}ms)"
            )
        finally:
            await cli2.close()

    run_async(_wire(), timeout_s=28.0)


@register_test(
    "T4-04",
    4,
    [20, 15, 17, 14],
    "QUIC UDP-Block Downgrade",
    "Block 100% UDP in sim-net, verify Auto mode falls back to dual-WSS within <=500ms + 10-min cache skip.",
)
def test_t4_04_quic_udp_block_downgrade(ctx: Any) -> None:
    if ctx.config.mode == "live":
        assert ctx.config.binaries.probe_rs is not None, "probe-rs binary required in live mode"
        with LiveStack(ctx, mock_capture=True) as stack:
            _run_t4_04_live(ctx, stack)
        return

    reset_sim_net(ctx)
    try:
        _run_t4_04(ctx)
    finally:
        reset_sim_net(ctx)


def _run_t4_04_live(base_ctx: Any, stack: LiveStack) -> None:
    lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay, "sim_net": stack.sim_net})()
    info = stack.relay.get_config()
    ep = RelayEndpointConfig.from_uri(info["cfg_uri"])
    assert ep.tls_sha256 is not None
    leg_b_udp = stack.sim_net.status()["legs"]["leg_b"]["udp_listen"]
    # Warm probe-rs binary page cache before <=500ms fallback timing
    subprocess.run(
        [str(base_ctx.config.binaries.probe_rs), "--help"],
        capture_output=True,
        timeout=5.0,
        check=False,
    )

    def _quic_probe_args(timeout_ms: int = 200) -> list[str]:
        return [
            "quic-probe",
            "--addr",
            leg_b_udp,
            "--server-name",
            "localhost",
            "--room-id",
            info["room_id"],
            "--relay-token",
            ep.relay_token,
            "--conn-id",
            str(next_conn_id()),
            "--role",
            "1",
            "--tls-sha256-hex",
            ep.tls_sha256.hex(),
            "--timeout-ms",
            str(timeout_ms),
        ]

    async def _flow() -> None:
        # Pair BEFORE blocking UDP so host-daemon's leg_a standby stays healthy
        priv, pub, _, trust = await pair_device(lctx, device_name="T4-04-QUIC")
        await asyncio.sleep(0.25)

        before_drops = stack.sim_net.status()["stats"].get("udp_blocked_drops", 0)
        stack.sim_net.set_impairment("leg_b", udp_block=True)
        cli = stack.relay.make_wss_client(conn_id=next_conn_id())
        t0 = time.perf_counter()
        try:
            try:
                await asyncio.to_thread(stack.relay.run_probe_rs, _quic_probe_args(200), 2.0)
                raise AssertionError("Expected real QUIC probe to fail under leg_b udp_block=True")
            except RuntimeError:
                pass
            st, _ = await asyncio.wait_for(cli.connect_control_paired(timeout_s=0.45), timeout=0.48)
            assert st == RelayStatus.PEER_PAIRED
            await asyncio.wait_for(cli.perform_e2ee_auth(priv, pub, trust), timeout=0.48)
            elapsed_ms = (time.perf_counter() - t0) * 1000.0
            assert elapsed_ms <= 500.0, f"WSS fallback + E2EE auth took {elapsed_ms:.1f}ms (>500ms)"

            after_drops = stack.sim_net.status()["stats"].get("udp_blocked_drops", 0)
            assert after_drops > before_drops, "Expected udp_blocked_drops telemetry to increment"

            m_st, _ = await asyncio.wait_for(cli.connect_media(timeout_s=3.0), timeout=3.0)
            assert m_st == RelayStatus.MEDIA_BOUND
            await cli.send_control_frame(FrameType.PING_PONG, encode_ping_pong(777), flags=FLAG_PING, seq_id=1)
            _, phdr, pbody = await recv_matching_control(
                cli,
                FrameType.PING_PONG,
                predicate=lambda h, b: (h.flags & FLAG_PONG) == FLAG_PONG and decode_ping_pong(b) == 777,
            )
            assert phdr.frame_type == FrameType.PING_PONG and decode_ping_pong(pbody) == 777
        finally:
            await cli.close()

        # ForceQuic probe fails while leg_b UDP is blocked
        try:
            await asyncio.to_thread(stack.relay.run_probe_rs, _quic_probe_args(250), 2.0)
            raise AssertionError("ForceQuic probe must fail while leg_b udp_block=True")
        except RuntimeError:
            pass

        # Unblock leg_b -> quic-probe succeeds
        stack.sim_net.set_impairment("leg_b", udp_block=False)
        res_ok = await asyncio.to_thread(stack.relay.run_probe_rs, _quic_probe_args(1500), 3.0)
        assert res_ok["ok"] is True

    run_async(_flow(), timeout_s=15.0)

    # Verify core-transport AutoTransport + 10-minute NetworkRouteCache
    proc = subprocess.run(
        [
            "cargo",
            "test",
            "--manifest-path",
            str(base_ctx.config.workspace_root / "Cargo.toml"),
            "-p",
            "core-transport",
            "--test",
            "transport_suite",
            "auto_transport_udp_blackhole_500ms_fallback_and_cache",
        ],
        capture_output=True,
        text=True,
        timeout=30.0,
        check=False,
    )
    assert proc.returncode == 0, f"core-transport NetworkRouteCache test failed:\n{proc.stdout}\n{proc.stderr}"


def _run_t4_04(ctx: Any) -> None:
    ctx.sim_net.set_impairment("leg_a", udp_block=True)
    cache_until: float | None = None
    probe_count = 0

    def _auto_select(now_s: float) -> str:
        nonlocal cache_until, probe_count
        if cache_until is not None and now_s < cache_until:
            return "WSS"
        probe_count += 1
        try:
            ctx.sim_net.probe_udp()
            return "QUIC"
        except httpx.HTTPStatusError:
            cache_until = now_s + 600.0
            return "WSS"

    async def _flow() -> None:
        priv, pub, _, trust = await pair_device(ctx, device_name="T4-04-QUIC")

        t0 = time.perf_counter()
        transport = _auto_select(1000.0)
        assert transport == "WSS" and probe_count == 1

        cli, _, frames = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
        try:
            assert frames[0][1].frame_type == FrameType.VIDEO_CONFIG
            await cli.send_control_frame(FrameType.PING_PONG, encode_ping_pong(777), flags=FLAG_PING, seq_id=1)
            _, phdr, pbody = await recv_matching_control(
                cli,
                FrameType.PING_PONG,
                predicate=lambda h, b: (h.flags & FLAG_PONG) == FLAG_PONG and decode_ping_pong(b) == 777,
            )
            assert phdr.frame_type == FrameType.PING_PONG and decode_ping_pong(pbody) == 777
        finally:
            await cli.close()

        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        assert elapsed_ms <= 500.0, f"WSS fallback + auth + PING took {elapsed_ms:.1f}ms (>500ms)"

        # 2nd connect within 600s cache skips UDP probe
        before_probes = probe_count
        assert _auto_select(1200.0) == "WSS"
        assert probe_count == before_probes

    run_async(_flow(), timeout_s=15.0)


@register_test(
    "T4-05",
    4,
    [20, 18, 6, 3],
    "3-Second Link Cut & Auto-Reconnect",
    "Inject 3s link cut, verify immediate disconnect + failure during outage + auto-reconnect with fresh E2EE keys & IDR.",
)
def test_t4_05_3s_link_cut_and_auto_reconnect(ctx: Any) -> None:
    if ctx.config.mode == "live":
        with LiveStack(
            ctx, mock_capture=True, extra_host_args=["--width", "1920", "--height", "1080"]
        ) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay, "sim_net": stack.sim_net})()
            _run_t4_05(lctx)
        return

    reset_sim_net(ctx)
    try:
        _run_t4_05(ctx)
    finally:
        reset_sim_net(ctx)


def _run_t4_05(ctx: Any) -> None:
    async def _flow() -> None:
        priv, pub, _, trust = await pair_device(ctx, device_name="T4-05-Cut")
        c1, keys1, f1 = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
        try:
            assert (f1[1][1].flags & FLAG_VIDEO_IDR) == 1

            # Inject 3.0s link cut
            ctx.sim_net.inject_link_cut(duration_s=3.0)
            cut_deadline = asyncio.get_running_loop().time() + 2.0
            dropped = False
            while asyncio.get_running_loop().time() < cut_deadline:
                rem = max(0.05, cut_deadline - asyncio.get_running_loop().time())
                try:
                    await asyncio.wait_for(c1.ws_ctrl.recv(), timeout=rem)
                except (ConnectionClosed, ConnectionError, EOFError):
                    dropped = True
                    break
            assert dropped, "Expected Session #1 to drop on 3s link cut"
        finally:
            await c1.close()

        # Reconnect attempt during outage must fail cleanly
        await asyncio.sleep(0.3)
        c_mid = ctx.relay.make_wss_client(conn_id=next_conn_id())
        try:
            try:
                await asyncio.wait_for(c_mid.connect_control(timeout_s=1.5), timeout=2.0)
            except (ConnectionClosed, WebSocketException, ConnectionError, EOFError, ssl.SSLError, TimeoutError):
                pass
            else:
                raise AssertionError("Expected connection attempt during 3s outage to fail")
        finally:
            await c_mid.close()

        # Wait for 3s link cut to clear, then auto-reconnect
        await asyncio.to_thread(wait_link_cut_clear, ctx, 6.0)
        c2, keys2, f2 = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
        try:
            assert keys2.master != keys1.master
            assert keys2.k_h2c_ctrl != keys1.k_h2c_ctrl
            assert keys2.k_c2h_ctrl != keys1.k_c2h_ctrl
            assert keys2.k_h2c_media != keys1.k_h2c_media
            assert keys2.k_c2h_media != keys1.k_c2h_media

            assert f2[0][1].frame_type == FrameType.VIDEO_CONFIG
            assert decode_video_config(f2[0][2])["width"] == 1920
            assert (f2[1][1].flags & FLAG_VIDEO_IDR) == 1

            await c2.send_control_frame(FrameType.PING_PONG, encode_ping_pong(999_001), flags=FLAG_PING, seq_id=1)
            _, phdr, pbody = await recv_matching_control(
                c2,
                FrameType.PING_PONG,
                predicate=lambda h, b: (h.flags & FLAG_PONG) == FLAG_PONG and decode_ping_pong(b) == 999_001,
            )
            assert phdr.frame_type == FrameType.PING_PONG and decode_ping_pong(pbody) == 999_001
        finally:
            await c2.close()

    run_async(_flow(), timeout_s=20.0)
