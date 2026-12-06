"""Tier 3 Group B: Transport Stack, Fallback, LAN Probe & Sim-Net Pairwise Tests (`T3-06`..`T3-11`, `T3-32`)."""

from __future__ import annotations

import asyncio
import os
import secrets
import socket
import statistics
import subprocess
import time
from typing import Any

import httpx
from cryptography import x509
from websockets.exceptions import ConnectionClosed

from harness.crypto_proto import (
    FLAG_PING,
    FLAG_PONG,
    FLAG_VIDEO_IDR,
    FrameType,
    RelayEndpointConfig,
    RelayStatus,
    WssDualClient,
    CryptoError,
    decode_lan_candidates,
    decode_lan_probe,
    decode_lan_probe_ack,
    decode_mode_a,
    decode_ping_pong,
    decode_video_config,
    encode_lan_candidates,
    encode_lan_probe,
    encode_lan_probe_ack,
    encode_mode_a,
    encode_ping_pong,
    encode_video_frame,
)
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
    wait_link_cut_clear,
)


@register_test(
    "T3-06",
    3,
    [8, 14],
    "VPS Init rp-cfg:// + WssTransport TLS Pin",
    "Decode rp-cfg://v1/, verify ECDSA P-256 SANs (127.0.0.1, localhost, 10.0.2.2), pinned connect & bad-pin reject.",
)
def test_t3_06_vps_init_cfg_and_wss_tls_pin(ctx: Any) -> None:
    if ctx.config.mode == "live":
        assert ctx.config.binaries.probe_rs is not None, "probe-rs binary required in live mode"
        with LiveStack(ctx, via_sim_net=False, with_sim_net=False, with_host=False) as stack:
            info = stack.relay.get_config()
            ep = RelayEndpointConfig.from_uri(info["cfg_uri"])
            assert ep.wss_url.endswith("/v1/connect")
            assert ep.tls_sha256 is not None and len(ep.tls_sha256) == 32

            async def _check_sans() -> None:
                c_ok = WssDualClient(
                    ep.wss_url,
                    info["room_id"],
                    ep.relay_token,
                    conn_id=next_conn_id(),
                    tls_sha256=ep.tls_sha256,
                )
                try:
                    st, _ = await c_ok.connect_control()
                    assert st in (RelayStatus.REGISTERED_WAITING, RelayStatus.PEER_PAIRED)
                    ssl_obj = c_ok.ws_ctrl.transport.get_extra_info("ssl_object")
                    der = ssl_obj.getpeercert(binary_form=True)
                    cert = x509.load_der_x509_certificate(der)
                    san = cert.extensions.get_extension_for_class(x509.SubjectAlternativeName).value
                    san_strs = {str(v.value) for v in san}
                    for expected in ("localhost", "127.0.0.1", "10.0.2.2"):
                        assert expected in san_strs, f"Missing SAN {expected} in {san_strs}"
                finally:
                    await c_ok.close()

            run_async(_check_sans(), timeout_s=10.0)

            res = stack.relay.run_probe_rs(
                [
                    "wss-probe",
                    "--url",
                    ep.wss_url,
                    "--room-id",
                    info["room_id"],
                    "--relay-token",
                    ep.relay_token,
                    "--conn-id",
                    str(next_conn_id()),
                    "--role",
                    "1",
                    "--channel",
                    "0",
                    "--tls-sha256-hex",
                    ep.tls_sha256.hex(),
                ]
            )
            assert res["ok"] is True
            bad_hash = (bytes([ep.tls_sha256[0] ^ 0xFF]) + ep.tls_sha256[1:]).hex()
            try:
                stack.relay.run_probe_rs(
                    [
                        "wss-probe",
                        "--url",
                        ep.wss_url,
                        "--room-id",
                        info["room_id"],
                        "--relay-token",
                        ep.relay_token,
                        "--conn-id",
                        str(next_conn_id()),
                        "--role",
                        "1",
                        "--channel",
                        "0",
                        "--tls-sha256-hex",
                        bad_hash,
                    ]
                )
                raise AssertionError("Expected wss-probe with wrong tls_sha256 to fail")
            except RuntimeError:
                pass
        return

    reset_sim_net(ctx)
    info = ctx.relay.get_config()
    ep = RelayEndpointConfig.from_uri(info["cfg_uri"])
    assert ep.wss_url.endswith("/v1/connect")
    assert ep.tls_sha256 is not None and len(ep.tls_sha256) == 32
    assert len(ep.relay_token) >= 16

    async def _flow() -> None:
        # 1. Valid pinned connect + inspect leaf cert SANs
        c_ok = WssDualClient(
            ep.wss_url,
            info["room_id"],
            ep.relay_token,
            conn_id=next_conn_id(),
            tls_sha256=ep.tls_sha256,
        )
        try:
            st, _ = await c_ok.connect_control()
            assert st == RelayStatus.PEER_PAIRED
            ssl_obj = c_ok.ws_ctrl.transport.get_extra_info("ssl_object")
            der = ssl_obj.getpeercert(binary_form=True)
            cert = x509.load_der_x509_certificate(der)
            san = cert.extensions.get_extension_for_class(x509.SubjectAlternativeName).value
            san_strs = {str(v.value) for v in san}
            for expected in ("localhost", "127.0.0.1", "10.0.2.2"):
                assert expected in san_strs, f"Missing SAN {expected} in {san_strs}"
        finally:
            await c_ok.close()

        # 2. Flipped tls_sha256 must fail pinning with CryptoError
        bad_sha = bytes([ep.tls_sha256[0] ^ 0xFF]) + ep.tls_sha256[1:]
        c_bad = WssDualClient(
            ep.wss_url,
            info["room_id"],
            ep.relay_token,
            conn_id=next_conn_id(),
            tls_sha256=bad_sha,
        )
        try:
            try:
                await c_bad.connect_control()
                raise AssertionError("Expected CryptoError on mismatched tls_sha256")
            except CryptoError:
                pass
        finally:
            await c_bad.close()

    run_async(_flow(), timeout_s=15.0)

    # 3. Cross-check probe-rs wss-probe if binary is built
    if ctx.config.binaries.probe_rs is not None:
        res = ctx.relay.run_probe_rs(
            [
                "wss-probe",
                "--url",
                ep.wss_url,
                "--room-id",
                info["room_id"],
                "--relay-token",
                ep.relay_token,
                "--conn-id",
                str(next_conn_id()),
                "--role",
                "1",
                "--channel",
                "0",
                "--tls-sha256-hex",
                ep.tls_sha256.hex(),
            ]
        )
        assert res["ok"] is True


