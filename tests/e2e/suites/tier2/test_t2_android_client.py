"""Tier 2 Boundary, Corner & Negative tests for Features F28..F31 (Android Client)."""

from __future__ import annotations

import math

import pytest

from harness.crypto_proto import (
    FLAG_PING,
    FLAG_VIDEO_IDR,
    FrameType,
    ProtocolError,
    RelayEndpointConfig,
    RelayPairingUri,
    decode_cursor_state,
    decode_key_event,
    decode_mouse_button,
    decode_mouse_move_abs,
    decode_request_idr,
    decode_touch_event,
    decode_unicode_text,
    encode_cursor_state,
    encode_mouse_move_abs,
    encode_ping_pong,
    encode_video_config,
)
from harness.mock_target import SYNTHETIC_IDR_NAL, SYNTHETIC_P_NAL, SYNTHETIC_SPS_PPS
from harness.registry import register_test
from suites.tier2._helpers import (
    AndroidDecoderGuard,
    CursorCacheModel,
    OrbAndImeModel,
    TouchEngineModel,
    ensure_t2_android_live_ready,
    pair_and_auth,
    recv_matching_control,
    recv_until_idr,
    run_async,
    teardown_t2_android_live,
    tier2_env,
    wait_host_state,
)


# ===========================================================================
# F28: Android MediaPipeline (T2-F28-01 .. T2-F28-05)
# ===========================================================================

@register_test(
    "T2-F28-01",
    2,
    [28],
    "Corrupt H.264 NAL caught without crash and triggers REQUEST_IDR",
    "Truncated/corrupt NAL is rejected by decoder guard, emits REQUEST_IDR, and recovers on Host IDR",
    requires_live=False,
    tags=["android", "mediacodec", "negative"],
)
def test_t2_f28_01_corrupt_nal_triggers_request_idr(ctx) -> None:
    guard = AndroidDecoderGuard()
    guard.on_video_config(encode_video_config(0, 1920, 1080, 60, SYNTHETIC_SPS_PPS))
    corrupt_nal = b"\x00\x00\x00\x01\xff\x00"
    assert guard.on_video_frame(corrupt_nal, is_idr=False) is False
    assert len(guard.idr_requests) == 1
    assert decode_request_idr(guard.idr_requests[0]) == 1

    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        async def _check() -> None:
            c, *_ = await pair_and_auth(relay, host, sess_conn_id=10, with_media=True)
            try:
                await recv_until_idr(c)
                await c.send_control_frame(FrameType.REQUEST_IDR, guard.idr_requests[0], seq_id=1)
                _, mhdr, mbuf = await recv_until_idr(c)
                assert mhdr.frame_type == FrameType.VIDEO_FRAME and (mhdr.flags & FLAG_VIDEO_IDR)
                assert guard.on_video_frame(mbuf, is_idr=True) is True
            finally:
                await c.close()

        run_async(_check())


@register_test(
    "T2-F28-02",
    2,
    [28],
    "VIDEO_FRAME before VIDEO_CONFIG waits and requests IDR",
    "Receiving P-frame prior to VIDEO_CONFIG avoids invalid codec init and emits REQUEST_IDR",
    requires_live=False,
    tags=["android", "mediacodec", "boundary"],
)
def test_t2_f28_02_frame_before_video_config(ctx) -> None:
    guard = AndroidDecoderGuard()
    assert guard.on_video_frame(SYNTHETIC_P_NAL, is_idr=False) is False
    assert guard.dropped_without_config == 1
    assert len(guard.idr_requests) == 1
    assert decode_request_idr(guard.idr_requests[0]) == 1

    # Once VIDEO_CONFIG + IDR arrive, rendering begins
    guard.on_video_config(encode_video_config(1, 1280, 720, 60, SYNTHETIC_SPS_PPS))
    assert guard.on_video_frame(SYNTHETIC_IDR_NAL, is_idr=True) is True
    assert guard.rendered_frames == 1


