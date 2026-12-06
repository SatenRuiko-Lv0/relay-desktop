"""Opaque-box protocol, Postcard, AEAD ChaCha20-Poly1305, E2EE 2-RTT, TLS pinning, and FlowController codecs."""

from __future__ import annotations

import asyncio
import base64
import datetime as dt
import hashlib
import hmac
import ipaddress
import ssl
import struct
from dataclasses import dataclass
from enum import IntEnum
from typing import Any

import websockets
from cryptography import x509
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec, ed25519, x25519
from cryptography.hazmat.primitives.ciphers.aead import ChaCha20Poly1305
from cryptography.hazmat.primitives.kdf.hkdf import HKDF
from cryptography.x509.oid import NameOID

RP_MAGIC = b"RP"
RR_MAGIC = b"RR"
PROTO_VERSION = 0x01

ROLE_HOST = 0x00
ROLE_CLIENT = 0x01

CHANNEL_CONTROL = 0x00
CHANNEL_MEDIA = 0x01

# Canonical direction_u8 convention documented in TEST_INFRA.md
DIR_H2C = 0x00
DIR_C2H = 0x01

ENVELOPE_CLEARTEXT = 0x00  # Mode A
ENVELOPE_AEAD = 0x01       # Mode B

FLAG_VIDEO_IDR = 0x01
FLAG_PING = 0x00
FLAG_PONG = 0x01

HKDF_INFO_MASTER = b"rp-e2ee-v1"
HKDF_INFO_PAIR_TRUST = b"rp-pair-trust-v1"


class VideoCodec(IntEnum):
    H264 = 0
    HEVC = 1
    AV1 = 2


class AudioCodec(IntEnum):
    OPUS = 0


class IdrReason(IntEnum):
    NEW_SESSION = 0
    PACKET_LOSS = 1
    CLIENT_REQUEST = 2
    MODE_SWITCH = 3
    PERIODIC = 4


class AuthRejectCode(IntEnum):
    UNKNOWN_DEVICE = 0
    INVALID_SIGNATURE = 1
    DEVICE_REVOKED = 2
    INVALID_MAC = 3
    ROOM_MISMATCH = 4
    PROTOCOL_ERROR = 5
    RATE_LIMITED = 6


class MouseButton(IntEnum):
    LEFT = 0
    RIGHT = 1
    MIDDLE = 2
    X1 = 3
    X2 = 4


class TouchPhase(IntEnum):
    DOWN = 0
    MOVE = 1
    UP = 2
    CANCEL = 3


class ProtocolError(ValueError):
    """Raised on wire format, framing, or invariant violation."""


class CryptoError(ValueError):
    """Raised on AEAD authentication, signature, MAC, or replay violation."""


class RelayStatus(IntEnum):
    REGISTERED_WAITING = 0x00
    PEER_PAIRED = 0x01
    AUTH_REJECTED = 0x02
    MEDIA_BOUND = 0x03
    PEER_DISCONNECTED = 0x04
    REPLACED_BY_NEW_SESSION = 0x05


@dataclass(frozen=True)
class RelayReply:
    status: RelayStatus
    reason: str = ""


class RelayControlNotice(ProtocolError):
    """Raised when post-auth control channel receives an RR\\x01 relay status notice."""

    def __init__(self, reply: RelayReply | tuple[RelayStatus, str], reason: str | None = None) -> None:
        if isinstance(reply, RelayReply):
            self.reply = reply
        elif isinstance(reply, tuple):
            self.reply = RelayReply(status=reply[0], reason=reply[1])
        else:
            self.reply = RelayReply(status=RelayStatus(reply), reason=reason or "")
        self.status = self.reply.status
        self.reason = self.reply.reason
        super().__init__(
            f"Relay notice {self.reply.status.name} ({int(self.reply.status):#04x}): {self.reply.reason}"
        )


class FrameType(IntEnum):
    VIDEO_CONFIG = 0x01
    VIDEO_FRAME = 0x02
    AUDIO_CONFIG = 0x03
    AUDIO_FRAME = 0x04
    AUTH_HELLO = 0x08
    AUTH_CHALLENGE = 0x09
    AUTH_CONFIRM = 0x0A
    AUTH_REJECT = 0x0B
    PAIR_REQUEST = 0x0C
    PAIR_RESPONSE = 0x0D
    PING_PONG = 0x10
    MEDIA_ACK = 0x11
    REQUEST_IDR = 0x12
    LAN_CANDIDATES = 0x13
    LAN_PROBE = 0x14
    LAN_PROBE_ACK = 0x15
    MOUSE_MOVE_REL = 0x20
    MOUSE_MOVE_ABS = 0x21
    MOUSE_BUTTON = 0x22
    MOUSE_WHEEL = 0x23
    TOUCH_EVENT = 0x24
    KEY_EVENT = 0x25
    UNICODE_TEXT = 0x26
    CURSOR_STATE = 0x30
    CURSOR_IMAGE = 0x31
    CLIPBOARD_SYNC = 0x32
    DISPLAY_CONFIG = 0x40
    QUALITY_CONFIG = 0x41


MODE_A_CONTROL_FRAMES = frozenset(
    {
        FrameType.AUTH_HELLO,
        FrameType.AUTH_CHALLENGE,
        FrameType.AUTH_CONFIRM,
        FrameType.AUTH_REJECT,
        FrameType.PAIR_REQUEST,
        FrameType.PAIR_RESPONSE,
    }
)
MODE_A_LAN_FRAMES = frozenset({FrameType.LAN_PROBE, FrameType.LAN_PROBE_ACK})


# ---------------------------------------------------------------------------
# Postcard varint & primitive helpers
# ---------------------------------------------------------------------------

def encode_varint(value: int) -> bytes:
    if value < 0 or value >= (1 << 64):
        raise ProtocolError(f"varint must be in [0, 2^64), got {value}")
    out = bytearray()
    v = int(value)
    while v >= 0x80:
        out.append((v & 0x7F) | 0x80)
        v >>= 7
    out.append(v)
    return bytes(out)


def decode_varint(buf: bytes, offset: int = 0) -> tuple[int, int]:
    result = 0
    shift = 0
    pos = offset
    while pos < len(buf):
        byte = buf[pos]
        pos += 1
        if shift == 63 and byte > 0x01:
            raise ProtocolError("varint overflow (>64 bits)")
        result |= (byte & 0x7F) << shift
        if (byte & 0x80) == 0:
            if result >= (1 << 64):
                raise ProtocolError("varint overflow (>64 bits)")
            return result, pos
        shift += 7
        if shift > 63:
            raise ProtocolError("varint overflow (>64 bits)")
    raise ProtocolError("truncated varint")


def encode_postcard_str(value: str) -> bytes:
    raw = value.encode("utf-8")
    return encode_varint(len(raw)) + raw


def decode_postcard_str(buf: bytes, offset: int = 0) -> tuple[str, int]:
    length, pos = decode_varint(buf, offset)
    end = pos + length
    if end > len(buf):
        raise ProtocolError(f"truncated string: need {end}, have {len(buf)}")
    try:
        text = buf[pos:end].decode("utf-8")
    except UnicodeDecodeError as exc:
        raise ProtocolError(f"invalid UTF-8 string: {exc}") from exc
    return text, end


def encode_postcard_bytes(value: bytes) -> bytes:
    return encode_varint(len(value)) + value


def decode_postcard_bytes(buf: bytes, offset: int = 0) -> tuple[bytes, int]:
    length, pos = decode_varint(buf, offset)
    end = pos + length
    if end > len(buf):
        raise ProtocolError(f"truncated bytes: need {end}, have {len(buf)}")
    return buf[pos:end], end


def encode_postcard_bool(value: bool) -> bytes:
    return b"\x01" if value else b"\x00"


def decode_postcard_bool(buf: bytes, offset: int = 0) -> tuple[bool, int]:
    if offset >= len(buf):
        raise ProtocolError("truncated bool")
    b = buf[offset]
    if b not in (0, 1):
        raise ProtocolError(f"invalid bool byte: {b}")
    return (b == 1), offset + 1


def encode_u8(value: int, field: str = "u8") -> bytes:
    if not (0 <= value <= 0xFF):
        raise ProtocolError(f"{field} out of u8 range: {value}")
    return bytes([value])


def decode_u8(buf: bytes, offset: int = 0, field: str = "u8") -> tuple[int, int]:
    if offset >= len(buf):
        raise ProtocolError(f"truncated {field}")
    return buf[offset], offset + 1


def encode_varint_u16(value: int, field: str = "u16") -> bytes:
    if not (0 <= value <= 0xFFFF):
        raise ProtocolError(f"{field} out of u16 range: {value}")
    return encode_varint(value)


def decode_varint_u16(buf: bytes, offset: int = 0, field: str = "u16") -> tuple[int, int]:
    val, pos = decode_varint(buf, offset)
    if val > 0xFFFF:
        raise ProtocolError(f"{field} overflow (>u16): {val}")
    return val, pos


def encode_varint_u32(value: int, field: str = "u32") -> bytes:
    if not (0 <= value <= 0xFFFFFFFF):
        raise ProtocolError(f"{field} out of u32 range: {value}")
    return encode_varint(value)


def decode_varint_u32(buf: bytes, offset: int = 0, field: str = "u32") -> tuple[int, int]:
    val, pos = decode_varint(buf, offset)
    if val > 0xFFFFFFFF:
        raise ProtocolError(f"{field} overflow (>u32): {val}")
    return val, pos


def encode_zigzag_i16(value: int, field: str = "i16") -> bytes:
    if not (-32768 <= value <= 32767):
        raise ProtocolError(f"{field} out of i16 range: {value}")
    v = value & 0xFFFF
    if value < 0:
        zz = ((value << 1) ^ -1) & 0xFFFF
    else:
        zz = (v << 1) & 0xFFFF
    return encode_varint(zz)


