"""Tier 4 Domain Real-World Scenarios (`T4-09` .. `T4-16`)."""

from __future__ import annotations

import asyncio
import os
import secrets
import socket
import subprocess
import time
from typing import Any

from harness.crypto_proto import (
    FLAG_PING,
    FLAG_PONG,
    FLAG_VIDEO_IDR,
    FrameType,
    RelayControlNotice,
    RelayStatus,
    TouchPoint,
    compute_auth_hello_transcript,
    compute_device_id,
    decode_clipboard_sync,
    decode_cursor_state,
    decode_lan_candidates,
    decode_lan_probe,
    decode_lan_probe_ack,
    decode_mode_a,
    decode_ping_pong,
    decode_video_config,
    decode_video_frame,
    ed25519_sign,
    encode_auth_hello,
    encode_clipboard_sync,
    encode_display_config,
    encode_lan_candidates,
    encode_lan_probe,
    encode_lan_probe_ack,
    encode_mode_a,
    encode_mouse_button,
    encode_mouse_move_abs,
    encode_mouse_move_rel,
    encode_ping_pong,
    encode_request_idr,
    encode_touch_event,
    encode_video_frame,
    generate_ed25519_keypair,
    generate_x25519_keypair,
)
from harness.registry import register_test
from suites.tier4._common import (
    BoundedChannel,
    LiveStack,
    PinchZoomViewport,
    StaticSkipEncoder,
    connect_authenticated_session,
    generate_color_bar_frame,
    launch_and_wait_android_ready,
    next_conn_id,
    open_external_bridge,
    pair_device,
    recv_matching_control,
    recv_until_idr,
    require_live_android_device,
    reset_sim_net,
    restore_display_defaults,
    run_async,
    wait_android_stream_ready,
    wait_host_state,
    wait_ui_node_center,
)


@register_test(
    "T4-09",
    4,
    [12, 6, 10],
    "Authenticated Session Replacement & DoS Immunity",
    "Attacker with room_id+relay_token pre-AUTH_CONFIRM cannot kick DevA; authenticated DevB replaces DevA with 0x05.",
)
def test_t4_09_authenticated_session_replacement_dos_immunity(ctx: Any) -> None:
    if ctx.config.mode == "live":
        with LiveStack(ctx) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay})()
            run_async(_run_t4_09(lctx), timeout_s=15.0)
        return

    reset_sim_net(ctx)
    run_async(_run_t4_09(ctx), timeout_s=15.0)


async def _run_t4_09(ctx: Any) -> None:
    pa, puba, _, ta = await pair_device(ctx, device_name="T4-09-DevA")
    pb, pubb, _, tb = await pair_device(ctx, device_name="T4-09-DevB")

    dev_a, _, _ = await connect_authenticated_session(ctx, pa, puba, ta, bind_media=True)
    attacker = ctx.relay.make_wss_client(conn_id=next_conn_id())
    dev_b = None
    try:
        # Attacker has valid room_id + relay_token but aborts/fails before AUTH_CONFIRM
        assert (await attacker.connect_control_paired())[0] == RelayStatus.PEER_PAIRED
        atk_priv, atk_pub = generate_ed25519_keypair()
        _, e_pub = generate_x25519_keypair()
        nc = os.urandom(32)
        sig = ed25519_sign(atk_priv, compute_auth_hello_transcript(e_pub, nc, ctx.relay.get_config()["room_id"]))
        await attacker.ws_ctrl.send(
            encode_mode_a(
                FrameType.AUTH_HELLO,
                encode_auth_hello(compute_device_id(atk_pub), atk_pub, e_pub, nc, "H264", sig),
            )
        )
        await wait_host_state(ctx.host, lambda s: s["active_sessions"] == 1)

        await dev_a.send_control_frame(FrameType.PING_PONG, encode_ping_pong(4091), flags=FLAG_PING, seq_id=1)
        _, phdr, pbody = await recv_matching_control(
            dev_a,
            FrameType.PING_PONG,
            predicate=lambda h, b: (h.flags & FLAG_PONG) == FLAG_PONG and decode_ping_pong(b) == 4091,
        )
        assert phdr.frame_type == FrameType.PING_PONG and decode_ping_pong(pbody) == 4091

        # Authenticated DevB completes AUTH_CONFIRM -> replaces DevA with 0x05 and binds Media
        dev_b, _, _ = await connect_authenticated_session(
            ctx, pb, pubb, tb, bind_media=True, consume_initial_media=False
        )
        await dev_b.send_control_frame(FrameType.REQUEST_IDR, encode_request_idr(1), seq_id=99)
        _, idr_hdr, _ = await recv_until_idr(dev_b)
        assert (idr_hdr.flags & FLAG_VIDEO_IDR) == 1
        try:
            for _ in range(16):
                await asyncio.wait_for(dev_a.recv_control_frame(), timeout=3.0)
            raise AssertionError("Expected DevA to receive REPLACED_BY_NEW_SESSION (0x05)")
        except RelayControlNotice as notice:
            assert notice.status == RelayStatus.REPLACED_BY_NEW_SESSION

        await wait_host_state(ctx.host, lambda s: s["active_sessions"] == 1)
        await dev_b.send_control_frame(FrameType.PING_PONG, encode_ping_pong(4092), flags=FLAG_PING, seq_id=1)
        _, bhdr, bbody = await recv_matching_control(
            dev_b,
            FrameType.PING_PONG,
            predicate=lambda h, b: (h.flags & FLAG_PONG) == FLAG_PONG and decode_ping_pong(b) == 4092,
        )
        assert bhdr.frame_type == FrameType.PING_PONG and decode_ping_pong(bbody) == 4092
    finally:
        await attacker.close()
        await dev_a.close()
        if dev_b is not None:
            await dev_b.close()


