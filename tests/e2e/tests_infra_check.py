"""Self-tests verifying the E2E-M1 harness, codecs, AEAD, probe-rs parity, process_mgr, registry, mock_target, and e2e_runner."""

from __future__ import annotations

import asyncio
import base64
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

import httpx
import psutil
import pytest

E2E_DIR = Path(__file__).resolve().parent
if str(E2E_DIR) not in sys.path:
    sys.path.insert(0, str(E2E_DIR))

from harness.config import BinaryPaths, E2EConfig, allocate_free_ports  # noqa: E402
from harness.crypto_proto import (  # noqa: E402
    CHANNEL_CONTROL,
    CHANNEL_MEDIA,
    DIR_C2H,
    DIR_H2C,
    FLAG_PING,
    FLAG_PONG,
    ROLE_CLIENT,
    ROLE_HOST,
    AeadChannelDirection,
    CryptoError,
    FlowControllerModel,
    FrameType,
    ProtocolError,
    RelayControlNotice,
    RelayEndpointConfig,
    RelayPairingUri,
    RelayRegisterPayload,
    RelayStatus,
    TouchPoint,
    WssDualClient,
    compute_auth_hello_transcript,
    compute_challenge_mac,
    compute_confirm_mac,
    compute_device_id,
    compute_full_transcript,
    decode_clipboard_sync,
    decode_cursor_image,
    decode_cursor_state,
    decode_display_config,
    decode_media_ack,
    decode_mode_a,
    decode_mouse_move_rel,
    decode_ping_pong,
    decode_quality_config,
    decode_relay_register,
    decode_relay_reply,
    decode_touch_event,
    decode_varint,
    decode_video_config,
    derive_session_keys,
    ed25519_sign,
    ed25519_verify,
    encode_clipboard_sync,
    encode_cursor_image,
    encode_cursor_state,
    encode_display_config,
    encode_media_ack,
    encode_mode_a,
    encode_mouse_move_rel,
    encode_ping_pong,
    encode_quality_config,
    encode_relay_register,
    encode_relay_reply,
    encode_touch_event,
    encode_varint,
    encode_video_config,
    generate_ed25519_keypair,
    generate_x25519_keypair,
    x25519_shared_secret,
)
from harness.host_client import HostClient  # noqa: E402
from harness.mock_target import LoopbackMockTarget  # noqa: E402
from harness.process_mgr import ProcessManager  # noqa: E402
from harness.registry import FEATURE_CATALOG, TestRegistry, write_reports  # noqa: E402
from harness.relay_client import RelayClient  # noqa: E402
from harness.sim_net_client import SimNetClient  # noqa: E402


def test_01_wire_framing_postcard_and_uri_roundtrip() -> None:
    """ST-1: Verify RP\\x01, RR\\x01, 20B BE header, Mode A, FrameType codecs, and rp-cfg/rp-pair URIs."""
    reg_payload = RelayRegisterPayload(
        room_id="0123456789abcdef", relay_token="tok_abc_123", conn_id=9001
    )
    rp_bytes = encode_relay_register(ROLE_CLIENT, CHANNEL_CONTROL, reg_payload)
    assert rp_bytes[:3] == b"RP\x01"
    role, ch, decoded_reg = decode_relay_register(rp_bytes)
    assert (role, ch, decoded_reg) == (ROLE_CLIENT, CHANNEL_CONTROL, reg_payload)

    # Negative RP checks
    with pytest.raises(ProtocolError):
        decode_relay_register(b"XX\x01\x00\x00\x00\x00")
    with pytest.raises(ProtocolError):
        decode_relay_register(rp_bytes[:-1])

    rr_bytes = encode_relay_reply(RelayStatus.PEER_PAIRED, "PeerPaired")
    status, reason = decode_relay_reply(rr_bytes)
    assert status == RelayStatus.PEER_PAIRED
    assert reason == "PeerPaired"

    # URI roundtrips
    ep_cfg = RelayEndpointConfig(
        wss_url="wss://127.0.0.1:9443/v1/connect",
        quic_addr="127.0.0.1:9444",
        relay_token="tok_xyz",
        tls_sha256=b"\xAB" * 32,
        allow_insecure_local=False,
    )
    uri_cfg = ep_cfg.to_uri()
    assert uri_cfg.startswith("rp-cfg://v1/")
    assert RelayEndpointConfig.from_uri(uri_cfg) == ep_cfg

    pair_uri = RelayPairingUri(
        room_id="0123456789abcdef",
        pairing_code="ABCD1234",
        host_id_pub=b"\xCD" * 32,
        relay_config=ep_cfg,
    )
    uri_p = pair_uri.to_uri()
    assert uri_p.startswith("rp-pair://v1/")
    assert RelayPairingUri.from_uri(uri_p) == pair_uri

    # 20B BE header + Mode A + payload codecs (incl. MOUSE_MOVE_REL i32 zigzag varint)
    rel_bytes = encode_mouse_move_rel(-123456, 987654)
    assert len(rel_bytes) >= 2
    assert decode_mouse_move_rel(rel_bytes) == (-123456, 987654)

    pts = [TouchPoint(pointer_id=i, phase=1, x=i * 100, y=i * 200) for i in range(10)]
    assert decode_touch_event(encode_touch_event(pts)) == pts
    with pytest.raises(ProtocolError):
        encode_touch_event([*pts, TouchPoint(10, 1, 0, 0)])

    assert decode_display_config(encode_display_config(1920, 1080, 60, True, False)) == {
        "target_width": 1920,
        "target_height": 1080,
        "fps": 60,
        "privacy_screen": True,
        "virtual_display": False,
    }
    assert decode_quality_config(encode_quality_config(15000, 1500, 1))["min_bitrate_kbps"] == 1500
    assert decode_clipboard_sync(encode_clipboard_sync(42, "你好世界")) == (42, "你好世界")
    assert decode_cursor_state(encode_cursor_state(True, 100, 200, 999))["cursor_hash"] == 999
    assert decode_cursor_image(encode_cursor_image(999, 2, 2, 1, 1, b"\x01" * 16))["width"] == 2
    assert decode_video_config(encode_video_config(1, 1280, 720, 60, b"\x00\x00\x00\x01"))["fps"] == 60
    assert decode_media_ack(encode_media_ack(10, 4, 1))["last_decoded_seq"] == 10

    mode_a = encode_mode_a(FrameType.AUTH_CONFIRM, b"\x11" * 32, seq_id=7, timestamp=12345)
    hdr, body = decode_mode_a(mode_a)
    assert hdr.frame_type == FrameType.AUTH_CONFIRM
    assert hdr.seq_id == 7
    assert hdr.payload_length == 32
    assert body == b"\x11" * 32

    # Mode A forbidden for media/input frames
    with pytest.raises(ProtocolError):
        encode_mode_a(FrameType.VIDEO_FRAME, b"\x00\x00\x00\x01\x65")

    # Postcard varint u64 upper bound [0, 2^64)
    u64_max = (1 << 64) - 1
    enc_max = encode_varint(u64_max)
    assert decode_varint(enc_max) == (u64_max, len(enc_max))
    with pytest.raises(ProtocolError):
        encode_varint(1 << 64)
    with pytest.raises(ProtocolError):
        encode_varint(-1)
    with pytest.raises(ProtocolError):
        decode_varint(b"\x80" * 9 + b"\x02")
    with pytest.raises(ProtocolError):
        decode_varint(b"\x80" * 9 + b"\x81\x00")


