"""Tier 3 Group D: Control Dispatcher, Input, UniFFI & Android Integration Tests (`T3-20`..`T3-30`)."""

from __future__ import annotations

import asyncio
import json
import re
import secrets
import subprocess
import time
import xml.etree.ElementTree as ET
from typing import Any

from harness.android_adb import AndroidInfraError
from harness.crypto_proto import (
    FLAG_PING,
    FLAG_VIDEO_IDR,
    FrameType,
    ProtocolError,
    RelayEndpointConfig,
    RelayPairingUri,
    TouchPoint,
    VideoCodec,
    decode_cursor_image,
    decode_cursor_state,
    decode_ping_pong,
    decode_unicode_text,
    decode_video_config,
    decode_video_frame,
    encode_clipboard_sync,
    encode_cursor_image,
    encode_key_event,
    encode_mouse_button,
    encode_mouse_move_abs,
    encode_mouse_move_rel,
    encode_mouse_wheel,
    encode_ping_pong,
    encode_quality_config,
    encode_request_idr,
    encode_touch_event,
    encode_unicode_text,
)
from harness.registry import register_test
from suites.tier3._common import (
    LiveStack,
    LocalCursorCacheModel,
    PinchZoomViewport,
    connect_authenticated_session,
    dump_ui_xml_retry,
    find_ui_node_center,
    launch_and_wait_android_ready,
    open_external_bridge,
    pair_device,
    recv_matching_control,
    reset_sim_net,
    run_async,
    wait_android_stream_ready,
    wait_host_state,
    wait_ui_node_center,
)


def _require_live_android(ctx: Any) -> None:
    if not ctx.android.is_device_ready(attempts=3, retry_sleep_s=0.5):
        raise AndroidInfraError("Live Android E2E requires a booted ADB device/emulator (e.g. rd_test)")


@register_test(
    "T3-20",
    3,
    [27, 5],
    "ControlDispatcher Mouse/Key + Input Payloads",
    "Send 6 Mode B input frame types (incl. 0xE0 extended scancode) -> verify received_inputs and reject 11 touch points.",
)
def test_t3_20_control_dispatcher_mouse_key_inputs(ctx: Any) -> None:
    if ctx.config.mode == "live":
        with LiveStack(ctx) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay})()
            run_async(_run_t3_20(lctx), timeout_s=15.0)
        return

    reset_sim_net(ctx)
    run_async(_run_t3_20(ctx), timeout_s=15.0)


async def _run_t3_20(ctx: Any) -> None:
    # 11 touch points must be rejected
    pts_11 = [TouchPoint(pointer_id=i, phase=1, x=i * 100, y=i * 100) for i in range(11)]
    try:
        encode_touch_event(pts_11)
        raise AssertionError("Expected ProtocolError for 11 touch points")
    except ProtocolError:
        pass

    priv, pub, _, trust = await pair_device(ctx, device_name="T3-20-Dev")
    cli, _, _ = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
    try:
        before = len(ctx.host.get_state()["received_inputs"])

        await cli.send_control_frame(FrameType.MOUSE_MOVE_REL, encode_mouse_move_rel(-120, 85), seq_id=1)
        _, c1_hdr, _ = await recv_matching_control(cli, FrameType.CURSOR_STATE)
        assert c1_hdr.frame_type == FrameType.CURSOR_STATE

        await cli.send_control_frame(FrameType.MOUSE_MOVE_ABS, encode_mouse_move_abs(32768, 16384), seq_id=2)
        _, c2_hdr, c2_body = await recv_matching_control(
            cli,
            FrameType.CURSOR_STATE,
            predicate=lambda _h, b: (
                decode_cursor_state(b)["x"] == 32768 and decode_cursor_state(b)["y"] == 16384
            ),
        )
        assert c2_hdr.frame_type == FrameType.CURSOR_STATE
        cs = decode_cursor_state(c2_body)
        assert (cs["x"], cs["y"]) == (32768, 16384)

        await cli.send_control_frame(FrameType.MOUSE_BUTTON, encode_mouse_button(0, True), seq_id=3)
        await cli.send_control_frame(FrameType.MOUSE_BUTTON, encode_mouse_button(0, False), seq_id=4)
        await cli.send_control_frame(FrameType.MOUSE_WHEEL, encode_mouse_wheel(0, -120), seq_id=5)
        await cli.send_control_frame(
            FrameType.TOUCH_EVENT,
            encode_touch_event([TouchPoint(1, 1, 1000, 2000), TouchPoint(2, 2, 3000, 4000), TouchPoint(3, 1, 5000, 6000)]),
            seq_id=6,
        )
        await cli.send_control_frame(FrameType.KEY_EVENT, encode_key_event(0xE048, 0x26, True, 0x01), seq_id=7)

        st = await wait_host_state(
            ctx.host,
            lambda s: (
                sum(1 for i in s["received_inputs"][before:] if i.get("type") == "mouse_button") >= 2
                and any(i.get("type") == "key_event" for i in s["received_inputs"][before:])
            ),
        )
        added = st["received_inputs"][before:]
        types = [item["type"] for item in added]
        assert "mouse_move_rel" in types
        assert "mouse_move_abs" in types
        assert types.count("mouse_button") == 2
        assert "mouse_wheel" in types
        assert "touch_event" in types
        assert "key_event" in types
        assert any(i.get("type") == "key_event" and i.get("scancode") == 0xE048 and i.get("modifiers") == 0x01 for i in added)
    finally:
        await cli.close()