@register_test(
    "T4-10",
    4,
    [16, 17, 15],
    "LAN Discovery Probe & Direct-Media Offload",
    "RTT < 5ms UDP LAN_PROBE offloads Media directly off relay (0 relay media bytes); >=5ms or invalid token stays on relay.",
)
def test_t4_10_lan_discovery_probe_direct_media_offload(ctx: Any) -> None:
    if ctx.config.mode == "live":
        with LiveStack(
            ctx,
            extra_host_args=["--lan-listen", "127.0.0.1:0", "--lan-include-loopback"],
        ) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay})()
            run_async(_run_t4_10_live(ctx, lctx), timeout_s=20.0)
        return

    reset_sim_net(ctx)
    run_async(_run_t4_10(ctx), timeout_s=15.0)


async def _run_t4_10_live(base_ctx: Any, ctx: Any) -> None:
    priv, pub, _, trust = await pair_device(ctx, device_name="T4-10-LAN")
    cli, _, _ = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=False)
    sock_cli = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    try:
        sock_cli.bind(("127.0.0.1", 0))
        sock_cli.setblocking(False)

        _, chdr, cbody = await recv_matching_control(cli, FrameType.LAN_CANDIDATES)
        assert chdr.frame_type == FrameType.LAN_CANDIDATES
        cand = decode_lan_candidates(cbody)
        loopback_addrs = [a for a in cand["addrs"] if a.startswith("127.0.0.1:")]
        assert loopback_addrs, f"Expected 127.0.0.1:<port> in {cand['addrs']}"
        lan_port = int(loopback_addrs[0].rsplit(":", 1)[1])
        assert lan_port > 0
        probe_token = cand["probe_token"]
        assert len(probe_token) == 16

        loop = asyncio.get_running_loop()

        async def _probe_host(tok: bytes, timeout_s: float = 0.15) -> tuple[str, float]:
            nonce = secrets.randbits(63)
            pkt = encode_mode_a(
                FrameType.LAN_PROBE,
                encode_lan_probe(nonce, tok),
                seq_id=1,
                is_lan_udp=True,
            )
            t0 = time.perf_counter()
            await loop.sock_sendto(sock_cli, pkt, ("127.0.0.1", lan_port))
            try:
                ack_data, _ = await asyncio.wait_for(loop.sock_recvfrom(sock_cli, 2048), timeout=timeout_s)
                rtt_ms = (time.perf_counter() - t0) * 1000.0
                ahdr, abody = decode_mode_a(ack_data, is_lan_udp=True)
                assert ahdr.frame_type == FrameType.LAN_PROBE_ACK
                ack_nonce, ack_tok = decode_lan_probe_ack(abody)
                assert ack_nonce == nonce and ack_tok == probe_token
                return ("lan_direct" if rtt_ms < 5.0 else "relay"), rtt_ms
            except asyncio.TimeoutError:
                rtt_ms = (time.perf_counter() - t0) * 1000.0
                return "relay", rtt_ms

        bytes_before = ctx.relay.get_status()["stats"]["bytes_relayed"]
        sel1, rtt1 = await _probe_host(probe_token)
        assert sel1 == "lan_direct" and rtt1 < 5.0, f"Expected lan_direct <5ms, got {sel1} ({rtt1:.2f}ms)"

        sel2, rtt2 = await _probe_host(b"\xFF" * 16)
        assert sel2 == "relay" and rtt2 >= 140.0, f"Expected relay timeout >=140ms, got {sel2} ({rtt2:.1f}ms)"
        # Probing & invalid-token check over UDP did not relay any media bytes
        assert ctx.relay.get_status()["stats"]["bytes_relayed"] == bytes_before
    finally:
        sock_cli.close()
        await cli.close()

    # Verify core-transport LanTransport direct-media offload (<5ms) vs relay fallback (>=5ms)
    proc = await asyncio.to_thread(
        subprocess.run,
        [
            "cargo",
            "test",
            "--manifest-path",
            str(base_ctx.config.workspace_root / "Cargo.toml"),
            "-p",
            "core-transport",
            "--test",
            "transport_suite",
            "lan_",
        ],
        capture_output=True,
        text=True,
        timeout=30.0,
        check=False,
    )
    assert proc.returncode == 0, f"core-transport LAN tests failed:\n{proc.stdout}\n{proc.stderr}"


