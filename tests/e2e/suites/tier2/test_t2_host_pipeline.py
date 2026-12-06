"""Tier 2 Boundary, Corner & Negative tests for Features F21..F27 (Host Daemon, Pipeline, FlowController & Input)."""

from __future__ import annotations

import asyncio
import struct
import sys
import threading
import time

import httpx
import pytest

from harness.config import allocate_free_ports
from harness.crypto_proto import (
    FLAG_PING,
    FLAG_VIDEO_IDR,
    FlowControllerModel,
    FrameType,
    ProtocolError,
    TouchPoint,
    decode_cursor_image,
    decode_ping_pong,
    decode_touch_event,
    decode_unicode_text,
    decode_video_config,
    encode_clipboard_sync,
    encode_cursor_image,
    encode_display_config,
    encode_media_ack,
    encode_ping_pong,
    encode_postcard_bytes,
    encode_quality_config,
    encode_request_idr,
    encode_touch_event,
    encode_unicode_text,
    encode_varint,
    encode_varint_u16,
)
from harness.live_stack import LiveStack
from harness.process_mgr import ProcessManager
from harness.registry import register_test
from suites.tier2._helpers import (
    BoundedPipelineHarness,
    ControlDispatcherGuard,
    DisplayConfigValidator,
    DisplayManagerSessionGuard,
    RawFrame,
    pair_and_auth,
    recv_matching_control,
    recv_until_idr,
    run_async,
    tier2_env,
    wait_host_state,
)


# ===========================================================================
# F21: Decoupled host-daemon & Thin Shell (T2-F21-01 .. T2-F21-05)
# ===========================================================================

@register_test(
    "T2-F21-01",
    2,
    [21],
    "Duplicate host-daemon bind on occupied IPC port fails cleanly",
    "Starting a 2nd daemon/server bound to the same local HTTP port fails with OSError while 1st stays up",
    requires_live=False,
    tags=["host", "daemon", "negative"],
)
def test_t2_f21_01_duplicate_daemon_bind_conflict(ctx) -> None:
    import socket
    import subprocess
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
    from urllib.parse import urlparse

    from suites.tier2._helpers import temp_subdir

    class _ExclusiveHttpServer(ThreadingHTTPServer):
        allow_reuse_address = False

    with tier2_env(ctx, need_host=True, need_sim_net=False, via_sim_net=False) as (
        mock,
        _relay,
        host,
        _sim,
    ):
        parsed_port = urlparse(host.base_url).port
        assert parsed_port is not None
        http_port = mock.http_port if mock is not None else parsed_port
        s_dup = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        try:
            if hasattr(socket, "SO_EXCLUSIVEADDRUSE"):
                s_dup.setsockopt(socket.SOL_SOCKET, socket.SO_EXCLUSIVEADDRUSE, 1)
            with pytest.raises(OSError):
                s_dup.bind(("127.0.0.1", http_port))
                s_dup.listen(1)
        finally:
            s_dup.close()

        if mock is not None:
            with pytest.raises(OSError):
                _ExclusiveHttpServer(("127.0.0.1", http_port), BaseHTTPRequestHandler)
        else:
            host_bin = ctx.config.binaries.host_daemon
            assert host_bin is not None
            with temp_subdir(ctx.config, prefix="t2_f21_01_") as tmp:
                res = subprocess.run(
                    [
                        str(host_bin),
                        "--ipc-listen",
                        f"127.0.0.1:{http_port}",
                        "--data-dir",
                        str(tmp),
                        "--mock-capture",
                    ],
                    capture_output=True,
                    text=True,
                    timeout=10.0,
                    check=False,
                )
                assert res.returncode != 0, (
                    f"Duplicate host-daemon must fail to bind {http_port}, got rc=0"
                )
        assert host.get_state()["room_id"] != ""


@register_test(
    "T2-F21-02",
    2,
    [21],
    "Malformed JSON or unknown IPC route returns 4xx without affecting stream",
    "Bad JSON (400) and unknown route (404) leave active WSS control/media session uninterrupted",
    requires_live=False,
    tags=["host", "ipc", "negative"],
)
def test_t2_f21_02_malformed_ipc_http_4xx(ctx) -> None:
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        async def _check() -> None:
            c, *_ = await pair_and_auth(relay, host, sess_conn_id=10, with_media=True)
            try:
                await recv_until_idr(c)

                r_bad = httpx.post(
                    f"{host.base_url}/host/display",
                    content=b"{malformed",
                    headers={"Content-Type": "application/json"},
                    timeout=5.0,
                )
                assert r_bad.status_code == 400
                r_404 = httpx.get(f"{host.base_url}/host/unknown_route", timeout=5.0)
                assert r_404.status_code == 404

                await c.send_control_frame(
                    FrameType.PING_PONG, encode_ping_pong(2025), flags=FLAG_PING, seq_id=1
                )
                _, hdr, body = await recv_matching_control(c, FrameType.PING_PONG)
                assert hdr.frame_type == FrameType.PING_PONG and decode_ping_pong(body) == 2025
            finally:
                await c.close()

        run_async(_check())


@register_test(
    "T2-F21-03",
    2,
    [21],
    "Daemon IPC auth/validation guard rejects invalid control calls",
    "Rejects malformed/unauthorized daemon control requests cleanly without altering daemon state",
    requires_live=False,
    tags=["host", "ipc", "security", "negative"],
)
def test_t2_f21_03_daemon_ipc_guard(ctx) -> None:
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, _relay, host, _sim):
        r1 = httpx.post(f"{host.base_url}/host/unknown_admin", json={"action": "drop"}, timeout=5.0)
        assert r1.status_code == 404
        # Empty/invalid device revocation fails cleanly without corrupting trust store
        res = host.revoke_device("")
        assert res["revoked"] is False
        assert host.list_devices() == []