def decode_zigzag_i16(buf: bytes, offset: int = 0, field: str = "i16") -> tuple[int, int]:
    zz, pos = decode_varint(buf, offset)
    if zz > 0xFFFF:
        raise ProtocolError(f"{field} zigzag overflow (>i16): {zz}")
    val = (zz >> 1) ^ -(zz & 1)
    if not (-32768 <= val <= 32767):
        raise ProtocolError(f"{field} out of i16 range: {val}")
    return val, pos


def encode_zigzag_i32(value: int, field: str = "i32") -> bytes:
    if not (-2147483648 <= value <= 2147483647):
        raise ProtocolError(f"{field} out of i32 range: {value}")
    if value < 0:
        zz = ((-value) << 1) - 1
    else:
        zz = value << 1
    return encode_varint(zz)


def decode_zigzag_i32(buf: bytes, offset: int = 0, field: str = "i32") -> tuple[int, int]:
    zz, pos = decode_varint(buf, offset)
    if zz > 0xFFFFFFFF:
        raise ProtocolError(f"{field} zigzag overflow (>i32): {zz}")
    val = (zz >> 1) ^ -(zz & 1)
    if not (-2147483648 <= val <= 2147483647):
        raise ProtocolError(f"{field} out of i32 range: {val}")
    return val, pos


