"""Local TLS WSS + HTTP loopback contract target for `--mode self-test`."""

from __future__ import annotations

import asyncio
import json
import os
import random
import secrets
import ssl
import tempfile
import threading
import time
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any
from urllib.parse import urlparse

import websockets

from .config import allocate_free_ports
from .crypto_proto import (
    CHANNEL_CONTROL,
    CHANNEL_MEDIA,
    DIR_C2H,
    DIR_H2C,
    FLAG_PING,
    FLAG_PONG,
    FLAG_VIDEO_IDR,
    ROLE_HOST,
    AeadChannelDirection,
    AuthRejectCode,
    FlowControllerModel,
    FrameType,
    RelayEndpointConfig,
    RelayPairingUri,
    RelayStatus,
    VideoCodec,
    compute_auth_hello_transcript,
    compute_challenge_mac,
    compute_confirm_mac,
    compute_device_id,
    compute_full_transcript,
    compute_pairing_proof_c,
    compute_pairing_proof_h,
    decode_auth_confirm,
    decode_auth_hello,
    decode_clipboard_sync,
    decode_display_config,
    decode_key_event,
    decode_media_ack,
    decode_mode_a,
    decode_mouse_button,
    decode_mouse_move_abs,
    decode_mouse_move_rel,
    decode_mouse_wheel,
    decode_pair_request,
    decode_ping_pong,
    decode_quality_config,
    decode_relay_register,
    decode_request_idr,
    decode_touch_event,
    decode_unicode_text,
    derive_pairing_trust_secret,
    derive_session_keys,
    ed25519_verify,
    encode_auth_challenge,
    encode_auth_reject,
    encode_cursor_image,
    encode_cursor_state,
    encode_mode_a,
    encode_pair_response,
    encode_ping_pong,
    encode_relay_reply,
    encode_video_config,
    encode_video_frame,
    generate_ed25519_keypair,
    generate_self_signed_ecdsa_p256_cert,
    generate_x25519_keypair,
    x25519_shared_secret,
)

# Minimal valid H.264 Annex-B SPS + PPS + IDR + P-frame synthetic byte sequences
SYNTHETIC_SPS_PPS = (
    b"\x00\x00\x00\x01\x67\x42\xc0\x1f\xd9\x00\x78\x02\x27\xe5\x40"
    b"\x00\x00\x00\x01\x68\xce\x3c\x80"
)
SYNTHETIC_IDR_NAL = b"\x00\x00\x00\x01\x65\x88\x84\x21\xa0\x01\x02\x03\x04\x05"
SYNTHETIC_P_NAL = b"\x00\x00\x00\x01\x41\x9a\x22\x10\x01\x02\x03"


@dataclass
class SimLegConfig:
    rtt_ms: float = 0.0
    jitter_ms: float = 0.0
    bandwidth_kbps: int = 0
    loss_pct: float = 0.0
    udp_block: bool = False
    link_cut: bool = False


@dataclass
class PairingSlot:
    code: str
    created_at: float
    ttl_s: float = 300.0
    attempts: int = 0
    max_attempts: int = 5
    used: bool = False


@dataclass
class TrustedDevice:
    device_id: str
    client_id_pub: bytes
    trust_secret: bytes
    device_name: str
    paired_at: float
    revoked: bool = False


@dataclass
class HostSessionState:
    conn_id: int
    device_id: str
    ws_ctrl: Any = None
    ws_media: Any = None
    send_ctrl: AeadChannelDirection | None = None
    recv_ctrl: AeadChannelDirection | None = None
    send_media: AeadChannelDirection | None = None
    recv_media: AeadChannelDirection | None = None
    media_seq: int = 1
    sent_cursor_hashes: set[int] = field(default_factory=set)


