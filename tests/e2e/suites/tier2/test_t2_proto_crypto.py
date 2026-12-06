"""Tier 2 Boundary, Corner & Negative tests for Features F01..F07 (Wire Codecs & E2EE Crypto)."""

from __future__ import annotations

import asyncio
import os
import struct

import pytest
import websockets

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
    PROTO_VERSION,
    ROLE_CLIENT,
    ROLE_HOST,
    RP_MAGIC,
    RR_MAGIC,
    AeadChannelDirection,
    AuthRejectCode,
    CryptoError,
    FrameHeader,
    FrameType,
    ProtocolError,
    RelayPairingUri,
    RelayRegisterPayload,
    RelayStatus,
    TouchPoint,
    compute_auth_hello_transcript,
    compute_challenge_mac,
    compute_full_transcript,
    decode_audio_config,
    decode_audio_frame,
    decode_auth_challenge,
    decode_auth_reject,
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
    decode_varint,
    decode_video_config,
    decode_video_frame,
    derive_session_keys,
    ed25519_sign,
    encode_audio_config,
    encode_audio_frame,
    encode_auth_confirm,
    encode_auth_hello,
    encode_clipboard_sync,
    encode_cursor_image,
    encode_display_config,
    encode_mode_a,
    encode_mouse_button,
    encode_mouse_move_abs,
    encode_ping_pong,
    encode_postcard_bool,
    encode_postcard_bytes,
    encode_quality_config,
    encode_relay_register,
    encode_relay_reply,
    encode_request_idr,
    encode_touch_event,
    encode_unicode_text,
    encode_varint,
    encode_varint_u16,
    encode_video_config,
    encode_video_frame,
    generate_ed25519_keypair,
    generate_x25519_keypair,
    x25519_shared_secret,
)
from harness.mock_target import SYNTHETIC_IDR_NAL, SYNTHETIC_SPS_PPS
from harness.registry import register_test
from suites.tier2._helpers import (
    AndroidDecoderGuard,
    DisplayConfigValidator,
    VideoConfigValidator,
    pair_and_auth,
    pair_device,
    recv_matching_control,
    run_async,
    tier2_env,
    wait_host_state,
)


# ===========================================================================
# F01: Wire Frame Header Codec (T2-F01-01 .. T2-F01-05)
# ===========================================================================

@register_test(
    "T2-F01-01",
    2,
    [1],
    "Truncated <20B header rejected",
    "FrameHeader.unpack rejects 0, 1, and 19 byte buffers with ProtocolError",
    requires_live=False,
    tags=["proto", "header", "negative"],
)
def test_t2_f01_01_truncated_header(ctx) -> None:
    for size in (0, 1, 10, 19):
        with pytest.raises(ProtocolError, match="truncated"):
            FrameHeader.unpack(b"\x02" * size)
    with pytest.raises(ProtocolError):
        decode_mode_a(b"\x00" + b"\x08" * 19)


@register_test(
    "T2-F01-02",
    2,
    [1],
    "PayloadLength greater than trailing buffer rejected",
    "Mode A and Mode B reject frames when PayloadLength (100) exceeds actual trailing buffer (50)",
    requires_live=False,
    tags=["proto", "header", "negative"],
)
def test_t2_f01_02_payload_len_gt_buffer(ctx) -> None:
    hdr = FrameHeader(frame_type=FrameType.AUTH_HELLO, payload_length=100).pack()
    bad_mode_a = bytes([ENVELOPE_CLEARTEXT]) + hdr + (b"\xAA" * 50)
    with pytest.raises(ProtocolError, match="PayloadLength mismatch"):
        decode_mode_a(bad_mode_a, channel=CHANNEL_CONTROL)

    key = b"\x11" * 32
    sender = AeadChannelDirection(key, CHANNEL_CONTROL, DIR_C2H)
    receiver = AeadChannelDirection(key, CHANNEL_CONTROL, DIR_C2H)
    bad_plaintext = FrameHeader(frame_type=FrameType.PING_PONG, payload_length=100).pack() + (b"\xBB" * 50)
    ct = sender.cipher.encrypt(b"\x00\x00\x00\x00" + struct.pack(">Q", 1), bad_plaintext, sender.aad)
    wire = bytes([ENVELOPE_AEAD]) + struct.pack(">Q", 1) + ct
    with pytest.raises(ProtocolError, match="PayloadLength mismatch"):
        receiver.open(wire)


@register_test(
    "T2-F01-03",
    2,
    [1],
    "PayloadLength smaller than trailing buffer rejected",
    "Mode A and Mode B reject frames when PayloadLength (10) is smaller than trailing buffer (50)",
    requires_live=False,
    tags=["proto", "header", "negative"],
)
def test_t2_f01_03_payload_len_lt_buffer(ctx) -> None:
    hdr = FrameHeader(frame_type=FrameType.AUTH_CONFIRM, payload_length=10).pack()
    bad_mode_a = bytes([ENVELOPE_CLEARTEXT]) + hdr + (b"\xCC" * 50)
    with pytest.raises(ProtocolError, match="PayloadLength mismatch"):
        decode_mode_a(bad_mode_a, channel=CHANNEL_CONTROL)

    key = b"\x22" * 32
    sender = AeadChannelDirection(key, CHANNEL_MEDIA, DIR_H2C)
    receiver = AeadChannelDirection(key, CHANNEL_MEDIA, DIR_H2C)
    bad_plaintext = FrameHeader(frame_type=FrameType.VIDEO_FRAME, payload_length=10).pack() + (b"\xDD" * 50)
    ct = sender.cipher.encrypt(b"\x00\x00\x00\x00" + struct.pack(">Q", 1), bad_plaintext, sender.aad)
    wire = bytes([ENVELOPE_AEAD]) + struct.pack(">Q", 1) + ct
    with pytest.raises(ProtocolError, match="PayloadLength mismatch"):
        receiver.open(wire)


@register_test(
    "T2-F01-04",
    2,
    [1],
    "Unknown FrameType rejected in Mode A and isolated in dispatcher",
    "Mode A rejects unknown FrameType 0xFF/0x00; Mode B dispatcher ignores 0x7E without session drop",
    requires_live=False,
    tags=["proto", "header", "negative"],
)
def test_t2_f01_04_unknown_frame_type(ctx) -> None:
    for bad_ft in (0x00, 0x7E, 0xFF):
        with pytest.raises(ProtocolError):
            encode_mode_a(bad_ft, b"\x01\x02")
        bad_raw = bytes([ENVELOPE_CLEARTEXT]) + FrameHeader(frame_type=bad_ft, payload_length=2).pack() + b"\x01\x02"
        with pytest.raises(ProtocolError):
            decode_mode_a(bad_raw)

    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        async def _check() -> None:
            client, *_ = await pair_and_auth(relay, host, with_media=False)
            try:
                await client.send_control_frame(0x7E, b"\xDE\xAD\xBE\xEF", seq_id=1)
                await client.send_control_frame(
                    FrameType.PING_PONG, encode_ping_pong(999), flags=FLAG_PING, seq_id=2
                )
                _, hdr, body = await recv_matching_control(
                    client,
                    FrameType.PING_PONG,
                    predicate=lambda _h, b: decode_ping_pong(b) == 999,
                    timeout_s=3.0,
                )
                assert hdr.frame_type == FrameType.PING_PONG
                assert decode_ping_pong(body) == 999
            finally:
                await client.close()

        run_async(_check())


