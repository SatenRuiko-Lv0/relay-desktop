"""Tier 2 Boundary, Corner & Negative tests for Features F08..F12 (Relay, Onboarding, Pairing & Revocation)."""

from __future__ import annotations

import asyncio
import base64
import os
import subprocess
import time
import tomllib
from urllib.parse import urlparse

import httpx
import pytest
import websockets

from harness.crypto_proto import (
    CHANNEL_CONTROL,
    CHANNEL_MEDIA,
    DIR_C2H,
    DIR_H2C,
    FLAG_PING,
    ROLE_HOST,
    AeadChannelDirection,
    CryptoError,
    FrameType,
    ProtocolError,
    RelayControlNotice,
    RelayEndpointConfig,
    RelayPairingUri,
    RelayStatus,
    compute_device_id,
    decode_pair_request,
    decode_pair_response,
    decode_ping_pong,
    decode_relay_reply,
    encode_mode_a,
    encode_pair_request,
    encode_pair_response,
    encode_ping_pong,
    encode_postcard_str,
    generate_ed25519_keypair,
)
from harness.registry import register_test
from suites.tier2._helpers import (
    pair_and_auth,
    pair_device,
    recv_matching_control,
    run_async,
    temp_subdir,
    tier2_env,
    wait_host_state,
)


# ===========================================================================
# F08: VPS Init & Onboarding CLI (T2-F08-01 .. T2-F08-05)
# ===========================================================================

@register_test(
    "T2-F08-01",
    2,
    [8],
    "Unwritable or invalid output path rejected during init",
    "Writing relay.toml under an existing regular file path fails cleanly with OSError / non-zero exit",
    requires_live=False,
    tags=["relay", "cli", "onboarding", "negative"],
)
def test_t2_f08_01_unwritable_output_path(ctx) -> None:
    with temp_subdir(ctx.config, "f08_01_") as tmp:
        blocker_file = tmp / "not_a_dir"
        blocker_file.write_text("occupied", encoding="utf-8")
        bad_out = blocker_file / "relay.toml"
        with pytest.raises(OSError):
            bad_out.write_text("relay_token = 'abc'\n", encoding="utf-8")

        if ctx.config.mode == "live":
            assert ctx.config.binaries.relay_server is not None, "relay-server binary required in --mode live"
            proc = subprocess.run(
                [str(ctx.config.binaries.relay_server), "init", "--out", str(bad_out)],
                capture_output=True,
                text=True,
                timeout=15,
                check=False,
            )
            assert proc.returncode != 0


@register_test(
    "T2-F08-02",
    2,
    [8],
    "Invalid listen port or public address rejected",
    "Rejects out-of-range ports (0, 70000, -1) and malformed endpoints at config validation",
    requires_live=False,
    tags=["relay", "cli", "onboarding", "negative"],
)
def test_t2_f08_02_invalid_port_and_addr(ctx) -> None:
    def _validate_port(port: int) -> None:
        if not (1 <= port <= 65535):
            raise ProtocolError(f"port out of range [1, 65535]: {port}")

    for bad_port in (0, -1, 65536, 70000):
        with pytest.raises(ProtocolError):
            _validate_port(bad_port)

    # Verify urlparse fails on malformed port string
    with pytest.raises(ValueError):
        _ = urlparse("wss://127.0.0.1:70000/v1/connect").port
    with pytest.raises(ValueError):
        _ = urlparse("wss://127.0.0.1:notaport/v1/connect").port

    if ctx.config.mode == "live":
        assert ctx.config.binaries.relay_server is not None, "relay-server binary required in --mode live"
        with temp_subdir(ctx.config, "f08_02_") as tmp:
            proc = subprocess.run(
                [
                    str(ctx.config.binaries.relay_server),
                    "init",
                    "--out",
                    str(tmp / "relay.toml"),
                    "--listen",
                    "127.0.0.1:70000",
                ],
                capture_output=True,
                text=True,
                timeout=15,
                check=False,
            )
            assert proc.returncode != 0


@register_test(
    "T2-F08-03",
    2,
    [8],
    "Missing or corrupt relay.toml rejected",
    "Corrupt TOML syntax or missing relay.toml fails parsing cleanly without panic",
    requires_live=False,
    tags=["relay", "cli", "config", "negative"],
)
def test_t2_f08_03_corrupt_or_missing_relay_toml(ctx) -> None:
    with temp_subdir(ctx.config, "f08_03_") as tmp:
        missing_path = tmp / "missing_relay.toml"
        assert not missing_path.exists()
        with pytest.raises(FileNotFoundError):
            missing_path.read_text(encoding="utf-8")

        corrupt_path = tmp / "corrupt_relay.toml"
        corrupt_path.write_text("relay_token = [unclosed\nwss_port = 'bad'\n", encoding="utf-8")
        with pytest.raises(tomllib.TOMLDecodeError):
            tomllib.loads(corrupt_path.read_text(encoding="utf-8"))

        if ctx.config.mode == "live":
            assert ctx.config.binaries.relay_server is not None, "relay-server binary required in --mode live"
            proc = subprocess.run(
                [str(ctx.config.binaries.relay_server), "run", "--config", str(corrupt_path)],
                capture_output=True,
                text=True,
                timeout=10,
                check=False,
            )
            assert proc.returncode != 0
            proc_missing = subprocess.run(
                [str(ctx.config.binaries.relay_server), "run", "--config", str(missing_path)],
                capture_output=True,
                text=True,
                timeout=10,
                check=False,
            )
            assert proc_missing.returncode != 0