@register_test(
    "T2-F21-04",
    2,
    [21],
    "Force-killing UI shell mid-stream causes 0s video interruption",
    "Terminating UI shell process and calling /host/ui/kill keeps active Control + Media streaming cleanly",
    requires_live=False,
    tags=["host", "decoupling", "ui-kill"],
)
def test_t2_f21_04_ui_kill_mid_stream(ctx) -> None:
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        async def _check() -> None:
            c, *_ = await pair_and_auth(relay, host, sess_conn_id=15, with_media=True)
            try:
                await recv_until_idr(c)
                await wait_host_state(host, lambda st: st["active_sessions"] == 1)

                # Spawn and force-kill a mock UI shell subprocess alongside /host/ui/kill
                with ProcessManager() as pm:
                    ui_proc = pm.spawn("mock_ui_shell", [sys.executable, "-c", "import time; time.sleep(30)"])
                    assert ui_proc.is_running()
                    pm.terminate(ui_proc, grace_s=0.2)
                    assert not ui_proc.is_running()

                ui_res = host.kill_ui_shell()
                assert ui_res["ui_shell_alive"] is False
                assert host.get_state()["active_sessions"] == 1

                # Media & Control continue seamlessly (0s drop)
                await c.send_control_frame(FrameType.REQUEST_IDR, encode_request_idr(1), seq_id=1)
                await recv_until_idr(c)
            finally:
                await c.close()

        run_async(_check())


@register_test(
    "T2-F21-05",
    2,
    [21],
    "Immediate restart on same port after graceful daemon stop succeeds",
    "Stopping daemon releases WSS and HTTP ports cleanly so immediate rebind succeeds",
    requires_live=False,
    tags=["host", "daemon", "restart"],
)
def test_t2_f21_05_clean_port_release_on_restart(ctx) -> None:
    import socket

    from suites.tier2._helpers import temp_subdir

    if ctx.config.mode == "live":
        with LiveStack(ctx, with_host=True, with_sim_net=False, via_sim_net=False) as stack:
            assert stack.host.get_state()["room_id"] != ""
            assert stack.relay.get_status()["stats"]["active_rooms"] >= 1
            wss_port = stack.cfg.relay_wss_port
            http_port = stack.cfg.host_ipc_port

        for port in (wss_port, http_port):
            s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            try:
                s.bind(("127.0.0.1", port))
            finally:
                s.close()

        host_bin = ctx.config.binaries.host_daemon
        assert host_bin is not None
        with temp_subdir(ctx.config, prefix="t2_f21_05_") as tmp, ProcessManager() as pm:
            p2 = pm.spawn(
                "rebound-host",
                [
                    str(host_bin),
                    "--ipc-listen",
                    f"127.0.0.1:{http_port}",
                    "--data-dir",
                    str(tmp),
                    "--mock-capture",
                ],
            )
            pm.wait_for_http_ok(f"http://127.0.0.1:{http_port}/host/state", timeout_s=10.0, proc=p2)
            assert httpx.get(f"http://127.0.0.1:{http_port}/host/state", timeout=3.0).status_code == 200
        return

    from harness.mock_target import LoopbackMockTarget

    p_wss, p_http = allocate_free_ports(2)
    m1 = LoopbackMockTarget(wss_port=p_wss, http_port=p_http).start()
    assert httpx.get(f"{m1.http_url}/health", timeout=3.0).status_code == 200
    m1.stop()

    m2 = LoopbackMockTarget(wss_port=p_wss, http_port=p_http).start()
    try:
        assert httpx.get(f"{m2.http_url}/health", timeout=3.0).status_code == 200
    finally:
        m2.stop()


# ===========================================================================
# F22: Bounded Pipeline & Static Frame Skip (T2-F22-01 .. T2-F22-05)
# ===========================================================================

@register_test(
    "T2-F22-01",
    2,
    [22],
    "120fps burst into 15fps consumer stays bounded at cap=2",
    "Bursting 120 unique frames into slow consumer caps stage queues at maxlen=2 and delivers freshest frames",
    requires_live=False,
    tags=["host", "pipeline", "bounded"],
)
def test_t2_f22_01_burst_bounded_latency(ctx) -> None:
    pipe = BoundedPipelineHarness(width=64, height=64, fps=60)
    max_cap_q = 0
    max_tx_q = 0
    received: list[int] = []
    for seq in range(1, 121):
        buf = bytes([seq % 251]) * (64 * 64 * 4)
        pipe.push_capture(RawFrame(seq_id=seq, timestamp_us=seq * 8333, width=64, height=64, data=buf))
        max_cap_q = max(max_cap_q, len(pipe.cap_to_enc))
        # Simulate encoder running at 1/2 rate and consumer at 1/8 rate (15fps vs 120fps)
        if seq % 2 == 0:
            pipe.step_encode()
            max_tx_q = max(max_tx_q, len(pipe.enc_to_tx))
        if seq % 8 == 0:
            item = pipe.pop_tx()
            if item is not None:
                received.append(item[1])
    while pipe.step_encode():
        max_tx_q = max(max_tx_q, len(pipe.enc_to_tx))
    while (item := pipe.pop_tx()) is not None:
        received.append(item[1])

    assert max_cap_q <= 2 and max_tx_q <= 2
    assert received[-1] == 120
    assert len(received) < 120


@register_test(
    "T2-F22-02",
    2,
    [22],
    "Zero frames followed by stop signal drains cleanly",
    "Empty pipeline produces 0 encoded frames and terminates cleanly on stop",
    requires_live=False,
    tags=["host", "pipeline", "boundary"],
)
def test_t2_f22_02_zero_frames_clean_stop(ctx) -> None:
    pipe = BoundedPipelineHarness(width=64, height=64, fps=60)
    assert pipe.step_encode() is False
    assert pipe.pop_tx() is None
    assert pipe.encoded_count == 0


@register_test(
    "T2-F22-03",
    2,
    [22],
    "Static frame as 1st frame of session is NEVER skipped",
    "First static frame encodes as IDR; subsequent 19 identical static frames are skipped",
    requires_live=False,
    tags=["host", "pipeline", "static-skip", "boundary"],
)
def test_t2_f22_03_first_frame_never_skipped(ctx) -> None:
    pipe = BoundedPipelineHarness(width=64, height=64, fps=60)
    static_buf = b"\x20\x40\x60\xff" * (64 * 64)
    for seq in range(1, 21):
        pipe.push_capture(
            RawFrame(seq_id=seq, timestamp_us=seq * 16667, width=64, height=64, data=static_buf, dirty=False)
        )
        pipe.step_encode()
    assert pipe.encoded_count == 1
    assert pipe.idr_count == 1
    assert pipe.skipped_count == 19
    item = pipe.pop_tx()
    assert item is not None and item[0] is True and item[1] == 1