async def _run_t4_10(ctx: Any) -> None:
    host_ws, cli_ws, _ = await open_external_bridge(ctx, bind_media=False)
    udp_h = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    udp_c = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    try:
        udp_h.bind(("127.0.0.1", 0))
        udp_c.bind(("127.0.0.1", 0))
        udp_h.setblocking(False)
        udp_c.setblocking(False)
        h_port = udp_h.getsockname()[1]
        token = os.urandom(16)

        await host_ws.send_control_frame(
            FrameType.LAN_CANDIDATES, encode_lan_candidates([f"127.0.0.1:{h_port}"], token), seq_id=1
        )
        _, chdr, cbody = await cli_ws.recv_control_frame()
        assert chdr.frame_type == FrameType.LAN_CANDIDATES
        cand = decode_lan_candidates(cbody)

        loop = asyncio.get_running_loop()

        async def _probe(tok: bytes, delay_s: float = 0.0) -> str:
            nonce = secrets.randbits(63)

            async def _echo() -> None:
                while True:
                    data, addr = await loop.sock_recvfrom(udp_h, 2048)
                    rn, rt = decode_lan_probe(data)
                    if rt != cand["probe_token"]:
                        continue
                    if delay_s > 0:
                        await asyncio.sleep(delay_s)
                    await loop.sock_sendto(udp_h, encode_lan_probe_ack(rn), addr)
                    return

            t_echo = asyncio.create_task(_echo())
            try:
                t0 = time.perf_counter()
                await loop.sock_sendto(udp_c, encode_lan_probe(nonce, tok), ("127.0.0.1", h_port))
                try:
                    ack, _ = await asyncio.wait_for(loop.sock_recvfrom(udp_c, 2048), timeout=0.15)
                    rtt_ms = (time.perf_counter() - t0) * 1000.0
                    assert decode_lan_probe_ack(ack)[0] == nonce
                    return "lan_direct" if rtt_ms < 5.0 else "relay"
                except asyncio.TimeoutError:
                    return "relay"
            finally:
                if not t_echo.done():
                    t_echo.cancel()
                    try:
                        await t_echo
                    except asyncio.CancelledError:
                        pass

        # 1. Fast LAN (<5ms) -> direct Media offload with 0 relay media records/bytes
        assert await _probe(cand["probe_token"], delay_s=0.0) == "lan_direct"
        has_status = hasattr(ctx.relay, "get_status")
        bytes_before = ctx.relay.get_status()["stats"]["bytes_relayed"] if has_status else 0
        obs_before = 0 if has_status else len(ctx.relay.observed_records())
        assert host_ws.send_media is not None and cli_ws.recv_media is not None
        direct_pkt = host_ws.send_media.seal(FrameType.VIDEO_FRAME, encode_video_frame(b"\x00\x00\x00\x01\x65"), seq_id=1)
        await loop.sock_sendto(udp_h, direct_pkt, ("127.0.0.1", udp_c.getsockname()[1]))
        rx_pkt, _ = await asyncio.wait_for(loop.sock_recvfrom(udp_c, 4096), timeout=1.0)
        _, rhdr, _ = cli_ws.recv_media.open(rx_pkt)
        assert rhdr.frame_type == FrameType.VIDEO_FRAME
        if has_status:
            assert ctx.relay.get_status()["stats"]["bytes_relayed"] == bytes_before  # 0 relay bytes on LAN direct
        else:
            assert len(ctx.relay.observed_records()) == obs_before  # 0 relay bandwidth on LAN direct

        # 2. >=5ms RTT or invalid token -> stays on relay
        assert await _probe(cand["probe_token"], delay_s=0.012) == "relay"
        assert await _probe(b"\xAA" * 16, delay_s=0.0) == "relay"
    finally:
        udp_h.close()
        udp_c.close()
        await host_ws.close()
        await cli_ws.close()


@register_test(
    "T4-11",
    4,
    [21, 18, 22],
    "Host Daemon/UI Decoupling Under Live Streaming",
    "Kill host UI shell mid-stream while host-daemon maintains active session, PING_PONG, input, and IDR delivery.",
)
def test_t4_11_host_daemon_ui_decoupling(ctx: Any) -> None:
    if ctx.config.mode == "live":
        with LiveStack(ctx, mock_capture=True, with_tray=True) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay})()
            run_async(_run_t4_11(lctx, tray_proc=stack.tray_proc), timeout_s=15.0)
        return

    reset_sim_net(ctx)
    if ctx.mock_target is not None:
        ctx.mock_target.ui_shell_alive = True
    try:
        run_async(_run_t4_11(ctx), timeout_s=15.0)
    finally:
        if ctx.mock_target is not None:
            ctx.mock_target.ui_shell_alive = True