@register_test(
    "T2-F01-05",
    2,
    [1],
    "Corrupt outer envelope byte and non-zero Reserved bytes",
    "Rejects outer envelope != 0x00 in Mode A and verifies Reserved bytes handling in 20B header",
    requires_live=False,
    tags=["proto", "header", "boundary"],
)
def test_t2_f01_05_corrupt_envelope_and_reserved(ctx) -> None:
    valid_hdr = FrameHeader(frame_type=FrameType.AUTH_CONFIRM, reserved=0, payload_length=32).pack()
    for bad_env in (0x01, 0x02, 0xFF):
        with pytest.raises(ProtocolError, match="Expected Mode A"):
            decode_mode_a(bytes([bad_env]) + valid_hdr + (b"\x00" * 32))

    # Non-zero reserved bytes (0xBEEF) in raw 20B header: record unpack behavior and verify encoder zeroes reserved
    nonzero_hdr_bytes = struct.pack(">BBHIQI", FrameType.PING_PONG, 0, 0xBEEF, 7, 1000, 8)
    unpacked = FrameHeader.unpack(nonzero_hdr_bytes)
    assert unpacked.reserved == 0xBEEF
    encoded_mode_a = encode_mode_a(FrameType.AUTH_CONFIRM, b"\x55" * 32)
    assert encoded_mode_a[3:5] == b"\x00\x00"


# ===========================================================================
# F02: Relay Handshake Codec (T2-F02-01 .. T2-F02-05)
# ===========================================================================

@register_test(
    "T2-F02-01",
    2,
    [2],
    "RP and RR bad magic bytes rejected",
    "decode_relay_register, decode_relay_reply, and probe-rs reject non-RP/non-RR magic",
    requires_live=False,
    tags=["proto", "relay", "negative"],
)
def test_t2_f02_01_bad_magic(ctx) -> None:
    valid_rp = encode_relay_register(ROLE_CLIENT, CHANNEL_CONTROL, RelayRegisterPayload("room1", "tok1", 1))
    bad_rp = b"XX" + valid_rp[2:]
    with pytest.raises(ProtocolError, match="magic"):
        decode_relay_register(bad_rp)
    with pytest.raises(RuntimeError):
        ctx.relay.run_probe_rs(["postcard-roundtrip", "--decode-rp-hex", bad_rp.hex()], timeout_s=10.0)

    valid_rr = encode_relay_reply(RelayStatus.PEER_PAIRED, "ok")
    bad_rr = b"RX" + valid_rr[2:]
    with pytest.raises(ProtocolError, match="magic"):
        decode_relay_reply(bad_rr)


@register_test(
    "T2-F02-02",
    2,
    [2],
    "RP and RR unsupported protocol version rejected",
    "RP and RR reject version bytes 0x00, 0x02, and 0xFF",
    requires_live=False,
    tags=["proto", "relay", "negative"],
)
def test_t2_f02_02_bad_version(ctx) -> None:
    valid_rp = encode_relay_register(ROLE_HOST, CHANNEL_CONTROL, RelayRegisterPayload("room1", "tok1", 0))
    valid_rr = encode_relay_reply(RelayStatus.REGISTERED_WAITING, "wait")
    for ver in (0x00, 0x02, 0xFF):
        bad_rp = RP_MAGIC + bytes([ver]) + valid_rp[3:]
        with pytest.raises(ProtocolError, match="version"):
            decode_relay_register(bad_rp)
        with pytest.raises(RuntimeError):
            ctx.relay.run_probe_rs(["postcard-roundtrip", "--decode-rp-hex", bad_rp.hex()], timeout_s=10.0)
        bad_rr = RR_MAGIC + bytes([ver]) + valid_rr[3:]
        with pytest.raises(ProtocolError, match="version"):
            decode_relay_reply(bad_rr)


@register_test(
    "T2-F02-03",
    2,
    [2],
    "RP invalid Role byte rejected",
    "RP encoder, decoder, and probe-rs reject Role > 1 (2, 255)",
    requires_live=False,
    tags=["proto", "relay", "negative"],
)
def test_t2_f02_03_invalid_role(ctx) -> None:
    payload = RelayRegisterPayload("room1", "tok1", 1)
    valid_rp = encode_relay_register(ROLE_CLIENT, CHANNEL_CONTROL, payload)
    for bad_role in (2, 255):
        with pytest.raises(ProtocolError, match="role"):
            encode_relay_register(bad_role, CHANNEL_CONTROL, payload)
        bad_rp = valid_rp[:3] + bytes([bad_role]) + valid_rp[4:]
        with pytest.raises(ProtocolError, match="role"):
            decode_relay_register(bad_rp)
        with pytest.raises(RuntimeError):
            ctx.relay.run_probe_rs(["postcard-roundtrip", "--decode-rp-hex", bad_rp.hex()], timeout_s=10.0)


@register_test(
    "T2-F02-04",
    2,
    [2],
    "RP invalid Channel and RR unknown Status rejected",
    "RP rejects Channel > 1 and RR rejects unknown Status 0x06/0xFF",
    requires_live=False,
    tags=["proto", "relay", "negative"],
)
def test_t2_f02_04_invalid_channel_and_status(ctx) -> None:
    payload = RelayRegisterPayload("room1", "tok1", 1)
    valid_rp = encode_relay_register(ROLE_CLIENT, CHANNEL_MEDIA, payload)
    for bad_ch in (2, 255):
        with pytest.raises(ProtocolError, match="channel"):
            encode_relay_register(ROLE_CLIENT, bad_ch, payload)
        bad_rp = valid_rp[:4] + bytes([bad_ch]) + valid_rp[5:]
        with pytest.raises(ProtocolError, match="channel"):
            decode_relay_register(bad_rp)
        with pytest.raises(RuntimeError):
            ctx.relay.run_probe_rs(["postcard-roundtrip", "--decode-rp-hex", bad_rp.hex()], timeout_s=10.0)

    for bad_st in (0x06, 0xFF):
        bad_rr = RR_MAGIC + bytes([PROTO_VERSION, bad_st]) + b"\x00\x00"
        with pytest.raises(ProtocolError, match="status"):
            decode_relay_reply(bad_rr)


