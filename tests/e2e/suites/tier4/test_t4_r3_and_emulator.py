"""Tier 4 Explicit R3 Onboarding/Revocation & Android Emulator E2E Scenarios (`T4-06` .. `T4-08`)."""

from __future__ import annotations

import asyncio
import re
import secrets
import shutil
import tempfile
import time
import xml.etree.ElementTree as ET
from pathlib import Path
from typing import Any

from cryptography import x509
from websockets.exceptions import ConnectionClosed

from harness.android_adb import AndroidInfraError
from harness.crypto_proto import (
    FLAG_PING,
    FLAG_PONG,
    FLAG_VIDEO_IDR,
    CryptoError,
    FrameType,
    RelayControlNotice,
    RelayEndpointConfig,
    RelayStatus,
    VideoCodec,
    decode_cursor_state,
    decode_ping_pong,
    decode_video_config,
    decode_video_frame,
    encode_key_event,
    encode_mouse_move_abs,
    encode_ping_pong,
    encode_unicode_text,
)
from harness.registry import register_test
from suites.tier4._common import (
    LiveRelayClient,
    LiveStack,
    LocalCursorCacheModel,
    PinchZoomViewport,
    connect_authenticated_session,
    dump_ui_xml_retry,
    find_ui_node_center,
    launch_and_wait_android_ready,
    next_conn_id,
    open_external_bridge,
    pair_device,
    recv_matching_control,
    require_live_android_device,
    reset_sim_net,
    run_async,
    wait_host_state,
    wait_ui_node_center,
)