@register_test(
    "T2-F28-03",
    2,
    [28],
    "SurfaceDestroyed mid-stream pauses output surface safely",
    "Destroying SurfaceView pauses rendering without IllegalStateException; recreate requests IDR",
    requires_live=False,
    tags=["android", "mediacodec", "surface"],
)
def test_t2_f28_03_surface_destroyed_mid_stream(ctx) -> None:
    guard = AndroidDecoderGuard()
    guard.on_video_config(encode_video_config(1, 1920, 1080, 60, SYNTHETIC_SPS_PPS))
    assert guard.on_video_frame(SYNTHETIC_IDR_NAL, is_idr=True) is True
    guard.on_surface_destroyed()
    assert guard.on_video_frame(SYNTHETIC_P_NAL, is_idr=False) is False
    assert guard.rendered_frames == 1

    guard.on_surface_created()
    assert len(guard.idr_requests) == 1
    assert guard.on_video_frame(SYNTHETIC_IDR_NAL, is_idr=True) is True
    assert guard.rendered_frames == 2


@register_test(
    "T2-F28-04",
    2,
    [28],
    "MediaCodec.CodecException resets codec and triggers REQUEST_IDR",
    "Injecting CodecException clears codec state, emits REQUEST_IDR, and recovers after fresh config + IDR",
    requires_live=False,
    tags=["android", "mediacodec", "recovery"],
)
def test_t2_f28_04_codec_exception_recovery(ctx) -> None:
    guard = AndroidDecoderGuard()
    guard.on_video_config(encode_video_config(1, 1920, 1080, 60, SYNTHETIC_SPS_PPS))
    guard.inject_codec_exception()
    assert guard.configured is False
    assert len(guard.idr_requests) == 1
    assert decode_request_idr(guard.idr_requests[0]) == 4

    guard.on_video_config(encode_video_config(1, 1920, 1080, 60, SYNTHETIC_SPS_PPS))
    assert guard.on_video_frame(SYNTHETIC_IDR_NAL, is_idr=True) is True


@register_test(
    "T2-F28-05",
    2,
    [28],
    "Repeated background/foreground resume recovers cleanly via IDR",
    "3 rapid onPause/onResume cycles recreate decoder cleanly and request IDR without crash",
    requires_live=False,
    tags=["android", "mediacodec", "lifecycle"],
)
def test_t2_f28_05_background_foreground_resume(ctx) -> None:
    guard = AndroidDecoderGuard()
    guard.on_video_config(encode_video_config(1, 1920, 1080, 60, SYNTHETIC_SPS_PPS))
    for _ in range(3):
        guard.on_pause()
        assert guard.on_video_frame(SYNTHETIC_P_NAL, is_idr=False) is False
        guard.on_resume()
        assert guard.on_video_frame(SYNTHETIC_IDR_NAL, is_idr=True) is True
    assert len(guard.idr_requests) == 3
    assert guard.rendered_frames == 3
    if ctx.config.mode == "live":
        import time

        ensure_t2_android_live_ready(ctx)
        ctx.android.keyevent("KEYCODE_HOME")
        time.sleep(0.5)
        ctx.android.launch_app("com.remotedesktop.client/.MainActivity")
        deadline = time.monotonic() + 15.0
        resumed = False
        while time.monotonic() < deadline:
            xml = ctx.android.dump_ui_xml()
            if "RemoteSurfaceView" in xml and ctx.android.dumpsys_mediacodec_active():
                resumed = True
                break
            time.sleep(0.5)
        assert resumed, "Android MediaCodec did not resume cleanly after KEYCODE_HOME + launch_app"


# ===========================================================================
# F29: Android LocalCursorOverlay (T2-F29-01 .. T2-F29-05)
# ===========================================================================

