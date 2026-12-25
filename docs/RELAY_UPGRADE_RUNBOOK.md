# `relay-server` Upgrade Runbook (v1.1.2 — Noise-UDP 0-RTT & Media Resilience)

> **Scope & Safety**: This runbook covers deploying and upgrading a self-hosted `relay-server` to **v1.1.2** (single-port `9444/UDP` `Noise-IKpsk2` 0-RTT relay + GeoIP guard + keepalive echo + paced TX). Never embed real VPS public IPs, domains, SSH usernames, or `relay_token` / `admin_secret` / `rp-key://v1/...` values in repository files. All examples use RFC 5737 (`203.0.113.10`) and `relay.example` placeholders.

---

## 1. Release Highlights (`v1.1.0` – `v1.1.2`)

- **v1.1.0 — Single-Port `9444/UDP` `Noise-IKpsk2` 0-RTT Relay**:
  - Replaces mandatory TLS/TCP exposure with a zero-certificate, silent-drop dual-stack UDP listener on `9444/UDP` (IPv4 + companion `[::]` IPv6), multiplexing private STUN reflection (`[0x00, 'R', 'P', 'S']`), directory RPC (`DIR:`), and peer relay traffic (`0x10`/`0x11`/`0x12`).
  - Introduces decoupled address-independent keys (`rp-key://v1/<b64(S_pub||PSK)>`) and combined URIs (`rp-udp://v1/<host:port>#<b64>`), keeping legacy `rp-cfg://v1/` and `RPT1`/WSS compatibility.
- **v1.1.1 — Keepalive Echo & Idle Hardening**:
  - `relay-server` echoes `NOISE_INNER_KEEPALIVE` (`0x04`) in both session and directory loops so idle standby peers refresh `last_rx` indefinitely instead of disconnecting at 25 s.
  - Client idle timeout raised to **45 s** (relay idle timeout **70 s**), with graceful `NOISE_INNER_CLOSE` (`0x05`) emission prior to exit.
- **v1.1.2 — Paced Relay TX & E2E FEC Telemetry**:
  - `relay-server` paces outbound bursts (`RELAY_TX_BURST_PKTS = 8`, `RELAY_TX_PACE_INTERVAL = 1 ms`, `MAX_RELAY_PACED_PKTS = 1024`) with priority retention for reliable packets, paired with client-side TX pacing, E2E `rx_loss_permille` telemetry, `VideoContinuityGuard`, and GOP-safe queues.

---

## 2. Recommended Upgrade Path (`scripts/install-relay-vps.sh --update`)

For Linux `x86_64` VPS hosts managed by `systemd`, use the official updater script. It downloads (or accepts `--bin`), verifies SHA-256 + ELF magic, swaps atomically without `ETXTBSY`, preserves `/etc/relay-server/relay.toml` and certs, runs `show-key --migrate-udp-only`, restarts `relay-server`, and checks `/health`:

```bash
# Option A: Upgrade in place from GitHub Release
sudo -E bash scripts/install-relay-vps.sh --update --version v1.1.2

# Option B: Upgrade in place from a locally built binary
sudo bash scripts/install-relay-vps.sh --update --bin ./relay-server
```

---

## 3. Building a Static Linux Binary (Optional)

Prebuilt release binaries target static **musl** Linux `x86_64` so they run on any Debian/Ubuntu/Alpine kernel without glibc version mismatches:

```bash
# Static musl release binary (recommended for VPS portability):
cargo build --release --target x86_64-unknown-linux-musl -p relay-server

# Run server tests before deploying:
cargo test -p relay-server
```

Output path: `target/x86_64-unknown-linux-musl/release/relay-server`.

---

## 4. Pre-Upgrade Backup (Strict Secret Permissions) & Kernel Tuning

> [!CAUTION]
> `/etc/relay-server/relay.toml` holds `relay_token`, `admin_secret`, and Noise private key material. **Never** run bare `cp` under a default `022` umask — always preserve mode `0600` using `cp -p` or `install -m 600`.

On the target relay host (`relay.example` / `203.0.113.10`):

```bash
# 1. Inspect current service status
sudo systemctl status relay-server --no-pager

# 2. Back up binary and config WITHOUT weakening permissions (0600 on relay.toml)
TS="$(date +%Y%m%d%H%M%S)"
sudo cp -p /usr/local/bin/relay-server "/usr/local/bin/relay-server.bak.${TS}"
sudo install -m 0600 -o root -g root /etc/relay-server/relay.toml "/etc/relay-server/relay.toml.bak.${TS}"
# Double-check backup permissions (-rw-------)
sudo ls -l "/etc/relay-server/relay.toml.bak.${TS}"

# 3. Raise kernel UDP/TCP buffer ceilings (recommended 16 MiB for high-BDP bursts)
# Note: relay-server requests up to 4 MiB per UDP socket; install-relay-vps.sh sets 8 MiB.
sudo tee /etc/sysctl.d/99-relay-desktop.conf >/dev/null <<'SYSCTL'
net.core.default_qdisc = fq
net.ipv4.tcp_congestion_control = bbr
net.core.rmem_max = 16777216
net.core.wmem_max = 16777216
net.core.rmem_default = 262144
net.core.wmem_default = 262144
SYSCTL
sudo sysctl -p /etc/sysctl.d/99-relay-desktop.conf
```