def _b64url_encode(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode("ascii")


def _b64url_decode(text: str) -> bytes:
    pad = "=" * ((4 - (len(text) % 4)) % 4)
    try:
        return base64.urlsafe_b64decode(text + pad)
    except Exception as exc:
        raise ProtocolError(f"invalid base64url: {exc}") from exc


# ---------------------------------------------------------------------------
# Relay Register / Reply & Config / Pairing URIs
# ---------------------------------------------------------------------------

@dataclass(frozen=True)
class RelayRegisterPayload:
    room_id: str
    relay_token: str
    conn_id: int

    def to_postcard(self) -> bytes:
        return (
            encode_postcard_str(self.room_id)
            + encode_postcard_str(self.relay_token)
            + encode_varint(self.conn_id)
        )

    @classmethod
    def from_postcard(cls, buf: bytes, offset: int = 0) -> tuple[RelayRegisterPayload, int]:
        room_id, pos = decode_postcard_str(buf, offset)
        relay_token, pos = decode_postcard_str(buf, pos)
        conn_id, pos = decode_varint(buf, pos)
        return cls(room_id=room_id, relay_token=relay_token, conn_id=conn_id), pos


@dataclass(frozen=True)
class RelayEndpointConfig:
    wss_url: str
    quic_addr: str | None
    relay_token: str
    tls_sha256: bytes | None = None
    allow_insecure_local: bool = False

    def to_postcard(self) -> bytes:
        out = bytearray()
        out += encode_postcard_str(self.wss_url)
        if self.quic_addr is None:
            out.append(0x00)
        else:
            out.append(0x01)
            out += encode_postcard_str(self.quic_addr)
        out += encode_postcard_str(self.relay_token)
        if self.tls_sha256 is None:
            out.append(0x00)
        else:
            if len(self.tls_sha256) != 32:
                raise ProtocolError("tls_sha256 must be 32 bytes")
            out.append(0x01)
            out += self.tls_sha256
        out += encode_postcard_bool(self.allow_insecure_local)
        return bytes(out)

    @classmethod
    def from_postcard(cls, buf: bytes, offset: int = 0) -> tuple[RelayEndpointConfig, int]:
        wss_url, pos = decode_postcard_str(buf, offset)
        if pos >= len(buf):
            raise ProtocolError("truncated quic_addr option")
        has_quic = buf[pos]
        pos += 1
        if has_quic == 0:
            quic_addr = None
        elif has_quic == 1:
            quic_addr, pos = decode_postcard_str(buf, pos)
        else:
            raise ProtocolError(f"invalid option tag for quic_addr: {has_quic}")

        relay_token, pos = decode_postcard_str(buf, pos)
        if pos >= len(buf):
            raise ProtocolError("truncated tls_sha256 option")
        has_sha = buf[pos]
        pos += 1
        if has_sha == 0:
            tls_sha256 = None
        elif has_sha == 1:
            if pos + 32 > len(buf):
                raise ProtocolError("truncated 32-byte tls_sha256")
            tls_sha256 = buf[pos : pos + 32]
            pos += 32
        else:
            raise ProtocolError(f"invalid option tag for tls_sha256: {has_sha}")

        allow_insecure, pos = decode_postcard_bool(buf, pos)
        return (
            cls(
                wss_url=wss_url,
                quic_addr=quic_addr,
                relay_token=relay_token,
                tls_sha256=tls_sha256,
                allow_insecure_local=allow_insecure,
            ),
            pos,
        )

    def to_uri(self) -> str:
        return f"rp-cfg://v1/{_b64url_encode(self.to_postcard())}"

    @classmethod
    def from_uri(cls, uri: str) -> RelayEndpointConfig:
        prefix = "rp-cfg://v1/"
        if not uri.startswith(prefix):
            raise ProtocolError("invalid rp-cfg://v1/ URI prefix")
        raw = _b64url_decode(uri[len(prefix) :])
        cfg, pos = cls.from_postcard(raw, 0)
        if pos != len(raw):
            raise ProtocolError("trailing bytes in rp-cfg:// payload")
        return cfg


@dataclass(frozen=True)
class RelayPairingUri:
    room_id: str
    pairing_code: str
    host_id_pub: bytes
    relay_config: RelayEndpointConfig

    def to_postcard(self) -> bytes:
        if len(self.host_id_pub) != 32:
            raise ProtocolError("host_id_pub must be 32 bytes")
        return (
            encode_postcard_str(self.room_id)
            + encode_postcard_str(self.pairing_code)
            + self.host_id_pub
            + self.relay_config.to_postcard()
        )

    @classmethod
    def from_postcard(cls, buf: bytes, offset: int = 0) -> tuple[RelayPairingUri, int]:
        room_id, pos = decode_postcard_str(buf, offset)
        pairing_code, pos = decode_postcard_str(buf, pos)
        if pos + 32 > len(buf):
            raise ProtocolError("truncated host_id_pub")
        host_id_pub = buf[pos : pos + 32]
        pos += 32
        relay_config, pos = RelayEndpointConfig.from_postcard(buf, pos)
        return (
            cls(
                room_id=room_id,
                pairing_code=pairing_code,
                host_id_pub=host_id_pub,
                relay_config=relay_config,
            ),
            pos,
        )

    def to_uri(self) -> str:
        return f"rp-pair://v1/{_b64url_encode(self.to_postcard())}"

    @classmethod
    def from_uri(cls, uri: str) -> RelayPairingUri:
        prefix = "rp-pair://v1/"
        if not uri.startswith(prefix):
            raise ProtocolError("invalid rp-pair://v1/ URI prefix")
        raw = _b64url_decode(uri[len(prefix) :])
        parsed, pos = cls.from_postcard(raw, 0)
        if pos != len(raw):
            raise ProtocolError("trailing bytes in rp-pair:// payload")
        return parsed


def encode_relay_register(role: int, channel: int, payload: RelayRegisterPayload) -> bytes:
    if role not in (ROLE_HOST, ROLE_CLIENT):
        raise ProtocolError(f"invalid role: {role}")
    if channel not in (CHANNEL_CONTROL, CHANNEL_MEDIA):
        raise ProtocolError(f"invalid channel: {channel}")
    body = payload.to_postcard()
    if len(body) > 0xFFFF:
        raise ProtocolError("RelayRegisterPayload exceeds u16 length")
    return RP_MAGIC + bytes([PROTO_VERSION, role, channel]) + struct.pack(">H", len(body)) + body


def decode_relay_register(data: bytes) -> tuple[int, int, RelayRegisterPayload]:
    if len(data) < 7:
        raise ProtocolError(f"RP packet too short: {len(data)} < 7")
    if data[0:2] != RP_MAGIC:
        raise ProtocolError("invalid RP magic")
    if data[2] != PROTO_VERSION:
        raise ProtocolError(f"invalid RP version: {data[2]}")
    role = data[3]
    channel = data[4]
    if role not in (ROLE_HOST, ROLE_CLIENT):
        raise ProtocolError(f"invalid RP role: {role}")
    if channel not in (CHANNEL_CONTROL, CHANNEL_MEDIA):
        raise ProtocolError(f"invalid RP channel: {channel}")
    body_len = struct.unpack(">H", data[5:7])[0]
    if len(data) != 7 + body_len:
        raise ProtocolError(f"RP PayloadLen mismatch: header={body_len}, actual={len(data) - 7}")
    payload, pos = RelayRegisterPayload.from_postcard(data[7:], 0)
    if pos != body_len:
        raise ProtocolError("trailing bytes in RelayRegisterPayload")
    return role, channel, payload


def encode_relay_reply(status: int, reason: str = "") -> bytes:
    msg = reason.encode("utf-8")
    if len(msg) > 0xFFFF:
        raise ProtocolError("RR reason exceeds u16 length")
    return RR_MAGIC + bytes([PROTO_VERSION, status]) + struct.pack(">H", len(msg)) + msg


def decode_relay_reply(data: bytes) -> tuple[RelayStatus, str]:
    if len(data) < 6:
        raise ProtocolError(f"RR packet too short: {len(data)} < 6")
    if data[0:2] != RR_MAGIC:
        raise ProtocolError("invalid RR magic")
    if data[2] != PROTO_VERSION:
        raise ProtocolError(f"invalid RR version: {data[2]}")
    try:
        status = RelayStatus(data[3])
    except ValueError as exc:
        raise ProtocolError(f"unknown RR status: {data[3]}") from exc
    msg_len = struct.unpack(">H", data[4:6])[0]
    if len(data) != 6 + msg_len:
        raise ProtocolError(f"RR MsgLen mismatch: header={msg_len}, actual={len(data) - 6}")
    try:
        reason = data[6:].decode("utf-8")
    except UnicodeDecodeError as exc:
        raise ProtocolError(f"invalid RR UTF-8 reason: {exc}") from exc
    return status, reason


# ---------------------------------------------------------------------------
# 20B Inner Header & Mode A / Mode B Framing
# ---------------------------------------------------------------------------

@dataclass(frozen=True)
class FrameHeader:
    frame_type: int
    flags: int = 0
    reserved: int = 0
    seq_id: int = 0
    timestamp: int = 0
    payload_length: int = 0

    STRUCT_FMT = ">BBHIQI"
    BYTE_LEN = 20

    def pack(self) -> bytes:
        return struct.pack(
            self.STRUCT_FMT,
            self.frame_type & 0xFF,
            self.flags & 0xFF,
            self.reserved & 0xFFFF,
            self.seq_id & 0xFFFFFFFF,
            self.timestamp & 0xFFFFFFFFFFFFFFFF,
            self.payload_length & 0xFFFFFFFF,
        )

    @classmethod
    def unpack(cls, data: bytes) -> FrameHeader:
        if len(data) < cls.BYTE_LEN:
            raise ProtocolError(f"20B header truncated: {len(data)} < 20")
        ft, flags, res, seq_id, ts, plen = struct.unpack(cls.STRUCT_FMT, data[: cls.BYTE_LEN])
        return cls(
            frame_type=ft,
            flags=flags,
            reserved=res,
            seq_id=seq_id,
            timestamp=ts,
            payload_length=plen,
        )


def encode_mode_a(
    frame_type: int,
    payload: bytes,
    *,
    flags: int = 0,
    seq_id: int = 0,
    timestamp: int = 0,
    channel: int = CHANNEL_CONTROL,
    is_lan_udp: bool = False,
) -> bytes:
    if is_lan_udp:
        if frame_type not in MODE_A_LAN_FRAMES:
            raise ProtocolError(f"FrameType {frame_type:#x} not allowed in Mode A LAN UDP")
    else:
        if channel != CHANNEL_CONTROL or frame_type not in MODE_A_CONTROL_FRAMES:
            raise ProtocolError(
                f"Mode A forbidden for channel={channel}, frame_type={frame_type:#x}"
            )
    hdr = FrameHeader(
        frame_type=frame_type,
        flags=flags,
        reserved=0,
        seq_id=seq_id,
        timestamp=timestamp,
        payload_length=len(payload),
    )
    return bytes([ENVELOPE_CLEARTEXT]) + hdr.pack() + payload


def decode_mode_a(
    record: bytes,
    *,
    channel: int = CHANNEL_CONTROL,
    is_lan_udp: bool = False,
) -> tuple[FrameHeader, bytes]:
    if len(record) < 1 + FrameHeader.BYTE_LEN:
        raise ProtocolError(f"Mode A record truncated: {len(record)}")
    if record[0] != ENVELOPE_CLEARTEXT:
        raise ProtocolError(f"Expected Mode A (0x00), got {record[0]:#x}")
    hdr = FrameHeader.unpack(record[1 : 1 + FrameHeader.BYTE_LEN])
    payload = record[1 + FrameHeader.BYTE_LEN :]
    if hdr.payload_length != len(payload):
        raise ProtocolError(
            f"Mode A PayloadLength mismatch: header={hdr.payload_length}, actual={len(payload)}"
        )
    if is_lan_udp:
        if hdr.frame_type not in MODE_A_LAN_FRAMES:
            raise ProtocolError(f"Disallowed Mode A LAN frame_type={hdr.frame_type:#x}")
    else:
        if channel != CHANNEL_CONTROL or hdr.frame_type not in MODE_A_CONTROL_FRAMES:
            raise ProtocolError(
                f"Disallowed Mode A frame_type={hdr.frame_type:#x} on channel={channel}"
            )
    return hdr, payload


def make_nonce96(nonce_u64: int) -> bytes:
    if nonce_u64 < 0 or nonce_u64 >= (1 << 64):
        raise CryptoError(f"nonce out of u64 range: {nonce_u64}")
    return b"\x00\x00\x00\x00" + struct.pack(">Q", nonce_u64)


def make_aad(channel: int, direction: int) -> bytes:
    if channel not in (CHANNEL_CONTROL, CHANNEL_MEDIA):
        raise ProtocolError(f"invalid channel: {channel}")
    if direction not in (DIR_H2C, DIR_C2H):
        raise ProtocolError(f"invalid direction: {direction}")
    return bytes([ENVELOPE_AEAD, channel, direction])


class AeadChannelDirection:
    """Mode B ChaCha20-Poly1305 state with strict monotonic replay protection per (channel, dir)."""

    def __init__(self, key: bytes, channel: int, direction: int, start_nonce: int = 1) -> None:
        if len(key) != 32:
            raise CryptoError("AEAD key must be 32 bytes")
        self.key = key
        self.cipher = ChaCha20Poly1305(key)
        self.channel = channel
        self.direction = direction
        self.aad = make_aad(channel, direction)
        self.next_send_nonce = start_nonce
        self.max_seen_nonce: int | None = None

    def seal(
        self,
        frame_type: int,
        payload: bytes,
        *,
        flags: int = 0,
        seq_id: int = 0,
        timestamp: int = 0,
        nonce_override: int | None = None,
    ) -> bytes:
        nonce_val = self.next_send_nonce if nonce_override is None else nonce_override
        if nonce_override is None:
            self.next_send_nonce += 1
        hdr = FrameHeader(
            frame_type=frame_type,
            flags=flags,
            reserved=0,
            seq_id=seq_id,
            timestamp=timestamp,
            payload_length=len(payload),
        )
        plaintext = hdr.pack() + payload
        ct = self.cipher.encrypt(make_nonce96(nonce_val), plaintext, self.aad)
        return bytes([ENVELOPE_AEAD]) + struct.pack(">Q", nonce_val) + ct

    def open(self, record: bytes) -> tuple[int, FrameHeader, bytes]:
        if len(record) < 1 + 8 + FrameHeader.BYTE_LEN + 16:
            raise CryptoError(f"Mode B record too short: {len(record)}")
        if record[0] != ENVELOPE_AEAD:
            raise CryptoError(f"Expected Mode B (0x01), got {record[0]:#x}")
        nonce_val = struct.unpack(">Q", record[1:9])[0]
        if self.max_seen_nonce is not None and nonce_val <= self.max_seen_nonce:
            raise CryptoError(
                f"Replay/non-monotonic nonce rejected: {nonce_val} <= {self.max_seen_nonce}"
            )
        try:
            plaintext = self.cipher.decrypt(make_nonce96(nonce_val), record[9:], self.aad)
        except Exception as exc:
            raise CryptoError(f"AEAD tag verification failed: {exc}") from exc

        if len(plaintext) < FrameHeader.BYTE_LEN:
            raise ProtocolError("decrypted Mode B frame shorter than 20B header")
        hdr = FrameHeader.unpack(plaintext[: FrameHeader.BYTE_LEN])
        payload = plaintext[FrameHeader.BYTE_LEN :]
        if hdr.payload_length != len(payload):
            raise ProtocolError(
                f"Mode B PayloadLength mismatch: header={hdr.payload_length}, actual={len(payload)}"
            )
        # Update replay watermark ONLY after tag & structure validation succeed!
        self.max_seen_nonce = nonce_val
        return nonce_val, hdr, payload


# ---------------------------------------------------------------------------
# E2EE Key Exchange, Pairing, Signatures & TLS Pinning
# ---------------------------------------------------------------------------

@dataclass(frozen=True)
class SessionKeys:
    master: bytes
    k_h2c_ctrl: bytes
    k_c2h_ctrl: bytes
    k_h2c_media: bytes
    k_c2h_media: bytes


def generate_x25519_keypair() -> tuple[bytes, bytes]:
    priv = x25519.X25519PrivateKey.generate()
    pub = priv.public_key()
    return (
        priv.private_bytes(
            serialization.Encoding.Raw,
            serialization.PrivateFormat.Raw,
            serialization.NoEncryption(),
        ),
        pub.public_bytes(serialization.Encoding.Raw, serialization.PublicFormat.Raw),
    )


def x25519_shared_secret(priv_bytes: bytes, peer_pub_bytes: bytes) -> bytes:
    priv = x25519.X25519PrivateKey.from_private_bytes(priv_bytes)
    peer = x25519.X25519PublicKey.from_public_bytes(peer_pub_bytes)
    return priv.exchange(peer)


def generate_ed25519_keypair() -> tuple[bytes, bytes]:
    priv = ed25519.Ed25519PrivateKey.generate()
    pub = priv.public_key()
    return (
        priv.private_bytes(
            serialization.Encoding.Raw,
            serialization.PrivateFormat.Raw,
            serialization.NoEncryption(),
        ),
        pub.public_bytes(serialization.Encoding.Raw, serialization.PublicFormat.Raw),
    )


def ed25519_public_from_seed(seed_bytes: bytes) -> bytes:
    priv = ed25519.Ed25519PrivateKey.from_private_bytes(seed_bytes)
    return priv.public_key().public_bytes(
        serialization.Encoding.Raw, serialization.PublicFormat.Raw
    )


def ed25519_sign(seed_bytes: bytes, message: bytes) -> bytes:
    priv = ed25519.Ed25519PrivateKey.from_private_bytes(seed_bytes)
    return priv.sign(message)


def ed25519_verify(pub_bytes: bytes, message: bytes, signature: bytes) -> bool:
    try:
        pub = ed25519.Ed25519PublicKey.from_public_bytes(pub_bytes)
        pub.verify(signature, message)
        return True
    except Exception:
        return False


def compute_device_id(client_id_pub: bytes) -> str:
    return hashlib.sha256(client_id_pub).digest()[:8].hex()


def derive_session_keys(
    shared: bytes,
    trust_secret: bytes,
    nonce_c: bytes,
    nonce_h: bytes,
) -> SessionKeys:
    okm = HKDF(
        algorithm=hashes.SHA256(),
        length=160,
        salt=nonce_c + nonce_h,
        info=HKDF_INFO_MASTER,
    ).derive(shared + trust_secret)
    return SessionKeys(
        master=okm[0:32],
        k_h2c_ctrl=okm[32:64],
        k_c2h_ctrl=okm[64:96],
        k_h2c_media=okm[96:128],
        k_c2h_media=okm[128:160],
    )


def compute_auth_hello_transcript(e_c_pub: bytes, nonce_c: bytes, room_id: str) -> bytes:
    return b"AUTH_HELLO" + e_c_pub + nonce_c + room_id.encode("utf-8")


def compute_full_transcript(
    room_id: str,
    client_device_id: str,
    client_id_pub: bytes,
    host_id_pub: bytes,
    e_c_pub: bytes,
    nonce_c: bytes,
    e_h_pub: bytes,
    nonce_h: bytes,
) -> bytes:
    r_bytes = room_id.encode("utf-8")
    d_bytes = client_device_id.encode("utf-8")
    h = hashlib.sha256()
    h.update(b"RP_AUTH_V1")
    h.update(struct.pack(">I", len(r_bytes)))
    h.update(r_bytes)
    h.update(struct.pack(">I", len(d_bytes)))
    h.update(d_bytes)
    h.update(client_id_pub)
    h.update(host_id_pub)
    h.update(e_c_pub)
    h.update(nonce_c)
    h.update(e_h_pub)
    h.update(nonce_h)
    return h.digest()


def compute_challenge_mac(master: bytes, transcript: bytes) -> bytes:
    return hmac.new(master, transcript, hashlib.sha256).digest()


def compute_confirm_mac(master: bytes, transcript: bytes) -> bytes:
    return hmac.new(master, transcript + b"CONFIRM", hashlib.sha256).digest()


def compute_pairing_proof_c(
    pairing_code: str,
    room_id: str,
    client_id_pub: bytes,
    e_c_pub: bytes,
    nonce_c: bytes,
) -> bytes:
    return hmac.new(
        pairing_code.encode("utf-8"),
        b"RP_PAIR_REQ_V1" + room_id.encode("utf-8") + client_id_pub + e_c_pub + nonce_c,
        hashlib.sha256,
    ).digest()


def compute_pairing_proof(
    pairing_code: str,
    room_id: str,
    client_id_pub: bytes,
    e_c_pub: bytes,
    nonce_c: bytes,
) -> bytes:
    return compute_pairing_proof_c(pairing_code, room_id, client_id_pub, e_c_pub, nonce_c)


def derive_pairing_trust_secret(
    shared: bytes,
    pairing_code: str,
    nonce_c: bytes,
    nonce_h: bytes,
) -> bytes:
    return HKDF(
        algorithm=hashes.SHA256(),
        length=32,
        salt=nonce_c + nonce_h,
        info=HKDF_INFO_PAIR_TRUST,
    ).derive(shared + pairing_code.encode("utf-8"))


def compute_pairing_proof_h(
    trust_secret: bytes,
    room_id: str,
    host_id_pub: bytes,
    client_id_pub: bytes,
    e_c_pub: bytes,
    e_h_pub: bytes,
    nonce_c: bytes,
    nonce_h: bytes,
) -> bytes:
    return hmac.new(
        trust_secret,
        (
            b"RP_PAIR_RESP_V1"
            + room_id.encode("utf-8")
            + host_id_pub
            + client_id_pub
            + e_c_pub
            + e_h_pub
            + nonce_c
            + nonce_h
        ),
        hashlib.sha256,
    ).digest()


def generate_self_signed_ecdsa_p256_cert(
    sans: tuple[str, ...] = ("localhost", "127.0.0.1", "10.0.2.2"),
) -> tuple[bytes, bytes, bytes]:
    """Generate a self-signed ECDSA P-256 cert + key PEM and return (cert_pem, key_pem, sha256_der)."""
    key = ec.generate_private_key(ec.SECP256R1())
    subject = issuer = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "localhost")])
    san_entries: list[x509.GeneralName] = []
    for entry in sans:
        try:
            san_entries.append(x509.IPAddress(ipaddress.ip_address(entry)))
        except ValueError:
            san_entries.append(x509.DNSName(entry))

    now = dt.datetime.now(dt.timezone.utc)
    cert = (
        x509.CertificateBuilder()
        .subject_name(subject)
        .issuer_name(issuer)
        .public_key(key.public_key())
        .serial_number(x509.random_serial_number())
        .not_valid_before(now - dt.timedelta(minutes=5))
        .not_valid_after(now + dt.timedelta(days=365))
        .add_extension(x509.SubjectAlternativeName(san_entries), critical=False)
        .sign(key, hashes.SHA256())
    )
    cert_der = cert.public_bytes(serialization.Encoding.DER)
    cert_sha256 = hashlib.sha256(cert_der).digest()
    cert_pem = cert.public_bytes(serialization.Encoding.PEM)
    key_pem = key.private_bytes(
        serialization.Encoding.PEM,
        serialization.PrivateFormat.PKCS8,
        serialization.NoEncryption(),
    )
    return cert_pem, key_pem, cert_sha256