@register_test(
    "T2-F02-05",
    2,
    [2],
    "RP/RR truncated Postcard body, PayloadLen mismatch, and invalid UTF-8 rejected",
    "Rejects truncated RP/RR headers, trailing garbage in Postcard body, varint overflow, and bad UTF-8",
    requires_live=False,
    tags=["proto", "relay", "negative"],
)
def test_t2_f02_05_truncated_postcard_and_utf8(ctx) -> None:
    with pytest.raises(ProtocolError, match="short"):
        decode_relay_register(b"RP\x01\x00\x00\x00")
    with pytest.raises(ProtocolError, match="short"):
        decode_relay_reply(b"RR\x01\x00\x00")

    payload = RelayRegisterPayload("room1", "tok1", 5)
    body_plus_garbage = payload.to_postcard() + b"\xDE\xAD"
    rp_trail = RP_MAGIC + bytes([PROTO_VERSION, ROLE_CLIENT, CHANNEL_CONTROL]) + struct.pack(">H", len(body_plus_garbage)) + body_plus_garbage
    with pytest.raises(ProtocolError, match="trailing"):
        decode_relay_register(rp_trail)
    with pytest.raises(RuntimeError):
        ctx.relay.run_probe_rs(["postcard-roundtrip", "--decode-rp-hex", rp_trail.hex()], timeout_s=10.0)

    # PayloadLen mismatch (header says +5 more bytes)
    valid_rp = encode_relay_register(ROLE_CLIENT, CHANNEL_CONTROL, payload)
    with pytest.raises(ProtocolError, match="mismatch"):
        decode_relay_register(valid_rp[:-1])

    # Varint overflow (> 64 bits)
    with pytest.raises(ProtocolError):
        encode_varint(1 << 64)
    with pytest.raises(ProtocolError, match="overflow"):
        decode_varint(b"\x80" * 9 + b"\x02")

    # Invalid UTF-8 in RR reason
    bad_utf8 = b"\xff\xfe\xfd"
    bad_rr = RR_MAGIC + bytes([PROTO_VERSION, RelayStatus.AUTH_REJECTED]) + struct.pack(">H", len(bad_utf8)) + bad_utf8
    with pytest.raises(ProtocolError, match="UTF-8"):
        decode_relay_reply(bad_rr)


# ===========================================================================
# F03: Media Payload Codecs (T2-F03-01 .. T2-F03-05)
# ===========================================================================

@register_test(
    "T2-F03-01",
    2,
    [3],
    "VIDEO_FRAME empty NAL payload rejected",
    "encode_video_frame(b'') and decode_video_frame(b'') raise ProtocolError",
    requires_live=False,
    tags=["proto", "media", "negative"],
)
def test_t2_f03_01_empty_video_frame(ctx) -> None:
    with pytest.raises(ProtocolError, match="empty"):
        encode_video_frame(b"")
    with pytest.raises(ProtocolError, match="empty"):
        decode_video_frame(b"")


@register_test(
    "T2-F03-02",
    2,
    [3],
    "VIDEO_CONFIG malformed extradata varint or trailing bytes rejected",
    "Truncated extradata or trailing garbage bytes beyond extradata raise ProtocolError",
    requires_live=False,
    tags=["proto", "media", "negative"],
)
def test_t2_f03_02_malformed_video_config_extradata(ctx) -> None:
    valid = encode_video_config(1, 1920, 1080, 60, SYNTHETIC_SPS_PPS)
    with pytest.raises(ProtocolError, match="truncated"):
        decode_video_config(valid[:-2])
    with pytest.raises(ProtocolError, match="trailing"):
        decode_video_config(valid + b"\x99")


@register_test(
    "T2-F03-03",
    2,
    [3],
    "VIDEO_CONFIG zero width, height, or fps rejected",
    "Both encode_video_config and decode_video_config reject 0 width, height, or fps",
    requires_live=False,
    tags=["proto", "media", "boundary"],
)
def test_t2_f03_03_zero_dims_or_fps(ctx) -> None:
    for args in ((0, 0, 1080, 60), (0, 1920, 0, 60), (0, 1920, 1080, 0)):
        with pytest.raises(ProtocolError):
            encode_video_config(*args, SYNTHETIC_SPS_PPS)
        raw = (
            bytes([args[0]])
            + encode_varint_u16(args[1], "width")
            + encode_varint_u16(args[2], "height")
            + encode_varint_u16(args[3], "fps")
            + encode_postcard_bytes(SYNTHETIC_SPS_PPS)
        )
        with pytest.raises(ProtocolError):
            decode_video_config(raw)


@register_test(
    "T2-F03-04",
    2,
    [3],
    "VIDEO_CONFIG truncated and unsupported codec_id rejected",
    "Truncated VIDEO_CONFIG raises ProtocolError; unsupported codec_id 0xFE rejected by media boundary",
    requires_live=False,
    tags=["proto", "media", "negative"],
)
def test_t2_f03_04_truncated_and_unsupported_codec(ctx) -> None:
    with pytest.raises(ProtocolError):
        decode_video_config(b"\x00\x80")
    with pytest.raises(ProtocolError):
        VideoConfigValidator.validate(b"\x00\x80")

    unsupported = b"\xfe" + encode_video_config(0, 1920, 1080, 60, SYNTHETIC_SPS_PPS)[1:]
    with pytest.raises(ProtocolError):
        VideoConfigValidator.validate(unsupported)
    with pytest.raises(ProtocolError):
        AndroidDecoderGuard().on_video_config(unsupported)

    # Valid H.264 codec_id=0 passes validator cleanly
    ok = VideoConfigValidator.validate(encode_video_config(0, 1920, 1080, 60, SYNTHETIC_SPS_PPS))
    assert ok["codec_id"] == 0


@register_test(
    "T2-F03-05",
    2,
    [3],
    "AUDIO_CONFIG invalid rate/channels/length and empty AUDIO_FRAME rejected",
    "Rejects AUDIO_CONFIG with sample_rate=0, channels=0, malformed Postcard, and empty AUDIO_FRAME",
    requires_live=False,
    tags=["proto", "media", "negative"],
)
def test_t2_f03_05_invalid_audio_codecs(ctx) -> None:
    with pytest.raises(ProtocolError):
        encode_audio_config(0, 2, 0)
    with pytest.raises(ProtocolError):
        encode_audio_config(48000, 0, 0)
    with pytest.raises(ProtocolError):
        decode_audio_config(b"\x00\x80")
    with pytest.raises(ProtocolError):
        decode_audio_config(encode_audio_config(48000, 2, 0) + b"\x00")
    with pytest.raises(ProtocolError):
        decode_audio_config(encode_varint(0) + b"\x02\x00")
    with pytest.raises(ProtocolError, match="empty"):
        encode_audio_frame(b"")
    with pytest.raises(ProtocolError, match="empty"):
        decode_audio_frame(b"")


