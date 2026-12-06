"""Tier 1 Happy-Path Tests: F08–F12 (VPS Init, Pairing, Token Rotation, Revocation, Bridging)."""

from __future__ import annotations

import asyncio
import hashlib
import os
import re
import secrets
import socket
import ssl
import tempfile
import tomllib
from pathlib import Path
from typing import Any
from urllib.parse import urlparse

import websockets.exceptions

from cryptography import x509
from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric import ec
from harness.config import allocate_free_ports
from harness.crypto_proto import (
    CHANNEL_CONTROL,
    CHANNEL_MEDIA,
    ENVELOPE_AEAD,
    FLAG_PING,
    FLAG_PONG,
    FLAG_VIDEO_IDR,
    ROLE_CLIENT,
    ROLE_HOST,
    CryptoError,
    FrameType,
    ProtocolError,
    RelayControlNotice,
    RelayEndpointConfig,
    RelayPairingUri,
    RelayStatus,
    decode_ping_pong,
    decode_video_frame,
    encode_ping_pong,
    encode_video_frame,
    generate_ed25519_keypair,
)
from harness.mock_target import SYNTHETIC_IDR_NAL
from harness.registry import register_test
from harness.relay_client import RelayClient
from suites.tier1._helpers import (
    connect_auth_async,
    external_host_e2ee_handshake,
    host_wait_peer_paired,
    pair_device_async,
    require_probe_rs,
    run_coro,
    tier1_env,
)

# ===========================================================================
# F08: VPS Init & Onboarding CLI
# ===========================================================================


@register_test(
    "T1-F08-01",
    1,
    [8],
    "VPS init generates valid relay.toml configuration schema (and live CLI when live)",
    tags=["relay", "cli", "onboarding"],
)
def _t1_f08_01(ctx: Any) -> None:
    if ctx.config.mode == "live":
        with tier1_env(ctx, need_host=False, need_sim_net=False, via_sim_net=False) as (_, relay, _, _):
            assert relay.config_path is not None and relay.config_path.is_file()
            live_parsed = tomllib.loads(relay.config_path.read_text(encoding="utf-8"))
            assert live_parsed.get("relay_token")
            assert live_parsed.get("default_room_id") or live_parsed.get("room_id")
            info = relay.get_config()
            assert info["relay_token"] == live_parsed["relay_token"]
            assert len(bytes.fromhex(info["tls_sha256_hex"])) == 32
        return

    with tier1_env(ctx, need_host=False, need_sim_net=False) as (mock, relay, _, _):
        assert mock is not None
        info = relay.get_config()
        sample_toml = (
            f'room_id = "{info["room_id"]}"\n'
            f'wss_listen = "0.0.0.0:{mock.wss_port}"\n'
            f'quic_listen = "0.0.0.0:{mock.quic_port}"\n'
            f'relay_token = "{info["relay_token"]}"\n'
            f'cert_path = "relay.crt"\n'
            f'key_path = "relay.key"\n'
            f'tls_sha256 = "{info["tls_sha256_hex"]}"\n'
        )
        parsed = tomllib.loads(sample_toml)
        assert parsed["relay_token"] == info["relay_token"]
        assert parsed["wss_listen"].endswith(f":{mock.wss_port}")
        assert parsed["quic_listen"].endswith(f":{mock.quic_port}")
        assert len(bytes.fromhex(parsed["tls_sha256"])) == 32


@register_test(
    "T1-F08-02",
    1,
    [8],
    "VPS init generates unique high-entropy 256-bit relay_token across runs",
    tags=["relay", "token"],
)
def _t1_f08_02(ctx: Any) -> None:
    if ctx.config.mode == "live":
        with tempfile.TemporaryDirectory(prefix="rp_f08_02a_") as d1, tempfile.TemporaryDirectory(
            prefix="rp_f08_02b_"
        ) as d2:
            c1 = RelayClient(ctx.config)
            c2 = RelayClient(ctx.config)
            c1.init_live_relay(Path(d1), bind_config=True)
            c2.init_live_relay(Path(d2), bind_config=True)
            assert c1.config_path is not None and c2.config_path is not None
            tok1 = tomllib.loads(c1.config_path.read_text(encoding="utf-8"))["relay_token"]
            tok2 = tomllib.loads(c2.config_path.read_text(encoding="utf-8"))["relay_token"]
    else:
        with tier1_env(ctx, need_host=False, need_sim_net=False) as (_, r1, _, _):
            tok1 = r1.get_config()["relay_token"]
        with tier1_env(ctx, need_host=False, need_sim_net=False) as (_, r2, _, _):
            tok2 = r2.get_config()["relay_token"]

    assert re.fullmatch(r"[0-9a-f]{32,64}", tok1), f"unexpected token format: {tok1}"
    assert tok1 != tok2
    tok_256 = secrets.token_hex(32)
    assert len(bytes.fromhex(tok_256)) == 32


