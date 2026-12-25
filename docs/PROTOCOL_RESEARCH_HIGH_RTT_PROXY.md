# High-RTT Dual-Proxy Screen-Casting Protocol Research & Architectural Mapping

> [!NOTE]
> **Historical Baseline (`v0.4.0` / commit `126d4b8`)**: Sections 1–4 below record the empirical dual-proxy research and line-number audit captured at `v0.4.0` (`126d4b8`) prior to the `v1.1.0`–`v1.1.2` `Noise-IKpsk2` 0-RTT UDP architecture. Code paths and line numbers inside Sections 1–4 reflect that `v0.4.0` snapshot, not current `HEAD`. See **Section 5** for how each bottleneck evolved through **`v1.1.2`**.

> **Clean-Room Engineering Study (`MIT OR Apache-2.0`)**  
> This document analyzes publicly documented protocol architectures and MIT/Apache-2.0 design patterns across mainstream screen-casting and remote-desktop systems. Zero GPL/AGPL code or implementation snippets are copied or adapted. All network examples use RFC 5737 / loopback / `relay.example` placeholders.

---

## 1. Problem Statement: The Dual-Proxy Japan-VPS Topology

In cross-border or proxied deployments where both endpoints route through local transparent TUN/FakeIP proxies (e.g., dual-hop proxy chains terminating at a shared regional relay `relay.example` in `NRT/JP`), streaming protocols encounter a distinct set of physical and proxy-induced pathologies that break naive LAN/direct-WAN assumptions:

```text
[Host (Windows)] ──(FakeIP TUN, 5–17 ms SYN-ACK)──▶ [Proxy 1] ──▶ [Proxy 2] ──┐
                                                                               ▼
                                                                      [Relay VPS (NRT/JP)]
                                                                               ▲
[Client (Android)] ──(FakeIP TUN, 5–17 ms SYN-ACK)──▶ [Proxy A] ──▶ [Proxy B] ──┘
```

Observed empirical link characteristics on `relay-desktop` baseline `126d4b8`:
1. **FakeIP / TUN SYN-ACK Illusion vs. Cold Tunnel Setup**: Local TUN/proxy sockets accept TCP `SYN` locally in **5–17 ms**, causing OS `connect()` to succeed almost immediately, while upstream proxy dialing, TLS/REALITY handshake, and initial `RPT1` (`RPN1`/`RPR1`/`RR`) relay server exchange take **1,800–3,000 ms** on a cold tunnel.
2. **Heavy-Tailed UDP Jitter, Spikes & Reordering**: Compared to direct UDP baseline (**156–171 ms** RTT), dual-proxied cellular/broadband paths (exemplified by Japan SoftBank routes) exhibit **497–537 ms** correlated latency bursts (400–500 ms spike windows), **1.5–4.0%** datagram reordering, and **0.4–1.5%** packet loss.
3. **High Bandwidth-Delay Product (BDP) with Small Buffers**: At `RTT = 300–515 ms` and `8–12 Mbps` video streams, `BDP = 300–772 KB` (~18–31 frames at 60 fps), exceeding fixed 256 KB TCP socket buffers and 12-frame in-flight clamps.
4. **Silent OS Keepalive Termination**: FakeIP proxies terminate TCP sockets locally; OS-level TCP `SO_KEEPALIVE` probes only test host-to-TUN liveness and never validate end-to-end relay session health during idle standby.

---

## 2. Comparative Protocol Matrix (Clean-Room Architectural Analysis)

