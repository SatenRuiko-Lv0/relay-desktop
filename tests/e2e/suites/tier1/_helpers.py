"""Shared opaque-box helpers and reference behavioral models for Tier 1 E2E tests."""

from __future__ import annotations

import asyncio
import atexit
import math
import time
from collections import OrderedDict, deque
from contextlib import contextmanager
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Iterator

from harness.config import E2EConfig
from harness.crypto_proto import (
    CHANNEL_CONTROL,
    CHANNEL_MEDIA,
    DIR_C2H,
    DIR_H2C,
    FrameType,
    ProtocolError,
    RelayPairingUri,
    RelayStatus,
    SessionKeys,
    TouchPoint,
    WssDualClient,
    compute_device_id,
    decode_relay_reply,
    encode_key_event,
    encode_mouse_button,
    encode_mouse_move_rel,
    encode_mouse_wheel,
    encode_touch_event,
    generate_ed25519_keypair,
)
from harness.host_client import HostClient
from harness.live_stack import LiveStack, launch_and_wait_android_ready
from harness.mock_target import (
    SYNTHETIC_IDR_NAL,
    SYNTHETIC_P_NAL,
    SYNTHETIC_SPS_PPS,
    LoopbackMockTarget,
)
from harness.relay_client import RelayClient
from harness.sim_net_client import SimNetClient

DEFAULT_ASYNC_TIMEOUT_S = 10.0


def run_coro(coro: Any, timeout_s: float = DEFAULT_ASYNC_TIMEOUT_S) -> Any:
    """Execute an async coroutine synchronously with a hard timeout."""
    return asyncio.run(asyncio.wait_for(coro, timeout=timeout_s))


@contextmanager
def isolated_mock_clients(
    ctx: Any,
) -> Iterator[tuple[LoopbackMockTarget, RelayClient, HostClient, SimNetClient]]:
    """Create a scoped LoopbackMockTarget in `self-test` mode; forbidden in `--mode live`."""
    cfg: E2EConfig = ctx.config
    if cfg.mode == "live":
        raise RuntimeError(
            "isolated_mock_clients() / LoopbackMockTarget is forbidden in --mode live; use tier1_env(ctx)"
        )
    with LoopbackMockTarget() as mock:
        relay = RelayClient(cfg, mock_target=mock)
        host = HostClient(cfg, mock_target=mock)
        sim_net = SimNetClient(cfg, mock_target=mock)
        yield mock, relay, host, sim_net


@contextmanager
def tier1_env(
    ctx: Any,
    *,
    need_host: bool = True,
    need_sim_net: bool = True,
    via_sim_net: bool = True,
    mock_capture: bool = True,
    input_mode: str | None = None,
    transport_mode: str | None = None,
    extra_host_args: list[str] | None = None,
) -> Iterator[tuple[LoopbackMockTarget | None, RelayClient, HostClient, SimNetClient]]:
    """Mode-aware environment: LoopbackMockTarget in `self-test`, real LiveStack in `live`."""
    cfg: E2EConfig = ctx.config
    if cfg.mode == "self-test":
        with LoopbackMockTarget() as mock:
            relay = RelayClient(cfg, mock_target=mock)
            host = HostClient(cfg, mock_target=mock)
            sim_net = SimNetClient(cfg, mock_target=mock)
            yield mock, relay, host, sim_net
        return

    with LiveStack(
        ctx,
        mock_capture=mock_capture,
        via_sim_net=via_sim_net,
        with_sim_net=need_sim_net,
        with_host=need_host,
        input_mode=input_mode,
        transport_mode=transport_mode,
        extra_host_args=extra_host_args,
    ) as stack:
        yield None, stack.relay, stack.host, stack.sim_net


def teardown_t1_android_live(ctx: Any) -> None:
    """Force-stop Android client app and clean up cached Tier 1 LiveStack if active."""
    state = getattr(ctx, "_t1_android_live_state", None)
    if state is None:
        return
    setattr(ctx, "_t1_android_live_state", None)
    try:
        if ctx.config.mode == "live" and ctx.android.serial:
            ctx.android.run_adb(["shell", "am", "force-stop", "com.remotedesktop.client"])
    except Exception:
        pass
    stack = state.get("stack")
    if stack is not None:
        try:
            stack.__exit__(None, None, None)
        except Exception:
            pass