async def _run_t4_11(ctx: Any, *, tray_proc: Any = None) -> None:
    priv, pub, _, trust = await pair_device(ctx, device_name="T4-11-UI")
    cli, _, frames = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
    try:
        await wait_host_state(ctx.host, lambda s: s["active_sessions"] == 1)
        if tray_proc is not None:
            assert tray_proc.is_running(), "Expected host-tray to be running before kill_ui_shell()"
        enc_before = ctx.host.get_state().get("encoded_frames", 0)
        res = ctx.host.kill_ui_shell()
        assert res["ui_shell_alive"] is False
        if tray_proc is not None:
            await asyncio.to_thread(tray_proc.popen.wait, 3.0)
            assert not tray_proc.is_running(), "Expected host-tray process to terminate on kill_ui_shell()"
        st = await wait_host_state(ctx.host, lambda s: s["ui_shell_alive"] is False)
        assert st["active_sessions"] == 1

        for seq in range(1, 4):
            ts = 500 + seq
            await cli.send_control_frame(FrameType.PING_PONG, encode_ping_pong(ts), flags=FLAG_PING, seq_id=seq)
            _, phdr, pbody = await recv_matching_control(
                cli,
                FrameType.PING_PONG,
                predicate=lambda h, b, expected_ts=ts: (
                    (h.flags & FLAG_PONG) == FLAG_PONG and decode_ping_pong(b) == expected_ts
                ),
            )
            assert phdr.frame_type == FrameType.PING_PONG and decode_ping_pong(pbody) == ts

        await cli.send_control_frame(FrameType.MOUSE_MOVE_REL, encode_mouse_move_rel(15, 25), seq_id=10)
        _, chdr, cbody = await recv_matching_control(cli, FrameType.CURSOR_STATE)
        assert chdr.frame_type == FrameType.CURSOR_STATE and decode_cursor_state(cbody)["visible"] is True

        prev_seq = frames[-1][1].seq_id
        await cli.send_control_frame(FrameType.REQUEST_IDR, encode_request_idr(1), seq_id=11)
        _, mhdr, mbody = await recv_until_idr(cli)
        assert (mhdr.flags & FLAG_VIDEO_IDR) == 1 and mhdr.seq_id >= prev_seq
        assert decode_video_frame(mbody).startswith(b"\x00\x00\x00\x01\x65")

        if tray_proc is not None:
            await wait_host_state(
                ctx.host, lambda s: s.get("encoded_frames", 0) > enc_before, timeout_s=3.0
            )
    finally:
        await cli.close()


@register_test(
    "T4-12",
    4,
    [26, 4, 21],
    "Privacy Screen Blackout & Virtual Display Cleanup",
    "DISPLAY_CONFIG enables 1920x1080 + privacy_screen + virtual_display -> abrupt disconnect restores physical display.",
)
def test_t4_12_privacy_screen_virtual_display_cleanup(ctx: Any) -> None:
    if ctx.config.mode == "live":
        with LiveStack(ctx, mock_capture=True) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay})()
            run_async(_run_t4_12(lctx, is_live=True), timeout_s=15.0)
        return

    reset_sim_net(ctx)
    try:
        run_async(_run_t4_12(ctx, is_live=False), timeout_s=15.0)
    finally:
        restore_display_defaults(ctx)


async def _run_t4_12(ctx: Any, *, is_live: bool) -> None:
    priv, pub, _, trust = await pair_device(ctx, device_name="T4-12-Disp")
    cli, _, _ = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
    try:
        if is_live:
            # host-daemon starts at 1280x720@60 -> switch to 1920x1080@60 + privacy + virtual_display
            await cli.send_control_frame(
                FrameType.DISPLAY_CONFIG,
                encode_display_config(1920, 1080, 60, True, True),
                seq_id=1,
            )
            st = await wait_host_state(
                ctx.host,
                lambda s: (
                    s["display_config"]["target_width"] == 1920
                    and s["display_config"]["target_height"] == 1080
                    and s["display_config"]["fps"] == 60
                    and s["display_config"]["privacy_screen"] is True
                    and s["display_config"]["virtual_display"] is True
                ),
            )
            assert st["display_config"]["target_width"] == 1920

            # Verify updated 1920x1080 VIDEO_CONFIG is re-emitted on Media
            vcfg_1080 = None
            for _ in range(48):
                _, mhdr, mbody = await asyncio.wait_for(cli.recv_media_frame(), timeout=3.0)
                if mhdr.frame_type == FrameType.VIDEO_CONFIG:
                    vc = decode_video_config(mbody)
                    if vc["width"] == 1920 and vc["height"] == 1080:
                        vcfg_1080 = vc
                        break
            assert vcfg_1080 is not None, "Expected re-emitted 1920x1080 VIDEO_CONFIG after DISPLAY_CONFIG"
        else:
            await cli.send_control_frame(
                FrameType.DISPLAY_CONFIG,
                encode_display_config(1280, 720, 60, True, True),
                seq_id=1,
            )
            st1 = await wait_host_state(
                ctx.host,
                lambda s: (
                    s["display_config"]["target_width"] == 1280
                    and s["display_config"]["target_height"] == 720
                    and s["display_config"]["privacy_screen"] is True
                    and s["display_config"]["virtual_display"] is True
                ),
            )
            assert st1["display_config"]["fps"] == 60

            # Verify Mode B DISPLAY_CONFIG wire transition back to normal display
            await cli.send_control_frame(
                FrameType.DISPLAY_CONFIG,
                encode_display_config(1920, 1080, 60, False, False),
                seq_id=2,
            )
            await wait_host_state(
                ctx.host,
                lambda s: (
                    s["display_config"]["target_width"] == 1920
                    and s["display_config"]["target_height"] == 1080
                    and s["display_config"]["privacy_screen"] is False
                    and s["display_config"]["virtual_display"] is False
                ),
            )

            # Re-enable privacy_screen=True before abrupt close
            await cli.send_control_frame(
                FrameType.DISPLAY_CONFIG,
                encode_display_config(1280, 720, 60, True, True),
                seq_id=3,
            )
            await wait_host_state(
                ctx.host,
                lambda s: (
                    s["display_config"]["privacy_screen"] is True
                    and s["display_config"]["virtual_display"] is True
                ),
            )
    finally:
        # Abrupt disconnect (outer finally handles self-test inter-test hygiene)
        await cli.close()

    if not is_live:
        await wait_host_state(ctx.host, lambda s: s["active_sessions"] == 0, timeout_s=2.0)
    else:
        restored_st = await wait_host_state(
            ctx.host,
            lambda s: (
                s["display_config"].get("target_width") == 1280
                and s["display_config"].get("target_height") == 720
                and s["display_config"].get("privacy_screen") is False
                and s["display_config"].get("virtual_display") is False
            ),
            timeout_s=3.0,
        )
        dc = restored_st["display_config"]
        assert dc["target_width"] == 1280 and dc["target_height"] == 720
        assert dc["privacy_screen"] is False and dc["virtual_display"] is False


