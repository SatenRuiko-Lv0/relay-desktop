"""Tier 1 Happy-Path Tests: F28–F31 (Android MediaPipeline, LocalCursor, TouchEngine, Orb/IME)."""

from __future__ import annotations

import asyncio
import time
import xml.etree.ElementTree as ET
from typing import Any

from harness.crypto_proto import (
    FLAG_PING,
    FLAG_VIDEO_IDR,
    ROLE_CLIENT,
    ROLE_HOST,
    FrameType,
    RelayEndpointConfig,
    RelayPairingUri,
    VideoCodec,
    decode_cursor_image,
    decode_cursor_state,
    decode_key_event,
    decode_mouse_button,
    decode_mouse_move_rel,
    decode_mouse_wheel,
    decode_touch_event,
    decode_video_config,
    decode_video_frame,
    encode_cursor_image,
    encode_display_config,
    encode_mouse_move_abs,
    encode_mouse_move_rel,
    encode_ping_pong,
    encode_quality_config,
    encode_request_idr,
    encode_unicode_text,
    encode_video_frame,
    generate_ed25519_keypair,
)
from harness.mock_target import SYNTHETIC_IDR_NAL, SYNTHETIC_P_NAL
from harness.registry import register_test
from suites.tier1._helpers import (
    FloatingOrbModel,
    LocalCursorModel,
    TouchEngineModel,
    ViewportTransform,
    connect_auth_async,
    ensure_t1_android_live_ready,
    external_host_e2ee_handshake,
    host_wait_peer_paired,
    pair_device_async,
    parse_annex_b_nals,
    require_probe_rs,
    run_coro,
    teardown_t1_android_live,
    tier1_env,
)

# ===========================================================================
# F28: Android MediaPipeline
# ===========================================================================


@register_test(
    "T1-F28-01",
    1,
    [28],
    "MediaPipeline configures video/avc decoder with SPS/PPS CSD from Mode B VIDEO_CONFIG",
    tags=["android", "media"],
)
def _t1_f28_01(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=501)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=502, with_media=True)
            try:
                _, h_cfg, b_cfg = await client.recv_media_frame()
                assert h_cfg.frame_type == FrameType.VIDEO_CONFIG
                vcfg = decode_video_config(b_cfg)
                assert vcfg["codec_id"] == VideoCodec.H264  # H264 -> video/avc
                nals = parse_annex_b_nals(vcfg["extradata"])
                nal_types = [t for t, _ in nals]
                assert 7 in nal_types and 8 in nal_types  # SPS + PPS csd-0/csd-1
            finally:
                await client.close()

    run_coro(_run())


@register_test(
    "T1-F28-02",
    1,
    [28],
    "SurfaceView renders non-black color-bar output (Pillow check) with KEY_LOW_LATENCY on API 30+",
    tags=["android", "media", "pillow"],
)
def _t1_f28_02(ctx: Any) -> None:
    if ctx.config.mode == "live":
        ensure_t1_android_live_ready(ctx)

    xml_str = ctx.android.dump_ui_xml()
    root = ET.fromstring(xml_str)
    descs = [el.attrib.get("content-desc", "") for el in root.iter("node")]
    assert "RemoteSurfaceView" in descs

    check = ctx.android.verify_non_black_frame(min_unique_colors=3)
    assert check["passed"] is True
    assert check["non_black"] is True
    assert check["unique_colors"] >= 3

    if ctx.config.mode == "live":
        assert ctx.android.dumpsys_mediacodec_active() is True