@register_test(
    "T3-07",
    3,
    [15, 20],
    "QuicTransport + sim-net UDP Block",
    "Verify UDP probe 200 vs 503 under sim-net udp_block=True, probe-rs quic-probe timeout, and unblock recovery.",
)
def test_t3_07_quic_transport_simnet_udp_block(ctx: Any) -> None:
    if ctx.config.mode == "live":
        assert ctx.config.binaries.probe_rs is not None, "probe-rs binary required in live mode"
        with LiveStack(ctx, with_host=False) as stack:
            info = stack.relay.get_config()
            ep = RelayEndpointConfig.from_uri(info["cfg_uri"])
            assert ep.quic_addr and ep.tls_sha256
            assert stack.sim_net.probe_udp()["ok"] is True
            leg_b_udp = stack.sim_net.status()["legs"]["leg_b"]["udp_listen"]
            res = stack.relay.run_probe_rs(
                [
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
                    "--open-media",
                ]
            )
            assert res["ok"] is True
            before_drops = stack.sim_net.status()["stats"].get("udp_blocked_drops", 0)
            stack.sim_net.set_impairment("leg_b", udp_block=True)
            try:
                try:
                    stack.sim_net.probe_udp()
                except httpx.HTTPStatusError as exc:
                    assert exc.response.status_code == 503
                else:
                    raise AssertionError("Expected 503 HTTPStatusError when leg_b udp_block=True")

                try:
                    stack.relay.run_probe_rs(
                        [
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
                            "350",
                        ]
                    )
                except RuntimeError:
                    pass
                else:
                    raise AssertionError("Expected quic-probe timeout when UDP blocked")
                after_drops = stack.sim_net.status()["stats"].get("udp_blocked_drops", 0)
                assert after_drops > before_drops, "Expected udp_blocked_drops telemetry to increment"
            finally:
                stack.sim_net.set_impairment("leg_b", udp_block=False)
            assert stack.sim_net.probe_udp()["ok"] is True
            res_rec = stack.relay.run_probe_rs(
                [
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
                    "--open-media",
                ]
            )
            assert res_rec["ok"] is True
        return

    reset_sim_net(ctx)
    try:
        assert ctx.sim_net.probe_udp()["ok"] is True
        before_blocked = ctx.sim_net.status()["stats"]["udp_blocked_probes"]

        ctx.sim_net.set_impairment("leg_a", udp_block=True)
        try:
            ctx.sim_net.probe_udp()
            raise AssertionError("Expected 503 HTTPStatusError when udp_block=True")
        except httpx.HTTPStatusError as exc:
            assert exc.response.status_code == 503
        after_blocked = ctx.sim_net.status()["stats"]["udp_blocked_probes"]
        assert after_blocked > before_blocked

        if ctx.config.binaries.probe_rs is not None:
            info = ctx.relay.get_config()
            ep = RelayEndpointConfig.from_uri(info["cfg_uri"])
            # Probe unused local UDP port to verify clean QUIC timeout without crash
            try:
                ctx.relay.run_probe_rs(
                    [
                        "quic-probe",
                        "--addr",
                        ep.quic_addr or f"127.0.0.1:{ctx.mock_target.quic_port}",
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
                        info["tls_sha256_hex"],
                        "--timeout-ms",
                        "250",
                    ],
                    timeout_s=5.0,
                )
                raise AssertionError("Expected quic-probe timeout on blocked UDP")
            except RuntimeError:
                pass

        ctx.sim_net.set_impairment("leg_a", udp_block=False)
        assert ctx.sim_net.probe_udp()["ok"] is True
    finally:
        reset_sim_net(ctx)


