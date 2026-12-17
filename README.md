# relay-desktop

Low-latency, zero-trust dual-channel remote desktop system built with a single **Rust core** (`core-proto`, `core-transport`, `core-client`, `core-client-ffi` via UniFFI), a lightweight self-hosted Linux **VPS relay** (`relay-server`), a zero-UAC native **Windows desktop host app** (`relay-host-app.exe`), and a native Kotlin/Compose **Material 3** Android client (`android`).

## Highlights

- **Personal-VPS Unified Key & Auto-Discovery (No Expiring Codes)**:
  - Your self-hosted VPS issues **one long-lived key URI** (`rp-cfg://v1/...`, rotatable live anytime).
  - Enter that same VPS key in the Windows desktop app and Android app: online PCs announce themselves to the authenticated `/v1/directory` channel and appear automatically in the Android **「电脑」** tab for 1-tap encrypted connection.
  - Full **Device Audit & Blocklist** on Windows: view every device that has ever connected (name, Ed25519 Device ID, connection count, last active time, live online indicator) with 1-click **Kick / Block / Unblock / Remove**. Legacy one-time pairing codes remain available as an optional fallback.
- **Zero-Trust End-to-End Encryption (E2EE)**:
  - **Layer 1 (VPS Admission)**: 256-bit `relay_token` + TLS certificate SHA-256 pinning (`rp-cfg://v1/...`).
  - **Layer 2 (Per-Session E2EE)**: Ed25519 identity pinning + ephemeral **X25519 + HKDF-SHA256 + ChaCha20-Poly1305** dynamic keys. The VPS only forwards opaque ciphertext.
- **Proxy- & Cross-Region-Friendly Dual-Channel Transport**:
  - Separate **Control** (mouse/keyboard/cursor/clipboard, 3-lane prioritized writer) and **Media** (H.264 video) channels eliminate input head-of-line blocking.
  - Excess-delay BDP-aware congestion control keeps high bitrate and smooth framerate across high-RTT cross-region links without collapsing on jitter spikes.
  - Supports **Raw TCP (`RPT1`)**, **QUIC (UDP)**, and **WSS (TCP/TLS 1.3)** racing (`AutoTransport`), plus optional **LAN Direct Offload**.
- **Zero-UAC Windows Host App (`relay-host-app.exe`)**:
  - Install-and-run per-user app (`%LOCALAPPDATA%\RelayDesktop\relay-host-app.exe`) with single-instance window focus, system tray support, optional `HKCU\...\Run` logon autostart (no UAC prompt), DXGI capture with event-driven Media Foundation hardware H.264, real OS cursor sync, privacy blackout screen, native lock/restart/shutdown actions, and live device security audit.
  - Optional 1-click **System Enhancement Service (`RelayDesktopService`)** in WebUI: enables clicking/closing elevated Administrator windows (e.g. Task Manager, UAC prompts) via hardened SDDL Named Pipe routing and 1-tap Windows Lock Screen (`Winlogon`) auto-unlock.
- **Android Client (`android`, Liquid Glass + Material 3)**:
  - Full-app Apple iOS 26 **Liquid Glass** interface (`miuix-blur` AGSL real-time optical refraction on API 33+ with crystal glass fallback on API 26–32, Kyant G2 continuous squircles) across the 3-tab shell (**「电脑」**, **「记录」**, **「设置」**) and remote-session sidebars/drawers/HUD/virtual mouse.
  - Hardware `MediaCodec` low-latency decoding with skip-to-latest rendering.
  - Default **Direct Touch** + always-available compact Liquid Glass **Radial Virtual Mouse**, explicit `双指画面放大` toggle (default OFF), direct native soft keyboard (`BaseInputConnection` with Pinyin-safe Backspace & hold-delete), upper-left swipe-out customizable shortcut rail (instant Lock, 2-step confirmed Restart/Shutdown), tap-only left `屏1/2` monitor switcher, pure automatic clipboard sync, and local `AndroidKeyStore` AES-256-GCM **1-tap Lock Screen Unlock**.

## Architecture & Protocol Docs

- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)
- [docs/PROTOCOL.md](docs/PROTOCOL.md)

## Quick Start

### 1. Install or Update `relay-server` on Linux VPS (`x86_64`)

Fresh install (downloads the latest release binary, verifies `SHA256SUMS.txt`, initializes `/etc/relay-server/relay.toml`, starts `relay-server.service`, checks `/health`, and prints your `rp-cfg://v1/...` URI):

```bash
curl -fsSL https://raw.githubusercontent.com/SatenRuiko-Lv0/relay-desktop/main/scripts/install-relay-vps.sh \
  | sudo bash -s -- --public-host <YOUR_VPS_IP_OR_DOMAIN>
```

In-place update (atomically replaces the binary and restarts the service while preserving `/etc/relay-server/relay.toml`, TLS certificate, custom ports, and `rp-cfg://v1/...` URI):

```bash
curl -fsSL https://raw.githubusercontent.com/SatenRuiko-Lv0/relay-desktop/main/scripts/install-relay-vps.sh \
  | sudo bash -s -- --update
```

Open firewall ports **TCP `9443`** (Raw TCP + WSS) and **UDP `9444`** (QUIC). Keep TCP `9445` localhost-only.

Rotate the relay token live anytime:

```bash
sudo -u relay /usr/local/bin/relay-server rotate-token --config /etc/relay-server/relay.toml --kick-existing
```

### 2. Install or Update Windows Desktop Host App (Zero UAC)

One-line per-user install / update in PowerShell (installs to `%LOCALAPPDATA%\RelayDesktop\relay-host-app.exe`, verifies `SHA256SUMS.txt`, enables `HKCU` logon autostart, creates a Start Menu shortcut, and launches — no administrator prompt):

```powershell
irm https://raw.githubusercontent.com/SatenRuiko-Lv0/relay-desktop/main/scripts/install-host-windows.ps1 | iex
```

Or download `relay-host-app-windows-x86_64.exe` directly from [GitHub Releases](https://github.com/SatenRuiko-Lv0/relay-desktop/releases) and double-click to run immediately:

1. Paste your VPS `rp-cfg://v1/...` URI and click **「保存并上线」**.
2. To uninstall later: `.\scripts\install-host-windows.ps1 -Uninstall`.

### 3. Install Android Client

Download `relay-desktop-android.apk` from [GitHub Releases](https://github.com/SatenRuiko-Lv0/relay-desktop/releases):

1. Open the app and paste the same `rp-cfg://v1/...` VPS URI.
2. Your online Windows PCs appear automatically under **「电脑」** — tap **「立即控制」** to enter full-screen landscape remote desktop.

## Workspace Layout

```
crates/
  core-proto/        Wire framing, postcard messages, E2EE X25519/HKDF/ChaCha20-Poly1305
  core-transport/    Raw TCP + WSS + QUIC + AutoTransport + LAN direct probe
  core-client/       Host & Client session engines, VPS directory, pairing, TrustStore
  core-client-ffi/   UniFFI bridge for Android
  relay-server/      Zero-trust dual-channel VPS relay, /v1/directory & live token rotation
  sim-net/           Deterministic multi-hop network simulator (RTT/jitter/loss/blackhole)
  host-windows/      Zero-UAC native Windows GUI host app, DXGI capture, MF H.264, input/IPC
android/             Native Kotlin + Compose (Material 3) Android client
scripts/             Linux VPS, Windows host & Android FFI install/build scripts
tests/e2e/           Multi-tier end-to-end verification suite
```