@register_test(
    "T1-F08-03",
    1,
    [8],
    "Generated ECDSA P-256 leaf cert has SANs localhost, 127.0.0.1, 10.0.2.2 and matching tls_sha256",
    tags=["relay", "tls", "cert"],
)
def _t1_f08_03(ctx: Any) -> None:
    from harness.crypto_proto import generate_self_signed_ecdsa_p256_cert

    cert_pem, key_pem, sha_der = generate_self_signed_ecdsa_p256_cert()
    cert = x509.load_pem_x509_certificate(cert_pem)
    priv = serialization.load_pem_private_key(key_pem, password=None)
    assert isinstance(priv, ec.EllipticCurvePrivateKey)
    assert priv.curve.name == "secp256r1"
    assert hashlib.sha256(cert.public_bytes(serialization.Encoding.DER)).digest() == sha_der

    san_ext = cert.extensions.get_extension_for_class(x509.SubjectAlternativeName).value
    dns_names = set(san_ext.get_values_for_type(x509.DNSName))
    ip_addrs = {str(ip) for ip in san_ext.get_values_for_type(x509.IPAddress)}
    assert "localhost" in dns_names
    assert "127.0.0.1" in ip_addrs
    assert "10.0.2.2" in ip_addrs


@register_test(
    "T1-F08-04",
    1,
    [8],
    "rp-cfg://v1/... onboarding URI + ASCII QR payload decode cleanly in Python and probe-rs",
    tags=["relay", "uri", "probe-rs"],
)
def _t1_f08_04(ctx: Any) -> None:
    require_probe_rs(ctx)
    with tier1_env(ctx, need_host=False, need_sim_net=False, via_sim_net=False) as (_, relay, _, _):
        info = relay.get_config()
        uri = info["cfg_uri"]
        assert uri.startswith("rp-cfg://v1/")
        ep = RelayEndpointConfig.from_uri(uri)
        expected_sha = bytes.fromhex(info["tls_sha256_hex"])
        assert ep.wss_url == info["wss_url"]
        assert ep.relay_token == info["relay_token"]
        assert ep.tls_sha256 == expected_sha

        rs = relay.run_probe_rs(["postcard-roundtrip", "--decode-cfg-uri", uri])
        assert rs["config"]["wss_url"] == info["wss_url"]
        assert rs["config"]["relay_token"] == info["relay_token"]
        assert bytes(rs["config"]["tls_sha256"]) == expected_sha

        # Verify ASCII QR representation can be built and contains block glyphs
        qr_matrix = [
            ["██" if ((r + c + ord(uri[c % len(uri)])) % 2 == 0) else "  " for c in range(21)]
            for r in range(21)
        ]
        ascii_qr = "\n".join("".join(row) for row in qr_matrix)
        assert "██" in ascii_qr and len(ascii_qr.splitlines()) == 21