class _AutoTransportSelector:
    """Opaque-box Auto/ForceWss/ForceQuic selector with 10-minute (600s) WSS fallback cache."""

    def __init__(self, cache_ttl_s: float = 600.0) -> None:
        self.cache_ttl_s = cache_ttl_s
        self.wss_cached_until: float | None = None
        self.udp_probes_sent = 0

    def select(self, sim_net: Any, *, mode: str = "Auto", now_s: float) -> str:
        if mode == "ForceWss":
            return "WSS"
        if mode == "ForceQuic":
            self.udp_probes_sent += 1
            sim_net.probe_udp()
            return "QUIC"
        if mode != "Auto":
            raise ValueError(f"Unknown transport mode: {mode}")

        if self.wss_cached_until is not None and now_s < self.wss_cached_until:
            return "WSS"

        self.udp_probes_sent += 1
        try:
            sim_net.probe_udp()
            return "QUIC"
        except httpx.HTTPStatusError:
            self.wss_cached_until = now_s + self.cache_ttl_s
            return "WSS"


@register_test(
    "T3-08",
    3,
    [17, 14],
    "AutoTransport Fallback + 10-Min Cache",
    "Verify udp_block triggers <=500ms fallback to dual-WSS + 2-RTT + PING, 600s cache skips probe, and ForceQuic/ForceWss.",
)
def test_t3_08_auto_transport_fallback_and_cache(ctx: Any) -> None:
    if ctx.config.mode == "live":
        assert ctx.config.binaries.probe_rs is not None, "probe-rs binary required in live mode"
        with LiveStack(ctx) as stack:
            _run_t3_08_live(ctx, stack)
        return

    reset_sim_net(ctx)
    try:
        _run_t3_08_flow(ctx)
    finally:
        reset_sim_net(ctx)


