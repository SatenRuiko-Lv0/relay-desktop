"""Shared non-test helpers for Tier 3 pairwise integration tests (`T3-01` .. `T3-32`)."""

from __future__ import annotations

import asyncio
import hashlib
import itertools
import math
import os
import re
import secrets
import threading
import time
import xml.etree.ElementTree as ET
from collections import deque
from dataclasses import dataclass
from typing import Any, Callable, Coroutine, TypeVar

from harness.crypto_proto import (
    CHANNEL_CONTROL,
    CHANNEL_MEDIA,
    DIR_C2H,
    DIR_H2C,
    FLAG_VIDEO_IDR,
    ROLE_CLIENT,
    ROLE_HOST,
    AeadChannelDirection,
    FrameHeader,
    FrameType,
    RelayEndpointConfig,
    RelayPairingUri,
    RelayStatus,
    SessionKeys,
    WssDualClient,
    compute_auth_hello_transcript,
    compute_challenge_mac,
    compute_confirm_mac,
    compute_device_id,
    compute_full_transcript,
    decode_auth_confirm,
    decode_auth_hello,
    decode_mode_a,
    derive_session_keys,
    ed25519_verify,
    encode_auth_challenge,
    encode_mode_a,
    generate_ed25519_keypair,
    generate_x25519_keypair,
    x25519_shared_secret,
)
from harness.live_stack import (
    LiveRelayClient,
    LiveStack,
    _allocate_spaced_ports,
    build_emulator_pair_uri,
    find_android_apk,
    launch_and_wait_android_ready,
    wait_android_stream_ready,
)

T = TypeVar("T")

_CONN_LOCK = threading.Lock()
_CONN_COUNTER = itertools.count(3000)


def next_conn_id() -> int:
    with _CONN_LOCK:
        return next(_CONN_COUNTER)


def run_async(coro: Coroutine[Any, Any, T], timeout_s: float = 20.0) -> T:
    """Execute an async coroutine with a hard asyncio.wait_for deadline."""
    async def _wrapped() -> T:
        return await asyncio.wait_for(coro, timeout=timeout_s)

    return asyncio.run(_wrapped())


def reset_sim_net(ctx: Any) -> None:
    """Reset both sim-net legs to zero-impairment baseline."""
    for leg in ("leg_a", "leg_b"):
        ctx.sim_net.set_impairment(
            leg,
            rtt_ms=0.0,
            jitter_ms=0.0,
            bandwidth_kbps=0,
            loss_pct=0.0,
            udp_block=False,
            link_cut=False,
        )


def wait_link_cut_clear(ctx: Any, timeout_s: float = 6.0) -> None:
    """Poll sim-net status until link_cut is False on both legs."""
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        st = ctx.sim_net.status()
        legs = st.get("legs", {})
        if not legs.get("leg_a", {}).get("link_cut") and not legs.get("leg_b", {}).get("link_cut"):
            return
        time.sleep(0.05)
    raise TimeoutError("sim-net link_cut did not clear within timeout")


def restore_display_defaults(ctx: Any) -> None:
    """Restore mock/live host display config to baseline 1920x1080@60, privacy=False."""
    ctx.host.set_display(
        target_width=1920,
        target_height=1080,
        fps=60,
        privacy_screen=False,
        virtual_display=False,
    )


async def pair_device(
    ctx: Any,
    *,
    device_name: str = "T3-Device",
    timeout_s: float = 8.0,
) -> tuple[bytes, bytes, str, bytes]:
    """Create a one-time pairing slot, pair a fresh Ed25519 identity, and return (priv, pub, dev_id, trust_secret)."""
    pairing = ctx.host.create_pairing()
    pair_uri = RelayPairingUri.from_uri(pairing["pair_uri"])
    priv, pub = generate_ed25519_keypair()
    dev_id = compute_device_id(pub)
    client = ctx.relay.make_wss_client(conn_id=next_conn_id())
    try:
        status, _ = await asyncio.wait_for(
            client.connect_control_paired(timeout_s=timeout_s), timeout=timeout_s
        )
        assert status == RelayStatus.PEER_PAIRED, f"Expected PEER_PAIRED, got {status}"
        trust_secret = await asyncio.wait_for(
            client.perform_pairing(
                pair_uri.pairing_code,
                priv,
                pub,
                device_name,
                expected_host_pub=pair_uri.host_id_pub,
            ),
            timeout=timeout_s,
        )
        return priv, pub, dev_id, trust_secret
    finally:
        await client.close()