# ===========================================================================
# F04: Control Payload Codecs (T2-F04-01 .. T2-F04-05)
# ===========================================================================

@register_test(
    "T2-F04-01",
    2,
    [4],
    "DISPLAY_CONFIG zero/wrong-length and out-of-range FPS/resolution rejected",
    "Rejects 0 dims/fps, malformed Postcard, and checks out-of-range FPS > 240 / extreme resolution",
    requires_live=False,
    tags=["proto", "control", "boundary"],
)
def test_t2_f04_01_display_config_bounds(ctx) -> None:
    for w, h, fps in ((0, 1080, 60), (1920, 0, 60), (1920, 1080, 0)):
        with pytest.raises(ProtocolError):
            encode_display_config(w, h, fps, False, False)
        raw_bad = (
            encode_varint_u16(w, "w")
            + encode_varint_u16(h, "h")
            + encode_varint_u16(fps, "fps")
            + b"\x00\x00"
        )
        with pytest.raises(ProtocolError):
            decode_display_config(raw_bad)
    for bad_len in (b"", b"\x80\x0f\x80", encode_display_config(1920, 1080, 60, False, False) + b"\x00"):
        with pytest.raises(ProtocolError):
            decode_display_config(bad_len)

    # Out-of-range FPS (>240), undersized (<320x240), and extreme resolution (>16384) rejected by DisplayConfigValidator
    for w, h, fps in ((1920, 1080, 255), (32768, 32768, 60), (160, 120, 60)):
        with pytest.raises(ProtocolError, match="Unsupported DISPLAY_CONFIG"):
            DisplayConfigValidator.validate(encode_display_config(w, h, fps, False, False))

    ok = DisplayConfigValidator.validate(encode_display_config(1920, 1080, 60, False, False))
    assert ok["target_width"] == 1920 and ok["fps"] == 60


@register_test(
    "T2-F04-02",
    2,
    [4],
    "QUALITY_CONFIG invalid bitrate bounds and wrong length rejected",
    "Rejects min_bitrate=0, min_bitrate > max_bitrate, and length != 9",
    requires_live=False,
    tags=["proto", "control", "negative"],
)
def test_t2_f04_02_quality_config_bounds(ctx) -> None:
    with pytest.raises(ProtocolError):
        encode_quality_config(10000, 0, 0)
    with pytest.raises(ProtocolError):
        encode_quality_config(3000, 5000, 0)
    with pytest.raises(ProtocolError):
        decode_quality_config(encode_varint(3000) + encode_varint(5000) + b"\x00")
    with pytest.raises(ProtocolError):
        decode_quality_config(encode_varint(3000) + encode_varint(0) + b"\x00")
    for bad in (b"\x00\x80", encode_quality_config(10000, 1000, 0) + b"\x00"):
        with pytest.raises(ProtocolError):
            decode_quality_config(bad)


@register_test(
    "T2-F04-03",
    2,
    [4],
    "MEDIA_ACK truncated or oversized payload rejected",
    "decode_media_ack rejects truncated and trailing-byte payloads",
    requires_live=False,
    tags=["proto", "control", "negative"],
)
def test_t2_f04_03_media_ack_invalid_length(ctx) -> None:
    for raw in (b"", b"\x80", b"\x00\x00", b"\x00" * 4):
        with pytest.raises(ProtocolError):
            decode_media_ack(raw)


@register_test(
    "T2-F04-04",
    2,
    [4],
    "REQUEST_IDR invalid payload rejected",
    "decode_request_idr rejects 0B, trailing bytes, and invalid reason",
    requires_live=False,
    tags=["proto", "control", "negative"],
)
def test_t2_f04_04_request_idr_invalid_length(ctx) -> None:
    for raw in (b"", b"\x01\x01", b"\x05"):
        with pytest.raises(ProtocolError):
            decode_request_idr(raw)
    with pytest.raises(ProtocolError):
        encode_request_idr(5)


@register_test(
    "T2-F04-05",
    2,
    [4],
    "PING_PONG invalid length and mismatched flag rejected",
    "decode_ping_pong rejects empty/truncated/trailing payloads; client sending FLAG_PONG receives no echo",
    requires_live=False,
    tags=["proto", "control", "negative"],
)
def test_t2_f04_05_ping_pong_invalid_length_and_flag(ctx) -> None:
    for raw in (b"", b"\x80", encode_ping_pong(1) + b"\x00"):
        with pytest.raises(ProtocolError):
            decode_ping_pong(raw)

    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        async def _check() -> None:
            client, *_ = await pair_and_auth(relay, host, with_media=False)
            try:
                # Sending a PONG (flag=1) to server should NOT trigger a PONG reply
                await client.send_control_frame(
                    FrameType.PING_PONG, encode_ping_pong(12345), flags=FLAG_PONG, seq_id=1
                )
                deadline = asyncio.get_running_loop().time() + 0.25
                while asyncio.get_running_loop().time() < deadline:
                    rem = max(0.01, deadline - asyncio.get_running_loop().time())
                    try:
                        _, hdr, body = await asyncio.wait_for(client.recv_control_frame(), timeout=rem)
                    except (asyncio.TimeoutError, TimeoutError):
                        break
                    if hdr.frame_type == FrameType.PING_PONG and (hdr.flags & FLAG_PONG):
                        assert decode_ping_pong(body) != 12345, "Server echoed unsolicited FLAG_PONG"
            finally:
                await client.close()

        run_async(_check())


# ===========================================================================
# F05: Input & Sync Payloads (T2-F05-01 .. T2-F05-05)
# ===========================================================================

@register_test(
    "T2-F05-01",
    2,
    [5],
    "TOUCH_EVENT count=0, count>10, and truncated length rejected",
    "Rejects 0 points, 11 points, out-of-range coords, and truncated touch point buffers",
    requires_live=False,
    tags=["proto", "input", "negative"],
)
def test_t2_f05_01_touch_event_bounds(ctx) -> None:
    with pytest.raises(ProtocolError, match="1..10"):
        encode_touch_event([])
    pts11 = [TouchPoint(i, 1, 100, 100) for i in range(11)]
    with pytest.raises(ProtocolError, match="1..10"):
        encode_touch_event(pts11)
    with pytest.raises(ProtocolError):
        encode_touch_event([TouchPoint(0, 1, 65536, 100)])

    with pytest.raises(ProtocolError, match="empty"):
        decode_touch_event(b"")
    with pytest.raises(ProtocolError, match="invalid point count"):
        decode_touch_event(b"\x00")
    with pytest.raises(ProtocolError, match="invalid point count"):
        decode_touch_event(bytes([11]) + (b"\x00" * (11 * 9)))
    valid_2 = encode_touch_event([TouchPoint(0, 1, 10, 20), TouchPoint(1, 2, 30, 40)])
    with pytest.raises(ProtocolError):
        decode_touch_event(valid_2[:-1])


