"""Tier 1 Happy-Path Tests: F01–F07 (Wire Framing, Codecs, E2EE Key Exchange & AEAD)."""

from __future__ import annotations

import os
from typing import Any

from harness.crypto_proto import (
    CHANNEL_CONTROL,
    CHANNEL_MEDIA,
    DIR_C2H,
    DIR_H2C,
    ENVELOPE_AEAD,
    ENVELOPE_CLEARTEXT,
    FLAG_PING,
    FLAG_PONG,
    FLAG_VIDEO_IDR,
    ROLE_CLIENT,
    ROLE_HOST,
    AeadChannelDirection,
    AudioCodec,
    AuthRejectCode,
    ClientCapabilities,
    FrameHeader,
    FrameType,
    RelayEndpointConfig,
    RelayPairingUri,
    RelayRegisterPayload,
    RelayStatus,
    TouchPoint,
    VideoCodec,
    compute_auth_hello_transcript,
    compute_device_id,
    decode_audio_config,
    decode_audio_frame,
    decode_clipboard_sync,
    decode_cursor_image,
    decode_cursor_state,
    decode_display_config,
    decode_key_event,
    decode_media_ack,
    decode_mode_a,
    decode_mouse_button,
    decode_mouse_move_abs,
    decode_mouse_move_rel,
    decode_mouse_wheel,
    decode_ping_pong,
    decode_quality_config,
    decode_relay_register,
    decode_relay_reply,
    decode_request_idr,
    decode_touch_event,
    decode_unicode_text,
    decode_video_config,
    decode_video_frame,
    derive_session_keys,
    ed25519_sign,
    ed25519_verify,
    encode_audio_config,
    encode_audio_frame,
    encode_auth_challenge,
    encode_auth_confirm,
    encode_auth_hello,
    encode_auth_reject,
    encode_clipboard_sync,
    encode_cursor_image,
    encode_cursor_state,
    encode_display_config,
    encode_key_event,
    encode_lan_probe,
    encode_lan_probe_ack,
    encode_media_ack,
    encode_mode_a,
    encode_mouse_button,
    encode_mouse_move_abs,
    encode_mouse_move_rel,
    encode_mouse_wheel,
    encode_pair_request,
    encode_pair_response,
    encode_ping_pong,
    encode_quality_config,
    encode_relay_register,
    encode_relay_reply,
    encode_request_idr,
    encode_touch_event,
    encode_unicode_text,
    encode_video_config,
    encode_video_frame,
    generate_ed25519_keypair,
    generate_x25519_keypair,
    x25519_shared_secret,
)
from harness.mock_target import SYNTHETIC_IDR_NAL, SYNTHETIC_P_NAL, SYNTHETIC_SPS_PPS
from harness.registry import register_test
from suites.tier1._helpers import (
    connect_auth_async,
    pair_device_async,
    require_probe_rs,
    run_coro,
    tier1_env,
)

# ===========================================================================
# F01: Wire Frame Header Codec
# ===========================================================================


@register_test(
    "T1-F01-01",
    1,
    [1],
    "20B Big-Endian FrameHeader pack and unpack exact byte roundtrip",
    tags=["proto", "header"],
)
def _t1_f01_01(ctx: Any) -> None:
    hdr = FrameHeader(
        frame_type=int(FrameType.VIDEO_FRAME),
        flags=FLAG_VIDEO_IDR,
        reserved=0,
        seq_id=42,
        timestamp=123456789,
        payload_length=512,
    )
    packed = hdr.pack()
    assert len(packed) == 20
    assert packed == bytes.fromhex("020100000000002a00000000075bcd1500000200")
    unpacked = FrameHeader.unpack(packed)
    assert unpacked == hdr


@register_test(
    "T1-F01-02",
    1,
    [1],
    "FrameHeader Flags bitmask distinguishes IDR/P-frame and PING/PONG",
    tags=["proto", "header"],
)
def _t1_f01_02(ctx: Any) -> None:
    idr_hdr = FrameHeader.unpack(FrameHeader(FrameType.VIDEO_FRAME, FLAG_VIDEO_IDR, 0, 1, 100, 10).pack())
    p_hdr = FrameHeader.unpack(FrameHeader(FrameType.VIDEO_FRAME, 0x00, 0, 2, 200, 10).pack())
    assert (idr_hdr.flags & 0x01) == 1
    assert (p_hdr.flags & 0x01) == 0

    ping_hdr = FrameHeader.unpack(FrameHeader(FrameType.PING_PONG, FLAG_PING, 0, 3, 300, 8).pack())
    pong_hdr = FrameHeader.unpack(FrameHeader(FrameType.PING_PONG, FLAG_PONG, 0, 4, 400, 8).pack())
    assert (ping_hdr.flags & 0x01) == 0
    assert (pong_hdr.flags & 0x01) == 1


@register_test(
    "T1-F01-03",
    1,
    [1],
    "FrameHeader SeqId u32 boundary values roundtrip at offset 4..8",
    tags=["proto", "header"],
)
def _t1_f01_03(ctx: Any) -> None:
    for seq in (0, 1, 0x7FFFFFFF, 0xFFFFFFFF):
        packed = FrameHeader(FrameType.PING_PONG, 0, 0, seq, 0, 8).pack()
        assert int.from_bytes(packed[4:8], "big") == seq
        assert FrameHeader.unpack(packed).seq_id == seq


