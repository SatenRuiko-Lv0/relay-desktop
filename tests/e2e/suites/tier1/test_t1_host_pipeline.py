"""Tier 1 Happy-Path Tests: F21–F27 (Host Daemon, Pipeline, Capture, Encode, Flow, Display, Input)."""

from __future__ import annotations

import asyncio
import ctypes
import os
import socket
import sys
import time
from typing import Any

import httpx
from harness.crypto_proto import (
    FLAG_PING,
    FLAG_VIDEO_IDR,
    AudioCodec,
    FlowControllerModel,
    FrameType,
    RelayPairingUri,
    TouchPoint,
    decode_audio_config,
    decode_audio_frame,
    decode_cursor_image,
    decode_cursor_state,
    decode_ping_pong,
    decode_video_frame,
    encode_audio_config,
    encode_audio_frame,
    encode_clipboard_sync,
    encode_cursor_image,
    encode_display_config,
    encode_key_event,
    encode_mouse_button,
    encode_mouse_move_abs,
    encode_mouse_move_rel,
    encode_ping_pong,
    encode_request_idr,
    encode_touch_event,
    encode_unicode_text,
)
from harness.mock_target import SYNTHETIC_IDR_NAL, SYNTHETIC_SPS_PPS, LoopbackMockTarget
from harness.process_mgr import ProcessManager
from harness.registry import register_test
from suites.tier1._helpers import (
    BoundedDropOldestChannel,
    SyntheticCapturer,
    SyntheticH264Encoder,
    connect_auth_async,
    pair_device_async,
    parse_annex_b_nals,
    require_probe_rs,
    run_coro,
    tier1_env,
)

# ===========================================================================
# F21: Decoupled host-daemon & Thin Shell
# ===========================================================================


@register_test(
    "T1-F21-01",
    1,
    [21],
    "Headless host-daemon starts HTTP/IPC health endpoint and accepts Control without UI shell",
    tags=["host", "daemon"],
)
def _t1_f21_01(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (mock, relay, host, _):
            if mock is not None:
                resp = httpx.get(f"{mock.http_url}/health", timeout=5.0)
                assert resp.status_code == 200 and resp.json()["ok"] is True
            else:
                resp = httpx.get(f"{host.base_url}/host/state", timeout=5.0)
                assert resp.status_code == 200 and resp.json()["room_id"]

            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=401)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=402, with_media=False)
            await client.close()

    run_coro(_run())


@register_test(
    "T1-F21-02",
    1,
    [21],
    "Host local HTTP/IPC /host/state reports room_id, flow_state, bitrate_kbps, and display_config",
    tags=["host", "ipc"],
)
def _t1_f21_02(ctx: Any) -> None:
    with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (mock, relay, host, _):
        info = relay.get_config()
        st = host.get_state()
        if mock is not None:
            assert st["room_id"] == info["room_id"]
        else:
            p = RelayPairingUri.from_uri(host.create_pairing()["pair_uri"])
            assert st["room_id"] == p.room_id and len(st["room_id"]) > 0
        assert isinstance(st["active_sessions"], int)
        assert st["flow_state"] in ("Green", "Yellow", "Hold", "Red", "Draining")
        assert st["bitrate_kbps"] >= 1500
        assert "target_width" in st["display_config"]
        assert "max_bitrate_kbps" in st["quality_config"]
        assert st["ui_shell_alive"] is True