@register_test(
    "T2-F29-01",
    2,
    [29],
    "Cursor cache miss uses fallback pointer cleanly",
    "CURSOR_STATE referencing uncached hash 0x9999 uses fallback cursor without blank/crash",
    requires_live=False,
    tags=["android", "cursor", "fallback"],
)
def test_t2_f29_01_cache_miss_uses_fallback(ctx) -> None:
    cache = CursorCacheModel(capacity=64)
    raw_state = encode_cursor_state(True, 32768, 16384, 0x9999)
    st = decode_cursor_state(raw_state)
    render_res = cache.on_cursor_state(st["visible"], st["x"], st["y"], st["cursor_hash"])
    assert render_res["used_fallback"] is True
    assert render_res["pos"] == (32768, 16384)
    if ctx.config.mode == "live":
        ensure_t2_android_live_ready(ctx)
        xml = ctx.android.dump_ui_xml()
        assert "LocalCursorOverlay" in xml


@register_test(
    "T2-F29-02",
    2,
    [29],
    "Mismatched RGBA cursor size or 0x0 dims rejected preserving cache",
    "Bad CURSOR_IMAGE raises ProtocolError and leaves previously cached cursors untouched",
    requires_live=False,
    tags=["android", "cursor", "negative"],
)
def test_t2_f29_02_mismatched_rgba_preserves_cache(ctx) -> None:
    cache = CursorCacheModel(capacity=64)
    cache.on_cursor_image(0x1111, 2, 2, 0, 0, b"\xff" * 16)
    with pytest.raises(ProtocolError):
        cache.on_cursor_image(0x2222, 4, 4, 0, 0, b"\xff" * 12)
    with pytest.raises(ProtocolError):
        cache.on_cursor_image(0x3333, 0, 0, 0, 0, b"")
    assert 0x1111 in cache.cache
    assert 0x2222 not in cache.cache


@register_test(
    "T2-F29-03",
    2,
    [29],
    "Out-of-bounds cursor hotspot clamped or rejected safely",
    "OOB hotspot (hx >= w or hy >= h) is clamped to [0, w-1] x [0, h-1] locally",
    requires_live=False,
    tags=["android", "cursor", "boundary"],
)
def test_t2_f29_03_oob_hotspot_clamped(ctx) -> None:
    cache = CursorCacheModel(capacity=64)
    cache.on_cursor_image(0xABCD, 4, 4, 99, 99, b"\xff" * 64)
    res = cache.on_cursor_state(True, 1000, 1000, 0xABCD)
    assert res["used_fallback"] is False
    assert res["hotspot"] == (3, 3)


@register_test(
    "T2-F29-04",
    2,
    [29],
    "CURSOR_IMAGE arriving before CURSOR_STATE caches without uninitialized draw",
    "Image cached cleanly before first CURSOR_STATE; subsequent CURSOR_STATE renders immediately from cache",
    requires_live=False,
    tags=["android", "cursor", "ordering"],
)
def test_t2_f29_04_cursor_image_before_state(ctx) -> None:
    cache = CursorCacheModel(capacity=64)
    cache.on_cursor_image(0x5555, 2, 2, 1, 1, b"\xaa" * 16)
    assert cache.current_pos is None and cache.visible is False
    res = cache.on_cursor_state(True, 5000, 6000, 0x5555)
    assert res["used_fallback"] is False
    assert res["hotspot"] == (1, 1)


@register_test(
    "T2-F29-05",
    2,
    [29],
    "500 sequential CURSOR_IMAGE hashes stay bounded via LRU eviction",
    "Pushing 500 distinct cursor hashes keeps LRU cache length <= capacity (64)",
    requires_live=False,
    tags=["android", "cursor", "lru"],
)
def test_t2_f29_05_lru_cache_bounded(ctx) -> None:
    cache = CursorCacheModel(capacity=64)
    for h in range(1, 501):
        cache.on_cursor_image(h, 2, 2, 0, 0, b"\xff" * 16)
    assert len(cache.cache) == 64
    assert 1 not in cache.cache and 500 in cache.cache