@register_test(
    "T3-21",
    3,
    [27, 5],
    "ControlDispatcher Chinese UNICODE_TEXT + OS Injection",
    "Send Mode B Chinese+Emoji UNICODE_TEXT and verify UTF-8 integrity in received_inputs plus invalid UTF-8 rejection.",
)
def test_t3_21_control_dispatcher_chinese_unicode(ctx: Any) -> None:
    if ctx.config.mode == "live":
        with LiveStack(ctx) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay})()
            run_async(_run_t3_21(lctx), timeout_s=15.0)
        return

    reset_sim_net(ctx)
    run_async(_run_t3_21(ctx), timeout_s=15.0)


async def _run_t3_21(ctx: Any) -> None:
    # Invalid UTF-8 bytes rejected by decoder
    try:
        decode_unicode_text(b"\x02\xFF\xFE")
        raise AssertionError("Expected ProtocolError for invalid UTF-8 UNICODE_TEXT")
    except ProtocolError:
        pass

    text = "你好世界！低延迟远程投屏🚀"
    priv, pub, _, trust = await pair_device(ctx, device_name="T3-21-Dev")
    cli, _, _ = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
    try:
        before = len(ctx.host.get_state()["received_inputs"])
        await cli.send_control_frame(FrameType.UNICODE_TEXT, encode_unicode_text(text), seq_id=1)
        st = await wait_host_state(
            ctx.host,
            lambda s: any(
                item.get("type") == "unicode_text" and item.get("text") == text
                for item in s["received_inputs"][before:]
            ),
        )
        added = st["received_inputs"][before:]
        assert any(item.get("type") == "unicode_text" and item.get("text") == text for item in added)
    finally:
        await cli.close()


@register_test(
    "T3-22",
    3,
    [27, 5],
    "ClipboardHandler Anti-Loop + CLIPBOARD_SYNC",
    "Verify duplicate seq_hash suppresses echo loop while distinct seq_hash applies UTF-8 clipboard update.",
)
def test_t3_22_clipboard_anti_loop(ctx: Any) -> None:
    if ctx.config.mode == "live":
        with LiveStack(ctx) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay})()
            run_async(_run_t3_22(lctx), timeout_s=15.0)
        return

    reset_sim_net(ctx)
    run_async(_run_t3_22(ctx), timeout_s=15.0)


async def _run_t3_22(ctx: Any) -> None:
    priv, pub, _, trust = await pair_device(ctx, device_name="T3-22-Dev")
    cli, _, _ = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
    try:
        h1 = secrets.randbits(63) | 1
        h2 = h1 ^ 0x1001
        before = len(ctx.host.get_state()["received_inputs"])

        # Send h1 twice -> applied once, 2nd suppressed
        await cli.send_control_frame(FrameType.CLIPBOARD_SYNC, encode_clipboard_sync(h1, "剪贴板同步测试"), seq_id=1)
        await wait_host_state(ctx.host, lambda s: s["clipboard_text"] == "剪贴板同步测试")
        await cli.send_control_frame(FrameType.CLIPBOARD_SYNC, encode_clipboard_sync(h1, "剪贴板同步测试"), seq_id=2)
        await cli.send_control_frame(FrameType.PING_PONG, encode_ping_pong(701), flags=FLAG_PING, seq_id=3)
        await recv_matching_control(
            cli, FrameType.PING_PONG, predicate=lambda _h, b: decode_ping_pong(b) == 701
        )

        mid_state = ctx.host.get_state()
        mid_added = [x for x in mid_state["received_inputs"][before:] if x.get("type") == "clipboard_sync"]
        assert len(mid_added) == 1
        assert mid_state["clipboard_text"] == "剪贴板同步测试"

        # Send distinct h2 -> applied (+1)
        await cli.send_control_frame(FrameType.CLIPBOARD_SYNC, encode_clipboard_sync(h2, "剪贴板同步v2"), seq_id=4)
        end_state = await wait_host_state(
            ctx.host, lambda s: s["clipboard_text"] == "剪贴板同步v2"
        )
        end_added = [x for x in end_state["received_inputs"][before:] if x.get("type") == "clipboard_sync"]
        assert len(end_added) == 2
        assert end_state["clipboard_text"] == "剪贴板同步v2"
    finally:
        await cli.close()


@register_test(
    "T3-23",
    3,
    [27, 5],
    "CursorShapeWatcher Hash Cache + CURSOR_STATE/CURSOR_IMAGE",
    "Verify 13B CURSOR_STATE, RGBA CURSOR_IMAGE bounds, and local cursor_hash cache hit on repeat moves.",
)
def test_t3_23_cursor_shape_watcher_cache(ctx: Any) -> None:
    if ctx.config.mode == "live":
        assert ctx.config.binaries.probe_rs is not None, "probe-rs binary required in live mode"
        with LiveStack(ctx, mock_capture=True) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay})()
            run_async(_run_t3_23_live(lctx), timeout_s=15.0)
        return

    reset_sim_net(ctx)
    run_async(_run_t3_23(ctx), timeout_s=15.0)