class LoopbackMockTarget:
    """Self-test loopback TLS WSS relay + sim-net + host-daemon state machine."""

    _live_mode_disallow: bool = False

    @classmethod
    def set_live_mode_guard(cls, disallow: bool) -> None:
        cls._live_mode_disallow = disallow

    def __init__(self, wss_port: int = 0, http_port: int = 0) -> None:
        if self._live_mode_disallow:
            raise RuntimeError(
                "LoopbackMockTarget instantiation is forbidden when --mode live is active!"
            )
        if wss_port <= 0 or http_port <= 0:
            p1, p2 = allocate_free_ports(2)
            self.wss_port = wss_port if wss_port > 0 else p1
            self.http_port = http_port if http_port > 0 else p2
        else:
            self.wss_port = wss_port
            self.http_port = http_port

        self._tmp_dir = tempfile.TemporaryDirectory(prefix="rp_mock_")
        self._cert_pem, self._key_pem, self.tls_sha256 = generate_self_signed_ecdsa_p256_cert()
        self._cert_path = Path(self._tmp_dir.name) / "relay.crt"
        self._key_path = Path(self._tmp_dir.name) / "relay.key"
        self._cert_path.write_bytes(self._cert_pem)
        self._key_path.write_bytes(self._key_pem)

        self.room_id = secrets.token_hex(8)
        self.relay_token = secrets.token_hex(16)
        self.quic_port = self.wss_port + 1
        self.host_id_priv, self.host_id_pub = generate_ed25519_keypair()

        # Sim-net state
        self.sim_legs: dict[str, SimLegConfig] = {
            "leg_a": SimLegConfig(),
            "leg_b": SimLegConfig(),
        }
        self.sim_stats: dict[str, int] = {
            "udp_blocked_probes": 0,
            "link_cuts": 0,
            "packets_forwarded": 0,
            "packets_dropped": 0,
        }

        # Relay & Host state
        self.pairing_slots: dict[str, PairingSlot] = {}
        self.trust_store: dict[str, TrustedDevice] = {}
        self.active_sessions: dict[int, HostSessionState] = {}
        self.active_device_conn: dict[str, int] = {}
        self.external_hosts: dict[tuple[str, int], dict[str, Any]] = {}
        self.observed_relay_records: list[dict[str, Any]] = []
        self.bytes_relayed: int = 0
        self.flow_controller = FlowControllerModel()
        self.received_inputs: list[dict[str, Any]] = []
        self.clipboard_seq_hash: int = 0
        self.clipboard_text: str = ""
        self.display_config: dict[str, Any] = {
            "target_width": 1920,
            "target_height": 1080,
            "fps": 60,
            "privacy_screen": False,
            "virtual_display": False,
        }
        self.quality_config: dict[str, Any] = {
            "max_bitrate_kbps": 15000,
            "min_bitrate_kbps": 1500,
            "prefer_codec": 0,
        }
        self.ui_shell_alive: bool = True
        self.forced_idr_count: int = 0

        self._lock = threading.RLock()
        self._loop: asyncio.AbstractEventLoop | None = None
        self._ws_server: Any = None
        self._ws_thread: threading.Thread | None = None
        self._http_server: ThreadingHTTPServer | None = None
        self._http_thread: threading.Thread | None = None
        self._started = threading.Event()

    @property
    def wss_url(self) -> str:
        return f"wss://127.0.0.1:{self.wss_port}/v1/connect"

    @property
    def http_url(self) -> str:
        return f"http://127.0.0.1:{self.http_port}"

    def endpoint_config(self) -> RelayEndpointConfig:
        return RelayEndpointConfig(
            wss_url=self.wss_url,
            quic_addr=f"127.0.0.1:{self.quic_port}",
            relay_token=self.relay_token,
            tls_sha256=self.tls_sha256,
            allow_insecure_local=False,
        )

    def create_pairing_session(self, ttl_s: float = 300.0) -> tuple[str, str]:
        code = secrets.token_hex(4).upper()
        with self._lock:
            self.pairing_slots[code] = PairingSlot(code=code, created_at=time.monotonic(), ttl_s=ttl_s)
            uri = RelayPairingUri(
                room_id=self.room_id,
                pairing_code=code,
                host_id_pub=self.host_id_pub,
                relay_config=self.endpoint_config(),
            ).to_uri()
        return code, uri

    def rotate_token(self, new_token: str | None = None, kick_existing: bool = False) -> str:
        tok = new_token or secrets.token_hex(16)
        conns_to_close: list[Any] = []
        with self._lock:
            self.relay_token = tok
            if kick_existing:
                for sess in self.active_sessions.values():
                    if sess.ws_ctrl is not None:
                        conns_to_close.append(sess.ws_ctrl)
                    if sess.ws_media is not None:
                        conns_to_close.append(sess.ws_media)
                self.active_sessions.clear()
                self.active_device_conn.clear()
        for ws in conns_to_close:
            self._close_ws_threadsafe(ws)
        return tok

    def revoke_device(self, device_id: str) -> bool:
        to_close: list[Any] = []
        with self._lock:
            dev = self.trust_store.get(device_id)
            if dev is None:
                return False
            dev.revoked = True
            conn_id = self.active_device_conn.pop(device_id, None)
            if conn_id is not None:
                sess = self.active_sessions.pop(conn_id, None)
                if sess is not None:
                    if sess.ws_ctrl is not None:
                        to_close.append(sess.ws_ctrl)
                    if sess.ws_media is not None:
                        to_close.append(sess.ws_media)
        for ws in to_close:
            self._close_ws_threadsafe(ws)
        return True

    def _close_ws_threadsafe(self, ws: Any) -> None:
        if self._loop is not None and not self._loop.is_closed():
            try:
                asyncio.run_coroutine_threadsafe(ws.close(), self._loop)
            except Exception:
                pass

    def start(self) -> LoopbackMockTarget:
        if self._live_mode_disallow:
            raise RuntimeError(
                "LoopbackMockTarget.start() is forbidden when --mode live is active!"
            )
        if self._ws_thread is not None:
            return self

        self._http_server = self._build_http_server()
        self._http_thread = threading.Thread(
            target=self._http_server.serve_forever, daemon=True
        )
        self._http_thread.start()

        self._ws_thread = threading.Thread(target=self._run_ws_loop, daemon=True)
        self._ws_thread.start()
        if not self._started.wait(timeout=10.0):
            raise RuntimeError("LoopbackMockTarget failed to start within 10s")
        return self

    def stop(self) -> None:
        if self._http_server is not None:
            try:
                self._http_server.shutdown()
                self._http_server.server_close()
            except Exception:
                pass
            self._http_server = None
        if self._loop is not None and not self._loop.is_closed():
            async def _shutdown() -> None:
                if self._ws_server is not None:
                    self._ws_server.close()
                    await self._ws_server.wait_closed()
            try:
                fut = asyncio.run_coroutine_threadsafe(_shutdown(), self._loop)
                fut.result(timeout=3.0)
            except Exception:
                pass
            self._loop.call_soon_threadsafe(self._loop.stop)
        if self._ws_thread is not None:
            self._ws_thread.join(timeout=3.0)
            self._ws_thread = None
        if self._http_thread is not None:
            self._http_thread.join(timeout=3.0)
            self._http_thread = None
        try:
            self._tmp_dir.cleanup()
        except Exception:
            pass

    def __enter__(self) -> LoopbackMockTarget:
        return self.start()

    def __exit__(self, exc_type: object, exc: object, tb: object) -> None:
        self.stop()

    # ------------------------------------------------------------------
    # Async TLS WSS Server
    # ------------------------------------------------------------------

    def _run_ws_loop(self) -> None:
        loop = asyncio.new_event_loop()
        asyncio.set_event_loop(loop)
        self._loop = loop

        ssl_ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        ssl_ctx.load_cert_chain(certfile=str(self._cert_path), keyfile=str(self._key_path))

        async def _serve() -> None:
            self._ws_server = await websockets.serve(
                self._handle_ws,
                "127.0.0.1",
                self.wss_port,
                ssl=ssl_ctx,
                max_size=16 * 1024 * 1024,
            )
            self._started.set()

        loop.run_until_complete(_serve())
        try:
            loop.run_forever()
        finally:
            loop.close()

    async def _handle_ws(self, ws: Any) -> None:
        with self._lock:
            if any(leg.link_cut for leg in self.sim_legs.values()):
                await ws.close(code=1013, reason="sim-net link_cut active")
                return

        try:
            raw_rp = await asyncio.wait_for(ws.recv(), timeout=5.0)
            role, channel, payload = decode_relay_register(bytes(raw_rp))
        except Exception as exc:
            try:
                await ws.send(encode_relay_reply(RelayStatus.AUTH_REJECTED, f"bad RP: {exc}"))
            except Exception:
                pass
            await ws.close()
            return

        with self._lock:
            if payload.relay_token != self.relay_token:
                await ws.send(encode_relay_reply(RelayStatus.AUTH_REJECTED, "invalid relay_token"))
                await ws.close()
                return

        # External Host <-> Client ciphertext relay bridging if a Host explicitly registered
        if role == ROLE_HOST:
            await self._handle_external_host_ws(ws, channel, payload)
            return

        with self._lock:
            has_external_host = (payload.room_id, payload.conn_id) in self.external_hosts or (
                payload.room_id,
                0,
            ) in self.external_hosts

        if has_external_host:
            await self._bridge_external_client_ws(ws, channel, payload)
            return

        # Built-in simulated Host responder for self-test mode
        if payload.room_id != self.room_id:
            await ws.send(encode_relay_reply(RelayStatus.AUTH_REJECTED, "unknown room_id"))
            await ws.close()
            return

        if channel == CHANNEL_MEDIA:
            await self._handle_sim_host_media(ws, payload.conn_id)
        else:
            await self._handle_sim_host_control(ws, payload.conn_id)

    def _effective_sim_params(self) -> tuple[float, float, int, float, bool, bool]:
        with self._lock:
            la = self.sim_legs["leg_a"]
            lb = self.sim_legs["leg_b"]
            rtt_ms = max(0.0, float(la.rtt_ms) + float(lb.rtt_ms))
            jitter_ms = max(0.0, float(la.jitter_ms) + float(lb.jitter_ms))
            bws = [int(x.bandwidth_kbps) for x in (la, lb) if int(x.bandwidth_kbps) > 0]
            bw_kbps = min(bws) if bws else 0
            loss_pct = min(100.0, max(0.0, float(la.loss_pct) + float(lb.loss_pct)))
            udp_block = bool(la.udp_block or lb.udp_block)
            link_cut = bool(la.link_cut or lb.link_cut)
        return rtt_ms, jitter_ms, bw_kbps, loss_pct, udp_block, link_cut

    def _should_drop_media(self, loss_pct: float) -> bool:
        if loss_pct <= 0.0:
            return False
        if loss_pct >= 100.0:
            return True
        return (random.random() * 100.0) < loss_pct

    async def _apply_sim_delay(self, payload_len: int, *, one_way: bool = True) -> None:
        rtt_ms, jitter_ms, bw_kbps, _, _, _ = self._effective_sim_params()
        delay_ms = (rtt_ms / 2.0) if one_way else rtt_ms
        if jitter_ms > 0.0:
            half_j = (jitter_ms / 2.0) if one_way else jitter_ms
            delay_ms = max(0.0, delay_ms + random.uniform(-half_j * 0.5, half_j * 0.5))
        delay_s = delay_ms / 1000.0
        if bw_kbps > 0 and payload_len > 0:
            delay_s += (payload_len * 8.0) / (bw_kbps * 1000.0)
        if delay_s > 0.0:
            await asyncio.sleep(delay_s)

    async def _handle_external_host_ws(self, ws: Any, channel: int, payload: Any) -> None:
        key = (payload.room_id, payload.conn_id)
        with self._lock:
            entry = self.external_hosts.setdefault(key, {})
            entry[f"host_{channel}"] = ws
        if channel == CHANNEL_CONTROL:
            await ws.send(encode_relay_reply(RelayStatus.REGISTERED_WAITING, "waiting for client"))
        else:
            await ws.send(encode_relay_reply(RelayStatus.MEDIA_BOUND, "host media bound"))

        try:
            async for msg in ws:
                _, _, _, loss_pct, _, link_cut = self._effective_sim_params()
                if link_cut:
                    with self._lock:
                        self.sim_stats["packets_dropped"] += 1
                    await ws.close(code=1013, reason="sim-net link_cut")
                    return
                data = bytes(msg)
                self._record_relay_observation(channel, "H2C", data)
                if channel == CHANNEL_MEDIA and self._should_drop_media(loss_pct):
                    with self._lock:
                        self.sim_stats["packets_dropped"] += 1
                    continue
                await self._apply_sim_delay(len(data), one_way=True)
                with self._lock:
                    peer = self.external_hosts.get(key, {}).get(f"client_{channel}")
                if peer is not None:
                    await peer.send(data)
        except Exception:
            pass
        finally:
            with self._lock:
                entry = self.external_hosts.get(key, {})
                entry.pop(f"host_{channel}", None)
                peer = entry.get(f"client_{channel}")
            if peer is not None and channel == CHANNEL_CONTROL:
                try:
                    await peer.send(encode_relay_reply(RelayStatus.PEER_DISCONNECTED, "host dropped"))
                except Exception:
                    pass

    async def _bridge_external_client_ws(self, ws: Any, channel: int, payload: Any) -> None:
        reject_reason: str | None = None
        host_ws: Any = None
        with self._lock:
            key = (payload.room_id, payload.conn_id)
            if key not in self.external_hosts:
                key = (payload.room_id, 0)
            entry = self.external_hosts[key]
            host_ws = entry.get(f"host_{channel}")
            if host_ws is None:
                reject_reason = "host channel missing"
            elif channel == CHANNEL_MEDIA and entry.get(f"client_{channel}") is not None:
                reject_reason = "media channel already bound"
            else:
                entry[f"client_{channel}"] = ws
        if reject_reason is not None:
            await ws.send(encode_relay_reply(RelayStatus.AUTH_REJECTED, reject_reason))
            await ws.close()
            return
        if channel == CHANNEL_CONTROL:
            await ws.send(encode_relay_reply(RelayStatus.PEER_PAIRED, "paired"))
            await host_ws.send(encode_relay_reply(RelayStatus.PEER_PAIRED, "paired"))
        else:
            await ws.send(encode_relay_reply(RelayStatus.MEDIA_BOUND, "media bound"))

        try:
            async for msg in ws:
                _, _, _, loss_pct, _, link_cut = self._effective_sim_params()
                if link_cut:
                    with self._lock:
                        self.sim_stats["packets_dropped"] += 1
                    await ws.close(code=1013, reason="sim-net link_cut")
                    return
                data = bytes(msg)
                self._record_relay_observation(channel, "C2H", data)
                if channel == CHANNEL_MEDIA and self._should_drop_media(loss_pct):
                    with self._lock:
                        self.sim_stats["packets_dropped"] += 1
                    continue
                await self._apply_sim_delay(len(data), one_way=True)
                await host_ws.send(data)
        except Exception:
            pass
        finally:
            with self._lock:
                entry = self.external_hosts.get(key, {})
                if entry.get(f"client_{channel}") is ws:
                    entry.pop(f"client_{channel}", None)

    def _record_relay_observation(self, channel: int, direction: str, raw: bytes) -> None:
        with self._lock:
            self.sim_stats["packets_forwarded"] += 1
            self.bytes_relayed += len(raw)
            self.observed_relay_records.append(
                {
                    "channel": channel,
                    "direction": direction,
                    "envelope_kind": raw[0] if raw else None,
                    "length": len(raw),
                    "preview_hex": raw[:16].hex(),
                }
            )
            if len(self.observed_relay_records) > 200:
                self.observed_relay_records = self.observed_relay_records[-200:]

    async def _handle_sim_host_media(self, ws: Any, conn_id: int) -> None:
        reject_reason: str | None = None
        sess: HostSessionState | None = None
        with self._lock:
            sess = self.active_sessions.get(conn_id)
            if sess is None or sess.send_media is None:
                reject_reason = "session not authenticated"
            elif sess.ws_media is not None:
                reject_reason = "media channel already bound"
            else:
                sess.ws_media = ws
        if reject_reason is not None:
            await ws.send(encode_relay_reply(RelayStatus.AUTH_REJECTED, reject_reason))
            await ws.close()
            return

        await ws.send(encode_relay_reply(RelayStatus.MEDIA_BOUND, "MediaBound"))

        # Emit initial VIDEO_CONFIG + 1 IDR encrypted with k_h2c_media
        assert sess is not None and sess.send_media is not None
        cfg_payload = encode_video_config(VideoCodec.H264, 1920, 1080, 60, SYNTHETIC_SPS_PPS)
        w_cfg = sess.send_media.seal(
            FrameType.VIDEO_CONFIG, cfg_payload, seq_id=0, timestamp=int(time.monotonic() * 1_000_000)
        )
        self._record_relay_observation(CHANNEL_MEDIA, "H2C", w_cfg)
        await self._apply_sim_delay(len(w_cfg), one_way=True)
        await ws.send(w_cfg)

        w_idr = sess.send_media.seal(
            FrameType.VIDEO_FRAME,
            encode_video_frame(SYNTHETIC_IDR_NAL),
            flags=FLAG_VIDEO_IDR,
            seq_id=sess.media_seq,
            timestamp=int(time.monotonic() * 1_000_000),
        )
        sess.media_seq += 1
        self._record_relay_observation(CHANNEL_MEDIA, "H2C", w_idr)
        await self._apply_sim_delay(len(w_idr), one_way=True)
        await ws.send(w_idr)

        try:
            async for msg in ws:
                _, _, _, loss_pct, _, link_cut = self._effective_sim_params()
                if link_cut:
                    with self._lock:
                        self.sim_stats["packets_dropped"] += 1
                    await ws.close(code=1013, reason="sim-net link_cut")
                    return
                data = bytes(msg)
                self._record_relay_observation(CHANNEL_MEDIA, "C2H", data)
                if self._should_drop_media(loss_pct):
                    with self._lock:
                        self.sim_stats["packets_dropped"] += 1
                    continue
                await self._apply_sim_delay(len(data), one_way=True)
        except Exception:
            pass

    async def _handle_sim_host_control(self, ws: Any, conn_id: int) -> None:
        await ws.send(encode_relay_reply(RelayStatus.PEER_PAIRED, "PeerPaired"))

        sess: HostSessionState | None = None
        try:
            async for raw in ws:
                with self._lock:
                    if any(leg.link_cut for leg in self.sim_legs.values()):
                        self.sim_stats["packets_dropped"] += 1
                        await ws.close(code=1013, reason="sim-net link_cut")
                        return

                data = bytes(raw)
                self._record_relay_observation(CHANNEL_CONTROL, "C2H", data)
                await self._apply_sim_delay(len(data), one_way=True)

                if sess is None:
                    # Pre-auth Mode A only!
                    hdr, body = decode_mode_a(data, channel=CHANNEL_CONTROL)
                    if hdr.frame_type == FrameType.PAIR_REQUEST:
                        await self._process_pair_request(ws, body)
                        continue
                    if hdr.frame_type == FrameType.AUTH_HELLO:
                        sess = await self._process_auth_hello(ws, conn_id, body)
                        if sess is None:
                            await ws.close()
                            return
                        continue
                    await ws.close()
                    return

                # Post-auth Mode B mandatory!
                assert sess.recv_ctrl is not None and sess.send_ctrl is not None
                _, hdr, body = sess.recv_ctrl.open(data)
                await self._dispatch_control_frame(sess, hdr, body)
        except Exception:
            pass
        finally:
            if sess is not None:
                with self._lock:
                    if self.active_sessions.get(conn_id) is sess:
                        self.active_sessions.pop(conn_id, None)
                    if self.active_device_conn.get(sess.device_id) == conn_id:
                        self.active_device_conn.pop(sess.device_id, None)

    async def _process_pair_request(self, ws: Any, body: bytes) -> None:
        req = decode_pair_request(body)
        now = time.monotonic()
        with self._lock:
            matched_slot: PairingSlot | None = None
            for slot in self.pairing_slots.values():
                if slot.used or (now - slot.created_at) > slot.ttl_s or slot.attempts >= slot.max_attempts:
                    continue
                expected_proof = compute_pairing_proof_c(
                    slot.code, self.room_id, req["client_id_pub"], req["e_c_pub"], req["nonce_c"]
                )
                if expected_proof == req["proof_c"]:
                    matched_slot = slot
                    break
            if matched_slot is None:
                for slot in self.pairing_slots.values():
                    if not slot.used:
                        slot.attempts += 1
                nonce_h = os.urandom(32)
                resp = encode_pair_response(
                    False,
                    self.host_id_pub,
                    b"\x00" * 32,
                    nonce_h,
                    b"\x00" * 32,
                    "invalid or expired pairing_code",
                )
                await ws.send(encode_mode_a(FrameType.PAIR_RESPONSE, resp))
                return

            matched_slot.used = True
            e_h_priv, e_h_pub = generate_x25519_keypair()
            nonce_h = os.urandom(32)
            shared = x25519_shared_secret(e_h_priv, req["e_c_pub"])
            trust_secret = derive_pairing_trust_secret(
                shared, matched_slot.code, req["nonce_c"], nonce_h
            )
            proof_h = compute_pairing_proof_h(
                trust_secret,
                self.room_id,
                self.host_id_pub,
                req["client_id_pub"],
                req["e_c_pub"],
                e_h_pub,
                req["nonce_c"],
                nonce_h,
            )
            device_id = compute_device_id(req["client_id_pub"])
            self.trust_store[device_id] = TrustedDevice(
                device_id=device_id,
                client_id_pub=req["client_id_pub"],
                trust_secret=trust_secret,
                device_name=req["device_name"],
                paired_at=time.time(),
                revoked=False,
            )
            resp = encode_pair_response(
                True, self.host_id_pub, e_h_pub, nonce_h, proof_h, None
            )
        await ws.send(encode_mode_a(FrameType.PAIR_RESPONSE, resp))

    async def _process_auth_hello(
        self, ws: Any, conn_id: int, body: bytes
    ) -> HostSessionState | None:
        hello = decode_auth_hello(body)
        dev_id = hello["client_device_id"]
        with self._lock:
            dev = self.trust_store.get(dev_id)
            if dev is None:
                rej = encode_auth_reject(AuthRejectCode.UNKNOWN_DEVICE, "untrusted device_id")
                await ws.send(encode_mode_a(FrameType.AUTH_REJECT, rej))
                return None
            if dev.revoked:
                rej = encode_auth_reject(AuthRejectCode.DEVICE_REVOKED, "device revoked")
                await ws.send(encode_mode_a(FrameType.AUTH_REJECT, rej))
                return None
            if dev.client_id_pub != hello["client_id_pub"]:
                rej = encode_auth_reject(AuthRejectCode.UNKNOWN_DEVICE, "client_id_pub mismatch")
                await ws.send(encode_mode_a(FrameType.AUTH_REJECT, rej))
                return None
            sig_msg = compute_auth_hello_transcript(
                hello["e_c_pub"], hello["nonce_c"], self.room_id
            )
            if not ed25519_verify(dev.client_id_pub, sig_msg, hello["sig_c"]):
                rej = encode_auth_reject(AuthRejectCode.INVALID_SIGNATURE, "invalid Ed25519 signature")
                await ws.send(encode_mode_a(FrameType.AUTH_REJECT, rej))
                return None
            trust_secret = dev.trust_secret

        e_h_priv, e_h_pub = generate_x25519_keypair()
        nonce_h = os.urandom(32)
        shared = x25519_shared_secret(e_h_priv, hello["e_c_pub"])
        keys = derive_session_keys(shared, trust_secret, hello["nonce_c"], nonce_h)
        transcript = compute_full_transcript(
            self.room_id,
            dev_id,
            hello["client_id_pub"],
            self.host_id_pub,
            hello["e_c_pub"],
            hello["nonce_c"],
            e_h_pub,
            nonce_h,
        )
        mac_h = compute_challenge_mac(keys.master, transcript)
        chal = encode_auth_challenge(e_h_pub, nonce_h, self.host_id_pub, mac_h)
        await ws.send(encode_mode_a(FrameType.AUTH_CHALLENGE, chal))

        raw_confirm = await asyncio.wait_for(ws.recv(), timeout=5.0)
        c_hdr, c_body = decode_mode_a(bytes(raw_confirm), channel=CHANNEL_CONTROL)
        if c_hdr.frame_type != FrameType.AUTH_CONFIRM:
            await ws.send(
                encode_mode_a(
                    FrameType.AUTH_REJECT,
                    encode_auth_reject(AuthRejectCode.PROTOCOL_ERROR, "expected AUTH_CONFIRM"),
                )
            )
            return None
        mac_c = decode_auth_confirm(c_body)
        expected_mac_c = compute_confirm_mac(keys.master, transcript)
        if mac_c != expected_mac_c:
            await ws.send(
                encode_mode_a(
                    FrameType.AUTH_REJECT,
                    encode_auth_reject(AuthRejectCode.INVALID_MAC, "invalid AUTH_CONFIRM MAC"),
                )
            )
            return None

        # Exclusive session replacement ONLY AFTER AuthConfirm succeeds!
        old_ctrl_ws: list[Any] = []
        old_media_ws: list[Any] = []
        sess = HostSessionState(
            conn_id=conn_id,
            device_id=dev_id,
            ws_ctrl=ws,
            send_ctrl=AeadChannelDirection(keys.k_h2c_ctrl, CHANNEL_CONTROL, DIR_H2C),
            recv_ctrl=AeadChannelDirection(keys.k_c2h_ctrl, CHANNEL_CONTROL, DIR_C2H),
            send_media=AeadChannelDirection(keys.k_h2c_media, CHANNEL_MEDIA, DIR_H2C),
            recv_media=AeadChannelDirection(keys.k_c2h_media, CHANNEL_MEDIA, DIR_C2H),
        )
        with self._lock:
            for old_cid in list(self.active_sessions.keys()):
                if old_cid == conn_id:
                    continue
                old_sess = self.active_sessions.pop(old_cid, None)
                if old_sess is not None:
                    if self.active_device_conn.get(old_sess.device_id) == old_cid:
                        self.active_device_conn.pop(old_sess.device_id, None)
                    if old_sess.ws_ctrl is not None:
                        old_ctrl_ws.append(old_sess.ws_ctrl)
                    if old_sess.ws_media is not None:
                        old_media_ws.append(old_sess.ws_media)
            self.active_sessions[conn_id] = sess
            self.active_device_conn[dev_id] = conn_id

        for ows in old_ctrl_ws:
            try:
                await ows.send(
                    encode_relay_reply(RelayStatus.REPLACED_BY_NEW_SESSION, "replaced")
                )
            except Exception:
                pass
            try:
                await ows.close()
            except Exception:
                pass
        for mws in old_media_ws:
            try:
                await mws.close()
            except Exception:
                pass

        return sess

    async def _dispatch_control_frame(
        self, sess: HostSessionState, hdr: Any, body: bytes
    ) -> None:
        assert sess.send_ctrl is not None
        ft = hdr.frame_type
        if ft == FrameType.PING_PONG and (hdr.flags & 0x01) == FLAG_PING:
            ts = decode_ping_pong(body)
            pong = sess.send_ctrl.seal(
                FrameType.PING_PONG, encode_ping_pong(ts), flags=FLAG_PONG, seq_id=hdr.seq_id
            )
            await self._apply_sim_delay(len(pong), one_way=True)
            await sess.ws_ctrl.send(pong)
        elif ft == FrameType.MEDIA_ACK:
            ack = decode_media_ack(body)
            with self._lock:
                self.flow_controller.step(
                    last_sent_video_seq=sess.media_seq - 1,
                    last_decoded_video_seq=ack["last_decoded_seq"],
                    send_stall_ms=0,
                    now_ms=int(time.monotonic() * 1000),
                )
        elif ft == FrameType.REQUEST_IDR:
            decode_request_idr(body)
            with self._lock:
                self.forced_idr_count += 1
            if sess.ws_media is not None and sess.send_media is not None:
                idr = sess.send_media.seal(
                    FrameType.VIDEO_FRAME,
                    encode_video_frame(SYNTHETIC_IDR_NAL),
                    flags=FLAG_VIDEO_IDR,
                    seq_id=sess.media_seq,
                    timestamp=int(time.monotonic() * 1_000_000),
                )
                sess.media_seq += 1
                await self._apply_sim_delay(len(idr), one_way=True)
                await sess.ws_media.send(idr)
        elif ft == FrameType.MOUSE_MOVE_REL:
            dx, dy = decode_mouse_move_rel(body)
            with self._lock:
                self.received_inputs.append({"type": "mouse_move_rel", "dx": dx, "dy": dy})
            cur = sess.send_ctrl.seal(
                FrameType.CURSOR_STATE,
                encode_cursor_state(True, max(0, min(65535, 32768 + dx)), max(0, min(65535, 32768 + dy)), 0x1234),
            )
            await self._apply_sim_delay(len(cur), one_way=True)
            await sess.ws_ctrl.send(cur)
        elif ft == FrameType.MOUSE_MOVE_ABS:
            x, y = decode_mouse_move_abs(body)
            with self._lock:
                self.received_inputs.append({"type": "mouse_move_abs", "x": x, "y": y})
            cur = sess.send_ctrl.seal(
                FrameType.CURSOR_STATE,
                encode_cursor_state(True, x, y, 0x1234),
            )
            await self._apply_sim_delay(len(cur), one_way=True)
            await sess.ws_ctrl.send(cur)
            if 0x1234 not in sess.sent_cursor_hashes:
                sess.sent_cursor_hashes.add(0x1234)
                img = sess.send_ctrl.seal(
                    FrameType.CURSOR_IMAGE,
                    encode_cursor_image(0x1234, 2, 2, 0, 0, b"\xff\xff\xff\xff" * 4),
                )
                await sess.ws_ctrl.send(img)
        elif ft == FrameType.MOUSE_BUTTON:
            btn, pressed = decode_mouse_button(body)
            with self._lock:
                self.received_inputs.append({"type": "mouse_button", "button": btn, "pressed": pressed})
        elif ft == FrameType.MOUSE_WHEEL:
            dx, dy = decode_mouse_wheel(body)
            with self._lock:
                self.received_inputs.append({"type": "mouse_wheel", "dx": dx, "dy": dy})
        elif ft == FrameType.TOUCH_EVENT:
            pts = decode_touch_event(body)
            with self._lock:
                self.received_inputs.append({"type": "touch_event", "count": len(pts)})
        elif ft == FrameType.KEY_EVENT:
            ev = decode_key_event(body)
            with self._lock:
                self.received_inputs.append({"type": "key_event", **ev})
        elif ft == FrameType.UNICODE_TEXT:
            text = decode_unicode_text(body)
            with self._lock:
                self.received_inputs.append({"type": "unicode_text", "text": text})
        elif ft == FrameType.CLIPBOARD_SYNC:
            seq_hash, text = decode_clipboard_sync(body)
            with self._lock:
                if seq_hash != self.clipboard_seq_hash:
                    self.clipboard_seq_hash = seq_hash
                    self.clipboard_text = text
                    self.received_inputs.append(
                        {"type": "clipboard_sync", "seq_hash": seq_hash, "text": text}
                    )
        elif ft == FrameType.DISPLAY_CONFIG:
            cfg = decode_display_config(body)
            with self._lock:
                self.display_config.update(cfg)
        elif ft == FrameType.QUALITY_CONFIG:
            qcfg = decode_quality_config(body)
            with self._lock:
                self.quality_config.update(qcfg)
        elif ft == FrameType.CURSOR_IMAGE:
            # CURSOR_IMAGE is strictly DIR_H2C; reject C2H as ProtocolViolation (matches host_session.rs)
            await sess.ws_ctrl.close(
                code=1008, reason="ProtocolViolation: CURSOR_IMAGE forbidden C2H"
            )
            raise RuntimeError("ProtocolViolation: CURSOR_IMAGE forbidden C2H")

    # ------------------------------------------------------------------
    # Local HTTP Control Plane (Relay Admin + Sim-Net + Host IPC)
    # ------------------------------------------------------------------

    def _build_http_server(self) -> ThreadingHTTPServer:
        parent = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: object) -> None:
                return

            def _send_json(self, status: int, body: dict[str, Any]) -> None:
                raw = json.dumps(body).encode("utf-8")
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def _read_json(self) -> dict[str, Any]:
                length = int(self.headers.get("Content-Length", "0"))
                if length <= 0:
                    return {}
                return json.loads(self.rfile.read(length).decode("utf-8"))

            def do_GET(self) -> None:
                path = urlparse(self.path).path
                if path == "/health":
                    self._send_json(200, {"ok": True, "mode": "self-test"})
                elif path == "/relay/config":
                    with parent._lock:
                        cfg = parent.endpoint_config()
                        self._send_json(
                            200,
                            {
                                "ok": True,
                                "room_id": parent.room_id,
                                "wss_url": cfg.wss_url,
                                "quic_addr": cfg.quic_addr,
                                "relay_token": cfg.relay_token,
                                "tls_sha256_hex": parent.tls_sha256.hex(),
                                "cfg_uri": cfg.to_uri(),
                            },
                        )
                elif path == "/relay/status":
                    with parent._lock:
                        self._send_json(
                            200,
                            {
                                "ok": True,
                                "stats": {
                                    "bytes_relayed": parent.bytes_relayed,
                                    "packets_forwarded": parent.sim_stats["packets_forwarded"],
                                    "active_sessions": len(parent.active_sessions),
                                },
                            },
                        )
                elif path == "/relay/observed":
                    with parent._lock:
                        self._send_json(200, {"records": list(parent.observed_relay_records)})
                elif path == "/sim-net/status":
                    with parent._lock:
                        self._send_json(
                            200,
                            {
                                "legs": {k: vars(v) for k, v in parent.sim_legs.items()},
                                "stats": dict(parent.sim_stats),
                            },
                        )
                elif path == "/sim-net/udp-probe":
                    rtt_ms, _, _, _, udp_block, link_cut = parent._effective_sim_params()
                    if udp_block or link_cut:
                        with parent._lock:
                            parent.sim_stats["udp_blocked_probes"] += 1
                        self._send_json(
                            503,
                            {
                                "ok": False,
                                "udp_blocked": True,
                                "error": "UDP/QUIC blocked by sim-net",
                            },
                        )
                    else:
                        if rtt_ms > 0:
                            time.sleep(rtt_ms / 1000.0)
                        self._send_json(
                            200,
                            {
                                "ok": True,
                                "udp_blocked": False,
                                "rtt_ms": rtt_ms,
                            },
                        )
                elif path == "/host/devices":
                    with parent._lock:
                        self._send_json(
                            200,
                            {
                                "devices": [
                                    {
                                        "device_id": d.device_id,
                                        "device_name": d.device_name,
                                        "revoked": d.revoked,
                                        "paired_at": d.paired_at,
                                    }
                                    for d in parent.trust_store.values()
                                ]
                            },
                        )
                elif path == "/host/state":
                    with parent._lock:
                        self._send_json(
                            200,
                            {
                                "room_id": parent.room_id,
                                "ui_shell_alive": parent.ui_shell_alive,
                                "active_sessions": len(parent.active_sessions),
                                "forced_idr_count": parent.forced_idr_count,
                                "flow_state": parent.flow_controller.state,
                                "bitrate_kbps": parent.flow_controller.bitrate_kbps,
                                "display_config": dict(parent.display_config),
                                "quality_config": dict(parent.quality_config),
                                "clipboard_text": parent.clipboard_text,
                                "received_inputs": list(parent.received_inputs),
                            },
                        )
                else:
                    self._send_json(404, {"error": f"unknown GET {path}"})

            def do_POST(self) -> None:
                path = urlparse(self.path).path
                try:
                    data = self._read_json()
                except Exception as exc:
                    self._send_json(400, {"error": f"invalid JSON: {exc}"})
                    return

                if path == "/relay/rotate-token":
                    tok = parent.rotate_token(
                        new_token=data.get("new_token"),
                        kick_existing=bool(data.get("kick_existing", False)),
                    )
                    self._send_json(200, {"ok": True, "relay_token": tok})
                elif path == "/sim-net/config":
                    leg_name = data.get("leg", "leg_a")
                    with parent._lock:
                        if leg_name not in parent.sim_legs:
                            self._send_json(400, {"error": f"unknown leg {leg_name}"})
                            return
                        leg = parent.sim_legs[leg_name]
                        for fld in ("rtt_ms", "jitter_ms", "bandwidth_kbps", "loss_pct", "udp_block", "link_cut"):
                            if fld in data:
                                setattr(leg, fld, data[fld])
                        if data.get("udp_block"):
                            parent.sim_stats["udp_blocked_probes"] += 1
                    self._send_json(200, {"ok": True, "leg": leg_name, "config": vars(leg)})
                elif path == "/sim-net/preset":
                    preset = data.get("preset", "")
                    with parent._lock:
                        if preset == "jp_hairpin":
                            parent.sim_legs["leg_a"] = SimLegConfig(rtt_ms=35, jitter_ms=8, bandwidth_kbps=50_000, loss_pct=0.0)
                            parent.sim_legs["leg_b"] = SimLegConfig(rtt_ms=35, jitter_ms=8, bandwidth_kbps=50_000, loss_pct=0.0)
                        elif preset == "tw_jp_us":
                            parent.sim_legs["leg_a"] = SimLegConfig(rtt_ms=45, jitter_ms=12, bandwidth_kbps=10_000, loss_pct=0.5)
                            parent.sim_legs["leg_b"] = SimLegConfig(rtt_ms=130, jitter_ms=20, bandwidth_kbps=8_000, loss_pct=1.0)
                        elif preset == "cellular_weak":
                            parent.sim_legs["leg_b"] = SimLegConfig(rtt_ms=120, jitter_ms=30, bandwidth_kbps=2_000, loss_pct=3.0)
                        else:
                            self._send_json(400, {"error": f"unknown preset {preset}"})
                            return
                    self._send_json(200, {"ok": True, "preset": preset})
                elif path == "/sim-net/cut":
                    duration_s = float(data.get("duration_s", 3.0))
                    with parent._lock:
                        parent.sim_stats["link_cuts"] += 1
                        parent.sim_legs["leg_a"].link_cut = True
                        conns = [
                            ws
                            for s in parent.active_sessions.values()
                            for ws in (s.ws_ctrl, s.ws_media)
                            if ws is not None
                        ]
                    for ws in conns:
                        parent._close_ws_threadsafe(ws)

                    def _restore() -> None:
                        time.sleep(max(0.05, duration_s))
                        with parent._lock:
                            parent.sim_legs["leg_a"].link_cut = False

                    threading.Thread(target=_restore, daemon=True).start()
                    self._send_json(200, {"ok": True, "duration_s": duration_s})
                elif path == "/host/pairing/create":
                    code, uri = parent.create_pairing_session(ttl_s=float(data.get("ttl_s", 300.0)))
                    self._send_json(200, {"ok": True, "pairing_code": code, "pair_uri": uri})
                elif path == "/host/devices/revoke":
                    dev_id = str(data.get("device_id", ""))
                    revoked = parent.revoke_device(dev_id)
                    self._send_json(200, {"ok": True, "revoked": revoked, "device_id": dev_id})
                elif path == "/host/ui/kill":
                    with parent._lock:
                        parent.ui_shell_alive = False
                    self._send_json(200, {"ok": True, "ui_shell_alive": False})
                elif path == "/host/display":
                    with parent._lock:
                        parent.display_config.update(data)
                    self._send_json(200, {"ok": True, "display_config": dict(parent.display_config)})
                else:
                    self._send_json(404, {"error": f"unknown POST {path}"})

        return ThreadingHTTPServer(("127.0.0.1", self.http_port), Handler)