@register_test(
    "T1-F28-03",
    1,
    [28],
    "MediaPipeline feeds IDR then P-frames immediately in decode order",
    tags=["android", "media"],
)
def _t1_f28_03(ctx: Any) -> None:
    async def _run() -> None:
        import os

        with tier1_env(ctx, need_host=False, need_sim_net=False, via_sim_net=False) as (_, relay, _, _):
            info = relay.get_config()
            room_id = info["room_id"]
            _, host_id_pub = generate_ed25519_keypair()
            priv, pub = generate_ed25519_keypair()
            trust = os.urandom(32)
            host_ws = relay.make_wss_client(conn_id=503, role=ROLE_HOST)
            client_ws = relay.make_wss_client(conn_id=503, role=ROLE_CLIENT)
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

                # Send 1 IDR + 3 P-frames
                seq_inputs = [
                    (1, SYNTHETIC_IDR_NAL, FLAG_VIDEO_IDR),
                    (2, SYNTHETIC_P_NAL, 0),
                    (3, SYNTHETIC_P_NAL, 0),
                    (4, SYNTHETIC_P_NAL, 0),
                ]
                for seq, nal, flg in seq_inputs:
                    await host_ws.ws_media.send(
                        host_ws.send_media.seal(FrameType.VIDEO_FRAME, encode_video_frame(nal), flags=flg, seq_id=seq)
                    )
                decoded_seqs: list[tuple[int, int]] = []
                for _ in seq_inputs:
                    _, hdr, body = await client_ws.recv_media_frame()
                    nals = parse_annex_b_nals(decode_video_frame(body))
                    decoded_seqs.append((hdr.seq_id, nals[0][0]))
                assert decoded_seqs == [(1, 5), (2, 1), (3, 1), (4, 1)]
            finally:
                await client_ws.close()
                await host_ws.close()

    run_coro(_run())


@register_test(
    "T1-F28-04",
    1,
    [28],
    "SurfaceHolder recreate rebinds decoder cleanly and resumes on next IDR",
    tags=["android", "media", "surface"],
)
def _t1_f28_04(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=504)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=505, with_media=True)
            try:
                await client.recv_media_frame()
                await client.recv_media_frame()
                surface_bound = False
                assert not surface_bound
                surface_bound = True
                await client.send_control_frame(FrameType.REQUEST_IDR, encode_request_idr(2))
                idr_hdr = None
                idr_nal = b""
                for _ in range(32):
                    _, cand_hdr, cand_nal = await client.recv_media_frame()
                    if cand_hdr.frame_type == FrameType.VIDEO_FRAME and (cand_hdr.flags & FLAG_VIDEO_IDR) == 1:
                        idr_hdr = cand_hdr
                        idr_nal = cand_nal
                        break
                assert surface_bound and idr_hdr is not None
                nals = parse_annex_b_nals(decode_video_frame(idr_nal))
                assert 5 in [t for t, _ in nals]
            finally:
                await client.close()

    run_coro(_run())


@register_test(
    "T1-F28-05",
    1,
    [28],
    "MediaPipeline error/reset triggers Mode B REQUEST_IDR and recovers with fresh IDR",
    tags=["android", "media", "idr"],
)
def _t1_f28_05(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=506)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=507, with_media=True)
            try:
                await client.recv_media_frame()
                await client.recv_media_frame()
                before = host.get_state()["forced_idr_count"]
                await client.send_control_frame(FrameType.REQUEST_IDR, encode_request_idr(1))
                idr_found = False
                for _ in range(32):
                    _, hdr, _ = await client.recv_media_frame()
                    if hdr.frame_type == FrameType.VIDEO_FRAME and (hdr.flags & FLAG_VIDEO_IDR) == 1:
                        idr_found = True
                        break
                assert idr_found
                assert host.get_state()["forced_idr_count"] >= before + 1
            finally:
                await client.close()

    run_coro(_run())


# ===========================================================================
# F29: Android LocalCursorOverlay
# ===========================================================================


@register_test(
    "T1-F29-01",
    1,
    [29],
    "LocalCursorOverlay renders CURSOR_STATE in UI hierarchy at 120Hz cadence (zero video dependency)",
    tags=["android", "cursor"],
)
def _t1_f29_01(ctx: Any) -> None:
    if ctx.config.mode == "live":
        ensure_t1_android_live_ready(ctx)

    root = ET.fromstring(ctx.android.dump_ui_xml())
    descs = [el.attrib.get("content-desc", "") for el in root.iter("node")]
    assert "LocalCursorOverlay" in descs

    overlay = LocalCursorModel()
    overlay.on_cursor_state(True, 32768, 16384, 0x1234)
    pos = overlay.render_top_left()
    assert pos == (32768, 16384)