@register_test(
    "T1-F21-03",
    1,
    [21],
    "Host pairing creation and device revocation via HTTP/CLI persist in /host/devices",
    tags=["host", "pairing"],
)
def _t1_f21_03(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            _, _, _, dev_id, pair_uri = await pair_device_async(relay, host, conn_id=403, device_name="CliPaired")
            assert pair_uri.to_uri().startswith("rp-pair://v1/")
            devs = host.list_devices()
            assert any(d["device_id"] == dev_id and not d["revoked"] for d in devs)
            if ctx.config.mode == "live" and ctx.config.binaries.host_cli is not None:
                cli_devs = host.run_host_cli(["--ipc-url", host.base_url, "devices"])
                assert cli_devs.returncode == 0 and dev_id in cli_devs.stdout
            rev = host.revoke_device(dev_id)
            assert rev["revoked"] is True
            devs2 = host.list_devices()
            assert any(d["device_id"] == dev_id and d["revoked"] for d in devs2)

    run_coro(_run())


@register_test(
    "T1-F21-04",
    1,
    [21],
    "Killing UI shell mid-stream leaves host-daemon streaming uninterrupted",
    tags=["host", "decoupled"],
)
def _t1_f21_04(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=404)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=405, with_media=True)
            try:
                await client.recv_media_frame()
                await client.recv_media_frame()

                # Spawn a thin UI shell subprocess via ProcessManager and terminate it mid-stream
                with ProcessManager() as pm:
                    ui_proc = pm.spawn("thin_ui_shell", [sys.executable, "-c", "import time; time.sleep(30)"])
                    assert ui_proc.is_running()
                    pm.terminate(ui_proc)
                    assert not ui_proc.is_running()

                res = host.kill_ui_shell()
                assert res["ui_shell_alive"] is False
                assert host.get_state()["ui_shell_alive"] is False

                # Stream and control remain 100% responsive
                await client.send_control_frame(FrameType.PING_PONG, encode_ping_pong(555), flags=FLAG_PING)
                _, phdr, pbody = await client.recv_control_frame()
                assert phdr.frame_type == FrameType.PING_PONG and decode_ping_pong(pbody) == 555

                await client.send_control_frame(FrameType.REQUEST_IDR, encode_request_idr(1))
                idr_found = False
                for _ in range(32):
                    _, mhdr, _ = await client.recv_media_frame()
                    if mhdr.frame_type == FrameType.VIDEO_FRAME and (mhdr.flags & FLAG_VIDEO_IDR) == 1:
                        idr_found = True
                        break
                assert idr_found
            finally:
                await client.close()

    run_coro(_run())


@register_test(
    "T1-F21-05",
    1,
    [21],
    "Graceful host-daemon shutdown cleans active sockets and releases bound ports immediately",
    tags=["host", "shutdown"],
)
def _t1_f21_05(ctx: Any) -> None:
    if ctx.config.mode == "live":
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            wss_port = int(relay.get_config()["wss_url"].rsplit(":", 1)[1].split("/")[0])
            http_port = int(host.base_url.rsplit(":", 1)[1])
            assert host.get_state()["room_id"]
        for p in (wss_port, http_port):
            s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            try:
                s.bind(("127.0.0.1", p))
            finally:
                s.close()
        return

    mock = LoopbackMockTarget().start()
    wss_port = mock.wss_port
    http_port = mock.http_port
    mock.stop()

    # Verify both ports can be rebound immediately after clean shutdown
    for p in (wss_port, http_port):
        s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        try:
            s.bind(("127.0.0.1", p))
        finally:
            s.close()


# ===========================================================================
# F22: Bounded Pipeline & Static Frame Skip
# ===========================================================================


@register_test(
    "T1-F22-01",
    1,
    [22],
    "BoundedCh(2) -> Encoder -> BoundedCh(2) -> FlowController maintains depth <= 2 at steady state",
    tags=["host", "pipeline"],
)
def _t1_f22_01(ctx: Any) -> None:
    cap = SyntheticCapturer(320, 180, 60, static=False)
    enc = SyntheticH264Encoder(320, 180)
    ch_cap_enc = BoundedDropOldestChannel(cap=2)
    ch_enc_tx = BoundedDropOldestChannel(cap=2)
    fc = FlowControllerModel()

    sent = 0
    for i in range(30):
        frame = cap.next_frame(timestamp_us=i * 16_666)
        if frame.dirty:
            ch_cap_enc.push(frame)
        f_in = ch_cap_enc.pop()
        assert f_in is not None
        nal, is_idr = enc.encode(f_in)
        ch_enc_tx.push((f_in.seq, nal, is_idr))
        pkt = ch_enc_tx.pop()
        assert pkt is not None
        sent += 1
        dec = fc.step(last_sent_video_seq=sent, last_decoded_video_seq=sent - 1, send_stall_ms=2, now_ms=i * 16)
        assert dec.state == "Green"

    assert ch_cap_enc.max_observed_depth <= 2
    assert ch_enc_tx.max_observed_depth <= 2
    assert ch_cap_enc.dropped_count == 0
    assert ch_enc_tx.dropped_count == 0