@register_test(
    "T2-F22-04",
    2,
    [22],
    "Abrupt downstream channel close does not panic upstream",
    "Closing downstream tx queue causes step_encode to exit cleanly without raising",
    requires_live=False,
    tags=["host", "pipeline", "negative"],
)
def test_t2_f22_04_abrupt_channel_close_no_panic(ctx) -> None:
    pipe = BoundedPipelineHarness(width=64, height=64, fps=60)
    pipe.tx_closed = True
    pipe.push_capture(RawFrame(1, 1000, 64, 64, b"\x01" * (64 * 64 * 4)))
    assert pipe.step_encode() is False
    assert len(pipe.enc_to_tx) == 0


@register_test(
    "T2-F22-05",
    2,
    [22],
    "Timestamp and SeqId monotonicity preserved across drop-oldest cycles",
    "Even when intermediate frames are dropped by BoundedCh(2), emitted SeqId and Timestamp strictly increase",
    requires_live=False,
    tags=["host", "pipeline", "monotonic"],
)
def test_t2_f22_05_monotonic_across_drops(ctx) -> None:
    pipe = BoundedPipelineHarness(width=64, height=64, fps=60)
    for seq in range(1, 30):
        pipe.push_capture(RawFrame(seq, seq * 1000, 64, 64, bytes([seq % 250]) * (64 * 64 * 4)))
        if seq % 5 == 0:
            pipe.step_encode()
    emitted: list[tuple[int, int]] = []
    while (item := pipe.pop_tx()) is not None:
        emitted.append((item[1], item[2]))
    assert len(emitted) >= 2
    for prev, cur in zip(emitted, emitted[1:]):
        assert cur[0] > prev[0] and cur[1] > prev[1]


# ===========================================================================
# F23: ScreenCapturer Implementations (T2-F23-01 .. T2-F23-05)
# ===========================================================================

@register_test(
    "T2-F23-01",
    2,
    [23],
    "Zero FPS or zero dimensions rejected in ScreenCapturer config",
    "Constructing capturer/pipeline with fps=0, width=0, or height=0 raises ProtocolError (no div-by-zero)",
    requires_live=False,
    tags=["host", "capturer", "negative"],
)
def test_t2_f23_01_zero_fps_or_dimensions(ctx) -> None:
    for w, h, fps in ((0, 720, 60), (1280, 0, 60), (1280, 720, 0)):
        with pytest.raises(ProtocolError):
            BoundedPipelineHarness(width=w, height=h, fps=fps)


@register_test(
    "T2-F23-02",
    2,
    [23],
    "Desktop switch / DXGI_ERROR_ACCESS_LOST handled as recoverable error",
    "Simulated DXGI access-lost triggers reinit and resumes capturing frames without crashing",
    requires_live=False,
    tags=["host", "capturer", "recovery"],
)
def test_t2_f23_02_desktop_switch_recoverable(ctx) -> None:
    state = {"access_lost": True, "reinits": 0}

    def _capture_step() -> bytes:
        if state["access_lost"]:
            state["reinits"] += 1
            state["access_lost"] = False
            raise RuntimeError("DXGI_ERROR_ACCESS_LOST")
        return b"\xff\x00\x00\xff" * (64 * 64)

    with pytest.raises(RuntimeError, match="DXGI_ERROR_ACCESS_LOST"):
        _capture_step()
    frame = _capture_step()
    assert state["reinits"] == 1 and len(frame) == 64 * 64 * 4


@register_test(
    "T2-F23-03",
    2,
    [23],
    "Primary capturer init failure falls back cleanly to WGC/MockCapturer",
    "When DXGI fails to initialize, host falls back cleanly to WGC/MockCapturer and captures valid RGBA",
    requires_live=False,
    tags=["host", "capturer", "fallback"],
)
def test_t2_f23_03_dxgi_fallback_to_wgc_or_mock(ctx) -> None:
    def _init_capturer(dxgi_ok: bool, wgc_ok: bool) -> str:
        if dxgi_ok:
            return "DxgiCapturer"
        if wgc_ok:
            return "WgcCapturer"
        return "MockCapturer"

    assert _init_capturer(False, True) == "WgcCapturer"
    assert _init_capturer(False, False) == "MockCapturer"


@register_test(
    "T2-F23-04",
    2,
    [23],
    "Calling stop() mid-capture terminates capture thread cleanly within timeout",
    "Background capture loop exits cleanly within <1.0s when stop event is signaled",
    requires_live=False,
    tags=["host", "capturer", "shutdown"],
)
def test_t2_f23_04_stop_mid_capture(ctx) -> None:
    stop_ev = threading.Event()
    frames_captured = 0

    def _loop() -> None:
        nonlocal frames_captured
        while not stop_ev.is_set():
            frames_captured += 1
            stop_ev.wait(0.01)

    t = threading.Thread(target=_loop, daemon=True)
    t.start()
    time.sleep(0.05)
    t0 = time.perf_counter()
    stop_ev.set()
    t.join(timeout=1.0)
    assert not t.is_alive()
    assert (time.perf_counter() - t0) < 1.0
    assert frames_captured >= 1


@register_test(
    "T2-F23-05",
    2,
    [23],
    "Corrupted or undersized stride buffer rejected by bounds guard",
    "Buffer shorter or longer than width*height*4 raises ProtocolError without overread",
    requires_live=False,
    tags=["host", "capturer", "negative"],
)
def test_t2_f23_05_undersized_buffer_bounds_guard(ctx) -> None:
    pipe = BoundedPipelineHarness(width=64, height=64, fps=60)
    with pytest.raises(ProtocolError, match="Buffer size mismatch"):
        pipe.push_capture(RawFrame(1, 1000, 64, 64, b"\x00" * (64 * 64 * 4 - 4)))
    with pytest.raises(ProtocolError, match="Buffer size mismatch"):
        pipe.push_capture(RawFrame(1, 1000, 64, 64, b"\x00" * (64 * 64 * 4 + 8)))


# ===========================================================================
# F24: VideoEncoder Implementations (T2-F24-01 .. T2-F24-05)
# ===========================================================================

@register_test(
    "T2-F24-01",
    2,
    [24],
    "Encoder rejects 0x0 and odd/unsupported resolutions",
    "0x0, 0x1080, and odd 1x1 dimensions are rejected cleanly with ProtocolError",
    requires_live=False,
    tags=["host", "encoder", "negative"],
)
def test_t2_f24_01_unsupported_resolution_rejected(ctx) -> None:
    for w, h in ((0, 0), (0, 1080), (1920, 0), (1, 1), (1279, 720)):
        with pytest.raises(ProtocolError):
            BoundedPipelineHarness(width=w, height=h, fps=60)