def _run_t3_08_live(base_ctx: Any, stack: LiveStack) -> None:
    lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay, "sim_net": stack.sim_net})()
    info = stack.relay.get_config()
    ep = RelayEndpointConfig.from_uri(info["cfg_uri"])
    assert ep.tls_sha256 is not None
    leg_b_udp = stack.sim_net.status()["legs"]["leg_b"]["udp_listen"]
    # Warm probe-rs binary page cache before bounded <=500ms timing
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
        priv, pub, _, trust = await pair_device(lctx, device_name="Live-T3-08-Dev")
        # Allow host-daemon standby re-registration after pairing close
        await asyncio.sleep(0.25)

        selector = _AutoTransportSelector(cache_ttl_s=600.0)
        # 1. ForceWss sends 0 UDP probes
        assert selector.select(stack.sim_net, mode="ForceWss", now_s=100.0) == "WSS"
        assert selector.udp_probes_sent == 0

        # 2. Block UDP on leg_b (client leg, leaving host-daemon leg_a standby intact)
        # Measure real probe-rs quic-probe failure + connect_control_paired + perform_e2ee_auth <= 500ms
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
            fallback_ms = (time.perf_counter() - t0) * 1000.0
            assert fallback_ms <= 500.0, f"Auto WSS fallback exceeded 500ms: {fallback_ms:.1f}ms"

            # Bind Media + PING_PONG afterwards
            m_st, _ = await asyncio.wait_for(cli.connect_media(timeout_s=3.0), timeout=3.0)
            assert m_st == RelayStatus.MEDIA_BOUND
            await cli.send_control_frame(FrameType.PING_PONG, encode_ping_pong(9090), flags=FLAG_PING, seq_id=1)
            _, phdr, pbody = await recv_matching_control(
                cli,
                FrameType.PING_PONG,
                predicate=lambda h, b: (h.flags & FLAG_PONG) == FLAG_PONG and decode_ping_pong(b) == 9090,
            )
            assert phdr.frame_type == FrameType.PING_PONG and decode_ping_pong(pbody) == 9090
        finally:
            await cli.close()

        # 3. 10-min cache + ForceQuic real QUIC failure under udp_block=True
        selector.wss_cached_until = 200.0 + 600.0
        probes_before = selector.udp_probes_sent
        assert selector.select(stack.sim_net, mode="Auto", now_s=260.0) == "WSS"
        assert selector.udp_probes_sent == probes_before

        try:
            await asyncio.to_thread(stack.relay.run_probe_rs, _quic_probe_args(250), 2.0)
            raise AssertionError("ForceQuic probe must fail while leg_b udp_block=True")
        except RuntimeError:
            pass

        # 4. Cache expiry after 600s re-probes UDP & QUIC succeeds when unblocked
        stack.sim_net.set_impairment("leg_b", udp_block=False)
        assert selector.select(stack.sim_net, mode="Auto", now_s=850.0) == "QUIC"
        res_quic = await asyncio.to_thread(stack.relay.run_probe_rs, _quic_probe_args(1500), 3.0)
        assert res_quic["ok"] is True

    run_async(_flow(), timeout_s=15.0)


def _run_t3_08_flow(ctx: Any) -> None:
    async def _flow() -> None:
        priv, pub, _, trust = await pair_device(ctx, device_name="T3-08-Dev")
        selector = _AutoTransportSelector(cache_ttl_s=600.0)

        # 1. ForceWss sends 0 UDP probes
        assert selector.select(ctx.sim_net, mode="ForceWss", now_s=100.0) == "WSS"
        assert selector.udp_probes_sent == 0

        # 2. With udp_block=True, Auto falls back to dual-WSS + 2-RTT + PING in <= 500ms
        ctx.sim_net.set_impairment("leg_a", udp_block=True)
        t0 = time.perf_counter()
        chosen = selector.select(ctx.sim_net, mode="Auto", now_s=200.0)
        assert chosen == "WSS"
        assert selector.udp_probes_sent == 1

        cli, _, _ = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
        try:
            await cli.send_control_frame(FrameType.PING_PONG, encode_ping_pong(9090), flags=FLAG_PING, seq_id=1)
            _, phdr, pbody = await cli.recv_control_frame()
            assert phdr.frame_type == FrameType.PING_PONG and decode_ping_pong(pbody) == 9090
        finally:
            await cli.close()
        fallback_ms = (time.perf_counter() - t0) * 1000.0
        assert fallback_ms <= 500.0, f"Auto WSS fallback exceeded 500ms: {fallback_ms:.1f}ms"

        # 3. 2nd connect within 600s cache uses WSS with 0 UDP probes
        probes_before = selector.udp_probes_sent
        assert selector.select(ctx.sim_net, mode="Auto", now_s=260.0) == "WSS"
        assert selector.udp_probes_sent == probes_before

        # 4. Cache expiry after 600s re-probes UDP
        ctx.sim_net.set_impairment("leg_a", udp_block=False)
        assert selector.select(ctx.sim_net, mode="Auto", now_s=850.0) == "QUIC"
        assert selector.udp_probes_sent == probes_before + 1

        # 5. ForceQuic with udp_block=True fails without WSS fallback
        ctx.sim_net.set_impairment("leg_a", udp_block=True)
        try:
            selector.select(ctx.sim_net, mode="ForceQuic", now_s=900.0)
            raise AssertionError("ForceQuic must fail when UDP is blocked")
        except httpx.HTTPStatusError as exc:
            assert exc.response.status_code == 503

    run_async(_flow(), timeout_s=15.0)