def test_02_e2ee_key_derivation_aead_tamper_and_replay_rejection() -> None:
    """ST-2: Verify X25519+HKDF 4 directional keys, Mode B AEAD tamper rejection, and monotonic replay protection."""
    c_priv, c_pub = generate_x25519_keypair()
    h_priv, h_pub = generate_x25519_keypair()
    shared_c = x25519_shared_secret(c_priv, h_pub)
    shared_h = x25519_shared_secret(h_priv, c_pub)
    assert shared_c == shared_h

    trust = os.urandom(32)
    nc = os.urandom(32)
    nh = os.urandom(32)
    keys = derive_session_keys(shared_c, trust, nc, nh)
    distinct = {keys.k_h2c_ctrl, keys.k_c2h_ctrl, keys.k_h2c_media, keys.k_c2h_media}
    assert len(distinct) == 4

    # Reconnect with fresh ephemerals derives different keys
    c2_priv, c2_pub = generate_x25519_keypair()
    keys2 = derive_session_keys(x25519_shared_secret(c2_priv, h_pub), trust, nc, nh)
    assert keys2.k_c2h_ctrl != keys.k_c2h_ctrl

    # Ed25519 sign/verify
    ed_priv, ed_pub = generate_ed25519_keypair()
    msg = compute_auth_hello_transcript(c_pub, nc, "0123456789abcdef")
    sig = ed25519_sign(ed_priv, msg)
    assert ed25519_verify(ed_pub, msg, sig)
    assert not ed25519_verify(ed_pub, msg + b"x", sig)

    # Mode B AEAD seal/open + tamper + AAD mismatch + replay protection
    sender = AeadChannelDirection(keys.k_c2h_ctrl, CHANNEL_CONTROL, DIR_C2H, start_nonce=1)
    receiver = AeadChannelDirection(keys.k_c2h_ctrl, CHANNEL_CONTROL, DIR_C2H)
    wrong_dir_receiver = AeadChannelDirection(keys.k_c2h_ctrl, CHANNEL_CONTROL, DIR_H2C)

    w1 = sender.seal(FrameType.PING_PONG, encode_ping_pong(555_000), flags=FLAG_PING, seq_id=1)
    w2 = sender.seal(FrameType.MOUSE_MOVE_REL, encode_mouse_move_rel(15, -30), seq_id=2)
    assert w1[0] == 0x01

    n1, h1, b1 = receiver.open(w1)
    assert n1 == 1 and h1.frame_type == FrameType.PING_PONG and decode_ping_pong(b1) == 555_000

    # Wrong AAD direction rejected
    with pytest.raises(CryptoError):
        wrong_dir_receiver.open(w1)

    # 1-bit ciphertext/tag tamper rejected
    tampered = bytearray(w2)
    tampered[-1] ^= 0x01
    with pytest.raises(CryptoError):
        receiver.open(bytes(tampered))

    # Valid frame #2 advances watermark to 2
    n2, h2, b2 = receiver.open(w2)
    assert n2 == 2 and decode_mouse_move_rel(b2) == (15, -30)

    # Replay of frame #1 or #2 rejected immediately
    with pytest.raises(CryptoError):
        receiver.open(w1)
    with pytest.raises(CryptoError):
        receiver.open(w2)

    # FlowController state machine deadband & Red drain check
    fc = FlowControllerModel(min_bitrate_kbps=1500, max_bitrate_kbps=15000, initial_bitrate_kbps=8000)
    d_hold = fc.step(last_sent_video_seq=10, last_decoded_video_seq=8, send_stall_ms=17, now_ms=1000)
    assert d_hold.state == "Hold" and d_hold.target_bitrate_kbps == 8000
    d_red = fc.step(last_sent_video_seq=20, last_decoded_video_seq=10, send_stall_ms=85, now_ms=1100)
    assert d_red.state == "Red" and d_red.drop_p_frame and d_red.target_bitrate_kbps == 1500
    d_idr = fc.step(last_sent_video_seq=20, last_decoded_video_seq=18, send_stall_ms=5, now_ms=1300)
    assert d_idr.state == "Yellow" and d_idr.force_idr