# ===========================================================================
# F30: Android TouchEngine & Viewport Zoom (T2-F30-01 .. T2-F30-05)
# ===========================================================================

@register_test(
    "T2-F30-01",
    2,
    [30],
    "Out-of-bounds touch coordinates clamped strictly to [0, 65535]",
    "Negative and >1.0 viewport coordinates clamp cleanly to [0, 65535] before wire encoding",
    requires_live=False,
    tags=["android", "touch", "clamp"],
)
def test_t2_f30_01_coords_clamped_0_65535(ctx) -> None:
    te = TouchEngineModel()
    x1, y1 = te.view_to_host(-0.25, 1.75)
    assert (x1, y1) == (0, 65535)
    assert decode_mouse_move_abs(encode_mouse_move_abs(x1, y1)) == (0, 65535)


@register_test(
    "T2-F30-02",
    2,
    [30],
    "Mode switch cancels active pointers and releases pressed buttons",
    "Switching Trackpad <-> Direct mid-drag emits MOUSE_BUTTON(up) and TOUCH_EVENT(cancel) with 0 stuck state",
    requires_live=False,
    tags=["android", "touch", "mode-switch"],
)
def test_t2_f30_02_mode_switch_cancels_active_touches(ctx) -> None:
    te = TouchEngineModel()
    te.pressed_buttons.add(0)
    te.encode_direct_pointers([(0, 0, 0.5, 0.5), (1, 0, 0.6, 0.6)])
    assert len(te.active_pointers) == 2

    cleanup = te.switch_mode("direct")
    assert te.pressed_buttons == set() and te.active_pointers == {}
    btn_frames = [p for ft, p in cleanup if ft == FrameType.MOUSE_BUTTON]
    touch_frames = [p for ft, p in cleanup if ft == FrameType.TOUCH_EVENT]
    assert len(btn_frames) == 1 and decode_mouse_button(btn_frames[0]) == (0, False)
    assert len(touch_frames) == 1
    pts = decode_touch_event(touch_frames[0])
    assert all(pt.phase == 3 for pt in pts)

    # Deliver cleanup frames over Mode B Control channel
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        async def _check() -> None:
            c, *_ = await pair_and_auth(relay, host, with_media=False)
            try:
                for ft, payload in cleanup:
                    await c.send_control_frame(ft, payload, seq_id=1)
                await c.send_control_frame(FrameType.PING_PONG, encode_ping_pong(1), flags=FLAG_PING, seq_id=2)
                await recv_matching_control(c, FrameType.PING_PONG)
                inputs = (
                    await wait_host_state(
                        host,
                        lambda s: any(
                            i["type"] == "mouse_button" and i["pressed"] is False
                            for i in s["received_inputs"]
                        )
                        and any(
                            i["type"] == "touch_event" and i["count"] == 2
                            for i in s["received_inputs"]
                        ),
                    )
                )["received_inputs"]
                assert any(i["type"] == "mouse_button" and i["pressed"] is False for i in inputs)
                assert any(i["type"] == "touch_event" and i["count"] == 2 for i in inputs)
            finally:
                await c.close()

        run_async(_check())


@register_test(
    "T2-F30-03",
    2,
    [30],
    "Pinch zoom scale clamped to [1.0, max_scale]",
    "Pinching below 1.0x (0.3x) or above max_scale (20.0x) clamps to [1.0, 5.0]",
    requires_live=False,
    tags=["android", "zoom", "clamp"],
)
def test_t2_f30_03_zoom_scale_clamped(ctx) -> None:
    te = TouchEngineModel(max_scale=5.0)
    assert te.pinch(0.3, span=100.0) == 1.0
    assert te.pinch(20.0, span=100.0) == 5.0
    assert te.pinch(0.1, span=100.0) == 1.0