def ensure_t1_android_live_ready(ctx: Any, *, timeout_s: float = 30.0) -> dict[str, Any]:
    """Boot `rd_test` once, launch `app-debug.apk` against a live `LiveStack`, and cache for F28..F31."""
    if ctx.config.mode != "live":
        return {"stack": None, "uri": ""}
    state = getattr(ctx, "_t1_android_live_state", None)
    if state is not None:
        return state
    stack = LiveStack(ctx, mock_capture=True)
    stack.__enter__()
    try:
        uri = launch_and_wait_android_ready(ctx, stack, timeout_s=timeout_s)
    except Exception:
        stack.__exit__(None, None, None)
        raise
    state = {"stack": stack, "uri": uri}
    setattr(ctx, "_t1_android_live_state", state)
    atexit.register(teardown_t1_android_live, ctx)
    return state


def require_probe_rs(ctx: Any) -> Path:
    """Return path to compiled probe-rs binary, failing clearly if unavailable."""
    exe = ctx.config.binaries.probe_rs
    assert exe is not None and exe.is_file(), (
        "probe-rs binary is required for Rust/Python parity checks; "
        "build with `cargo build --manifest-path tests/e2e/probe-rs/Cargo.toml`"
    )
    return exe


async def pair_device_async(
    relay: RelayClient,
    host: HostClient,
    *,
    conn_id: int = 1,
    device_name: str = "Tier1TestDevice",
) -> tuple[bytes, bytes, bytes, str, RelayPairingUri]:
    """Perform first-time pairing via HostClient + WssDualClient and return device credentials."""
    pairing_info = host.create_pairing()
    pair_uri = RelayPairingUri.from_uri(pairing_info["pair_uri"])
    client_priv, client_pub = generate_ed25519_keypair()
    device_id = compute_device_id(client_pub)

    c_pair = relay.make_wss_client(room_id=pair_uri.room_id, conn_id=conn_id)
    try:
        status, _ = await c_pair.connect_control_paired()
        assert status == RelayStatus.PEER_PAIRED, f"Unexpected pairing status: {status}"
        trust_secret = await c_pair.perform_pairing(
            pair_uri.pairing_code,
            client_priv,
            client_pub,
            device_name,
            expected_host_pub=pair_uri.host_id_pub,
        )
    finally:
        await c_pair.close()

    return client_priv, client_pub, trust_secret, device_id, pair_uri


async def connect_auth_async(
    relay: RelayClient,
    client_priv: bytes,
    client_pub: bytes,
    trust_secret: bytes,
    *,
    room_id: str | None = None,
    conn_id: int = 2,
    with_media: bool = True,
    capabilities: str = "H264,1920x1080,60",
) -> tuple[WssDualClient, SessionKeys]:
    """Open Control (and optionally Media) WSS connections and complete 2-RTT E2EE auth."""
    client = relay.make_wss_client(room_id=room_id, conn_id=conn_id)
    status, _ = await client.connect_control_paired()
    assert status == RelayStatus.PEER_PAIRED, f"Unexpected control status: {status}"
    keys = await client.perform_e2ee_auth(
        client_priv,
        client_pub,
        trust_secret,
        capabilities=capabilities,
    )
    if with_media:
        m_status, _ = await client.connect_media()
        assert m_status in (RelayStatus.REGISTERED_WAITING, RelayStatus.MEDIA_BOUND), (
            f"Unexpected media status: {m_status}"
        )
    return client, keys


async def host_wait_peer_paired(host_ws: WssDualClient) -> tuple[RelayStatus, str]:
    """Read the PEER_PAIRED RR\\x01 notification delivered to an external Role=Host socket."""
    assert host_ws.ws_ctrl is not None
    raw = await host_ws.ws_ctrl.recv()
    return decode_relay_reply(bytes(raw))