def test_03_probe_rs_rust_python_wire_parity() -> None:
    """ST-3: Cross-check Rust `probe-rs` vs Python `crypto_proto.py` byte-for-byte parity."""
    cfg = E2EConfig()
    if cfg.binaries.probe_rs is None:
        manifest = E2E_DIR / "probe-rs" / "Cargo.toml"
        subprocess.run(["cargo", "build", "--manifest-path", str(manifest)], check=True)
        cfg = E2EConfig()
    assert cfg.binaries.probe_rs is not None, "probe-rs binary missing after build"

    relay = RelayClient(cfg)

    # 1. Postcard RP + rp-cfg:// parity
    reg = RelayRegisterPayload("deadbeef01234567", "tok_parity_99", 777)
    py_rp = encode_relay_register(ROLE_CLIENT, CHANNEL_CONTROL, reg)
    rs_dec = relay.run_probe_rs(["postcard-roundtrip", "--decode-rp-hex", py_rp.hex()])
    assert rs_dec["ok"] is True
    assert rs_dec["payload"]["room_id"] == reg.room_id
    assert rs_dec["payload"]["relay_token"] == reg.relay_token
    assert rs_dec["payload"]["conn_id"] == reg.conn_id

    ep = RelayEndpointConfig(
        wss_url="wss://127.0.0.1:9443/v1/connect",
        quic_addr="127.0.0.1:9444",
        relay_token="tok_parity_99",
        tls_sha256=b"\xAB" * 32,
        allow_insecure_local=False,
    )
    rs_cfg = relay.run_probe_rs(["postcard-roundtrip", "--decode-cfg-uri", ep.to_uri()])
    assert rs_cfg["config"]["wss_url"] == ep.wss_url
    assert rs_cfg["config"]["quic_addr"] == ep.quic_addr
    assert bytes(rs_cfg["config"]["tls_sha256"]) == ep.tls_sha256

    # 2. Mode B AEAD wire parity (Python seals -> Rust opens, Rust seals -> Python opens)
    key = bytes(range(32))
    py_aead = AeadChannelDirection(key, CHANNEL_CONTROL, DIR_C2H, start_nonce=9)
    py_payload = encode_mouse_move_rel(420, -900)
    py_wire = py_aead.seal(
        FrameType.MOUSE_MOVE_REL, py_payload, flags=0, seq_id=33, timestamp=888_777
    )
    rs_open = relay.run_probe_rs(
        [
            "aead-roundtrip",
            "--key-hex",
            key.hex(),
            "--channel",
            str(CHANNEL_CONTROL),
            "--direction",
            str(DIR_C2H),
            "--open-wire-hex",
            py_wire.hex(),
        ]
    )
    assert rs_open["nonce"] == 9
    assert rs_open["header"]["frame_type"] == int(FrameType.MOUSE_MOVE_REL)
    assert rs_open["header"]["seq_id"] == 33
    assert bytes.fromhex(rs_open["payload_hex"]) == py_payload

    rs_seal = relay.run_probe_rs(
        [
            "aead-roundtrip",
            "--key-hex",
            key.hex(),
            "--nonce",
            "10",
            "--channel",
            str(CHANNEL_MEDIA),
            "--direction",
            str(DIR_H2C),
            "--frame-type",
            str(int(FrameType.VIDEO_FRAME)),
            "--flags",
            "1",
            "--seq-id",
            "55",
            "--timestamp",
            "1234567",
            "--payload-hex",
            "0000000165",
        ]
    )
    py_media_rx = AeadChannelDirection(key, CHANNEL_MEDIA, DIR_H2C)
    n, hdr, dec_body = py_media_rx.open(bytes.fromhex(rs_seal["wire_hex"]))
    assert n == 10 and hdr.flags == 1 and dec_body == b"\x00\x00\x00\x01\x65"

    # 3. X25519 + HKDF-SHA256 + Ed25519 parity
    c_priv, c_pub = generate_x25519_keypair()
    h_priv, h_pub = generate_x25519_keypair()
    trust = os.urandom(32)
    nc = os.urandom(32)
    nh = os.urandom(32)
    ed_seed, ed_pub = generate_ed25519_keypair()
    room_id = "0123456789abcdef"

    rs_crypto = relay.run_probe_rs(
        [
            "crypto-roundtrip",
            "--client-x25519-priv-hex",
            c_priv.hex(),
            "--host-x25519-priv-hex",
            h_priv.hex(),
            "--trust-secret-hex",
            trust.hex(),
            "--nonce-c-hex",
            nc.hex(),
            "--nonce-h-hex",
            nh.hex(),
            "--ed25519-seed-hex",
            ed_seed.hex(),
            "--room-id",
            room_id,
        ]
    )
    py_keys = derive_session_keys(x25519_shared_secret(c_priv, h_pub), trust, nc, nh)
    py_dev_id = compute_device_id(ed_pub)
    py_transcript = compute_full_transcript(
        room_id, py_dev_id, ed_pub, b"\x00" * 32, c_pub, nc, h_pub, nh
    )
    assert rs_crypto["c_pub_hex"] == c_pub.hex()
    assert rs_crypto["h_pub_hex"] == h_pub.hex()
    assert rs_crypto["ed25519_pub_hex"] == ed_pub.hex()
    assert rs_crypto["device_id"] == py_dev_id
    assert rs_crypto["mac_h_hex"] == compute_challenge_mac(py_keys.master, py_transcript).hex()
    assert rs_crypto["mac_c_hex"] == compute_confirm_mac(py_keys.master, py_transcript).hex()
    assert ed25519_verify(
        ed_pub,
        compute_auth_hello_transcript(c_pub, nc, room_id),
        bytes.fromhex(rs_crypto["sig_c_hex"]),
    )
    assert rs_crypto["keys"]["k_h2c_ctrl_hex"] == py_keys.k_h2c_ctrl.hex()
    assert rs_crypto["keys"]["k_c2h_ctrl_hex"] == py_keys.k_c2h_ctrl.hex()
    assert rs_crypto["keys"]["k_h2c_media_hex"] == py_keys.k_h2c_media.hex()
    assert rs_crypto["keys"]["k_c2h_media_hex"] == py_keys.k_c2h_media.hex()

    # 4. Strict Postcard trailing-byte rejection parity (RP\x01, rp-cfg://, rp-pair://)
    rp_body_with_trail = reg.to_postcard() + b"\xDE\xAD"
    rp_with_trail = b"RP\x01\x01\x00" + len(rp_body_with_trail).to_bytes(2, "big") + rp_body_with_trail
    with pytest.raises(ProtocolError):
        decode_relay_register(rp_with_trail)
    with pytest.raises(RuntimeError):
        relay.run_probe_rs(["postcard-roundtrip", "--decode-rp-hex", rp_with_trail.hex()])

    bad_cfg_b64 = base64.urlsafe_b64encode(ep.to_postcard() + b"\xAA\xBB").rstrip(b"=").decode("ascii")
    bad_cfg_uri = f"rp-cfg://v1/{bad_cfg_b64}"
    with pytest.raises(ProtocolError):
        RelayEndpointConfig.from_uri(bad_cfg_uri)
    with pytest.raises(RuntimeError):
        relay.run_probe_rs(["postcard-roundtrip", "--decode-cfg-uri", bad_cfg_uri])

    pair_obj = RelayPairingUri(
        room_id="0123456789abcdef",
        pairing_code="ABCD1234",
        host_id_pub=b"\xCD" * 32,
        relay_config=ep,
    )
    rs_pair = relay.run_probe_rs(["postcard-roundtrip", "--decode-pair-uri", pair_obj.to_uri()])
    assert rs_pair["pair"]["pairing_code"] == "ABCD1234"
    bad_pair_b64 = base64.urlsafe_b64encode(pair_obj.to_postcard() + b"\xCC").rstrip(b"=").decode("ascii")
    bad_pair_uri = f"rp-pair://v1/{bad_pair_b64}"
    with pytest.raises(ProtocolError):
        RelayPairingUri.from_uri(bad_pair_uri)
    with pytest.raises(RuntimeError):
        relay.run_probe_rs(["postcard-roundtrip", "--decode-pair-uri", bad_pair_uri])


