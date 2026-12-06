# relay-desktop

Low-latency, zero-trust dual-channel remote desktop system built with a single **Rust core** (`core-proto`, `core-transport`, `core-client`, `core-client-ffi` via UniFFI), a lightweight self-hosted Linux **VPS relay** (`relay-server`), a native **Windows desktop GUI host app** (`relay-host-app.exe`), and a native Kotlin/Compose **Android client** (`android`) featuring an Apple iOS 26 **Liquid Glass** (Miuix + Kyant Capsule) interface and UU Remote–inspired mobile touch controls.

## Highlights

- **Personal-VPS Unified Key & Auto-Discovery (No Expiring Codes)**:
  - Your self-hosted VPS issues **one long-lived key URI** (`rp-cfg://v1/...`, rotatable live anytime).
  - Enter that same VPS key in the Windows desktop app and Android app: online PCs announce themselves to the authenticated `/v1/directory` channel and appear automatically in the Android **「电脑」** tab for 1-tap encrypted connection.
  - Full **Device Audit & Blocklist** on Windows: view every device that has ever connected (name, Ed25519 Device ID, connection count, last active time, live online indicator) with 1-click **Kick / Block / Unblock / Remove**. Legacy one-time pairing codes remain available as an optional fallback.
- **Zero-Trust End-to-End Encryption (E2EE)**:
  - **Layer 1 (VPS Admission)**: 256-bit `relay_token` + TLS certificate SHA-256 pinning (`rp-cfg://v1/...`).
  - **Layer 2 (Per-Session E2EE)**: Ed25519 identity pinning + ephemeral **X25519 + HKDF-SHA256 + ChaCha20-Poly1305** dynamic keys. The VPS only forwards opaque ciphertext.
- **Proxy- & Cross-Region-Friendly Dual-Channel Transport**:
  - Separate **Control** (mouse/keyboard/cursor/clipboard) and **Media** (H.264 video) channels eliminate input head-of-line blocking.
  - BDP-aware congestion control keeps high bitrate and smooth framerate even across high-RTT cross-region links (e.g. 250–350 ms).
  - Supports **QUIC (UDP)** and **WSS (TCP/TLS 1.3)** racing (`AutoTransport`), plus optional **LAN Direct Offload**.
- **Native Windows Host Desktop App (`relay-host-app.exe`)**:
  - Clean double-clickable native Windows GUI (Edge WebView2 + system tray, minimizes to tray on close), DXGI/WGC capture, Media Foundation H.264 encoder, real OS cursor sync, UIPI elevation detection with 1-click **Run as Administrator** relaunch, privacy blackout screen, and live device security audit.
- **Android Client (`android`, Miuix Liquid Glass + UU Remote Touch UX)**:
  - 3-tab iOS 26 Liquid Glass shell (**「电脑」**, **「记录」**, **「设置」**) with AGSL optical refraction, floating capsule bottom bar, Light/Dark/System themes, and Monet dynamic color support.
  - **Auto-landscape** upon entering a remote desktop session (configurable in Settings).
  - **3 touch modes** (Trackpad, Touch-Mouse, Native 10-Point Multi-Touch), draggable Virtual Mouse Pad, Floating Quick Keyboard Bar with sticky modifiers, 0 ms local cursor & touch ripple/haptic feedback.

## Architecture & Protocol Docs

- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)
- [docs/PROTOCOL.md](docs/PROTOCOL.md)

## Quick Start

### 1. Deploy (or Upgrade) `relay-server` on your Linux VPS

```bash
curl -fsSL https://raw.githubusercontent.com/SatenRuiko-Lv0/relay-desktop/main/scripts/install-relay-vps.sh \
  | sudo bash -s -- --public-host <YOUR_VPS_IP_OR_DOMAIN>
```

*Re-running the same command upgrades `relay-server` to the latest release while preserving your existing `/etc/relay-server/relay.toml`, TLS certificate, and `rp-cfg://v1/...` URI.*

Open firewall ports **TCP `9443`** (WSS) and **UDP `9444`** (QUIC). Keep TCP `9445` localhost-only.

Rotate the relay token live anytime:

```bash
sudo -u relay /usr/local/bin/relay-server rotate-token --config /etc/relay-server/relay.toml --kick-existing
```

### 2. Run Windows Desktop Host App

Download `relay-host-app-windows-x86_64.exe` from [GitHub Releases](https://github.com/SatenRuiko-Lv0/relay-desktop/releases) (or build with `cargo build --release -p host-windows --bin relay-host-app`):

1. Double-click `relay-host-app.exe` (for full control over elevated Windows apps such as Task Manager or admin terminals, click **「以管理员权限重启」** inside the app).
2. Paste your VPS `rp-cfg://v1/...` URI and click **「保存并上线」**.

*(Headless CLI binaries `host-daemon.exe` and `host-cli.exe` remain available for scripted or server deployments.)*

### 3. Install Android Client

Download `relay-desktop-android.apk` from [GitHub Releases](https://github.com/SatenRuiko-Lv0/relay-desktop/releases) (or build locally with `scripts/build-android-ffi.ps1` + `android/gradlew assembleDebug`):

1. Open the app and paste the same `rp-cfg://v1/...` VPS URI.
2. Your online Windows PCs appear automatically under **「电脑」** — tap **「立即控制」** to enter full-screen landscape remote desktop.

## Workspace Layout

```
crates/
  core-proto/        Wire framing, postcard messages, E2EE X25519/HKDF/ChaCha20-Poly1305
  core-transport/    WSS + QUIC + AutoTransport + LAN direct probe
  core-client/       Host & Client session engines, VPS directory, pairing, TrustStore
  core-client-ffi/   UniFFI bridge for Android
  relay-server/      Zero-trust dual-channel VPS relay, /v1/directory & live token rotation
  sim-net/           Deterministic multi-hop network simulator (RTT/jitter/loss/blackhole)
  host-windows/      Native Windows GUI host app, DXGI/WGC capture, MF H.264, input/IPC
android/             Native Kotlin + Compose (Miuix Liquid Glass) Android client
scripts/             VPS deployment & Android FFI build helpers
tests/e2e/           Multi-tier end-to-end verification suite
```