| System / Protocol | Transport & Framing | FakeIP / Cold Handshake Handling | UDP Spike & Reordering Resilience | BDP & Congestion Control | Frame Pacing, Scaling & Static Screen | IDR / Keyframe Recovery |
|---|---|---|---|---|---|---|
| **RustDesk** *(concepts only; no AGPL code)* | Dual-path TCP relay + UDP/KCP/hole-punch; protobuf/bytes control + media separation | Explicit relay registration timeout & session keepalive messages at application layer | UDP fallback to TCP relay on hole-punch failure; sequence tracking for media frames | Pre-encode frame-rate + bitrate adaptation based on send queue & ACK lag | Dirty-region / frame diff skip on idle desktop; quality/FPS throttling before queue bloat | Cooldown-bounded keyframe request; avoids continuous keyframe bursts on transient stall |
| **Sunshine / Moonlight** *(GameStream / RTP+ENet)* | ENet (reliable UDP control) + RTP/UDP media with custom shard headers | Direct RTSP/ENet handshake with generous WAN setup timeout (5–10 s) | **Reed-Solomon FEC** per frame (parity shards tolerate 1–4% loss/reordering without retransmit); jitter buffer sorts by RTP seq | Pacing + bitrate cap; avoids TCP-over-TCP meltdown; separate control channel | Hardware NVENC/AMF/QSV/VCE with GPU color-space/scale (`ID3D11VideoProcessor` / shader) | Reference-frame invalidation (RFI) or Reference Frame Tracking; IDR only on unrecoverable FEC miss with cooldown |
| **Scrcpy** *(Apache-2.0)* | Raw H.264/HEVC elementary stream over single/dual TCP (ADB tunnel) with 12B frame header | Tunnel established before stream start; zero per-frame framing bloat | Relies on TCP ordering (no UDP reordering); small write buffering | **Drop-before-encode / single-frame pending slot** (`cap=1`): encoder pulls latest surface only when socket is writable | Pure event-driven capture (Surface/MediaCodec only emits on display change -> **0 kbps static screen**) | Minimal IDR only on encoder start or explicit reset; zero periodic IDR spam |
| **Parsec** *(BUD UDP)* | Custom **BUD** (Better User Datagram) over UDP with selective reliability + zero-copy DXGI | Explicit STUN/relay negotiation with multi-second WAN connect budget; keeps NAT binding alive | Selective NACK + small jitter window + FEC; isolates input packets on high-priority lane | Delay-based + loss-compensated rate control; avoids halving cwnd on isolated reordered packets | Zero-copy GPU capture + GPU scale/CSC + adaptive 60 fps capture pacing decoupled from encode duration | Client NACKs missing packets first; IDR requested only after recovery window exceeds RTT |
| **WebRTC** *(GCC / TWCC / SRTP)* | SRTP over UDP (DTLS-SRTP + ICE/STUN/TURN) + SCTP DataChannel | ICE connectivity checks with consent freshness (STUN binding keepalives every few seconds) | NACK list + RTX retransmission + FlexFEC/ULPFEC; NetEq jitter buffer handles out-of-order packets | **GCC (Google Congestion Control)** / TWCC: delay-gradient trendline separates queuing delay from isolated spikes | `VideoStreamEncoder` frame-dropper pre-encode; hardware scaler / Simulcast; 0 fps / low-fps idle screen | PLI (Picture Loss Indication) / FIR throttled by `>= 1.5 * RTT` or `>= 500 ms` min interval |
| **QUIC + FEC / Datagram** *(IETF RFC 9000 / 9221)* | QUIC streams (reliable control) + QUIC unreliable Datagrams (`RFC 9221`) | 1-RTT/0-RTT TLS 1.3 handshake with configurable idle/handshake timeout + PING frames | Reliable streams suffer HOL across spikes unless media uses Datagrams + app-level FEC; QUIC `packet_threshold` (default 3) & `time_threshold` (`9/8 * max_rtt`) mitigate false loss | Cubic / BBRv2; Cubic cuts cwnd on spurious spike timeouts/reordering > 3 packets; **BBR** paces via `BtlBw * RTprop` | Application-owned pacing above QUIC stream/datagram send budget | Stream reset or app-level IDR cooldown aligned to `max(500ms, 1.5 * smoothed_rtt)` |

---

## 3. Deep-Dive Technical Analysis & Mapping to `relay-desktop` (`126d4b8`)

### 3.1 FakeIP TUN SYN-ACK Illusion vs. Cold `RPT1` Handshake

**Mechanism**:
Transparent proxies (`mihomo`/Clash FakeIP, V2Ray/Xray TUN) intercept outbound `connect()` at the local virtual NIC and respond with a synthetic local `SYN-ACK` within **5–17 ms**. The client application believes TCP is connected and immediately starts its handshake timer (`RPN1` challenge / `RPR1` register / `RR` `RelayReply`). Meanwhile, the proxy still has to:
1. Resolve or map the FakeIP destination,
2. Dial the upstream proxy node(s) and complete TLS/REALITY handshakes, and
3. Connect to `relay.example` and wait for `relay-server` to reply with `RPN1` + `RR`.