def test_04_process_mgr_lifecycle_and_tree_teardown() -> None:
    """ST-4: Verify ProcessManager spawn, TCP/log readiness, output capture, and tree teardown."""
    (port,) = allocate_free_ports(1)
    tmp_dir = Path(tempfile.mkdtemp(prefix="rp_pm_test_"))
    pid_file = tmp_dir / "grandchild.pid"
    child_script = (
        "import pathlib, socket, subprocess, sys, time\n"
        f"pfile = pathlib.Path({repr(str(pid_file))})\n"
        "gc = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(60)'])\n"
        "pfile.write_text(str(gc.pid), encoding='utf-8')\n"
        "s = socket.socket()\n"
        f"s.bind(('127.0.0.1', {port}))\n"
        "s.listen(1)\n"
        "print('READY_TOKEN_OK', flush=True)\n"
        "time.sleep(60)\n"
    )
    grandchild_pid: int | None = None
    try:
        with ProcessManager(log_dir=tmp_dir / "logs") as pm:
            proc = pm.spawn("tree_test", [sys.executable, "-c", child_script])
            pm.wait_for_port("127.0.0.1", port, timeout_s=5.0, proc=proc)
            m = pm.wait_for_log_pattern(proc, r"READY_TOKEN_OK", timeout_s=5.0)
            assert m.group(0) == "READY_TOKEN_OK"
            grandchild_pid = int(pid_file.read_text(encoding="utf-8").strip())
            assert psutil.pid_exists(proc.pid)
            assert psutil.pid_exists(grandchild_pid)

        # Context exited -> entire process tree must be dead
        deadline = time.monotonic() + 3.0
        while time.monotonic() < deadline and (
            psutil.pid_exists(proc.pid) or (grandchild_pid and psutil.pid_exists(grandchild_pid))
        ):
            time.sleep(0.05)
        assert not psutil.pid_exists(proc.pid), "Parent process survived teardown"
        assert grandchild_pid is not None and not psutil.pid_exists(grandchild_pid), (
            "Grandchild process survived tree teardown"
        )
    finally:
        shutil.rmtree(tmp_dir, ignore_errors=True)


def test_05_registry_discovery_filtering_and_reporting() -> None:
    """ST-5: Verify TestRegistry discovery, 6-arg & keyword TestCase, filter, coverage, and reports."""
    tmp_dir = Path(tempfile.mkdtemp(prefix="rp_reg_test_"))
    try:
        t1_dir = tmp_dir / "suites" / "tier1"
        t2_dir = tmp_dir / "suites" / "tier2"
        t1_dir.mkdir(parents=True)
        t2_dir.mkdir(parents=True)

        (t1_dir / "test_sample.py").write_text(
            "from harness.registry import TestCase, register_test\n"
            "@register_test('T1-F01-01', 1, [1], 'Header roundtrip')\n"
            "def _t1(ctx):\n"
            "    assert True\n"
            "TESTS = [\n"
            "    TestCase('T1-F02-01', 1, [2], 'Relay RP positional', False, lambda ctx: None),\n"
            "    TestCase('T1-F10-01', 1, [10], 'Relay token rotation', False, lambda ctx: None),\n"
            "]\n",
            encoding="utf-8",
        )
        (t2_dir / "test_neg.py").write_text(
            "from harness.registry import TestCase\n"
            "def _fail_if_called(ctx):\n"
            "    raise AssertionError('live test must be skipped in self-test mode')\n"
            "TESTS = [\n"
            "    TestCase(id='T2-F07-01', tier=2, feature_ids=[7], name='AEAD tamper', requires_live=False, run_fn=lambda ctx: None),\n"
            "    TestCase(id='T4-01', tier=4, feature_ids=[20], name='Same-node JP hairpin', requires_live=False, run_fn=lambda ctx: None),\n"
            "    TestCase(id='T4-08', tier=4, feature_ids=[28], name='Android live E2E', requires_live=True, run_fn=_fail_if_called),\n"
            "    TestCase(id='T4-10', tier=4, feature_ids=[16], name='LAN discovery probe', requires_live=False, run_fn=lambda ctx: None),\n"
            "]\n",
            encoding="utf-8",
        )

        reg = TestRegistry()
        loaded = reg.discover_suites(tmp_dir / "suites")
        assert loaded == 7
        assert len(reg.filter_cases(tier=1)) == 3
        assert len(reg.filter_cases(pattern="T2-F07*")) == 1
        # Glob & token-boundary isolation checks
        assert [c.id for c in reg.filter_cases(pattern="T1-F01*")] == ["T1-F01-01"]
        assert [c.id for c in reg.filter_cases(pattern="T4-0*")] == ["T4-01", "T4-08"]
        assert [c.id for c in reg.filter_cases(pattern="F1")] == ["T1-F01-01"]
        assert [c.id for c in reg.filter_cases(pattern="*hairpin*")] == ["T4-01"]
        assert [c.id for c in reg.filter_cases(pattern="re:^T4-(01|10)$")] == ["T4-01", "T4-10"]

        cov = reg.coverage_summary()
        assert cov["total_cases"] == 7
        assert cov["tier_counts"]["1"] == 3
        assert cov["tier_counts"]["2"] == 1
        assert cov["tier_counts"]["4"] == 3
        assert len(FEATURE_CATALOG) == 31
        assert cov["thresholds_met"] is False  # only 7 synthetic tests

        results = reg.run_cases(reg.all_cases(), ctx=None, dry_run=False, mode="self-test")
        by_id = {r.id: r for r in results}
        assert by_id["T4-08"].status == "skipped"
        assert "requires_live=True" in by_id["T4-08"].message
        assert all(r.status == "passed" for r in results if r.id != "T4-08")

        jpath, mpath = write_reports(results, tmp_dir / "out" / "report.json", cov, "self-test")
        assert jpath.is_file() and mpath.is_file()
        parsed = json.loads(jpath.read_text(encoding="utf-8"))
        assert parsed["summary"]["passed"] == 6
        assert parsed["summary"]["skipped"] == 1
        md_text = mpath.read_text(encoding="utf-8")
        assert "T1-F01-01" in md_text
        assert "**Skipped**: 1" in md_text
    finally:
        shutil.rmtree(tmp_dir, ignore_errors=True)