@register_test(
    "T1-F01-04",
    1,
    [1],
    "FrameHeader Timestamp u64 boundary values roundtrip at offset 8..16",
    tags=["proto", "header"],
)
def _t1_f01_04(ctx: Any) -> None:
    for ts in (0, 1_700_000_000_000_000, 0xFFFFFFFFFFFFFFFF):
        packed = FrameHeader(FrameType.VIDEO_FRAME, 0, 0, 1, ts, 4).pack()
        assert int.from_bytes(packed[8:16], "big") == ts
        assert FrameHeader.unpack(packed).timestamp == ts


@register_test(
    "T1-F01-05",
    1,
    [1],
    "FrameHeader PayloadLength exact match across Mode A and Mode B lengths (0, 1, 65536)",
    tags=["proto", "header"],
)
def _t1_f01_05(ctx: Any) -> None:
    for length in (0, 1, 65536):
        hdr = FrameHeader(FrameType.VIDEO_FRAME, 0, 0, 7, 999, length)
        raw = hdr.pack()
        assert int.from_bytes(raw[16:20], "big") == length
        assert FrameHeader.unpack(raw).payload_length == length

    # Also verify Mode B preserves 0, 1, and 65536 payload lengths exactly
    aead_tx = AeadChannelDirection(b"\x11" * 32, CHANNEL_MEDIA, DIR_H2C)
    aead_rx = AeadChannelDirection(b"\x11" * 32, CHANNEL_MEDIA, DIR_H2C)
    for size in (0, 1, 65536):
        wire = aead_tx.seal(FrameType.VIDEO_FRAME, b"\xAB" * size, seq_id=size)
        _, dhdr, dbody = aead_rx.open(wire)
        assert dhdr.payload_length == size
        assert len(dbody) == size


# ===========================================================================
# F02: Relay Handshake Codec
# ===========================================================================


@register_test(
    "T1-F02-01",
    1,
    [2],
    "RP\\x01 Host/Control handshake roundtrip and Rust probe-rs parity",
    tags=["proto", "relay", "probe-rs"],
)
def _t1_f02_01(ctx: Any) -> None:
    require_probe_rs(ctx)
    reg = RelayRegisterPayload("a1b2c3d4e5f60708", "tok_abc", 0)
    wire = encode_relay_register(ROLE_HOST, CHANNEL_CONTROL, reg)
    assert wire[:5] == b"\x52\x50\x01\x00\x00"
    role, ch, decoded = decode_relay_register(wire)
    assert (role, ch, decoded) == (ROLE_HOST, CHANNEL_CONTROL, reg)

    rs = ctx.relay.run_probe_rs(["postcard-roundtrip", "--decode-rp-hex", wire.hex()])
    assert rs["role"] == ROLE_HOST
    assert rs["channel"] == CHANNEL_CONTROL
    assert rs["payload"]["room_id"] == reg.room_id
    assert rs["payload"]["relay_token"] == reg.relay_token
    assert rs["payload"]["conn_id"] == 0


@register_test(
    "T1-F02-02",
    1,
    [2],
    "RP\\x01 Host/Media handshake roundtrip with conn_id=42 varint parity",
    tags=["proto", "relay", "probe-rs"],
)
def _t1_f02_02(ctx: Any) -> None:
    require_probe_rs(ctx)
    reg = RelayRegisterPayload("0011223344556677", "tok_media_42", 42)
    wire = encode_relay_register(ROLE_HOST, CHANNEL_MEDIA, reg)
    assert wire[:5] == b"RP\x01\x00\x01"
    assert wire[-1] == 0x2A
    assert decode_relay_register(wire) == (ROLE_HOST, CHANNEL_MEDIA, reg)
    rs = ctx.relay.run_probe_rs(["postcard-roundtrip", "--decode-rp-hex", wire.hex()])
    assert rs["role"] == ROLE_HOST and rs["channel"] == CHANNEL_MEDIA
    assert rs["payload"]["conn_id"] == 42


@register_test(
    "T1-F02-03",
    1,
    [2],
    "RP\\x01 Client/Control handshake roundtrip with multi-byte varint conn_id=1001",
    tags=["proto", "relay", "probe-rs"],
)
def _t1_f02_03(ctx: Any) -> None:
    require_probe_rs(ctx)
    reg = RelayRegisterPayload("fedcba9876543210", "tok_client_ctrl", 1001)
    wire = encode_relay_register(ROLE_CLIENT, CHANNEL_CONTROL, reg)
    assert wire[:5] == b"RP\x01\x01\x00"
    assert decode_relay_register(wire) == (ROLE_CLIENT, CHANNEL_CONTROL, reg)
    rs = ctx.relay.run_probe_rs(["postcard-roundtrip", "--decode-rp-hex", wire.hex()])
    assert rs["role"] == ROLE_CLIENT and rs["channel"] == CHANNEL_CONTROL
    assert rs["payload"]["conn_id"] == 1001


@register_test(
    "T1-F02-04",
    1,
    [2],
    "RP\\x01 Client/Media handshake roundtrip with 64-bit conn_id=2**63",
    tags=["proto", "relay", "probe-rs"],
)
def _t1_f02_04(ctx: Any) -> None:
    require_probe_rs(ctx)
    conn_id = 1 << 63
    reg = RelayRegisterPayload("0123456789abcdef", "tok_u64_hi", conn_id)
    wire = encode_relay_register(ROLE_CLIENT, CHANNEL_MEDIA, reg)
    assert wire[:5] == b"RP\x01\x01\x01"
    assert decode_relay_register(wire) == (ROLE_CLIENT, CHANNEL_MEDIA, reg)
    rs = ctx.relay.run_probe_rs(["postcard-roundtrip", "--decode-rp-hex", wire.hex()])
    assert rs["payload"]["conn_id"] == conn_id