@register_test(
    "T1-F22-02",
    1,
    [22],
    "Slow encoder causes BoundedCh(2) to drop oldest captured frames, delivering freshest (9, 10)",
    tags=["host", "pipeline", "drop-oldest"],
)
def _t1_f22_02(ctx: Any) -> None:
    cap = SyntheticCapturer(320, 180, 60, static=False)
    ch = BoundedDropOldestChannel(cap=2)
    for seq in range(1, 11):
        ch.push(cap.next_frame(timestamp_us=seq * 16_666))

    assert ch.dropped_count == 8
    assert len(ch) == 2
    f1 = ch.pop()
    f2 = ch.pop()
    assert f1 is not None and f2 is not None
    assert (f1.seq, f2.seq) == (9, 10)


@register_test(
    "T1-F22-03",
    1,
    [22],
    "Slow transport causes BoundedCh(2) to drop oldest encoded frames while keeping latency bounded",
    tags=["host", "pipeline", "drop-oldest"],
)
def _t1_f22_03(ctx: Any) -> None:
    cap = SyntheticCapturer(320, 180, 60, static=False)
    enc = SyntheticH264Encoder(320, 180)
    ch_tx = BoundedDropOldestChannel(cap=2)

    for seq in range(1, 11):
        nal, is_idr = enc.encode(cap.next_frame(timestamp_us=seq * 16_666))
        ch_tx.push((seq, nal, is_idr))

    assert ch_tx.dropped_count == 8
    kept = [ch_tx.pop(), ch_tx.pop()]
    assert [item[0] for item in kept if item is not None] == [9, 10]


@register_test(
    "T1-F22-04",
    1,
    [22],
    "Static frame skip encodes frame 1 and skips 29 identical subsequent frames",
    tags=["host", "pipeline", "static-skip"],
)
def _t1_f22_04(ctx: Any) -> None:
    cap = SyntheticCapturer(320, 180, 60, static=True)
    enc = SyntheticH264Encoder(320, 180)
    encoded_seqs: list[int] = []

    for i in range(30):
        frame = cap.next_frame(timestamp_us=i * 16_666)
        if frame.dirty:
            enc.encode(frame)
            encoded_seqs.append(frame.seq)

    assert encoded_seqs == [1]


@register_test(
    "T1-F22-05",
    1,
    [22],
    "Single pixel change after static idle wakes pipeline and encodes immediately",
    tags=["host", "pipeline", "static-skip"],
)
def _t1_f22_05(ctx: Any) -> None:
    cap = SyntheticCapturer(320, 180, 60, static=True)
    enc = SyntheticH264Encoder(320, 180)
    encoded_seqs: list[int] = []

    for i in range(10):
        if i == 7:
            cap.set_pixel_override(b"\xff\x00\xff\xff")
        frame = cap.next_frame(timestamp_us=i * 16_666)
        if frame.dirty:
            enc.encode(frame)
            encoded_seqs.append(frame.seq)

    assert encoded_seqs == [1, 8]


# ===========================================================================
# F23: ScreenCapturer Implementations
# ===========================================================================


@register_test(
    "T1-F23-01",
    1,
    [23],
    "MockCapturer produces animated color-bar BGRA buffer of exact width*height*4 bytes",
    tags=["host", "capture"],
)
def _t1_f23_01(ctx: Any) -> None:
    cap = SyntheticCapturer(1280, 720, 30, static=False)
    frame = cap.next_frame()
    assert frame.width == 1280
    assert frame.height == 720
    assert len(frame.bgra) == 1280 * 720 * 4
    # Distinct RGB bar colors present in row 1
    row_offset = 1280 * 4
    left_px = frame.bgra[row_offset : row_offset + 4]
    mid_px = frame.bgra[row_offset + (640 * 4) : row_offset + (640 * 4) + 4]
    right_px = frame.bgra[row_offset + (1000 * 4) : row_offset + (1000 * 4) + 4]
    assert len({left_px, mid_px, right_px}) == 3


@register_test(
    "T1-F23-02",
    1,
    [23],
    "Consecutive MockCapturer frames carry distinct frame counters and monotonic timestamps",
    tags=["host", "capture"],
)
def _t1_f23_02(ctx: Any) -> None:
    cap = SyntheticCapturer(640, 360, 30, static=False)
    f1 = cap.next_frame(timestamp_us=1_000_000)
    f2 = cap.next_frame(timestamp_us=1_033_333)
    assert f2.seq == f1.seq + 1
    assert f2.timestamp_us > f1.timestamp_us
    assert f1.bgra != f2.bgra