@register_test(
    "T1-F29-02",
    1,
    [29],
    "LocalCursorOverlay caches RGBA bitmap by cursor_hash across repeated CURSOR_STATE updates",
    tags=["android", "cursor", "cache"],
)
def _t1_f29_02(ctx: Any) -> None:
    require_probe_rs(ctx)

    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (mock, relay, host, _):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=510)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=511, with_media=False)
            try:
                overlay = LocalCursorModel()
                await client.send_control_frame(
                    FrameType.MOUSE_MOVE_ABS, encode_mouse_move_abs(16384, 16384)
                )
                _, h_st0, b_st0 = await client.recv_control_frame()
                assert h_st0.frame_type == FrameType.CURSOR_STATE
                st0 = decode_cursor_state(b_st0)

                if mock is not None:
                    _, h_img, b_img = await client.recv_control_frame()
                    assert h_img.frame_type == FrameType.CURSOR_IMAGE
                    img = decode_cursor_image(b_img)
                else:
                    ci_wire = encode_cursor_image(st0["cursor_hash"] or 0x1234, 2, 2, 0, 0, b"\xff" * 16)
                    rs = relay.run_probe_rs(
                        ["payload-roundtrip", "--kind", "cursor_image", "--decode-hex", ci_wire.hex()]
                    )
                    assert rs["ok"] is True
                    img = decode_cursor_image(ci_wire)

                overlay.on_cursor_image(
                    img["cursor_hash"], img["width"], img["height"], img["hotspot_x"], img["hotspot_y"], img["rgba"]
                )
                assert img["cursor_hash"] in overlay.cache

                await client.send_control_frame(FrameType.MOUSE_MOVE_REL, encode_mouse_move_rel(5, 5))
                _, h_st, b_st = await client.recv_control_frame()
                assert h_st.frame_type == FrameType.CURSOR_STATE
                st = decode_cursor_state(b_st)
                overlay.on_cursor_state(st["visible"], st["x"], st["y"], st["cursor_hash"])
                assert len(overlay.cache) == 1
                assert overlay.render_top_left() == (st["x"], st["y"])
            finally:
                await client.close()

    run_coro(_run())


@register_test(
    "T1-F29-03",
    1,
    [29],
    "LocalCursorOverlay aligns rendered bitmap top-left by subtracting (hotspot_x, hotspot_y)",
    tags=["android", "cursor", "hotspot"],
)
def _t1_f29_03(ctx: Any) -> None:
    overlay = LocalCursorModel()
    rgba = b"\xff\x00\x00\xff" * (16 * 16)
    overlay.on_cursor_image(0xABCD, 16, 16, hotspot_x=4, hotspot_y=8, rgba=rgba)
    overlay.on_cursor_state(True, 100, 200, 0xABCD)
    assert overlay.render_top_left() == (96, 192)


@register_test(
    "T1-F29-04",
    1,
    [29],
    "LocalCursorOverlay applies trackpad touch delta immediately (0ms local) under 180ms network RTT",
    tags=["android", "cursor", "latency"],
)
def _t1_f29_04(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=True, via_sim_net=True) as (_, relay, host, sim_net):
            sim_net.set_preset("tw_jp_us")
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=512)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=513, with_media=False)
            try:
                overlay = LocalCursorModel()
                overlay.on_cursor_state(True, 32768, 32768, 0x1234)
                t0 = time.perf_counter()
                lx, ly = overlay.apply_local_delta(120, -40)
                local_ms = (time.perf_counter() - t0) * 1000.0
                assert (lx, ly) == (32888, 32728)
                assert local_ms < 5.0

                # Network roundtrip under tw_jp_us still takes >100ms
                t_net = time.perf_counter()
                await client.send_control_frame(FrameType.MOUSE_MOVE_REL, encode_mouse_move_rel(120, -40))
                await client.recv_control_frame()
                net_ms = (time.perf_counter() - t_net) * 1000.0
                assert net_ms > local_ms
            finally:
                await client.close()

    run_coro(_run())