On a cold proxy path, steps 1–3 routinely consume **1,800–3,000 ms** (plus tail jitter up to 3.5–4.2 s).

**Verified `relay-desktop` (`126d4b8`) Bottlenecks**:
1. **Tight 4 s `RawTcpTransport` timeout (`crates/core-transport/src/tcp_relay.rs:29, 273-277`)**: `RAW_TCP_HANDSHAKE_TIMEOUT = Duration::from_secs(4)` clamps `wss_connect_timeout_ms` to `1s..=4s`. When cold proxy setup exceeds ~3.5 s + RTT spike, `RawTcpTransport::connect_control` times out right before `RelayReply` arrives.
2. **Opaque Silent WSS Fallback (`crates/core-transport/src/auto.rs:145-161`)**: `TransportMode::TcpRelay` catches any non-auth error and silently falls back to `WssTransport`, without recording a scoped `prefer_wss_for_tcp_until` route entry or surfacing `raw_tcp_fallback_reason`. Host and Client can end up mismatched across `RelayHub` (`FallbackFramed` vs zero-copy `copy_bidirectional`).
3. **No-Op Standby Keepalive (`crates/core-transport/src/tcp_relay.rs` vs `traits.rs:249-251`)**: `RawTcpTransport` inherits the default no-op `send_keepalive() -> Ok(())`. Kernel `TcpKeepalive(20s, 5s)` terminates at the FakeIP TUN and never detects a dead upstream proxy/relay standby tunnel.

**Design Choices Derived**:
- Raise `RAW_TCP_HANDSHAKE_TIMEOUT` to `8s` (configurable in `2s..=10s`), add scoped `prefer_wss_for_tcp_until` (60 s TTL) in `NetworkRouteCache` without poisoning `Auto` mode's `prefer_wss_until`, and surface explicit fallback reasons.
- Add backward-compatible application-level `RawTcp` standby keepalive: advertise capability via `RelayReply.reason` (`;rpt-ka=1` — zero binary wire header change to `RPN1`/`RPR1`/`RR`), and send 4-byte zero-length `[0, 0, 0, 0]` heartbeat records on `Channel::Control` only when `supports_keepalive == true` (swallowed by upgraded `relay-server` before forwarding).

---

### 3.2 UDP Jitter, Heavy-Tail Spikes (497–537 ms), and Reordering

**Mechanism**:
Under dual-proxy UDP forwarding (or QUIC-over-UDP-proxy), SoftBank-like wireless/transit hops exhibit bimodal RTTs: a baseline of **156–171 ms** punctuated by **497–537 ms** bursts lasting **300–500 ms**, plus **1.5–4.0%** packet reordering.
- **Loss-based CC (Cubic/NewReno)** treats a 500 ms burst + >3-packet reordering as congestion packet loss, halving `cwnd` and collapsing throughput for multiple RTTs.
- **STUN/LAN Socket Lifecycle**: Dropping a bound STUN-reflexive UDP socket upon a single transient QUIC handshake timeout permanently discards the NAT pinhole mapping.
- **Raw RTT in UI & Recovery**: Rendering instantaneous `last_rtt_ms` causes HUD ping to oscillate wildly (`156 ms -> 537 ms -> 160 ms`), and triggering client IDR recovery on a `350 ms` timer fires a duplicate `REQUEST_IDR` while the first IDR is still in flight across a 515 ms spike!

**Verified `relay-desktop` (`126d4b8`) Bottlenecks**:
1. **STUN Socket Loss on Retry (`crates/core-transport/src/lan.rs:2748-2811`)**: `QuicDirectMedia::connect_with_socket` consumes `bound_std_sock`; on handshake failure (e.g., UDP spike), `winning_sock` is dropped rather than restored/re-bound, losing the STUN mapping. Also `lan_probe_timeout_ms = 2500` vs `150 ms` default mismatch and un-filtered virtual/FakeIP TUN adapters (`198.18.0.0/15`).
2. **Un-smoothed `HostFlowBridge` RTT (`crates/host-windows/src/flow.rs:231`)**: `self.ewma_rtt_ms = rtt_ms` overwrites the field with raw instantaneous RTT instead of computing an outlier-resistant EWMA.
3. **Raw HUD RTT (`android/.../FloatingOrbAndControls.kt`, `v0.4.0` snapshot)**: Displayed `stats.lastRttMs` directly instead of `stats.ewmaRttMs` (file later refactored in subsequent releases; line numbers in this bullet are historical `126d4b8` references).