async def connect_authenticated_session(
    ctx: Any,
    priv: bytes,
    pub: bytes,
    trust_secret: bytes,
    *,
    conn_id: int | None = None,
    bind_media: bool = True,
    consume_initial_media: bool = True,
    timeout_s: float = 8.0,
) -> tuple[WssDualClient, SessionKeys, list[tuple[int, FrameHeader, bytes]]]:
    """Open Control (+ optional Media), run 2-RTT E2EE auth, and return (client, keys, initial_media_frames)."""
    cid = conn_id if conn_id is not None else next_conn_id()
    client = ctx.relay.make_wss_client(conn_id=cid)
    try:
        st, _ = await asyncio.wait_for(
            client.connect_control_paired(timeout_s=timeout_s), timeout=timeout_s
        )
        assert st == RelayStatus.PEER_PAIRED, f"Expected PEER_PAIRED, got {st}"
        keys = await asyncio.wait_for(
            client.perform_e2ee_auth(priv, pub, trust_secret),
            timeout=timeout_s,
        )
        init_frames: list[tuple[int, FrameHeader, bytes]] = []
        if bind_media:
            m_st, _ = await asyncio.wait_for(client.connect_media(timeout_s=timeout_s), timeout=timeout_s)
            assert m_st == RelayStatus.MEDIA_BOUND, f"Expected MEDIA_BOUND, got {m_st}"
            if consume_initial_media:
                f1 = await asyncio.wait_for(client.recv_media_frame(), timeout=timeout_s)
                f2 = await asyncio.wait_for(client.recv_media_frame(), timeout=timeout_s)
                init_frames.extend([f1, f2])
        return client, keys, init_frames
    except Exception:
        await client.close()
        raise


async def recv_until_idr(
    client: WssDualClient, *, max_frames: int = 48, timeout_s: float = 4.0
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
    max_frames: int = 32,
    timeout_s: float = 4.0,
) -> tuple[int, FrameHeader, bytes]:
    """Drain Mode B control frames until one matches `frame_type` and optional `predicate`."""
    for _ in range(max_frames):
        nonce, hdr, body = await asyncio.wait_for(client.recv_control_frame(), timeout=timeout_s)
        if hdr.frame_type == frame_type and (predicate is None or predicate(hdr, body)):
            return nonce, hdr, body
    raise AssertionError(f"Did not receive control frame {frame_type:#x} within {max_frames} frames")