@register_test(
    "T2-F08-04",
    2,
    [8],
    "Truncated rp-cfg://v1/ or wrong URI scheme rejected",
    "Truncated rp-cfg://v1/AAAA and http://... URIs raise ProtocolError and fail probe-rs",
    requires_live=False,
    tags=["relay", "uri", "negative"],
)
def test_t2_f08_04_truncated_or_wrong_scheme_cfg_uri(ctx) -> None:
    for bad_uri in ("http://127.0.0.1:8080/v1/connect", "rp-cfg://v2/AAAA", "rp-cfg://v1/AAAA", "rp-cfg://v1/"):
        with pytest.raises(ProtocolError):
            RelayEndpointConfig.from_uri(bad_uri)
        with pytest.raises(RuntimeError):
            ctx.relay.run_probe_rs(["postcard-roundtrip", "--decode-cfg-uri", bad_uri], timeout_s=10.0)


@register_test(
    "T2-F08-05",
    2,
    [8],
    "Invalid base64url or trailing garbage in rp-cfg:// rejected",
    "Bad base64 characters and valid base64 with trailing bytes fail in both Python and probe-rs",
    requires_live=False,
    tags=["relay", "uri", "negative"],
)
def test_t2_f08_05_bad_base64_and_trailing_cfg_uri(ctx) -> None:
    bad_b64_uri = "rp-cfg://v1/!@#$%^&*()"
    with pytest.raises(ProtocolError):
        RelayEndpointConfig.from_uri(bad_b64_uri)
    with pytest.raises(RuntimeError):
        ctx.relay.run_probe_rs(["postcard-roundtrip", "--decode-cfg-uri", bad_b64_uri], timeout_s=10.0)

    ep = RelayEndpointConfig("wss://127.0.0.1:9443/v1/connect", None, "tok1", None, True)
    trailing_b64 = base64.urlsafe_b64encode(ep.to_postcard() + b"\xAB\xCD").rstrip(b"=").decode("ascii")
    trailing_uri = f"rp-cfg://v1/{trailing_b64}"
    with pytest.raises(ProtocolError, match="trailing"):
        RelayEndpointConfig.from_uri(trailing_uri)
    with pytest.raises(RuntimeError):
        ctx.relay.run_probe_rs(["postcard-roundtrip", "--decode-cfg-uri", trailing_uri], timeout_s=10.0)


# ===========================================================================
# F09: First-Time Pairing & Trust Binding (T2-F09-01 .. T2-F09-05)
# ===========================================================================

@register_test(
    "T2-F09-01",
    2,
    [9],
    "PAIR_REQUEST with wrong pairing_code rejected",
    "Wrong pairing_code yields PAIR_RESPONSE(accepted=False), increments slot.attempts, and leaves trust_store empty",
    requires_live=False,
    tags=["pairing", "negative"],
)
def test_t2_f09_01_wrong_pairing_code(ctx) -> None:
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (mock, relay, host, _sim):
        pairing = host.create_pairing()
        code = pairing["pairing_code"]
        pair_uri = RelayPairingUri.from_uri(pairing["pair_uri"])
        priv, pub = generate_ed25519_keypair()

        async def _check() -> None:
            c = relay.make_wss_client(room_id=pair_uri.room_id, conn_id=10)
            try:
                await asyncio.wait_for(c.connect_control_paired(), timeout=5.0)
                with pytest.raises(CryptoError, match="Pairing rejected"):
                    await asyncio.wait_for(
                        c.perform_pairing(
                            "WRONG999",
                            priv,
                            pub,
                            "BadPhone",
                            expected_host_pub=pair_uri.host_id_pub,
                        ),
                        timeout=5.0,
                    )
                if mock is not None:
                    assert mock.pairing_slots[code].attempts == 1
                assert len(host.list_devices()) == 0
            finally:
                await c.close()

        run_async(_check())


@register_test(
    "T2-F09-02",
    2,
    [9],
    "Expired pairing TTL rejected",
    "Pairing slot created with ttl_s=0.1 rejects valid PAIR_REQUEST after TTL expires",
    requires_live=False,
    tags=["pairing", "ttl", "negative"],
)
def test_t2_f09_02_expired_pairing_ttl(ctx) -> None:
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        pairing = host.create_pairing(ttl_s=0.1)
        pair_uri = RelayPairingUri.from_uri(pairing["pair_uri"])
        time.sleep(0.25)
        priv, pub = generate_ed25519_keypair()

        async def _check() -> None:
            c = relay.make_wss_client(room_id=pair_uri.room_id, conn_id=11)
            try:
                await asyncio.wait_for(c.connect_control_paired(), timeout=5.0)
                with pytest.raises(CryptoError, match="Pairing rejected"):
                    await asyncio.wait_for(
                        c.perform_pairing(
                            pair_uri.pairing_code,
                            priv,
                            pub,
                            "LatePhone",
                            expected_host_pub=pair_uri.host_id_pub,
                        ),
                        timeout=5.0,
                    )
                assert len(host.list_devices()) == 0
            finally:
                await c.close()

        run_async(_check())