def make_pinned_ssl_context(
    tls_sha256: bytes | None = None,
    allow_insecure_local: bool = False,
) -> ssl.SSLContext:
    """Create TLS client SSLContext; leaf cert sha256 is verified post-handshake via verify_peer_cert_sha256."""
    if tls_sha256 is not None or allow_insecure_local:
        ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        ctx.check_hostname = False
        ctx.verify_mode = ssl.CERT_NONE
        return ctx
    return ssl.create_default_context()


def verify_peer_cert_sha256(ws: Any, expected_sha256: bytes | None) -> bytes | None:
    if expected_sha256 is None:
        return None
    ssl_obj = ws.transport.get_extra_info("ssl_object")
    if ssl_obj is None:
        raise CryptoError("Missing TLS ssl_object for tls_sha256 verification")
    der = ssl_obj.getpeercert(binary_form=True)
    if not der:
        raise CryptoError("Server presented no TLS certificate")
    actual = hashlib.sha256(der).digest()
    if actual != expected_sha256:
        raise CryptoError(
            f"tls_sha256 mismatch: expected={expected_sha256.hex()}, got={actual.hex()}"
        )
    return actual


# ---------------------------------------------------------------------------
# All FrameType Payload Codecs (0x01 .. 0x41) — Canonical Postcard
# ---------------------------------------------------------------------------

@dataclass(frozen=True)
class ClientCapabilities:
    supported_codecs: tuple[int, ...] = (VideoCodec.H264,)
    screen_width: int = 1920
    screen_height: int = 1080
    refresh_hz: int = 60
    dpi: int = 96

    @classmethod
    def coerce(cls, value: ClientCapabilities | str) -> ClientCapabilities:
        if isinstance(value, cls):
            return value
        if not isinstance(value, str):
            raise ProtocolError(f"Invalid capabilities type: {type(value)}")
        codecs: list[int] = []
        w, h, hz, dpi = 1920, 1080, 60, 96
        for part in (p.strip() for p in value.split(",") if p.strip()):
            up = part.upper()
            if up == "H264":
                codecs.append(VideoCodec.H264)
            elif up == "HEVC":
                codecs.append(VideoCodec.HEVC)
            elif up == "AV1":
                codecs.append(VideoCodec.AV1)
            elif "X" in up and up.replace("X", "").isdigit():
                ws, hs = up.split("X", 1)
                w, h = int(ws), int(hs)
            elif up.startswith("DPI="):
                dpi = int(up.split("=", 1)[1])
            elif part.isdigit():
                hz = int(part)
        if not codecs:
            codecs = [VideoCodec.H264]
        return cls(
            supported_codecs=tuple(codecs),
            screen_width=w,
            screen_height=h,
            refresh_hz=hz,
            dpi=dpi,
        )

    def to_postcard(self) -> bytes:
        out = bytearray(encode_varint(len(self.supported_codecs)))
        for c in self.supported_codecs:
            out += encode_varint(int(c))
        out += encode_varint_u16(self.screen_width, "screen_width")
        out += encode_varint_u16(self.screen_height, "screen_height")
        out += encode_u8(self.refresh_hz, "refresh_hz")
        out += encode_varint_u16(self.dpi, "dpi")
        return bytes(out)

    @classmethod
    def from_postcard(cls, buf: bytes, offset: int = 0) -> tuple[ClientCapabilities, int]:
        count, pos = decode_varint(buf, offset)
        if count > 16:
            raise ProtocolError(f"ClientCapabilities too many codecs: {count}")
        codecs: list[int] = []
        for _ in range(count):
            c, pos = decode_varint(buf, pos)
            codecs.append(c)
        w, pos = decode_varint_u16(buf, pos, "screen_width")
        h, pos = decode_varint_u16(buf, pos, "screen_height")
        hz, pos = decode_u8(buf, pos, "refresh_hz")
        dpi, pos = decode_varint_u16(buf, pos, "dpi")
        return (
            cls(
                supported_codecs=tuple(codecs),
                screen_width=w,
                screen_height=h,
                refresh_hz=hz,
                dpi=dpi,
            ),
            pos,
        )


def encode_video_config(
    codec_id: int, width: int, height: int, fps: int, extradata: bytes
) -> bytes:
    if width <= 0 or height <= 0 or fps <= 0:
        raise ProtocolError("VIDEO_CONFIG width, height, and fps must be > 0")
    return (
        encode_varint(int(codec_id))
        + encode_varint_u16(width, "width")
        + encode_varint_u16(height, "height")
        + encode_u8(fps, "fps")
        + encode_postcard_bytes(extradata)
    )


