# `relay-server` Upgrade Runbook (High-RTT Proxy & `RPT1` Keepalive Release)

> **Scope & Safety**: This runbook covers upgrading a self-hosted `relay-server` binary locally built from source. Never embed real VPS public IPs, domains, SSH usernames, or `relay_token` / `admin_secret` values in repository files. All examples below use RFC 5737 (`203.0.113.10`) and `relay.example` placeholders.

---

## 1. Summary of `relay-server` Changes

1. **BDP-Sized Raw TCP Socket Buffers (`1 MB`)**:
   - `crates/relay-server/src/tcp_relay.rs` raises `RAW_TCP_SOCKET_BUF_BYTES` from `256 KiB` to `1024 * 1024` (`1 MiB`) with `TCP_NODELAY = true` and `HANDSHAKE_TIMEOUT = 8s`.
   - Removes the `~4.1 Mbps` TCP throughput ceiling on `200–500 ms` high-RTT dual-proxy paths (`60 fps` streaming) and prevents premature handshake drops behind cold `1.8–3.0 s` proxy tunnels.
2. **Backward-Compatible `RPT1` Standby Keepalive (`;rpt-ka=1`)**:
   - Upgraded `relay-server` appends `;rpt-ka=1` inside the UTF-8 `RelayReply.reason` field on accepted `RPT1` `Channel::Control` registrations without altering the binary headers of `RPN1`, `RPR1`, or `RR`.
   - On `Channel::Control` framed forwarding, `relay-server` swallows 0-length records (`[0, 0, 0, 0]`) **before** calling `RelayHub::take_forward_target` (never in `Channel::Media` zero-copy `copy_bidirectional` mode).
   - **Zero-downtime peer compatibility**:
     - Legacy `v0.4.0` clients ignore `;rpt-ka=1` in `RelayReply.reason` (only inspecting `RelayStatus`) and continue using `v0.4.0` no-op keepalives.
     - Upgraded clients check `reply.supports_raw_tcp_keepalive()` (`reason.contains("rpt-ka=1")`) and **only** emit `[0, 0, 0, 0]` keepalives when connected to an upgraded relay (returning `Ok(())` against legacy `v0.4.0` relays).

---

## 2. Build the Upgraded `relay-server` Binary

Build for Linux `x86_64` (standard VPS target) or the host platform:

```bash
# On Linux build host (or cross-compile for x86_64-unknown-linux-gnu):
cargo build --release -p relay-server

# Verify unit & integration tests before deploying:
cargo test -p relay-server
```

Binary output path:
`target/release/relay-server` (or `target/<triple>/release/relay-server`).

---

## 3. Pre-Upgrade Checks & Config Backup

On the target relay host (`relay.example` / `203.0.113.10`):

```bash
# 1. Inspect current service status and config path (do not overwrite relay.toml)
sudo systemctl status relay-server --no-pager

# 2. Back up the active binary and configuration (preserving relay_token & TLS certs)
sudo cp /usr/local/bin/relay-server /usr/local/bin/relay-server.bak.$(date +%Y%m%d%H%M%S)
sudo cp /etc/relay-server/relay.toml /etc/relay-server/relay.toml.bak.$(date +%Y%m%d%H%M%S)

# 3. Verify kernel TCP buffer ceilings allow >= 1 MiB SO_SNDBUF / SO_RCVBUF
sysctl net.core.rmem_max net.core.wmem_max
# Recommended if currently < 2097152:
# sudo sysctl -w net.core.rmem_max=4194304 net.core.wmem_max=4194304
```

---

## 4. Rolling Binary Replacement & Restart

```bash
# 1. Stage the new binary with executable permissions
sudo install -m 0755 ./relay-server /usr/local/bin/relay-server.new

# 2. Stop service briefly, swap atomically, and restart
sudo systemctl stop relay-server
sudo mv /usr/local/bin/relay-server.new /usr/local/bin/relay-server
sudo systemctl start relay-server

# 3. Confirm active health and logs
sudo systemctl status relay-server --no-pager
sudo journalctl -u relay-server -n 50 --no-pager
```

---

## 5. Post-Upgrade Verification

1. **Admin Health Endpoint** (bound to loopback `127.0.0.1:9445` or configured `admin_listen`):
   ```bash
   curl -fsS http://127.0.0.1:9445/health
   ```
2. **Legacy `v0.4.0` Client Smoke Check**:
   - Connect an un-upgraded `v0.4.0` client/host via `RPT1` (`TransportMode::TcpRelay`) and `WSS` (`TransportMode::ForceWss`); verify `PeerPaired` and `MediaBound` succeed identically.
3. **Upgraded Client Keepalive & Throughput Check**:
   - Connect an upgraded host/client in `TransportMode::TcpRelay`:
     - Verify `RawTcpTransport::supports_keepalive()` is `true` (initial `RelayReply.reason` contains `rpt-ka=1`).
     - Verify host standby remains alive across >60 s idle behind a FakeIP/NAT proxy without spurious `PeerDisconnected` or `Truncated` errors.
     - Verify `Quic` and `Wss` paths remain unaffected.

---

## 6. Rollback Procedure

If any issue is observed after restart:

```bash
sudo systemctl stop relay-server
sudo mv /usr/local/bin/relay-server.bak.<TIMESTAMP> /usr/local/bin/relay-server
sudo systemctl start relay-server
sudo systemctl status relay-server --no-pager
```

Because `RPN1`, `RPR1`, `RR`, `RP`, and E2EE wire formats are 100% unchanged, rolling back requires zero client or `relay.toml` changes.