def test_06_mock_target_loopback_wss_e2ee_and_revocation() -> None:
    """ST-6: End-to-end TLS WSS loopback against mock_target (pairing, 2-RTT, AEAD, rotation, revocation)."""
    cfg = E2EConfig(mode="self-test")
    with LoopbackMockTarget() as mock:
        relay = RelayClient(cfg, mock_target=mock)
        host = HostClient(cfg, mock_target=mock)
        sim_net = SimNetClient(cfg, mock_target=mock)

        # Sim-net presets & runtime control
        sim_net.set_preset("tw_jp_us")
        st = sim_net.status()
        assert st["legs"]["leg_b"]["rtt_ms"] == 130

        # 1. Wrong tls_sha256 must fail TLS pinning
        async def _bad_pin() -> None:
            bad_client = WssDualClient(
                mock.wss_url, mock.room_id, mock.relay_token, conn_id=99, tls_sha256=b"\x00" * 32
            )
            try:
                await bad_client.connect_control()
            finally:
                await bad_client.close()

        with pytest.raises(CryptoError):
            asyncio.run(_bad_pin())

        # 2. First-time pairing + 2-RTT E2EE + Mode B Control & Media + Zero-Trust + Revocation
        pairing_info = host.create_pairing()
        pair_uri = RelayPairingUri.from_uri(pairing_info["pair_uri"])
        client_priv, client_pub = generate_ed25519_keypair()
        device_id = compute_device_id(client_pub)

        async def _full_session() -> None:
            # Pairing phase
            c_pair = relay.make_wss_client(conn_id=10)
            status, _ = await c_pair.connect_control()
            assert status == RelayStatus.PEER_PAIRED
            trust_secret = await c_pair.perform_pairing(
                pair_uri.pairing_code,
                client_priv,
                client_pub,
                "Pixel_9_Pro_Test",
                expected_host_pub=pair_uri.host_id_pub,
            )
            await c_pair.close()

            # Authenticated session #1
            c1 = relay.make_wss_client(conn_id=11)
            status, _ = await c1.connect_control()
            assert status == RelayStatus.PEER_PAIRED
            keys1 = await c1.perform_e2ee_auth(client_priv, client_pub, trust_secret)
            m_status, _ = await c1.connect_media()
            assert m_status == RelayStatus.MEDIA_BOUND

            # Receive VIDEO_CONFIG + IDR on Media channel
            _, mhdr1, _ = await c1.recv_media_frame()
            _, mhdr2, nal_body = await c1.recv_media_frame()
            assert mhdr1.frame_type == FrameType.VIDEO_CONFIG
            assert mhdr2.frame_type == FrameType.VIDEO_FRAME and (mhdr2.flags & 0x01) == 1
            assert nal_body.startswith(b"\x00\x00\x00\x01")

            # Send Mode B PING + MOUSE_MOVE_REL + UNICODE_TEXT
            await c1.send_control_frame(FrameType.PING_PONG, encode_ping_pong(123_456), flags=FLAG_PING, seq_id=1)
            _, pong_hdr, pong_body = await c1.recv_control_frame()
            assert pong_hdr.frame_type == FrameType.PING_PONG and (pong_hdr.flags & 0x01) == FLAG_PONG
            assert decode_ping_pong(pong_body) == 123_456

            await c1.send_control_frame(FrameType.MOUSE_MOVE_REL, encode_mouse_move_rel(25, -10), seq_id=2)
            _, cur_hdr, cur_body = await c1.recv_control_frame()
            assert cur_hdr.frame_type == FrameType.CURSOR_STATE
            assert decode_cursor_state(cur_body)["visible"] is True

            # Verify zero-trust: relay observed Mode B (0x01) records, never Mode A for media/ping
            obs = relay.observed_records()
            assert any(r["channel"] == CHANNEL_MEDIA and r["envelope_kind"] == 0x01 for r in obs)

            # Reconnect session #2 -> distinct dynamic keys
            c2 = relay.make_wss_client(conn_id=12)
            await c2.connect_control()
            keys2 = await c2.perform_e2ee_auth(client_priv, client_pub, trust_secret)
            assert keys2.k_h2c_media != keys1.k_h2c_media
            await c1.close()

            # Revoke device_id -> subsequent auth must fail with AUTH_REJECT
            host.revoke_device(device_id)
            await c2.close()

            c3 = relay.make_wss_client(conn_id=13)
            await c3.connect_control()
            with pytest.raises(CryptoError, match="AUTH_REJECT"):
                await c3.perform_e2ee_auth(client_priv, client_pub, trust_secret)
            await c3.close()

            # Rotate relay_token -> old token rejected immediately with 0x02 AuthRejected
            old_tok = mock.relay_token
            relay.rotate_token(new_token="new_rotated_tok_256", kick_existing=True)
            c_old = relay.make_wss_client(relay_token=old_tok, conn_id=14)
            rej_status, _ = await c_old.connect_control()
            assert rej_status == RelayStatus.AUTH_REJECTED
            await c_old.close()

        asyncio.run(_full_session())