def decode_video_config(buf: bytes) -> dict[str, Any]:
    codec_id, pos = decode_varint(buf, 0)
    width, pos = decode_varint_u16(buf, pos, "width")
    height, pos = decode_varint_u16(buf, pos, "height")
    fps, pos = decode_u8(buf, pos, "fps")
    extradata, pos = decode_postcard_bytes(buf, pos)
    if pos != len(buf):
        raise ProtocolError("VIDEO_CONFIG trailing bytes")
    if width <= 0 or height <= 0 or fps <= 0:
        raise ProtocolError("VIDEO_CONFIG invalid dimensions or fps")
    return {
        "codec_id": codec_id,
        "width": width,
        "height": height,
        "fps": fps,
        "extradata": extradata,
    }


def encode_video_frame(nal_bytes: bytes) -> bytes:
    if not nal_bytes:
        raise ProtocolError("VIDEO_FRAME cannot be empty")
    return nal_bytes


def decode_video_frame(buf: bytes) -> bytes:
    if not buf:
        raise ProtocolError("VIDEO_FRAME cannot be empty")
    return buf


def encode_audio_config(
    sample_rate: int, channels: int, codec_id: int = AudioCodec.OPUS
) -> bytes:
    if sample_rate <= 0 or channels <= 0:
        raise ProtocolError("AUDIO_CONFIG sample_rate and channels must be > 0")
    return (
        encode_varint(int(codec_id))
        + encode_varint_u32(sample_rate, "sample_rate")
        + encode_u8(channels, "channels")
    )


def decode_audio_config(buf: bytes) -> dict[str, int]:
    cid, pos = decode_varint(buf, 0)
    sr, pos = decode_varint_u32(buf, pos, "sample_rate")
    ch, pos = decode_u8(buf, pos, "channels")
    if pos != len(buf):
        raise ProtocolError("AUDIO_CONFIG trailing bytes")
    if sr <= 0 or ch <= 0:
        raise ProtocolError("AUDIO_CONFIG sample_rate and channels must be > 0")
    return {"sample_rate": sr, "channels": ch, "codec_id": cid}


def encode_audio_frame(packet: bytes) -> bytes:
    if not packet:
        raise ProtocolError("AUDIO_FRAME cannot be empty")
    return packet


def decode_audio_frame(buf: bytes) -> bytes:
    if not buf:
        raise ProtocolError("AUDIO_FRAME cannot be empty")
    return buf


def encode_auth_hello(
    client_device_id: str,
    client_id_pub: bytes,
    e_c_pub: bytes,
    nonce_c: bytes,
    capabilities: ClientCapabilities | str,
    sig_c: bytes,
) -> bytes:
    if len(client_id_pub) != 32 or len(e_c_pub) != 32 or len(nonce_c) != 32 or len(sig_c) != 64:
        raise ProtocolError("AUTH_HELLO invalid key/nonce/signature length")
    caps_obj = ClientCapabilities.coerce(capabilities)
    return (
        encode_postcard_str(client_device_id)
        + client_id_pub
        + e_c_pub
        + nonce_c
        + caps_obj.to_postcard()
        + sig_c
    )


def decode_auth_hello(buf: bytes) -> dict[str, Any]:
    device_id, pos = decode_postcard_str(buf, 0)
    if pos + 96 > len(buf):
        raise ProtocolError("AUTH_HELLO truncated keys/nonce")
    client_id_pub = buf[pos : pos + 32]
    e_c_pub = buf[pos + 32 : pos + 64]
    nonce_c = buf[pos + 64 : pos + 96]
    pos += 96
    capabilities, pos = ClientCapabilities.from_postcard(buf, pos)
    if pos + 64 != len(buf):
        raise ProtocolError("AUTH_HELLO signature length mismatch")
    sig_c = buf[pos : pos + 64]
    return {
        "client_device_id": device_id,
        "client_id_pub": client_id_pub,
        "e_c_pub": e_c_pub,
        "nonce_c": nonce_c,
        "capabilities": capabilities,
        "sig_c": sig_c,
    }


def encode_auth_challenge(
    e_h_pub: bytes, nonce_h: bytes, host_id_pub: bytes, mac_h: bytes
) -> bytes:
    if len(e_h_pub) != 32 or len(nonce_h) != 32 or len(host_id_pub) != 32 or len(mac_h) != 32:
        raise ProtocolError("AUTH_CHALLENGE invalid field length")
    return e_h_pub + nonce_h + host_id_pub + mac_h


def decode_auth_challenge(buf: bytes) -> dict[str, bytes]:
    if len(buf) != 128:
        raise ProtocolError(f"AUTH_CHALLENGE invalid length {len(buf)} != 128")
    return {
        "e_h_pub": buf[0:32],
        "nonce_h": buf[32:64],
        "host_id_pub": buf[64:96],
        "mac_h": buf[96:128],
    }


def encode_auth_confirm(mac_c: bytes) -> bytes:
    if len(mac_c) != 32:
        raise ProtocolError("AUTH_CONFIRM mac_c must be 32 bytes")
    return mac_c


def decode_auth_confirm(buf: bytes) -> bytes:
    if len(buf) != 32:
        raise ProtocolError(f"AUTH_CONFIRM invalid length {len(buf)} != 32")
    return buf


def encode_auth_reject(code: int, reason: str) -> bytes:
    return encode_varint(int(code)) + encode_postcard_str(reason)


def decode_auth_reject(buf: bytes) -> tuple[int, str]:
    raw_code, pos = decode_varint(buf, 0)
    try:
        code = AuthRejectCode(raw_code)
    except ValueError as exc:
        raise ProtocolError(f"AUTH_REJECT unknown AuthRejectCode: {raw_code}") from exc
    reason, end = decode_postcard_str(buf, pos)
    if end != len(buf):
        raise ProtocolError("AUTH_REJECT trailing bytes")
    return code, reason


def encode_pair_request(
    client_device_id: str,
    client_id_pub: bytes,
    device_name: str,
    e_c_pub: bytes,
    nonce_c: bytes,
    proof_c: bytes,
) -> bytes:
    if len(client_id_pub) != 32 or len(e_c_pub) != 32 or len(nonce_c) != 32 or len(proof_c) != 32:
        raise ProtocolError("PAIR_REQUEST invalid key/nonce/proof length")
    return (
        encode_postcard_str(client_device_id)
        + client_id_pub
        + encode_postcard_str(device_name)
        + e_c_pub
        + nonce_c
        + proof_c
    )


def decode_pair_request(buf: bytes) -> dict[str, Any]:
    client_device_id, pos = decode_postcard_str(buf, 0)
    if pos + 32 > len(buf):
        raise ProtocolError("PAIR_REQUEST truncated client_id_pub")
    client_id_pub = buf[pos : pos + 32]
    pos += 32
    device_name, pos = decode_postcard_str(buf, pos)
    if pos + 96 != len(buf):
        raise ProtocolError("PAIR_REQUEST e_c_pub/nonce_c/proof_c length mismatch")
    return {
        "client_device_id": client_device_id,
        "client_id_pub": client_id_pub,
        "device_name": device_name,
        "e_c_pub": buf[pos : pos + 32],
        "nonce_c": buf[pos + 32 : pos + 64],
        "proof_c": buf[pos + 64 : pos + 96],
    }


def encode_pair_response(
    accepted: bool,
    host_id_pub: bytes,
    e_h_pub: bytes,
    nonce_h: bytes,
    proof_h: bytes,
    reject_reason: str | None = None,
) -> bytes:
    if len(host_id_pub) != 32 or len(e_h_pub) != 32 or len(nonce_h) != 32 or len(proof_h) != 32:
        raise ProtocolError("PAIR_RESPONSE invalid key/nonce/proof length")
    out = bytearray(
        encode_postcard_bool(accepted)
        + host_id_pub
        + e_h_pub
        + nonce_h
        + proof_h
    )
    if reject_reason is None:
        out.append(0x00)
    else:
        out.append(0x01)
        out += encode_postcard_str(reject_reason)
    return bytes(out)


def decode_pair_response(buf: bytes) -> dict[str, Any]:
    accepted, pos = decode_postcard_bool(buf, 0)
    if pos + 128 >= len(buf) + 1:
        raise ProtocolError("PAIR_RESPONSE truncated keys/nonce/proof")
    if pos + 128 >= len(buf):
        raise ProtocolError("PAIR_RESPONSE missing reject_reason option")
    host_id_pub = buf[pos : pos + 32]
    e_h_pub = buf[pos + 32 : pos + 64]
    nonce_h = buf[pos + 64 : pos + 96]
    proof_h = buf[pos + 96 : pos + 128]
    pos += 128
    tag = buf[pos]
    pos += 1
    if tag == 0x00:
        reject_reason = None
    elif tag == 0x01:
        reject_reason, pos = decode_postcard_str(buf, pos)
    else:
        raise ProtocolError(f"PAIR_RESPONSE invalid reject_reason option tag: {tag}")
    if pos != len(buf):
        raise ProtocolError("PAIR_RESPONSE trailing bytes")
    return {
        "accepted": accepted,
        "host_id_pub": host_id_pub,
        "e_h_pub": e_h_pub,
        "nonce_h": nonce_h,
        "proof_h": proof_h,
        "reject_reason": reject_reason,
    }


def encode_ping_pong(timestamp_us: int) -> bytes:
    return encode_varint(timestamp_us)


def decode_ping_pong(buf: bytes) -> int:
    val, pos = decode_varint(buf, 0)
    if pos != len(buf):
        raise ProtocolError("PING_PONG trailing bytes")
    return val


def encode_media_ack(last_decoded_seq: int, decode_ms: int, recv_queue_depth: int) -> bytes:
    return (
        encode_varint_u32(last_decoded_seq, "last_decoded_seq")
        + encode_varint_u16(decode_ms, "decode_ms")
        + encode_varint_u16(recv_queue_depth, "recv_queue_depth")
    )