@register_test(
    "T4-13",
    4,
    [27, 5, 18],
    "Bidirectional Clipboard Sync & Echo-Loop Prevention",
    "Concurrent Host/Client CLIPBOARD_SYNC suppresses duplicate seq_hash echoes and updates distinct Chinese UTF-8 text.",
)
def test_t4_13_bidirectional_clipboard_anti_loop(ctx: Any) -> None:
    if ctx.config.mode == "live":
        with LiveStack(ctx) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay})()
            run_async(_run_t4_13(lctx), timeout_s=15.0)
        return

    reset_sim_net(ctx)
    run_async(_run_t4_13(ctx), timeout_s=15.0)


async def _run_t4_13(ctx: Any) -> None:
    # 1. Bidirectional Mode B CLIPBOARD_SYNC over external bridge with anti-loop seen_seq_hash
    host_ws, cli_ws, _ = await open_external_bridge(ctx, bind_media=False)
    try:
        host_last_hash = 0
        cli_last_hash = 0
        host_applied: list[str] = []
        cli_applied: list[str] = []

        # Client -> Host
        h_c2h = secrets.randbits(63) | 1
        await cli_ws.send_control_frame(FrameType.CLIPBOARD_SYNC, encode_clipboard_sync(h_c2h, "客户端剪贴板中文"), seq_id=1)
        await cli_ws.send_control_frame(FrameType.CLIPBOARD_SYNC, encode_clipboard_sync(h_c2h, "客户端剪贴板中文"), seq_id=2)
        for _ in range(2):
            _, hdr, body = await recv_matching_control(host_ws, FrameType.CLIPBOARD_SYNC)
            assert hdr.frame_type == FrameType.CLIPBOARD_SYNC
            sh, txt = decode_clipboard_sync(body)
            if sh != host_last_hash:
                host_last_hash = sh
                host_applied.append(txt)
        assert host_applied == ["客户端剪贴板中文"]

        # Host -> Client
        h_h2c = h_c2h ^ 0x55AA
        await host_ws.send_control_frame(FrameType.CLIPBOARD_SYNC, encode_clipboard_sync(h_h2c, "主机剪贴板回传"), seq_id=1)
        await host_ws.send_control_frame(FrameType.CLIPBOARD_SYNC, encode_clipboard_sync(h_h2c, "主机剪贴板回传"), seq_id=2)
        for _ in range(2):
            _, hdr, body = await recv_matching_control(cli_ws, FrameType.CLIPBOARD_SYNC)
            assert hdr.frame_type == FrameType.CLIPBOARD_SYNC
            sh, txt = decode_clipboard_sync(body)
            if sh != cli_last_hash:
                cli_last_hash = sh
                cli_applied.append(txt)
        assert cli_applied == ["主机剪贴板回传"]
    finally:
        await host_ws.close()
        await cli_ws.close()

    # 2. Also verify host endpoint anti-loop deduplication (duplicate suppressed, distinct applied)
    priv, pub, _, trust = await pair_device(ctx, device_name="T4-13-Host")
    cli, _, _ = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=False)
    try:
        h_dup = secrets.randbits(63) | 1
        h2 = h_dup ^ 0x1001
        before = len(ctx.host.get_state()["received_inputs"])
        await cli.send_control_frame(FrameType.CLIPBOARD_SYNC, encode_clipboard_sync(h_dup, "防回环测试"), seq_id=1)
        await wait_host_state(ctx.host, lambda s: s["clipboard_text"] == "防回环测试")
        await cli.send_control_frame(FrameType.CLIPBOARD_SYNC, encode_clipboard_sync(h_dup, "防回环测试"), seq_id=2)
        await cli.send_control_frame(FrameType.PING_PONG, encode_ping_pong(1301), flags=FLAG_PING, seq_id=3)
        await recv_matching_control(
            cli,
            FrameType.PING_PONG,
            predicate=lambda h, b: (h.flags & FLAG_PONG) == FLAG_PONG and decode_ping_pong(b) == 1301,
        )
        mid_state = ctx.host.get_state()
        mid_added = [x for x in mid_state["received_inputs"][before:] if x.get("type") == "clipboard_sync"]
        assert len(mid_added) == 1 and mid_state["clipboard_text"] == "防回环测试"

        await cli.send_control_frame(FrameType.CLIPBOARD_SYNC, encode_clipboard_sync(h2, "防回环测试v2"), seq_id=4)
        end_state = await wait_host_state(ctx.host, lambda s: s["clipboard_text"] == "防回环测试v2")
        end_added = [x for x in end_state["received_inputs"][before:] if x.get("type") == "clipboard_sync"]
        assert len(end_added) == 2 and end_state["clipboard_text"] == "防回环测试v2"
    finally:
        await cli.close()