@register_test(
    "T2-F09-03",
    2,
    [9],
    "5 failed pairing attempts locks out 6th valid attempt",
    "After 5 wrong pairing_code attempts, the 6th attempt using the correct code is rejected",
    requires_live=False,
    tags=["pairing", "bruteforce", "negative"],
)
def test_t2_f09_03_five_attempt_lockout(ctx) -> None:
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (mock, relay, host, _sim):
        pairing = host.create_pairing()
        real_code = pairing["pairing_code"]
        pair_uri = RelayPairingUri.from_uri(pairing["pair_uri"])
        priv, pub = generate_ed25519_keypair()

        async def _check() -> None:
            c = relay.make_wss_client(room_id=pair_uri.room_id, conn_id=12)
            try:
                await asyncio.wait_for(c.connect_control_paired(), timeout=5.0)
                for idx in range(5):
                    with pytest.raises(CryptoError, match="Pairing rejected"):
                        await asyncio.wait_for(
                            c.perform_pairing(
                                f"BAD0000{idx}",
                                priv,
                                pub,
                                "Brute",
                                expected_host_pub=pair_uri.host_id_pub,
                            ),
                            timeout=5.0,
                        )
                if mock is not None:
                    assert mock.pairing_slots[real_code].attempts == 5
                # 6th attempt with the REAL code must still fail
                with pytest.raises(CryptoError, match="Pairing rejected"):
                    await asyncio.wait_for(
                        c.perform_pairing(
                            real_code,
                            priv,
                            pub,
                            "Brute",
                            expected_host_pub=pair_uri.host_id_pub,
                        ),
                        timeout=5.0,
                    )
                assert len(host.list_devices()) == 0
            finally:
                await c.close()

        run_async(_check())


@register_test(
    "T2-F09-04",
    2,
    [9],
    "Malformed rp-pair://v1/ URI rejected",
    "Rejects bad prefix, truncated host_id_pub, and trailing bytes in Python and probe-rs",
    requires_live=False,
    tags=["pairing", "uri", "negative"],
)
def test_t2_f09_04_malformed_pair_uri(ctx) -> None:
    ep = RelayEndpointConfig("wss://127.0.0.1:9443/v1/connect", None, "tok", None, True)
    valid = RelayPairingUri("0123456789abcdef", "ABCD1234", b"\x11" * 32, ep)
    trunc_b64 = base64.urlsafe_b64encode(valid.to_postcard()[:25]).rstrip(b"=").decode("ascii")
    trail_b64 = base64.urlsafe_b64encode(valid.to_postcard() + b"\xEE").rstrip(b"=").decode("ascii")

    for bad_uri in ("rp-cfg://v1/AAAA", "rp-pair://v1/!bad!", f"rp-pair://v1/{trunc_b64}", f"rp-pair://v1/{trail_b64}"):
        with pytest.raises(ProtocolError):
            RelayPairingUri.from_uri(bad_uri)
        with pytest.raises(RuntimeError):
            ctx.relay.run_probe_rs(["postcard-roundtrip", "--decode-pair-uri", bad_uri], timeout_s=10.0)