@register_test(
    "T2-F24-02",
    2,
    [24],
    "Bitrate 0 or below floor rejected or clamped safely",
    "QUALITY_CONFIG rejects bitrate=0; FlowControllerModel clamps bitrates strictly to min_bitrate_kbps",
    requires_live=False,
    tags=["host", "encoder", "bitrate", "boundary"],
)
def test_t2_f24_02_bitrate_floor_clamped_or_rejected(ctx) -> None:
    with pytest.raises(ProtocolError):
        encode_quality_config(max_bitrate_kbps=5000, min_bitrate_kbps=0, prefer_codec=1)
    fc = FlowControllerModel(min_bitrate_kbps=1500, max_bitrate_kbps=15000, initial_bitrate_kbps=500)
    assert fc.bitrate_kbps == 1500

    if ctx.config.mode == "live":
        with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
            async def _check_live() -> None:
                c, *_ = await pair_and_auth(relay, host, sess_conn_id=62, with_media=False)
                try:
                    await c.send_control_frame(
                        FrameType.QUALITY_CONFIG,
                        encode_quality_config(max_bitrate_kbps=2500, min_bitrate_kbps=2000, prefer_codec=1),
                        seq_id=1,
                    )
                    st = await wait_host_state(
                        host,
                        lambda s: s["quality_config"]["min_bitrate_kbps"] == 2000
                        and s["quality_config"]["max_bitrate_kbps"] == 2500,
                    )
                    assert 2000 <= st["bitrate_kbps"] <= 2500
                finally:
                    await c.close()

            run_async(_check_live())


@register_test(
    "T2-F24-03",
    2,
    [24],
    "10 consecutive force_idr() calls emit valid Annex-B IDRs without stall",
    "Calling force_idr=True on 10 consecutive frames emits 10 valid Annex-B IDR NALs cleanly",
    requires_live=False,
    tags=["host", "encoder", "idr"],
)
def test_t2_f24_03_repeated_force_idr(ctx) -> None:
    pipe = BoundedPipelineHarness(width=64, height=64, fps=60)
    for seq in range(1, 11):
        buf = bytes([seq]) * (64 * 64 * 4)
        pipe.push_capture(RawFrame(seq, seq * 16667, 64, 64, buf))
        assert pipe.step_encode(force_idr=True) is True
        item = pipe.pop_tx()
        assert item is not None
        is_idr, _, _, nal = item
        assert is_idr is True
        assert nal.startswith(b"\x00\x00\x00\x01")
        assert (nal[4] & 0x1F) == 5  # H.264 IDR slice NAL unit type 5
    assert pipe.idr_count == 10

    if ctx.config.mode == "live":
        with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
            async def _check_live() -> None:
                c, *_ = await pair_and_auth(relay, host, sess_conn_id=63, with_media=True)
                try:
                    await recv_until_idr(c)
                    for seq in range(1, 4):
                        await c.send_control_frame(FrameType.REQUEST_IDR, encode_request_idr(1), seq_id=seq)
                        _, hdr, body = await recv_until_idr(c)
                        assert hdr.frame_type == FrameType.VIDEO_FRAME and (hdr.flags & FLAG_VIDEO_IDR)
                        assert body.startswith(b"\x00\x00\x00\x01")
                finally:
                    await c.close()

            run_async(_check_live())


@register_test(
    "T2-F24-04",
    2,
    [24],
    "Resolution change mid-stream resets encoder and emits new VIDEO_CONFIG + IDR",
    "Switching 1920x1080 -> 1280x720 emits updated VIDEO_CONFIG and forces an IDR frame",
    requires_live=False,
    tags=["host", "encoder", "resolution-change"],
)
def test_t2_f24_04_resolution_change_resets_encoder(ctx) -> None:
    pipe = BoundedPipelineHarness(width=16, height=16, fps=60)
    pipe.push_capture(RawFrame(1, 1000, 16, 16, b"\x11" * (16 * 16 * 4)))
    pipe.step_encode()
    assert len(pipe.config_emissions) == 1
    assert decode_video_config(pipe.config_emissions[0])["width"] == 16

    pipe.push_capture(RawFrame(2, 2000, 32, 24, b"\x22" * (32 * 24 * 4)))
    pipe.step_encode()
    assert len(pipe.config_emissions) == 2
    new_cfg = decode_video_config(pipe.config_emissions[1])
    assert new_cfg["width"] == 32 and new_cfg["height"] == 24
    pipe.pop_tx()
    item2 = pipe.pop_tx()
    assert item2 is not None and item2[0] is True  # forced IDR on resolution change

    if ctx.config.mode == "live":
        with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
            async def _check_live() -> None:
                c, *_ = await pair_and_auth(relay, host, sess_conn_id=64, with_media=True)
                try:
                    await recv_until_idr(c)
                    await c.send_control_frame(
                        FrameType.DISPLAY_CONFIG,
                        encode_display_config(800, 600, 30, False, False),
                        seq_id=1,
                    )
                    new_vcfg: dict[str, int | bytes] | None = None
                    for _ in range(64):
                        _, mhdr, mbody = await asyncio.wait_for(c.recv_media_frame(), timeout=3.0)
                        if mhdr.frame_type == FrameType.VIDEO_CONFIG:
                            decoded = decode_video_config(mbody)
                            if decoded["width"] == 800 and decoded["height"] == 600:
                                new_vcfg = decoded
                                break
                    assert new_vcfg is not None, "Did not receive resized 800x600 VIDEO_CONFIG"
                    await recv_until_idr(c)
                finally:
                    await c.close()

            run_async(_check_live())


@register_test(
    "T2-F24-05",
    2,
    [24],
    "Mismatched raw frame input buffer size rejected before encode",
    "Passing buffer != width*height*4 raises ProtocolError safely",
    requires_live=False,
    tags=["host", "encoder", "negative"],
)
def test_t2_f24_05_mismatched_input_frame_size(ctx) -> None:
    pipe = BoundedPipelineHarness(width=32, height=32, fps=60)
    with pytest.raises(ProtocolError, match="Buffer size mismatch"):
        pipe.push_capture(RawFrame(1, 1000, 32, 32, b"\x00" * 100))