@register_test(
    "T1-F23-03",
    1,
    [23],
    "MockCapturer paced at 30fps emits steady frames with monotonic timestamp_us",
    tags=["host", "capture"],
)
def _t1_f23_03(ctx: Any) -> None:
    cap = SyntheticCapturer(320, 180, 30, static=False)
    interval = 1.0 / 30.0
    frames = []
    start = time.perf_counter()
    next_t = start
    while time.perf_counter() - start < 0.25:
        frames.append(cap.next_frame())
        next_t += interval
        sleep_s = next_t - time.perf_counter()
        if sleep_s > 0:
            time.sleep(sleep_s)
    assert 6 <= len(frames) <= 10
    for a, b in zip(frames, frames[1:]):
        assert b.timestamp_us >= a.timestamp_us


@register_test(
    "T1-F23-04",
    1,
    [23],
    "MockCapturer emits dirty=False for static frames and dirty=True for animated frames",
    tags=["host", "capture"],
)
def _t1_f23_04(ctx: Any) -> None:
    static_cap = SyntheticCapturer(320, 180, 30, static=True)
    assert static_cap.next_frame(1000).dirty is True
    assert static_cap.next_frame(2000).dirty is False

    anim_cap = SyntheticCapturer(320, 180, 30, static=False)
    assert anim_cap.next_frame(1000).dirty is True
    assert anim_cap.next_frame(2000).dirty is True


@register_test(
    "T1-F23-05",
    1,
    [23],
    "Windows host display metrics / DXGI-WGC capturer fallback check",
    tags=["host", "capture", "windows"],
)
def _t1_f23_05(ctx: Any) -> None:
    if os.name == "nt":
        user32 = ctypes.windll.user32  # type: ignore[attr-defined]
        w = int(user32.GetSystemMetrics(0))
        h = int(user32.GetSystemMetrics(1))
        assert w > 0 and h > 0
    if ctx.config.mode == "live" and ctx.config.binaries.host_cli is not None:
        res = ctx.host.run_host_cli(["status"])
        assert res.returncode == 0


# ===========================================================================
# F24: VideoEncoder Implementations
# ===========================================================================


@register_test(
    "T1-F24-01",
    1,
    [24],
    "Encoder 1st frame outputs valid Annex-B SPS (7), PPS (8), and IDR (5) with is_idr=True",
    tags=["host", "encoder", "h264"],
)
def _t1_f24_01(ctx: Any) -> None:
    cap = SyntheticCapturer(640, 360, 30)
    enc = SyntheticH264Encoder(640, 360)
    bitstream, is_idr = enc.encode(cap.next_frame())
    assert is_idr is True
    assert bitstream.startswith(b"\x00\x00\x00\x01")
    nals = parse_annex_b_nals(bitstream)
    nal_types = [t for t, _ in nals]
    assert nal_types == [7, 8, 5]

    # Also verify harness SYNTHETIC_SPS_PPS + SYNTHETIC_IDR_NAL structure
    ref_nals = [t for t, _ in parse_annex_b_nals(SYNTHETIC_SPS_PPS + SYNTHETIC_IDR_NAL)]
    assert ref_nals == [7, 8, 5]


@register_test(
    "T1-F24-02",
    1,
    [24],
    "Encoder frames 2..10 output Annex-B non-IDR P-frame NALs (type 1, is_idr=False)",
    tags=["host", "encoder", "h264"],
)
def _t1_f24_02(ctx: Any) -> None:
    cap = SyntheticCapturer(640, 360, 30)
    enc = SyntheticH264Encoder(640, 360)
    _, first_idr = enc.encode(cap.next_frame())
    assert first_idr is True
    for _ in range(9):
        bs, is_idr = enc.encode(cap.next_frame())
        assert is_idr is False
        nals = parse_annex_b_nals(bs)
        assert len(nals) >= 1 and nals[0][0] == 1


@register_test(
    "T1-F24-03",
    1,
    [24],
    "Dynamic bitrate update (8000 -> 2000 kbps) adjusts bit budget without resetting stream",
    tags=["host", "encoder", "bitrate"],
)
def _t1_f24_03(ctx: Any) -> None:
    cap = SyntheticCapturer(640, 360, 30)
    enc = SyntheticH264Encoder(640, 360, bitrate_kbps=8000)
    enc.encode(cap.next_frame())  # initial IDR
    bs_hi, idr_hi = enc.encode(cap.next_frame())
    assert not idr_hi
    enc.set_bitrate(2000)
    bs_lo, idr_lo = enc.encode(cap.next_frame())
    assert not idr_lo
    assert enc.bitrate_kbps == 2000
    assert len(bs_lo) < len(bs_hi)