@register_test(
    "T1-F02-05",
    1,
    [2],
    "RR\\x01 RelayReply encode/decode for all status codes 0x00..0x05 with UTF-8 reason",
    tags=["proto", "relay"],
)
def _t1_f02_05(ctx: Any) -> None:
    reasons = {
        RelayStatus.REGISTERED_WAITING: "waiting",
        RelayStatus.PEER_PAIRED: "paired",
        RelayStatus.AUTH_REJECTED: "bad token",
        RelayStatus.MEDIA_BOUND: "bound",
        RelayStatus.PEER_DISCONNECTED: "dropped",
        RelayStatus.REPLACED_BY_NEW_SESSION: "已替换",
    }
    for st, msg in reasons.items():
        wire = encode_relay_reply(int(st), msg)
        msg_bytes = msg.encode("utf-8")
        assert wire[:4] == bytes([0x52, 0x52, 0x01, int(st)])
        assert int.from_bytes(wire[4:6], "big") == len(msg_bytes)
        dec_st, dec_msg = decode_relay_reply(wire)
        assert dec_st == st
        assert dec_msg == msg


# ===========================================================================
# F03: Media Payload Codecs
# ===========================================================================


@register_test(
    "T1-F03-01",
    1,
    [3],
    "VIDEO_CONFIG H.264 1920x1080@60 with SPS/PPS extradata roundtrip",
    tags=["proto", "media"],
)
def _t1_f03_01(ctx: Any) -> None:
    require_probe_rs(ctx)
    raw = encode_video_config(VideoCodec.H264, 1920, 1080, 60, SYNTHETIC_SPS_PPS)
    dec = decode_video_config(raw)
    assert dec == {
        "codec_id": VideoCodec.H264,
        "width": 1920,
        "height": 1080,
        "fps": 60,
        "extradata": SYNTHETIC_SPS_PPS,
    }
    rs = ctx.relay.run_probe_rs(["payload-roundtrip", "--kind", "video_config", "--decode-hex", raw.hex()])
    assert rs["ok"] is True
    assert rs["value"]["codec"] == "H264"
    assert rs["value"]["width"] == 1920 and rs["value"]["height"] == 1080 and rs["value"]["fps"] == 60
    assert bytes(rs["value"]["extradata"]) == SYNTHETIC_SPS_PPS


@register_test(
    "T1-F03-02",
    1,
    [3],
    "VIDEO_CONFIG HEVC (1) and AV1 (2) 2560x1440@120 variants roundtrip",
    tags=["proto", "media"],
)
def _t1_f03_02(ctx: Any) -> None:
    for cid, extra in ((VideoCodec.HEVC, b"\x00\x00\x00\x01\x40\x01"), (VideoCodec.AV1, b"\x01\x02\x03")):
        raw = encode_video_config(cid, 2560, 1440, 120, extra)
        dec = decode_video_config(raw)
        assert dec["codec_id"] == cid
        assert dec["width"] == 2560
        assert dec["height"] == 1440
        assert dec["fps"] == 120
        assert dec["extradata"] == extra


@register_test(
    "T1-F03-03",
    1,
    [3],
    "VIDEO_FRAME IDR (flags=0x01) Mode B seal/open preserves Annex-B IDR NAL",
    tags=["proto", "media"],
)
def _t1_f03_03(ctx: Any) -> None:
    key = b"\x22" * 32
    tx = AeadChannelDirection(key, CHANNEL_MEDIA, DIR_H2C)
    rx = AeadChannelDirection(key, CHANNEL_MEDIA, DIR_H2C)
    wire = tx.seal(
        FrameType.VIDEO_FRAME,
        encode_video_frame(SYNTHETIC_IDR_NAL),
        flags=FLAG_VIDEO_IDR,
        seq_id=1,
        timestamp=100_000,
    )
    _, hdr, body = rx.open(wire)
    assert hdr.frame_type == FrameType.VIDEO_FRAME
    assert (hdr.flags & FLAG_VIDEO_IDR) == 1
    assert decode_video_frame(body) == SYNTHETIC_IDR_NAL


@register_test(
    "T1-F03-04",
    1,
    [3],
    "VIDEO_FRAME P-frame (flags=0x00) Mode B seal/open preserves Annex-B P-NAL",
    tags=["proto", "media"],
)
def _t1_f03_04(ctx: Any) -> None:
    key = b"\x33" * 32
    tx = AeadChannelDirection(key, CHANNEL_MEDIA, DIR_H2C)
    rx = AeadChannelDirection(key, CHANNEL_MEDIA, DIR_H2C)
    wire = tx.seal(
        FrameType.VIDEO_FRAME,
        encode_video_frame(SYNTHETIC_P_NAL),
        flags=0x00,
        seq_id=2,
        timestamp=116_666,
    )
    _, hdr, body = rx.open(wire)
    assert hdr.frame_type == FrameType.VIDEO_FRAME
    assert (hdr.flags & FLAG_VIDEO_IDR) == 0
    assert decode_video_frame(body) == SYNTHETIC_P_NAL