@register_test(
    "T2-F05-02",
    2,
    [5],
    "UNICODE_TEXT and CLIPBOARD_SYNC invalid UTF-8 and trailing bytes rejected",
    "Invalid UTF-8 bytes and trailing bytes after Postcard string raise ProtocolError",
    requires_live=False,
    tags=["proto", "input", "negative"],
)
def test_t2_f05_02_invalid_utf8_and_trailing(ctx) -> None:
    bad_str = encode_postcard_bytes(b"\xff\xfe\xfd")
    with pytest.raises(ProtocolError, match="UTF-8"):
        decode_unicode_text(bad_str)
    with pytest.raises(ProtocolError, match="trailing"):
        decode_unicode_text(encode_unicode_text("ok") + b"\x00")

    bad_clip = encode_varint(123) + bad_str
    with pytest.raises(ProtocolError, match="UTF-8"):
        decode_clipboard_sync(bad_clip)
    with pytest.raises(ProtocolError, match="trailing"):
        decode_clipboard_sync(encode_clipboard_sync(123, "ok") + b"\x01")


@register_test(
    "T2-F05-03",
    2,
    [5],
    "CURSOR_IMAGE mismatched RGBA size, zero dims, and OOB hotspot rejected",
    "Both encode_cursor_image and decode_cursor_image reject RGBA mismatch, 0x0 dims, and hotspot >= dim",
    requires_live=False,
    tags=["proto", "input", "negative"],
)
def test_t2_f05_03_cursor_image_validation(ctx) -> None:
    with pytest.raises(ProtocolError, match="rgba size"):
        encode_cursor_image(1, 2, 2, 0, 0, b"\xff" * 12)
    with pytest.raises(ProtocolError, match="rgba size"):
        encode_cursor_image(1, 0, 2, 0, 0, b"")
    with pytest.raises(ProtocolError, match="hotspot"):
        encode_cursor_image(1, 2, 2, 2, 0, b"\xff" * 16)
    with pytest.raises(ProtocolError, match="hotspot"):
        encode_cursor_image(1, 2, 2, 0, 2, b"\xff" * 16)

    raw_bad_rgba = (
        encode_varint(1)
        + encode_varint_u16(2, "w")
        + encode_varint_u16(2, "h")
        + encode_varint_u16(0, "hx")
        + encode_varint_u16(0, "hy")
        + encode_postcard_bytes(b"\xff" * 8)
    )
    with pytest.raises(ProtocolError):
        decode_cursor_image(raw_bad_rgba)
    raw_oob_hs = (
        encode_varint(1)
        + encode_varint_u16(2, "w")
        + encode_varint_u16(2, "h")
        + encode_varint_u16(2, "hx")
        + encode_varint_u16(1, "hy")
        + encode_postcard_bytes(b"\xff" * 16)
    )
    with pytest.raises(ProtocolError, match="hotspot"):
        decode_cursor_image(raw_oob_hs)
    with pytest.raises(ProtocolError, match="trailing"):
        decode_cursor_image(encode_cursor_image(1, 2, 2, 1, 1, b"\xff" * 16) + b"\x00")


@register_test(
    "T2-F05-04",
    2,
    [5],
    "KEY_EVENT and MOUSE_BUTTON invalid length/value rejected",
    "Rejects truncated KEY_EVENT, pressed=2, MOUSE_BUTTON > 4, and wrong lengths",
    requires_live=False,
    tags=["proto", "input", "negative"],
)
def test_t2_f05_04_key_and_mouse_button_invalid(ctx) -> None:
    with pytest.raises(ProtocolError):
        decode_key_event(b"\x1e\x41\x01")
    with pytest.raises(ProtocolError):
        decode_key_event(encode_varint_u16(0x1E, "s") + encode_varint_u16(0x41, "k") + b"\x02\x00")
    with pytest.raises(ProtocolError, match="button"):
        encode_mouse_button(5, True)
    with pytest.raises(ProtocolError):
        decode_mouse_button(bytes([5, 1]))
    with pytest.raises(ProtocolError):
        decode_mouse_button(bytes([0, 2]))
    with pytest.raises(ProtocolError):
        decode_mouse_button(b"\x00")


@register_test(
    "T2-F05-05",
    2,
    [5],
    "Empty/malformed MOUSE_MOVE_REL, OOB MOUSE_MOVE_ABS, and CURSOR_STATE rejected",
    "Rejects empty/trailing MOUSE_MOVE_REL, ABS >= 65536, and invalid CURSOR_STATE/WHEEL",
    requires_live=False,
    tags=["proto", "input", "negative"],
)
def test_t2_f05_05_mouse_move_and_cursor_state_invalid(ctx) -> None:
    with pytest.raises(ProtocolError):
        decode_mouse_move_rel(b"")
    with pytest.raises(ProtocolError):
        decode_mouse_move_rel(b"\x00\x01\x00\x02")
    with pytest.raises(ProtocolError):
        encode_mouse_move_abs(65536, 0)
    with pytest.raises(ProtocolError):
        decode_mouse_move_abs(b"\x00\x80")
    with pytest.raises(ProtocolError):
        decode_mouse_wheel(b"\x00\x80")
    with pytest.raises(ProtocolError):
        decode_cursor_state(b"\x01\x80")
    with pytest.raises(ProtocolError):
        decode_cursor_state(
            encode_postcard_bool(True)[:-1]
            + b"\x02"
            + encode_varint_u16(10, "x")
            + encode_varint_u16(10, "y")
            + encode_varint(1)
        )


# ===========================================================================
# F06: Ephemeral Key Exchange & HKDF (T2-F06-01 .. T2-F06-05)
# ===========================================================================

@register_test(
    "T2-F06-01",
    2,
    [6],
    "Untrusted device_id rejected with AUTH_REJECT",
    "Unpaired client sending AUTH_HELLO receives Mode A AUTH_REJECT(401) and closed socket",
    requires_live=False,
    tags=["crypto", "auth", "negative"],
)
def test_t2_f06_01_untrusted_device_id(ctx) -> None:
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        priv, pub = generate_ed25519_keypair()
        client = relay.make_wss_client(conn_id=31)

        async def _check() -> None:
            try:
                st, _ = await asyncio.wait_for(client.connect_control_paired(), timeout=5.0)
                assert st == RelayStatus.PEER_PAIRED
                with pytest.raises(CryptoError, match=r"AUTH_REJECT.*(UNKNOWN_DEVICE|0:)"):
                    await asyncio.wait_for(
                        client.perform_e2ee_auth(priv, pub, os.urandom(32)), timeout=5.0
                    )
                assert host.get_state()["active_sessions"] == 0
            finally:
                await client.close()

        run_async(_check())