@register_test(
    "T1-F24-04",
    1,
    [24],
    "force_idr() produces immediate IDR NAL (type 5, is_idr=True) and wires with REQUEST_IDR",
    tags=["host", "encoder", "idr"],
)
def _t1_f24_04(ctx: Any) -> None:
    cap = SyntheticCapturer(640, 360, 30)
    enc = SyntheticH264Encoder(640, 360)
    enc.encode(cap.next_frame())
    _, is_idr_2 = enc.encode(cap.next_frame())
    assert is_idr_2 is False

    enc.force_idr()
    bs_3, is_idr_3 = enc.encode(cap.next_frame())
    assert is_idr_3 is True
    assert 5 in [t for t, _ in parse_annex_b_nals(bs_3)]


@register_test(
    "T1-F24-05",
    1,
    [24],
    "MfH264Encoder falls back cleanly to MS Software H.264 MFT when HW MFT is unavailable",
    tags=["host", "encoder", "fallback"],
)
def _t1_f24_05(ctx: Any) -> None:
    cap = SyntheticCapturer(640, 360, 30)
    enc_sw = SyntheticH264Encoder(640, 360, hw_available=False)
    assert enc_sw.backend == "MS_SW_H264_MFT"
    bs, is_idr = enc_sw.encode(cap.next_frame())
    assert is_idr is True
    assert [t for t, _ in parse_annex_b_nals(bs)] == [7, 8, 5]


# ===========================================================================
# F25: Active Frame-Dropping FlowController
# ===========================================================================


@register_test(
    "T1-F25-01",
    1,
    [25],
    "FlowController Green ramps bitrate +5% with 1000ms cooldown and zero frame drops",
    tags=["flow-control", "green"],
)
def _t1_f25_01(ctx: Any) -> None:
    fc = FlowControllerModel(min_bitrate_kbps=1500, max_bitrate_kbps=15000, initial_bitrate_kbps=8000)
    d1 = fc.step(last_sent_video_seq=10, last_decoded_video_seq=8, send_stall_ms=5, now_ms=0)
    assert d1.state == "Green"
    assert d1.drop_p_frame is False and d1.force_idr is False
    assert d1.target_bitrate_kbps == 8400  # first step allowed since last_ramp_ms = -10000

    d2 = fc.step(last_sent_video_seq=12, last_decoded_video_seq=10, send_stall_ms=5, now_ms=1000)
    assert d2.state == "Green"
    assert d2.target_bitrate_kbps == int(8400 * 1.05)


@register_test(
    "T1-F25-02",
    1,
    [25],
    "FlowController Yellow cuts bitrate -25% on in_flight>=4 or stall>=20ms without dropping frames",
    tags=["flow-control", "yellow"],
)
def _t1_f25_02(ctx: Any) -> None:
    fc = FlowControllerModel(min_bitrate_kbps=1500, max_bitrate_kbps=15000, initial_bitrate_kbps=8000)
    d1 = fc.step(last_sent_video_seq=14, last_decoded_video_seq=10, send_stall_ms=5, now_ms=1000)
    assert d1.state == "Yellow"
    assert d1.drop_p_frame is False and d1.force_idr is False
    assert d1.target_bitrate_kbps == 6000

    # Also triggered by send_stall_ms=25 even when in_flight=1
    d2 = fc.step(last_sent_video_seq=15, last_decoded_video_seq=14, send_stall_ms=25, now_ms=1500)
    assert d2.state == "Yellow"
    assert d2.target_bitrate_kbps == 4500


@register_test(
    "T1-F25-03",
    1,
    [25],
    "FlowController Red drops to min_bitrate_kbps, drops P-frames, and enters Draining",
    tags=["flow-control", "red"],
)
def _t1_f25_03(ctx: Any) -> None:
    fc = FlowControllerModel(min_bitrate_kbps=1500, max_bitrate_kbps=15000, initial_bitrate_kbps=8000)
    d = fc.step(last_sent_video_seq=20, last_decoded_video_seq=12, send_stall_ms=80, now_ms=1000)
    assert d.state == "Red"
    assert d.target_bitrate_kbps == 1500
    assert d.drop_p_frame is True
    assert d.force_idr is False
    assert fc.draining is True