@register_test(
    "T1-F03-05",
    1,
    [3],
    "AUDIO_CONFIG (48kHz stereo Opus) and AUDIO_FRAME roundtrip",
    tags=["proto", "media", "audio"],
)
def _t1_f03_05(ctx: Any) -> None:
    require_probe_rs(ctx)
    acfg = encode_audio_config(48000, 2, codec_id=AudioCodec.OPUS)
    assert decode_audio_config(acfg) == {"sample_rate": 48000, "channels": 2, "codec_id": AudioCodec.OPUS}
    rs = ctx.relay.run_probe_rs(["payload-roundtrip", "--kind", "audio_config", "--decode-hex", acfg.hex()])
    assert rs["ok"] is True
    assert rs["value"]["sample_rate"] == 48000 and rs["value"]["channels"] == 2

    opus_pkt = b"\xf8\xff\xfe" + bytes(range(40))
    assert decode_audio_frame(encode_audio_frame(opus_pkt)) == opus_pkt


# ===========================================================================
# F04: Control Payload Codecs
# ===========================================================================


@register_test(
    "T1-F04-01",
    1,
    [4],
    "PING_PONG (0x10) Postcard u64 timestamp roundtrip with probe-rs parity",
    tags=["proto", "control"],
)
def _t1_f04_01(ctx: Any) -> None:
    require_probe_rs(ctx)
    raw = encode_ping_pong(9876543210)
    assert decode_ping_pong(raw) == 9876543210
    rs = ctx.relay.run_probe_rs(["payload-roundtrip", "--kind", "ping_pong", "--decode-hex", raw.hex()])
    assert rs["ok"] is True and rs["value"]["timestamp_us"] == 9876543210


@register_test(
    "T1-F04-02",
    1,
    [4],
    "MEDIA_ACK (0x11) Postcard encoding and probe-rs parity",
    tags=["proto", "control"],
)
def _t1_f04_02(ctx: Any) -> None:
    require_probe_rs(ctx)
    raw = encode_media_ack(120, 7, 1)
    assert decode_media_ack(raw) == {
        "last_decoded_seq": 120,
        "decode_ms": 7,
        "recv_queue_depth": 1,
    }
    rs = ctx.relay.run_probe_rs(["payload-roundtrip", "--kind", "media_ack", "--decode-hex", raw.hex()])
    assert rs["ok"] is True and rs["value"]["last_decoded_seq"] == 120


@register_test(
    "T1-F04-03",
    1,
    [4],
    "REQUEST_IDR (0x12) 1B reason_code roundtrip",
    tags=["proto", "control"],
)
def _t1_f04_03(ctx: Any) -> None:
    for code in (1, 2):
        raw = encode_request_idr(code)
        assert raw == bytes([code])
        assert decode_request_idr(raw) == code


@register_test(
    "T1-F04-04",
    1,
    [4],
    "DISPLAY_CONFIG (0x40) Postcard encoding and boolean roundtrip",
    tags=["proto", "control"],
)
def _t1_f04_04(ctx: Any) -> None:
    require_probe_rs(ctx)
    raw = encode_display_config(1440, 3120, 120, privacy_screen=True, virtual_display=True)
    assert decode_display_config(raw) == {
        "target_width": 1440,
        "target_height": 3120,
        "fps": 120,
        "privacy_screen": True,
        "virtual_display": True,
    }
    rs = ctx.relay.run_probe_rs(["payload-roundtrip", "--kind", "display_config", "--decode-hex", raw.hex()])
    assert rs["ok"] is True and rs["value"]["target_width"] == 1440 and rs["value"]["privacy_screen"] is True


@register_test(
    "T1-F04-05",
    1,
    [4],
    "QUALITY_CONFIG (0x41) Postcard encoding and probe-rs parity",
    tags=["proto", "control"],
)
def _t1_f04_05(ctx: Any) -> None:
    require_probe_rs(ctx)
    raw = encode_quality_config(15000, 1500, prefer_codec=VideoCodec.HEVC)
    assert decode_quality_config(raw) == {
        "max_bitrate_kbps": 15000,
        "min_bitrate_kbps": 1500,
        "prefer_codec": VideoCodec.HEVC,
    }
    rs = ctx.relay.run_probe_rs(["payload-roundtrip", "--kind", "quality_config", "--decode-hex", raw.hex()])
    assert rs["ok"] is True and rs["value"]["max_bitrate_kbps"] == 15000 and rs["value"]["prefer_codec"] == "Hevc"


# ===========================================================================
# F05: Input & Sync Payloads
# ===========================================================================


@register_test(
    "T1-F05-01",
    1,
    [5],
    "MOUSE_MOVE_REL (zigzag i32,i32) and MOUSE_MOVE_ABS (u16,u16) Postcard roundtrip",
    tags=["proto", "input"],
)
def _t1_f05_01(ctx: Any) -> None:
    require_probe_rs(ctx)
    rel = encode_mouse_move_rel(-45, 120)
    assert decode_mouse_move_rel(rel) == (-45, 120)
    rs_rel = ctx.relay.run_probe_rs(["payload-roundtrip", "--kind", "mouse_move_rel", "--decode-hex", rel.hex()])
    assert rs_rel["ok"] is True and rs_rel["value"] == {"dx": -45, "dy": 120}

    ab = encode_mouse_move_abs(0, 65535)
    assert decode_mouse_move_abs(ab) == (0, 65535)
    rs_abs = ctx.relay.run_probe_rs(["payload-roundtrip", "--kind", "mouse_move_abs", "--decode-hex", ab.hex()])
    assert rs_abs["ok"] is True and rs_abs["value"] == {"x": 0, "y": 65535}