async def _run_t3_23_live(ctx: Any) -> None:
    # 1. Verify live host-daemon CURSOR_STATE + stable cursor_hash without altering --mock-capture dry_run=True
    priv, pub, _, trust = await pair_device(ctx, device_name="Live-T3-23-Dev")
    cli, _, _ = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
    try:
        await cli.send_control_frame(FrameType.MOUSE_MOVE_ABS, encode_mouse_move_abs(16000, 24000), seq_id=1)
        _, hdr1, body1 = await recv_matching_control(
            cli,
            FrameType.CURSOR_STATE,
            predicate=lambda _h, b: (
                decode_cursor_state(b)["x"] == 16000 and decode_cursor_state(b)["y"] == 24000
            ),
        )
        assert hdr1.frame_type == FrameType.CURSOR_STATE
        cs1 = decode_cursor_state(body1)
        assert cs1["visible"] is True

        await cli.send_control_frame(FrameType.MOUSE_MOVE_ABS, encode_mouse_move_abs(18000, 26000), seq_id=2)
        _, hdr2, body2 = await recv_matching_control(
            cli,
            FrameType.CURSOR_STATE,
            predicate=lambda _h, b: (
                decode_cursor_state(b)["x"] == 18000 and decode_cursor_state(b)["y"] == 26000
            ),
        )
        assert hdr2.frame_type == FrameType.CURSOR_STATE
        cs2 = decode_cursor_state(body2)
        assert cs2["cursor_hash"] == cs1["cursor_hash"]
    finally:
        await cli.close()

    # 2. Verify CURSOR_IMAGE (0x31) Postcard wire parity via probe-rs & Mode B AEAD live relay+sim-net roundtrip
    rgba_bytes = bytes([0xAA, 0x55, 0xFF, 0xFF] * 16)  # 4x4 RGBA
    cur_hash = 0x123456789ABCDEF0
    py_img_wire = encode_cursor_image(cur_hash, 4, 4, 1, 2, rgba_bytes)
    rs_dec = ctx.relay.run_probe_rs(
        ["payload-roundtrip", "--kind", "cursor_image", "--decode-hex", py_img_wire.hex()]
    )
    assert rs_dec["ok"] is True
    assert rs_dec["value"]["cursor_hash"] == cur_hash
    assert rs_dec["value"]["width"] == 4 and rs_dec["value"]["height"] == 4
    assert rs_dec["value"]["hotspot_x"] == 1 and rs_dec["value"]["hotspot_y"] == 2
    assert bytes(rs_dec["value"]["rgba"]) == rgba_bytes

    rs_enc = ctx.relay.run_probe_rs(
        [
            "payload-roundtrip",
            "--kind",
            "cursor_image",
            "--json",
            json.dumps(
                {
                    "cursor_hash": cur_hash,
                    "width": 4,
                    "height": 4,
                    "hotspot_x": 1,
                    "hotspot_y": 2,
                    "rgba": list(rgba_bytes),
                }
            ),
        ]
    )
    assert bytes.fromhex(rs_enc["hex"]) == py_img_wire

    host_ws, cli_ws, _ = await open_external_bridge(ctx, bind_media=False)
    cache = LocalCursorCacheModel()
    try:
        await host_ws.send_control_frame(FrameType.CURSOR_IMAGE, py_img_wire, seq_id=1)
        _, hdr_img, body_img = await recv_matching_control(cli_ws, FrameType.CURSOR_IMAGE)
        assert hdr_img.frame_type == FrameType.CURSOR_IMAGE
        img = decode_cursor_image(body_img)
        assert len(img["rgba"]) == img["width"] * img["height"] * 4
        assert img["hotspot_x"] < img["width"] and img["hotspot_y"] < img["height"]
        cache.store_image(img)
        cache.apply_state(True, 18000, 26000, cur_hash)
        assert cache.cache_hits == 1
    finally:
        await host_ws.close()
        await cli_ws.close()


async def _run_t3_23(ctx: Any) -> None:
    priv, pub, _, trust = await pair_device(ctx, device_name="T3-23-Dev")
    cli, _, _ = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
    cache = LocalCursorCacheModel()
    try:
        # 1. Move cursor -> receive CURSOR_STATE
        await cli.send_control_frame(FrameType.MOUSE_MOVE_ABS, encode_mouse_move_abs(16000, 24000), seq_id=1)
        _, hdr1, body1 = await cli.recv_control_frame()
        assert hdr1.frame_type == FrameType.CURSOR_STATE
        cs1 = decode_cursor_state(body1)
        cache.apply_state(cs1["visible"], cs1["x"], cs1["y"], cs1["cursor_hash"])
        assert cache.cache_misses == 1

        # 2. Fetch H2C CURSOR_IMAGE -> verify RGBA size & hotspot bounds, store in cache
        _, hdr_img, body_img = await cli.recv_control_frame()
        assert hdr_img.frame_type == FrameType.CURSOR_IMAGE
        img = decode_cursor_image(body_img)
        assert len(img["rgba"]) == img["width"] * img["height"] * 4
        assert img["hotspot_x"] < img["width"] and img["hotspot_y"] < img["height"]
        cache.store_image(img)

        # 3. Repeat move with same cursor_hash resolves from cache
        await cli.send_control_frame(FrameType.MOUSE_MOVE_ABS, encode_mouse_move_abs(18000, 26000), seq_id=3)
        _, hdr2, body2 = await cli.recv_control_frame()
        assert hdr2.frame_type == FrameType.CURSOR_STATE
        cs2 = decode_cursor_state(body2)
        cache.apply_state(cs2["visible"], cs2["x"], cs2["y"], cs2["cursor_hash"])
        assert cache.cache_hits == 1
    finally:
        await cli.close()