@register_test(
    "T2-F30-04",
    2,
    [30],
    ">10 simultaneous pointers truncated safely to <=10 before wire encoding",
    "12 simultaneous pointers are truncated to 10 by TouchEngine so encode_touch_event never fails",
    requires_live=False,
    tags=["android", "touch", "truncation"],
)
def test_t2_f30_04_over_10_pointers_truncated(ctx) -> None:
    te = TouchEngineModel()
    twelve_pts = [(i, 1, i / 15.0, i / 15.0) for i in range(12)]
    wire = te.encode_direct_pointers(twelve_pts)
    decoded = decode_touch_event(wire)
    assert len(decoded) == 10


@register_test(
    "T2-F30-05",
    2,
    [30],
    "Zero-distance pinch and rapid pinch+pan never emit NaN/Infinity",
    "span=0 and non-finite inputs keep scale >= 1.0 and coordinates finite in [0, 65535]",
    requires_live=False,
    tags=["android", "zoom", "stability"],
)
def test_t2_f30_05_zero_span_pinch_no_nan(ctx) -> None:
    te = TouchEngineModel(max_scale=5.0)
    te.pinch(float("nan"), span=0.0)
    assert math.isfinite(te.scale) and te.scale == 1.0
    for i in range(50):
        te.pinch(1.1 if i % 2 == 0 else 0.9, span=0.0 if i % 5 == 0 else 50.0)
        px, py = te.pan(0.05, -0.02)
        hx, hy = te.view_to_host(0.5, 0.5)
        assert math.isfinite(px) and math.isfinite(py)
        assert 0 <= hx <= 65535 and 0 <= hy <= 65535


# ===========================================================================
# F31: Android Floating Orb, Shortcut Bar & IME (T2-F31-01 .. T2-F31-05)
# ===========================================================================

@register_test(
    "T2-F31-01",
    2,
    [31],
    "Empty IME commit ignored with 0 UNICODE_TEXT frames sent",
    "Triggering IME commit with '' produces zero wire frames",
    requires_live=False,
    tags=["android", "ime", "boundary"],
)
def test_t2_f31_01_empty_ime_commit_ignored(ctx) -> None:
    model = OrbAndImeModel()
    assert model.ime_commit("") == []


@register_test(
    "T2-F31-02",
    2,
    [31],
    "Composing pre-edit does not double-send before final Chinese IME commit",
    "Composing 'nihao' emits 0 frames; final commit '你好' emits exactly 1 UNICODE_TEXT frame",
    requires_live=False,
    tags=["android", "ime", "chinese"],
)
def test_t2_f31_02_composing_no_double_send(ctx) -> None:
    model = OrbAndImeModel()
    assert model.ime_set_composing("n") == []
    assert model.ime_set_composing("nihao") == []
    committed = model.ime_commit("你好")
    assert len(committed) == 1
    assert decode_unicode_text(committed[0]) == "你好"

    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        async def _check() -> None:
            c, *_ = await pair_and_auth(relay, host, with_media=False)
            try:
                await c.send_control_frame(FrameType.UNICODE_TEXT, committed[0], seq_id=1)
                await c.send_control_frame(FrameType.PING_PONG, encode_ping_pong(1), flags=FLAG_PING, seq_id=2)
                await recv_matching_control(c, FrameType.PING_PONG)
                st = await wait_host_state(
                    host,
                    lambda s: any(
                        i["type"] == "unicode_text" and i["text"] == "你好"
                        for i in s["received_inputs"]
                    ),
                )
                texts = [i["text"] for i in st["received_inputs"] if i["type"] == "unicode_text"]
                assert texts == ["你好"]
            finally:
                await c.close()

        run_async(_check())