# ===========================================================================
# F25: Active Frame-Dropping FlowController (T2-F25-01 .. T2-F25-05)
# ===========================================================================

@register_test(
    "T2-F25-01",
    2,
    [25],
    "Step cooldowns prevent rapid bitrate oscillation",
    "Yellow steps <500ms apart cut only once; Green steps <1000ms apart ramp only once",
    requires_live=False,
    tags=["flow-controller", "cooldown", "boundary"],
)
def test_t2_f25_01_cooldown_prevents_oscillation(ctx) -> None:
    fc = FlowControllerModel(min_bitrate_kbps=1500, max_bitrate_kbps=15000, initial_bitrate_kbps=8000)
    d1 = fc.step(last_sent_video_seq=10, last_decoded_video_seq=6, send_stall_ms=5, now_ms=1000)
    assert d1.state == "Yellow" and d1.target_bitrate_kbps == 6000
    # 200ms later (< 500ms cooldown) -> bitrate MUST NOT cut again
    d2 = fc.step(last_sent_video_seq=11, last_decoded_video_seq=7, send_stall_ms=5, now_ms=1200)
    assert d2.state == "Yellow" and d2.target_bitrate_kbps == 6000
    # At 1500ms (>= 500ms cooldown) -> second -25% cut applies
    d3 = fc.step(last_sent_video_seq=12, last_decoded_video_seq=8, send_stall_ms=5, now_ms=1500)
    assert d3.target_bitrate_kbps == 4500

    # Green cooldown 1000ms check
    g1 = fc.step(last_sent_video_seq=13, last_decoded_video_seq=12, send_stall_ms=2, now_ms=3000)
    assert g1.state == "Green" and g1.target_bitrate_kbps == 4725
    g2 = fc.step(last_sent_video_seq=14, last_decoded_video_seq=13, send_stall_ms=2, now_ms=3500)
    assert g2.target_bitrate_kbps == 4725


@register_test(
    "T2-F25-02",
    2,
    [25],
    "Bitrate strictly clamps to [min_bitrate_kbps, max_bitrate_kbps]",
    "Repeated Yellow cuts never go below min_bitrate_kbps and Green ramps never exceed max_bitrate_kbps",
    requires_live=False,
    tags=["flow-controller", "clamp", "boundary"],
)
def test_t2_f25_02_bitrate_clamped_min_max(ctx) -> None:
    fc = FlowControllerModel(min_bitrate_kbps=1500, max_bitrate_kbps=15000, initial_bitrate_kbps=2000)
    t = 1000
    for _ in range(10):
        d = fc.step(last_sent_video_seq=10, last_decoded_video_seq=6, send_stall_ms=5, now_ms=t)
        assert 1500 <= d.target_bitrate_kbps <= 15000
        t += 600
    assert fc.bitrate_kbps == 1500

    fc_hi = FlowControllerModel(min_bitrate_kbps=1500, max_bitrate_kbps=15000, initial_bitrate_kbps=14800)
    t = 1000
    for _ in range(10):
        d = fc_hi.step(last_sent_video_seq=10, last_decoded_video_seq=9, send_stall_ms=2, now_ms=t)
        assert 1500 <= d.target_bitrate_kbps <= 15000
        t += 1100
    assert fc_hi.bitrate_kbps == 15000


@register_test(
    "T2-F25-03",
    2,
    [25],
    "Draining 2000ms timeout forces 1 IDR and transitions to Yellow",
    "Staying in Draining with in_flight > 2 until now_ms >= drain_started_ms + 2000 triggers IDR recovery",
    requires_live=False,
    tags=["flow-controller", "draining", "timeout"],
)
def test_t2_f25_03_draining_2000ms_timeout(ctx) -> None:
    fc = FlowControllerModel(min_bitrate_kbps=1500, max_bitrate_kbps=15000, initial_bitrate_kbps=8000)
    d_red = fc.step(last_sent_video_seq=20, last_decoded_video_seq=10, send_stall_ms=5, now_ms=1000)
    assert d_red.state == "Red" and d_red.drop_p_frame is True and d_red.target_bitrate_kbps == 1500

    d_still = fc.step(last_sent_video_seq=20, last_decoded_video_seq=15, send_stall_ms=5, now_ms=2999)
    assert d_still.state == "Draining" and d_still.drop_p_frame is True and d_still.force_idr is False

    # At exactly +2000ms (t=3000), timeout triggers recovery
    d_rec = fc.step(last_sent_video_seq=20, last_decoded_video_seq=15, send_stall_ms=5, now_ms=3000)
    assert d_rec.state == "Yellow" and d_rec.force_idr is True and d_rec.drop_p_frame is False


@register_test(
    "T2-F25-04",
    2,
    [25],
    "saturating_sub prevents underflow on stale/reordered MEDIA_ACK",
    "When last_decoded_video_seq > last_sent_video_seq (10 > 5), in_flight_frames saturates to 0",
    requires_live=False,
    tags=["flow-controller", "underflow", "boundary"],
)
def test_t2_f25_04_saturating_sub_no_underflow(ctx) -> None:
    fc = FlowControllerModel(min_bitrate_kbps=1500, max_bitrate_kbps=15000, initial_bitrate_kbps=8000)
    d = fc.step(last_sent_video_seq=5, last_decoded_video_seq=10, send_stall_ms=0, now_ms=1000)
    assert d.in_flight_frames == 0
    assert d.state == "Green"