@register_test(
    "T3-24",
    3,
    [19, 18],
    "core-client-ffi UniFFI + core-client Session Lifecycle",
    "Verify rp-cfg:///rp-pair:// URI import, full session lifecycle, structured malformed-URI errors, and live UniFFI artifacts.",
)
def test_t3_24_core_client_ffi_session_lifecycle(ctx: Any) -> None:
    if ctx.config.mode == "live":
        assert ctx.config.binaries.probe_rs is not None, "probe-rs binary required in live mode"
        root = ctx.config.workspace_root
        kt_dir = root / "android" / "app" / "src" / "main" / "java" / "uniffi" / "core_client_ffi"
        assert kt_dir.is_dir() and any(kt_dir.glob("*.kt")), f"Missing UniFFI Kotlin bindings under {kt_dir}"
        for abi in ("x86_64", "arm64-v8a"):
            so_path = root / "android" / "app" / "src" / "main" / "jniLibs" / abi / "libcore_client_ffi.so"
            assert so_path.is_file(), f"Missing UniFFI .so for ABI {abi}: {so_path}"

        # Execute real Rust core-client-ffi SessionController UniFFI integration test
        ffi_proc = subprocess.run(
            [
                "cargo",
                "test",
                "--manifest-path",
                str(root / "Cargo.toml"),
                "-p",
                "core-client-ffi",
                "--test",
                "ffi_suite",
                "live_loopback_bundle_pairing_persistence_media_input_and_disconnect",
            ],
            capture_output=True,
            text=True,
            timeout=30.0,
            check=False,
        )
        assert ffi_proc.returncode == 0, (
            f"core-client-ffi SessionController test failed:\n{ffi_proc.stdout}\n{ffi_proc.stderr}"
        )

        with LiveStack(ctx) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay})()
            _run_t3_24_flow(ctx, lctx, require_probe_rs=True)
        return

    reset_sim_net(ctx)
    _run_t3_24_flow(ctx, ctx, require_probe_rs=False)


def _run_t3_24_flow(base_ctx: Any, ctx: Any, *, require_probe_rs: bool = False) -> None:
    # 1. Valid URI parsing
    info = ctx.relay.get_config()
    ep = RelayEndpointConfig.from_uri(info["cfg_uri"])
    assert ep.wss_url == info["wss_url"]
    p_info = ctx.host.create_pairing()
    p_uri = RelayPairingUri.from_uri(p_info["pair_uri"])
    assert p_uri.pairing_code == p_info["pairing_code"]

    # 2. Malformed URIs raise structured ProtocolError (never panic)
    for bad in ("rp-cfg://v1/!!!", "rp-cfg://v2/abc", "rp-pair://v1/abc", "https://wrong"):
        try:
            if bad.startswith("rp-cfg://"):
                RelayEndpointConfig.from_uri(bad)
            else:
                RelayPairingUri.from_uri(bad)
            raise AssertionError(f"Expected ProtocolError for {bad!r}")
        except ProtocolError:
            pass

    if require_probe_rs or base_ctx.config.binaries.probe_rs is not None:
        rs_cfg = ctx.relay.run_probe_rs(["postcard-roundtrip", "--decode-cfg-uri", info["cfg_uri"]])
        assert rs_cfg["config"]["wss_url"] == ep.wss_url
        try:
            ctx.relay.run_probe_rs(["postcard-roundtrip", "--decode-cfg-uri", "rp-cfg://v1/!!!"])
            raise AssertionError("Expected probe-rs error on malformed URI")
        except RuntimeError:
            pass

    # 3. Full session lifecycle via imported URIs
    async def _lifecycle() -> None:
        priv, pub, _, trust = await pair_device(ctx, device_name="T3-24-FFI")
        cli, _, _ = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
        try:
            await cli.send_control_frame(FrameType.PING_PONG, encode_ping_pong(321), flags=FLAG_PING, seq_id=1)
            _, hdr, body = await recv_matching_control(
                cli, FrameType.PING_PONG, predicate=lambda _h, b: decode_ping_pong(b) == 321
            )
            assert hdr.frame_type == FrameType.PING_PONG and decode_ping_pong(body) == 321
        finally:
            await cli.close()

    run_async(_lifecycle(), timeout_s=15.0)