@register_test(
    "T2-F31-03",
    2,
    [31],
    "Invalid rp-cfg:// or rp-pair:// URI rejected without overwriting valid config",
    "Malformed onboarding URIs raise ProtocolError while valid stored config remains intact",
    requires_live=False,
    tags=["android", "onboarding", "negative"],
)
def test_t2_f31_03_invalid_uri_preserves_valid_config(ctx) -> None:
    valid_cfg = RelayEndpointConfig("wss://10.0.2.2:9443/v1/connect", "10.0.2.2:9444", "tok", None, True)
    stored_cfg = valid_cfg

    for bad_uri in ("rp-cfg://bad", "rp-pair://bad", "https://example.com"):
        with pytest.raises(ProtocolError):
            if bad_uri.startswith("rp-pair://"):
                RelayPairingUri.from_uri(bad_uri)
            else:
                RelayEndpointConfig.from_uri(bad_uri)
    assert stored_cfg == valid_cfg

    if ctx.config.mode == "live":
        import time

        ensure_t2_android_live_ready(ctx)
        try:
            ctx.android.launch_app("com.remotedesktop.client/.MainActivity", deep_link_uri="rp-cfg://bad")
            time.sleep(0.5)
            pid_res = ctx.android.run_adb(["shell", "pidof", "com.remotedesktop.client"])
            assert pid_res.returncode == 0 and pid_res.stdout.strip() != "", (
                f"Android app crashed after invalid deep link: {pid_res}"
            )
        finally:
            teardown_t2_android_live(ctx)


@register_test(
    "T2-F31-04",
    2,
    [31],
    "Floating orb re-clamps inside screen bounds on rotation",
    "Rotating 1080x2400 -> 2400x1080 keeps floating orb strictly inside visible bounds",
    requires_live=False,
    tags=["android", "orb", "rotation"],
)
def test_t2_f31_04_orb_clamped_on_rotation(ctx) -> None:
    model = OrbAndImeModel(screen_w=1080, screen_h=2400, orb_size=120)
    assert (model.orb_x, model.orb_y) == (960, 2280)
    rx, ry = model.rotate(2400, 1080)
    assert 0 <= rx <= 2400 - 120
    assert 0 <= ry <= 1080 - 120
    assert ry == 960

    if ctx.config.mode == "live":
        ensure_t2_android_live_ready(ctx)
        xml = ctx.android.dump_ui_xml()
        assert "FloatingOrb" in xml


@register_test(
    "T2-F31-05",
    2,
    [31],
    "Shortcut bar modifier combo guarantees KeyUp release even when canceled",
    "Canceling Ctrl+C or Alt+Tab mid-press emits matching pressed=False KEY_EVENT for every pressed modifier",
    requires_live=False,
    tags=["android", "shortcut", "key-release"],
)
def test_t2_f31_05_shortcut_release_guaranteed(ctx) -> None:
    model = OrbAndImeModel()
    # Ctrl (0x1D, 0x11) + C (0x2E, 0x43) canceled after Ctrl Down
    evs = model.trigger_shortcut_combo([(0x001D, 0x0011, 0x01), (0x002E, 0x0043, 0x01)], cancel_mid_press=True)
    decoded = [(pressed, decode_key_event(payload)) for pressed, payload in evs]
    assert len(decoded) == 2
    assert decoded[0][0] is True and decoded[0][1]["pressed"] is True
    assert decoded[1][0] is False and decoded[1][1]["pressed"] is False
    assert decoded[0][1]["vk"] == decoded[1][1]["vk"] == 0x0011

    # Full Alt+Tab combo balances all Down and Up events
    full_evs = model.trigger_shortcut_combo([(0x0038, 0x0012, 0x04), (0x000F, 0x0009, 0x04)], cancel_mid_press=False)
    downs = [decode_key_event(p)["vk"] for pr, p in full_evs if pr]
    ups = [decode_key_event(p)["vk"] for pr, p in full_evs if not pr]
    assert sorted(downs) == sorted(ups)

    if ctx.config.mode == "live":
        teardown_t2_android_live(ctx)
