# relay-desktop

Low-latency, zero-trust dual-channel remote desktop system built with a single **Rust core** (`core-proto`, `core-transport`, `core-client`, `core-client-ffi` via UniFFI), a lightweight self-hosted Linux **VPS relay** (`relay-server`), a native **Windows host** (`host-windows`), and a native Kotlin/Compose **Android client** (`android`) featuring UU Remote–inspired mobile touch controls.

## Highlights

- **Proxy- & Cross-Region-Friendly Dual-Channel Transport**:
  - Separate **Control** (mouse/keyboard/cursor/clipboard) and **Media** (H.264 video) connections so video stalls never block input (zero head-of-line blocking).
  - Supports **QUIC (UDP)** and **WSS (TCP/TLS 1.3)** with automatic racing (`AutoTransport`), plus optional **LAN Direct Offload** when on the same Wi-Fi/hotspot.
- **Zero-Trust End-to-End Encryption (E2EE)**:
  - **Layer 1 (VPS Admission)**: 256-bit `relay_token` + TLS certificate SHA-256 pinning (`rp-cfg://v1/...` URI / QR). Live token rotation supported without restarting.
  - **Layer 2 (Device Pairing & Session Keys)**: First-time one-time pairing code + Ed25519 identity pinning (`rp-pair://v1/...`), followed by per-session ephemeral **X25519 + HKDF-SHA256 + ChaCha20-Poly1305** dynamic keys. The VPS only forwards opaque ciphertext.
- **Ultra-Lightweight Linux Relay (~3–6 MB RAM)**:
  - Single static `x86_64-unknown-linux-musl` binary, runs effortlessly on minimal `e2-micro` / 512 MB RAM VPS instances via hardened `systemd`.
- **Windows Host (`host-windows`)**:
  - DXGI Desktop Duplication with automatic WGC fallback, Media Foundation H.264 encoder with automatic HW/SW fallback and high-refresh-rate FPS negotiation, active congestion control, cursor bitmap caching, Unicode IME injection, privacy blackout screen, and localhost CLI/tray IPC.
- **Android Client (`android`, UU Remote–Style Touch UX)**:
  - **3 input modes**: Trackpad / Pointer (default), Touch-Mouse (point-and-tap with long-press RMB/drag & zoomed 1-finger pan), and Native 10-Point Multi-Touch.
  - Draggable **Virtual Mouse Pad** (L/R press-and-hold, middle wheel strip, single-hand drag lock).
  - Floating **Quick Keyboard Bar** with **sticky modifiers** (`Ctrl`/`Alt`/`Shift`/`Win`), `F1–F12`, PC shortcuts, and direct Chinese IME commit.
  - Zoomed cursor-follow auto-pan, 0 ms local cursor & touch ripple/haptic feedback, auto-dimming edge-snapping floating orb, immersive fullscreen, and one-tap landscape/portrait toggle.

## Architecture & Protocol Docs

- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)
- [docs/PROTOCOL.md](docs/PROTOCOL.md)

## Quick Start

### 1. Deploy `relay-server` on your Linux VPS

**Option A — Prebuilt static binary (recommended, no Rust needed on VPS):**

```bash
curl -fsSL https://raw.githubusercontent.com/SatenRuiko-Lv0/relay-desktop/main/scripts/install-relay-vps.sh \
  | sudo bash -s -- --public-host <YOUR_VPS_IP_OR_DOMAIN>
```

*(For a private repo, pass `GITHUB_TOKEN=<PAT>` with `sudo -E` and `-H "Authorization: Bearer $GITHUB_TOKEN"` to `curl`, or copy the prebuilt binary and run `sudo ./scripts/deploy-relay-vps.sh --bin ./relay-server-linux-x86_64 --public-host <IP>`.)*

Open firewall ports **TCP `9443`** (WSS) and **UDP `9444`** (QUIC). Keep TCP `9445` localhost-only.
Save the printed `rp-cfg://v1/...` URI.

Rotate the relay token live anytime:

```bash
sudo -u relay /usr/local/bin/relay-server rotate-token --config /etc/relay-server/relay.toml --kick-existing
```

### 2. Run Windows Host

```powershell
cargo build --release -p host-windows --bins
.\target\release\host-daemon.exe --relay-cfg "rp-cfg://v1/..." --fps 60
```

Generate a one-time pairing code + `rp-pair://v1/...` URI in another terminal:

```powershell
.\target\release\host-cli.exe pair
```

### 3. Build & Install Android Client

```powershell
# 1. Build Rust UniFFI shared libraries (requires Android NDK & cargo-ndk)
.\scripts\build-android-ffi.ps1 -Profile release

# 2. Assemble APK
cd android
.\gradlew.bat assembleDebug
```

Install `android/app/build/outputs/apk/debug/app-debug.apk` on your phone, paste/scan the `rp-pair://v1/...` or `rp-cfg://v1/...` URI, and connect.

## Workspace Layout

```
crates/
  core-proto/        Wire framing, postcard messages, E2EE X25519/HKDF/ChaCha20-Poly1305
  core-transport/    WSS + QUIC + AutoTransport + LAN direct probe
  core-client/       Host & Client session state machines, pairing, TrustStore
  core-client-ffi/   UniFFI bridge for Android
  relay-server/      Zero-trust dual-channel VPS relay & admin token rotation
  sim-net/           Deterministic multi-hop network simulator (RTT/jitter/loss/blackhole)
  host-windows/      Windows capture (DXGI/WGC), MF H.264 encode, input/display/IPC
android/             Native Kotlin + Jetpack Compose Android client
scripts/             VPS deployment & Android FFI build helpers
tests/e2e/           Multi-tier end-to-end verification suite
```