**Design Choices Derived**:
- Preserve/restore STUN sockets until P2P QUIC handshake succeeds, filter out non-routable `198.18.0.0/15` FakeIP/TUN interfaces during LAN candidate gathering, and require reliable median RTT probe confirmation.
- Smooth RTT in `HostFlowBridge` (`ewma = (ewma * 7 + rtt_ms) / 8` with spike-resistance), keep `core_client::heartbeat::EWMA_ALPHA = 0.125`, and display `ewmaRttMs` in Android HUD overlays.

---

### 3.3 BDP Sizing & Socket Buffers

**Physics**:
$$\text{BDP (bytes)} = \frac{\text{RTT (s)} \times \text{Bitrate (bps)}}{8}$$
$$\text{BDP (frames)} = \text{RTT (s)} \times \text{FPS}$$

| Link Regime | RTT | Bitrate | BDP (Bytes) | 256 KB Cap? | BDP (Frames @ 60 fps) | `bdp_frames <= 12` Clamp? |
|---|---|---|---|---|---|---|
| Clean LAN | 5 ms | 25 Mbps | 15.6 KB | Sufficient | 0.3 frames | Sufficient |
| JP Hairpin | 35 ms | 12 Mbps | 52.5 KB | Sufficient | 2.1 frames | Sufficient |
| Dual-JP Proxy Baseline | 160 ms | 8 Mbps | 160 KB | Marginal | 9.6 frames | Marginal |
| Dual-JP Proxy + VPS (`leg_a + leg_b`) | 195 ms | 10 Mbps | **243.8 KB** | **Saturated** | **11.7 frames** | **Clamped** |
| SoftBank Spike | 515 ms | 8 Mbps | **515 KB** | **Starved (< 4.0 Mbps ceiling!)** | **30.9 frames** | **Halves FPS to 20–30 fps!** |

**Verified `relay-desktop` (`126d4b8`) Bottlenecks**:
1. `RAW_TCP_SOCKET_BUF_BYTES = 256 * 1024` in both `crates/core-transport/src/tcp_relay.rs:31` and `crates/relay-server/src/tcp_relay.rs:27` physically caps TCP throughput at $256\text{ KB} / 0.5\text{ s} \approx 4.1\text{ Mbps}$ during 500 ms spikes.
2. `pre_encode_pacing` (`crates/host-windows/src/flow.rs:187`) clamps `bdp_frames` to `2..=12`, so at 195–515 ms RTT and 60 fps, `in_flight_frames >= 12` trips the `30 fps` / `20 fps` throttle even when `send_stall_ms == 0` and zero congestion exists!

**Design Choices Derived**:
- Scale `RAW_TCP_SOCKET_BUF_BYTES` to **1,024 KB (1 MB)** on both client and `relay-server` (`SO_SNDBUF`/`SO_RCVBUF` + `TCP_NODELAY = true`), sufficient for `16 Mbps @ 500 ms RTT`.
- Raise `pre_encode_pacing` `bdp_frames` ceiling proportionally to `(eff_rtt_ms * fps / 1000).clamp(2, 24)` when `send_stall_ms < 45 ms`, so clean high-RTT proxy links sustain smooth 60 fps without false self-throttling.

---

### 3.4 Frame Pacing, GPU NV12 Downscaling & Dirty-Rect Static Skip

**Verified `relay-desktop` (`126d4b8`) Bottlenecks**:
1. **60 -> 30 fps Post-Encode Pacing Bug (`crates/host-windows/src/lib.rs:1412-1425, 1484`)**:
   - Capture ticks every `16.67 ms`.
   - `enc.encode_to_size(...)` takes `3–8 ms`.
   - `last_encoded_at = Some(Instant::now())` is recorded **after** encoding finishes.
   - The next frame arrives `16.67 ms` after the previous *capture*, which is only `8.6–13.6 ms` after `last_encoded_at`.
   - Since `13.6 ms < min_interval_ms (16 ms)`, **every second frame is dropped**, halving 60 fps to 30 fps even on an idle/uncongested link!