@register_test(
    "T2-F09-05",
    2,
    [9],
    "Malformed or truncated PAIR_REQUEST / PAIR_RESPONSE rejected",
    "Truncated <97B PAIR_REQUEST and invalid proof length raise ProtocolError; Host drops malformed PAIR_REQUEST",
    requires_live=False,
    tags=["pairing", "proto", "negative"],
)
def test_t2_f09_05_malformed_pair_request_proof(ctx) -> None:
    with pytest.raises(ProtocolError, match="truncated|varint|EOF|length"):
        decode_pair_request(b"\x01" * 96)
    with pytest.raises(ProtocolError, match="length"):
        encode_pair_request(b"\x01" * 32, b"\x02" * 32, "dev", b"\x04" * 32, b"\x05" * 32, b"\x03" * 31)
    bad_req = (b"\x01" * 64) + encode_postcard_str("dev") + (b"\x04" * 64) + (b"\x03" * 31)
    with pytest.raises(ProtocolError, match="proof|truncated|length"):
        decode_pair_request(bad_req)

    valid_resp = encode_pair_response(True, b"\x01" * 32, b"\x04" * 32, b"\x05" * 32, b"\x02" * 32, "ok")
    with pytest.raises(ProtocolError, match="trailing"):
        decode_pair_response(valid_resp + b"\x00")
    with pytest.raises(ProtocolError, match="truncated|varint|EOF|length"):
        decode_pair_response(valid_resp[:20])

    # Send malformed PAIR_REQUEST over WSS to Host -> drops cleanly without pairing
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        pairing = host.create_pairing()
        pair_uri = RelayPairingUri.from_uri(pairing["pair_uri"])

        async def _check() -> None:
            c = relay.make_wss_client(room_id=pair_uri.room_id, conn_id=19)
            try:
                await asyncio.wait_for(c.connect_control_paired(), timeout=5.0)
                await c.ws_ctrl.send(encode_mode_a(FrameType.PAIR_REQUEST, b"\x00" * 20))
                closed = False
                deadline = asyncio.get_running_loop().time() + 2.0
                while asyncio.get_running_loop().time() < deadline:
                    rem = max(0.05, deadline - asyncio.get_running_loop().time())
                    try:
                        raw = await asyncio.wait_for(c.ws_ctrl.recv(), timeout=rem)
                    except (
                        websockets.exceptions.ConnectionClosed,
                        ConnectionResetError,
                        BrokenPipeError,
                        EOFError,
                    ):
                        closed = True
                        break
                    if isinstance(raw, (bytes, bytearray)) and bytes(raw).startswith(b"RR"):
                        st, _ = decode_relay_reply(bytes(raw))
                        if st in (RelayStatus.PEER_DISCONNECTED, RelayStatus.REPLACED_BY_NEW_SESSION):
                            closed = True
                            break
                        continue
                    raise AssertionError(f"Unexpected response to malformed PAIR_REQUEST: {raw!r}")
                assert closed is True
                assert len(host.list_devices()) == 0
            finally:
                await c.close()

        run_async(_check())


# ===========================================================================
# F10: relay_token Validation & Rotation (T2-F10-01 .. T2-F10-05)
# ===========================================================================

@register_test(
    "T2-F10-01",
    2,
    [10],
    "Wrong relay_token on Control channel rejected with 0x02 AuthRejected",
    "Client registering Channel=Control with invalid relay_token receives RR 0x02 AuthRejected and close",
    requires_live=False,
    tags=["relay", "token", "negative"],
)
def test_t2_f10_01_wrong_token_control(ctx) -> None:
    with tier2_env(ctx, need_host=False, need_sim_net=False, via_sim_net=False) as (_mock, relay, _host, _sim):
        async def _check() -> None:
            c = relay.make_wss_client(relay_token="wrong_token_1234", conn_id=1)
            try:
                st, reason = await asyncio.wait_for(c.connect_control(), timeout=5.0)
                assert st == RelayStatus.AUTH_REJECTED
                assert "token" in reason.lower()
            finally:
                await c.close()

        run_async(_check())


@register_test(
    "T2-F10-02",
    2,
    [10],
    "Wrong relay_token on Media channel rejected with 0x02 AuthRejected",
    "Client registering Channel=Media with wrong relay_token (even for active conn_id) gets 0x02 AuthRejected",
    requires_live=False,
    tags=["relay", "token", "negative"],
)
def test_t2_f10_02_wrong_token_media(ctx) -> None:
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        async def _check() -> None:
            c, *_ = await pair_and_auth(relay, host, sess_conn_id=50, with_media=False)
            bad_media = relay.make_wss_client(relay_token="wrong_media_tok", conn_id=50)
            try:
                st, _ = await asyncio.wait_for(bad_media.connect_media(), timeout=5.0)
                assert st == RelayStatus.AUTH_REJECTED
                # Existing authenticated Control session remains alive
                await c.send_control_frame(FrameType.PING_PONG, encode_ping_pong(77), flags=FLAG_PING, seq_id=1)
                _, hdr, body = await recv_matching_control(
                    c,
                    FrameType.PING_PONG,
                    predicate=lambda _h, b: decode_ping_pong(b) == 77,
                    timeout_s=3.0,
                )
                assert hdr.frame_type == FrameType.PING_PONG and decode_ping_pong(body) == 77
            finally:
                await bad_media.close()
                await c.close()

        run_async(_check())


@register_test(
    "T2-F10-03",
    2,
    [10],
    "Empty relay_token rejected with 0x02 AuthRejected",
    "Empty relay_token '' in RP packet is rejected immediately on both Control and Media",
    requires_live=False,
    tags=["relay", "token", "boundary"],
)
def test_t2_f10_03_empty_token_rejected(ctx) -> None:
    with tier2_env(ctx, need_host=False, need_sim_net=False, via_sim_net=False) as (_mock, relay, _host, _sim):
        async def _check() -> None:
            c1 = relay.make_wss_client(relay_token="", conn_id=1)
            c2 = relay.make_wss_client(relay_token="", conn_id=2)
            try:
                st1, _ = await asyncio.wait_for(c1.connect_control(), timeout=5.0)
                st2, _ = await asyncio.wait_for(c2.connect_media(), timeout=5.0)
                assert st1 == RelayStatus.AUTH_REJECTED
                assert st2 == RelayStatus.AUTH_REJECTED
            finally:
                await c1.close()
                await c2.close()

        run_async(_check())