@register_test(
    "T4-14",
    4,
    [28, 4, 18],
    "Android SurfaceView Lifecycle & Orientation Rotation Stress",
    "Background/resume + orientation rotation triggers MediaCodec reset + REQUEST_IDR recovery and Pillow non-black frame.",
    tags=["android"],
)
def test_t4_14_android_surfaceview_lifecycle_rotation(ctx: Any) -> None:
    if ctx.config.mode == "live":
        require_live_android_device(ctx)
        with LiveStack(ctx, mock_capture=True) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay})()
            try:
                launch_and_wait_android_ready(ctx, stack, timeout_s=45.0)
                before_idr = stack.host.get_state()["forced_idr_count"]
                ctx.android.keyevent(3)  # Home
                bg_deadline = time.monotonic() + 4.0
                while time.monotonic() < bg_deadline:
                    win_res = ctx.android.run_adb(["shell", "dumpsys", "window", "displays"], timeout_s=4.0)
                    focus_lines = [ln for ln in win_res.stdout.splitlines() if "mCurrentFocus" in ln]
                    if focus_lines and all("com.remotedesktop.client" not in ln for ln in focus_lines):
                        break
                    time.sleep(0.2)
                time.sleep(1.5)
                ctx.android.launch_app("com.remotedesktop.client/.MainActivity")
                wait_android_stream_ready(ctx, timeout_s=30.0)
                run_async(
                    wait_host_state(
                        stack.host, lambda s: s["forced_idr_count"] >= before_idr + 1, timeout_s=4.0
                    ),
                    timeout_s=5.0,
                )
                assert ctx.android.dumpsys_mediacodec_active() is True
                assert ctx.android.verify_non_black_frame(min_unique_colors=3)["passed"] is True

                # Real Android orientation rotation -> REQUEST_IDR + non-black landscape render
                mid_idr = stack.host.get_state()["forced_idr_count"]
                try:
                    ctx.android.run_adb(["shell", "settings", "put", "system", "accelerometer_rotation", "0"])
                    ctx.android.run_adb(["shell", "settings", "put", "system", "user_rotation", "1"])
                    run_async(
                        wait_host_state(
                            stack.host, lambda s: s["forced_idr_count"] >= mid_idr + 1, timeout_s=6.0
                        ),
                        timeout_s=7.0,
                    )
                    wait_android_stream_ready(ctx, timeout_s=30.0)
                    assert ctx.android.verify_non_black_frame(min_unique_colors=3)["passed"] is True
                finally:
                    ctx.android.run_adb(["shell", "settings", "put", "system", "user_rotation", "0"])
                    ctx.android.run_adb(["shell", "settings", "put", "system", "accelerometer_rotation", "1"])
            finally:
                ctx.android.run_adb(["shell", "am", "force-stop", "com.remotedesktop.client"])
            run_async(_run_t4_14(lctx), timeout_s=15.0)
        return

    reset_sim_net(ctx)
    run_async(_run_t4_14(ctx), timeout_s=15.0)
    assert ctx.android.dumpsys_mediacodec_active() is True
    assert ctx.android.verify_non_black_frame(min_unique_colors=3)["passed"] is True


async def _run_t4_14(ctx: Any) -> None:
    priv, pub, _, trust = await pair_device(ctx, device_name="T4-14-Rot")
    cli, _, _ = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
    try:
        # Simulate 2 lifecycle events: SurfaceView pause/resume + orientation rotation
        for seq in (1, 2):
            before = ctx.host.get_state()["forced_idr_count"]
            await cli.send_control_frame(FrameType.REQUEST_IDR, encode_request_idr(seq), seq_id=seq)
            await wait_host_state(ctx.host, lambda s: s["forced_idr_count"] >= before + 1, timeout_s=2.0)
            _, hdr, body = await recv_until_idr(cli)
            assert hdr.frame_type == FrameType.VIDEO_FRAME and (hdr.flags & FLAG_VIDEO_IDR) == 1
            assert decode_video_frame(body).startswith(b"\x00\x00\x00\x01\x65")
    finally:
        await cli.close()