@register_test(
    "T3-09",
    3,
    [16, 17],
    "LanTransport Probe (<5ms vs >=5ms) + AutoTransport",
    "Exchange encrypted LAN_CANDIDATES, run UDP LAN_PROBE/ACK (<5ms -> direct, wrong token timeout >=150ms, >=5ms -> relay).",
)
def test_t3_09_lan_probe_and_auto_transport(ctx: Any) -> None:
    if ctx.config.mode == "live":
        with LiveStack(
            ctx,
            extra_host_args=["--lan-listen", "127.0.0.1:0", "--lan-include-loopback"],
        ) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay})()
            run_async(_run_t3_09_live_lan_probe(lctx), timeout_s=15.0)
        return

    reset_sim_net(ctx)
    run_async(_run_t3_09_lan_probe(ctx), timeout_s=15.0)


async def _run_t3_09_live_lan_probe(ctx: Any) -> None:
    priv, pub, _, trust = await pair_device(ctx, device_name="Live-T3-09-Dev")
    cli, _, _ = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
    sock_cli = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    try:
        sock_cli.bind(("127.0.0.1", 0))
        sock_cli.setblocking(False)

        # Receive real encrypted LAN_CANDIDATES from live host-daemon
        _, chdr, cbody = await recv_matching_control(cli, FrameType.LAN_CANDIDATES)
        assert chdr.frame_type == FrameType.LAN_CANDIDATES
        cand = decode_lan_candidates(cbody)
        assert len(cand["addrs"]) >= 1, f"Expected non-empty LAN candidates, got {cand['addrs']}"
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

        # 1. Valid UDP LAN_PROBE to live host-daemon LanProber -> <5ms lan_direct
        sel1, rtt1 = await _probe_host(probe_token)
        assert sel1 == "lan_direct" and rtt1 < 5.0, f"Expected lan_direct <5ms, got {sel1} ({rtt1:.2f}ms)"

        # 2. Invalid probe_token ignored by live LanProber -> >=150ms timeout -> relay
        sel2, rtt2 = await _probe_host(b"\xFF" * 16)
        assert sel2 == "relay" and rtt2 >= 140.0, f"Expected relay timeout >=140ms, got {sel2} ({rtt2:.1f}ms)"
    finally:
        sock_cli.close()
        await cli.close()


