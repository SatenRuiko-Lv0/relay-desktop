"""Self-contained helpers for Tier 2 (Boundary, Corner & Negative) E2E tests."""

from __future__ import annotations

import asyncio
import atexit
import hashlib
import math
import shutil
import socket
import uuid
from collections import OrderedDict, deque
from contextlib import contextmanager, suppress
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Callable, Iterator

import httpx

from harness.config import E2EConfig, allocate_free_ports
from harness.crypto_proto import (
    FLAG_VIDEO_IDR,
    FrameHeader,
    FrameType,
    ProtocolError,
    RelayEndpointConfig,
    RelayPairingUri,
    RelayStatus,
    SessionKeys,
    TouchPoint,
    WssDualClient,
    compute_device_id,
    decode_cursor_image,
    decode_display_config,
    decode_unicode_text,
    decode_video_config,
    encode_key_event,
    encode_mouse_button,
    encode_request_idr,
    encode_touch_event,
    encode_unicode_text,
    encode_video_config,
    encode_video_frame,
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


@contextmanager
def isolated_env(
    cfg: E2EConfig,
) -> Iterator[tuple[LoopbackMockTarget, RelayClient, HostClient, SimNetClient]]:
    """Spin up an isolated LoopbackMockTarget in `self-test` mode; forbidden in `--mode live`."""
    if cfg.mode == "live":
        raise RuntimeError(
            "isolated_env() / LoopbackMockTarget is forbidden in --mode live; use tier2_env(ctx)"
        )
    with LoopbackMockTarget() as mock:
        relay = RelayClient(cfg, mock_target=mock)
        host = HostClient(cfg, mock_target=mock)
        sim_net = SimNetClient(cfg, mock_target=mock)
        yield mock, relay, host, sim_net


@contextmanager
def tier2_env(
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

    teardown_t2_android_live(ctx)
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


def teardown_t2_android_live(ctx: Any) -> None:
    """Force-stop Android client app and clean up cached Tier 2 LiveStack if active."""
    state = getattr(ctx, "_t2_android_live_state", None)
    if state is None:
        return
    setattr(ctx, "_t2_android_live_state", None)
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


def ensure_t2_android_live_ready(ctx: Any, *, timeout_s: float = 30.0) -> dict[str, Any]:
    """Boot `rd_test` once, launch `app-debug.apk` against a live `LiveStack`, and cache for F28..F31."""
    if ctx.config.mode != "live":
        return {"stack": None, "uri": ""}
    state = getattr(ctx, "_t2_android_live_state", None)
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
    setattr(ctx, "_t2_android_live_state", state)
    atexit.register(teardown_t2_android_live, ctx)
    return state


@contextmanager
def temp_subdir(cfg: E2EConfig, prefix: str = "t2_") -> Iterator[Path]:
    """Create and clean up a temporary directory under cfg.artifacts_dir (avoids /tmp)."""
    base = (cfg.artifacts_dir or (cfg.e2e_root / ".artifacts")) / "_t2_tmp"
    base.mkdir(parents=True, exist_ok=True)
    sub = base / f"{prefix}{uuid.uuid4().hex[:10]}"
    sub.mkdir(parents=True, exist_ok=True)
    try:
        yield sub
    finally:
        shutil.rmtree(sub, ignore_errors=True)
        with suppress(OSError):
            base.rmdir()


def run_async(coro: Any, timeout_s: float = 10.0) -> Any:
    """Execute an async coroutine with an outer asyncio.wait_for deadline."""
    async def _wrapped() -> Any:
        return await asyncio.wait_for(coro, timeout=timeout_s)

    return asyncio.run(_wrapped())


async def pair_device(
    relay: RelayClient,
    host: HostClient,
    device_name: str = "Tier2Client",
    conn_id: int = 10,
) -> tuple[bytes, bytes, str, bytes]:
    """Pair a fresh Ed25519 identity against host and return (priv, pub, device_id, trust_secret)."""
    pairing = host.create_pairing()
    pair_uri = RelayPairingUri.from_uri(pairing["pair_uri"])
    priv, pub = generate_ed25519_keypair()
    dev_id = compute_device_id(pub)
    pc = relay.make_wss_client(room_id=pair_uri.room_id, conn_id=conn_id)
    try:
        st, _ = await asyncio.wait_for(pc.connect_control_paired(), timeout=5.0)
        assert st == RelayStatus.PEER_PAIRED, f"Expected PEER_PAIRED, got {st}"
        trust = await asyncio.wait_for(
            pc.perform_pairing(
                pair_uri.pairing_code,
                priv,
                pub,
                device_name,
                expected_host_pub=pair_uri.host_id_pub,
            ),
            timeout=5.0,
        )
    finally:
        await pc.close()
    return priv, pub, dev_id, trust


async def pair_and_auth(
    relay: RelayClient,
    host: HostClient,
    device_name: str = "Tier2Client",
    pair_conn_id: int = 10,
    sess_conn_id: int = 20,
    with_media: bool = True,
) -> tuple[WssDualClient, bytes, bytes, str, bytes, SessionKeys]:
    """Pair a fresh device, authenticate E2EE Control, and optionally bind Media."""
    priv, pub, dev_id, trust = await pair_device(
        relay, host, device_name=device_name, conn_id=pair_conn_id
    )
    client = relay.make_wss_client(conn_id=sess_conn_id)
    st, _ = await asyncio.wait_for(client.connect_control_paired(), timeout=5.0)
    assert st == RelayStatus.PEER_PAIRED, f"Expected PEER_PAIRED, got {st}"
    keys = await asyncio.wait_for(
        client.perform_e2ee_auth(priv, pub, trust), timeout=5.0
    )
    if with_media:
        mst, _ = await asyncio.wait_for(client.connect_media(), timeout=5.0)
        assert mst in (RelayStatus.REGISTERED_WAITING, RelayStatus.MEDIA_BOUND), (
            f"Unexpected media status: {mst}"
        )
    return client, priv, pub, dev_id, trust, keys


async def recv_until_idr(
    client: WssDualClient, *, max_frames: int = 48, timeout_s: float = 3.0
) -> tuple[int, FrameHeader, bytes]:
    """Drain Mode B media frames until an IDR VIDEO_FRAME arrives."""
    for _ in range(max_frames):
        nonce, hdr, body = await asyncio.wait_for(client.recv_media_frame(), timeout=timeout_s)
        if hdr.frame_type == FrameType.VIDEO_FRAME and (hdr.flags & FLAG_VIDEO_IDR):
            return nonce, hdr, body
    raise AssertionError(f"Did not receive IDR VIDEO_FRAME within {max_frames} media frames")


async def recv_matching_control(
    client: WssDualClient,
    frame_type: int,
    *,
    predicate: Callable[[FrameHeader, bytes], bool] | None = None,
    max_frames: int = 24,
    timeout_s: float = 3.0,
) -> tuple[int, FrameHeader, bytes]:
    """Drain Mode B control frames until one matches `frame_type` and optional `predicate`."""
    for _ in range(max_frames):
        nonce, hdr, body = await asyncio.wait_for(client.recv_control_frame(), timeout=timeout_s)
        if hdr.frame_type == frame_type and (predicate is None or predicate(hdr, body)):
            return nonce, hdr, body
    raise AssertionError(f"Did not receive control frame {frame_type:#x} within {max_frames} frames")


async def wait_host_state(
    host: HostClient,
    pred: Callable[[dict[str, Any]], bool],
    *,
    timeout_s: float = 2.0,
    poll_s: float = 0.02,
) -> dict[str, Any]:
    """Poll `host.get_state()` until `pred(state)` is true."""
    loop = asyncio.get_running_loop()
    deadline = loop.time() + timeout_s
    last: dict[str, Any] = {}
    while loop.time() < deadline:
        last = await asyncio.to_thread(host.get_state)
        if pred(last):
            return last
        await asyncio.sleep(poll_s)
    raise AssertionError(f"Host state did not satisfy predicate within {timeout_s}s: {last}")


def start_silent_udp_blackhole() -> tuple[socket.socket, int]:
    """Bind a localhost UDP socket that never replies (simulates UDP blackhole)."""
    (port,) = allocate_free_ports(1)
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.bind(("127.0.0.1", port))
    sock.settimeout(0.5)
    return sock, port


@dataclass
class RawFrame:
    seq_id: int
    timestamp_us: int
    width: int
    height: int
    data: bytes
    dirty: bool = True


class BoundedPipelineHarness:
    """Contract model of bounded cap=2 host pipeline + static skip + H.264 Annex-B emitter."""

    def __init__(self, width: int = 1280, height: int = 720, fps: int = 60) -> None:
        if width <= 0 or height <= 0 or fps <= 0 or (width % 2 != 0) or (height % 2 != 0):
            raise ProtocolError(f"Invalid encoder dimensions/fps: {width}x{height}@{fps}")
        self.width = width
        self.height = height
        self.fps = fps
        self.cap_to_enc: deque[RawFrame] = deque(maxlen=2)
        self.enc_to_tx: deque[tuple[bool, int, int, bytes]] = deque(maxlen=2)
        self.last_hash: bytes | None = None
        self.encoded_count = 0
        self.skipped_count = 0
        self.idr_count = 0
        self.config_emissions: list[bytes] = []
        self.tx_closed = False
        self.last_emitted_seq = -1
        self.last_emitted_ts = -1

    def push_capture(self, frame: RawFrame) -> bool:
        expected_len = frame.width * frame.height * 4
        if len(frame.data) != expected_len:
            raise ProtocolError(
                f"Buffer size mismatch: got {len(frame.data)}, expected {expected_len}"
            )
        self.cap_to_enc.append(frame)
        return True

    def step_encode(self, *, force_idr: bool = False) -> bool:
        if not self.cap_to_enc:
            return False
        frame = self.cap_to_enc.popleft()
        if frame.width != self.width or frame.height != self.height:
            if frame.width <= 0 or frame.height <= 0 or (frame.width % 2) or (frame.height % 2):
                raise ProtocolError(f"Unsupported resolution {frame.width}x{frame.height}")
            self.width = frame.width
            self.height = frame.height
            self.last_hash = None
            self.config_emissions.append(
                encode_video_config(0, self.width, self.height, self.fps, SYNTHETIC_SPS_PPS)
            )
            force_idr = True

        digest = hashlib.blake2b(frame.data, digest_size=16).digest()
        # 1st frame (last_hash is None) is NEVER skipped
        if self.last_hash is not None and not force_idr and digest == self.last_hash and not frame.dirty:
            self.skipped_count += 1
            return False
        if self.last_hash is not None and not force_idr and digest == self.last_hash:
            self.skipped_count += 1
            return False

        self.last_hash = digest
        is_idr = force_idr or (self.encoded_count == 0)
        if self.encoded_count == 0 and not self.config_emissions:
            self.config_emissions.append(
                encode_video_config(0, self.width, self.height, self.fps, SYNTHETIC_SPS_PPS)
            )
        nal = encode_video_frame(SYNTHETIC_IDR_NAL if is_idr else SYNTHETIC_P_NAL)
        if is_idr:
            self.idr_count += 1
        self.encoded_count += 1
        if self.tx_closed:
            return False
        self.enc_to_tx.append((is_idr, frame.seq_id, frame.timestamp_us, nal))
        return True

    def pop_tx(self) -> tuple[bool, int, int, bytes] | None:
        if not self.enc_to_tx:
            return None
        item = self.enc_to_tx.popleft()
        _, seq_id, ts_us, _ = item
        if seq_id <= self.last_emitted_seq or ts_us <= self.last_emitted_ts:
            raise ProtocolError("Non-monotonic seq_id or timestamp in pipeline output")
        self.last_emitted_seq = seq_id
        self.last_emitted_ts = ts_us
        return item


class AndroidDecoderGuard:
    """Contract model of Android MediaPipeline error/surface/config boundaries."""

    def __init__(self) -> None:
        self.configured = False
        self.surface_ready = True
        self.backgrounded = False
        self.codec_healthy = True
        self.idr_requests: list[bytes] = []
        self.rendered_frames = 0
        self.dropped_without_config = 0

    def on_surface_destroyed(self) -> None:
        self.surface_ready = False

    def on_surface_created(self) -> None:
        self.surface_ready = True
        if self.configured:
            self.idr_requests.append(encode_request_idr(2))

    def on_pause(self) -> None:
        self.backgrounded = True
        self.surface_ready = False

    def on_resume(self) -> None:
        self.backgrounded = False
        self.surface_ready = True
        self.idr_requests.append(encode_request_idr(3))

    def inject_codec_exception(self) -> None:
        self.codec_healthy = False
        self.configured = False
        self.idr_requests.append(encode_request_idr(4))

    def on_video_config(self, cfg_payload: bytes) -> None:
        from harness.crypto_proto import decode_video_config

        cfg = decode_video_config(cfg_payload)
        if cfg["codec_id"] not in (0, 1, 2):
            raise ProtocolError(f"Unsupported codec_id={cfg['codec_id']}")
        self.configured = True
        self.codec_healthy = True

    def on_video_frame(self, nal: bytes, is_idr: bool) -> bool:
        if not self.configured:
            self.dropped_without_config += 1
            self.idr_requests.append(encode_request_idr(1))
            return False
        if not self.surface_ready or self.backgrounded:
            return False
        # Validate Annex-B start code & known H264 NAL type (1=non-IDR, 5=IDR, 7=SPS, 8=PPS)
        if len(nal) < 5 or not (nal.startswith(b"\x00\x00\x00\x01") or nal.startswith(b"\x00\x00\x01")):
            self.idr_requests.append(encode_request_idr(1))
            return False
        sc_len = 4 if nal.startswith(b"\x00\x00\x00\x01") else 3
        nal_type = nal[sc_len] & 0x1F
        if nal_type not in (1, 5, 7, 8):
            self.idr_requests.append(encode_request_idr(1))
            return False
        if not self.codec_healthy and not is_idr:
            return False
        if is_idr:
            self.codec_healthy = True
        self.rendered_frames += 1
        return True


class CursorCacheModel:
    """Contract model of Android LocalCursorOverlay LRU cache & hotspot clamping."""

    def __init__(self, capacity: int = 64) -> None:
        self.capacity = capacity
        self.cache: OrderedDict[int, tuple[int, int, int, int, bytes]] = OrderedDict()
        self.current_pos: tuple[int, int] | None = None
        self.visible = False
        self.active_hash = 0

    def on_cursor_image(
        self, cursor_hash: int, width: int, height: int, hx: int, hy: int, rgba: bytes
    ) -> None:
        if width <= 0 or height <= 0 or len(rgba) != width * height * 4:
            raise ProtocolError("Invalid CURSOR_IMAGE RGBA dimensions")
        clamped_hx = max(0, min(width - 1, hx))
        clamped_hy = max(0, min(height - 1, hy))
        if cursor_hash in self.cache:
            self.cache.move_to_end(cursor_hash)
        self.cache[cursor_hash] = (width, height, clamped_hx, clamped_hy, rgba)
        while len(self.cache) > self.capacity:
            self.cache.popitem(last=False)

    def on_cursor_state(self, visible: bool, x: int, y: int, cursor_hash: int) -> dict[str, Any]:
        self.visible = visible
        self.current_pos = (max(0, min(65535, x)), max(0, min(65535, y)))
        self.active_hash = cursor_hash
        entry = self.cache.get(cursor_hash)
        if entry is not None:
            self.cache.move_to_end(cursor_hash)
            return {"used_fallback": False, "hotspot": (entry[2], entry[3]), "pos": self.current_pos}
        return {"used_fallback": True, "hotspot": (0, 0), "pos": self.current_pos}


class TouchEngineModel:
    """Contract model of Android TouchEngine clamping, zoom bounds, truncation, and mode switch."""

    def __init__(self, max_scale: float = 5.0) -> None:
        self.max_scale = max_scale
        self.scale = 1.0
        self.pan_x = 0.0
        self.pan_y = 0.0
        self.mode = "trackpad"
        self.active_pointers: dict[int, tuple[int, int]] = {}
        self.pressed_buttons: set[int] = set()

    def pinch(self, factor: float, span: float) -> float:
        if span <= 0.0 or not math.isfinite(factor):
            return self.scale
        self.scale = max(1.0, min(self.max_scale, self.scale * factor))
        return self.scale

    def pan(self, dx: float, dy: float) -> tuple[float, float]:
        if not (math.isfinite(dx) and math.isfinite(dy)):
            return self.pan_x, self.pan_y
        max_pan = max(0.0, 1.0 - (1.0 / self.scale))
        self.pan_x = max(0.0, min(max_pan, self.pan_x + dx))
        self.pan_y = max(0.0, min(max_pan, self.pan_y + dy))
        return self.pan_x, self.pan_y

    def view_to_host(self, norm_x: float, norm_y: float) -> tuple[int, int]:
        if not (math.isfinite(norm_x) and math.isfinite(norm_y)) or self.scale <= 0.0:
            return 0, 0
        hx = (norm_x / self.scale) + self.pan_x
        hy = (norm_y / self.scale) + self.pan_y
        ix = max(0, min(65535, int(round(hx * 65535.0))))
        iy = max(0, min(65535, int(round(hy * 65535.0))))
        return ix, iy

    def encode_direct_pointers(self, pointers: list[tuple[int, int, float, float]]) -> bytes:
        truncated = pointers[:10]
        pts: list[TouchPoint] = []
        for pid, phase, nx, ny in truncated:
            ix, iy = self.view_to_host(nx, ny)
            pts.append(TouchPoint(pointer_id=pid, phase=phase, x=ix, y=iy))
            if phase in (0, 1, 2):
                self.active_pointers[pid] = (ix, iy)
            elif phase in (3, 4):
                self.active_pointers.pop(pid, None)
        return encode_touch_event(pts)

    def switch_mode(self, new_mode: str) -> list[tuple[int, bytes]]:
        emitted: list[tuple[int, bytes]] = []
        for btn in sorted(self.pressed_buttons):
            emitted.append((FrameType.MOUSE_BUTTON, encode_mouse_button(btn, False)))
        self.pressed_buttons.clear()
        if self.active_pointers:
            cancel_pts = [
                TouchPoint(pointer_id=pid, phase=3, x=xy[0], y=xy[1])
                for pid, xy in list(self.active_pointers.items())[:10]
            ]
            emitted.append((FrameType.TOUCH_EVENT, encode_touch_event(cancel_pts)))
            self.active_pointers.clear()
        self.mode = new_mode
        return emitted


class OrbAndImeModel:
    """Contract model of Floating Orb clamping, IME composing/commit, and shortcut release."""

    def __init__(self, screen_w: int = 1080, screen_h: int = 2400, orb_size: int = 120) -> None:
        self.screen_w = screen_w
        self.screen_h = screen_h
        self.orb_size = orb_size
        self.orb_x = screen_w - orb_size
        self.orb_y = screen_h - orb_size
        self.composing_text = ""

    def rotate(self, new_w: int, new_h: int) -> tuple[int, int]:
        self.screen_w = new_w
        self.screen_h = new_h
        self.orb_x = max(0, min(new_w - self.orb_size, self.orb_x))
        self.orb_y = max(0, min(new_h - self.orb_size, self.orb_y))
        return self.orb_x, self.orb_y

    def ime_set_composing(self, text: str) -> list[bytes]:
        self.composing_text = text
        return []  # Composing pre-edit MUST NOT emit UNICODE_TEXT

    def ime_commit(self, text: str) -> list[bytes]:
        self.composing_text = ""
        if not text:
            return []
        return [encode_unicode_text(text)]

    def trigger_shortcut_combo(
        self, keys: list[tuple[int, int, int]], cancel_mid_press: bool = False
    ) -> list[tuple[bool, bytes]]:
        events: list[tuple[bool, bytes]] = []
        pressed: list[tuple[int, int, int]] = []
        for sc, vk, mods in keys:
            events.append((True, encode_key_event(sc, vk, True, mods)))
            pressed.append((sc, vk, mods))
            if cancel_mid_press and len(pressed) == 1:
                break
        for sc, vk, mods in reversed(pressed):
            events.append((False, encode_key_event(sc, vk, False, 0)))
        return events


class UdpBlockedError(RuntimeError):
    """Raised when UDP/QUIC probing fails under ForceQuic or Auto fallback."""


class InvalidTransportModeError(ProtocolError, ValueError):
    """Raised when an invalid transport mode string or enum ID is provided."""


_VALID_MODES: dict[str, str] = {
    "auto": "auto",
    "force_wss": "force_wss",
    "forcewss": "force_wss",
    "force_quic": "force_quic",
    "forcequic": "force_quic",
}
_VALID_MODE_IDS: dict[int, str] = {
    0: "auto",
    1: "force_wss",
    2: "force_quic",
}


def parse_transport_mode(mode: str | int) -> str:
    if isinstance(mode, bool):
        raise InvalidTransportModeError(f"Invalid TransportMode bool: {mode!r}")
    if isinstance(mode, int):
        if mode not in _VALID_MODE_IDS:
            raise InvalidTransportModeError(f"Unknown TransportMode enum id: {mode}")
        return _VALID_MODE_IDS[mode]
    if isinstance(mode, str):
        norm = _VALID_MODES.get(mode.strip().lower())
        if norm is not None:
            return norm
    raise InvalidTransportModeError(f"Invalid transport mode: {mode!r}")


class TransportSelector:
    """Contract transport selector exercising sim-net, probe-rs QUIC, and WssDualClient."""

    def __init__(self, cache_ttl_s: float = 600.0) -> None:
        self.cache_ttl_s = cache_ttl_s
        self.wss_fallback_cached_at: float | None = None
        self.cached_net_epoch: int = 0
        self.probe_calls: int = 0
        self.wss_attempts: int = 0
        self.quic_attempts: int = 0

    def _probe_quic_path(
        self,
        relay: RelayClient,
        sim_net: SimNetClient,
        quic_addr: str | None,
        timeout_ms: int = 250,
    ) -> None:
        try:
            probe = sim_net.probe_udp()
            if not probe.get("ok"):
                raise UdpBlockedError("sim-net reported UDP blocked")
        except httpx.HTTPStatusError as exc:
            raise UdpBlockedError(f"UDP probe blocked ({exc.response.status_code})") from exc

        if quic_addr:
            info = relay.get_config()
            ep = RelayEndpointConfig.from_uri(info["cfg_uri"])
            cmd = [
                "quic-probe",
                "--addr",
                quic_addr,
                "--server-name",
                "localhost",
                "--room-id",
                info.get("room_id") or getattr(relay, "default_room_id", None) or "0123456789abcdef",
                "--relay-token",
                info["relay_token"],
                "--conn-id",
                "1",
                "--timeout-ms",
                str(timeout_ms),
            ]
            if ep.tls_sha256 is not None:
                cmd.extend(["--tls-sha256-hex", ep.tls_sha256.hex()])
            else:
                cmd.append("--insecure-local")
            try:
                relay.run_probe_rs(cmd, timeout_s=5.0)
            except RuntimeError as exc:
                raise UdpBlockedError(f"QUIC probe failed: {exc}") from exc

    async def connect(
        self,
        relay: RelayClient,
        sim_net: SimNetClient,
        *,
        mode: str | int = "auto",
        quic_addr: str | None = None,
        conn_id: int = 1,
        now_s: float = 0.0,
        net_epoch: int = 0,
    ) -> tuple[str, WssDualClient | None]:
        norm_mode = parse_transport_mode(mode)

        if norm_mode == "force_wss":
            self.wss_attempts += 1
            client = relay.make_wss_client(conn_id=conn_id)
            st, _ = await asyncio.wait_for(client.connect_control_paired(), timeout=3.0)
            if st != RelayStatus.PEER_PAIRED:
                await client.close()
                raise RuntimeError(f"Unexpected WSS status: {st}")
            return "wss", client

        if norm_mode == "force_quic":
            self.quic_attempts += 1
            self.probe_calls += 1
            self._probe_quic_path(relay, sim_net, quic_addr)
            if getattr(relay.config, "mode", "self-test") == "live" and quic_addr:
                return "quic", None
            raise RuntimeError("QUIC data plane requires --mode live relay-server")

        # Auto mode with 10-minute WSS fallback cache & network epoch invalidation
        cache_valid = (
            self.wss_fallback_cached_at is not None
            and net_epoch == self.cached_net_epoch
            and (now_s - self.wss_fallback_cached_at) < self.cache_ttl_s
        )
        if cache_valid:
            self.wss_attempts += 1
            client = relay.make_wss_client(conn_id=conn_id)
            st, _ = await asyncio.wait_for(client.connect_control_paired(), timeout=3.0)
            if st != RelayStatus.PEER_PAIRED:
                await client.close()
                raise RuntimeError(f"Unexpected cached WSS status: {st}")
            return "wss_cached", client

        self.quic_attempts += 1
        self.probe_calls += 1
        try:
            self._probe_quic_path(relay, sim_net, quic_addr)
        except UdpBlockedError:
            self.wss_fallback_cached_at = now_s
            self.cached_net_epoch = net_epoch
            self.wss_attempts += 1
            client = relay.make_wss_client(conn_id=conn_id)
            st, _ = await asyncio.wait_for(client.connect_control_paired(), timeout=3.0)
            if st != RelayStatus.PEER_PAIRED:
                await client.close()
                raise RuntimeError(f"Unexpected fallback WSS status: {st}")
            return "wss_fallback", client
        if getattr(relay.config, "mode", "self-test") == "live" and quic_addr:
            return "quic", None
        raise RuntimeError("Unexpected QUIC success without live endpoint")


async def ffi_connect_session(
    cfg_uri: str,
    mode_id: int | str,
    relay: RelayClient,
    sim_net: SimNetClient,
    *,
    conn_id: int = 1,
    quic_addr: str | None = None,
) -> tuple[str, WssDualClient | None]:
    """UniFFI SessionController config + TransportMode validation boundary."""
    RelayEndpointConfig.from_uri(cfg_uri)
    parse_transport_mode(mode_id)
    selector = TransportSelector()
    return await selector.connect(relay, sim_net, mode=mode_id, quic_addr=quic_addr, conn_id=conn_id)


class VideoConfigValidator:
    """Protocol/media pipeline boundary validator for VIDEO_CONFIG payloads."""

    SUPPORTED_CODECS = frozenset({0, 1, 2})  # 0=H264, 1=HEVC, 2=AV1
    MAX_WIDTH = 16384
    MAX_HEIGHT = 16384
    MAX_FPS = 240

    @classmethod
    def validate(cls, buf: bytes) -> dict[str, Any]:
        cfg = decode_video_config(buf)
        if cfg["codec_id"] not in cls.SUPPORTED_CODECS:
            raise ProtocolError(f"Unsupported VIDEO_CONFIG codec_id={cfg['codec_id']:#x}")
        if cfg["width"] > cls.MAX_WIDTH or cfg["height"] > cls.MAX_HEIGHT:
            raise ProtocolError(
                f"VIDEO_CONFIG resolution out of bounds: {cfg['width']}x{cfg['height']}"
            )
        if cfg["fps"] > cls.MAX_FPS:
            raise ProtocolError(f"VIDEO_CONFIG fps out of bounds: {cfg['fps']} > {cls.MAX_FPS}")
        return cfg


class DisplayConfigValidator:
    """Protocol/host DisplayManager boundary validator for DISPLAY_CONFIG payloads."""

    MIN_WIDTH = 320
    MIN_HEIGHT = 240
    MAX_WIDTH = 16384
    MAX_HEIGHT = 16384
    MAX_FPS = 240

    @classmethod
    def validate(cls, buf: bytes) -> dict[str, Any]:
        cfg = decode_display_config(buf)
        w, h, fps = cfg["target_width"], cfg["target_height"], cfg["fps"]
        if not (cls.MIN_WIDTH <= w <= cls.MAX_WIDTH and cls.MIN_HEIGHT <= h <= cls.MAX_HEIGHT):
            raise ProtocolError(f"Unsupported DISPLAY_CONFIG resolution: {w}x{h}")
        if not (1 <= fps <= cls.MAX_FPS):
            raise ProtocolError(f"Unsupported DISPLAY_CONFIG fps: {fps}")
        return cfg


class ControlDispatcherGuard:
    """Host ControlDispatcher size & payload validator."""

    MAX_UNICODE_BYTES = 65536
    MAX_CURSOR_RGBA_BYTES = 65536

    @classmethod
    def validate(cls, frame_type: int, payload: bytes) -> Any:
        if frame_type == FrameType.UNICODE_TEXT:
            text = decode_unicode_text(payload)
            utf8_len = len(text.encode("utf-8"))
            if utf8_len > cls.MAX_UNICODE_BYTES:
                raise ProtocolError(
                    f"UNICODE_TEXT exceeds 64KB limit: {utf8_len} > {cls.MAX_UNICODE_BYTES}"
                )
            return text
        if frame_type == FrameType.CURSOR_IMAGE:
            img = decode_cursor_image(payload)
            if len(img["rgba"]) > cls.MAX_CURSOR_RGBA_BYTES:
                raise ProtocolError(
                    f"CURSOR_IMAGE RGBA exceeds 64KB limit: {len(img['rgba'])} > {cls.MAX_CURSOR_RGBA_BYTES}"
                )
            return img
        raise ProtocolError(f"Unsupported frame_type for ControlDispatcherGuard: {frame_type:#x}")


class DisplayManagerSessionGuard:
    """Session-lifecycle watcher that restores Host display state upon disconnect."""

    def __init__(self, host: HostClient, poll_interval_s: float = 0.01) -> None:
        self.host = host
        self.poll_interval_s = poll_interval_s
        self.initial_display = dict(host.get_state()["display_config"])
        self.active_event = asyncio.Event()
        self.restored_event = asyncio.Event()
        self._task: asyncio.Task[None] | None = None
        self._saw_active = False

    async def _watch_loop(self) -> None:
        while not self.restored_event.is_set():
            state = await asyncio.to_thread(self.host.get_state)
            active = int(state.get("active_sessions", 0))
            if active > 0:
                self._saw_active = True
                self.active_event.set()
            elif self._saw_active and active == 0:
                await asyncio.to_thread(self.host.set_display, **self.initial_display)
                self.restored_event.set()
                return
            await asyncio.sleep(self.poll_interval_s)

    async def __aenter__(self) -> DisplayManagerSessionGuard:
        self._task = asyncio.create_task(self._watch_loop())
        return self

    async def __aexit__(self, exc_type: object, exc: object, tb: object) -> None:
        if self._task is not None:
            self._task.cancel()
            with suppress(asyncio.CancelledError):
                await self._task
            self._task = None