2. **CPU Downscaling Fallback (`crates/host-windows/src/lib.rs:1353-1359`, `encode/mf_h264.rs:388-417`)**:
   - WAN encoding clamps `2560x1600` down to `1600x1000` (`enc_w != frame.width`).
   - `MfH264Encoder` checks `same_dims`, sees `false`, and skips `GpuBgraToNv12` (`ID3D11VideoProcessor`), forcing 4-thread CPU `bgra_to_nv12_scaled` on every frame.
3. **Full-Frame 16 MB FNV-1a Hashing (`capture/dxgi.rs:415`, `capture/wgc.rs:297`)**:
   - Every captured frame hashes all `2560 * 1600 * 4 = 16.38 MB` on CPU before static-frame detection.

**Design Choices Derived**:
- Record `last_encode_start_at` **before** `encode_to_size(...)` (with a small steady-state capture jitter tolerance `base_interval_ms.saturating_sub(4)` when `in_flight < bdp_frames`), completely restoring 60 fps cadence.
- Upgrade `GpuBgraToNv12` (`ID3D11VideoProcessor`) to support independent `(src_w, src_h) -> (dst_w, dst_h)` via `VideoProcessorSetStreamSourceRect` and `VideoProcessorSetOutputTargetRect` / `StreamDestRect`, handling dynamic source dimension changes cleanly on GPU.
- Leverage DXGI dirty-rect / move-rect metadata + strided/SIMD fast hashing so static desktop frames consume near-zero CPU and 0 kbps steady-state video bandwidth.

---

### 3.5 Keyframe / IDR Storm Avoidance & Static-Screen Zero-Wastage

**Verified `relay-desktop` (`126d4b8`) Bottlenecks**:
1. **Unbounded `SessionEvent::IdrRequested` (`crates/host-windows/src/lib.rs:825-830, 1082`)**:
   - Every `REQUEST_IDR` unconditionally bumps `media_epoch`, resets `StaticFrameFilter`, sets `need_vcfg = true`, and arms `force_idr_flag = true` with zero cooldown.
2. **40 ms `STATIC_IDR_RESEND_COOLDOWN` (`crates/host-windows/src/lib.rs:1234-1236`)**:
   - While awaiting client decode confirmation over a `160–515 ms` RTT pipe, `40 ms` re-emits `4–12` duplicate IDRs per RTT! Each IDR is 10–30x larger than a P-frame, immediately saturating the 256 KB TCP pipe and triggering `FlowTier::Red` self-inflicted congestion.
3. **Client 350 ms IDR Cooldown (`MediaPipeline.kt`)**:
   - Shorter than a `500 ms` SoftBank spike RTT, causing the client to fire a second `REQUEST_IDR` before the first IDR can arrive.

**Design Choices Derived**:
- Separate `IdrReason::Initial` / `IdrReason::SurfaceRecreated` (immediate bypass) from `IdrReason::Recovery` / `IdrReason::DecodeError` (coalesced under adaptive cooldown `max(500 ms, ewma_rtt_ms.clamp(200, 1500))`).
- Do not bump `media_epoch` or reset `StaticFrameFilter` repeatedly inside the recovery cooldown window when no display/encoder config changed.
- Raise `STATIC_IDR_RESEND_COOLDOWN` to `max(350 ms, ewma_rtt_ms + 100 ms)` and clear `need_vcfg`/`force_idr_flag` once an IDR is queued for the current epoch.
- Scale client `MediaPipeline.requestIdrThrottled` cooldown to `max(350 ms, ewmaRttMs * 1.5)` clamped to `1500 ms`.

---

## 4. Mapping Summary: `sim-net` Profiles & Quantitative Targets

To validate these optimizations deterministically before deployment, `crates/sim-net` models two Japan SoftBank + Dual-Proxy presets:

| Preset | Leg | Baseline RTT | Jitter | Spike Prob / RTT / Hold | Reorder % | Loss % | Bandwidth | FakeIP SYN-ACK / Cold Stall |
|---|---|---|---|---|---|---|---|---|
| `dual_jp_proxy` | `leg_a` (Client-Proxy-VPS) | 160 ms | 24 ms | 8.0% / 515 ms / 450 ms | 1.5% | 0.4% | 18 Mbps | 11 ms / 2,400 ms |
| `dual_jp_proxy` | `leg_b` (JP VPS-Host) | 35 ms | 8 ms | 2.0% / 140 ms / 200 ms | 0.0% | 0.1% | 50 Mbps | 0 ms / 0 ms |
| `softbank_spike_heavy` | `leg_a` (Stress) | 165 ms | 32 ms | 15.0% / 530 ms / 500 ms | 4.0% | 1.5% | 12 Mbps | 14 ms / 2,800 ms |
| `softbank_spike_heavy` | `leg_b` (VPS-Host) | 40 ms | 10 ms | 3.0% / 160 ms / 250 ms | 0.0% | 0.2% | 40 Mbps | 0 ms / 0 ms |

Every architectural mitigation above maps directly to measurable improvements in `crates/sim-net/examples/proxy_bench.rs` across:
- `effective_fps` (eliminating 60 -> 30 fps halving and BDP=12 starvation),
- `frame_pacing_variance_ms2` & `inter_frame_jitter_p95_ms`,
- `idr_count` (eliminating 4–12x IDR storms per spike),
- `static_screen_kbps` (steady-state near-zero overhead), and
- `cold_handshake_success_rate` (eliminating 4 s timeout failures under 2.4–2.8 s FakeIP cold stalls).

---

## 5. Evolution Through `v1.1.2` (Current Architecture Mapping)

| `v0.4.0` (`126d4b8`) Bottleneck | `v1.1.2` Resolution | Primary Implementation |
|---|---|---|
| Cold `RPT1` TCP handshake over FakeIP (`4 s` timeout, TLS/WSS fallback) | Replaced default path with single-port **`9444/UDP` `Noise-IKpsk2` true 0-RTT** (`<=1150B`, zero-cert, silent drop) + Happy Eyeballs (`120 ms` stagger) + `5 min` warm addr cache. Legacy `RPT1` keeps `8 s` timeout & `;rpt-ka=1`. | `crates/core-proto/src/noise_udp.rs`, `crates/core-transport/src/noise_udp.rs`, `crates/relay-server/src/noise_udp.rs` |
| No-op standby keepalive behind FakeIP TUN | `relay-server` echoes `NOISE_INNER_KEEPALIVE` (`0x04`) in session & directory loops; client idle timeout raised to `45 s` (relay `70 s`) with graceful `NOISE_INNER_CLOSE` (`0x05`). | `crates/relay-server/src/noise_udp.rs`, `crates/core-transport/src/noise_udp.rs` |
| 1.5–4.0% UDP reordering & loss corrupting video | Adaptive **GF(256) RS-FEC** (`FecMode::{Auto, Always, Off}`) + E2E `rx_loss_permille` telemetry + burst **TX pacing** (client `6 pkts/1 ms`, relay `8 pkts/1 ms`, `1024` cap). | `crates/core-transport/src/udp_fec.rs`, `crates/core-transport/src/noise_udp.rs`, `crates/relay-server/src/noise_udp.rs` |
| Lost/out-of-order P-frames entering `MediaCodec` ("花屏") | Client **`VideoContinuityGuard`** (`VIDEO_REORDER_WINDOW = 6`, `45 ms` hold; drops broken chains & waits for IDR) + host **GOP-safe queues** (`push_gop_safe`). | `crates/core-client/src/client_session.rs`, `crates/host-windows/src/pipeline.rs` |
| Fixed `in_flight` clamps starving clean high-RTT links | Excess-delay QoS (`FlowTier`) with transport-switch baseline reset and standing-queue anti-drift. | `crates/core-proto/src/flow.rs`, `crates/host-windows/src/flow.rs` |
| Coupled relay URI & single-platform host | Decoupled **`rp-key://v1/`** + editable domain/port, GeoIP APNIC guard, **unified Android Root Host**, and built-in **PC WebCodecs Viewer** (`/host/remote/hosts`, `/ws/viewer`). | `crates/core-proto/src/pairing.rs`, `crates/relay-server/src/geo.rs`, `android/.../host/`, `crates/host-windows/src/viewer.rs` |