@register_test(
    "T4-06",
    4,
    [8, 10, 2, 14],
    "VPS Init & relay_token Rotation",
    "Validate rp-cfg://v1/, 256-bit relay_token, TLS pinning, and immediate rejection (0x02) of rotated-out token.",
)
def test_t4_06_vps_init_and_token_rotation(ctx: Any) -> None:
    if ctx.config.mode == "live":
        assert ctx.config.binaries.probe_rs is not None, "probe-rs binary required in live mode"
        tmp_init = Path(tempfile.mkdtemp(prefix="rp_t406_", dir=str(ctx.config.artifacts_dir)))
        try:
            init_res = LiveRelayClient(ctx.config).init_live_relay(tmp_init)
            combined = init_res.stdout + init_res.stderr
            assert "rp-cfg://v1/" in combined
            assert (tmp_init / "relay.toml").is_file()
            m_uri = re.search(r"(rp-cfg://v1/\S+)", combined)
            assert m_uri is not None, "Missing rp-cfg://v1/ URI in relay-server init output"
            init_ep = RelayEndpointConfig.from_uri(m_uri.group(1))
            assert init_ep.wss_url.endswith("/v1/connect")
            assert len(init_ep.relay_token) >= 32
            assert init_ep.tls_sha256 is not None and len(init_ep.tls_sha256) == 32
        finally:
            shutil.rmtree(tmp_init, ignore_errors=True)

        with LiveStack(ctx) as stack:
            info = stack.relay.get_config()
            ep = RelayEndpointConfig.from_uri(info["cfg_uri"])
            assert ep.wss_url.endswith("/v1/connect")
            assert len(ep.relay_token) >= 32
            assert ep.tls_sha256 is not None and len(ep.tls_sha256) == 32
            orig_tok = ep.relay_token

            async def _live() -> None:
                # 1. Verify leaf cert SANs cover localhost, 127.0.0.1, 10.0.2.2
                c_san = stack.relay.make_wss_client(conn_id=next_conn_id(), leg="direct")
                try:
                    st_san, _ = await c_san.connect_control()
                    assert st_san in (RelayStatus.REGISTERED_WAITING, RelayStatus.PEER_PAIRED)
                    ssl_obj = c_san.ws_ctrl.transport.get_extra_info("ssl_object")
                    cert = x509.load_der_x509_certificate(ssl_obj.getpeercert(binary_form=True))
                    san = cert.extensions.get_extension_for_class(x509.SubjectAlternativeName).value
                    san_strs = {str(v.value) for v in san}
                    for expected in ("localhost", "127.0.0.1", "10.0.2.2"):
                        assert expected in san_strs, f"Missing SAN {expected} in {san_strs}"
                finally:
                    await c_san.close()

                # 2. Verify probe-rs wss-probe valid pin & flipped bad-pin rejection
                probe_ok = await asyncio.to_thread(
                    stack.relay.run_probe_rs,
                    [
                        "wss-probe",
                        "--url",
                        ep.wss_url,
                        "--room-id",
                        info["room_id"],
                        "--relay-token",
                        orig_tok,
                        "--conn-id",
                        str(next_conn_id()),
                        "--role",
                        "1",
                        "--channel",
                        "0",
                        "--tls-sha256-hex",
                        ep.tls_sha256.hex(),
                    ],
                )
                assert probe_ok["ok"] is True
                bad_hash = (bytes([ep.tls_sha256[0] ^ 0xFF]) + ep.tls_sha256[1:]).hex()
                try:
                    await asyncio.to_thread(
                        stack.relay.run_probe_rs,
                        [
                            "wss-probe",
                            "--url",
                            ep.wss_url,
                            "--room-id",
                            info["room_id"],
                            "--relay-token",
                            orig_tok,
                            "--conn-id",
                            str(next_conn_id()),
                            "--role",
                            "1",
                            "--channel",
                            "0",
                            "--tls-sha256-hex",
                            bad_hash,
                        ],
                    )
                    raise AssertionError("Expected wss-probe with wrong tls_sha256 to fail")
                except RuntimeError:
                    pass

                # 3. Keep an active E2EE session open during rotate_token(kick_existing=True)
                lctx = type("Ctx", (), {"relay": stack.relay})()
                h_ws, c_ws, _ = await open_external_bridge(lctx, bind_media=True)
                try:
                    await c_ws.send_control_frame(
                        FrameType.PING_PONG, encode_ping_pong(111), flags=FLAG_PING, seq_id=1
                    )
                    _, h_hdr, h_body = await recv_matching_control(h_ws, FrameType.PING_PONG)
                    await h_ws.send_control_frame(
                        FrameType.PING_PONG, h_body, flags=FLAG_PONG, seq_id=h_hdr.seq_id
                    )
                    _, c_hdr, c_body = await recv_matching_control(
                        c_ws,
                        FrameType.PING_PONG,
                        predicate=lambda h, b: (h.flags & FLAG_PONG) == FLAG_PONG and decode_ping_pong(b) == 111,
                    )
                    assert c_hdr.frame_type == FrameType.PING_PONG and decode_ping_pong(c_body) == 111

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
                    assert kicked, "Expected active client session to be kicked on rotate_token --kick-existing"
                finally:
                    await h_ws.close()
                    await c_ws.close()

                # 4. Old token rejected with AUTH_REJECTED on BOTH Control and Media
                c_old_ctrl = stack.relay.make_wss_client(relay_token=orig_tok, conn_id=next_conn_id())
                try:
                    st_old, _ = await c_old_ctrl.connect_control()
                    assert st_old == RelayStatus.AUTH_REJECTED
                finally:
                    await c_old_ctrl.close()

                c_old_media = stack.relay.make_wss_client(relay_token=orig_tok, conn_id=next_conn_id())
                try:
                    st_old_m, _ = await c_old_media.connect_media()
                    assert st_old_m == RelayStatus.AUTH_REJECTED
                finally:
                    await c_old_media.close()

                # 5. New token completes full E2EE handshake + PING_PONG
                h2, c2, _ = await open_external_bridge(lctx, bind_media=True)
                try:
                    await c2.send_control_frame(
                        FrameType.PING_PONG, encode_ping_pong(222), flags=FLAG_PING, seq_id=1
                    )
                    _, h2_hdr, h2_body = await recv_matching_control(h2, FrameType.PING_PONG)
                    await h2.send_control_frame(
                        FrameType.PING_PONG, h2_body, flags=FLAG_PONG, seq_id=h2_hdr.seq_id
                    )
                    _, c2_hdr, c2_body = await recv_matching_control(
                        c2,
                        FrameType.PING_PONG,
                        predicate=lambda h, b: (h.flags & FLAG_PONG) == FLAG_PONG and decode_ping_pong(b) == 222,
                    )
                    assert c2_hdr.frame_type == FrameType.PING_PONG and decode_ping_pong(c2_body) == 222
                finally:
                    await h2.close()
                    await c2.close()

            run_async(_live(), timeout_s=20.0)
        return

    reset_sim_net(ctx)
    info = ctx.relay.get_config()
    orig_tok = info["relay_token"]
    try:
        ep = RelayEndpointConfig.from_uri(info["cfg_uri"])
        assert ep.wss_url.endswith("/v1/connect")
        assert len(ep.relay_token) >= 32
        assert ep.tls_sha256 is not None and len(ep.tls_sha256) == 32

        async def _flow() -> None:
            priv, pub, _, trust = await pair_device(ctx, device_name="T4-06-VPS")
            c1, _, _ = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
            try:
                await c1.send_control_frame(FrameType.PING_PONG, encode_ping_pong(111), flags=FLAG_PING, seq_id=1)
                _, phdr, pbody = await recv_matching_control(
                    c1,
                    FrameType.PING_PONG,
                    predicate=lambda h, b: (h.flags & FLAG_PONG) == FLAG_PONG and decode_ping_pong(b) == 111,
                )
                assert phdr.frame_type == FrameType.PING_PONG and decode_ping_pong(pbody) == 111

                new_tok = secrets.token_hex(16)
                ctx.relay.rotate_token(new_token=new_tok, kick_existing=True)

                # Old active session kicked & old token immediately gets AUTH_REJECTED (0x02)
                c_old = ctx.relay.make_wss_client(relay_token=orig_tok, conn_id=next_conn_id())
                try:
                    st_old, _ = await c_old.connect_control()
                    assert st_old == RelayStatus.AUTH_REJECTED
                finally:
                    await c_old.close()

                # New token connects cleanly
                c_new, _, _ = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
                try:
                    await c_new.send_control_frame(FrameType.PING_PONG, encode_ping_pong(222), flags=FLAG_PING, seq_id=1)
                    _, nhdr, nbody = await recv_matching_control(
                        c_new,
                        FrameType.PING_PONG,
                        predicate=lambda h, b: (h.flags & FLAG_PONG) == FLAG_PONG and decode_ping_pong(b) == 222,
                    )
                    assert nhdr.frame_type == FrameType.PING_PONG and decode_ping_pong(nbody) == 222
                finally:
                    await c_new.close()
            finally:
                await c1.close()

        run_async(_flow(), timeout_s=15.0)
    finally:
        ctx.relay.rotate_token(new_token=orig_tok, kick_existing=False)