def decode_media_ack(buf: bytes) -> dict[str, int]:
    seq, pos = decode_varint_u32(buf, 0, "last_decoded_seq")
    dms, pos = decode_varint_u16(buf, pos, "decode_ms")
    qdepth, pos = decode_varint_u16(buf, pos, "recv_queue_depth")
    if pos != len(buf):
        raise ProtocolError("MEDIA_ACK trailing bytes")
    return {"last_decoded_seq": seq, "decode_ms": dms, "recv_queue_depth": qdepth}


def encode_request_idr(reason_code: int = IdrReason.CLIENT_REQUEST) -> bytes:
    if not (0 <= int(reason_code) <= 4):
        raise ProtocolError(f"REQUEST_IDR invalid IdrReason: {reason_code}")
    return encode_varint(int(reason_code))


def decode_request_idr(buf: bytes) -> int:
    val, pos = decode_varint(buf, 0)
    if pos != len(buf):
        raise ProtocolError("REQUEST_IDR trailing bytes")
    if not (0 <= val <= 4):
        raise ProtocolError(f"REQUEST_IDR unknown IdrReason: {val}")
    return val


def encode_lan_candidates(addrs: list[str], probe_token: bytes) -> bytes:
    if len(probe_token) != 16:
        raise ProtocolError("LAN_CANDIDATES probe_token must be 16 bytes")
    out = bytearray(encode_varint(len(addrs)))
    for addr in addrs:
        out += encode_postcard_str(addr)
    out += probe_token
    return bytes(out)


def decode_lan_candidates(buf: bytes) -> dict[str, Any]:
    count, pos = decode_varint(buf, 0)
    if count > 32:
        raise ProtocolError(f"too many LAN candidates: {count}")
    addrs: list[str] = []
    for _ in range(count):
        addr, pos = decode_postcard_str(buf, pos)
        addrs.append(addr)
    if pos + 16 != len(buf):
        raise ProtocolError("LAN_CANDIDATES probe_token length mismatch")
    return {"addrs": addrs, "probe_token": buf[pos : pos + 16]}


def encode_lan_probe(probe_nonce: int, probe_token: bytes) -> bytes:
    if len(probe_token) != 16:
        raise ProtocolError("LAN_PROBE token must be 16 bytes")
    return encode_varint(probe_nonce) + probe_token


def decode_lan_probe(buf: bytes) -> tuple[int, bytes]:
    nonce, pos = decode_varint(buf, 0)
    if pos + 16 != len(buf):
        raise ProtocolError("LAN_PROBE token length mismatch")
    return nonce, buf[pos : pos + 16]


def encode_lan_probe_ack(probe_nonce: int, probe_token: bytes = b"\x00" * 16) -> bytes:
    if len(probe_token) != 16:
        raise ProtocolError("LAN_PROBE_ACK token must be 16 bytes")
    return encode_varint(probe_nonce) + probe_token


def decode_lan_probe_ack(buf: bytes) -> tuple[int, bytes]:
    nonce, pos = decode_varint(buf, 0)
    if pos + 16 != len(buf):
        raise ProtocolError("LAN_PROBE_ACK token length mismatch")
    return nonce, buf[pos : pos + 16]


# Input & Sync Payloads — Canonical Postcard
def encode_mouse_move_rel(dx: int, dy: int) -> bytes:
    return encode_zigzag_i32(dx, "dx") + encode_zigzag_i32(dy, "dy")


def decode_mouse_move_rel(buf: bytes) -> tuple[int, int]:
    dx, pos = decode_zigzag_i32(buf, 0, "dx")
    dy, pos = decode_zigzag_i32(buf, pos, "dy")
    if pos != len(buf):
        raise ProtocolError("MOUSE_MOVE_REL trailing bytes")
    return dx, dy


def encode_mouse_move_abs(x: int, y: int) -> bytes:
    return encode_varint_u16(x, "x") + encode_varint_u16(y, "y")


def decode_mouse_move_abs(buf: bytes) -> tuple[int, int]:
    x, pos = decode_varint_u16(buf, 0, "x")
    y, pos = decode_varint_u16(buf, pos, "y")
    if pos != len(buf):
        raise ProtocolError("MOUSE_MOVE_ABS trailing bytes")
    return x, y


def encode_mouse_button(button: int, pressed: bool) -> bytes:
    if not (0 <= int(button) <= 4):
        raise ProtocolError(f"invalid mouse button {button}")
    return encode_varint(int(button)) + encode_postcard_bool(pressed)


def decode_mouse_button(buf: bytes) -> tuple[int, bool]:
    btn, pos = decode_varint(buf, 0)
    if btn > 4:
        raise ProtocolError("MOUSE_BUTTON invalid values")
    pressed, pos = decode_postcard_bool(buf, pos)
    if pos != len(buf):
        raise ProtocolError("MOUSE_BUTTON trailing bytes")
    return btn, pressed


def encode_mouse_wheel(dx: int, dy: int) -> bytes:
    return encode_zigzag_i16(dx, "dx") + encode_zigzag_i16(dy, "dy")


def decode_mouse_wheel(buf: bytes) -> tuple[int, int]:
    dx, pos = decode_zigzag_i16(buf, 0, "dx")
    dy, pos = decode_zigzag_i16(buf, pos, "dy")
    if pos != len(buf):
        raise ProtocolError("MOUSE_WHEEL trailing bytes")
    return dx, dy


@dataclass(frozen=True)
class TouchPoint:
    pointer_id: int
    phase: int
    x: int
    y: int


def encode_touch_event(points: list[TouchPoint]) -> bytes:
    if not points or len(points) > 10:
        raise ProtocolError(f"TOUCH_EVENT must contain 1..10 points, got {len(points)}")
    out = bytearray(encode_varint(len(points)))
    for pt in points:
        if not (0 <= pt.phase <= 3):
            raise ProtocolError(f"TouchPoint invalid phase {pt.phase}")
        out += encode_varint_u32(pt.pointer_id, "pointer_id")
        out += encode_varint(int(pt.phase))
        out += encode_varint_u16(pt.x, "x")
        out += encode_varint_u16(pt.y, "y")
    return bytes(out)


def decode_touch_event(buf: bytes) -> list[TouchPoint]:
    if not buf:
        raise ProtocolError("TOUCH_EVENT empty")
    count, pos = decode_varint(buf, 0)
    if count == 0 or count > 10:
        raise ProtocolError(f"TOUCH_EVENT invalid point count {count}")
    pts: list[TouchPoint] = []
    for _ in range(count):
        pid, pos = decode_varint_u32(buf, pos, "pointer_id")
        phase, pos = decode_varint(buf, pos)
        if phase > 3:
            raise ProtocolError(f"TOUCH_EVENT invalid phase {phase}")
        x, pos = decode_varint_u16(buf, pos, "x")
        y, pos = decode_varint_u16(buf, pos, "y")
        pts.append(TouchPoint(pointer_id=pid, phase=phase, x=x, y=y))
    if pos != len(buf):
        raise ProtocolError("TOUCH_EVENT trailing bytes")
    return pts


def encode_key_event(scancode: int, vk: int, pressed: bool, modifiers: int = 0) -> bytes:
    return (
        encode_varint_u16(scancode, "scancode")
        + encode_varint_u16(vk, "vk")
        + encode_postcard_bool(pressed)
        + encode_u8(modifiers, "modifiers")
    )


def decode_key_event(buf: bytes) -> dict[str, Any]:
    sc, pos = decode_varint_u16(buf, 0, "scancode")
    vk, pos = decode_varint_u16(buf, pos, "vk")
    pressed, pos = decode_postcard_bool(buf, pos)
    mods, pos = decode_u8(buf, pos, "modifiers")
    if pos != len(buf):
        raise ProtocolError("KEY_EVENT trailing bytes")
    return {"scancode": sc, "vk": vk, "pressed": pressed, "modifiers": mods}


def encode_unicode_text(text: str) -> bytes:
    return encode_postcard_str(text)


def decode_unicode_text(buf: bytes) -> str:
    text, pos = decode_postcard_str(buf, 0)
    if pos != len(buf):
        raise ProtocolError("UNICODE_TEXT trailing bytes")
    return text


def encode_cursor_state(visible: bool, x: int, y: int, cursor_hash: int) -> bytes:
    return (
        encode_postcard_bool(visible)
        + encode_varint_u16(x, "x")
        + encode_varint_u16(y, "y")
        + encode_varint(cursor_hash)
    )


def decode_cursor_state(buf: bytes) -> dict[str, Any]:
    vis, pos = decode_postcard_bool(buf, 0)
    x, pos = decode_varint_u16(buf, pos, "x")
    y, pos = decode_varint_u16(buf, pos, "y")
    chash, pos = decode_varint(buf, pos)
    if pos != len(buf):
        raise ProtocolError("CURSOR_STATE trailing bytes")
    return {"visible": vis, "x": x, "y": y, "cursor_hash": chash}


def encode_cursor_image(
    cursor_hash: int, width: int, height: int, hotspot_x: int, hotspot_y: int, rgba: bytes
) -> bytes:
    if width <= 0 or height <= 0 or len(rgba) != width * height * 4:
        raise ProtocolError("CURSOR_IMAGE rgba size does not match width*height*4")
    if hotspot_x >= width or hotspot_y >= height:
        raise ProtocolError("CURSOR_IMAGE hotspot out of bounds")
    return (
        encode_varint(cursor_hash)
        + encode_varint_u16(width, "width")
        + encode_varint_u16(height, "height")
        + encode_varint_u16(hotspot_x, "hotspot_x")
        + encode_varint_u16(hotspot_y, "hotspot_y")
        + encode_postcard_bytes(rgba)
    )