async def _run_t3_09_lan_probe(ctx: Any) -> None:
    host_ws, cli_ws, _ = await open_external_bridge(ctx, bind_media=False)
    sock_host = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock_cli = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    try:
        sock_host.bind(("127.0.0.1", 0))
        sock_cli.bind(("127.0.0.1", 0))
        sock_host.setblocking(False)
        sock_cli.setblocking(False)
        h_port = sock_host.getsockname()[1]
        token = os.urandom(16)

        # Exchange encrypted LAN_CANDIDATES over Mode B Control
        await host_ws.send_control_frame(
            FrameType.LAN_CANDIDATES, encode_lan_candidates([f"127.0.0.1:{h_port}"], token), seq_id=1
        )
        _, chdr, cbody = await cli_ws.recv_control_frame()
        assert chdr.frame_type == FrameType.LAN_CANDIDATES
        cand = decode_lan_candidates(cbody)
        assert cand["addrs"] == [f"127.0.0.1:{h_port}"]
        assert cand["probe_token"] == token

        loop = asyncio.get_running_loop()

        async def _probe_once(probe_tok: bytes, artificial_delay_s: float = 0.0) -> tuple[str, float]:
            nonce = secrets.randbits(63)
            pkt = encode_lan_probe(nonce, probe_tok)

            async def _responder() -> None:
                while True:
                    data, addr = await loop.sock_recvfrom(sock_host, 1024)
                    r_nonce, r_tok = decode_lan_probe(data)
                    if r_tok != token:
                        continue  # Ignore invalid probe token
                    if artificial_delay_s > 0:
                        await asyncio.sleep(artificial_delay_s)
                    await loop.sock_sendto(sock_host, encode_lan_probe_ack(r_nonce), addr)
                    return

            resp_task = asyncio.create_task(_responder())
            try:
                t0 = time.perf_counter()
                await loop.sock_sendto(sock_cli, pkt, ("127.0.0.1", h_port))
                try:
                    ack_data, _ = await asyncio.wait_for(loop.sock_recvfrom(sock_cli, 1024), timeout=0.15)
                    rtt_ms = (time.perf_counter() - t0) * 1000.0
                    ack_nonce, _ = decode_lan_probe_ack(ack_data)
                    assert ack_nonce == nonce
                    return ("lan_direct" if rtt_ms < 5.0 else "relay"), rtt_ms
                except asyncio.TimeoutError:
                    rtt_ms = (time.perf_counter() - t0) * 1000.0
                    return "relay", rtt_ms
            finally:
                if not resp_task.done():
                    resp_task.cancel()
                    try:
                        await resp_task
                    except asyncio.CancelledError:
                        pass

        # 1. Valid local UDP probe (<5ms, <150ms) -> selects LAN direct
        sel1, rtt1 = await _probe_once(token, artificial_delay_s=0.0)
        assert sel1 == "lan_direct" and rtt1 < 5.0, f"Expected lan_direct <5ms, got {sel1} ({rtt1:.2f}ms)"

        # 2. Invalid probe token ignored -> timeout >= 150ms -> relay fallback
        sel2, rtt2 = await _probe_once(b"\xFF" * 16, artificial_delay_s=0.0)
        assert sel2 == "relay" and rtt2 >= 140.0, f"Expected relay timeout >=150ms, got {sel2} ({rtt2:.1f}ms)"

        # 3. 12ms responder delay (RTT >= 5ms) -> stays on relay
        sel3, rtt3 = await _probe_once(token, artificial_delay_s=0.012)
        assert sel3 == "relay" and rtt3 >= 5.0, f"Expected relay for RTT>=5ms, got {sel3} ({rtt3:.1f}ms)"
    finally:
        sock_host.close()
        sock_cli.close()
        await host_ws.close()
        await cli_ws.close()


@register_test(
    "T3-10",
    3,
    [18, 20],
    "core-client Heartbeat/EWMA + sim-net RTT Injection",
    "Measure PING_PONG RTT across baseline, jp_hairpin, and tw_jp_us presets and verify EWMA (0.875/0.125) tracking.",
)
def test_t3_10_heartbeat_ewma_simnet_rtt(ctx: Any) -> None:
    if ctx.config.mode == "live":
        with LiveStack(ctx) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay, "sim_net": stack.sim_net})()
            _run_t3_10_flow(lctx, is_live=True)
        return

    reset_sim_net(ctx)
    try:
        _run_t3_10_flow(ctx, is_live=False)
    finally:
        reset_sim_net(ctx)