---

## 5. Dual-Stack Firewall & GeoIP Lockout Warning

### 5.1 Firewall (`9444/UDP` IPv4 & IPv6)
- **Open**: `9444/UDP` on **both IPv4 and IPv6** (host firewall `ufw`/`firewalld`/`nftables` **and** VPS cloud security group).
- **Optional (legacy only)**: `9443/TCP` is **no longer required** for Noise-UDP 0-RTT clients; keep it closed unless serving pre-v1.1.0 `RPT1`/WSS clients.
- **Keep private**: `9445/TCP` (`admin_listen`) must stay bound to `127.0.0.1:9445` (never exposed publicly).

```bash
# Example (ufw)
sudo ufw allow 9444/udp
# Verify both IPv4 and IPv6 listeners once started:
sudo ss -ulnp | grep 9444
```

### 5.2 APNIC GeoIP `geo_policy = "auto"` Silent-Drop Warning

> [!WARNING]
> Default `geo_policy = "auto"` classifies IPs using the embedded APNIC table (`HK`/`MO`/`TW` are treated as **overseas**):
> - Overseas VPS (`relay.example`) **silently drops** Mainland CN source IPs.
> - Mainland CN VPS **silently drops** overseas source IPs.
>
> Because Noise-UDP drops unauthorized or blocked packets with **0 bytes replied**, a misclassified client or proxy exit appears as a silent timeout (no error packet). If your endpoints legitimately cross regions or test through foreign proxy exits, explicitly pass `--geo-policy allow_all` (or switch it live from an already-permitted client in Settings).

---

## 6. Manual Binary Replacement (When Not Using `--update`)

```bash
sudo install -m 0755 ./relay-server /usr/local/bin/relay-server.new
sudo systemctl stop relay-server
sudo mv -f /usr/local/bin/relay-server.new /usr/local/bin/relay-server

# Ensure UDP-only Noise keys are present in relay.toml and print rp-key://v1 URI
sudo -u relay /usr/local/bin/relay-server show-key --config /etc/relay-server/relay.toml --migrate-udp-only

sudo systemctl start relay-server
sudo systemctl status relay-server --no-pager
sudo journalctl -u relay-server -n 50 --no-pager
```

---

## 7. Post-Upgrade Verification

1. **Loopback Admin Health**:
   ```bash
   curl -fsS http://127.0.0.1:9445/health
   ```
2. **Noise-UDP `9444/UDP` & Keepalive Echo Check (v1.1.1+)**:
   - Connect a v1.1.2 Windows/Android host and leave it idle on standby for **> 60 seconds** behind NAT/FakeIP proxy.
   - Confirm no recurring `Authenticating` / `Reconnecting` loops every ~25 s (verifies `NOISE_INNER_KEEPALIVE` echo + 45 s client / 70 s relay idle timers).
3. **Streaming Continuity & FEC Telemetry Check (v1.1.2)**:
   - Stream 60 fps over Noise-UDP 0-RTT; verify clean recovery under jitter/loss with zero persistent macroblock corruption ("花屏"), bounded TX queue pacing, and live `rx_loss_permille` telemetry feedback.
4. **Legacy `RPT1`/WSS Check (if `9443/TCP` remains enabled)**:
   - Confirm legacy clients still receive `;rpt-ka=1` in `RelayReply.reason` and pass `PeerPaired` / `MediaBound`.

---

## 8. Rollback Procedure & Compatibility Matrix

```bash
sudo systemctl stop relay-server
sudo mv -f "/usr/local/bin/relay-server.bak.<TIMESTAMP>" /usr/local/bin/relay-server
sudo systemctl start relay-server
sudo systemctl status relay-server --no-pager
```

> [!IMPORTANT]
> Rolling back across minor versions is **NOT** always zero-impact. Check this matrix before reverting:

| Rollback Target | Impact on `v1.1.2` Clients | Config / Client Action Required |
|---|---|---|
| **`v1.1.1`** | Safe; keeps `9444/UDP` Noise-UDP 0-RTT & `NOISE_INNER_KEEPALIVE` echo. Loses v1.1.2 relay-side TX burst pacing (`RELAY_TX_BURST_PKTS = 8`). | None (keep existing `relay.toml`). |
| **`v1.1.0`** | **Broken idle standby**: removes `NOISE_INNER_KEEPALIVE` echo -> standby peers drop at ~25 s in `Authenticating` / `Reconnecting` loops. | Upgrade back to `>= v1.1.1` immediately, or avoid idle standby. |
| **`pre-v1.1.0` (`v0.5.x` – `v1.0.x`)** | **Breaking**: no `9444/UDP` Noise-IKpsk2 listener, no `DIR:` UDP directory, no `rp-key://v1/` support. All Noise-UDP 0-RTT clients fail to connect. | Must re-enable `9443/TCP`, distribute legacy `rp-cfg://v1/` configs, and downgrade/reconfigure clients to `RPT1`/WSS/QUIC. |
| **`pre-v0.5.0` (`v0.4.0`)** | **Breaking**: drops `;rpt-ka=1` capability tag and reduces `RPT1` socket buffers back to 256 KiB (~4.1 Mbps ceiling on high-RTT links). | Only for emergency lab testing with `v0.4.0` peers. |