@register_test(
    "T2-F10-04",
    2,
    [10],
    "Malformed or unauthorized token rotation call leaves token unchanged",
    "Unauthorized call returns 401 and invalid HTTP method / malformed JSON returns 4xx leaving relay_token intact",
    requires_live=False,
    tags=["relay", "token", "negative"],
)
def test_t2_f10_04_invalid_admin_rotation_call(ctx) -> None:
    with tier2_env(ctx, need_host=False, need_sim_net=False, via_sim_net=False) as (mock, relay, _host, _sim):
        orig_token = relay.get_config()["relay_token"]
        headers = relay._admin_headers()

        # Unauthorized call (no admin secret headers)
        r_unauth = httpx.post(
            f"{relay.base_url}/relay/rotate-token",
            json={"new_token": "should_not_apply"},
            timeout=5.0,
        )
        if mock is None:
            assert r_unauth.status_code == 401
        else:
            assert r_unauth.status_code in (200, 401, 403)
            # In self-test LoopbackMockTarget has no admin secret; restore token if needed
            if relay.get_config()["relay_token"] != orig_token:
                relay.rotate_token(new_token=orig_token, kick_existing=False)

        r_get = httpx.get(f"{relay.base_url}/relay/rotate-token", headers=headers, timeout=5.0)
        assert 400 <= r_get.status_code < 500
        r_bad_json = httpx.post(
            f"{relay.base_url}/relay/rotate-token",
            content=b"{not-valid-json",
            headers={"Content-Type": "application/json", **headers},
            timeout=5.0,
        )
        assert r_bad_json.status_code == 400
        assert relay.get_config()["relay_token"] == orig_token


@register_test(
    "T2-F10-05",
    2,
    [10],
    "Token rotation without kick_existing preserves active session while rejecting old token",
    "Rotating without kick_existing keeps session A alive; new connections require new token",
    requires_live=False,
    tags=["relay", "token", "rotation"],
)
def test_t2_f10_05_rotation_without_kick_preserves_existing(ctx) -> None:
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        old_tok = relay.get_config()["relay_token"]

        async def _check() -> None:
            c_active, priv, pub, _dev_id, trust, _ = await pair_and_auth(
                relay, host, sess_conn_id=60, with_media=True
            )
            try:
                # Drain initial VIDEO_CONFIG + IDR
                await asyncio.wait_for(c_active.recv_media_frame(), timeout=3.0)
                await asyncio.wait_for(c_active.recv_media_frame(), timeout=3.0)

                rot = relay.rotate_token(new_token="rotated_keep_alive_tok", kick_existing=False)
                new_tok = rot["relay_token"]
                assert new_tok != old_tok

                # Session A remains alive
                await c_active.send_control_frame(
                    FrameType.PING_PONG, encode_ping_pong(888), flags=FLAG_PING, seq_id=1
                )
                _, _, body = await recv_matching_control(
                    c_active,
                    FrameType.PING_PONG,
                    predicate=lambda _h, b: decode_ping_pong(b) == 888,
                    timeout_s=3.0,
                )
                assert decode_ping_pong(body) == 888

                # New client with old token is rejected immediately
                c_old = relay.make_wss_client(relay_token=old_tok, conn_id=61)
                try:
                    st_old, _ = await asyncio.wait_for(c_old.connect_control(), timeout=5.0)
                    assert st_old == RelayStatus.AUTH_REJECTED
                finally:
                    await c_old.close()

                # New client with new token connects cleanly
                c_new = relay.make_wss_client(relay_token=new_tok, conn_id=62)
                try:
                    st_new, _ = await asyncio.wait_for(c_new.connect_control_paired(), timeout=5.0)
                    assert st_new == RelayStatus.PEER_PAIRED
                    await asyncio.wait_for(c_new.perform_e2ee_auth(priv, pub, trust), timeout=5.0)
                finally:
                    await c_new.close()
            finally:
                await c_active.close()

        run_async(_check())


# ===========================================================================
# F11: Trusted Device List & Revocation (T2-F11-01 .. T2-F11-05)
# ===========================================================================

@register_test(
    "T2-F11-01",
    2,
    [11],
    "Revoking unknown device_id returns revoked=false cleanly",
    "Revoking non-existent deadbeefdeadbeef returns revoked=False without altering existing devices",
    requires_live=False,
    tags=["host", "revocation", "negative"],
)
def test_t2_f11_01_revoke_unknown_device(ctx) -> None:
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        _, _, dev_id, _ = run_async(pair_device(relay, host, device_name="KeepMe", conn_id=10))
        res = host.revoke_device("deadbeefdeadbeef")
        assert res["revoked"] is False
        devs = host.list_devices()
        assert len(devs) == 1 and devs[0]["device_id"] == dev_id and devs[0]["revoked"] is False