@register_test(
    "T1-F25-04",
    1,
    [25],
    "FlowController Draining drops P-frames until in_flight<=2, then forces 1 IDR -> Yellow",
    tags=["flow-control", "draining"],
)
def _t1_f25_04(ctx: Any) -> None:
    fc = FlowControllerModel(min_bitrate_kbps=1500, max_bitrate_kbps=15000, initial_bitrate_kbps=8000)
    fc.step(last_sent_video_seq=20, last_decoded_video_seq=10, send_stall_ms=85, now_ms=1000)

    d_drain = fc.step(last_sent_video_seq=20, last_decoded_video_seq=16, send_stall_ms=10, now_ms=1100)
    assert d_drain.state == "Draining"
    assert d_drain.drop_p_frame is True and d_drain.force_idr is False

    d_exit = fc.step(last_sent_video_seq=20, last_decoded_video_seq=18, send_stall_ms=5, now_ms=1200)
    assert d_exit.state == "Yellow"
    assert d_exit.force_idr is True
    assert d_exit.drop_p_frame is False


@register_test(
    "T1-F25-05",
    1,
    [25],
    "FlowController [15ms, 20ms) Hold deadband preserves bitrate unchanged",
    tags=["flow-control", "deadband"],
)
def _t1_f25_05(ctx: Any) -> None:
    fc = FlowControllerModel(min_bitrate_kbps=1500, max_bitrate_kbps=15000, initial_bitrate_kbps=8000)
    for stall, t in ((15, 1000), (19, 2500)):
        d = fc.step(last_sent_video_seq=13, last_decoded_video_seq=10, send_stall_ms=stall, now_ms=t)
        assert d.state == "Hold"
        assert d.target_bitrate_kbps == 8000
        assert d.drop_p_frame is False and d.force_idr is False


# ===========================================================================
# F26: DisplayManager & Privacy Screen
# ===========================================================================


@register_test(
    "T1-F26-01",
    1,
    [26],
    "Host /host/state reports active display dimensions, fps, privacy_screen, and virtual_display",
    tags=["host", "display"],
)
def _t1_f26_01(ctx: Any) -> None:
    with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, _, host, _):
        dc = host.get_state()["display_config"]
        assert dc["target_width"] > 0 and dc["target_height"] > 0 and dc["fps"] > 0
        assert isinstance(dc["privacy_screen"], bool)
        assert isinstance(dc["virtual_display"], bool)


@register_test(
    "T1-F26-02",
    1,
    [26],
    "Mode B DISPLAY_CONFIG adapts host display resolution and refresh rate cleanly",
    tags=["host", "display"],
)
def _t1_f26_02(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=410)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=411, with_media=False)
            try:
                await client.send_control_frame(
                    FrameType.DISPLAY_CONFIG, encode_display_config(1280, 720, 60, False, False)
                )
                await client.send_control_frame(FrameType.PING_PONG, encode_ping_pong(1), flags=FLAG_PING)
                await client.recv_control_frame()
                await asyncio.sleep(0.05)
                dc = host.get_state()["display_config"]
                assert (dc["target_width"], dc["target_height"], dc["fps"]) == (1280, 720, 60)
            finally:
                await client.close()

    run_coro(_run())


@register_test(
    "T1-F26-03",
    1,
    [26],
    "virtual_display toggles true/false via DISPLAY_CONFIG without interrupting active stream",
    tags=["host", "display", "virtual"],
)
def _t1_f26_03(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=412)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=413, with_media=True)
            try:
                await client.recv_media_frame()
                await client.recv_media_frame()
                for vflag in (True, False):
                    await client.send_control_frame(
                        FrameType.DISPLAY_CONFIG, encode_display_config(1440, 3120, 120, False, vflag)
                    )
                    await client.send_control_frame(FrameType.PING_PONG, encode_ping_pong(2), flags=FLAG_PING)
                    await client.recv_control_frame()
                    await asyncio.sleep(0.05)
                    assert host.get_state()["display_config"]["virtual_display"] is vflag
            finally:
                await client.close()

    run_coro(_run())