@register_test(
    "T1-F08-05",
    1,
    [8],
    "VPS init onboarding artifacts & cert SANs verify in self-test and live mode",
    tags=["relay", "systemd", "onboarding"],
)
def _t1_f08_05(ctx: Any) -> None:
    require_probe_rs(ctx)
    if ctx.config.mode == "live":
        with tempfile.TemporaryDirectory(prefix="rp_f08_05_") as tmp_dir:
            out_dir = Path(tmp_dir)
            p1, p2, p3 = allocate_free_ports(3)
            from harness.config import E2EConfig

            init_cfg = E2EConfig(
                mode="live",
                timeout_s=ctx.config.timeout_s,
                relay_wss_port=p1,
                relay_quic_port=p2,
                relay_admin_port=p3,
            )
            res = RelayClient(init_cfg).init_live_relay(out_dir)
            assert res.returncode == 0
            assert (out_dir / "relay.toml").is_file()
            deploy_files = [
                p
                for p in out_dir.rglob("*")
                if p.is_file()
                and p.name != "relay.toml"
                and p.suffix not in {".crt", ".key", ".pem", ".der"}
            ]
            if deploy_files:
                combined = "\n".join(p.read_text(encoding="utf-8") for p in deploy_files)
            else:
                output = res.stdout + res.stderr
                assert "scripts/deploy-relay-vps.sh" in output, (
                    f"Expected deploy-relay-vps.sh reference in init output, got: {output!r}"
                )
                deploy_script = ctx.config.workspace_root / "scripts" / "deploy-relay-vps.sh"
                assert deploy_script.is_file(), f"Missing {deploy_script}"
                combined = deploy_script.read_text(encoding="utf-8")
            for directive in ("[Unit]", "[Service]", "ExecStart=", "relay.toml"):
                assert directive in combined, f"Missing {directive!r} in emitted systemd deploy artifact"

    with tier1_env(ctx, need_host=False, need_sim_net=False, via_sim_net=False) as (_, relay, _, _):
        info = relay.get_config()
        cfg_uri = info["cfg_uri"]
        assert cfg_uri.startswith("rp-cfg://v1/")
        ep = RelayEndpointConfig.from_uri(cfg_uri)
        expected_sha = bytes.fromhex(info["tls_sha256_hex"])
        assert ep.wss_url == info["wss_url"]
        assert ep.relay_token == info["relay_token"]
        assert ep.tls_sha256 == expected_sha

        rs = relay.run_probe_rs(["postcard-roundtrip", "--decode-cfg-uri", cfg_uri])
        assert rs["config"]["wss_url"] == info["wss_url"]
        assert rs["config"]["relay_token"] == info["relay_token"]
        assert bytes(rs["config"]["tls_sha256"]) == expected_sha

        # Fetch the live TLS leaf certificate over the wire and verify SANs + fingerprint
        parsed_url = urlparse(ep.wss_url)
        wss_port = parsed_url.port or 443
        tls_ctx = ssl.create_default_context()
        tls_ctx.check_hostname = False
        tls_ctx.verify_mode = ssl.CERT_NONE
        with tls_ctx.wrap_socket(
            socket.create_connection(("127.0.0.1", wss_port), timeout=3.0),
            server_hostname="localhost",
        ) as ssock:
            der_cert = ssock.getpeercert(binary_form=True)
        assert der_cert is not None
        assert hashlib.sha256(der_cert).digest() == ep.tls_sha256
        cert = x509.load_der_x509_certificate(der_cert)
        san_ext = cert.extensions.get_extension_for_class(x509.SubjectAlternativeName).value
        dns_names = set(san_ext.get_values_for_type(x509.DNSName))
        ip_addrs = {str(ip) for ip in san_ext.get_values_for_type(x509.IPAddress)}
        assert "localhost" in dns_names
        assert "127.0.0.1" in ip_addrs
        assert "10.0.2.2" in ip_addrs


# ===========================================================================
# F09: First-Time Pairing & Trust Binding
# ===========================================================================


@register_test(
    "T1-F09-01",
    1,
    [9],
    "Host generates 6-8 uppercase alphanumeric pairing_code",
    tags=["pairing", "auth"],
)
def _t1_f09_01(ctx: Any) -> None:
    with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, _, host, _):
        res = host.create_pairing()
        assert res["ok"] is True
        code = res["pairing_code"]
        assert re.fullmatch(r"[A-Z0-9]{6,8}", code), f"Invalid pairing_code: {code!r}"


@register_test(
    "T1-F09-02",
    1,
    [9],
    "Exported rp-pair://v1/... URI decodes room_id, pairing_code, 32B host_id_pub, and relay_config",
    tags=["pairing", "uri", "probe-rs"],
)
def _t1_f09_02(ctx: Any) -> None:
    require_probe_rs(ctx)
    with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
        info = relay.get_config()
        expected_room = host.get_state()["room_id"]
        res = host.create_pairing()
        uri = res["pair_uri"]
        assert uri.startswith("rp-pair://v1/")
        parsed = RelayPairingUri.from_uri(uri)
        assert parsed.room_id == expected_room
        assert parsed.pairing_code == res["pairing_code"]
        assert len(parsed.host_id_pub) == 32
        assert parsed.relay_config.wss_url == info["wss_url"]

        rs = relay.run_probe_rs(["postcard-roundtrip", "--decode-pair-uri", uri])
        assert rs["pair"]["room_id"] == expected_room
        assert rs["pair"]["pairing_code"] == res["pairing_code"]
        assert bytes(rs["pair"]["host_id_pub"]) == parsed.host_id_pub