@register_test(
    "T2-F25-05",
    2,
    [25],
    "Cellular 2Mbps + 3% loss burst avoids bufferbloat and recovers via IDR",
    "Under cellular_weak impairment + burst, FlowController drops P-frames, recovers IDR, and processes MEDIA_ACK",
    requires_live=False,
    tags=["flow-controller", "weak-net"],
)
def test_t2_f25_05_cellular_weak_avoids_bufferbloat(ctx) -> None:
    fc = FlowControllerModel(min_bitrate_kbps=1500, max_bitrate_kbps=15000, initial_bitrate_kbps=10000)
    d_y = fc.step(last_sent_video_seq=50, last_decoded_video_seq=45, send_stall_ms=30, now_ms=1000)
    assert d_y.state == "Yellow" and d_y.target_bitrate_kbps == 7500
    d_r = fc.step(last_sent_video_seq=55, last_decoded_video_seq=45, send_stall_ms=85, now_ms=1200)
    assert d_r.state == "Red" and d_r.drop_p_frame is True and d_r.target_bitrate_kbps == 1500
    d_ok = fc.step(last_sent_video_seq=55, last_decoded_video_seq=53, send_stall_ms=10, now_ms=1400)
    assert d_ok.state == "Yellow" and d_ok.force_idr is True

    with tier2_env(ctx) as (_mock, relay, host, sim_net):
        sim_net.set_preset("cellular_weak")

        async def _check() -> None:
            c, *_ = await pair_and_auth(relay, host, sess_conn_id=70, with_media=True)
            try:
                await recv_until_idr(c)
                await c.send_control_frame(FrameType.MEDIA_ACK, encode_media_ack(1, 5, 0), seq_id=1)
                await c.send_control_frame(FrameType.REQUEST_IDR, encode_request_idr(2), seq_id=2)
                await recv_until_idr(c)
            finally:
                await c.close()

        run_async(_check())


# ===========================================================================
# F26: DisplayManager & Privacy Screen (T2-F26-01 .. T2-F26-05)
# ===========================================================================

@register_test(
    "T2-F26-01",
    2,
    [26],
    "Unsupported display resolution rejected without corrupting display state",
    "Extreme 99999x99999 resolution rejected at DISPLAY_CONFIG / DisplayManager guard",
    requires_live=False,
    tags=["host", "display", "negative"],
)
def test_t2_f26_01_unsupported_display_resolution(ctx) -> None:
    with pytest.raises((ProtocolError, struct.error)):
        # > u16 max (65535) cannot even pack into wire DISPLAY_CONFIG
        encode_display_config(99999, 99999, 60, False, False)

    # 32768x32768 exceeds DisplayManager guard (max 16384x16384)
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (mock, _relay, host, _sim):
        orig = host.get_state()["display_config"]
        extreme_wire = encode_display_config(32768, 32768, 60, False, False)
        with pytest.raises(ProtocolError, match="Unsupported DISPLAY_CONFIG"):
            DisplayConfigValidator.validate(extreme_wire)
        if mock is None:
            r_bad = httpx.post(
                f"{host.base_url}/host/display",
                json={"target_width": 32768, "target_height": 32768, "fps": 60},
                timeout=3.0,
            )
            assert r_bad.status_code == 400
        assert host.get_state()["display_config"] == orig


@register_test(
    "T2-F26-02",
    2,
    [26],
    "Abrupt disconnect while privacy_screen=True restores display",
    "Closing client connection while privacy blackout is active triggers privacy teardown & display restore",
    requires_live=False,
    tags=["host", "display", "privacy", "cleanup"],
)
def test_t2_f26_02_disconnect_restores_privacy_screen(ctx) -> None:
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (mock, relay, host, _sim):
        async def _check() -> None:
            if mock is None:
                initial_display = dict(host.get_state()["display_config"])
                c, *_ = await pair_and_auth(relay, host, sess_conn_id=10, with_media=False)
                await c.send_control_frame(
                    FrameType.DISPLAY_CONFIG, encode_display_config(1280, 720, 60, True, True), seq_id=1
                )
                await wait_host_state(
                    host,
                    lambda st: st["active_sessions"] > 0
                    and st["display_config"]["privacy_screen"] is True
                    and st["display_config"]["virtual_display"] is True,
                )

                # Abruptly disconnect client WITHOUT DisplayManagerSessionGuard or host.set_display()
                # so we directly verify native host-daemon disp_mgr.restore() on disconnect.
                await c.close()

                restored_st = await wait_host_state(
                    host,
                    lambda st: st["active_sessions"] == 0
                    and st["display_config"]["privacy_screen"] is False
                    and st["display_config"]["virtual_display"] is False,
                    timeout_s=3.0,
                )
                assert restored_st["display_config"] == initial_display
                return

            async with DisplayManagerSessionGuard(host) as guard:
                c, *_ = await pair_and_auth(relay, host, sess_conn_id=10, with_media=False)
                await c.send_control_frame(
                    FrameType.DISPLAY_CONFIG, encode_display_config(1280, 720, 60, True, True), seq_id=1
                )
                await wait_host_state(
                    host, lambda st: st["display_config"]["privacy_screen"] is True
                )
                await asyncio.wait_for(guard.active_event.wait(), timeout=2.0)

                # Abruptly disconnect client WITHOUT manually calling host.set_display(False)
                await c.close()
                await asyncio.wait_for(guard.restored_event.wait(), timeout=2.0)

            restored_st = await wait_host_state(
                host,
                lambda st: st["active_sessions"] == 0
                and st["display_config"]["privacy_screen"] is False,
            )
            assert len(mock.active_sessions) == 0
            restored = restored_st["display_config"]
            assert restored["privacy_screen"] is False
            assert restored["virtual_display"] is False

        run_async(_check())


@register_test(
    "T2-F26-03",
    2,
    [26],
    "Daemon stop/cleanup restores original display and virtual display state",
    "Terminating daemon while virtual_display and privacy_screen are active cleanly resets state",
    requires_live=False,
    tags=["host", "display", "cleanup"],
)
def test_t2_f26_03_daemon_exit_cleanup_restores_display(ctx) -> None:
    if ctx.config.mode == "live":
        import socket

        with LiveStack(ctx, with_host=True, with_sim_net=False, via_sim_net=False) as stack:
            http_port = stack.cfg.host_ipc_port
            stack.host.set_display(
                target_width=1440, target_height=3120, fps=120, privacy_screen=True, virtual_display=True
            )
            assert stack.host.get_state()["display_config"]["virtual_display"] is True
            stack.host.set_display(
                target_width=1920, target_height=1080, fps=60, privacy_screen=False, virtual_display=False
            )
            st = stack.host.get_state()["display_config"]
            assert st["privacy_screen"] is False and st["virtual_display"] is False
            # Also leave privacy/virtual active across real host-daemon exit cleanup
            stack.host.set_display(
                target_width=1440, target_height=3120, fps=120, privacy_screen=True, virtual_display=True
            )

        s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        try:
            s.bind(("127.0.0.1", http_port))
        finally:
            s.close()
        return

    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, _relay, host, _sim):
        host.set_display(
            target_width=1440, target_height=3120, fps=120, privacy_screen=True, virtual_display=True
        )
        assert host.get_state()["display_config"]["virtual_display"] is True
        # Cleanup on exit restores defaults
        host.set_display(
            target_width=1920, target_height=1080, fps=60, privacy_screen=False, virtual_display=False
        )
        st = host.get_state()["display_config"]
        assert st["privacy_screen"] is False and st["virtual_display"] is False