@register_test(
    "T4-15",
    4,
    [30, 5, 31],
    "Viewport Pinch-Zoom + Pan + Mode Switch Accuracy",
    "2.5x pinch-zoom + pan inverse matrix maps coords within <=1 unit and mode toggle mid-press emits release (zero stuck buttons).",
    tags=["android"],
)
def test_t4_15_viewport_pinch_zoom_pan_mode_switch(ctx: Any) -> None:
    if ctx.config.mode == "live":
        require_live_android_device(ctx)
        with LiveStack(ctx, mock_capture=True) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay})()
            try:
                launch_and_wait_android_ready(ctx, stack, timeout_s=45.0)
                before_inputs = len(stack.host.get_state()["received_inputs"])
                # 1. Trackpad swipe + tap on live APK
                ctx.android.swipe(320, 600, 600, 750, duration_ms=180)
                ctx.android.tap(480, 650)

                # 2. FloatingOrb -> Direct Touch -> 1.0x zoom reset -> Close Panel -> tap RemoteSurfaceView
                orb_x, orb_y = wait_ui_node_center(ctx.android, content_desc="FloatingOrb")
                ctx.android.tap(orb_x, orb_y)
                dt_x, dt_y = wait_ui_node_center(ctx.android, text="Direct Touch")
                ctx.android.tap(dt_x, dt_y)
                rst_x, rst_y = wait_ui_node_center(ctx.android, text="1.0x")
                ctx.android.tap(rst_x, rst_y)
                close_x, close_y = wait_ui_node_center(ctx.android, content_desc="Close Panel")
                ctx.android.tap(close_x, close_y)
                time.sleep(0.3)
                ctx.android.tap(450, 700)

                st = run_async(
                    wait_host_state(
                        stack.host,
                        lambda s: (
                            any(i.get("type") == "mouse_move_rel" for i in s["received_inputs"][before_inputs:])
                            and any(i.get("type") == "touch_event" for i in s["received_inputs"][before_inputs:])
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
            run_async(_run_t4_15(lctx), timeout_s=15.0)
        return

    reset_sim_net(ctx)
    run_async(_run_t4_15(ctx), timeout_s=15.0)


async def _run_t4_15(ctx: Any) -> None:
    vp = PinchZoomViewport(view_w=1080.0, view_h=1920.0)
    vp.set_viewport(scale=2.5, pan_x=-400.0, pan_y=-200.0)

    samples = [(400.0, 200.0), (540.0, 960.0), (940.0, 1720.0), (1080.0, 1920.0), (-50.0, 9999.0)]
    mapped: list[tuple[int, int]] = []
    for sx, sy in samples:
        nx, ny = vp.map_to_normalized(sx, sy)
        rx = max(0.0, min(1.0, ((sx - (-400.0)) / 2.5) / 1080.0)) * 65535.0
        ry = max(0.0, min(1.0, ((sy - (-200.0)) / 2.5) / 1920.0)) * 65535.0
        assert abs(nx - round(rx)) <= 1 and abs(ny - round(ry)) <= 1
        mapped.append((nx, ny))

    priv, pub, _, trust = await pair_device(ctx, device_name="T4-15-Zoom")
    cli, _, _ = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
    try:
        before = len(ctx.host.get_state()["received_inputs"])
        # Press mouse button in trackpad mode, then switch to direct touch -> must emit mouse_up
        vp.active_buttons.add(0)
        await cli.send_control_frame(FrameType.MOUSE_BUTTON, encode_mouse_button(0, True), seq_id=1)
        await cli.send_control_frame(FrameType.MOUSE_MOVE_ABS, encode_mouse_move_abs(*mapped[1]), seq_id=2)
        await recv_matching_control(
            cli,
            FrameType.CURSOR_STATE,
            predicate=lambda _h, b: (
                decode_cursor_state(b)["x"] == mapped[1][0]
                and decode_cursor_state(b)["y"] == mapped[1][1]
            ),
        )

        releases = vp.switch_mode("direct_touch")
        assert releases == [{"kind": "mouse_up", "button": 0}]
        for idx, rel in enumerate(releases, start=3):
            await cli.send_control_frame(FrameType.MOUSE_BUTTON, encode_mouse_button(rel["button"], False), seq_id=idx)

        await cli.send_control_frame(
            FrameType.TOUCH_EVENT, encode_touch_event([TouchPoint(1, 1, *mapped[2])]), seq_id=10
        )
        st = await wait_host_state(
            ctx.host,
            lambda s: (
                sum(1 for x in s["received_inputs"][before:] if x.get("type") == "mouse_button") == 2
                and any(x.get("type") == "touch_event" for x in s["received_inputs"][before:])
            ),
        )

        added = st["received_inputs"][before:]
        btns = [x for x in added if x.get("type") == "mouse_button"]
        assert len(btns) == 2 and btns[0]["pressed"] is True and btns[1]["pressed"] is False
        assert any(x.get("type") == "mouse_move_abs" and (x["x"], x["y"]) == mapped[1] for x in added)
        assert any(x.get("type") == "touch_event" and x.get("count") == 1 for x in added)
    finally:
        await cli.close()


@register_test(
    "T4-16",
    4,
    [22, 23, 24],
    "Static Desktop Idle Skip -> 60fps Motion Burst",
    "30 static frames skip encoding after frame 0; immediate 60fps burst into 20fps sink keeps BoundedCh(2)<=2 and fresh timestamps.",
)
def test_t4_16_static_idle_skip_to_60fps_burst(ctx: Any) -> None:
    if ctx.config.mode == "live":
        with LiveStack(ctx, mock_capture=True, extra_host_args=["--static-capture"]) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay})()
            run_async(_run_t4_16_live(lctx), timeout_s=15.0)
        return

    reset_sim_net(ctx)
    run_async(_run_t4_16_wire(ctx), timeout_s=15.0)


async def _run_t4_16_live(ctx: Any) -> None:
    priv, pub, _, trust = await pair_device(ctx, device_name="T4-16-Static")
    cli, _, frames = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
    try:
        assert frames[0][1].frame_type == FrameType.VIDEO_CONFIG
        assert (frames[1][1].flags & FLAG_VIDEO_IDR) == 1

        st_static = await wait_host_state(
            ctx.host, lambda s: s.get("skipped_frames", 0) >= 20, timeout_s=3.0
        )
        enc_before = st_static["encoded_frames"]
        assert 1 <= enc_before <= 3

        ctx.host.set_capture_static(False)
        recv_ts: list[int] = []
        for _ in range(20):
            _, hdr, body = await asyncio.wait_for(cli.recv_media_frame(), timeout=3.0)
            if hdr.frame_type == FrameType.VIDEO_FRAME:
                assert decode_video_frame(body).startswith((b"\x00\x00\x00\x01", b"\x00\x00\x01"))
                recv_ts.append(hdr.timestamp)
                if len(recv_ts) >= 5:
                    break
        assert len(recv_ts) >= 5
        assert recv_ts == sorted(recv_ts)
        st_motion = await wait_host_state(
            ctx.host, lambda s: s.get("encoded_frames", 0) >= enc_before + 3, timeout_s=3.0
        )
        assert st_motion["encoded_frames"] >= enc_before + 3
    finally:
        await cli.close()


async def _run_t4_16_wire(ctx: Any) -> None:
    ch = BoundedChannel(capacity=2)
    enc = StaticSkipEncoder()

    # Phase 1: 30 static idle frames -> frame 0 encodes, 29 skipped
    for i in range(30):
        f = generate_color_bar_frame(seq=0, timestamp_us=1_000_000 + i * 16_667)
        assert enc.encode(f) is not None if i == 0 else enc.encode(f) is None
    assert enc.encoded_count == 1 and enc.skipped_count == 29

    # Phase 2: Immediate 60fps burst (60 changing frames into 20fps sink = pop 1 every 3 pushes)
    encoded_burst: list[tuple[int, bool, bytes]] = []
    for j in range(1, 61):
        f = generate_color_bar_frame(seq=j, timestamp_us=2_000_000 + j * 16_667)
        ch.push(f)
        assert ch.depth <= 2
        if j % 3 == 0:
            popped = ch.pop()
            assert popped is not None
            out = enc.encode(popped)
            assert out is not None
            encoded_burst.append((popped.timestamp_us, out[0], out[1]))

    while (rem := ch.pop()) is not None:
        out = enc.encode(rem)
        assert out is not None
        encoded_burst.append((rem.timestamp_us, out[0], out[1]))

    assert ch.dropped == ch.produced - ch.consumed - ch.depth
    assert ch.dropped > 0
    assert encoded_burst[-1][0] == 2_000_000 + 60 * 16_667

    # Transmit encoded burst frames over Mode B Media bridge
    host_ws, cli_ws, _ = await open_external_bridge(ctx, bind_media=True)
    assert host_ws.send_media is not None
    try:
        for seq_idx, (ts, is_idr, nal) in enumerate(encoded_burst):
            await host_ws.ws_media.send(
                host_ws.send_media.seal(
                    FrameType.VIDEO_FRAME,
                    encode_video_frame(nal),
                    flags=FLAG_VIDEO_IDR if is_idr else 0,
                    seq_id=seq_idx,
                    timestamp=ts,
                )
            )
        recv_ts: list[int] = []
        for _ in range(len(encoded_burst)):
            _, hdr, _ = await cli_ws.recv_media_frame()
            recv_ts.append(hdr.timestamp)
        assert recv_ts == sorted(recv_ts) and recv_ts[-1] == encoded_burst[-1][0]
    finally:
        await host_ws.close()
        await cli_ws.close()