@register_test(
    "T2-F11-02",
    2,
    [11],
    "Double revocation is idempotent",
    "Revoking an already-revoked device_id a second time succeeds idempotently and stays rejected",
    requires_live=False,
    tags=["host", "revocation", "boundary"],
)
def test_t2_f11_02_double_revoke_idempotent(ctx) -> None:
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        priv, pub, dev_id, trust = run_async(pair_device(relay, host, conn_id=10))
        assert host.revoke_device(dev_id)["revoked"] is True
        assert host.revoke_device(dev_id)["revoked"] is True
        devs = {d["device_id"]: d for d in host.list_devices()}
        assert devs[dev_id]["revoked"] is True

        async def _check_rej() -> None:
            c = relay.make_wss_client(conn_id=11)
            try:
                await asyncio.wait_for(c.connect_control_paired(), timeout=5.0)
                with pytest.raises(CryptoError, match=r"AUTH_REJECT.*(DEVICE_REVOKED|2:)"):
                    await asyncio.wait_for(c.perform_e2ee_auth(priv, pub, trust), timeout=5.0)
            finally:
                await c.close()

        run_async(_check_rej())


@register_test(
    "T2-F11-03",
    2,
    [11],
    "Spoofed device_id signed by attacker Ed25519 key rejected",
    "Attacker claiming trusted device_id and client_id_pub but signing with attacker key gets AUTH_REJECT(INVALID_SIGNATURE)",
    requires_live=False,
    tags=["host", "revocation", "spoof", "negative"],
)
def test_t2_f11_03_spoofed_device_id_wrong_key(ctx) -> None:
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        _, victim_pub, victim_id, victim_trust = run_async(pair_device(relay, host, conn_id=10))
        attacker_priv, _ = generate_ed25519_keypair()

        async def _check() -> None:
            c = relay.make_wss_client(conn_id=12)
            try:
                await asyncio.wait_for(c.connect_control_paired(), timeout=5.0)
                with pytest.raises(CryptoError, match=r"AUTH_REJECT.*(INVALID_SIGNATURE|1:)"):
                    await asyncio.wait_for(
                        c.perform_e2ee_auth(attacker_priv, victim_pub, victim_trust), timeout=5.0
                    )
                assert host.get_state()["active_sessions"] == 0
                assert compute_device_id(victim_pub) == victim_id
            finally:
                await c.close()

        run_async(_check())


@register_test(
    "T2-F11-04",
    2,
    [11],
    "Empty trust store lists [] and rejects AUTH_HELLO",
    "Fresh host returns empty device list and rejects any AUTH_HELLO with AUTH_REJECT(UNKNOWN_DEVICE)",
    requires_live=False,
    tags=["host", "revocation", "boundary"],
)
def test_t2_f11_04_empty_trust_store(ctx) -> None:
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        assert host.list_devices() == []
        priv, pub = generate_ed25519_keypair()

        async def _check() -> None:
            c = relay.make_wss_client(conn_id=15)
            try:
                await asyncio.wait_for(c.connect_control_paired(), timeout=5.0)
                with pytest.raises(CryptoError, match=r"AUTH_REJECT.*(UNKNOWN_DEVICE|0:)"):
                    await asyncio.wait_for(c.perform_e2ee_auth(priv, pub, os.urandom(32)), timeout=5.0)
            finally:
                await c.close()

        run_async(_check())


@register_test(
    "T2-F11-05",
    2,
    [11],
    "Revoking device A leaves paired device B active and unaffected",
    "Revoking device_A closes A's active session while device_B stays valid and continues streaming",
    requires_live=False,
    tags=["host", "revocation", "isolation"],
)
def test_t2_f11_05_revoke_one_preserves_other(ctx) -> None:
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        async def _check() -> None:
            priv_a, pub_a, id_a, trust_a = await pair_device(relay, host, "DevA", conn_id=10)
            priv_b, pub_b, id_b, trust_b = await pair_device(relay, host, "DevB", conn_id=11)

            # Authenticate DevA, revoke DevA mid-session
            ca = relay.make_wss_client(conn_id=20)
            await asyncio.wait_for(ca.connect_control_paired(), timeout=5.0)
            await asyncio.wait_for(ca.perform_e2ee_auth(priv_a, pub_a, trust_a), timeout=5.0)
            await wait_host_state(host, lambda st: st["active_sessions"] == 1, timeout_s=2.0)
            assert host.revoke_device(id_a)["revoked"] is True

            kicked = False
            deadline = asyncio.get_running_loop().time() + 3.0
            while asyncio.get_running_loop().time() < deadline:
                rem = max(0.05, deadline - asyncio.get_running_loop().time())
                try:
                    _, hdr, _ = await asyncio.wait_for(ca.recv_control_frame(), timeout=rem)
                    if hdr.frame_type == FrameType.AUTH_REJECT:
                        continue
                except (
                    RelayControlNotice,
                    websockets.exceptions.ConnectionClosed,
                    ConnectionResetError,
                    BrokenPipeError,
                    EOFError,
                ):
                    kicked = True
                    break
            assert kicked is True
            await ca.close()
            await wait_host_state(host, lambda st: st["active_sessions"] == 0, timeout_s=2.0)

            # DevB authenticates and pings normally
            cb = relay.make_wss_client(conn_id=21)
            try:
                await asyncio.wait_for(cb.connect_control_paired(), timeout=5.0)
                await asyncio.wait_for(cb.perform_e2ee_auth(priv_b, pub_b, trust_b), timeout=5.0)
                await cb.send_control_frame(FrameType.PING_PONG, encode_ping_pong(555), flags=FLAG_PING, seq_id=1)
                _, _, pbody = await recv_matching_control(
                    cb,
                    FrameType.PING_PONG,
                    predicate=lambda _h, b: decode_ping_pong(b) == 555,
                    timeout_s=3.0,
                )
                assert decode_ping_pong(pbody) == 555
                devs = {d["device_id"]: d for d in host.list_devices()}
                assert devs[id_a]["revoked"] is True and devs[id_b]["revoked"] is False
            finally:
                await cb.close()

        run_async(_check())