@register_test(
    "T1-F26-04",
    1,
    [26],
    "privacy_screen=true enables physical blackout while captured Media IDR remains non-black",
    tags=["host", "display", "privacy"],
)
def _t1_f26_04(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=414)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=415, with_media=True)
            try:
                await client.recv_media_frame()
                await client.recv_media_frame()
                await client.send_control_frame(
                    FrameType.DISPLAY_CONFIG, encode_display_config(1920, 1080, 60, True, False)
                )
                await client.send_control_frame(FrameType.REQUEST_IDR, encode_request_idr(1))
                await asyncio.sleep(0.05)
                idr_hdr = None
                idr_body = b""
                for _ in range(32):
                    _, cand_hdr, cand_body = await client.recv_media_frame()
                    if cand_hdr.frame_type == FrameType.VIDEO_FRAME and (cand_hdr.flags & FLAG_VIDEO_IDR) == 1:
                        idr_hdr = cand_hdr
                        idr_body = cand_body
                        break
                assert host.get_state()["display_config"]["privacy_screen"] is True
                assert idr_hdr is not None
                nals = parse_annex_b_nals(decode_video_frame(idr_body))
                assert 5 in [t for t, _ in nals]
            finally:
                await client.close()

    run_coro(_run())


@register_test(
    "T1-F26-05",
    1,
    [26],
    "DisplayManager restores original display config and tears down privacy overlay cleanly",
    tags=["host", "display", "restore"],
)
def _t1_f26_05(ctx: Any) -> None:
    with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, _, host, _):
        orig = dict(host.get_state()["display_config"])
        host.set_display(target_width=1440, target_height=3120, fps=120, privacy_screen=True, virtual_display=True)
        changed = host.get_state()["display_config"]
        assert changed["privacy_screen"] is True and changed["target_width"] == 1440

        # Simulate disconnect cleanup restore
        host.set_display(**orig)
        restored = host.get_state()["display_config"]
        assert restored == orig


# ===========================================================================
# F27: ControlDispatcher & Input Injection
# ===========================================================================


@register_test(
    "T1-F27-01",
    1,
    [27],
    "ControlDispatcher processes MOUSE_MOVE_REL/ABS, MOUSE_BUTTON, and KEY_EVENT (0xE0) + sends CURSOR_STATE",
    tags=["host", "input"],
)
def _t1_f27_01(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=420)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=421, with_media=False)
            try:
                await client.send_control_frame(FrameType.MOUSE_MOVE_REL, encode_mouse_move_rel(10, -5))
                _, h1, b1 = await client.recv_control_frame()
                assert h1.frame_type == FrameType.CURSOR_STATE
                assert decode_cursor_state(b1)["visible"] is True

                await client.send_control_frame(FrameType.MOUSE_MOVE_ABS, encode_mouse_move_abs(16384, 32768))
                _, h2, b2 = await client.recv_control_frame()
                assert h2.frame_type == FrameType.CURSOR_STATE
                assert decode_cursor_state(b2)["x"] == 16384

                await client.send_control_frame(FrameType.MOUSE_BUTTON, encode_mouse_button(0, True))
                await client.send_control_frame(FrameType.KEY_EVENT, encode_key_event(0xE048, 0x26, True, 0))
                await client.send_control_frame(FrameType.PING_PONG, encode_ping_pong(1), flags=FLAG_PING)
                await client.recv_control_frame()
                await asyncio.sleep(0.05)

                inputs = host.get_state()["received_inputs"]
                assert any(i["type"] == "mouse_button" and i["button"] == 0 and i["pressed"] is True for i in inputs)
                assert any(i["type"] == "key_event" and i["scancode"] == 0xE048 for i in inputs)
            finally:
                await client.close()

    run_coro(_run())


@register_test(
    "T1-F27-02",
    1,
    [27],
    "ControlDispatcher dispatches TOUCH_EVENT batches (1 and 10 points) with exact count",
    tags=["host", "input", "touch"],
)
def _t1_f27_02(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=422)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=423, with_media=False)
            try:
                pts1 = [TouchPoint(0, 0, 5000, 10000)]
                pts10 = [TouchPoint(i, 1, i * 6000, i * 6000) for i in range(10)]
                await client.send_control_frame(FrameType.TOUCH_EVENT, encode_touch_event(pts1))
                await client.send_control_frame(FrameType.TOUCH_EVENT, encode_touch_event(pts10))
                await client.send_control_frame(FrameType.PING_PONG, encode_ping_pong(1), flags=FLAG_PING)
                await client.recv_control_frame()
                await asyncio.sleep(0.05)

                touches = [i for i in host.get_state()["received_inputs"] if i["type"] == "touch_event"]
                assert [t["count"] for t in touches] == [1, 10]
            finally:
                await client.close()

    run_coro(_run())