@register_test(
    "T2-F06-02",
    2,
    [6],
    "Invalid Ed25519 sig_c or mismatched client_id_pub rejected",
    "Flipped bit in sig_c or wrong client_id_pub on trusted device_id triggers AUTH_REJECT(INVALID_SIGNATURE)",
    requires_live=False,
    tags=["crypto", "auth", "negative"],
)
def test_t2_f06_02_invalid_sig_c(ctx) -> None:
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        room_id = host.get_state()["room_id"]

        async def _check() -> None:
            priv, pub, dev_id, _ = await pair_device(relay, host, conn_id=10)
            c = relay.make_wss_client(room_id=room_id, conn_id=11)
            try:
                await asyncio.wait_for(c.connect_control_paired(), timeout=5.0)
                _, e_c_pub = generate_x25519_keypair()
                nonce_c = os.urandom(32)
                sig_msg = compute_auth_hello_transcript(e_c_pub, nonce_c, room_id)
                bad_sig = bytearray(ed25519_sign(priv, sig_msg))
                bad_sig[0] ^= 0x01
                hello = encode_auth_hello(dev_id, pub, e_c_pub, nonce_c, "H264", bytes(bad_sig))
                await c.ws_ctrl.send(encode_mode_a(FrameType.AUTH_HELLO, hello))
                raw = await asyncio.wait_for(c.ws_ctrl.recv(), timeout=5.0)
                hdr, body = decode_mode_a(bytes(raw), channel=CHANNEL_CONTROL)
                assert hdr.frame_type == FrameType.AUTH_REJECT
                code, reason = decode_auth_reject(body)
                assert code == AuthRejectCode.INVALID_SIGNATURE and "signature" in reason.lower()
            finally:
                await c.close()

        run_async(_check())


@register_test(
    "T2-F06-03",
    2,
    [6],
    "Wrong mac_h or wrong mac_c rejected",
    "Client rejects wrong mac_h with CryptoError; Host rejects wrong mac_c with AUTH_REJECT(401)",
    requires_live=False,
    tags=["crypto", "auth", "negative"],
)
def test_t2_f06_03_wrong_mac_h_and_mac_c(ctx) -> None:
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        room_id = host.get_state()["room_id"]

        async def _check() -> None:
            priv, pub, dev_id, trust = await pair_device(relay, host, conn_id=10)

            # 1. Client has wrong trust_secret -> mac_h verification fails
            c1 = relay.make_wss_client(room_id=room_id, conn_id=11)
            try:
                await asyncio.wait_for(c1.connect_control_paired(), timeout=5.0)
                wrong_trust = bytearray(trust)
                wrong_trust[0] ^= 0xFF
                with pytest.raises(CryptoError, match="mac_h"):
                    await asyncio.wait_for(
                        c1.perform_e2ee_auth(priv, pub, bytes(wrong_trust)), timeout=5.0
                    )
            finally:
                await c1.close()

            # 2. Client sends bogus mac_c in AUTH_CONFIRM -> Host sends AUTH_REJECT(401)
            c2 = relay.make_wss_client(room_id=room_id, conn_id=12)
            try:
                await asyncio.wait_for(c2.connect_control_paired(), timeout=5.0)
                _, e_c_pub = generate_x25519_keypair()
                nonce_c = os.urandom(32)
                sig_c = ed25519_sign(priv, compute_auth_hello_transcript(e_c_pub, nonce_c, room_id))
                await c2.ws_ctrl.send(
                    encode_mode_a(
                        FrameType.AUTH_HELLO,
                        encode_auth_hello(dev_id, pub, e_c_pub, nonce_c, "H264", sig_c),
                    )
                )
                raw_chal = await asyncio.wait_for(c2.ws_ctrl.recv(), timeout=5.0)
                hdr, _ = decode_mode_a(bytes(raw_chal), channel=CHANNEL_CONTROL)
                assert hdr.frame_type == FrameType.AUTH_CHALLENGE
                await c2.ws_ctrl.send(encode_mode_a(FrameType.AUTH_CONFIRM, encode_auth_confirm(b"\xAA" * 32)))
                raw_rej = await asyncio.wait_for(c2.ws_ctrl.recv(), timeout=5.0)
                rhdr, rbody = decode_mode_a(bytes(raw_rej), channel=CHANNEL_CONTROL)
                assert rhdr.frame_type == FrameType.AUTH_REJECT
                code, _ = decode_auth_reject(rbody)
                assert code == AuthRejectCode.INVALID_MAC
                assert host.get_state()["active_sessions"] == 0
            finally:
                await c2.close()

        run_async(_check())


@register_test(
    "T2-F06-04",
    2,
    [6],
    "MITM tampered E_c_pub or E_h_pub fails verification",
    "Modifying 1 byte of E_c_pub or E_h_pub invalidates sig_c/mac_h and prevents session establishment",
    requires_live=False,
    tags=["crypto", "auth", "mitm", "negative"],
)
def test_t2_f06_04_tampered_ephemeral_pubkeys(ctx) -> None:
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        room_id = host.get_state()["room_id"]
        host_id_pub = RelayPairingUri.from_uri(host.create_pairing()["pair_uri"]).host_id_pub

        async def _check() -> None:
            priv, pub, dev_id, trust = await pair_device(relay, host, conn_id=10)
            c = relay.make_wss_client(room_id=room_id, conn_id=11)
            try:
                await asyncio.wait_for(c.connect_control_paired(), timeout=5.0)
                _, e_c_pub = generate_x25519_keypair()
                nonce_c = os.urandom(32)
                sig_c = ed25519_sign(priv, compute_auth_hello_transcript(e_c_pub, nonce_c, room_id))

                # Tamper 1 byte of e_c_pub in transit -> Host rejects sig_c
                tampered_ec = bytearray(e_c_pub)
                tampered_ec[5] ^= 0x80
                await c.ws_ctrl.send(
                    encode_mode_a(
                        FrameType.AUTH_HELLO,
                        encode_auth_hello(dev_id, pub, bytes(tampered_ec), nonce_c, "H264", sig_c),
                    )
                )
                raw = await asyncio.wait_for(c.ws_ctrl.recv(), timeout=5.0)
                hdr, _ = decode_mode_a(bytes(raw), channel=CHANNEL_CONTROL)
                assert hdr.frame_type == FrameType.AUTH_REJECT
            finally:
                await c.close()

            # Also verify tampered e_h_pub breaks client mac_h verification
            c2 = relay.make_wss_client(room_id=room_id, conn_id=12)
            try:
                await asyncio.wait_for(c2.connect_control_paired(), timeout=5.0)
                e_c_priv2, e_c_pub2 = generate_x25519_keypair()
                nonce_c2 = os.urandom(32)
                sig_c2 = ed25519_sign(priv, compute_auth_hello_transcript(e_c_pub2, nonce_c2, room_id))
                await c2.ws_ctrl.send(
                    encode_mode_a(
                        FrameType.AUTH_HELLO,
                        encode_auth_hello(dev_id, pub, e_c_pub2, nonce_c2, "H264", sig_c2),
                    )
                )
                raw_chal = await asyncio.wait_for(c2.ws_ctrl.recv(), timeout=5.0)
                _, cbody = decode_mode_a(bytes(raw_chal), channel=CHANNEL_CONTROL)
                chal = decode_auth_challenge(cbody)
                tampered_eh = bytearray(chal["e_h_pub"])
                tampered_eh[0] ^= 0x01
                shared = x25519_shared_secret(e_c_priv2, bytes(tampered_eh))
                keys = derive_session_keys(shared, trust, nonce_c2, chal["nonce_h"])
                transcript = compute_full_transcript(
                    room_id, dev_id, pub, host_id_pub, e_c_pub2, nonce_c2, bytes(tampered_eh), chal["nonce_h"]
                )
                assert compute_challenge_mac(keys.master, transcript) != chal["mac_h"]
                assert host.get_state()["active_sessions"] == 0
            finally:
                await c2.close()

        run_async(_check())