@register_test(
    "T4-07",
    4,
    [9, 6, 11, 18],
    "First-Time Pairing, Reconnect Key Rotation & Revocation",
    "Pair via rp-pair://v1/, verify Session#1 != Session#2 keys, revoke mid-session -> immediate kill + AUTH_REJECT (403).",
)
def test_t4_07_pairing_key_rotation_and_revocation(ctx: Any) -> None:
    if ctx.config.mode == "live":
        with LiveStack(ctx) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay})()
            run_async(_run_t4_07(lctx), timeout_s=15.0)
        return

    reset_sim_net(ctx)
    run_async(_run_t4_07(ctx), timeout_s=15.0)


async def _run_t4_07(ctx: Any) -> None:
    # 1. Pair once via rp-pair:// (consumes 1-time code)
    priv, pub, dev_id, trust = await pair_device(ctx, device_name="T4-07-User")

    # 2. Session #1
    c1, keys1, _ = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
    await c1.send_control_frame(FrameType.PING_PONG, encode_ping_pong(10), flags=FLAG_PING, seq_id=1)
    _, phdr1, p1 = await recv_matching_control(
        c1,
        FrameType.PING_PONG,
        predicate=lambda h, b: (h.flags & FLAG_PONG) == FLAG_PONG and decode_ping_pong(b) == 10,
    )
    assert phdr1.frame_type == FrameType.PING_PONG and decode_ping_pong(p1) == 10
    await c1.close()

    # 3. Reconnect Session #2 -> all 5 keys distinct
    c2, keys2, _ = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
    try:
        assert keys2.master != keys1.master
        assert keys2.k_h2c_ctrl != keys1.k_h2c_ctrl
        assert keys2.k_c2h_ctrl != keys1.k_c2h_ctrl
        assert keys2.k_h2c_media != keys1.k_h2c_media
        assert keys2.k_c2h_media != keys1.k_c2h_media

        # 4. Revoke device mid-session -> kills Session #2 immediately
        rev = ctx.host.revoke_device(dev_id)
        assert rev["revoked"] is True
        assert any(d["device_id"] == dev_id and d["revoked"] is True for d in ctx.host.list_devices())

        deadline = asyncio.get_running_loop().time() + 3.0
        terminated = False
        while asyncio.get_running_loop().time() < deadline:
            rem = max(0.05, deadline - asyncio.get_running_loop().time())
            try:
                _, hdr, _ = await asyncio.wait_for(c2.recv_control_frame(), timeout=rem)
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
                    await asyncio.wait_for(c2.ws_ctrl.recv(), timeout=1.0)
                except (ConnectionClosed, ConnectionError, EOFError):
                    pass
                terminated = True
                break
            except (ConnectionClosed, ConnectionError, EOFError):
                terminated = True
                break
        assert terminated, "Expected Session #2 socket to close upon revocation"

        # 5. Session #3 rejected with AUTH_REJECT (403)
        c3 = ctx.relay.make_wss_client(conn_id=next_conn_id())
        try:
            await c3.connect_control_paired()
            try:
                await c3.perform_e2ee_auth(priv, pub, trust)
                raise AssertionError("Expected AUTH_REJECT (403) on Session #3")
            except CryptoError as exc:
                assert "403" in str(exc) or "AUTH_REJECT" in str(exc) or "DeviceRevoked" in str(exc)
        finally:
            await c3.close()
    finally:
        await c2.close()