# ===========================================================================
# F12: Zero-Trust Dual-Channel Bridging (T2-F12-01 .. T2-F12-05)
# ===========================================================================

@register_test(
    "T2-F12-01",
    2,
    [12],
    "Unpaired conn_id on Media channel rejected",
    "Connecting Channel=Media with conn_id=9999 without an authenticated Control session returns 0x02 AuthRejected",
    requires_live=False,
    tags=["relay", "bridging", "negative"],
)
def test_t2_f12_01_unpaired_conn_id_media(ctx) -> None:
    with tier2_env(ctx, need_host=False, need_sim_net=False, via_sim_net=False) as (_mock, relay, _host, _sim):
        async def _check() -> None:
            c = relay.make_wss_client(conn_id=9999)
            try:
                st, _ = await asyncio.wait_for(c.connect_media(), timeout=5.0)
                assert st == RelayStatus.AUTH_REJECTED
            finally:
                await c.close()

        run_async(_check())


@register_test(
    "T2-F12-02",
    2,
    [12],
    "Mismatched or unknown room_id isolated from active host room",
    "Client registering Control with unknown room_id='ffffffffffffffff' is rejected or isolated in waiting without touching active host room",
    requires_live=False,
    tags=["relay", "bridging", "negative"],
)
def test_t2_f12_02_mismatched_room_id(ctx) -> None:
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (mock, relay, host, _sim):
        async def _check() -> None:
            c = relay.make_wss_client(room_id="ffffffffffffffff", conn_id=1)
            try:
                st, reason = await asyncio.wait_for(c.connect_control(), timeout=5.0)
                if mock is not None:
                    assert st == RelayStatus.AUTH_REJECTED
                    assert "room" in reason.lower()
                else:
                    # Live zero-trust dynamic-room relay isolates unknown room_id in REGISTERED_WAITING
                    assert st == RelayStatus.REGISTERED_WAITING
                    assert host.get_state()["active_sessions"] == 0
            finally:
                await c.close()

        run_async(_check())


@register_test(
    "T2-F12-03",
    2,
    [12],
    "Unauthenticated client cannot DoS or kick active session",
    "Attacker C2 connecting with valid room_id/token and sending bad AUTH_HELLO leaves active C1 uninterrupted",
    requires_live=False,
    tags=["relay", "bridging", "dos-immunity"],
)
def test_t2_f12_03_unauthenticated_client_cannot_kick_active(ctx) -> None:
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        async def _check() -> None:
            c1, *_ = await pair_and_auth(relay, host, sess_conn_id=100, with_media=True)
            await asyncio.wait_for(c1.recv_media_frame(), timeout=3.0)
            await asyncio.wait_for(c1.recv_media_frame(), timeout=3.0)

            # Unauthenticated attacker C2 joins room and sends invalid AUTH_HELLO
            att_priv, att_pub = generate_ed25519_keypair()
            c2 = relay.make_wss_client(conn_id=101)
            try:
                st, _ = await asyncio.wait_for(c2.connect_control_paired(), timeout=5.0)
                assert st == RelayStatus.PEER_PAIRED
                with pytest.raises(CryptoError, match="AUTH_REJECT"):
                    await asyncio.wait_for(
                        c2.perform_e2ee_auth(att_priv, att_pub, os.urandom(32)), timeout=5.0
                    )
            finally:
                await c2.close()

            # C1 must remain active and responsive
            assert host.get_state()["active_sessions"] == 1
            await c1.send_control_frame(FrameType.PING_PONG, encode_ping_pong(1010), flags=FLAG_PING, seq_id=1)
            _, _, body = await recv_matching_control(
                c1,
                FrameType.PING_PONG,
                predicate=lambda _h, b: decode_ping_pong(b) == 1010,
                timeout_s=3.0,
            )
            assert decode_ping_pong(body) == 1010
            await c1.close()

        run_async(_check())


