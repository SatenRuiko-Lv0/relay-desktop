#!/usr/bin/env bash
set -euo pipefail

RELAY_BIN=""
PUBLIC_HOST=""
WSS_PORT="9443"
QUIC_PORT="9444"
ADMIN_PORT="9445"
CONFIG_DIR="/etc/relay-server"
RELAY_USER="relay"
FORCE_INIT=0
EXTRA_SANS=()

usage() {
  cat <<'EOF'
Usage: deploy-relay-vps.sh [OPTIONS]

Idempotent Linux VPS setup for relay-server (systemd, no Docker).

Options:
  --bin <PATH>          Path to prebuilt relay-server binary (default: build via cargo)
  --public-host <HOST>  Public IP or DNS domain for rp-cfg:// URI & TLS SAN
  --wss-port <PORT>     WSS listen port (default: 9443)
  --quic-port <PORT>    QUIC listen port (default: 9444)
  --admin-port <PORT>   Localhost Admin HTTP port (default: 9445)
  --config-dir <DIR>    Config & cert directory (default: /etc/relay-server)
  --user <USER>         Dedicated system user (default: relay)
  --san <HOST_OR_IP>    Additional TLS SAN (repeatable)
  --force-init          Re-generate relay.toml and TLS certificate even if present
  -h, --help            Show this help message
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --bin)
      RELAY_BIN="$2"
      shift 2
      ;;
    --public-host)
      PUBLIC_HOST="$2"
      shift 2
      ;;
    --wss-port)
      WSS_PORT="$2"
      shift 2
      ;;
    --quic-port)
      QUIC_PORT="$2"
      shift 2
      ;;
    --admin-port)
      ADMIN_PORT="$2"
      shift 2
      ;;
    --config-dir)
      CONFIG_DIR="$2"
      shift 2
      ;;
    --user)
      RELAY_USER="$2"
      shift 2
      ;;
    --san)
      EXTRA_SANS+=("$2")
      shift 2
      ;;
    --force-init)
      FORCE_INIT=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

if [[ "${EUID:-$(id -u)}" -ne 0 ]]; then
  echo "Error: deploy-relay-vps.sh must be run as root (e.g. sudo $0 ...)" >&2
  exit 1
fi

INSTALL_BIN="/usr/local/bin/relay-server"
if [[ -n "$RELAY_BIN" ]]; then
  if [[ ! -f "$RELAY_BIN" ]]; then
    echo "Error: specified binary does not exist: $RELAY_BIN" >&2
    exit 1
  fi
  install -m 0755 "$RELAY_BIN" "$INSTALL_BIN"
elif [[ -x "./target/release/relay-server" ]]; then
  install -m 0755 "./target/release/relay-server" "$INSTALL_BIN"
elif command -v cargo >/dev/null 2>&1 && [[ -f "./Cargo.toml" ]]; then
  echo "Building relay-server in release mode..."
  cargo build --release -p relay-server
  install -m 0755 "./target/release/relay-server" "$INSTALL_BIN"
elif [[ ! -x "$INSTALL_BIN" ]]; then
  echo "Error: relay-server binary not found; pass --bin <path> or run from repo root with cargo." >&2
  exit 1
fi

if ! id -u "$RELAY_USER" >/dev/null 2>&1; then
  useradd --system --no-create-home --shell /usr/sbin/nologin "$RELAY_USER"
fi

install -d -m 0700 -o "$RELAY_USER" -g "$RELAY_USER" "$CONFIG_DIR"

CONFIG_FILE="$CONFIG_DIR/relay.toml"
if [[ ! -f "$CONFIG_FILE" || "$FORCE_INIT" -eq 1 ]]; then
  INIT_ARGS=(
    init
    --out "$CONFIG_FILE"
    --listen "0.0.0.0:${WSS_PORT}"
    --quic-listen "0.0.0.0:${QUIC_PORT}"
    --admin-listen "127.0.0.1:${ADMIN_PORT}"
  )
  if [[ -n "$PUBLIC_HOST" ]]; then
    INIT_ARGS+=(--public-host "$PUBLIC_HOST")
  fi
  if [[ ${#EXTRA_SANS[@]} -gt 0 ]]; then
    for san in "${EXTRA_SANS[@]}"; do
      INIT_ARGS+=(--san "$san")
    done
  fi
  if [[ "$FORCE_INIT" -eq 1 ]]; then
    INIT_ARGS+=(--force)
  fi
  "$INSTALL_BIN" "${INIT_ARGS[@]}"
else
  echo "Preserving existing config at $CONFIG_FILE (use --force-init to regenerate)."
fi

chown -R "$RELAY_USER:$RELAY_USER" "$CONFIG_DIR"
chmod 0700 "$CONFIG_DIR"
chmod 0600 "$CONFIG_FILE" "$CONFIG_DIR/relay.key"
chmod 0644 "$CONFIG_DIR/relay.crt"

UNIT_FILE="/etc/systemd/system/relay-server.service"
cat >"$UNIT_FILE" <<EOF
[Unit]
Description=Zero-Trust Dual-Channel Remote Desktop Relay Server
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=${RELAY_USER}
Group=${RELAY_USER}
ExecStart=${INSTALL_BIN} run --config ${CONFIG_FILE}
Restart=always
RestartSec=3
LimitNOFILE=65536
NoNewPrivileges=yes
PrivateTmp=yes
ProtectSystem=strict
ProtectHome=yes
ReadWritePaths=${CONFIG_DIR}
ProtectKernelTunables=yes
ProtectKernelModules=yes
ProtectControlGroups=yes

[Install]
WantedBy=multi-user.target
EOF

chmod 0644 "$UNIT_FILE"
systemctl daemon-reload
systemctl enable relay-server.service
systemctl restart relay-server.service

echo ""
echo "relay-server deployed and started via systemd (relay-server.service)."
echo "Firewall reminder: allow TCP ${WSS_PORT} (WSS) and UDP ${QUIC_PORT} (QUIC); keep TCP ${ADMIN_PORT} localhost-only."
echo "To rotate relay_token live: sudo -u ${RELAY_USER} ${INSTALL_BIN} rotate-token --config ${CONFIG_FILE} --kick-existing"