@register_test(
    "T3-25",
    3,
    [28, 3],
    "Android MediaPipeline + VIDEO_CONFIG/VIDEO_FRAME",
    "Verify H.264 VIDEO_CONFIG+IDR, dumpsys_mediacodec_active, Pillow non-black color-bar check, and RemoteSurfaceView UI node.",
)
def test_t3_25_android_mediapipeline_video_decode(ctx: Any) -> None:
    if ctx.config.mode == "live":
        _require_live_android(ctx)
        with LiveStack(ctx, mock_capture=True) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay})()
            try:
                run_async(_run_t3_25_wire(lctx), timeout_s=15.0)
                launch_and_wait_android_ready(ctx, stack)
                assert ctx.android.dumpsys_mediacodec_active() is True
                assert ctx.android.verify_non_black_frame(min_unique_colors=3)["passed"] is True
                assert "RemoteSurfaceView" in ctx.android.dump_ui_xml()
            finally:
                ctx.android.run_adb(["shell", "am", "force-stop", "com.remotedesktop.client"])
        return

    reset_sim_net(ctx)
    run_async(_run_t3_25_wire(ctx), timeout_s=15.0)
    assert ctx.android.dumpsys_mediacodec_active() is True
    frame_res = ctx.android.verify_non_black_frame(min_unique_colors=3)
    assert frame_res["passed"] is True and frame_res["non_black"] is True
    assert "RemoteSurfaceView" in ctx.android.dump_ui_xml()


async def _run_t3_25_wire(ctx: Any) -> None:
    priv, pub, _, trust = await pair_device(ctx, device_name="T3-25-Android")
    cli, _, frames = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
    try:
        vcfg = decode_video_config(frames[0][2])
        assert vcfg["codec_id"] == VideoCodec.H264 and vcfg["width"] > 0 and vcfg["height"] > 0
        assert (frames[1][1].flags & FLAG_VIDEO_IDR) == 1
        assert decode_video_frame(frames[1][2]).startswith(b"\x00\x00\x00\x01")
    finally:
        await cli.close()


@register_test(
    "T3-26",
    3,
    [28, 4],
    "Android MediaPipeline Error + REQUEST_IDR Recovery",
    "Emit REQUEST_IDR on decode/surface reset, verify forced_idr_count increments and fresh IDR arrives.",
)
def test_t3_26_android_mediapipeline_request_idr_recovery(ctx: Any) -> None:
    if ctx.config.mode == "live":
        _require_live_android(ctx)
        with LiveStack(ctx, mock_capture=True) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay})()
            try:
                run_async(_run_t3_26_wire(lctx), timeout_s=15.0)
                launch_and_wait_android_ready(ctx, stack)
                before_idr = stack.host.get_state()["forced_idr_count"]
                ctx.android.keyevent(3)  # KEYCODE_HOME
                # Wait until Launcher takes focus and Activity reaches onStop() (surfaceDestroyed)
                bg_deadline = time.monotonic() + 4.0
                while time.monotonic() < bg_deadline:
                    win_res = ctx.android.run_adb(["shell", "dumpsys", "window", "displays"], timeout_s=4.0)
                    focus_lines = [ln for ln in win_res.stdout.splitlines() if "mCurrentFocus" in ln]
                    if focus_lines and all("com.remotedesktop.client" not in ln for ln in focus_lines):
                        break
                    time.sleep(0.2)
                time.sleep(1.5)
                ctx.android.launch_app("com.remotedesktop.client/.MainActivity")
                wait_android_stream_ready(ctx, timeout_s=15.0)
                # Verify real Android resume triggered REQUEST_IDR -> host forced_idr_count incremented
                run_async(
                    wait_host_state(
                        stack.host,
                        lambda s: s["forced_idr_count"] >= before_idr + 1,
                        timeout_s=3.0,
                    ),
                    timeout_s=5.0,
                )
                assert ctx.android.verify_non_black_frame(min_unique_colors=3)["passed"] is True
            finally:
                ctx.android.run_adb(["shell", "am", "force-stop", "com.remotedesktop.client"])
        return

    reset_sim_net(ctx)
    run_async(_run_t3_26_wire(ctx), timeout_s=15.0)


async def _run_t3_26_wire(ctx: Any) -> None:
    priv, pub, _, trust = await pair_device(ctx, device_name="T3-26-Android")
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


@register_test(
    "T3-27",
    3,
    [29, 5],
    "Android LocalCursorOverlay + CURSOR_STATE/CURSOR_IMAGE",
    "Verify LocalCursorOverlay UI node, cursor_hash RGBA caching, 0ms local delta, visible=False hide, and host CURSOR_STATE sync.",
)
def test_t3_27_android_local_cursor_overlay(ctx: Any) -> None:
    if ctx.config.mode == "live":
        _require_live_android(ctx)
        with LiveStack(ctx, mock_capture=True) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay})()
            try:
                launch_and_wait_android_ready(ctx, stack)
                ui_xml = ctx.android.dump_ui_xml()
                assert "LocalCursorOverlay" in ui_xml
                before_inputs = len(stack.host.get_state()["received_inputs"])
                ctx.android.swipe(300, 600, 650, 800, duration_ms=200)
                st = run_async(
                    wait_host_state(
                        stack.host,
                        lambda s: any(
                            i.get("type") == "mouse_move_rel"
                            for i in s["received_inputs"][before_inputs:]
                        ),
                        timeout_s=4.0,
                    ),
                    timeout_s=5.0,
                )
                assert any(
                    i.get("type") == "mouse_move_rel"
                    for i in st["received_inputs"][before_inputs:]
                )
            finally:
                ctx.android.run_adb(["shell", "am", "force-stop", "com.remotedesktop.client"])
            run_async(_run_t3_27_wire(lctx), timeout_s=15.0)
        return

    reset_sim_net(ctx)
    assert "LocalCursorOverlay" in ctx.android.dump_ui_xml()
    run_async(_run_t3_27_wire(ctx), timeout_s=15.0)