@register_test(
    "T2-F06-05",
    2,
    [6],
    "Handshake timeout or wrong post-challenge frame cleans up cleanly",
    "Stalling after AUTH_CHALLENGE times out on server (5s) and closes socket without leaking session",
    requires_live=False,
    tags=["crypto", "auth", "timeout", "negative"],
)
def test_t2_f06_05_handshake_timeout(ctx) -> None:
    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        room_id = host.get_state()["room_id"]

        async def _check() -> None:
            priv, pub, dev_id, _ = await pair_device(relay, host, conn_id=10)
            c = relay.make_wss_client(room_id=room_id, conn_id=11)
            try:
                await asyncio.wait_for(c.connect_control_paired(), timeout=5.0)
                _, e_c_pub = generate_x25519_keypair()
                nonce_c = os.urandom(32)
                sig_c = ed25519_sign(priv, compute_auth_hello_transcript(e_c_pub, nonce_c, room_id))
                await c.ws_ctrl.send(
                    encode_mode_a(
                        FrameType.AUTH_HELLO,
                        encode_auth_hello(dev_id, pub, e_c_pub, nonce_c, "H264", sig_c),
                    )
                )
                raw_chal = await asyncio.wait_for(c.ws_ctrl.recv(), timeout=5.0)
                hdr, _ = decode_mode_a(bytes(raw_chal), channel=CHANNEL_CONTROL)
                assert hdr.frame_type == FrameType.AUTH_CHALLENGE
                # Stall without sending AUTH_CONFIRM -> server closes socket after 5s timeout
                closed = False
                deadline = asyncio.get_running_loop().time() + 7.5
                while asyncio.get_running_loop().time() < deadline:
                    rem = max(0.1, deadline - asyncio.get_running_loop().time())
                    try:
                        raw_msg = await asyncio.wait_for(c.ws_ctrl.recv(), timeout=rem)
                    except (
                        websockets.exceptions.ConnectionClosed,
                        ConnectionResetError,
                        BrokenPipeError,
                        EOFError,
                    ):
                        closed = True
                        break
                    if isinstance(raw_msg, (bytes, bytearray)) and bytes(raw_msg).startswith(RR_MAGIC):
                        st, _ = decode_relay_reply(bytes(raw_msg))
                        assert st in (RelayStatus.PEER_DISCONNECTED, RelayStatus.REPLACED_BY_NEW_SESSION)
                        continue
                    raise AssertionError(f"Unexpected frame after handshake timeout: {raw_msg!r}")
                assert closed is True, "Server did not close stalled handshake socket within 7.5s"
                assert host.get_state()["active_sessions"] == 0
            finally:
                await c.close()

        run_async(_check(), timeout_s=12.0)


# ===========================================================================
# F07: AEAD Framing & Replay Protection (T2-F07-01 .. T2-F07-05)
# ===========================================================================

@register_test(
    "T2-F07-01",
    2,
    [7],
    "Mode A disallowed for non-auth frames and post-auth",
    "Mode A rejects VIDEO_FRAME/MOUSE_MOVE_REL; post-auth Host rejects Mode A frames",
    requires_live=False,
    tags=["crypto", "aead", "negative"],
)
def test_t2_f07_01_mode_a_disallowed(ctx) -> None:
    for ft, payload, ch in (
        (FrameType.VIDEO_FRAME, SYNTHETIC_IDR_NAL, CHANNEL_MEDIA),
        (FrameType.MOUSE_MOVE_REL, b"\x00" * 8, CHANNEL_CONTROL),
        (FrameType.PING_PONG, encode_ping_pong(1), CHANNEL_CONTROL),
    ):
        with pytest.raises(ProtocolError):
            encode_mode_a(ft, payload, channel=ch)
        raw = bytes([ENVELOPE_CLEARTEXT]) + FrameHeader(ft, payload_length=len(payload)).pack() + payload
        with pytest.raises(ProtocolError):
            decode_mode_a(raw, channel=ch)

    with tier2_env(ctx, need_sim_net=False, via_sim_net=False) as (_mock, relay, host, _sim):
        async def _check() -> None:
            client, *_ = await pair_and_auth(relay, host, with_media=False)
            try:
                # Send Mode A AUTH_HELLO after session is already authenticated -> rejected/closed
                await client.ws_ctrl.send(encode_mode_a(FrameType.AUTH_HELLO, b"\x00" * 164))
                deadline = asyncio.get_running_loop().time() + 2.0
                while asyncio.get_running_loop().time() < deadline:
                    rem = max(0.05, deadline - asyncio.get_running_loop().time())
                    try:
                        raw_resp = await asyncio.wait_for(client.ws_ctrl.recv(), timeout=rem)
                    except TimeoutError as exc:
                        raise AssertionError(
                            "Server silently ignored post-auth Mode A AUTH_HELLO (timed out)"
                        ) from exc
                    except (
                        websockets.exceptions.ConnectionClosed,
                        ConnectionResetError,
                        BrokenPipeError,
                        EOFError,
                        ProtocolError,
                    ):
                        break
                    if isinstance(raw_resp, (bytes, bytearray)) and bytes(raw_resp).startswith(RR_MAGIC):
                        st, _ = decode_relay_reply(bytes(raw_resp))
                        if st in (RelayStatus.PEER_DISCONNECTED, RelayStatus.REPLACED_BY_NEW_SESSION):
                            break
                        continue
                    hdr, _ = decode_mode_a(bytes(raw_resp), channel=CHANNEL_CONTROL)
                    assert hdr.frame_type == FrameType.AUTH_REJECT
                    break
                await wait_host_state(host, lambda st: st["active_sessions"] == 0, timeout_s=2.0)
            finally:
                await client.close()

        run_async(_check())