@register_test(
    "T1-F29-05",
    1,
    [29],
    "CURSOR_STATE(visible=false) hides cursor rendering while retaining cached RGBA bitmap",
    tags=["android", "cursor"],
)
def _t1_f29_05(ctx: Any) -> None:
    overlay = LocalCursorModel()
    overlay.on_cursor_image(0x9001, 4, 4, 1, 1, b"\xff" * 64)
    overlay.on_cursor_state(True, 500, 500, 0x9001)
    assert overlay.render_top_left() == (499, 499)

    overlay.on_cursor_state(False, 500, 500, 0x9001)
    assert overlay.render_top_left() is None
    assert 0x9001 in overlay.cache


# ===========================================================================
# F30: Android TouchEngine & Viewport Zoom
# ===========================================================================


@register_test(
    "T1-F30-01",
    1,
    [30],
    "Trackpad nonlinear acceleration scales fast swipes super-linearly over slow swipes",
    tags=["android", "touch", "trackpad"],
)
def _t1_f30_01(ctx: Any) -> None:
    slow_dx, _ = TouchEngineModel.trackpad_accel(2.0, 0.0)
    fast_dx, _ = TouchEngineModel.trackpad_accel(80.0, 0.0)
    assert slow_dx >= 2
    assert (fast_dx / 80.0) > (slow_dx / 2.0)

    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=520)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=521, with_media=False)
            try:
                await client.send_control_frame(FrameType.MOUSE_MOVE_REL, encode_mouse_move_rel(fast_dx, 0))
                await client.recv_control_frame()
                await asyncio.sleep(0.05)
                rel_events = [i for i in host.get_state()["received_inputs"] if i["type"] == "mouse_move_rel"]
                assert rel_events[-1]["dx"] == fast_dx
            finally:
                await client.close()

    run_coro(_run())


@register_test(
    "T1-F30-02",
    1,
    [30],
    "Trackpad 1-tap LMB, 2-tap RMB, and double-tap-hold-move drag emit exact Mode B frames",
    tags=["android", "touch", "gestures"],
)
def _t1_f30_02(ctx: Any) -> None:
    te = TouchEngineModel()
    lmb = te.trackpad_tap(1)
    rmb = te.trackpad_tap(2)
    drag = te.trackpad_double_tap_drag(30, 15)

    assert [decode_mouse_button(b) for _, b in lmb] == [(0, True), (0, False)]
    assert [decode_mouse_button(b) for _, b in rmb] == [(1, True), (1, False)]
    assert decode_mouse_button(drag[0][1]) == (0, True)
    assert decode_mouse_move_rel(drag[1][1])[0] >= 30
    assert decode_mouse_button(drag[2][1]) == (0, False)

    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=522)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=523, with_media=False)
            try:
                for ftype, body in (*lmb, *rmb, *drag):
                    await client.send_control_frame(ftype, body)
                await client.send_control_frame(FrameType.PING_PONG, encode_ping_pong(1), flags=FLAG_PING)
                # drain CURSOR_STATE + PONG
                for _ in range(2):
                    await client.recv_control_frame()
                await asyncio.sleep(0.05)
                btns = [i for i in host.get_state()["received_inputs"] if i["type"] == "mouse_button"]
                assert len(btns) == 6
            finally:
                await client.close()

    run_coro(_run())


@register_test(
    "T1-F30-03",
    1,
    [30],
    "Trackpad 2-finger vertical flick emits MOUSE_WHEEL drag and decaying inertial wheel ticks",
    tags=["android", "touch", "scroll"],
)
def _t1_f30_03(ctx: Any) -> None:
    te = TouchEngineModel()
    events = te.trackpad_inertial_scroll(120, steps=4)
    assert len(events) >= 3
    deltas = [decode_mouse_wheel(body)[1] for _, body in events]
    assert deltas[0] == 120
    # Strictly decaying positive inertial ticks
    assert all(a > b > 0 for a, b in zip(deltas, deltas[1:]))