@register_test(
    "T1-F05-02",
    1,
    [5],
    "MOUSE_BUTTON (buttons 0..4) and MOUSE_WHEEL signed i16 Postcard roundtrip",
    tags=["proto", "input"],
)
def _t1_f05_02(ctx: Any) -> None:
    require_probe_rs(ctx)
    for btn in range(5):
        for pressed in (True, False):
            raw = encode_mouse_button(btn, pressed)
            assert decode_mouse_button(raw) == (btn, pressed)

    wheel = encode_mouse_wheel(-120, 240)
    assert decode_mouse_wheel(wheel) == (-120, 240)
    rs = ctx.relay.run_probe_rs(["payload-roundtrip", "--kind", "mouse_wheel", "--decode-hex", wheel.hex()])
    assert rs["ok"] is True and rs["value"] == {"dx": -120, "dy": 240}


@register_test(
    "T1-F05-03",
    1,
    [5],
    "TOUCH_EVENT 1-point and 10-point multi-touch Postcard roundtrip",
    tags=["proto", "input"],
)
def _t1_f05_03(ctx: Any) -> None:
    require_probe_rs(ctx)
    p1 = [TouchPoint(pointer_id=0, phase=0, x=1234, y=5678)]
    raw1 = encode_touch_event(p1)
    assert decode_touch_event(raw1) == p1

    p10 = [TouchPoint(pointer_id=i, phase=i % 4, x=i * 6500, y=65535 - i * 5000) for i in range(10)]
    raw10 = encode_touch_event(p10)
    assert decode_touch_event(raw10) == p10
    rs = ctx.relay.run_probe_rs(["payload-roundtrip", "--kind", "touch_event", "--decode-hex", raw10.hex()])
    assert rs["ok"] is True and len(rs["value"]["points"]) == 10


@register_test(
    "T1-F05-04",
    1,
    [5],
    "KEY_EVENT (0xE0/0xE1 scancode) and UNICODE_TEXT UTF-8 Chinese+emoji Postcard roundtrip",
    tags=["proto", "input"],
)
def _t1_f05_04(ctx: Any) -> None:
    require_probe_rs(ctx)
    k_raw = encode_key_event(0xE048, 0x26, True, 0x01)
    assert decode_key_event(k_raw) == {
        "scancode": 0xE048,
        "vk": 0x26,
        "pressed": True,
        "modifiers": 0x01,
    }
    rs_k = ctx.relay.run_probe_rs(["payload-roundtrip", "--kind", "key_event", "--decode-hex", k_raw.hex()])
    assert rs_k["ok"] is True and rs_k["value"]["scancode"] == 0xE048

    text = "你好世界🚀"
    u_raw = encode_unicode_text(text)
    assert decode_unicode_text(u_raw) == text
    rs_u = ctx.relay.run_probe_rs(["payload-roundtrip", "--kind", "unicode_text", "--decode-hex", u_raw.hex()])
    assert rs_u["ok"] is True and rs_u["value"]["text"] == text


@register_test(
    "T1-F05-05",
    1,
    [5],
    "CURSOR_STATE, CURSOR_IMAGE RGBA, and CLIPBOARD_SYNC UTF-8 Postcard roundtrip",
    tags=["proto", "input", "sync"],
)
def _t1_f05_05(ctx: Any) -> None:
    require_probe_rs(ctx)
    cs_raw = encode_cursor_state(True, 32768, 16384, 0xDEADBEEF)
    assert decode_cursor_state(cs_raw) == {
        "visible": True,
        "x": 32768,
        "y": 16384,
        "cursor_hash": 0xDEADBEEF,
    }
    rs_cs = ctx.relay.run_probe_rs(["payload-roundtrip", "--kind", "cursor_state", "--decode-hex", cs_raw.hex()])
    assert rs_cs["ok"] is True and rs_cs["value"]["cursor_hash"] == 0xDEADBEEF

    rgba = bytes([0xAA, 0xBB, 0xCC, 0xFF]) * 4
    ci_raw = encode_cursor_image(0xDEADBEEF, 2, 2, 1, 1, rgba)
    assert decode_cursor_image(ci_raw) == {
        "cursor_hash": 0xDEADBEEF,
        "width": 2,
        "height": 2,
        "hotspot_x": 1,
        "hotspot_y": 1,
        "rgba": rgba,
    }
    rs_ci = ctx.relay.run_probe_rs(["payload-roundtrip", "--kind", "cursor_image", "--decode-hex", ci_raw.hex()])
    assert rs_ci["ok"] is True and bytes(rs_ci["value"]["rgba"]) == rgba

    cb_raw = encode_clipboard_sync(0xCAFE, "剪贴板")
    assert decode_clipboard_sync(cb_raw) == (0xCAFE, "剪贴板")
    rs_cb = ctx.relay.run_probe_rs(["payload-roundtrip", "--kind", "clipboard_sync", "--decode-hex", cb_raw.hex()])
    assert rs_cb["ok"] is True and rs_cb["value"] == {"seq_hash": 0xCAFE, "text": "剪贴板"}


# ===========================================================================
# F06: Ephemeral Key Exchange & HKDF
# ===========================================================================