def decode_cursor_image(buf: bytes) -> dict[str, Any]:
    chash, pos = decode_varint(buf, 0)
    w, pos = decode_varint_u16(buf, pos, "width")
    h, pos = decode_varint_u16(buf, pos, "height")
    hx, pos = decode_varint_u16(buf, pos, "hotspot_x")
    hy, pos = decode_varint_u16(buf, pos, "hotspot_y")
    rgba, pos = decode_postcard_bytes(buf, pos)
    if pos != len(buf):
        raise ProtocolError("CURSOR_IMAGE trailing bytes")
    if w <= 0 or h <= 0 or len(rgba) != w * h * 4:
        raise ProtocolError("CURSOR_IMAGE invalid dimensions/RGBA length")
    if hx >= w or hy >= h:
        raise ProtocolError("CURSOR_IMAGE hotspot out of bounds")
    return {
        "cursor_hash": chash,
        "width": w,
        "height": h,
        "hotspot_x": hx,
        "hotspot_y": hy,
        "rgba": rgba,
    }


def encode_clipboard_sync(seq_hash: int, text: str) -> bytes:
    return encode_varint(seq_hash) + encode_postcard_str(text)


def decode_clipboard_sync(buf: bytes) -> tuple[int, str]:
    seq_hash, pos = decode_varint(buf, 0)
    text, pos = decode_postcard_str(buf, pos)
    if pos != len(buf):
        raise ProtocolError("CLIPBOARD_SYNC trailing bytes")
    return seq_hash, text


def encode_display_config(
    target_width: int,
    target_height: int,
    fps: int,
    privacy_screen: bool,
    virtual_display: bool,
) -> bytes:
    if target_width <= 0 or target_height <= 0 or fps <= 0:
        raise ProtocolError("DISPLAY_CONFIG dimensions and fps must be > 0")
    return (
        encode_varint_u16(target_width, "target_width")
        + encode_varint_u16(target_height, "target_height")
        + encode_u8(fps, "fps")
        + encode_postcard_bool(privacy_screen)
        + encode_postcard_bool(virtual_display)
    )


def decode_display_config(buf: bytes) -> dict[str, Any]:
    w, pos = decode_varint_u16(buf, 0, "target_width")
    h, pos = decode_varint_u16(buf, pos, "target_height")
    fps, pos = decode_u8(buf, pos, "fps")
    priv, pos = decode_postcard_bool(buf, pos)
    virt, pos = decode_postcard_bool(buf, pos)
    if pos != len(buf):
        raise ProtocolError("DISPLAY_CONFIG trailing bytes")
    if w <= 0 or h <= 0 or fps <= 0:
        raise ProtocolError("DISPLAY_CONFIG dimensions and fps must be > 0")
    return {
        "target_width": w,
        "target_height": h,
        "fps": fps,
        "privacy_screen": priv,
        "virtual_display": virt,
    }


def encode_quality_config(
    max_bitrate_kbps: int, min_bitrate_kbps: int, prefer_codec: int = VideoCodec.H264
) -> bytes:
    if min_bitrate_kbps <= 0 or min_bitrate_kbps > max_bitrate_kbps:
        raise ProtocolError("QUALITY_CONFIG min_bitrate_kbps must be in (0, max_bitrate_kbps]")
    return (
        encode_varint_u32(max_bitrate_kbps, "max_bitrate_kbps")
        + encode_varint_u32(min_bitrate_kbps, "min_bitrate_kbps")
        + encode_varint(int(prefer_codec))
    )


def decode_quality_config(buf: bytes) -> dict[str, int]:
    max_b, pos = decode_varint_u32(buf, 0, "max_bitrate_kbps")
    min_b, pos = decode_varint_u32(buf, pos, "min_bitrate_kbps")
    codec, pos = decode_varint(buf, pos)
    if pos != len(buf):
        raise ProtocolError("QUALITY_CONFIG trailing bytes")
    if min_b <= 0 or min_b > max_b:
        raise ProtocolError("QUALITY_CONFIG invalid bitrate bounds")
    return {
        "max_bitrate_kbps": max_b,
        "min_bitrate_kbps": min_b,
        "prefer_codec": codec,
    }


# ---------------------------------------------------------------------------
# Reference FlowController State Machine (PROJECT.md §4)
# ---------------------------------------------------------------------------

@dataclass
class FlowDecision:
    state: str            # "Green" | "Yellow" | "Hold" | "Red" | "Draining"
    target_bitrate_kbps: int
    drop_p_frame: bool
    force_idr: bool
    in_flight_frames: int


class FlowControllerModel:
    """Reference active frame-dropping FlowController matching PROJECT.md §4."""

    def __init__(
        self,
        min_bitrate_kbps: int = 1500,
        max_bitrate_kbps: int = 15000,
        initial_bitrate_kbps: int = 8000,
    ) -> None:
        self.min_bitrate_kbps = min_bitrate_kbps
        self.max_bitrate_kbps = max_bitrate_kbps
        self.bitrate_kbps = max(min_bitrate_kbps, min(max_bitrate_kbps, initial_bitrate_kbps))
        self.state = "Green"
        self.draining = False
        self.drain_started_ms: int | None = None
        self.last_cut_ms: int = -10_000
        self.last_ramp_ms: int = -10_000

    def step(
        self,
        *,
        last_sent_video_seq: int,
        last_decoded_video_seq: int,
        send_stall_ms: int,
        now_ms: int,
    ) -> FlowDecision:
        in_flight = max(0, last_sent_video_seq - last_decoded_video_seq)
        force_idr = False
        drop_p = False

        if self.draining:
            timed_out = self.drain_started_ms is not None and (now_ms - self.drain_started_ms) >= 2000
            if in_flight <= 2 or timed_out:
                self.draining = False
                self.drain_started_ms = None
                self.state = "Yellow"
                force_idr = True
                return FlowDecision(
                    state=self.state,
                    target_bitrate_kbps=self.bitrate_kbps,
                    drop_p_frame=False,
                    force_idr=force_idr,
                    in_flight_frames=in_flight,
                )
            return FlowDecision(
                state="Draining",
                target_bitrate_kbps=self.bitrate_kbps,
                drop_p_frame=True,
                force_idr=False,
                in_flight_frames=in_flight,
            )

        if in_flight >= 8 or send_stall_ms >= 80:
            self.state = "Red"
            self.bitrate_kbps = self.min_bitrate_kbps
            self.draining = True
            self.drain_started_ms = now_ms
            drop_p = True
            return FlowDecision(
                state="Red",
                target_bitrate_kbps=self.bitrate_kbps,
                drop_p_frame=drop_p,
                force_idr=False,
                in_flight_frames=in_flight,
            )

        if in_flight >= 4 or send_stall_ms >= 20:
            self.state = "Yellow"
            if now_ms - self.last_cut_ms >= 500:
                self.bitrate_kbps = max(self.min_bitrate_kbps, int(self.bitrate_kbps * 0.75))
                self.last_cut_ms = now_ms
            return FlowDecision(
                state="Yellow",
                target_bitrate_kbps=self.bitrate_kbps,
                drop_p_frame=False,
                force_idr=False,
                in_flight_frames=in_flight,
            )

        if send_stall_ms >= 15:
            self.state = "Hold"
            return FlowDecision(
                state="Hold",
                target_bitrate_kbps=self.bitrate_kbps,
                drop_p_frame=False,
                force_idr=False,
                in_flight_frames=in_flight,
            )

        self.state = "Green"
        if now_ms - self.last_ramp_ms >= 1000:
            self.bitrate_kbps = min(self.max_bitrate_kbps, max(self.bitrate_kbps + 1, int(self.bitrate_kbps * 1.05)))
            self.last_ramp_ms = now_ms
        return FlowDecision(
            state="Green",
            target_bitrate_kbps=self.bitrate_kbps,
            drop_p_frame=False,
            force_idr=False,
            in_flight_frames=in_flight,
        )


# ---------------------------------------------------------------------------
# Async WSS Dual-Channel Client (Opaque-Box Protocol Driver)
# ---------------------------------------------------------------------------