@register_test(
    "T4-08",
    4,
    [28, 29, 30, 31, 20, 23],
    "Full Local Android Emulator E2E",
    "10.0.2.2 -> sim-net -> relay -> host (MockCapturer): MediaCodec + Pillow color-bar, LocalCursorOverlay, zoom/touch, shortcut & Chinese IME.",
    tags=["android"],
)
def test_t4_08_full_local_android_emulator_e2e(ctx: Any) -> None:
    if ctx.config.mode == "live":
        require_live_android_device(ctx)
        with LiveStack(ctx, mock_capture=True) as stack:
            assert ctx.android.emulator_host_loopback() == "10.0.2.2"
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay, "android": ctx.android})()
            try:
                launch_and_wait_android_ready(ctx, stack, timeout_s=45.0)
                ui_xml = dump_ui_xml_retry(ctx.android)
                for node in ("Connected", "RemoteSurfaceView", "LocalCursorOverlay", "FloatingOrb"):
                    assert node in ui_xml, f"Missing UI node {node} in live dump_ui_xml()"
                assert ctx.android.dumpsys_mediacodec_active() is True
                frame_res = ctx.android.verify_non_black_frame(min_unique_colors=3)
                assert frame_res["passed"] is True and frame_res["unique_colors"] >= 3

                before_inputs = len(stack.host.get_state()["received_inputs"])
                # 1. Trackpad swipe + tap -> mouse_move_rel + mouse_button on host
                ctx.android.swipe(320, 600, 620, 780, duration_ms=180)
                ctx.android.tap(480, 650)
                run_async(
                    wait_host_state(
                        stack.host,
                        lambda s: (
                            any(i.get("type") == "mouse_move_rel" for i in s["received_inputs"][before_inputs:])
                            and any(i.get("type") == "mouse_button" for i in s["received_inputs"][before_inputs:])
                        ),
                        timeout_s=4.0,
                    ),
                    timeout_s=5.0,
                )

                # 2. FloatingOrb -> Direct Touch -> Close Panel -> tap -> touch_event on host
                orb_x, orb_y = wait_ui_node_center(ctx.android, content_desc="FloatingOrb")
                ctx.android.tap(orb_x, orb_y)
                dt_x, dt_y = wait_ui_node_center(ctx.android, text="Direct Touch")
                ctx.android.tap(dt_x, dt_y)
                close_x, close_y = wait_ui_node_center(ctx.android, content_desc="Close Panel")
                ctx.android.tap(close_x, close_y)
                time.sleep(0.3)
                ctx.android.tap(450, 700)
                run_async(
                    wait_host_state(
                        stack.host,
                        lambda s: any(i.get("type") == "touch_event" for i in s["received_inputs"][before_inputs:]),
                        timeout_s=4.0,
                    ),
                    timeout_s=5.0,
                )

                # 3. FloatingOrb -> Ctrl+C shortcut + Auto Commit OFF + EditText + Send -> key_event & unicode_text
                orb_x, orb_y = wait_ui_node_center(ctx.android, content_desc="FloatingOrb")
                ctx.android.tap(orb_x, orb_y)
                sc_x, sc_y = wait_ui_node_center(ctx.android, text="Ctrl+C")
                ctx.android.tap(sc_x, sc_y)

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
                assert "Auto Commit" in panel_xml and "Send" in panel_xml, "Control Center IME panel missing"
                ac_x, ac_y = find_ui_node_center(panel_xml, text="Auto Commit")
                ime_x, ime_y = find_ui_node_center(panel_xml, class_name="android.widget.EditText")
                send_x, send_y = find_ui_node_center(panel_xml, text="Send")
                sw_xy: tuple[int, int] | None = None
                for node in ET.fromstring(panel_xml).iter("node"):
                    if node.attrib.get("checkable") != "true" or node.attrib.get("text"):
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
                ctx.android.input_text("e2e_ok")
                time.sleep(0.25)
                ctx.android.keyevent(4)
                time.sleep(0.25)
                ctx.android.tap(send_x, send_y)

                st_end = run_async(
                    wait_host_state(
                        stack.host,
                        lambda s: (
                            any(i.get("type") == "key_event" for i in s["received_inputs"][before_inputs:])
                            and any(
                                i.get("type") == "unicode_text" and i.get("text") == "e2e_ok"
                                for i in s["received_inputs"][before_inputs:]
                            )
                        ),
                        timeout_s=5.0,
                    ),
                    timeout_s=6.0,
                )
                added = st_end["received_inputs"][before_inputs:]
                assert any(i.get("type") == "key_event" for i in added)
                assert any(i.get("type") == "unicode_text" and i.get("text") == "e2e_ok" for i in added)
            finally:
                ctx.android.run_adb(["shell", "am", "force-stop", "com.remotedesktop.client"])
            # 4. Also verify 10.0.2.2 SAN, PinchZoomViewport + Chinese UTF-8 UNICODE_TEXT wire roundtrip
            run_async(_run_t4_08_wire(lctx, is_live=True), timeout_s=20.0)
        return

    reset_sim_net(ctx)
    assert ctx.android.emulator_host_loopback() == "10.0.2.2"
    run_async(_run_t4_08_wire(ctx, is_live=False), timeout_s=20.0)