@register_test(
    "T1-F06-01",
    1,
    [6],
    "Valid 2-RTT AuthHello -> AuthChallenge -> AuthConfirm over WSS Control + Mode B",
    tags=["crypto", "e2ee"],
)
def _t1_f06_01(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (mock, relay, host, _):
            priv, pub, trust, dev_id, _ = await pair_device_async(relay, host, conn_id=101)
            client, keys = await connect_auth_async(
                relay, priv, pub, trust, conn_id=102, with_media=False
            )
            try:
                assert len(keys.master) == 32
                await client.send_control_frame(
                    FrameType.PING_PONG, encode_ping_pong(777_888), flags=FLAG_PING, seq_id=1
                )
                _, hdr, body = await client.recv_control_frame()
                assert hdr.frame_type == FrameType.PING_PONG
                assert (hdr.flags & 0x01) == FLAG_PONG
                assert decode_ping_pong(body) == 777_888
                assert host.get_state()["active_sessions"] == 1
                if mock is not None:
                    assert dev_id in mock.active_device_conn
                else:
                    assert any(d["device_id"] == dev_id and not d["revoked"] for d in host.list_devices())
            finally:
                await client.close()

    run_coro(_run())


@register_test(
    "T1-F06-02",
    1,
    [6],
    "derive_session_keys produces 4 pairwise-distinct 32B keys matching Rust probe-rs",
    tags=["crypto", "hkdf", "probe-rs"],
)
def _t1_f06_02(ctx: Any) -> None:
    require_probe_rs(ctx)
    c_priv, c_pub = generate_x25519_keypair()
    h_priv, h_pub = generate_x25519_keypair()
    trust = os.urandom(32)
    nc = os.urandom(32)
    nh = os.urandom(32)
    ed_seed, ed_pub = generate_ed25519_keypair()
    room_id = "0123456789abcdef"

    keys = derive_session_keys(x25519_shared_secret(c_priv, h_pub), trust, nc, nh)
    distinct = {keys.k_h2c_ctrl, keys.k_c2h_ctrl, keys.k_h2c_media, keys.k_c2h_media}
    assert len(distinct) == 4
    assert all(len(k) == 32 for k in distinct)

    rs = ctx.relay.run_probe_rs(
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
    assert rs["keys"]["k_h2c_ctrl_hex"] == keys.k_h2c_ctrl.hex()
    assert rs["keys"]["k_c2h_ctrl_hex"] == keys.k_c2h_ctrl.hex()
    assert rs["keys"]["k_h2c_media_hex"] == keys.k_h2c_media.hex()
    assert rs["keys"]["k_c2h_media_hex"] == keys.k_c2h_media.hex()
    assert rs["device_id"] == compute_device_id(ed_pub)


@register_test(
    "T1-F06-03",
    1,
    [6],
    "AUTH_HELLO capabilities string propagates with valid Ed25519 signature",
    tags=["crypto", "e2ee"],
)
def _t1_f06_03(ctx: Any) -> None:
    caps = "H264,HEVC,1440x3120,120,dpi=480"
    priv, pub = generate_ed25519_keypair()
    _, e_c_pub = generate_x25519_keypair()
    nc = os.urandom(32)
    room_id = "aabbccddeeff0011"
    dev_id = compute_device_id(pub)
    sig_c = ed25519_sign(priv, compute_auth_hello_transcript(e_c_pub, nc, room_id))
    raw = encode_auth_hello(dev_id, pub, e_c_pub, nc, caps, sig_c)

    from harness.crypto_proto import decode_auth_hello

    dec = decode_auth_hello(raw)
    assert dec["capabilities"] == ClientCapabilities.coerce(caps)
    assert ed25519_verify(pub, compute_auth_hello_transcript(e_c_pub, nc, room_id), dec["sig_c"])

    async def _live_caps() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            c_priv, c_pub, trust, _, _ = await pair_device_async(relay, host, conn_id=103)
            client, _ = await connect_auth_async(
                relay, c_priv, c_pub, trust, conn_id=104, with_media=False, capabilities=caps
            )
            await client.close()

    run_coro(_live_caps())


@register_test(
    "T1-F06-04",
    1,
    [6],
    "Reconnect derives 4 fresh distinct directional session keys (forward secrecy)",
    tags=["crypto", "e2ee"],
)
def _t1_f06_04(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (_, relay, host, _):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=105)
            c1, k1 = await connect_auth_async(relay, priv, pub, trust, conn_id=106, with_media=False)
            await c1.close()
            c2, k2 = await connect_auth_async(relay, priv, pub, trust, conn_id=107, with_media=False)
            await c2.close()

            assert k1.master != k2.master
            assert k1.k_h2c_ctrl != k2.k_h2c_ctrl
            assert k1.k_c2h_ctrl != k2.k_c2h_ctrl
            assert k1.k_h2c_media != k2.k_h2c_media
            assert k1.k_c2h_media != k2.k_c2h_media

    run_coro(_run())


@register_test(
    "T1-F06-05",
    1,
    [6],
    "rp-cfg://v1/ and rp-pair://v1/ URI encode/decode parity in Python and Rust probe-rs",
    tags=["crypto", "uri", "probe-rs"],
)
def _t1_f06_05(ctx: Any) -> None:
    require_probe_rs(ctx)
    ep = RelayEndpointConfig(
        wss_url="wss://127.0.0.1:9443/v1/connect",
        quic_addr="127.0.0.1:9444",
        relay_token="tok_uri_parity_256",
        tls_sha256=b"\x7A" * 32,
        allow_insecure_local=False,
    )
    cfg_uri = ep.to_uri()
    assert cfg_uri.startswith("rp-cfg://v1/") and "=" not in cfg_uri
    assert RelayEndpointConfig.from_uri(cfg_uri) == ep
    rs_cfg = ctx.relay.run_probe_rs(["postcard-roundtrip", "--decode-cfg-uri", cfg_uri])
    assert rs_cfg["config"]["wss_url"] == ep.wss_url
    assert bytes(rs_cfg["config"]["tls_sha256"]) == ep.tls_sha256

    pair = RelayPairingUri(
        room_id="0123456789abcdef",
        pairing_code="PAIR7890",
        host_id_pub=b"\x55" * 32,
        relay_config=ep,
    )
    pair_uri = pair.to_uri()
    assert pair_uri.startswith("rp-pair://v1/") and "=" not in pair_uri
    assert RelayPairingUri.from_uri(pair_uri) == pair
    rs_pair = ctx.relay.run_probe_rs(["postcard-roundtrip", "--decode-pair-uri", pair_uri])
    assert rs_pair["pair"]["pairing_code"] == "PAIR7890"
    assert bytes(rs_pair["pair"]["host_id_pub"]) == b"\x55" * 32


# ===========================================================================
# F07: AEAD Framing & Replay Protection
# ===========================================================================


@register_test(
    "T1-F07-01",
    1,
    [7],
    "Mode A (0x00) encode/decode succeeds for all 6 Control auth/pair and 2 LAN UDP frames",
    tags=["crypto", "framing"],
)
def _t1_f07_01(ctx: Any) -> None:
    require_probe_rs(ctx)
    _, pub1 = generate_ed25519_keypair()
    _, epub = generate_x25519_keypair()
    dev_id = compute_device_id(pub1)
    pair_req = encode_pair_request(dev_id, pub1, "dev", epub, b"\x05" * 32, b"\x06" * 32)
    pair_resp = encode_pair_response(True, pub1, epub, b"\x07" * 32, b"\x08" * 32, None)
    ctrl_samples = [
        (FrameType.AUTH_HELLO, encode_auth_hello(dev_id, pub1, epub, b"\x01" * 32, "H264", b"\x02" * 64)),
        (FrameType.AUTH_CHALLENGE, encode_auth_challenge(epub, b"\x02" * 32, pub1, b"\x03" * 32)),
        (FrameType.AUTH_CONFIRM, encode_auth_confirm(b"\x04" * 32)),
        (FrameType.AUTH_REJECT, encode_auth_reject(AuthRejectCode.INVALID_SIGNATURE, "bad")),
        (FrameType.PAIR_REQUEST, pair_req),
        (FrameType.PAIR_RESPONSE, pair_resp),
    ]
    for ftype, payload in ctrl_samples:
        wire = encode_mode_a(ftype, payload, channel=CHANNEL_CONTROL, is_lan_udp=False)
        assert wire[0] == ENVELOPE_CLEARTEXT
        hdr, body = decode_mode_a(wire, channel=CHANNEL_CONTROL, is_lan_udp=False)
        assert hdr.frame_type == ftype
        assert body == payload

    rs_pr = ctx.relay.run_probe_rs(["payload-roundtrip", "--kind", "pair_request", "--decode-hex", pair_req.hex()])
    assert rs_pr["ok"] is True and rs_pr["value"]["device_name"] == "dev"
    rs_resp = ctx.relay.run_probe_rs(["payload-roundtrip", "--kind", "pair_response", "--decode-hex", pair_resp.hex()])
    assert rs_resp["ok"] is True and rs_resp["value"]["accepted"] is True

    for ftype, payload in (
        (FrameType.LAN_PROBE, encode_lan_probe(42, b"\x09" * 16)),
        (FrameType.LAN_PROBE_ACK, encode_lan_probe_ack(42, b"\x09" * 16)),
    ):
        wire = encode_mode_a(ftype, payload, is_lan_udp=True)
        assert wire[0] == ENVELOPE_CLEARTEXT
        hdr, body = decode_mode_a(wire, is_lan_udp=True)
        assert hdr.frame_type == ftype
        assert body == payload


@register_test(
    "T1-F07-02",
    1,
    [7],
    "Mode B (0x01) ChaCha20-Poly1305 seal/open across all 4 (channel, dir) with probe-rs parity",
    tags=["crypto", "aead", "probe-rs"],
)
def _t1_f07_02(ctx: Any) -> None:
    require_probe_rs(ctx)
    key = bytes(range(32))
    for ch in (CHANNEL_CONTROL, CHANNEL_MEDIA):
        for direction in (DIR_H2C, DIR_C2H):
            tx = AeadChannelDirection(key, ch, direction, start_nonce=1)
            rx = AeadChannelDirection(key, ch, direction)
            payload = b"\xAA\xBB\xCC\xDD"
            wire = tx.seal(FrameType.PING_PONG if ch == CHANNEL_CONTROL else FrameType.VIDEO_FRAME, payload, seq_id=9)
            assert wire[0] == ENVELOPE_AEAD
            assert int.from_bytes(wire[1:9], "big") == 1
            assert len(wire) == 1 + 8 + 20 + len(payload) + 16
            n, hdr, body = rx.open(wire)
            assert n == 1 and body == payload and hdr.seq_id == 9

            rs = ctx.relay.run_probe_rs(
                [
                    "aead-roundtrip",
                    "--key-hex",
                    key.hex(),
                    "--channel",
                    str(ch),
                    "--direction",
                    str(direction),
                    "--open-wire-hex",
                    wire.hex(),
                ]
            )
            assert rs["nonce"] == 1
            assert bytes.fromhex(rs["payload_hex"]) == payload


@register_test(
    "T1-F07-03",
    1,
    [7],
    "Monotonic nonce sequence 1..20 and gapped nonces advance max_seen_nonce",
    tags=["crypto", "aead", "replay"],
)
def _t1_f07_03(ctx: Any) -> None:
    key = b"\x77" * 32
    tx = AeadChannelDirection(key, CHANNEL_CONTROL, DIR_C2H, start_nonce=1)
    rx = AeadChannelDirection(key, CHANNEL_CONTROL, DIR_C2H)
    for i in range(1, 21):
        w = tx.seal(FrameType.MOUSE_MOVE_REL, encode_mouse_move_rel(i, -i), seq_id=i)
        n, _, body = rx.open(w)
        assert n == i
        assert decode_mouse_move_rel(body) == (i, -i)
    assert rx.max_seen_nonce == 20

    # Strictly increasing gapped nonces (25, 30) are accepted
    for g in (25, 30):
        w = tx.seal(FrameType.PING_PONG, encode_ping_pong(g), nonce_override=g)
        n, _, _ = rx.open(w)
        assert n == g
    assert rx.max_seen_nonce == 30


@register_test(
    "T1-F07-04",
    1,
    [7],
    "Independent nonce counters per (channel, direction) starting at 1 with zero cross-collision",
    tags=["crypto", "aead"],
)
def _t1_f07_04(ctx: Any) -> None:
    key = b"\x88" * 32
    pairs = [
        (AeadChannelDirection(key, CHANNEL_CONTROL, DIR_H2C), AeadChannelDirection(key, CHANNEL_CONTROL, DIR_H2C)),
        (AeadChannelDirection(key, CHANNEL_CONTROL, DIR_C2H), AeadChannelDirection(key, CHANNEL_CONTROL, DIR_C2H)),
        (AeadChannelDirection(key, CHANNEL_MEDIA, DIR_H2C), AeadChannelDirection(key, CHANNEL_MEDIA, DIR_H2C)),
        (AeadChannelDirection(key, CHANNEL_MEDIA, DIR_C2H), AeadChannelDirection(key, CHANNEL_MEDIA, DIR_C2H)),
    ]
    for idx in range(1, 6):
        for tx, rx in pairs:
            w = tx.seal(FrameType.VIDEO_FRAME if tx.channel == CHANNEL_MEDIA else FrameType.PING_PONG, b"\x01\x02\x03\x04\x05\x06\x07\x08", seq_id=idx)
            n, _, _ = rx.open(w)
            assert n == idx


@register_test(
    "T1-F07-05",
    1,
    [7],
    "Zero-trust relay observation: Mode B hides 20B inner header and plaintext from relay",
    tags=["crypto", "zero-trust"],
)
def _t1_f07_05(ctx: Any) -> None:
    async def _run() -> None:
        with tier1_env(ctx, need_sim_net=False, via_sim_net=False) as (mock, relay, host, _):
            priv, pub, trust, _, _ = await pair_device_async(relay, host, conn_id=108)
            client, keys = await connect_auth_async(relay, priv, pub, trust, conn_id=109, with_media=True)
            try:
                await client.recv_media_frame()
                await client.recv_media_frame()
                secret_marker = "TOP_SECRET_E2EE_TEXT_XYZ"
                secret_bytes = secret_marker.encode("utf-8")
                txt_payload = encode_unicode_text(secret_marker)

                # Verify wire record opacity directly before transmission
                probe_tx = AeadChannelDirection(keys.k_c2h_ctrl, CHANNEL_CONTROL, DIR_C2H, start_nonce=999)
                wire_preview = probe_tx.seal(FrameType.UNICODE_TEXT, txt_payload, seq_id=0x55667788)
                assert wire_preview[0] == ENVELOPE_AEAD
                plain_hdr = FrameHeader(FrameType.UNICODE_TEXT, 0, 0, 0x55667788, 0, len(txt_payload)).pack()
                assert plain_hdr not in wire_preview[9:]
                assert secret_bytes not in wire_preview[9:]

                await client.send_control_frame(
                    FrameType.UNICODE_TEXT,
                    txt_payload,
                    seq_id=0x55667788,
                )
                await client.send_control_frame(
                    FrameType.PING_PONG, encode_ping_pong(999), flags=FLAG_PING, seq_id=2
                )
                await client.recv_control_frame()

                st = relay.get_status()
                assert st["stats"]["bytes_relayed"] > 0
                if mock is not None:
                    obs = relay.observed_records()
                    media_obs = [r for r in obs if r["channel"] == CHANNEL_MEDIA]
                    assert media_obs and all(r["envelope_kind"] == ENVELOPE_AEAD for r in media_obs)
                    post_auth_ctrl = [
                        r for r in obs if r["channel"] == CHANNEL_CONTROL and r["envelope_kind"] == ENVELOPE_AEAD
                    ]
                    assert len(post_auth_ctrl) >= 2
                    marker_hex = secret_bytes.hex()
                    assert all(marker_hex not in r["preview_hex"] for r in obs)
            finally:
                await client.close()

    run_coro(_run())