class WssDualClient:
    """Async dual-WebSocket client speaking RP\\x01/RR\\x01, 2-RTT E2EE, and Mode A/B frames."""

    def __init__(
        self,
        wss_url: str,
        room_id: str,
        relay_token: str,
        conn_id: int = 1,
        tls_sha256: bytes | None = None,
        allow_insecure_local: bool = False,
        role: int = ROLE_CLIENT,
    ) -> None:
        self.wss_url = wss_url
        self.room_id = room_id
        self.relay_token = relay_token
        self.conn_id = conn_id
        self.tls_sha256 = tls_sha256
        self.allow_insecure_local = allow_insecure_local
        self.role = role
        self.ws_ctrl: Any = None
        self.ws_media: Any = None
        self.host_id_pub: bytes | None = None
        self.keys: SessionKeys | None = None
        self.send_ctrl: AeadChannelDirection | None = None
        self.recv_ctrl: AeadChannelDirection | None = None
        self.send_media: AeadChannelDirection | None = None
        self.recv_media: AeadChannelDirection | None = None

    async def connect_control(self, timeout_s: float = 5.0) -> tuple[RelayStatus, str]:
        ssl_ctx = make_pinned_ssl_context(self.tls_sha256, self.allow_insecure_local)
        self.ws_ctrl = await websockets.connect(
            self.wss_url, ssl=ssl_ctx, open_timeout=timeout_s, max_size=16 * 1024 * 1024
        )
        verify_peer_cert_sha256(self.ws_ctrl, self.tls_sha256)
        rp = encode_relay_register(
            self.role,
            CHANNEL_CONTROL,
            RelayRegisterPayload(self.room_id, self.relay_token, self.conn_id),
        )
        await self.ws_ctrl.send(rp)
        raw = await self.ws_ctrl.recv()
        if not isinstance(raw, (bytes, bytearray)):
            raise ProtocolError("Expected binary RR\\x01 response on control channel")
        return decode_relay_reply(bytes(raw))

    async def wait_until_paired(
        self,
        initial_status: RelayStatus,
        initial_reason: str = "",
        *,
        timeout_s: float = 5.0,
    ) -> tuple[RelayStatus, str]:
        """Wait for follow-up RR\\x01 PEER_PAIRED notice when initial reply is REGISTERED_WAITING."""
        if initial_status == RelayStatus.PEER_PAIRED:
            return initial_status, initial_reason
        if initial_status != RelayStatus.REGISTERED_WAITING:
            raise RelayControlNotice(RelayReply(status=initial_status, reason=initial_reason))
        if self.ws_ctrl is None:
            raise RuntimeError("Control WebSocket not connected")
        loop = asyncio.get_running_loop()
        deadline = loop.time() + timeout_s
        while True:
            remaining = deadline - loop.time()
            if remaining <= 0:
                raise TimeoutError(
                    f"Timed out after {timeout_s:.1f}s waiting for PEER_PAIRED after REGISTERED_WAITING"
                )
            try:
                raw = await asyncio.wait_for(self.ws_ctrl.recv(), timeout=remaining)
            except TimeoutError as exc:
                raise TimeoutError(
                    f"Timed out after {timeout_s:.1f}s waiting for PEER_PAIRED after REGISTERED_WAITING"
                ) from exc
            if not isinstance(raw, (bytes, bytearray)):
                raise ProtocolError("Expected binary RR\\x01 notice while waiting for PEER_PAIRED")
            status, reason = decode_relay_reply(bytes(raw))
            if status == RelayStatus.PEER_PAIRED:
                return status, reason
            if status in (RelayStatus.REGISTERED_WAITING, RelayStatus.MEDIA_BOUND):
                continue
            raise RelayControlNotice(RelayReply(status=status, reason=reason))

    async def connect_control_paired(self, timeout_s: float = 5.0) -> tuple[RelayStatus, str]:
        """Connect Control WS and wait until RR\\x01 PEER_PAIRED (handling REGISTERED_WAITING)."""
        status, reason = await self.connect_control(timeout_s=timeout_s)
        return await self.wait_until_paired(status, reason, timeout_s=timeout_s)

    async def connect_media(self, timeout_s: float = 5.0) -> tuple[RelayStatus, str]:
        ssl_ctx = make_pinned_ssl_context(self.tls_sha256, self.allow_insecure_local)
        self.ws_media = await websockets.connect(
            self.wss_url, ssl=ssl_ctx, open_timeout=timeout_s, max_size=16 * 1024 * 1024
        )
        verify_peer_cert_sha256(self.ws_media, self.tls_sha256)
        rp = encode_relay_register(
            self.role,
            CHANNEL_MEDIA,
            RelayRegisterPayload(self.room_id, self.relay_token, self.conn_id),
        )
        await self.ws_media.send(rp)
        raw = await self.ws_media.recv()
        if not isinstance(raw, (bytes, bytearray)):
            raise ProtocolError("Expected binary RR\\x01 response on media channel")
        return decode_relay_reply(bytes(raw))

    async def perform_pairing(
        self,
        pairing_code: str,
        client_id_priv: bytes,
        client_id_pub: bytes,
        device_name: str,
        expected_host_pub: bytes | None = None,
    ) -> bytes:
        import os

        device_id = compute_device_id(client_id_pub)
        e_c_priv, e_c_pub = generate_x25519_keypair()
        nonce_c = os.urandom(32)
        proof_c = compute_pairing_proof_c(
            pairing_code, self.room_id, client_id_pub, e_c_pub, nonce_c
        )
        payload = encode_pair_request(
            device_id, client_id_pub, device_name, e_c_pub, nonce_c, proof_c
        )
        await self.ws_ctrl.send(encode_mode_a(FrameType.PAIR_REQUEST, payload))
        raw = await self.ws_ctrl.recv()
        hdr, body = decode_mode_a(bytes(raw), channel=CHANNEL_CONTROL)
        if hdr.frame_type != FrameType.PAIR_RESPONSE:
            raise ProtocolError(f"Expected PAIR_RESPONSE, got {hdr.frame_type:#x}")
        resp = decode_pair_response(body)
        if not resp["accepted"]:
            raise CryptoError(f"Pairing rejected: {resp['reject_reason'] or ''}")
        if expected_host_pub is not None and resp["host_id_pub"] != expected_host_pub:
            raise CryptoError("Host Ed25519 public key mismatch during pairing")
        shared = x25519_shared_secret(e_c_priv, resp["e_h_pub"])
        trust_secret = derive_pairing_trust_secret(
            shared, pairing_code, nonce_c, resp["nonce_h"]
        )
        expected_proof_h = compute_pairing_proof_h(
            trust_secret,
            self.room_id,
            resp["host_id_pub"],
            client_id_pub,
            e_c_pub,
            resp["e_h_pub"],
            nonce_c,
            resp["nonce_h"],
        )
        if not hmac.compare_digest(expected_proof_h, resp["proof_h"]):
            raise CryptoError("PAIR_RESPONSE proof_h verification failed")
        self.host_id_pub = resp["host_id_pub"]
        return trust_secret

    async def perform_e2ee_auth(
        self,
        client_id_priv: bytes,
        client_id_pub: bytes,
        trust_secret: bytes,
        capabilities: ClientCapabilities | str = "H264,1920x1080,60",
        host_id_pub: bytes | None = None,
    ) -> SessionKeys:
        import os

        device_id = compute_device_id(client_id_pub)
        e_c_priv, e_c_pub = generate_x25519_keypair()
        nonce_c = os.urandom(32)
        sig_msg = compute_auth_hello_transcript(e_c_pub, nonce_c, self.room_id)
        sig_c = ed25519_sign(client_id_priv, sig_msg)
        hello_payload = encode_auth_hello(
            device_id, client_id_pub, e_c_pub, nonce_c, capabilities, sig_c
        )
        await self.ws_ctrl.send(encode_mode_a(FrameType.AUTH_HELLO, hello_payload))

        raw = await self.ws_ctrl.recv()
        hdr, body = decode_mode_a(bytes(raw), channel=CHANNEL_CONTROL)
        if hdr.frame_type == FrameType.AUTH_REJECT:
            code, reason = decode_auth_reject(body)
            raise CryptoError(f"AUTH_REJECT ({int(code)}:{code.name}): {reason}")
        if hdr.frame_type != FrameType.AUTH_CHALLENGE:
            raise ProtocolError(f"Expected AUTH_CHALLENGE, got {hdr.frame_type:#x}")

        chal = decode_auth_challenge(body)
        expected_host = host_id_pub or self.host_id_pub
        if expected_host is not None and chal["host_id_pub"] != expected_host:
            raise CryptoError("AUTH_CHALLENGE host_id_pub mismatch")
        self.host_id_pub = chal["host_id_pub"]

        shared = x25519_shared_secret(e_c_priv, chal["e_h_pub"])
        keys = derive_session_keys(shared, trust_secret, nonce_c, chal["nonce_h"])
        transcript = compute_full_transcript(
            self.room_id,
            device_id,
            client_id_pub,
            chal["host_id_pub"],
            e_c_pub,
            nonce_c,
            chal["e_h_pub"],
            chal["nonce_h"],
        )
        expected_mac_h = compute_challenge_mac(keys.master, transcript)
        if not hmac.compare_digest(expected_mac_h, chal["mac_h"]):
            raise CryptoError("AUTH_CHALLENGE mac_h verification failed")

        mac_c = compute_confirm_mac(keys.master, transcript)
        await self.ws_ctrl.send(encode_mode_a(FrameType.AUTH_CONFIRM, encode_auth_confirm(mac_c)))

        self.keys = keys
        if self.role == ROLE_CLIENT:
            self.send_ctrl = AeadChannelDirection(keys.k_c2h_ctrl, CHANNEL_CONTROL, DIR_C2H)
            self.recv_ctrl = AeadChannelDirection(keys.k_h2c_ctrl, CHANNEL_CONTROL, DIR_H2C)
            self.send_media = AeadChannelDirection(keys.k_c2h_media, CHANNEL_MEDIA, DIR_C2H)
            self.recv_media = AeadChannelDirection(keys.k_h2c_media, CHANNEL_MEDIA, DIR_H2C)
        else:
            self.send_ctrl = AeadChannelDirection(keys.k_h2c_ctrl, CHANNEL_CONTROL, DIR_H2C)
            self.recv_ctrl = AeadChannelDirection(keys.k_c2h_ctrl, CHANNEL_CONTROL, DIR_C2H)
            self.send_media = AeadChannelDirection(keys.k_h2c_media, CHANNEL_MEDIA, DIR_H2C)
            self.recv_media = AeadChannelDirection(keys.k_c2h_media, CHANNEL_MEDIA, DIR_C2H)
        return keys

    async def send_control_frame(
        self, frame_type: int, payload: bytes, *, flags: int = 0, seq_id: int = 0, timestamp: int = 0
    ) -> None:
        if self.send_ctrl is None or self.ws_ctrl is None:
            raise RuntimeError("Control channel not authenticated")
        wire = self.send_ctrl.seal(
            frame_type, payload, flags=flags, seq_id=seq_id, timestamp=timestamp
        )
        await self.ws_ctrl.send(wire)

    async def recv_control_frame(self) -> tuple[int, FrameHeader, bytes]:
        if self.recv_ctrl is None or self.ws_ctrl is None:
            raise RuntimeError("Control channel not authenticated")
        raw = bytes(await self.ws_ctrl.recv())
        if len(raw) >= 6 and raw[:3] == RR_MAGIC + bytes([PROTO_VERSION]):
            status, reason = decode_relay_reply(raw)
            raise RelayControlNotice(RelayReply(status=status, reason=reason))
        return self.recv_ctrl.open(raw)

    async def recv_media_frame(self) -> tuple[int, FrameHeader, bytes]:
        if self.recv_media is None or self.ws_media is None:
            raise RuntimeError("Media channel not authenticated")
        raw = await self.ws_media.recv()
        return self.recv_media.open(bytes(raw))

    async def close(self) -> None:
        for ws in (self.ws_ctrl, self.ws_media):
            if ws is not None:
                try:
                    await ws.close()
                except Exception:
                    pass
        self.ws_ctrl = None
        self.ws_media = None