@register_test(
    "T2-F07-02",
    2,
    [7],
    "1-bit ciphertext or Poly1305 tag tamper rejected without advancing watermark",
    "Tampering ciphertext/tag fails in Python and probe-rs and keeps max_seen_nonce unchanged",
    requires_live=False,
    tags=["crypto", "aead", "negative"],
)
def test_t2_f07_02_tamper_does_not_advance_watermark(ctx) -> None:
    key = os.urandom(32)
    tx = AeadChannelDirection(key, CHANNEL_CONTROL, DIR_C2H, start_nonce=1)
    rx = AeadChannelDirection(key, CHANNEL_CONTROL, DIR_C2H)

    w1 = tx.seal(FrameType.PING_PONG, encode_ping_pong(100), seq_id=1)
    assert rx.open(w1)[0] == 1
    assert rx.max_seen_nonce == 1

    w2 = tx.seal(FrameType.PING_PONG, encode_ping_pong(200), seq_id=2)
    # Flip 1 bit in tag (last byte) and 1 bit in ciphertext (middle byte)
    for idx in (-1, len(w2) // 2):
        tampered = bytearray(w2)
        tampered[idx] ^= 0x01
        with pytest.raises(CryptoError, match="AEAD tag"):
            rx.open(bytes(tampered))
        assert rx.max_seen_nonce == 1  # Watermark MUST NOT advance on failure!
        with pytest.raises(RuntimeError):
            ctx.relay.run_probe_rs(
                [
                    "aead-roundtrip",
                    "--key-hex",
                    key.hex(),
                    "--channel",
                    str(CHANNEL_CONTROL),
                    "--direction",
                    str(DIR_C2H),
                    "--open-wire-hex",
                    bytes(tampered).hex(),
                ],
                timeout_s=10.0,
            )

    # Untampered w2 with nonce=2 MUST still open cleanly
    n2, _, body2 = rx.open(w2)
    assert n2 == 2 and decode_ping_pong(body2) == 200
    assert rx.max_seen_nonce == 2


@register_test(
    "T2-F07-03",
    2,
    [7],
    "Wrong directional key or AAD rejected",
    "Decrypting H2C frame with C2H AAD or wrong channel AAD raises CryptoError in Python & probe-rs",
    requires_live=False,
    tags=["crypto", "aead", "negative"],
)
def test_t2_f07_03_wrong_direction_or_channel_aad(ctx) -> None:
    key = os.urandom(32)
    tx_h2c_ctrl = AeadChannelDirection(key, CHANNEL_CONTROL, DIR_H2C)
    wire = tx_h2c_ctrl.seal(FrameType.PING_PONG, encode_ping_pong(777), flags=FLAG_PONG, seq_id=1)

    rx_c2h_ctrl = AeadChannelDirection(key, CHANNEL_CONTROL, DIR_C2H)
    rx_h2c_media = AeadChannelDirection(key, CHANNEL_MEDIA, DIR_H2C)
    rx_wrong_key = AeadChannelDirection(os.urandom(32), CHANNEL_CONTROL, DIR_H2C)

    for bad_rx in (rx_c2h_ctrl, rx_h2c_media, rx_wrong_key):
        with pytest.raises(CryptoError, match="AEAD tag"):
            bad_rx.open(wire)

    with pytest.raises(RuntimeError):
        ctx.relay.run_probe_rs(
            [
                "aead-roundtrip",
                "--key-hex",
                key.hex(),
                "--channel",
                str(CHANNEL_CONTROL),
                "--direction",
                str(DIR_C2H),  # flipped direction
                "--open-wire-hex",
                wire.hex(),
            ],
            timeout_s=10.0,
        )


@register_test(
    "T2-F07-04",
    2,
    [7],
    "Duplicate nonce replay rejected",
    "Replaying an already-accepted Mode B frame with nonce == max_seen_nonce raises CryptoError",
    requires_live=False,
    tags=["crypto", "aead", "replay", "negative"],
)
def test_t2_f07_04_duplicate_nonce_replay(ctx) -> None:
    key = os.urandom(32)
    tx = AeadChannelDirection(key, CHANNEL_MEDIA, DIR_H2C)
    rx = AeadChannelDirection(key, CHANNEL_MEDIA, DIR_H2C)

    frame = tx.seal(FrameType.VIDEO_FRAME, SYNTHETIC_IDR_NAL, flags=FLAG_VIDEO_IDR, seq_id=1)
    assert rx.open(frame)[0] == 1
    with pytest.raises(CryptoError, match="Replay"):
        rx.open(frame)


@register_test(
    "T2-F07-05",
    2,
    [7],
    "Decreasing nonce and <45B Mode B record rejected",
    "Out-of-order decreasing nonce (1 -> 5 -> 3) and short (<45B) or non-0x01 records raise CryptoError",
    requires_live=False,
    tags=["crypto", "aead", "replay", "negative"],
)
def test_t2_f07_05_decreasing_nonce_and_short_record(ctx) -> None:
    key = os.urandom(32)
    tx = AeadChannelDirection(key, CHANNEL_CONTROL, DIR_C2H)
    rx = AeadChannelDirection(key, CHANNEL_CONTROL, DIR_C2H)

    w1 = tx.seal(FrameType.PING_PONG, encode_ping_pong(1), nonce_override=1)
    w5 = tx.seal(FrameType.PING_PONG, encode_ping_pong(5), nonce_override=5)
    w3 = tx.seal(FrameType.PING_PONG, encode_ping_pong(3), nonce_override=3)

    assert rx.open(w1)[0] == 1
    assert rx.open(w5)[0] == 5
    with pytest.raises(CryptoError, match="non-monotonic"):
        rx.open(w3)

    # Minimum Mode B length is 1 + 8 + 20 + 16 = 45 bytes
    for bad_len in (0, 1, 44):
        with pytest.raises(CryptoError, match="too short"):
            rx.open(b"\x01" * bad_len)
    with pytest.raises(CryptoError, match="Expected Mode B"):
        rx.open(b"\x00" + b"\x00" * 50)