async def external_host_e2ee_handshake(
    host_ws: WssDualClient,
    room_id: str,
    host_id_pub: bytes,
    trust_secret: bytes,
    expected_client_pub: bytes,
) -> SessionKeys:
    """Perform the Host side of 2-RTT E2EE handshake over an external relay-bridged Control WS."""
    import os
    from harness.crypto_proto import (
        AeadChannelDirection,
        compute_auth_hello_transcript,
        compute_challenge_mac,
        compute_confirm_mac,
        compute_full_transcript,
        decode_auth_confirm,
        decode_auth_hello,
        decode_mode_a,
        derive_session_keys,
        ed25519_verify,
        encode_auth_challenge,
        encode_mode_a,
        generate_x25519_keypair,
        x25519_shared_secret,
    )

    assert host_ws.ws_ctrl is not None
    raw_hello = await host_ws.ws_ctrl.recv()
    hdr, body = decode_mode_a(bytes(raw_hello), channel=CHANNEL_CONTROL)
    assert hdr.frame_type == FrameType.AUTH_HELLO
    hello = decode_auth_hello(body)
    assert hello["client_id_pub"] == expected_client_pub
    sig_msg = compute_auth_hello_transcript(hello["e_c_pub"], hello["nonce_c"], room_id)
    assert ed25519_verify(expected_client_pub, sig_msg, hello["sig_c"])

    e_h_priv, e_h_pub = generate_x25519_keypair()
    nonce_h = os.urandom(32)
    shared = x25519_shared_secret(e_h_priv, hello["e_c_pub"])
    keys = derive_session_keys(shared, trust_secret, hello["nonce_c"], nonce_h)
    transcript = compute_full_transcript(
        room_id,
        hello["client_device_id"],
        hello["client_id_pub"],
        host_id_pub,
        hello["e_c_pub"],
        hello["nonce_c"],
        e_h_pub,
        nonce_h,
    )
    mac_h = compute_challenge_mac(keys.master, transcript)
    chal = encode_auth_challenge(e_h_pub, nonce_h, host_id_pub, mac_h)
    await host_ws.ws_ctrl.send(encode_mode_a(FrameType.AUTH_CHALLENGE, chal))

    raw_confirm = await host_ws.ws_ctrl.recv()
    c_hdr, c_body = decode_mode_a(bytes(raw_confirm), channel=CHANNEL_CONTROL)
    assert c_hdr.frame_type == FrameType.AUTH_CONFIRM
    mac_c = decode_auth_confirm(c_body)
    assert mac_c == compute_confirm_mac(keys.master, transcript)

    host_ws.keys = keys
    host_ws.send_ctrl = AeadChannelDirection(keys.k_h2c_ctrl, CHANNEL_CONTROL, DIR_H2C)
    host_ws.recv_ctrl = AeadChannelDirection(keys.k_c2h_ctrl, CHANNEL_CONTROL, DIR_C2H)
    host_ws.send_media = AeadChannelDirection(keys.k_h2c_media, CHANNEL_MEDIA, DIR_H2C)
    host_ws.recv_media = AeadChannelDirection(keys.k_c2h_media, CHANNEL_MEDIA, DIR_C2H)
    return keys


# ---------------------------------------------------------------------------
# Host Pipeline & Annex-B Reference Models (F22 - F26)
# ---------------------------------------------------------------------------

class BoundedDropOldestChannel:
    """Bounded channel (cap=2) that drops oldest unread item on overflow."""

    def __init__(self, cap: int = 2) -> None:
        assert cap >= 1
        self.cap = cap
        self._q: deque[Any] = deque()
        self.dropped_count = 0
        self.max_observed_depth = 0

    def push(self, item: Any) -> bool:
        dropped = False
        if len(self._q) >= self.cap:
            self._q.popleft()
            self.dropped_count += 1
            dropped = True
        self._q.append(item)
        if len(self._q) > self.max_observed_depth:
            self.max_observed_depth = len(self._q)
        return dropped

    def pop(self) -> Any | None:
        return self._q.popleft() if self._q else None

    def __len__(self) -> int:
        return len(self._q)


@dataclass(frozen=True)
class CapturedFrame:
    seq: int
    width: int
    height: int
    timestamp_us: int
    bgra: bytes
    dirty: bool