async def _run_t4_08_wire(ctx: Any, *, is_live: bool = False) -> None:
    priv, pub, _, trust = await pair_device(ctx, device_name="T4-08-Emulator")
    cli, _, frames = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
    try:
        # Verify TLS cert covers 10.0.2.2 for Android Emulator pinning
        ssl_obj = cli.ws_ctrl.transport.get_extra_info("ssl_object")
        cert = x509.load_der_x509_certificate(ssl_obj.getpeercert(binary_form=True))
        san = cert.extensions.get_extension_for_class(x509.SubjectAlternativeName).value
        assert "10.0.2.2" in {str(v.value) for v in san}

        # Verify MediaPipeline H.264 VIDEO_CONFIG + IDR + MediaCodec + Pillow non-black color-bar check
        vcfg = decode_video_config(frames[0][2])
        assert vcfg["codec_id"] == VideoCodec.H264 and vcfg["width"] > 0 and vcfg["height"] > 0
        assert (frames[1][1].flags & FLAG_VIDEO_IDR) == 1
        assert decode_video_frame(frames[1][2]).startswith(b"\x00\x00\x00\x01\x65")

        if not is_live:
            assert vcfg["width"] == 1920
            assert ctx.android.dumpsys_mediacodec_active() is True
            frame_check = ctx.android.verify_non_black_frame(min_unique_colors=3)
            assert frame_check["passed"] is True and frame_check["unique_colors"] >= 3
            ui_xml = ctx.android.dump_ui_xml()
            for node in ("Connected", "RemoteSurfaceView", "LocalCursorOverlay", "FloatingOrb"):
                assert node in ui_xml, f"Missing UI node {node} in dump_ui_xml()"

        # Exercise LocalCursorOverlay + PinchZoomViewport + Shortcut + Chinese IME end-to-end
        before = len(ctx.host.get_state()["received_inputs"])
        vp = PinchZoomViewport(1080.0, 1920.0)
        vp.set_viewport(scale=2.0, pan_x=-120.0, pan_y=-80.0)
        nx, ny = vp.map_to_normalized(540.0, 960.0)

        cursor = LocalCursorCacheModel()
        cursor.apply_local_delta(nx - cursor.x, ny - cursor.y)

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

        await cli.send_control_frame(FrameType.KEY_EVENT, encode_key_event(0x001D, 0x11, True, 0x01), seq_id=2)
        await cli.send_control_frame(FrameType.KEY_EVENT, encode_key_event(0x001D, 0x11, False, 0x00), seq_id=3)
        await cli.send_control_frame(FrameType.UNICODE_TEXT, encode_unicode_text("端到端测试"), seq_id=4)
        st = await wait_host_state(
            ctx.host,
            lambda s: (
                any(i.get("type") == "mouse_move_abs" and i.get("x") == nx for i in s["received_inputs"][before:])
                and any(
                    i.get("type") == "unicode_text" and i.get("text") == "端到端测试"
                    for i in s["received_inputs"][before:]
                )
            ),
        )

        added = st["received_inputs"][before:]
        assert any(i.get("type") == "mouse_move_abs" and i.get("x") == nx for i in added)
        assert any(i.get("type") == "unicode_text" and i.get("text") == "端到端测试" for i in added)
    finally:
        await cli.close()