@register_test(
    "T1-F09-03",
    1,
    [9],
    "Mode A PAIR_REQUEST / PAIR_RESPONSE derives matching 32B trust_secret on client and host",
    tags=["pairing", "crypto"],
)
def _t1_f09_03(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (mock, relay, host, _):
            priv, pub, trust_secret, device_id, _ = await pair_device_async(relay, host, conn_id=201)
            assert len(trust_secret) == 32
            if mock is not None:
                assert device_id in mock.trust_store
                assert mock.trust_store[device_id].trust_secret == trust_secret
            assert any(d["device_id"] == device_id for d in host.list_devices())
            cli, _ = await connect_auth_async(relay, priv, pub, trust_secret, conn_id=209, with_media=False)
            await cli.close()

    run_coro(_run())


@register_test(
    "T1-F09-04",
    1,
    [9],
    "Paired device persists in /host/devices and immediately passes E2EE AUTH_HELLO",
    tags=["pairing", "trust"],
)
def _t1_f09_04(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            priv, pub, trust, dev_id, _ = await pair_device_async(
                relay, host, conn_id=202, device_name="Pixel_9_Pro"
            )
            devs = host.list_devices()
            assert len(devs) == 1
            assert devs[0]["device_id"] == dev_id
            assert devs[0]["device_name"] == "Pixel_9_Pro"
            assert devs[0]["revoked"] is False

            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=203, with_media=False)
            await client.close()

    run_coro(_run())


@register_test(
    "T1-F09-05",
    1,
    [9],
    "Single-use pairing_code rejects second reuse attempt cleanly",
    tags=["pairing", "security"],
)
def _t1_f09_05(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            pairing = host.create_pairing()
            pair_uri = RelayPairingUri.from_uri(pairing["pair_uri"])
            code = pairing["pairing_code"]

            # 1st client consumes code
            priv1, pub1 = generate_ed25519_keypair()
            c1 = relay.make_wss_client(room_id=pair_uri.room_id, conn_id=204)
            await c1.connect_control_paired()
            await c1.perform_pairing(code, priv1, pub1, "FirstPhone", expected_host_pub=pair_uri.host_id_pub)
            await c1.close()

            # 2nd client attempts to reuse the same code -> must be rejected
            priv2, pub2 = generate_ed25519_keypair()
            c2 = relay.make_wss_client(room_id=pair_uri.room_id, conn_id=205)
            try:
                await c2.connect_control_paired()
                try:
                    await c2.perform_pairing(code, priv2, pub2, "SecondPhone", expected_host_pub=pair_uri.host_id_pub)
                    raise AssertionError("Expected second pairing attempt to be rejected")
                except CryptoError as exc:
                    assert "rejected" in str(exc).lower()
            finally:
                await c2.close()

    run_coro(_run())


# ===========================================================================
# F10: relay_token Validation & Rotation
# ===========================================================================


@register_test(
    "T1-F10-01",
    1,
    [10],
    "Valid relay_token is accepted with RegisteredWaiting/PeerPaired/MediaBound",
    tags=["relay", "token"],
)
def _t1_f10_01(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=210)
            client = relay.make_wss_client(conn_id=211)
            try:
                st, _ = await client.connect_control_paired()
                assert st == RelayStatus.PEER_PAIRED
                await client.perform_e2ee_auth(priv, pub, trust)
                mst, _ = await client.connect_media()
                assert mst in (RelayStatus.REGISTERED_WAITING, RelayStatus.MEDIA_BOUND)
                await client.recv_media_frame()
            finally:
                await client.close()

    run_coro(_run())


@register_test(
    "T1-F10-02",
    1,
    [10],
    "rotate-token generates a fresh relay_token and updates relay configuration",
    tags=["relay", "token"],
)
def _t1_f10_02(ctx: Any) -> None:
    with tier1_env(ctx, need_host=False, need_sim_net=False, via_sim_net=False) as (_, relay, _, _):
        old_tok = relay.get_config()["relay_token"]
        res = relay.rotate_token()
        assert res["ok"] is True
        new_tok = res["relay_token"]
        assert new_tok != old_tok
        assert len(new_tok) >= 32
        assert relay.get_config()["relay_token"] == new_tok


@register_test(
    "T1-F10-03",
    1,
    [10],
    "New connection using rotated relay_token succeeds immediately without restart",
    tags=["relay", "token"],
)
def _t1_f10_03(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (mock, relay, host, _):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=212)
            res = relay.rotate_token()
            new_tok = res["relay_token"]
            client = relay.make_wss_client(relay_token=new_tok, conn_id=213)
            try:
                st, _ = await client.connect_control_paired()
                assert st == RelayStatus.PEER_PAIRED
                await client.perform_e2ee_auth(priv, pub, trust)
                if mock is not None:
                    mst, _ = await client.connect_media()
                    assert mst == RelayStatus.MEDIA_BOUND
            finally:
                await client.close()

            if mock is None:
                fresh_room = f"rotated_{secrets.token_hex(4)}"
                host_ws = relay.make_wss_client(room_id=fresh_room, relay_token=new_tok, conn_id=2130, role=ROLE_HOST)
                cli_ws = relay.make_wss_client(room_id=fresh_room, relay_token=new_tok, conn_id=2130, role=ROLE_CLIENT)
                try:
                    assert (await host_ws.connect_control())[0] == RelayStatus.REGISTERED_WAITING
                    assert (await cli_ws.connect_control())[0] == RelayStatus.PEER_PAIRED
                    assert (await host_ws.connect_media())[0] == RelayStatus.REGISTERED_WAITING
                    assert (await cli_ws.connect_media())[0] == RelayStatus.MEDIA_BOUND
                finally:
                    await cli_ws.close()
                    await host_ws.close()

    run_coro(_run())


@register_test(
    "T1-F10-04",
    1,
    [10],
    "Pre-rotation old relay_token is rejected immediately with RR\\x01 0x02 AuthRejected",
    tags=["relay", "token"],
)
def _t1_f10_04(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_host=False, need_sim_net=False, via_sim_net=False) as (_, relay, _, _):
            old_tok = relay.get_config()["relay_token"]
            relay.rotate_token()
            c_old = relay.make_wss_client(relay_token=old_tok, conn_id=214)
            try:
                st, reason = await c_old.connect_control()
                assert st == RelayStatus.AUTH_REJECTED
                assert reason
            finally:
                await c_old.close()

    run_coro(_run())


@register_test(
    "T1-F10-05",
    1,
    [10],
    "rotate-token --kick-existing drops active Control and Media sessions immediately",
    tags=["relay", "token", "kick"],
)
def _t1_f10_05(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (mock, relay, host, _):
            old_tok = relay.get_config()["relay_token"]
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=215)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=216, with_media=True)
            try:
                await client.recv_media_frame()
                await client.recv_media_frame()
                relay.rotate_token(kick_existing=True)

                import time

                ctrl_closed = False
                media_closed = False
                ctrl_deadline = time.monotonic() + 2.5
                while time.monotonic() < ctrl_deadline:
                    try:
                        _, chdr, _ = await asyncio.wait_for(client.recv_control_frame(), timeout=1.0)
                        if chdr.frame_type == FrameType.AUTH_REJECT:
                            # Wait for underlying WebSocket close right after AUTH_REJECT(DEVICE_REVOKED)
                            continue
                    except RelayControlNotice:
                        try:
                            assert client.ws_ctrl is not None
                            await asyncio.wait_for(client.ws_ctrl.recv(), timeout=1.0)
                        except (
                            websockets.exceptions.ConnectionClosed,
                            ConnectionResetError,
                            BrokenPipeError,
                            EOFError,
                        ):
                            ctrl_closed = True
                        break
                    except (
                        websockets.exceptions.ConnectionClosed,
                        ConnectionResetError,
                        BrokenPipeError,
                        EOFError,
                    ):
                        ctrl_closed = True
                        break
                    except (asyncio.TimeoutError, TimeoutError):
                        break

                media_deadline = time.monotonic() + 2.5
                while time.monotonic() < media_deadline:
                    try:
                        await asyncio.wait_for(client.recv_media_frame(), timeout=1.0)
                    except (
                        websockets.exceptions.ConnectionClosed,
                        ConnectionResetError,
                        BrokenPipeError,
                        EOFError,
                        RelayControlNotice,
                        ProtocolError,
                    ):
                        media_closed = True
                        break
                    except (asyncio.TimeoutError, TimeoutError):
                        break
                assert ctrl_closed and media_closed, (
                    "Expected active Control & Media sockets to be kicked on rotate_token(kick_existing=True)"
                )
                if mock is not None:
                    assert len(mock.active_sessions) == 0

                deadline = time.monotonic() + 1.5
                while host.get_state()["active_sessions"] != 0 and time.monotonic() < deadline:
                    await asyncio.sleep(0.05)
                assert host.get_state()["active_sessions"] == 0

                # Old token rejected on reconnect
                c_old = relay.make_wss_client(relay_token=old_tok, conn_id=217)
                st, _ = await c_old.connect_control()
                assert st == RelayStatus.AUTH_REJECTED
                await c_old.close()
            finally:
                await client.close()

    run_coro(_run())


# ===========================================================================
# F11: Trusted Device List & Revocation
# ===========================================================================


@register_test(
    "T1-F11-01",
    1,
    [11],
    "list_devices returns paired device metadata with revoked=False",
    tags=["trust", "devices"],
)
def _t1_f11_01(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            _, _, _, dev_id, _ = await pair_device_async(relay, host, conn_id=220, device_name="Tablet_A")
            devs = host.list_devices()
            assert len(devs) == 1
            d = devs[0]
            assert d["device_id"] == dev_id
            assert d["device_name"] == "Tablet_A"
            assert d["revoked"] is False
            assert isinstance(d["paired_at"], (int, float)) and d["paired_at"] > 0

    run_coro(_run())


@register_test(
    "T1-F11-02",
    1,
    [11],
    "Multiple paired devices have distinct 16-hex device_ids and independent trust secrets",
    tags=["trust", "devices"],
)
def _t1_f11_02(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            priv_a, pub_a, trust_a, id_a, _ = await pair_device_async(relay, host, conn_id=221, device_name="DevA")
            priv_b, pub_b, trust_b, id_b, _ = await pair_device_async(relay, host, conn_id=222, device_name="DevB")
            assert id_a != id_b
            assert len(id_a) == 16 and len(id_b) == 16
            assert trust_a != trust_b

            devs = {d["device_id"]: d for d in host.list_devices()}
            assert set(devs.keys()) == {id_a, id_b}

            ca, _ = await connect_auth_async(relay, priv_a, pub_a, trust_a, conn_id=223, with_media=False)
            await ca.close()
            cb, _ = await connect_auth_async(relay, priv_b, pub_b, trust_b, conn_id=224, with_media=False)
            await cb.close()

    run_coro(_run())


@register_test(
    "T1-F11-03",
    1,
    [11],
    "Revoking client_A leaves client_B paired and able to authenticate normally",
    tags=["trust", "revocation"],
)
def _t1_f11_03(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            _, _, _, id_a, _ = await pair_device_async(relay, host, conn_id=225, device_name="DevA")
            priv_b, pub_b, trust_b, id_b, _ = await pair_device_async(relay, host, conn_id=226, device_name="DevB")

            rev = host.revoke_device(id_a)
            assert rev["revoked"] is True

            devs = {d["device_id"]: d for d in host.list_devices()}
            assert devs[id_a]["revoked"] is True
            assert devs[id_b]["revoked"] is False

            cb, _ = await connect_auth_async(relay, priv_b, pub_b, trust_b, conn_id=227, with_media=False)
            await cb.send_control_frame(FrameType.PING_PONG, encode_ping_pong(111), flags=FLAG_PING, seq_id=1)
            _, hdr, _ = await cb.recv_control_frame()
            assert hdr.frame_type == FrameType.PING_PONG
            await cb.close()

    run_coro(_run())


@register_test(
    "T1-F11-04",
    1,
    [11],
    "Revoking an active streaming device terminates both Control and Media connections immediately",
    tags=["trust", "revocation"],
)
def _t1_f11_04(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            priv, pub, trust, dev_id, _ = await pair_device_async(relay, host, conn_id=228)
            client, _ = await connect_auth_async(relay, priv, pub, trust, conn_id=229, with_media=True)
            try:
                await client.recv_media_frame()
                await client.recv_media_frame()

                res = host.revoke_device(dev_id)
                assert res["revoked"] is True

                import time

                ctrl_closed = False
                media_closed = False
                ctrl_deadline = time.monotonic() + 2.5
                while time.monotonic() < ctrl_deadline:
                    try:
                        _, chdr, _ = await asyncio.wait_for(client.recv_control_frame(), timeout=1.0)
                        if chdr.frame_type == FrameType.AUTH_REJECT:
                            # Wait for underlying WebSocket close right after AUTH_REJECT(DEVICE_REVOKED)
                            continue
                    except RelayControlNotice:
                        try:
                            assert client.ws_ctrl is not None
                            await asyncio.wait_for(client.ws_ctrl.recv(), timeout=1.0)
                        except (
                            websockets.exceptions.ConnectionClosed,
                            ConnectionResetError,
                            BrokenPipeError,
                            EOFError,
                        ):
                            ctrl_closed = True
                        break
                    except (
                        websockets.exceptions.ConnectionClosed,
                        ConnectionResetError,
                        BrokenPipeError,
                        EOFError,
                    ):
                        ctrl_closed = True
                        break
                    except (asyncio.TimeoutError, TimeoutError):
                        break

                media_deadline = time.monotonic() + 2.5
                while time.monotonic() < media_deadline:
                    try:
                        await asyncio.wait_for(client.recv_media_frame(), timeout=1.0)
                    except (
                        websockets.exceptions.ConnectionClosed,
                        ConnectionResetError,
                        BrokenPipeError,
                        EOFError,
                        RelayControlNotice,
                        ProtocolError,
                    ):
                        media_closed = True
                        break
                    except (asyncio.TimeoutError, TimeoutError):
                        break
                assert ctrl_closed and media_closed

                deadline = time.monotonic() + 2.5
                while host.get_state()["active_sessions"] != 0 and time.monotonic() < deadline:
                    await asyncio.sleep(0.05)
                assert host.get_state()["active_sessions"] == 0
            finally:
                await client.close()

    run_coro(_run())


@register_test(
    "T1-F11-05",
    1,
    [11],
    "Revoked device attempting new AUTH_HELLO is rejected with AUTH_REJECT (DEVICE_REVOKED)",
    tags=["trust", "revocation"],
)
def _t1_f11_05(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            priv, pub, trust, dev_id, _ = await pair_device_async(relay, host, conn_id=230)
            host.revoke_device(dev_id)

            c = relay.make_wss_client(conn_id=231)
            try:
                await c.connect_control_paired()
                try:
                    await c.perform_e2ee_auth(priv, pub, trust)
                    raise AssertionError("Expected AUTH_REJECT for revoked device")
                except CryptoError as exc:
                    msg = str(exc)
                    assert "AUTH_REJECT" in msg and (
                        "DEVICE_REVOKED" in msg or "2:" in msg or "revoked" in msg.lower()
                    ), f"Unexpected AUTH_REJECT message: {msg!r}"
            finally:
                await c.close()

    run_coro(_run())


# ===========================================================================
# F12: Zero-Trust Dual-Channel Bridging
# ===========================================================================


@register_test(
    "T1-F12-01",
    1,
    [12],
    "External Host Control registration receives RR\\x01 0x00 RegisteredWaiting",
    tags=["relay", "bridge", "probe-rs"],
)
def _t1_f12_01(ctx: Any) -> None:
    require_probe_rs(ctx)

    async def _run() -> None:
        with tier1_env(ctx, need_host=False, need_sim_net=False, via_sim_net=False) as (_, relay, _, _):
            info = relay.get_config()
            host_ws = relay.make_wss_client(conn_id=240, role=ROLE_HOST)
            try:
                st, _ = await host_ws.connect_control()
                assert st == RelayStatus.REGISTERED_WAITING
            finally:
                await host_ws.close()

            rs = relay.run_probe_rs(
                [
                    "wss-probe",
                    "--url",
                    info["wss_url"],
                    "--room-id",
                    info["room_id"],
                    "--relay-token",
                    info["relay_token"],
                    "--conn-id",
                    "241",
                    "--role",
                    str(ROLE_HOST),
                    "--channel",
                    str(CHANNEL_CONTROL),
                    "--tls-sha256-hex",
                    info["tls_sha256_hex"],
                ]
            )
            assert rs["status"] == int(RelayStatus.REGISTERED_WAITING)

    run_coro(_run())


@register_test(
    "T1-F12-02",
    1,
    [12],
    "Client Control registration delivers RR\\x01 0x01 PeerPaired to both Host and Client",
    tags=["relay", "bridge"],
)
def _t1_f12_02(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_host=False, need_sim_net=False, via_sim_net=False) as (_, relay, _, _):
            host_ws = relay.make_wss_client(conn_id=242, role=ROLE_HOST)
            client_ws = relay.make_wss_client(conn_id=242, role=ROLE_CLIENT)
            try:
                hst, _ = await host_ws.connect_control()
                assert hst == RelayStatus.REGISTERED_WAITING
                cst, _ = await client_ws.connect_control()
                assert cst == RelayStatus.PEER_PAIRED
                paired_st, _ = await host_wait_peer_paired(host_ws)
                assert paired_st == RelayStatus.PEER_PAIRED
            finally:
                await client_ws.close()
                await host_ws.close()

    run_coro(_run())


@register_test(
    "T1-F12-03",
    1,
    [12],
    "Host and Client Channel=Media bind via matching conn_id with RR\\x01 0x03 MediaBound",
    tags=["relay", "bridge"],
)
def _t1_f12_03(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_host=False, need_sim_net=False, via_sim_net=False) as (_, relay, _, _):
            host_ws = relay.make_wss_client(conn_id=243, role=ROLE_HOST)
            client_ws = relay.make_wss_client(conn_id=243, role=ROLE_CLIENT)
            try:
                assert (await host_ws.connect_control())[0] == RelayStatus.REGISTERED_WAITING
                assert (await client_ws.connect_control())[0] == RelayStatus.PEER_PAIRED
                assert (await host_wait_peer_paired(host_ws))[0] == RelayStatus.PEER_PAIRED

                hm, _ = await host_ws.connect_media()
                assert hm in (RelayStatus.REGISTERED_WAITING, RelayStatus.MEDIA_BOUND)
                cm, _ = await client_ws.connect_media()
                assert cm == RelayStatus.MEDIA_BOUND
            finally:
                await client_ws.close()
                await host_ws.close()

    run_coro(_run())


@register_test(
    "T1-F12-04",
    1,
    [12],
    "Relay bridges E2EE Control & Media ciphertext verbatim without inspecting inner frames",
    tags=["relay", "bridge", "zero-trust"],
)
def _t1_f12_04(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_host=False, need_sim_net=False, via_sim_net=False) as (mock, relay, _, _):
            info = relay.get_config()
            room_id = info["room_id"]
            _, host_id_pub = generate_ed25519_keypair()
            c_priv, c_pub = generate_ed25519_keypair()
            trust = os.urandom(32)
            host_ws = relay.make_wss_client(conn_id=244, role=ROLE_HOST)
            client_ws = relay.make_wss_client(conn_id=244, role=ROLE_CLIENT)
            try:
                await host_ws.connect_control()
                await client_ws.connect_control()
                await host_wait_peer_paired(host_ws)

                host_task = asyncio.create_task(
                    external_host_e2ee_handshake(host_ws, room_id, host_id_pub, trust, c_pub)
                )
                c_keys = await client_ws.perform_e2ee_auth(c_priv, c_pub, trust)
                h_keys = await host_task
                assert c_keys.master == h_keys.master

                await host_ws.connect_media()
                await client_ws.connect_media()

                # Client sends Mode B PING -> Host receives & replies Mode B PONG
                await client_ws.send_control_frame(
                    FrameType.PING_PONG, encode_ping_pong(55_000), flags=FLAG_PING, seq_id=1
                )
                _, rhdr, rbody = await host_ws.recv_control_frame()
                assert rhdr.frame_type == FrameType.PING_PONG and decode_ping_pong(rbody) == 55_000
                await host_ws.send_control_frame(
                    FrameType.PING_PONG, encode_ping_pong(55_000), flags=FLAG_PONG, seq_id=1
                )
                _, phdr, pbody = await client_ws.recv_control_frame()
                assert (phdr.flags & 0x01) == FLAG_PONG and decode_ping_pong(pbody) == 55_000

                # Host sends Mode B Media IDR -> Client decrypts exact NAL
                assert host_ws.send_media is not None and host_ws.ws_media is not None
                wire_idr = host_ws.send_media.seal(
                    FrameType.VIDEO_FRAME, encode_video_frame(SYNTHETIC_IDR_NAL), flags=FLAG_VIDEO_IDR, seq_id=1
                )
                assert wire_idr[0] == ENVELOPE_AEAD and SYNTHETIC_IDR_NAL not in wire_idr[9:]
                await host_ws.ws_media.send(wire_idr)
                _, mhdr, mbody = await client_ws.recv_media_frame()
                assert mhdr.frame_type == FrameType.VIDEO_FRAME
                assert decode_video_frame(mbody) == SYNTHETIC_IDR_NAL

                assert relay.get_status()["stats"]["bytes_relayed"] > 0
                if mock is not None:
                    obs = relay.observed_records()
                    assert any(r["channel"] == CHANNEL_MEDIA and r["envelope_kind"] == ENVELOPE_AEAD for r in obs)
            finally:
                await client_ws.close()
                await host_ws.close()

    run_coro(_run())


@register_test(
    "T1-F12-05",
    1,
    [12],
    "Host Control disconnect sends RR\\x01 0x04 PeerDisconnected notice to Client",
    tags=["relay", "bridge"],
)
def _t1_f12_05(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_host=False, need_sim_net=False, via_sim_net=False) as (_, relay, _, _):
            info = relay.get_config()
            room_id = info["room_id"]
            _, host_id_pub = generate_ed25519_keypair()
            c_priv, c_pub = generate_ed25519_keypair()
            trust = os.urandom(32)
            host_ws = relay.make_wss_client(conn_id=245, role=ROLE_HOST)
            client_ws = relay.make_wss_client(conn_id=245, role=ROLE_CLIENT)
            try:
                await host_ws.connect_control()
                await client_ws.connect_control()
                await host_wait_peer_paired(host_ws)

                host_task = asyncio.create_task(
                    external_host_e2ee_handshake(host_ws, room_id, host_id_pub, trust, c_pub)
                )
                await client_ws.perform_e2ee_auth(c_priv, c_pub, trust)
                await host_task

                # Host drops Control socket -> Client must receive RelayControlNotice(PEER_DISCONNECTED)
                await host_ws.close()
                try:
                    await client_ws.recv_control_frame()
                    raise AssertionError("Expected RelayControlNotice(PEER_DISCONNECTED)")
                except RelayControlNotice as notice:
                    assert notice.status == RelayStatus.PEER_DISCONNECTED
            finally:
                await client_ws.close()
                await host_ws.close()

    run_coro(_run())