class SyntheticCapturer:
    """Color-bar frame generator matching MockCapturer behavior."""

    def __init__(self, width: int = 1280, height: int = 720, fps: int = 30, static: bool = False) -> None:
        assert width > 0 and height > 0 and fps > 0
        self.width = width
        self.height = height
        self.fps = fps
        self.static = static
        self._seq = 0
        self._last_hash: bytes | None = None
        self._pixel_override: bytes | None = None

    def set_pixel_override(self, payload: bytes | None) -> None:
        self._pixel_override = payload

    def next_frame(self, timestamp_us: int | None = None) -> CapturedFrame:
        import hashlib

        self._seq += 1
        ts = timestamp_us if timestamp_us is not None else int(time.monotonic() * 1_000_000)
        total = self.width * self.height * 4
        # Build deterministic color bars with moving bar offset in animated mode
        buf = bytearray(total)
        stripe = max(1, (self.width // 4) * 4)
        bar_pattern = (b"\xdc\x28\x28\xff" * (stripe // 4 + 1))[:stripe]
        bar_pattern2 = (b"\x28\xdc\x28\xff" * (stripe // 4 + 1))[:stripe]
        bar_pattern3 = (b"\x28\x28\xdc\xff" * (stripe // 4 + 1))[:stripe]
        row_bytes = self.width * 4
        row = bytearray(row_bytes)
        q1 = (self.width // 3) * 4
        q2 = (2 * self.width // 3) * 4
        row[:q1] = (bar_pattern * ((q1 // len(bar_pattern)) + 1))[:q1]
        row[q1:q2] = (bar_pattern2 * (((q2 - q1) // len(bar_pattern2)) + 1))[: (q2 - q1)]
        row[q2:] = (bar_pattern3 * (((row_bytes - q2) // len(bar_pattern3)) + 1))[: (row_bytes - q2)]
        # Populate entire frame efficiently by repeating first row
        buf[:] = (bytes(row) * self.height)[:total]

        if not self.static:
            # Stamp moving bar & frame counter into first 32 bytes
            offset = (self._seq * 16) % max(16, row_bytes - 16)
            buf[offset : offset + 8] = self._seq.to_bytes(8, "big")
            buf[offset + 8 : offset + 16] = ts.to_bytes(8, "big")
        elif self._pixel_override is not None:
            buf[: len(self._pixel_override)] = self._pixel_override

        digest = hashlib.blake2b(buf, digest_size=16).digest()
        dirty = True if self._last_hash is None else (digest != self._last_hash)
        self._last_hash = digest
        return CapturedFrame(
            seq=self._seq,
            width=self.width,
            height=self.height,
            timestamp_us=ts,
            bgra=bytes(buf),
            dirty=dirty,
        )


def parse_annex_b_nals(stream: bytes) -> list[tuple[int, bytes]]:
    """Scan H.264 Annex-B start codes (00 00 00 01 or 00 00 01) and return (nal_type, nal_bytes)."""
    nals: list[tuple[int, bytes]] = []
    i = 0
    n = len(stream)
    starts: list[tuple[int, int]] = []
    while i < n - 3:
        if stream[i : i + 4] == b"\x00\x00\x00\x01":
            starts.append((i, i + 4))
            i += 4
        elif stream[i : i + 3] == b"\x00\x00\x01":
            starts.append((i, i + 3))
            i += 3
        else:
            i += 1
    for idx, (_, body_start) in enumerate(starts):
        end = starts[idx + 1][0] if idx + 1 < len(starts) else n
        nal = stream[body_start:end]
        if nal:
            nals.append((nal[0] & 0x1F, nal))
    return nals


class SyntheticH264Encoder:
    """Annex-B encoder behavioral model matching MfH264Encoder contract."""

    def __init__(self, width: int, height: int, bitrate_kbps: int = 8000, hw_available: bool = True) -> None:
        if width <= 0 or height <= 0:
            raise ProtocolError("Encoder resolution must be > 0")
        self.width = width
        self.height = height
        self.bitrate_kbps = bitrate_kbps
        self.backend = "NVENC_HW_MFT" if hw_available else "MS_SW_H264_MFT"
        self.frame_index = 0
        self._force_next_idr = True

    def set_bitrate(self, bitrate_kbps: int) -> None:
        self.bitrate_kbps = max(500, bitrate_kbps)

    def force_idr(self) -> None:
        self._force_next_idr = True

    def encode(self, frame: CapturedFrame) -> tuple[bytes, bool]:
        if len(frame.bgra) != self.width * self.height * 4:
            raise ProtocolError("Input frame buffer size mismatch")
        self.frame_index += 1
        is_idr = self._force_next_idr
        self._force_next_idr = False
        if is_idr:
            nal_bytes = SYNTHETIC_SPS_PPS + SYNTHETIC_IDR_NAL + self.frame_index.to_bytes(4, "big")
        else:
            # P-frame slice scaled loosely by bitrate budget
            pad_len = max(4, min(256, self.bitrate_kbps // 100))
            nal_bytes = SYNTHETIC_P_NAL + bytes([self.frame_index & 0xFF]) * pad_len
        return nal_bytes, is_idr


# ---------------------------------------------------------------------------
# Android Pipeline, Cursor, TouchEngine & UI Behavioral Models (F28 - F31)
# ---------------------------------------------------------------------------

class LocalCursorModel:
    """120Hz cursor overlay state with RGBA cache by cursor_hash and hotspot offset."""

    def __init__(self, max_cache: int = 64) -> None:
        self.max_cache = max_cache
        self.cache: OrderedDict[int, dict[str, Any]] = OrderedDict()
        self.visible = False
        self.x = 0
        self.y = 0
        self.cursor_hash = 0

    def on_cursor_image(
        self, cursor_hash: int, width: int, height: int, hotspot_x: int, hotspot_y: int, rgba: bytes
    ) -> None:
        if width <= 0 or height <= 0 or len(rgba) != width * height * 4:
            raise ProtocolError("Invalid CURSOR_IMAGE dimensions/RGBA")
        hx = max(0, min(width - 1, hotspot_x))
        hy = max(0, min(height - 1, hotspot_y))
        self.cache[cursor_hash] = {
            "width": width,
            "height": height,
            "hotspot_x": hx,
            "hotspot_y": hy,
            "rgba": rgba,
        }
        self.cache.move_to_end(cursor_hash)
        while len(self.cache) > self.max_cache:
            self.cache.popitem(last=False)

    def on_cursor_state(self, visible: bool, x: int, y: int, cursor_hash: int) -> None:
        self.visible = visible
        self.x = max(0, min(65535, x))
        self.y = max(0, min(65535, y))
        self.cursor_hash = cursor_hash
        if cursor_hash in self.cache:
            self.cache.move_to_end(cursor_hash)

    def apply_local_delta(self, dx: int, dy: int) -> tuple[int, int]:
        self.x = max(0, min(65535, self.x + dx))
        self.y = max(0, min(65535, self.y + dy))
        return self.x, self.y

    def render_top_left(self) -> tuple[int, int] | None:
        if not self.visible:
            return None
        entry = self.cache.get(self.cursor_hash)
        if entry is None:
            return (self.x, self.y)  # fallback default hotspot (0, 0)
        return (self.x - entry["hotspot_x"], self.y - entry["hotspot_y"])


@dataclass
class ViewportTransform:
    """2D pan + zoom viewport transform with exact inverse mapping to host 0..65535."""

    view_width: float = 1080.0
    view_height: float = 2400.0
    scale: float = 1.0
    pan_x: float = 0.0
    pan_y: float = 0.0
    min_scale: float = 1.0
    max_scale: float = 5.0

    def pinch_zoom(self, factor: float, focus_x: float, focus_y: float) -> None:
        new_scale = max(self.min_scale, min(self.max_scale, self.scale * factor))
        if self.scale <= 0 or math.isnan(new_scale) or math.isinf(new_scale):
            return
        ratio = new_scale / self.scale
        self.pan_x = focus_x - (focus_x - self.pan_x) * ratio
        self.pan_y = focus_y - (focus_y - self.pan_y) * ratio
        self.scale = new_scale

    def pan_by(self, dx: float, dy: float) -> None:
        self.pan_x += dx
        self.pan_y += dy

    def screen_to_host_norm(self, sx: float, sy: float) -> tuple[int, int]:
        vx = (sx - self.pan_x) / self.scale
        vy = (sy - self.pan_y) / self.scale
        nx = max(0, min(65535, int(round((vx / self.view_width) * 65535.0))))
        ny = max(0, min(65535, int(round((vy / self.view_height) * 65535.0))))
        return nx, ny


class TouchEngineModel:
    """Reference TouchEngine implementing Trackpad, Direct Multi-Touch, and Inverse Zoom."""

    def __init__(self, viewport: ViewportTransform | None = None) -> None:
        self.mode = "trackpad"  # "trackpad" | "direct"
        self.viewport = viewport or ViewportTransform()
        self.active_buttons: set[int] = set()
        self.active_pointers: list[int] = []

    @staticmethod
    def trackpad_accel(dx: float, dy: float) -> tuple[int, int]:
        mag = math.hypot(dx, dy)
        gain = 1.0 + 0.08 * (mag ** 0.75)
        return int(round(dx * gain)), int(round(dy * gain))

    def trackpad_tap(self, fingers: int) -> list[tuple[int, bytes]]:
        btn = 0 if fingers == 1 else 1
        return [
            (FrameType.MOUSE_BUTTON, encode_mouse_button(btn, True)),
            (FrameType.MOUSE_BUTTON, encode_mouse_button(btn, False)),
        ]

    def trackpad_double_tap_drag(self, dx: int, dy: int) -> list[tuple[int, bytes]]:
        self.active_buttons.add(0)
        adx, ady = self.trackpad_accel(dx, dy)
        frames = [
            (FrameType.MOUSE_BUTTON, encode_mouse_button(0, True)),
            (FrameType.MOUSE_MOVE_REL, encode_mouse_move_rel(adx, ady)),
            (FrameType.MOUSE_BUTTON, encode_mouse_button(0, False)),
        ]
        self.active_buttons.discard(0)
        return frames

    def trackpad_inertial_scroll(self, dy_flick: int, steps: int = 4) -> list[tuple[int, bytes]]:
        events: list[tuple[int, bytes]] = [
            (FrameType.MOUSE_WHEEL, encode_mouse_wheel(0, dy_flick)),
        ]
        cur = float(dy_flick)
        for _ in range(steps):
            cur *= 0.55
            val = int(round(cur))
            if val == 0:
                break
            events.append((FrameType.MOUSE_WHEEL, encode_mouse_wheel(0, val)))
        return events

    def direct_touch(self, points_screen: list[tuple[int, int, float, float]]) -> bytes:
        clamped = points_screen[:10]
        self.active_pointers = [pid for pid, phase, _, _ in clamped if phase in (0, 1)]
        wire_pts: list[TouchPoint] = []
        for pid, phase, sx, sy in clamped:
            nx, ny = self.viewport.screen_to_host_norm(sx, sy)
            wire_pts.append(TouchPoint(pointer_id=pid, phase=phase, x=nx, y=ny))
        return encode_touch_event(wire_pts)

    def switch_mode(self, new_mode: str) -> list[tuple[int, bytes]]:
        cancel_frames: list[tuple[int, bytes]] = []
        for btn in sorted(self.active_buttons):
            cancel_frames.append((FrameType.MOUSE_BUTTON, encode_mouse_button(btn, False)))
        self.active_buttons.clear()
        if self.active_pointers:
            pts = [TouchPoint(pointer_id=pid, phase=3, x=0, y=0) for pid in self.active_pointers[:10]]
            cancel_frames.append((FrameType.TOUCH_EVENT, encode_touch_event(pts)))
            self.active_pointers.clear()
        self.mode = new_mode
        return cancel_frames


class FloatingOrbModel:
    """Edge-snapping translucent orb + shortcut bar key sequences."""

    SHORTCUTS: dict[str, list[tuple[int, int, int]]] = {
        "Ctrl+C": [(0x001D, 0x11, 0x02), (0x002E, 0x43, 0x02)],
        "Ctrl+V": [(0x001D, 0x11, 0x02), (0x002F, 0x56, 0x02)],
        "Ctrl+Z": [(0x001D, 0x11, 0x02), (0x002C, 0x5A, 0x02)],
        "Alt+Tab": [(0x0038, 0x12, 0x04), (0x000F, 0x09, 0x04)],
        "Win": [(0xE05B, 0x5B, 0x08)],
        "Esc": [(0x0001, 0x1B, 0x00)],
        "Up": [(0xE048, 0x26, 0x00)],
    }

    def __init__(self, screen_w: int = 1080, screen_h: int = 2400, margin: int = 16) -> None:
        self.screen_w = screen_w
        self.screen_h = screen_h
        self.margin = margin
        self.x = screen_w - margin
        self.y = screen_h // 2

    def drag_and_release(self, x: int, y: int) -> tuple[int, int]:
        clamped_y = max(self.margin, min(self.screen_h - self.margin, y))
        snapped_x = self.margin if x < (self.screen_w / 2.0) else (self.screen_w - self.margin)
        self.x, self.y = snapped_x, clamped_y
        return self.x, self.y

    @classmethod
    def emit_shortcut(cls, combo: str) -> list[bytes]:
        keys = cls.SHORTCUTS[combo]
        out: list[bytes] = []
        for sc, vk, mod in keys:
            out.append(encode_key_event(sc, vk, True, mod))
        for sc, vk, mod in reversed(keys):
            out.append(encode_key_event(sc, vk, False, 0))
        return out