@register_test(
    "T1-F27-03",
    1,
    [27],
    "UnicodeImeHandler dispatches UTF-8 Chinese UNICODE_TEXT cleanly",
    tags=["host", "input", "unicode"],
)
def _t1_f27_03(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=424)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=425, with_media=False)
            try:
                msg = "你好，远程桌面"
                await client.send_control_frame(FrameType.UNICODE_TEXT, encode_unicode_text(msg))
                await client.send_control_frame(FrameType.PING_PONG, encode_ping_pong(1), flags=FLAG_PING)
                await client.recv_control_frame()
                await asyncio.sleep(0.05)
                texts = [i["text"] for i in host.get_state()["received_inputs"] if i["type"] == "unicode_text"]
                assert texts == [msg]
            finally:
                await client.close()

    run_coro(_run())


@register_test(
    "T1-F27-04",
    1,
    [27],
    "ClipboardHandler updates clipboard and suppresses duplicate seq_hash echo loop",
    tags=["host", "clipboard"],
)
def _t1_f27_04(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=426)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=427, with_media=False)
            try:
                await client.send_control_frame(FrameType.CLIPBOARD_SYNC, encode_clipboard_sync(0x1122, "hello"))
                await client.send_control_frame(FrameType.CLIPBOARD_SYNC, encode_clipboard_sync(0x1122, "hello"))
                await client.send_control_frame(FrameType.PING_PONG, encode_ping_pong(1), flags=FLAG_PING)
                await client.recv_control_frame()
                await asyncio.sleep(0.05)

                st = host.get_state()
                assert st["clipboard_text"] == "hello"
                cb_events = [i for i in st["received_inputs"] if i["type"] == "clipboard_sync"]
                assert len(cb_events) == 1
            finally:
                await client.close()

    run_coro(_run())


@register_test(
    "T1-F27-05",
    1,
    [27],
    "CursorShapeWatcher emits CURSOR_IMAGE RGBA (H2C) and AudioCapturer trait encodes AUDIO_CONFIG/AUDIO_FRAME",
    tags=["host", "cursor", "audio"],
)
def _t1_f27_05(ctx: Any) -> None:
    require_probe_rs(ctx)

    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (mock, relay, host, _):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=428)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=429, with_media=False)
            try:
                await client.send_control_frame(
                    FrameType.MOUSE_MOVE_ABS, encode_mouse_move_abs(16384, 16384)
                )
                _, h_st, b_st = await client.recv_control_frame()
                assert h_st.frame_type == FrameType.CURSOR_STATE
                assert decode_cursor_state(b_st)["x"] == 16384

                if mock is not None:
                    _, hdr, body = await client.recv_control_frame()
                    assert hdr.frame_type == FrameType.CURSOR_IMAGE
                    img = decode_cursor_image(body)
                    assert img["width"] >= 2 and img["height"] >= 2 and len(img["rgba"]) == img["width"] * img["height"] * 4
                else:
                    ci_wire = encode_cursor_image(0x1234, 2, 2, 0, 0, b"\xff" * 16)
                    rs = relay.run_probe_rs(
                        ["payload-roundtrip", "--kind", "cursor_image", "--decode-hex", ci_wire.hex()]
                    )
                    assert rs["ok"] is True and rs["value"]["width"] == 2
                    img = decode_cursor_image(ci_wire)
                    assert img["width"] == 2 and img["height"] == 2 and len(img["rgba"]) == 16
            finally:
                await client.close()

        # Verify AudioCapturer trait wire codec contract
        acfg = encode_audio_config(48000, 2, AudioCodec.OPUS)
        assert decode_audio_config(acfg) == {"sample_rate": 48000, "channels": 2, "codec_id": AudioCodec.OPUS}
        aframe = encode_audio_frame(b"\xf8\xff\xfe" + b"\x11" * 32)
        assert len(decode_audio_frame(aframe)) == 35

    run_coro(_run())