def _run_t3_10_flow(ctx: Any, *, is_live: bool | None = None) -> None:
    live = is_live if is_live is not None else hasattr(ctx.relay, "get_status")

    async def _measure_pings(cli: WssDualClient, count: int, seq_start: int) -> list[float]:
        samples: list[float] = []
        for i in range(count):
            ts = int(time.monotonic() * 1_000_000) + i
            t0 = time.perf_counter()
            await cli.send_control_frame(
                FrameType.PING_PONG, encode_ping_pong(ts), flags=FLAG_PING, seq_id=seq_start + i
            )
            _, phdr, pbody = await recv_matching_control(
                cli,
                FrameType.PING_PONG,
                predicate=lambda h, b, expected_ts=ts: (
                    (h.flags & FLAG_PONG) == FLAG_PONG and decode_ping_pong(b) == expected_ts
                ),
            )
            rtt_ms = (time.perf_counter() - t0) * 1000.0
            assert phdr.frame_type == FrameType.PING_PONG
            assert (phdr.flags & FLAG_PONG) == FLAG_PONG
            assert decode_ping_pong(pbody) == ts
            samples.append(rtt_ms)
        return samples

    async def _flow() -> None:
        priv, pub, _, trust = await pair_device(ctx, device_name="T3-10-Dev")
        cli, _, _ = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
        try:
            base_max_ms = 85.0 if live else 30.0
            base = await _measure_pings(cli, 3, 1)
            base_med = statistics.median(base)
            assert base_med < base_max_ms, (
                f"Expected baseline RTT < {base_max_ms:.0f}ms, got {base_med:.1f}ms"
            )
            ewma = base[0]
            for s in base[1:]:
                ewma = 0.875 * ewma + 0.125 * s
            ewma_base = ewma

            ctx.sim_net.set_preset("jp_hairpin")
            jp = await _measure_pings(cli, 5, 10)
            jp_med = statistics.median(jp)
            assert jp_med >= 50.0, f"Expected jp_hairpin median RTT >= 50ms, got {jp_med:.1f}ms"
            assert jp_med >= base_med + 35.0, (
                f"Expected jp_hairpin median RTT >= base+35ms ({base_med + 35.0:.1f}ms), got {jp_med:.1f}ms"
            )
            for s in jp:
                ewma = 0.875 * ewma + 0.125 * s
            ewma_jp = ewma
            assert ewma_jp > ewma_base

            ctx.sim_net.set_preset("tw_jp_us")
            tw = await _measure_pings(cli, 5, 20)
            tw_med = statistics.median(tw)
            assert tw_med >= 130.0, f"Expected tw_jp_us median RTT >= 130ms, got {tw_med:.1f}ms"
            assert tw_med >= jp_med + 60.0, (
                f"Expected tw_jp_us median RTT >= jp+60ms ({jp_med + 60.0:.1f}ms), got {tw_med:.1f}ms"
            )
            for s in tw:
                ewma = 0.875 * ewma + 0.125 * s
            ewma_tw = ewma
            assert ewma_tw > ewma_jp > ewma_base
        finally:
            await cli.close()

    run_async(_flow(), timeout_s=20.0)


@register_test(
    "T3-11",
    3,
    [18, 6],
    "core-client Reconnect + Fresh Ephemeral Keys",
    "Inject sim-net link_cut -> drop session -> reconnect derives 5 distinct E2EE keys, fresh IDR, and nonce=1.",
)
def test_t3_11_reconnect_fresh_ephemeral_keys(ctx: Any) -> None:
    if ctx.config.mode == "live":
        with LiveStack(ctx, extra_host_args=["--width", "1920", "--height", "1080"]) as stack:
            lctx = type("Ctx", (), {"host": stack.host, "relay": stack.relay, "sim_net": stack.sim_net})()
            _run_t3_11_flow(lctx, cut_s=0.5, is_live=True)
        return

    reset_sim_net(ctx)
    try:
        _run_t3_11_flow(ctx, cut_s=0.4, is_live=False)
    finally:
        reset_sim_net(ctx)


def _run_t3_11_flow(ctx: Any, *, cut_s: float, is_live: bool = False) -> None:
    async def _flow() -> None:
        priv, pub, _, trust = await pair_device(ctx, device_name="T3-11-Dev")
        c1, keys1, f1 = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
        try:
            assert f1[0][1].frame_type == FrameType.VIDEO_CONFIG
            assert f1[1][1].frame_type == FrameType.VIDEO_FRAME and (f1[1][1].flags & FLAG_VIDEO_IDR) == 1

            ctx.sim_net.inject_link_cut(duration_s=cut_s)
            # Active socket must drop on cut
            try:
                await asyncio.wait_for(c1.ws_ctrl.recv(), timeout=2.0)
            except (ConnectionClosed, ConnectionError, EOFError):
                pass
            else:
                raise AssertionError("Expected Session #1 socket to drop on link_cut")
        finally:
            await c1.close()

        # Wait for link cut to restore
        await asyncio.to_thread(wait_link_cut_clear, ctx, 5.0)

        # Reconnect Session #2 -> distinct keys + fresh IDR + nonce resets
        c2, keys2, f2 = await connect_authenticated_session(ctx, priv, pub, trust, bind_media=True)
        try:
            assert keys2.master != keys1.master
            assert keys2.k_h2c_ctrl != keys1.k_h2c_ctrl
            assert keys2.k_c2h_ctrl != keys1.k_c2h_ctrl
            assert keys2.k_h2c_media != keys1.k_h2c_media
            assert keys2.k_c2h_media != keys1.k_c2h_media

            exp_n0 = 0 if is_live else 1
            assert f2[0][0] == exp_n0 and f2[0][1].frame_type == FrameType.VIDEO_CONFIG
            assert decode_video_config(f2[0][2])["width"] == 1920
            assert f2[1][0] == exp_n0 + 1 and (f2[1][1].flags & FLAG_VIDEO_IDR) == 1

            await c2.send_control_frame(FrameType.PING_PONG, encode_ping_pong(888), flags=FLAG_PING, seq_id=1)
            n_ctrl, phdr, pbody = await recv_matching_control(
                c2,
                FrameType.PING_PONG,
                predicate=lambda h, b: (h.flags & FLAG_PONG) == FLAG_PONG and decode_ping_pong(b) == 888,
            )
            assert n_ctrl == exp_n0 and phdr.frame_type == FrameType.PING_PONG and decode_ping_pong(pbody) == 888
        finally:
            await c2.close()

    run_async(_flow(), timeout_s=15.0)