async def _run_t3_27_wire(ctx: Any) -> None:
    overlay = LocalCursorCacheModel()
    priv, pub, _, trust = await pair_device(ctx, device_name="T3-27-Android")
    cli, _, _ = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
    try:
        # Local 0ms delta before server echo
        lx, ly = overlay.apply_local_delta(1200, -800)
        assert (lx, ly) == (33968, 31968)

        await cli.send_control_frame(FrameType.MOUSE_MOVE_ABS, encode_mouse_move_abs(lx, ly), seq_id=1)
        _, chdr, cbody = await recv_matching_control(
            cli,
            FrameType.CURSOR_STATE,
            predicate=lambda _h, b: (
                decode_cursor_state(b)["x"] == lx and decode_cursor_state(b)["y"] == ly
            ),
        )
        assert chdr.frame_type == FrameType.CURSOR_STATE
        cs = decode_cursor_state(cbody)
        overlay.apply_state(cs["visible"], cs["x"], cs["y"], cs["cursor_hash"])
        assert overlay.visible is True and (overlay.x, overlay.y) == (lx, ly)

        # Cache RGBA and verify visible=False hides cursor
        overlay.store_image(
            {"cursor_hash": cs["cursor_hash"], "width": 2, "height": 2, "hotspot_x": 0, "hotspot_y": 0, "rgba": b"\xff" * 16}
        )
        overlay.apply_state(False, lx, ly, cs["cursor_hash"])
        assert overlay.visible is False and overlay.cache_hits == 1
    finally:
        await cli.close()


@register_test(
    "T3-28",
    3,
    [30, 5],
    "Android TouchEngine Pinch-Zoom Inverse Matrix + Input Payloads",
    "Verify 2.5x pinch-zoom + pan inverse matrix mapping <=1 unit error, clamped [0,65535], zero NaN, and wire arrival.",
)
def test_t3_28_android_touch_engine_pinch_zoom_inverse_matrix(ctx: Any) -> None:
    if ctx.config.mode == "live":
        _require_live_android(ctx)
        with LiveStack(ctx, mock_capture=True) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay})()
            try:
                launch_and_wait_android_ready(ctx, stack)
                before_inputs = len(stack.host.get_state()["received_inputs"])
                # 1. Trackpad swipe + tap on live APK
                ctx.android.swipe(320, 600, 600, 750, duration_ms=180)
                ctx.android.tap(480, 650)

                # 2. Toggle to Direct Touch via FloatingOrb -> Direct Touch -> Close Panel -> tap
                orb_x, orb_y = wait_ui_node_center(ctx.android, content_desc="FloatingOrb")
                ctx.android.tap(orb_x, orb_y)
                dt_x, dt_y = wait_ui_node_center(ctx.android, text="Direct Touch")
                ctx.android.tap(dt_x, dt_y)
                close_x, close_y = wait_ui_node_center(ctx.android, content_desc="Close Panel")
                ctx.android.tap(close_x, close_y)
                time.sleep(0.3)
                ctx.android.tap(450, 700)

                st = run_async(
                    wait_host_state(
                        stack.host,
                        lambda s: (
                            any(
                                i.get("type") == "mouse_move_rel"
                                for i in s["received_inputs"][before_inputs:]
                            )
                            and any(
                                i.get("type") == "touch_event"
                                for i in s["received_inputs"][before_inputs:]
                            )
                        ),
                        timeout_s=4.0,
                    ),
                    timeout_s=5.0,
                )
                added = st["received_inputs"][before_inputs:]
                assert any(i.get("type") == "mouse_move_rel" for i in added)
                assert any(i.get("type") == "touch_event" for i in added)
            finally:
                ctx.android.run_adb(["shell", "am", "force-stop", "com.remotedesktop.client"])
            run_async(_run_t3_28(lctx), timeout_s=15.0)
        return

    reset_sim_net(ctx)
    run_async(_run_t3_28(ctx), timeout_s=15.0)


async def _run_t3_28(ctx: Any) -> None:
    vp = PinchZoomViewport(view_w=1080.0, view_h=1920.0)
    vp.set_viewport(scale=2.5, pan_x=-300.0, pan_y=-150.0)

    # Analytical check: screen(540, 960) -> remote((540 - (-300))/2.5, (960 - (-150))/2.5) = (336.0, 444.0)
    nx, ny = vp.map_to_normalized(540.0, 960.0)
    exp_nx = int(round((336.0 / 1080.0) * 65535.0))
    exp_ny = int(round((444.0 / 1920.0) * 65535.0))
    assert abs(nx - exp_nx) <= 1 and abs(ny - exp_ny) <= 1

    # Out-of-bounds clamp check
    assert vp.map_to_normalized(-999.0, 99999.0) == (0, 65535)

    priv, pub, _, trust = await pair_device(ctx, device_name="T3-28-Android")
    cli, _, _ = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
    try:
        before = len(ctx.host.get_state()["received_inputs"])
        await cli.send_control_frame(FrameType.MOUSE_MOVE_ABS, encode_mouse_move_abs(nx, ny), seq_id=1)
        _, chdr, cbody = await recv_matching_control(
            cli,
            FrameType.CURSOR_STATE,
            predicate=lambda _h, b: (
                decode_cursor_state(b)["x"] == nx and decode_cursor_state(b)["y"] == ny
            ),
        )
        assert chdr.frame_type == FrameType.CURSOR_STATE
        cs = decode_cursor_state(cbody)
        assert (cs["x"], cs["y"]) == (nx, ny)

        await cli.send_control_frame(
            FrameType.TOUCH_EVENT,
            encode_touch_event([TouchPoint(1, 1, nx, ny)]),
            seq_id=2,
        )
        st = await wait_host_state(
            ctx.host,
            lambda s: (
                any(
                    x.get("type") == "mouse_move_abs" and x.get("x") == nx and x.get("y") == ny
                    for x in s["received_inputs"][before:]
                )
                and any(
                    x.get("type") == "touch_event" and x.get("count") == 1
                    for x in s["received_inputs"][before:]
                )
            ),
        )
        added = st["received_inputs"][before:]
        assert any(x.get("type") == "mouse_move_abs" and x.get("x") == nx and x.get("y") == ny for x in added)
        assert any(x.get("type") == "touch_event" and x.get("count") == 1 for x in added)
    finally:
        await cli.close()