async def wait_host_state(
    host: Any,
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


def dump_ui_xml_retry(android: Any, *, timeout_s: float = 5.0) -> str:
    """Call `android.dump_ui_xml()` retrying transient `UiTestAutomationBridge` errors."""
    from harness.android_adb import AndroidInfraError

    deadline = time.monotonic() + timeout_s
    last_err: Exception | None = None
    while time.monotonic() < deadline:
        try:
            return android.dump_ui_xml()
        except AndroidInfraError as exc:
            last_err = exc
            time.sleep(0.25)
    raise last_err or AndroidInfraError("dump_ui_xml timed out")


def wait_ui_node_center(
    android: Any,
    *,
    content_desc: str | None = None,
    text: str | None = None,
    text_contains: str | None = None,
    class_name: str | None = None,
    timeout_s: float = 5.0,
) -> tuple[int, int]:
    """Poll `dump_ui_xml()` until matching node appears and return its `(x, y)` center."""
    from harness.android_adb import AndroidInfraError

    deadline = time.monotonic() + timeout_s
    last_err: Exception | None = None
    while time.monotonic() < deadline:
        try:
            xml = android.dump_ui_xml()
            return find_ui_node_center(
                xml,
                content_desc=content_desc,
                text=text,
                text_contains=text_contains,
                class_name=class_name,
            )
        except (AndroidInfraError, AssertionError) as exc:
            last_err = exc
            time.sleep(0.25)
    raise last_err or AssertionError("wait_ui_node_center timed out")


def find_ui_node_center(
    ui_xml: str,
    *,
    content_desc: str | None = None,
    text: str | None = None,
    text_contains: str | None = None,
    class_name: str | None = None,
) -> tuple[int, int]:
    """Locate a UIAutomator XML node and return the pixel center `(x, y)` of its bounds."""
    root = ET.fromstring(ui_xml)
    for node in root.iter("node"):
        if content_desc is not None and node.attrib.get("content-desc") != content_desc:
            continue
        if text is not None and node.attrib.get("text") != text:
            continue
        if text_contains is not None and text_contains not in node.attrib.get("text", ""):
            continue
        if class_name is not None and node.attrib.get("class") != class_name:
            continue
        bounds = node.attrib.get("bounds", "")
        m = re.match(r"\[(\d+),(\d+)\]\[(\d+),(\d+)\]", bounds)
        if m:
            x1, y1, x2, y2 = map(int, m.groups())
            return (x1 + x2) // 2, (y1 + y2) // 2
    raise AssertionError(
        f"UI node not found (content_desc={content_desc!r}, text={text!r}, "
        f"text_contains={text_contains!r}, class_name={class_name!r})"
    )


async def open_external_bridge(
    ctx: Any,
    *,
    room_id: str | None = None,
    conn_id: int | None = None,
    bind_media: bool = True,
    timeout_s: float = 8.0,
) -> tuple[WssDualClient, WssDualClient, SessionKeys]:
    """Establish an external ROLE_HOST <-> ROLE_CLIENT relay bridge with real 2-RTT E2EE keys."""
    info = ctx.relay.get_config()
    ep = RelayEndpointConfig.from_uri(info["cfg_uri"])
    rid = room_id or f"ext_{secrets.token_hex(6)}"
    cid = conn_id if conn_id is not None else next_conn_id()

    if getattr(ctx.relay, "via_sim_net", False):
        host_ws = ctx.relay.make_wss_client(room_id=rid, conn_id=cid, role=ROLE_HOST, leg="leg_a")
        cli_ws = ctx.relay.make_wss_client(room_id=rid, conn_id=cid, role=ROLE_CLIENT, leg="leg_b")
    else:
        host_ws = WssDualClient(
            ep.wss_url,
            rid,
            ep.relay_token,
            conn_id=cid,
            tls_sha256=ep.tls_sha256,
            allow_insecure_local=ep.allow_insecure_local,
            role=ROLE_HOST,
        )
        cli_ws = WssDualClient(
            ep.wss_url,
            rid,
            ep.relay_token,
            conn_id=cid,
            tls_sha256=ep.tls_sha256,
            allow_insecure_local=ep.allow_insecure_local,
            role=ROLE_CLIENT,
        )
    try:
        h_st, _ = await asyncio.wait_for(host_ws.connect_control(timeout_s=timeout_s), timeout=timeout_s)
        assert h_st == RelayStatus.REGISTERED_WAITING, f"Expected REGISTERED_WAITING, got {h_st}"
        c_st, _ = await asyncio.wait_for(cli_ws.connect_control(timeout_s=timeout_s), timeout=timeout_s)
        assert c_st == RelayStatus.PEER_PAIRED, f"Expected PEER_PAIRED for client, got {c_st}"

        # Host receives PEER_PAIRED notification when client joins
        from harness.crypto_proto import decode_relay_reply

        raw_paired = await asyncio.wait_for(host_ws.ws_ctrl.recv(), timeout=timeout_s)
        h_paired_st, _ = decode_relay_reply(bytes(raw_paired))
        assert h_paired_st == RelayStatus.PEER_PAIRED

        # Run 2-RTT Mode A auth across the opaque relay bridge
        c_priv, c_pub = generate_ed25519_keypair()
        _, host_id_pub = generate_ed25519_keypair()
        trust_secret = os.urandom(32)
        dev_id = compute_device_id(c_pub)
        e_c_priv, e_c_pub = generate_x25519_keypair()
        nonce_c = os.urandom(32)
        sig_c = b""
        from harness.crypto_proto import ed25519_sign, encode_auth_confirm, encode_auth_hello

        sig_c = ed25519_sign(c_priv, compute_auth_hello_transcript(e_c_pub, nonce_c, rid))
        hello_wire = encode_mode_a(
            FrameType.AUTH_HELLO,
            encode_auth_hello(dev_id, c_pub, e_c_pub, nonce_c, "H264,1920x1080,60", sig_c),
        )
        await cli_ws.ws_ctrl.send(hello_wire)

        raw_hello = await asyncio.wait_for(host_ws.ws_ctrl.recv(), timeout=timeout_s)
        hhdr, hbody = decode_mode_a(bytes(raw_hello), channel=CHANNEL_CONTROL)
        assert hhdr.frame_type == FrameType.AUTH_HELLO
        hello = decode_auth_hello(hbody)
        assert ed25519_verify(
            hello["client_id_pub"],
            compute_auth_hello_transcript(hello["e_c_pub"], hello["nonce_c"], rid),
            hello["sig_c"],
        )

        e_h_priv, e_h_pub = generate_x25519_keypair()
        nonce_h = os.urandom(32)
        h_shared = x25519_shared_secret(e_h_priv, hello["e_c_pub"])
        h_keys = derive_session_keys(h_shared, trust_secret, hello["nonce_c"], nonce_h)
        h_transcript = compute_full_transcript(
            rid,
            hello["client_device_id"],
            hello["client_id_pub"],
            host_id_pub,
            hello["e_c_pub"],
            hello["nonce_c"],
            e_h_pub,
            nonce_h,
        )
        mac_h = compute_challenge_mac(h_keys.master, h_transcript)
        await host_ws.ws_ctrl.send(
            encode_mode_a(FrameType.AUTH_CHALLENGE, encode_auth_challenge(e_h_pub, nonce_h, host_id_pub, mac_h))
        )

        raw_chal = await asyncio.wait_for(cli_ws.ws_ctrl.recv(), timeout=timeout_s)
        chdr, cbody = decode_mode_a(bytes(raw_chal), channel=CHANNEL_CONTROL)
        assert chdr.frame_type == FrameType.AUTH_CHALLENGE
        from harness.crypto_proto import decode_auth_challenge

        chal = decode_auth_challenge(cbody)
        c_shared = x25519_shared_secret(e_c_priv, chal["e_h_pub"])
        c_keys = derive_session_keys(c_shared, trust_secret, nonce_c, chal["nonce_h"])
        assert c_keys == h_keys
        c_transcript = compute_full_transcript(
            rid,
            dev_id,
            c_pub,
            chal["host_id_pub"],
            e_c_pub,
            nonce_c,
            chal["e_h_pub"],
            chal["nonce_h"],
        )
        mac_c = compute_confirm_mac(c_keys.master, c_transcript)
        await cli_ws.ws_ctrl.send(encode_mode_a(FrameType.AUTH_CONFIRM, encode_auth_confirm(mac_c)))

        raw_conf = await asyncio.wait_for(host_ws.ws_ctrl.recv(), timeout=timeout_s)
        cfhdr, cfbody = decode_mode_a(bytes(raw_conf), channel=CHANNEL_CONTROL)
        assert cfhdr.frame_type == FrameType.AUTH_CONFIRM
        assert decode_auth_confirm(cfbody) == compute_confirm_mac(h_keys.master, h_transcript)

        host_ws.keys = h_keys
        host_ws.send_ctrl = AeadChannelDirection(h_keys.k_h2c_ctrl, CHANNEL_CONTROL, DIR_H2C)
        host_ws.recv_ctrl = AeadChannelDirection(h_keys.k_c2h_ctrl, CHANNEL_CONTROL, DIR_C2H)
        host_ws.send_media = AeadChannelDirection(h_keys.k_h2c_media, CHANNEL_MEDIA, DIR_H2C)
        host_ws.recv_media = AeadChannelDirection(h_keys.k_c2h_media, CHANNEL_MEDIA, DIR_C2H)

        cli_ws.keys = c_keys
        cli_ws.send_ctrl = AeadChannelDirection(c_keys.k_c2h_ctrl, CHANNEL_CONTROL, DIR_C2H)
        cli_ws.recv_ctrl = AeadChannelDirection(c_keys.k_h2c_ctrl, CHANNEL_CONTROL, DIR_H2C)
        cli_ws.send_media = AeadChannelDirection(c_keys.k_c2h_media, CHANNEL_MEDIA, DIR_C2H)
        cli_ws.recv_media = AeadChannelDirection(c_keys.k_h2c_media, CHANNEL_MEDIA, DIR_H2C)

        if bind_media:
            hm_st, _ = await asyncio.wait_for(host_ws.connect_media(timeout_s=timeout_s), timeout=timeout_s)
            cm_st, _ = await asyncio.wait_for(cli_ws.connect_media(timeout_s=timeout_s), timeout=timeout_s)
            assert hm_st in (RelayStatus.REGISTERED_WAITING, RelayStatus.MEDIA_BOUND), (
                f"Unexpected host media status: {hm_st}"
            )
            assert cm_st == RelayStatus.MEDIA_BOUND, f"Unexpected client media status: {cm_st}"

        return host_ws, cli_ws, c_keys
    except Exception:
        await host_ws.close()
        await cli_ws.close()
        raise


# ---------------------------------------------------------------------------
# Behavioral Pipeline & Geometry Reference Models (Opaque-Box Self-Test)
# ---------------------------------------------------------------------------

@dataclass(frozen=True)
class CapturedFrame:
    seq: int
    timestamp_us: int
    raw_bytes: bytes
    content_hash: bytes


def generate_color_bar_frame(seq: int, timestamp_us: int, width: int = 64, height: int = 32) -> CapturedFrame:
    """Deterministic synthetic RGB color-bar frame with embedded seq & timestamp header."""
    bar = bytearray()
    for x in range(width):
        if x < width // 3:
            bar.extend((220, 30, 30))
        elif x < (2 * width) // 3:
            bar.extend((30, 220, 30))
        else:
            bar.extend((30, 30, 220))
    # Embed moving stripe & seq bytes so consecutive motion frames differ
    stripe_x = seq % width
    bar[stripe_x * 3 : stripe_x * 3 + 3] = bytes([(seq * 17) & 0xFF, (seq * 31) & 0xFF, 240])
    payload = bytes(bar) * height + seq.to_bytes(4, "big") + timestamp_us.to_bytes(8, "big")
    digest = hashlib.sha256(bytes(bar) * height).digest()
    return CapturedFrame(seq=seq, timestamp_us=timestamp_us, raw_bytes=payload, content_hash=digest)


class BoundedChannel:
    """Bounded single-direction queue (`cap=2`) with drop-oldest semantics."""

    def __init__(self, capacity: int = 2) -> None:
        if capacity <= 0:
            raise ValueError("capacity must be > 0")
        self.capacity = capacity
        self._buf: deque[Any] = deque()
        self.produced = 0
        self.consumed = 0
        self.dropped = 0

    @property
    def depth(self) -> int:
        return len(self._buf)

    def push(self, item: Any) -> Any | None:
        evicted = None
        self.produced += 1
        if len(self._buf) >= self.capacity:
            evicted = self._buf.popleft()
            self.dropped += 1
        self._buf.append(item)
        return evicted

    def pop(self) -> Any | None:
        if not self._buf:
            return None
        item = self._buf.popleft()
        self.consumed += 1
        return item


class StaticSkipEncoder:
    """Encodes frame 0 and changed frames; skips byte-identical static frames."""

    def __init__(self) -> None:
        self._last_pixel_hash: bytes | None = None
        self.encoded_count = 0
        self.skipped_count = 0

    def encode(self, frame: CapturedFrame, *, force_idr: bool = False) -> tuple[bool, bytes] | None:
        if not force_idr and self._last_pixel_hash is not None and frame.content_hash == self._last_pixel_hash:
            self.skipped_count += 1
            return None
        self._last_pixel_hash = frame.content_hash
        is_idr = force_idr or (self.encoded_count == 0)
        self.encoded_count += 1
        nal_type = 0x65 if is_idr else 0x41
        nal = b"\x00\x00\x00\x01" + bytes([nal_type]) + frame.seq.to_bytes(4, "big") + frame.content_hash[:8]
        return is_idr, nal


class PinchZoomViewport:
    """Inverse-matrix mapper for Android TouchEngine viewport zoom/pan & mode-switch release."""

    def __init__(self, view_w: float = 1080.0, view_h: float = 1920.0, max_scale: float = 5.0) -> None:
        self.view_w = view_w
        self.view_h = view_h
        self.max_scale = max_scale
        self.scale = 1.0
        self.pan_x = 0.0
        self.pan_y = 0.0
        self.mode = "trackpad"
        self.active_buttons: set[int] = set()
        self.active_pointers: set[int] = set()

    def set_viewport(self, scale: float, pan_x: float, pan_y: float) -> None:
        if math.isnan(scale) or math.isnan(pan_x) or math.isnan(pan_y):
            raise ValueError("NaN viewport parameter")
        self.scale = max(1.0, min(self.max_scale, scale))
        self.pan_x = pan_x
        self.pan_y = pan_y

    def map_to_normalized(self, screen_x: float, screen_y: float) -> tuple[int, int]:
        if math.isnan(screen_x) or math.isnan(screen_y):
            raise ValueError("NaN screen coordinate")
        remote_x = (screen_x - self.pan_x) / self.scale
        remote_y = (screen_y - self.pan_y) / self.scale
        nx = int(round(max(0.0, min(1.0, remote_x / self.view_w)) * 65535.0))
        ny = int(round(max(0.0, min(1.0, remote_y / self.view_h)) * 65535.0))
        return max(0, min(65535, nx)), max(0, min(65535, ny))

    def switch_mode(self, new_mode: str) -> list[dict[str, Any]]:
        releases: list[dict[str, Any]] = []
        for btn in sorted(self.active_buttons):
            releases.append({"kind": "mouse_up", "button": btn})
        self.active_buttons.clear()
        for pid in sorted(self.active_pointers):
            releases.append({"kind": "touch_cancel", "pointer_id": pid})
        self.active_pointers.clear()
        self.mode = new_mode
        return releases


class LocalCursorCacheModel:
    """120Hz local cursor overlay & hash-indexed RGBA bitmap cache."""

    def __init__(self, max_entries: int = 32) -> None:
        self.max_entries = max_entries
        self.cache: dict[int, dict[str, Any]] = {}
        self.visible = True
        self.x = 32768
        self.y = 32768
        self.current_hash = 0
        self.cache_hits = 0
        self.cache_misses = 0

    def apply_state(self, visible: bool, x: int, y: int, cursor_hash: int) -> None:
        self.visible = visible
        self.x = max(0, min(65535, x))
        self.y = max(0, min(65535, y))
        self.current_hash = cursor_hash
        if cursor_hash in self.cache:
            self.cache_hits += 1
        else:
            self.cache_misses += 1

    def store_image(self, img: dict[str, Any]) -> None:
        chash = int(img["cursor_hash"])
        if len(self.cache) >= self.max_entries and chash not in self.cache:
            oldest_key = next(iter(self.cache))
            del self.cache[oldest_key]
        self.cache[chash] = img

    def apply_local_delta(self, dx_norm: int, dy_norm: int) -> tuple[int, int]:
        self.x = max(0, min(65535, self.x + dx_norm))
        self.y = max(0, min(65535, self.y + dy_norm))
        return self.x, self.y


__all__ = [
    "BoundedChannel",
    "CapturedFrame",
    "LiveRelayClient",
    "LiveStack",
    "LocalCursorCacheModel",
    "PinchZoomViewport",
    "StaticSkipEncoder",
    "_allocate_spaced_ports",
    "build_emulator_pair_uri",
    "connect_authenticated_session",
    "dump_ui_xml_retry",
    "find_android_apk",
    "find_ui_node_center",
    "generate_color_bar_frame",
    "launch_and_wait_android_ready",
    "next_conn_id",
    "open_external_bridge",
    "pair_device",
    "recv_matching_control",
    "recv_until_idr",
    "reset_sim_net",
    "restore_display_defaults",
    "run_async",
    "wait_android_stream_ready",
    "wait_host_state",
    "wait_link_cut_clear",
    "wait_ui_node_center",
]