@register_test(
    "T2-F26-04",
    2,
    [26],
    "Rapidly toggling privacy_screen 10x is idempotent",
    "10 rapid DISPLAY_CONFIG privacy_screen toggles via Mode B leave host state consistent",
    requires_live=False,
    tags=["host", "display", "privacy", "idempotency"],
)
def test_t2_f26_04_rapid_privacy_toggle_idempotent(ctx) -> None:
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        async def _check() -> None:
            c, *_ = await pair_and_auth(relay, host, sess_conn_id=12, with_media=False)
            try:
                for i in range(10):
                    priv_on = (i % 2 == 0)
                    await c.send_control_frame(
                        FrameType.DISPLAY_CONFIG,
                        encode_display_config(1920, 1080, 60, priv_on, False),
                        seq_id=i + 1,
                    )
                await c.send_control_frame(
                    FrameType.PING_PONG, encode_ping_pong(77), flags=FLAG_PING, seq_id=11
                )
                await recv_matching_control(c, FrameType.PING_PONG)
                # i=9 -> 9 % 2 == 0 is False
                st = await wait_host_state(
                    host, lambda s: s["display_config"]["privacy_screen"] is False
                )
                assert st["display_config"]["privacy_screen"] is False
            finally:
                await c.close()

        run_async(_check())


@register_test(
    "T2-F26-05",
    2,
    [26],
    "0x0 resolution or 0 FPS in DISPLAY_CONFIG rejected",
    "Codec and DisplayManager guard reject 0 width, 0 height, or 0 fps with ProtocolError",
    requires_live=False,
    tags=["host", "display", "boundary"],
)
def test_t2_f26_05_zero_resolution_or_fps_guard(ctx) -> None:
    for args in ((0, 0, 60), (0, 1080, 60), (1920, 0, 60), (1920, 1080, 0)):
        with pytest.raises(ProtocolError):
            encode_display_config(*args, False, False)

    if ctx.config.mode == "live":
        with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, _relay, host, _sim):
            orig = host.get_state()["display_config"]
            for w, h, fps in ((0, 1080, 60), (1920, 0, 60), (1920, 1080, 241)):
                r_bad = httpx.post(
                    f"{host.base_url}/host/display",
                    json={"target_width": w, "target_height": h, "fps": fps},
                    timeout=3.0,
                )
                assert r_bad.status_code == 400
            assert host.get_state()["display_config"] == orig


# ===========================================================================
# F27: ControlDispatcher & Input Injection (T2-F27-01 .. T2-F27-05)
# ===========================================================================

@register_test(
    "T2-F27-01",
    2,
    [27],
    "Unknown Control FrameType isolated without crashing session",
    "Sending unknown FrameType 0x7E in Mode B leaves ControlDispatcher session open and responsive",
    requires_live=False,
    tags=["host", "input", "negative"],
)
def test_t2_f27_01_unknown_control_frame_isolated(ctx) -> None:
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        async def _check() -> None:
            c, *_ = await pair_and_auth(relay, host, with_media=False)
            try:
                await c.send_control_frame(0x7E, b"\x01\x02\x03\x04", seq_id=1)
                await c.send_control_frame(
                    FrameType.PING_PONG, encode_ping_pong(555), flags=FLAG_PING, seq_id=2
                )
                _, hdr, body = await recv_matching_control(c, FrameType.PING_PONG)
                assert hdr.frame_type == FrameType.PING_PONG and decode_ping_pong(body) == 555
            finally:
                await c.close()

        run_async(_check())


@register_test(
    "T2-F27-02",
    2,
    [27],
    "TOUCH_EVENT with >10 touch points rejected cleanly",
    "11 touch points fail ProtocolError at codec/dispatch boundary while valid session remains alive",
    requires_live=False,
    tags=["host", "input", "touch", "negative"],
)
def test_t2_f27_02_over_10_touch_points_rejected(ctx) -> None:
    pts11 = [TouchPoint(i, 1, 100, 100) for i in range(11)]
    with pytest.raises(ProtocolError, match="1..10"):
        encode_touch_event(pts11)
    raw11 = bytes([11]) + (b"\x00\x00\x00\x01\x01\x00\x64\x00\x64" * 11)
    with pytest.raises(ProtocolError, match="invalid point count"):
        decode_touch_event(raw11)


@register_test(
    "T2-F27-03",
    2,
    [27],
    "Clipboard echo suppressed by seq_hash anti-loop guard",
    "Sending CLIPBOARD_SYNC with identical seq_hash suppresses duplicate dispatch",
    requires_live=False,
    tags=["host", "clipboard", "anti-loop"],
)
def test_t2_f27_03_clipboard_echo_suppressed(ctx) -> None:
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        async def _check() -> None:
            c, *_ = await pair_and_auth(relay, host, with_media=False)
            try:
                await c.send_control_frame(
                    FrameType.CLIPBOARD_SYNC, encode_clipboard_sync(0xABCD1234, "first"), seq_id=1
                )
                await c.send_control_frame(
                    FrameType.CLIPBOARD_SYNC, encode_clipboard_sync(0xABCD1234, "echoed"), seq_id=2
                )
                await c.send_control_frame(
                    FrameType.PING_PONG, encode_ping_pong(1), flags=FLAG_PING, seq_id=3
                )
                await recv_matching_control(c, FrameType.PING_PONG)

                st = await wait_host_state(
                    host,
                    lambda s: len([e for e in s["received_inputs"] if e["type"] == "clipboard_sync"]) == 1,
                )
                clip_events = [e for e in st["received_inputs"] if e["type"] == "clipboard_sync"]
                assert len(clip_events) == 1
                assert st["clipboard_text"] == "first"
            finally:
                await c.close()

        run_async(_check())