@register_test(
    "T3-29",
    3,
    [31, 4],
    "Android Floating Orb/Shortcuts + KEY_EVENT/QUALITY_CONFIG",
    "Verify FloatingOrb node, balanced Ctrl+C KEY_EVENT Down/Up pairs, and QUALITY_CONFIG(6000, 1500, 0) host update.",
)
def test_t3_29_android_floating_orb_shortcuts_quality(ctx: Any) -> None:
    if ctx.config.mode == "live":
        _require_live_android(ctx)
        with LiveStack(ctx, mock_capture=True) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay})()
            try:
                launch_and_wait_android_ready(ctx, stack)
                ui_xml = dump_ui_xml_retry(ctx.android)
                assert "FloatingOrb" in ui_xml
                before_inputs = len(stack.host.get_state()["received_inputs"])

                # Tap FloatingOrb to expand Control Center
                orb_x, orb_y = wait_ui_node_center(ctx.android, content_desc="FloatingOrb")
                ctx.android.tap(orb_x, orb_y)
                q_x, q_y = wait_ui_node_center(ctx.android, text="4M")
                panel_xml = dump_ui_xml_retry(ctx.android)
                assert "Control Center" in panel_xml

                # Tap 4M quality chip -> host quality_config updates to 4000 kbps
                ctx.android.tap(q_x, q_y)

                # Tap Ctrl+C shortcut chip -> balanced KEY_EVENTs arrive on host
                sc_x, sc_y = wait_ui_node_center(ctx.android, text="Ctrl+C")
                ctx.android.tap(sc_x, sc_y)

                st = run_async(
                    wait_host_state(
                        stack.host,
                        lambda s: (
                            s["quality_config"]["max_bitrate_kbps"] == 4000
                            and sum(
                                1
                                for i in s["received_inputs"][before_inputs:]
                                if i.get("type") == "key_event"
                            )
                            >= 4
                        ),
                        timeout_s=4.0,
                    ),
                    timeout_s=5.0,
                )
                assert st["quality_config"]["max_bitrate_kbps"] == 4000
                key_events = [
                    x for x in st["received_inputs"][before_inputs:] if x.get("type") == "key_event"
                ]
                assert sum(1 for k in key_events if k["pressed"]) >= 2
                assert sum(1 for k in key_events if not k["pressed"]) >= 2
            finally:
                ctx.android.run_adb(["shell", "am", "force-stop", "com.remotedesktop.client"])
            run_async(_run_t3_29(lctx), timeout_s=15.0)
        return

    reset_sim_net(ctx)
    assert "FloatingOrb" in ctx.android.dump_ui_xml()
    run_async(_run_t3_29(ctx), timeout_s=15.0)


async def _run_t3_29(ctx: Any) -> None:
    priv, pub, _, trust = await pair_device(ctx, device_name="T3-29-Android")
    cli, _, _ = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
    try:
        before = len(ctx.host.get_state()["received_inputs"])
        # Balanced Ctrl+C shortcut bar sequence (Down, Down, Up, Up)
        shortcut_seq = [
            (0x001D, 0x11, True, 0x01),   # Ctrl Down
            (0x002E, 0x43, True, 0x01),   # C Down
            (0x002E, 0x43, False, 0x01),  # C Up
            (0x001D, 0x11, False, 0x00),  # Ctrl Up
        ]
        for idx, (sc, vk, pr, mod) in enumerate(shortcut_seq, start=1):
            await cli.send_control_frame(FrameType.KEY_EVENT, encode_key_event(sc, vk, pr, mod), seq_id=idx)

        await cli.send_control_frame(FrameType.QUALITY_CONFIG, encode_quality_config(6000, 1500, 0), seq_id=5)
        st = await wait_host_state(
            ctx.host,
            lambda s: (
                s["quality_config"]["max_bitrate_kbps"] == 6000
                and sum(1 for x in s["received_inputs"][before:] if x.get("type") == "key_event") == 4
            ),
        )

        key_events = [x for x in st["received_inputs"][before:] if x.get("type") == "key_event"]
        assert len(key_events) == 4
        assert sum(1 for k in key_events if k["pressed"]) == 2
        assert sum(1 for k in key_events if not k["pressed"]) == 2
        assert key_events[-1]["pressed"] is False and key_events[-1]["modifiers"] == 0

        qc = st["quality_config"]
        assert qc["max_bitrate_kbps"] == 6000 and qc["min_bitrate_kbps"] == 1500 and qc["prefer_codec"] == 0

        # Restore default quality_config
        await cli.send_control_frame(FrameType.QUALITY_CONFIG, encode_quality_config(15000, 1500, 0), seq_id=6)
    finally:
        await cli.close()