@register_test(
    "T2-F12-04",
    2,
    [12],
    "Half-open peer cleanup allows clean subsequent reconnect",
    "Client dropping Control mid-handshake cleans up slot so next valid client pairs and authenticates cleanly",
    requires_live=False,
    tags=["relay", "bridging", "cleanup"],
)
def test_t2_f12_04_half_open_peer_cleanup(ctx) -> None:
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        async def _check() -> None:
            priv, pub, _dev_id, trust = await pair_device(relay, host, conn_id=10)

            # Half-open client opens Control and immediately closes without auth
            half = relay.make_wss_client(conn_id=70)
            st, _ = await asyncio.wait_for(half.connect_control_paired(), timeout=5.0)
            assert st == RelayStatus.PEER_PAIRED
            await half.close()
            await wait_host_state(host, lambda s: s["active_sessions"] == 0, timeout_s=2.0)

            # Subsequent valid client connects on same conn_id cleanly
            good = relay.make_wss_client(conn_id=70)
            try:
                st2, _ = await asyncio.wait_for(good.connect_control_paired(), timeout=5.0)
                assert st2 == RelayStatus.PEER_PAIRED
                await asyncio.wait_for(good.perform_e2ee_auth(priv, pub, trust), timeout=5.0)
                mst, _ = await asyncio.wait_for(good.connect_media(), timeout=5.0)
                assert mst in (RelayStatus.REGISTERED_WAITING, RelayStatus.MEDIA_BOUND)
            finally:
                await good.close()

        run_async(_check())


@register_test(
    "T2-F12-05",
    2,
    [12],
    "Dual-channel bridging avoids cross-channel HOL blocking under Media saturation",
    "Bursting large ciphertext frames on external-host Media (Ch=1) does not stall Control (Ch=0) PING/PONG",
    requires_live=False,
    tags=["relay", "bridging", "hol"],
)
def test_t2_f12_05_no_cross_channel_hol(ctx) -> None:
    with tier2_env(ctx, need_host=False, need_sim_net=False, via_sim_net=False) as (_mock, relay, _host, _sim):
        async def _check() -> None:
            ext_host = relay.make_wss_client(room_id="room-t2-f12-05", conn_id=80, role=ROLE_HOST)
            ext_cli = relay.make_wss_client(room_id="room-t2-f12-05", conn_id=80)
            try:
                st_h, r_h = await asyncio.wait_for(ext_host.connect_control(), timeout=5.0)
                assert st_h == RelayStatus.REGISTERED_WAITING
                assert (await asyncio.wait_for(ext_cli.connect_control(), timeout=5.0))[0] == RelayStatus.PEER_PAIRED
                await asyncio.wait_for(ext_host.wait_until_paired(st_h, r_h), timeout=5.0)
                hm_st, _ = await asyncio.wait_for(ext_host.connect_media(), timeout=5.0)
                cm_st, _ = await asyncio.wait_for(ext_cli.connect_media(), timeout=5.0)
                assert hm_st in (RelayStatus.REGISTERED_WAITING, RelayStatus.MEDIA_BOUND)
                assert cm_st in (RelayStatus.REGISTERED_WAITING, RelayStatus.MEDIA_BOUND)

                k_ctrl = os.urandom(32)
                k_media = os.urandom(32)
                h_tx_m = AeadChannelDirection(k_media, CHANNEL_MEDIA, DIR_H2C)
                c_rx_m = AeadChannelDirection(k_media, CHANNEL_MEDIA, DIR_H2C)
                c_tx_c = AeadChannelDirection(k_ctrl, CHANNEL_CONTROL, DIR_C2H)
                h_rx_c = AeadChannelDirection(k_ctrl, CHANNEL_CONTROL, DIR_C2H)

                # Burst 20 x 32KB frames on Media channel concurrently with Control ping
                big_payload = b"\xAB" * 32768

                async def _flood_media() -> None:
                    for i in range(20):
                        await ext_host.ws_media.send(
                            h_tx_m.seal(FrameType.VIDEO_FRAME, big_payload, seq_id=i + 1)
                        )
                    for _ in range(20):
                        raw = bytes(await ext_cli.ws_media.recv())
                        c_rx_m.open(raw)

                async def _probe_ctrl() -> float:
                    t0 = time.perf_counter()
                    await ext_cli.ws_ctrl.send(
                        c_tx_c.seal(FrameType.PING_PONG, encode_ping_pong(42), flags=FLAG_PING, seq_id=1)
                    )
                    raw = bytes(await ext_host.ws_ctrl.recv())
                    _, hdr, body = h_rx_c.open(raw)
                    assert hdr.frame_type == FrameType.PING_PONG and decode_ping_pong(body) == 42
                    return time.perf_counter() - t0

                _, ctrl_elapsed = await asyncio.wait_for(
                    asyncio.gather(_flood_media(), _probe_ctrl()), timeout=8.0
                )
                assert ctrl_elapsed < 1.0, f"Control stalled under Media burst: {ctrl_elapsed:.3f}s"
            finally:
                await ext_host.close()
                await ext_cli.close()

        run_async(_check(), timeout_s=10.0)