def test_07_e2e_runner_cli_flags_and_exit_codes() -> None:
    """ST-7: Verify e2e_runner.py CLI flags (--list, --dry-run, empty suites exit!=0, bad args exit=2)."""
    runner = E2E_DIR / "e2e_runner.py"
    tmp_dir = Path(tempfile.mkdtemp(prefix="rp_cli_test_"))
    try:
        # --list on empty/absent suites returns 0 cleanly
        res_list = subprocess.run(
            [sys.executable, str(runner), "--list", "--suites-dir", str(tmp_dir / "empty_suites")],
            capture_output=True,
            text=True,
            check=False,
        )
        assert res_list.returncode == 0, res_list.stderr

        # --dry-run returns 0 cleanly
        res_dry = subprocess.run(
            [sys.executable, str(runner), "--dry-run", "--suites-dir", str(tmp_dir / "empty_suites")],
            capture_output=True,
            text=True,
            check=False,
        )
        assert res_dry.returncode == 0, res_dry.stderr

        # Executing --tier 1 when 0 tests exist returns non-zero (1)
        res_empty_run = subprocess.run(
            [sys.executable, str(runner), "--tier", "1", "--suites-dir", str(tmp_dir / "empty_suites")],
            capture_output=True,
            text=True,
            check=False,
        )
        assert res_empty_run.returncode != 0

        # Invalid CLI argument returns exit code 2
        res_bad = subprocess.run(
            [sys.executable, str(runner), "--tier", "99"],
            capture_output=True,
            text=True,
            check=False,
        )
        assert res_bad.returncode == 2

        # End-to-end CLI glob filtering + requires_live skipping
        cli_suites = tmp_dir / "cli_suites" / "tier1"
        cli_t4 = tmp_dir / "cli_suites" / "tier4"
        cli_suites.mkdir(parents=True)
        cli_t4.mkdir(parents=True)
        (cli_suites / "test_cli_f.py").write_text(
            "from harness.registry import TestCase\n"
            "TESTS = [\n"
            "    TestCase('T1-F01-01', 1, [1], 'Header A', False, lambda ctx: None),\n"
            "    TestCase('T1-F02-01', 1, [2], 'Relay B', False, lambda ctx: None),\n"
            "    TestCase('T1-F10-01', 1, [10], 'Token C', False, lambda ctx: None),\n"
            "]\n",
            encoding="utf-8",
        )
        (cli_t4 / "test_cli_t4.py").write_text(
            "from harness.registry import TestCase\n"
            "TESTS = [\n"
            "    TestCase('T4-01', 4, [20], 'JP hairpin', False, lambda ctx: None),\n"
            "    TestCase('T4-08', 4, [28], 'Live only', True, lambda ctx: (_ for _ in ()).throw(AssertionError('ran live test'))),\n"
            "    TestCase('T4-10', 4, [16], 'LAN probe', False, lambda ctx: None),\n"
            "]\n",
            encoding="utf-8",
        )

        rep_f01 = tmp_dir / "rep_f01.json"
        res_f01 = subprocess.run(
            [
                sys.executable,
                str(runner),
                "--suites-dir",
                str(tmp_dir / "cli_suites"),
                "--filter",
                "T1-F01*",
                "--report",
                str(rep_f01),
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        assert res_f01.returncode == 0, res_f01.stderr
        d_f01 = json.loads(rep_f01.read_text(encoding="utf-8"))
        assert [r["id"] for r in d_f01["results"]] == ["T1-F01-01"]

        rep_f1 = tmp_dir / "rep_f1.json"
        res_f1 = subprocess.run(
            [
                sys.executable,
                str(runner),
                "--suites-dir",
                str(tmp_dir / "cli_suites"),
                "--filter",
                "F1",
                "--report",
                str(rep_f1),
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        assert res_f1.returncode == 0, res_f1.stderr
        d_f1 = json.loads(rep_f1.read_text(encoding="utf-8"))
        assert [r["id"] for r in d_f1["results"]] == ["T1-F01-01"]

        rep_t4 = tmp_dir / "rep_t4.json"
        res_t4 = subprocess.run(
            [
                sys.executable,
                str(runner),
                "--suites-dir",
                str(tmp_dir / "cli_suites"),
                "--tier",
                "4",
                "--filter",
                "T4-0*",
                "--mode",
                "self-test",
                "--report",
                str(rep_t4),
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        assert res_t4.returncode == 0, res_t4.stderr
        d_t4 = json.loads(rep_t4.read_text(encoding="utf-8"))
        assert [r["id"] for r in d_t4["results"]] == ["T4-01", "T4-08"]
        assert d_t4["summary"]["passed"] == 1
        assert d_t4["summary"]["skipped"] == 1

        # Selecting ONLY a requires_live=True test in self-test mode exits 0 with skipped=1
        res_live_only = subprocess.run(
            [
                sys.executable,
                str(runner),
                "--suites-dir",
                str(tmp_dir / "cli_suites"),
                "--filter",
                "T4-08",
                "--mode",
                "self-test",
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        assert res_live_only.returncode == 0, res_live_only.stdout + res_live_only.stderr
    finally:
        shutil.rmtree(tmp_dir, ignore_errors=True)


def test_08_mock_target_security_exclusive_session_and_sim_net_regressions() -> None:
    """ST-8: Regression checks for ws_media hijack guard, cross-device exclusive kick, RelayControlNotice, and sim-net."""
    cfg = E2EConfig(mode="self-test")
    with LoopbackMockTarget() as mock:
        relay = RelayClient(cfg, mock_target=mock)
        host = HostClient(cfg, mock_target=mock)
        sim_net = SimNetClient(cfg, mock_target=mock)

        # Pair two distinct devices DevA and DevB
        code_a = host.create_pairing()["pairing_code"]
        code_b = host.create_pairing()["pairing_code"]
        priv_a, pub_a = generate_ed25519_keypair()
        priv_b, pub_b = generate_ed25519_keypair()

        async def _run_regressions() -> None:
            pa = relay.make_wss_client(conn_id=101)
            await pa.connect_control()
            trust_a = await pa.perform_pairing(code_a, priv_a, pub_a, "DevA")
            await pa.close()

            pb = relay.make_wss_client(conn_id=102)
            await pb.connect_control()
            trust_b = await pb.perform_pairing(code_b, priv_b, pub_b, "DevB")
            await pb.close()

            # 1. Authenticate DevA on conn_id=200 & bind media
            dev_a = relay.make_wss_client(conn_id=200)
            await dev_a.connect_control()
            await dev_a.perform_e2ee_auth(priv_a, pub_a, trust_a)
            assert (await dev_a.connect_media())[0] == RelayStatus.MEDIA_BOUND
            orig_ws_media = mock.active_sessions[200].ws_media
            await dev_a.recv_media_frame()
            await dev_a.recv_media_frame()

            # 2. ws_media hijack attempts (duplicate conn_id=200 and unknown conn_id=999) MUST be rejected
            hijack_dup = relay.make_wss_client(conn_id=200)
            st_dup, _ = await hijack_dup.connect_media()
            assert st_dup == RelayStatus.AUTH_REJECTED
            assert mock.active_sessions[200].ws_media is orig_ws_media
            await hijack_dup.close()

            hijack_unk = relay.make_wss_client(conn_id=999)
            st_unk, _ = await hijack_unk.connect_media()
            assert st_unk == RelayStatus.AUTH_REJECTED
            await hijack_unk.close()

            # 3. Unauthenticated client connecting before AUTH_CONFIRM must NOT kick DevA
            unauth_b = relay.make_wss_client(conn_id=201)
            st_unauth, _ = await unauth_b.connect_control()
            assert st_unauth == RelayStatus.PEER_PAIRED
            assert host.get_state()["active_sessions"] == 1

            # Baseline PING RTT under default sim-net (rtt_ms=0)
            t0 = time.perf_counter()
            await dev_a.send_control_frame(FrameType.PING_PONG, encode_ping_pong(1), flags=FLAG_PING, seq_id=1)
            _, _, pbody = await dev_a.recv_control_frame()
            base_rtt = time.perf_counter() - t0
            assert decode_ping_pong(pbody) == 1
            assert base_rtt < 0.05

            # 4. sim-net rtt_ms measurable latency effect (leg_a=80 + leg_b=40 = 120ms RTT)
            sim_net.set_impairment("leg_a", rtt_ms=80, jitter_ms=0)
            sim_net.set_impairment("leg_b", rtt_ms=40, jitter_ms=0)
            t1 = time.perf_counter()
            await dev_a.send_control_frame(FrameType.PING_PONG, encode_ping_pong(2), flags=FLAG_PING, seq_id=2)
            _, _, pbody2 = await dev_a.recv_control_frame()
            imp_rtt = time.perf_counter() - t1
            assert decode_ping_pong(pbody2) == 2
            assert imp_rtt >= 0.095, f"Expected >=95ms RTT under 120ms sim-net, got {imp_rtt*1000:.1f}ms"

            # Reset RTT to 0 for remaining fast checks
            sim_net.set_impairment("leg_a", rtt_ms=0, jitter_ms=0)
            sim_net.set_impairment("leg_b", rtt_ms=0, jitter_ms=0)
            await unauth_b.close()

            # 5. Authenticated distinct device DevB replaces DevA after AUTH_CONFIRM + RelayControlNotice
            dev_b = relay.make_wss_client(conn_id=202)
            await dev_b.connect_control()
            await dev_b.perform_e2ee_auth(priv_b, pub_b, trust_b)
            assert host.get_state()["active_sessions"] == 1
            assert 200 not in mock.active_sessions and 202 in mock.active_sessions

            with pytest.raises(RelayControlNotice) as exc_info:
                await dev_a.recv_control_frame()
            assert exc_info.value.reply.status == RelayStatus.REPLACED_BY_NEW_SESSION
            assert exc_info.value.reply.reason == "replaced"
            await dev_a.close()
            await dev_b.close()

            # 6. sim-net udp_block error on UDP probe + loss_pct=100% on bridged media
            sim_net.set_impairment("leg_a", udp_block=True)
            with pytest.raises(httpx.HTTPStatusError):
                sim_net.probe_udp()
            assert sim_net.status()["stats"]["udp_blocked_probes"] >= 1
            sim_net.set_impairment("leg_a", udp_block=False)
            assert sim_net.probe_udp()["ok"] is True

            # Bridged external host media drop at loss_pct=100%
            ext_host = WssDualClient(
                mock.wss_url, mock.room_id, mock.relay_token, conn_id=300, tls_sha256=mock.tls_sha256, role=ROLE_HOST
            )
            ext_cli = relay.make_wss_client(conn_id=300)
            assert (await ext_host.connect_media())[0] == RelayStatus.MEDIA_BOUND
            assert (await ext_cli.connect_media())[0] == RelayStatus.MEDIA_BOUND
            sim_net.set_impairment("leg_b", loss_pct=100.0)
            before_drop = sim_net.status()["stats"]["packets_dropped"]
            await ext_host.ws_media.send(b"\x01" + b"\x00" * 30)
            await asyncio.sleep(0.05)
            after_drop = sim_net.status()["stats"]["packets_dropped"]
            assert after_drop > before_drop
            await ext_host.close()
            await ext_cli.close()

        asyncio.run(_run_regressions())


def test_09_relay_client_admin_contract_and_status() -> None:
    """ST-9: Verify RelayClient dual admin headers, build_run_cmd(), and LoopbackMockTarget /relay/status."""
    cfg = E2EConfig(mode="self-test")
    tmp_dir = Path(tempfile.mkdtemp(prefix="rp_admin_test_", dir=str(cfg.artifacts_dir)))
    try:
        toml_path = tmp_dir / "relay.toml"
        toml_path.write_text('admin_secret = "secret_abc_123"\n', encoding="utf-8")

        # Empty headers when unbound, dual headers when config_path has admin_secret
        unbound = RelayClient(cfg)
        assert unbound._admin_headers() == {}

        bound = RelayClient(cfg, config_path=toml_path)
        headers = bound._admin_headers()
        assert headers == {
            "X-Admin-Secret": "secret_abc_123",
            "Authorization": "Bearer secret_abc_123",
        }

        if cfg.binaries.relay_server is None:
            cfg.binaries = BinaryPaths(relay_server=tmp_dir / "relay-server.exe")
        run_cmd = bound.build_run_cmd()
        assert run_cmd == [
            str(cfg.binaries.relay_server),
            "run",
            "--config",
            str(toml_path),
            "--wss-listen",
            f"127.0.0.1:{cfg.relay_wss_port}",
            "--quic-listen",
            f"127.0.0.1:{cfg.relay_quic_port}",
            "--admin-listen",
            f"127.0.0.1:{cfg.relay_admin_port}",
        ]

        # GET /relay/config ("ok": True) & GET /relay/status bytes_relayed tracking
        with LoopbackMockTarget() as mock:
            relay = RelayClient(cfg, mock_target=mock)
            host = HostClient(cfg, mock_target=mock)
            cfg_resp = relay.get_config()
            assert cfg_resp["ok"] is True
            st_before = relay.get_status()
            assert st_before["ok"] is True
            assert st_before["stats"]["bytes_relayed"] == 0

            async def _exercise_relay() -> None:
                code = host.create_pairing()["pairing_code"]
                priv, pub = generate_ed25519_keypair()
                pc = relay.make_wss_client(conn_id=401)
                await pc.connect_control()
                trust = await pc.perform_pairing(code, priv, pub, "StatusProbe")
                await pc.close()

                cli = relay.make_wss_client(conn_id=402)
                await cli.connect_control()
                await cli.perform_e2ee_auth(priv, pub, trust)
                await cli.send_control_frame(
                    FrameType.PING_PONG, encode_ping_pong(99), flags=FLAG_PING, seq_id=1
                )
                await cli.recv_control_frame()
                await cli.close()

            asyncio.run(_exercise_relay())
            st_after = relay.get_status()
            assert st_after["ok"] is True
            assert st_after["stats"]["bytes_relayed"] > 0
            assert st_after["stats"]["packets_forwarded"] > 0
    finally:
        shutil.rmtree(tmp_dir, ignore_errors=True)


def test_10_wss_connect_control_paired_behavior() -> None:
    """ST-10: Verify WssDualClient.connect_control_paired handles REGISTERED_WAITING -> PEER_PAIRED, reject, and timeout."""
    cfg = E2EConfig(mode="self-test")
    with LoopbackMockTarget() as mock:
        relay = RelayClient(cfg, mock_target=mock)

        async def _exercise_wait() -> None:
            # 1. REGISTERED_WAITING followed asynchronously by PEER_PAIRED
            host_ws = relay.make_wss_client(conn_id=950, role=ROLE_HOST)
            cli_ws = relay.make_wss_client(conn_id=950, role=ROLE_CLIENT)
            try:
                async def _delayed_client() -> tuple[RelayStatus, str]:
                    await asyncio.sleep(0.05)
                    return await cli_ws.connect_control_paired(timeout_s=2.0)

                host_task = asyncio.create_task(host_ws.connect_control_paired(timeout_s=2.0))
                cli_task = asyncio.create_task(_delayed_client())
                (hst, _), (cst, _) = await asyncio.gather(host_task, cli_task)
                assert hst == RelayStatus.PEER_PAIRED
                assert cst == RelayStatus.PEER_PAIRED
            finally:
                await cli_ws.close()
                await host_ws.close()

            # 2. AUTH_REJECTED raises RelayControlNotice immediately
            bad_ws = relay.make_wss_client(relay_token="wrong_token", conn_id=951)
            try:
                with pytest.raises(RelayControlNotice) as exc_info:
                    await bad_ws.connect_control_paired(timeout_s=1.0)
                assert exc_info.value.status == RelayStatus.AUTH_REJECTED
            finally:
                await bad_ws.close()

            # 3. REGISTERED_WAITING with no peer times out with TimeoutError
            lone_host = relay.make_wss_client(conn_id=952, role=ROLE_HOST)
            try:
                with pytest.raises(TimeoutError):
                    await lone_host.connect_control_paired(timeout_s=0.15)
            finally:
                await lone_host.close()

        asyncio.run(_exercise_wait())


def test_11_android_adb_retry_and_stream_timeout_diagnostics() -> None:
    """ST-11: Verify AndroidAdbDriver retry/living-AVD recovery and wait_android_stream_ready diagnostics."""
    from unittest.mock import patch

    from harness.android_adb import AdbResult, AndroidAdbDriver
    from harness.live_stack import _extract_ui_summary, wait_android_stream_ready

    # 1. XML extraction extracts ordered unique text/content-desc nodes and falls back on bad XML
    xml = (
        '<?xml version="1.0" encoding="UTF-8"?>'
        '<hierarchy rotation="0">'
        '<node text="" content-desc="" class="android.widget.FrameLayout">'
        '<node text="Remote Desktop" content-desc="" />'
        '<node text="State: Disconnected" content-desc="" />'
        '<node text="operation timed out: handshake" content-desc="" />'
        '<node text="State: Disconnected" content-desc="PairBtn" />'
        "</node></hierarchy>"
    )
    summary = _extract_ui_summary(xml)
    assert "State: Disconnected" in summary
    assert "operation timed out: handshake" in summary
    assert "PairBtn" in summary
    assert summary.count("State: Disconnected") == 1
    assert _extract_ui_summary("<broken-xml") == "<broken-xml"

    # 2. wait_android_stream_ready surfaces UI summary, logcat, relay status, and sim_net status on timeout
    class FakeAndroid:
        serial = "emulator-5554"

        def dump_ui_xml(self) -> str:
            return xml

        def run_adb(self, args: list[str], timeout_s: float = 20.0) -> AdbResult:
            assert args == ["logcat", "-d", "-t", "80"]
            return AdbResult(0, "E RustBridge: Deep link handling failed\n", "")

    class FakeRelay:
        def get_status(self) -> dict[str, object]:
            return {"ok": True, "stats": {"active_rooms": 1}}

    class FakeSimNet:
        def status(self) -> dict[str, object]:
            return {"ok": True, "stats": {"udp_blocked_drops": 2}}

    fake_ctx = type(
        "Ctx",
        (),
        {"config": E2EConfig(mode="live"), "android": FakeAndroid()},
    )()
    fake_stack = type(
        "Stack",
        (),
        {"relay": FakeRelay(), "sim_net": FakeSimNet(), "with_sim_net": True},
    )()

    with pytest.raises(TimeoutError) as exc_info:
        wait_android_stream_ready(fake_ctx, timeout_s=0.05, stack=fake_stack)  # type: ignore[arg-type]
    msg = str(exc_info.value)
    assert "State: Disconnected" in msg
    assert "operation timed out: handshake" in msg
    assert "Deep link handling failed" in msg
    assert "active_rooms" in msg
    assert "udp_blocked_drops" in msg

    # 3. AndroidAdbDriver.is_device_ready retries transient failures and succeeds within 3 attempts
    cfg = E2EConfig(mode="live")
    drv = AndroidAdbDriver(cfg, serial="emulator-5554")
    calls: list[list[str]] = []

    def fake_run_adb(args: list[str], timeout_s: float = 20.0) -> AdbResult:
        calls.append(args)
        if len(calls) < 3:
            return AdbResult(1, "", "device offline")
        return AdbResult(0, "1\n", "")

    with patch.object(drv, "run_adb", side_effect=fake_run_adb), patch("time.sleep"):
        assert drv.is_device_ready(attempts=3, retry_sleep_s=0.01) is True
    assert len(calls) == 3

    # 4. ensure_avd_ready recovers living _emulator_proc via wait-for-device + retried resolve_avd_serial
    # without calling teardown_emulator (and strictly targets -s emulator-5554, never MuMu)
    class AliveProc:
        def poll(self) -> None:
            return None

    drv2 = AndroidAdbDriver(cfg, serial="emulator-5554")
    drv2._emulator_proc = AliveProc()  # type: ignore[assignment]
    drv2._booted_by_driver = True
    resolve_calls = 0

    def fake_resolve(_avd: str | None = None) -> str | None:
        nonlocal resolve_calls
        resolve_calls += 1
        return "emulator-5554" if resolve_calls >= 2 else None

    teardown_called = False

    def fail_teardown() -> None:
        nonlocal teardown_called
        teardown_called = True

    with (
        patch.object(drv2, "is_device_ready", return_value=False),
        patch.object(drv2, "resolve_avd_serial", side_effect=fake_resolve),
        patch.object(drv2, "teardown_emulator", side_effect=fail_teardown),
        patch.object(drv2, "wait_until_booted", return_value=True),
        patch.object(drv2, "run_adb", return_value=AdbResult(0, "package:/system/framework/framework-res.apk\n", "")),
        patch("subprocess.run", return_value=subprocess.CompletedProcess(["adb"], 0, "", "")) as mock_sub,
        patch("time.sleep"),
    ):
        got_serial = drv2.ensure_avd_ready(timeout_s=30.0)
    assert got_serial == "emulator-5554"
    assert teardown_called is False
    assert resolve_calls == 2
    assert any("-s" in call.args[0] and "emulator-5554" in call.args[0] for call in mock_sub.call_args_list)


def run_all_checks(cfg: E2EConfig | None = None, verbose: bool = False) -> int:
    """Run all harness self-checks directly for `e2e_runner.py --infra-check`."""
    checks = [
        test_01_wire_framing_postcard_and_uri_roundtrip,
        test_02_e2ee_key_derivation_aead_tamper_and_replay_rejection,
        test_03_probe_rs_rust_python_wire_parity,
        test_04_process_mgr_lifecycle_and_tree_teardown,
        test_05_registry_discovery_filtering_and_reporting,
        test_06_mock_target_loopback_wss_e2ee_and_revocation,
        test_07_e2e_runner_cli_flags_and_exit_codes,
        test_08_mock_target_security_exclusive_session_and_sim_net_regressions,
        test_09_relay_client_admin_contract_and_status,
        test_10_wss_connect_control_paired_behavior,
        test_11_android_adb_retry_and_stream_timeout_diagnostics,
    ]
    failures = 0
    print(f"\n=== Running {len(checks)} Harness Self-Checks ===")
    for fn in checks:
        try:
            fn()
            print(f"  [PASS] {fn.__name__}")
        except Exception as exc:
            failures += 1
            print(f"  [FAIL] {fn.__name__}: {exc}")
            if verbose:
                import traceback

                traceback.print_exc()
    print(f"Infra check summary: {len(checks) - failures}/{len(checks)} passed")
    return 0 if failures == 0 else 1