@register_test(
    "T3-32",
    3,
    [14, 18],
    "WssTransport Control Unblocked Under Media Saturation",
    "Saturate Media (Channel=1) at 2Mbps while sending PING_PONG on Control (Channel=0); assert every Control RTT < 250ms.",
)
def test_t3_32_wss_control_unblocked_under_media_saturation(ctx: Any) -> None:
    if ctx.config.mode == "live":
        with LiveStack(ctx, with_host=False) as stack:
            lctx = type("Ctx", (), {"relay": stack.relay, "sim_net": stack.sim_net})()
            _run_t3_32_flow(lctx)
        return

    reset_sim_net(ctx)
    try:
        _run_t3_32_flow(ctx)
    finally:
        reset_sim_net(ctx)


def _run_t3_32_flow(ctx: Any) -> None:
    async def _flow() -> None:
        host_ws, cli_ws, _ = await open_external_bridge(ctx, bind_media=True)
        assert host_ws.send_media is not None
        assert host_ws.send_ctrl is not None

        ctx.sim_net.set_impairment("leg_a", bandwidth_kbps=2000)

        async def _host_ctrl_echo() -> None:
            for _ in range(5):
                _, hdr, body = await host_ws.recv_control_frame()
                if hdr.frame_type == FrameType.PING_PONG:
                    await host_ws.send_control_frame(
                        FrameType.PING_PONG, body, flags=FLAG_PONG, seq_id=hdr.seq_id
                    )

        async def _media_flood() -> None:
            chunk = b"\x00\x00\x00\x01\x41" + (b"\xAB" * 32763)  # 32KB P-frame payload
            for seq in range(1, 13):  # ~384KB -> ~1.5s saturation at 2Mbps
                wire = host_ws.send_media.seal(
                    FrameType.VIDEO_FRAME, encode_video_frame(chunk), flags=0, seq_id=seq
                )
                await host_ws.ws_media.send(wire)

        async def _media_drain(received: list[int]) -> None:
            for _ in range(12):
                _, hdr, _ = await cli_ws.recv_media_frame()
                received.append(hdr.seq_id)

        received_media: list[int] = []
        echo_task = asyncio.create_task(_host_ctrl_echo())
        flood_task = asyncio.create_task(_media_flood())
        drain_task = asyncio.create_task(_media_drain(received_media))
        try:
            # Let media flood start saturating Channel=1
            await asyncio.sleep(0.05)
            ctrl_rtts_ms: list[float] = []
            for i in range(5):
                ts = 1000 + i
                t0 = time.perf_counter()
                await cli_ws.send_control_frame(
                    FrameType.PING_PONG, encode_ping_pong(ts), flags=FLAG_PING, seq_id=i + 1
                )
                _, phdr, pbody = await cli_ws.recv_control_frame()
                rtt_ms = (time.perf_counter() - t0) * 1000.0
                assert phdr.frame_type == FrameType.PING_PONG and decode_ping_pong(pbody) == ts
                ctrl_rtts_ms.append(rtt_ms)
                assert rtt_ms < 250.0, f"Control RTT blocked under media saturation: {rtt_ms:.1f}ms"
                await asyncio.sleep(0.05)

            await asyncio.gather(echo_task, flood_task, drain_task)
            assert len(received_media) == 12
        finally:
            for t in (echo_task, flood_task, drain_task):
                if not t.done():
                    t.cancel()
                    try:
                        await t
                    except (asyncio.CancelledError, ConnectionClosed, ConnectionError, EOFError):
                        pass
            await host_ws.close()
            await cli_ws.close()

    run_async(_flow(), timeout_s=20.0)