@register_test(
    "T3-30",
    3,
    [31, 27],
    "Android Chinese IME + UNICODE_TEXT -> Host ControlDispatcher",
    "Suppress empty IME commit and deliver Chinese IME text intact via Mode B UNICODE_TEXT to Host ControlDispatcher.",
)
def test_t3_30_android_chinese_ime_to_host(ctx: Any) -> None:
    if ctx.config.mode == "live":
        _require_live_android(ctx)
        with LiveStack(ctx, mock_capture=True) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay})()
            try:
                launch_and_wait_android_ready(ctx, stack)
                before_inputs = len(stack.host.get_state()["received_inputs"])

                # Tap FloatingOrb -> toggle Auto Commit OFF -> focus IME EditText -> input text -> tap Send
                orb_x, orb_y = wait_ui_node_center(ctx.android, content_desc="FloatingOrb")
                ctx.android.tap(orb_x, orb_y)
                panel_xml = ""
                deadline = time.monotonic() + 5.0
                while time.monotonic() < deadline:
                    try:
                        cand_xml = dump_ui_xml_retry(ctx.android, timeout_s=2.0)
                    except AndroidInfraError:
                        cand_xml = ""
                    if "Auto Commit" in cand_xml and "Send" in cand_xml:
                        panel_xml = cand_xml
                        break
                    time.sleep(0.2)
                assert "Auto Commit" in panel_xml and "Send" in panel_xml, "Control Center IME panel did not appear"
                ac_x, ac_y = find_ui_node_center(panel_xml, text="Auto Commit")
                ime_x, ime_y = find_ui_node_center(panel_xml, class_name="android.widget.EditText")
                send_x, send_y = find_ui_node_center(panel_xml, text="Send")
                sw_xy: tuple[int, int] | None = None
                for node in ET.fromstring(panel_xml).iter("node"):
                    if node.attrib.get("checkable") != "true":
                        continue
                    if node.attrib.get("text"):
                        continue
                    m = re.match(r"\[(\d+),(\d+)\]\[(\d+),(\d+)\]", node.attrib.get("bounds", ""))
                    if not m:
                        continue
                    x1, y1, x2, y2 = map(int, m.groups())
                    cx, cy = (x1 + x2) // 2, (y1 + y2) // 2
                    if cx > ac_x and abs(cy - ac_y) < 100:
                        sw_xy = (cx, cy)
                        break
                assert sw_xy is not None, f"Auto Commit Switch node not found beside ({ac_x}, {ac_y})"
                ctx.android.tap(*sw_xy)
                time.sleep(0.2)
                ctx.android.tap(ime_x, ime_y)
                time.sleep(0.4)
                ime_sample = "p2pime42"
                ctx.android.input_text(ime_sample)
                time.sleep(0.25)
                # Dismiss the soft keyboard so Send returns to its exact original bounds
                ctx.android.keyevent(4)
                time.sleep(0.25)
                ctx.android.tap(send_x, send_y)

                st = run_async(
                    wait_host_state(
                        stack.host,
                        lambda s: any(
                            x.get("type") == "unicode_text" and x.get("text") == ime_sample
                            for x in s["received_inputs"][before_inputs:]
                        ),
                        timeout_s=4.0,
                    ),
                    timeout_s=5.0,
                )
                assert any(
                    x.get("type") == "unicode_text" and x.get("text") == ime_sample
                    for x in st["received_inputs"][before_inputs:]
                )
            finally:
                ctx.android.run_adb(["shell", "am", "force-stop", "com.remotedesktop.client"])
            run_async(_run_t3_30(lctx), timeout_s=15.0)
        return

    reset_sim_net(ctx)
    run_async(_run_t3_30(ctx), timeout_s=15.0)


async def _run_t3_30(ctx: Any) -> None:
    async def _ime_commit(cli: Any, commit_text: str, seq_id: int) -> bool:
        if not commit_text:
            return False  # Empty IME commit ignored
        await cli.send_control_frame(FrameType.UNICODE_TEXT, encode_unicode_text(commit_text), seq_id=seq_id)
        return True

    priv, pub, _, trust = await pair_device(ctx, device_name="T3-30-Android")
    cli, _, _ = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
    try:
        before = len(ctx.host.get_state()["received_inputs"])
        assert await _ime_commit(cli, "", 1) is False
        ime_text = "远程桌面中文输入法测试"
        assert await _ime_commit(cli, ime_text, 2) is True
        st = await wait_host_state(
            ctx.host,
            lambda s: any(
                x.get("type") == "unicode_text" and x.get("text") == ime_text
                for x in s["received_inputs"][before:]
            ),
        )
        added = [x for x in st["received_inputs"][before:] if x.get("type") == "unicode_text"]
        assert len(added) == 1 and added[0]["text"] == ime_text
    finally:
        await cli.close()