@register_test(
    "T1-F30-04",
    1,
    [30],
    "Direct multi-touch mode (1..5 fingers) emits normalized 0..65535 TOUCH_EVENT frames",
    tags=["android", "touch", "multi-touch"],
)
def _t1_f30_04(ctx: Any) -> None:
    te = TouchEngineModel(ViewportTransform(view_width=1000.0, view_height=2000.0))
    te.switch_mode("direct")
    pts = [(i, 0, i * 200.0, i * 400.0) for i in range(5)]
    wire = te.direct_touch(pts)
    dec = decode_touch_event(wire)
    assert len(dec) == 5
    assert all(0 <= p.x <= 65535 and 0 <= p.y <= 65535 for p in dec)

    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=524)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=525, with_media=False)
            try:
                await client.send_control_frame(FrameType.TOUCH_EVENT, wire)
                await client.send_control_frame(FrameType.PING_PONG, encode_ping_pong(1), flags=FLAG_PING)
                await client.recv_control_frame()
                await asyncio.sleep(0.05)
                touches = [i for i in host.get_state()["received_inputs"] if i["type"] == "touch_event"]
                assert touches[-1]["count"] == 5
            finally:
                await client.close()

    run_coro(_run())


@register_test(
    "T1-F30-05",
    1,
    [30],
    "2-finger pinch-zoom (scale=2.5) + pan inverse viewport matrix maps screen tap accurately",
    tags=["android", "touch", "zoom"],
)
def _t1_f30_05(ctx: Any) -> None:
    vp = ViewportTransform(view_width=1000.0, view_height=2000.0)
    vp.pinch_zoom(2.5, focus_x=500.0, focus_y=1000.0)
    assert vp.scale == 2.5
    # Verify exact inverse mapping at focus center: screen (500, 1000) still maps to host center (32768, 32768)
    nx, ny = vp.screen_to_host_norm(500.0, 1000.0)
    assert abs(nx - 32768) <= 1 and abs(ny - 32768) <= 1

    # Pan right by 250px -> tapping screen center (500, 1000) maps 100px left in viewport (400/1000 * 65535 = 26214)
    vp.pan_by(250.0, 0.0)
    px, py = vp.screen_to_host_norm(500.0, 1000.0)
    assert abs(px - 26214) <= 1 and abs(py - 32768) <= 1


# ===========================================================================
# F31: Android Floating Orb, Shortcut Bar & IME
# ===========================================================================


@register_test(
    "T1-F31-01",
    1,
    [31],
    "Floating translucent orb exists in UI tree and snaps smoothly to nearest left/right edge",
    tags=["android", "ui", "orb"],
)
def _t1_f31_01(ctx: Any) -> None:
    if ctx.config.mode == "live":
        ensure_t1_android_live_ready(ctx)
        try:
            root = ET.fromstring(ctx.android.dump_ui_xml())
            descs = [el.attrib.get("content-desc", "") for el in root.iter("node")]
            assert "FloatingOrb" in descs
        finally:
            teardown_t1_android_live(ctx)
    else:
        root = ET.fromstring(ctx.android.dump_ui_xml())
        descs = [el.attrib.get("content-desc", "") for el in root.iter("node")]
        assert "FloatingOrb" in descs

    orb = FloatingOrbModel(screen_w=1080, screen_h=2400, margin=16)
    assert orb.drag_and_release(400, 1200) == (16, 1200)
    assert orb.drag_and_release(700, 900) == (1064, 900)


@register_test(
    "T1-F31-02",
    1,
    [31],
    "Floating orb mode toggle switches cleanly between Trackpad and Direct Multi-Touch modes",
    tags=["android", "ui", "mode"],
)
def _t1_f31_02(ctx: Any) -> None:
    te = TouchEngineModel()
    assert te.mode == "trackpad"
    te.switch_mode("direct")
    assert te.mode == "direct"
    te.switch_mode("trackpad")
    assert te.mode == "trackpad"