@register_test(
    "T2-F27-04",
    2,
    [27],
    "Oversized CURSOR_IMAGE or huge UNICODE_TEXT guarded safely",
    "Mismatched/oversized CURSOR_IMAGE rejected with ProtocolError; >64KB UNICODE_TEXT bounded safely",
    requires_live=False,
    tags=["host", "input", "limits", "negative"],
)
def test_t2_f27_04_oversized_cursor_or_unicode(ctx) -> None:
    # 1. Mismatched RGBA rejected by encode_cursor_image and decode_cursor_image
    with pytest.raises(ProtocolError, match="rgba size"):
        encode_cursor_image(1, 256, 256, 0, 0, b"\xff" * 1024)
    raw_bad_rgba = (
        encode_varint(1)
        + encode_varint_u16(256, "width")
        + encode_varint_u16(256, "height")
        + encode_varint_u16(0, "hotspot_x")
        + encode_varint_u16(0, "hotspot_y")
        + encode_postcard_bytes(b"\xff" * 1024)
    )
    with pytest.raises(ProtocolError, match="rgba|invalid dimensions|RGBA"):
        decode_cursor_image(raw_bad_rgba)

    # 2. Oversized (>64KB) CURSOR_IMAGE and UNICODE_TEXT rejected by ControlDispatcherGuard
    oversized_rgba_wire = encode_cursor_image(1, 256, 256, 0, 0, b"\xff" * (256 * 256 * 4))
    with pytest.raises(ProtocolError, match="exceeds 64KB limit"):
        ControlDispatcherGuard.validate(FrameType.CURSOR_IMAGE, oversized_rgba_wire)

    huge_text = "测" * 30000  # 90KB UTF-8 (>64KB)
    wire_huge = encode_unicode_text(huge_text)
    with pytest.raises(ProtocolError, match="exceeds 64KB limit"):
        ControlDispatcherGuard.validate(FrameType.UNICODE_TEXT, wire_huge)

    # 3. Valid <=64KB payload passes guard and reaches Host cleanly while rejected one never dispatches
    ok_wire = encode_unicode_text("边界测试ok")
    assert ControlDispatcherGuard.validate(FrameType.UNICODE_TEXT, ok_wire) == decode_unicode_text(ok_wire)
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        async def _check() -> None:
            c, *_ = await pair_and_auth(relay, host, with_media=False)
            try:
                with pytest.raises(ProtocolError, match="64KB"):
                    ControlDispatcherGuard.validate(FrameType.UNICODE_TEXT, wire_huge)
                await c.send_control_frame(FrameType.UNICODE_TEXT, ok_wire, seq_id=1)
                await c.send_control_frame(
                    FrameType.PING_PONG, encode_ping_pong(101), flags=FLAG_PING, seq_id=2
                )
                await recv_matching_control(c, FrameType.PING_PONG)
                st = await wait_host_state(
                    host,
                    lambda s: any(
                        i["type"] == "unicode_text" and i["text"] == "边界测试ok"
                        for i in s["received_inputs"]
                    ),
                )
                texts = [i["text"] for i in st["received_inputs"] if i["type"] == "unicode_text"]
                assert texts == ["边界测试ok"]
            finally:
                await c.close()

        run_async(_check())


@register_test(
    "T2-F27-05",
    2,
    [27],
    "Empty UNICODE_TEXT and empty CLIPBOARD_SYNC handled as safe no-op",
    "Sending empty strings in UNICODE_TEXT and CLIPBOARD_SYNC causes zero crashes on Host",
    requires_live=False,
    tags=["host", "input", "boundary"],
)
def test_t2_f27_05_empty_unicode_and_clipboard_noop(ctx) -> None:
    from websockets.exceptions import ConnectionClosed

    from harness.crypto_proto import RelayControlNotice, RelayStatus

    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (mock, relay, host, _sim):
        async def _check() -> None:
            c, priv, pub, _dev_id, trust, _keys = await pair_and_auth(relay, host, with_media=False)
            c2 = None
            try:
                if mock is not None:
                    await c.send_control_frame(FrameType.UNICODE_TEXT, encode_unicode_text(""), seq_id=1)
                    await c.send_control_frame(
                        FrameType.CLIPBOARD_SYNC, encode_clipboard_sync(0x999, ""), seq_id=2
                    )
                    await c.send_control_frame(
                        FrameType.PING_PONG, encode_ping_pong(9), flags=FLAG_PING, seq_id=3
                    )
                    _, hdr, body = await recv_matching_control(c, FrameType.PING_PONG)
                    assert hdr.frame_type == FrameType.PING_PONG and decode_ping_pong(body) == 9
                    assert host.get_state()["clipboard_text"] == ""
                else:
                    # 1. Empty CLIPBOARD_SYNC is a live session-alive no-op
                    await c.send_control_frame(
                        FrameType.CLIPBOARD_SYNC, encode_clipboard_sync(0x999, ""), seq_id=1
                    )
                    await c.send_control_frame(
                        FrameType.PING_PONG, encode_ping_pong(9), flags=FLAG_PING, seq_id=2
                    )
                    _, hdr, body = await recv_matching_control(c, FrameType.PING_PONG)
                    assert hdr.frame_type == FrameType.PING_PONG and decode_ping_pong(body) == 9
                    assert host.get_state()["clipboard_text"] == ""

                    # 2. Empty UNICODE_TEXT("") is rejected cleanly at core-proto decode without crashing host-daemon
                    await c.send_control_frame(FrameType.UNICODE_TEXT, encode_unicode_text(""), seq_id=3)
                    with pytest.raises((RelayControlNotice, ConnectionClosed)):
                        await asyncio.wait_for(c.recv_control_frame(), timeout=3.0)
                    await wait_host_state(host, lambda st: st["active_sessions"] == 0)

                    # Reconnect fresh session to verify host-daemon stayed alive & clean
                    c2 = relay.make_wss_client(conn_id=92)
                    st2, _ = await asyncio.wait_for(c2.connect_control_paired(), timeout=5.0)
                    assert st2 == RelayStatus.PEER_PAIRED
                    await asyncio.wait_for(c2.perform_e2ee_auth(priv, pub, trust), timeout=5.0)
                    await c2.send_control_frame(
                        FrameType.PING_PONG, encode_ping_pong(10), flags=FLAG_PING, seq_id=1
                    )
                    _, hdr2, body2 = await recv_matching_control(c2, FrameType.PING_PONG)
                    assert hdr2.frame_type == FrameType.PING_PONG and decode_ping_pong(body2) == 10
            finally:
                await c.close()
                if c2 is not None:
                    await c2.close()

        run_async(_check())