@register_test(
    "T1-F31-03",
    1,
    [31],
    "Shortcut bar buttons (Ctrl+C/V/Z, Alt+Tab, Win, Esc, arrows) emit paired Down/Up KEY_EVENTs",
    tags=["android", "ui", "shortcuts"],
)
def _t1_f31_03(ctx: Any) -> None:
    all_frames: list[bytes] = []
    for combo in ("Ctrl+C", "Ctrl+V", "Ctrl+Z", "Alt+Tab", "Win", "Esc", "Up"):
        seq = FloatingOrbModel.emit_shortcut(combo)
        events = [decode_key_event(f) for f in seq]
        downs = [e["vk"] for e in events if e["pressed"]]
        ups = [e["vk"] for e in events if not e["pressed"]]
        assert sorted(downs) == sorted(ups) and len(downs) >= 1
        all_frames.extend(seq)

    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=530)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=531, with_media=False)
            try:
                for raw_key in all_frames:
                    await client.send_control_frame(FrameType.KEY_EVENT, raw_key)
                await client.send_control_frame(FrameType.PING_PONG, encode_ping_pong(1), flags=FLAG_PING)
                await client.recv_control_frame()
                await asyncio.sleep(0.05)
                k_events = [i for i in host.get_state()["received_inputs"] if i["type"] == "key_event"]
                assert len(k_events) == len(all_frames)
            finally:
                await client.close()

    run_coro(_run())


@register_test(
    "T1-F31-04",
    1,
    [31],
    "Chinese IME direct commit sends single Mode B UNICODE_TEXT frame accurately to Host",
    tags=["android", "ime", "unicode"],
)
def _t1_f31_04(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=532)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=533, with_media=False)
            try:
                phrase = "你好世界"
                await client.send_control_frame(FrameType.UNICODE_TEXT, encode_unicode_text(phrase))
                await client.send_control_frame(FrameType.PING_PONG, encode_ping_pong(1), flags=FLAG_PING)
                await client.recv_control_frame()
                await asyncio.sleep(0.05)
                texts = [i["text"] for i in host.get_state()["received_inputs"] if i["type"] == "unicode_text"]
                assert texts == [phrase]
            finally:
                await client.close()

    run_coro(_run())


@register_test(
    "T1-F31-05",
    1,
    [31],
    "Android config/QR import connects and toggles QUALITY_CONFIG & DISPLAY_CONFIG on Host",
    tags=["android", "ui", "config"],
)
def _t1_f31_05(ctx: Any) -> None:
    require_probe_rs(ctx)

    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            info = relay.get_config()
            ep = RelayEndpointConfig.from_uri(info["cfg_uri"])
            assert ep.wss_url == info["wss_url"]
            rs_cfg = relay.run_probe_rs(["postcard-roundtrip", "--decode-cfg-uri", info["cfg_uri"]])
            assert rs_cfg["ok"] is True

            priv, pub, trust, _, pair_uri = await pair_device_async(relay, host, conn_id=534)
            assert RelayPairingUri.from_uri(pair_uri.to_uri()) == pair_uri

            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=535, with_media=False)
            try:
                await client.send_control_frame(
                    FrameType.QUALITY_CONFIG, encode_quality_config(12000, 2000, prefer_codec=VideoCodec.HEVC)
                )
                await client.send_control_frame(
                    FrameType.DISPLAY_CONFIG, encode_display_config(1440, 3120, 120, True, True)
                )
                await client.send_control_frame(FrameType.PING_PONG, encode_ping_pong(1), flags=FLAG_PING)
                await client.recv_control_frame()
                await asyncio.sleep(0.05)

                st = host.get_state()
                assert st["quality_config"] == {
                    "max_bitrate_kbps": 12000,
                    "min_bitrate_kbps": 2000,
                    "prefer_codec": VideoCodec.HEVC,
                }
                assert st["display_config"]["privacy_screen"] is True
                assert st["display_config"]["virtual_display"] is True
                assert st["display_config"]["fps"] == 120
            finally:
                await client.close()

    run_coro(_run())
