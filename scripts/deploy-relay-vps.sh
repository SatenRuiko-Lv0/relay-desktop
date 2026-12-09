#!/usr/bin/env bash
set -euo pipefail

RELAY_BIN=""
PUBLIC_HOST=""
WSS_PORT="9443"
QUIC_PORT="9444"
ADMIN_PORT="9445"
WSS_PORT_SET=0
QUIC_PORT_SET=0
ADMIN_PORT_SET=0
CONFIG_DIR="/etc/relay-server"
RELAY_USER="relay"
UPDATE_ONLY=0
FORCE_INIT=0
ROOT_PREFIX=""
EXTRA_SANS=()
HEALTH_RETRIES="${RELAY_HEALTH_RETRIES:-15}"
HEALTH_INTERVAL="${RELAY_HEALTH_INTERVAL:-0.5}"

usage() {
  cat <<'EOF'
Usage: deploy-relay-vps.sh [OPTIONS]

Idempotent Linux VPS setup & update for relay-server from a local binary or
cargo build (systemd, no Docker, atomic binary swap).

Options:
  --bin <PATH>          Path to prebuilt relay-server binary (default: build via cargo)
  --update              Upgrade binary in place, preserving relay.toml & certs
  --public-host <HOST>  Public IP or DNS domain for rp-cfg:// URI & TLS SAN
  --wss-port <PORT>     TCP listen port for Raw TCP + WSS (default: 9443)
  --quic-port <PORT>    QUIC UDP listen port (default: 9444)
  --admin-port <PORT>   Localhost Admin HTTP port (default: 9445)
  --config-dir <DIR>    Config & cert directory (default: /etc/relay-server)
  --user <USER>         Dedicated system user (default: relay)
  --san <HOST_OR_IP>    Additional TLS SAN (repeatable)
  --force-init          Re-generate relay.toml and TLS certificate even if present
  --root <DIR>          Optional installation root prefix (default: /)
  -h, --help            Show this help message
EOF
}

require_arg() {
  if [[ $# -lt 2 || -z "$2" ]]; then
    echo "Error: option '$1' requires a value." >&2
    exit 2
  fi
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --bin)         require_arg "$@"; RELAY_BIN="$2"; shift 2 ;;
    --update)      UPDATE_ONLY=1; shift ;;
    --public-host) require_arg "$@"; PUBLIC_HOST="$2"; shift 2 ;;
    --wss-port)    require_arg "$@"; WSS_PORT="$2"; WSS_PORT_SET=1; shift 2 ;;
    --quic-port)   require_arg "$@"; QUIC_PORT="$2"; QUIC_PORT_SET=1; shift 2 ;;
    --admin-port)  require_arg "$@"; ADMIN_PORT="$2"; ADMIN_PORT_SET=1; shift 2 ;;
    --config-dir)  require_arg "$@"; CONFIG_DIR="$2"; shift 2 ;;
    --user)        require_arg "$@"; RELAY_USER="$2"; shift 2 ;;
    --san)         require_arg "$@"; EXTRA_SANS+=("$2"); shift 2 ;;
    --force-init)  FORCE_INIT=1; shift ;;
    --root)        require_arg "$@"; ROOT_PREFIX="${2%/}"; shift 2 ;;
    -h|--help)     usage; exit 0 ;;
    *)             echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

if [[ "$UPDATE_ONLY" -eq 1 && "$FORCE_INIT" -eq 1 ]]; then
  echo "Error: --update and --force-init cannot be combined." >&2
  exit 2
fi

if [[ "${EUID:-$(id -u)}" -ne 0 ]]; then
  if [[ -z "$ROOT_PREFIX" || "${RELAY_SKIP_ROOT_CHECK:-0}" != "1" ]]; then
    echo "Error: deploy-relay-vps.sh must be run as root (e.g. sudo $0 ...)" >&2
    exit 1
  fi
fi

INSTALL_BIN="${ROOT_PREFIX}/usr/local/bin/relay-server"
EFFECTIVE_CONFIG_DIR="${ROOT_PREFIX}${CONFIG_DIR}"
CONFIG_FILE="${EFFECTIVE_CONFIG_DIR}/relay.toml"
UNIT_FILE="${ROOT_PREFIX}/etc/systemd/system/relay-server.service"

if [[ "$UPDATE_ONLY" -eq 1 && ! -f "$CONFIG_FILE" ]]; then
  echo "Error: --update requested, but ${CONFIG_FILE} does not exist." >&2
  exit 1
fi

STAGE_BIN=""
cleanup() {
  if [[ -n "$STAGE_BIN" && -e "$STAGE_BIN" ]]; then
    rm -f "$STAGE_BIN"
  fi
}
trap cleanup EXIT

atomic_install_bin() {
  local src="$1"
  install -d -m 0755 "$(dirname "$INSTALL_BIN")"
  STAGE_BIN="${INSTALL_BIN}.new.$$"
  install -m 0755 "$src" "$STAGE_BIN"
  mv -f "$STAGE_BIN" "$INSTALL_BIN"
  STAGE_BIN=""
}

if [[ -n "$RELAY_BIN" ]]; then
  if [[ ! -f "$RELAY_BIN" ]]; then
    echo "Error: specified binary does not exist: $RELAY_BIN" >&2
    exit 1
  fi
  atomic_install_bin "$RELAY_BIN"
elif [[ -x "./target/release/relay-server" ]]; then
  atomic_install_bin "./target/release/relay-server"
elif command -v cargo >/dev/null 2>&1 && [[ -f "./Cargo.toml" ]]; then
  echo "Building relay-server in release mode..."
  cargo build --release -p relay-server
  atomic_install_bin "./target/release/relay-server"
elif [[ ! -x "$INSTALL_BIN" ]]; then
  echo "Error: relay-server binary not found; pass --bin <path> or run from repo root with cargo." >&2
  exit 1
fi

read_toml_port() {
  local file="$1"
  local key="$2"
  local fallback="$3"
  local val
  val="$(awk -F'=' -v k="$key" '
    /^[[:space:]]*#/ { next }
    {
      lhs = $1
      gsub(/^[[:space:]]+|[[:space:]]+$/, "", lhs)
      if (lhs == k) {
        rhs = substr($0, index($0, "=") + 1)
        sub(/[[:space:]]*#.*/, "", rhs)
        gsub(/^[[:space:]"]+|[[:space:]"\r]+$/, "", rhs)
        print rhs
        exit
      }
    }
  ' "$file")"
  if [[ "$val" =~ :([0-9]+)$ ]]; then
    printf '%s' "${BASH_REMATCH[1]}"
  else
    printf '%s' "$fallback"
  fi
}

if [[ -z "$ROOT_PREFIX" ]]; then
  if ! id -u "$RELAY_USER" >/dev/null 2>&1; then
    useradd --system --no-create-home --shell /usr/sbin/nologin "$RELAY_USER"
  fi
  install -d -m 0700 -o "$RELAY_USER" -g "$RELAY_USER" "$EFFECTIVE_CONFIG_DIR"
else
  install -d -m 0700 "$EFFECTIVE_CONFIG_DIR"
fi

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
  [[ "$WSS_PORT_SET" -eq 0 ]] && WSS_PORT="$(read_toml_port "$CONFIG_FILE" "listen" "$WSS_PORT")"
  [[ "$QUIC_PORT_SET" -eq 0 ]] && QUIC_PORT="$(read_toml_port "$CONFIG_FILE" "quic_listen" "$QUIC_PORT")"
  [[ "$ADMIN_PORT_SET" -eq 0 ]] && ADMIN_PORT="$(read_toml_port "$CONFIG_FILE" "admin_listen" "$ADMIN_PORT")"
fi

if [[ -z "$ROOT_PREFIX" ]]; then
  chown -R "$RELAY_USER:$RELAY_USER" "$EFFECTIVE_CONFIG_DIR"
fi
chmod 0700 "$EFFECTIVE_CONFIG_DIR"
[[ -f "$CONFIG_FILE" ]] && chmod 0600 "$CONFIG_FILE"
[[ -f "$EFFECTIVE_CONFIG_DIR/relay.key" ]] && chmod 0600 "$EFFECTIVE_CONFIG_DIR/relay.key"
[[ -f "$EFFECTIVE_CONFIG_DIR/relay.crt" ]] && chmod 0644 "$EFFECTIVE_CONFIG_DIR/relay.crt"

install -d -m 0755 "$(dirname "$UNIT_FILE")"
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
ReadWritePaths=${EFFECTIVE_CONFIG_DIR}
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

if ! systemctl is-active relay-server.service; then
  echo "Error: relay-server.service failed to enter active state." >&2
  journalctl -u relay-server.service -n 30 --no-pager >&2 || true
  exit 1
fi

if command -v curl >/dev/null 2>&1; then
  HEALTH_URL="http://127.0.0.1:${ADMIN_PORT}/health"
  HEALTH_OK=0
  for ((i = 1; i <= HEALTH_RETRIES; i++)); do
    if curl -fsS --max-time 2 "$HEALTH_URL" >/dev/null 2>&1; then
      HEALTH_OK=1
      break
    fi
    sleep "$HEALTH_INTERVAL"
  done
  if [[ "$HEALTH_OK" -ne 1 ]]; then
    echo "Error: relay-server did not pass health check at ${HEALTH_URL}." >&2
    journalctl -u relay-server.service -n 30 --no-pager >&2 || true
    exit 1
  fi
fi

echo ""
echo "relay-server deployed and started via systemd (relay-server.service)."
echo "Firewall reminder: allow TCP ${WSS_PORT} (Raw TCP + WSS) and UDP ${QUIC_PORT} (QUIC); keep TCP ${ADMIN_PORT} localhost-only."
echo "To rotate relay_token live: sudo -u ${RELAY_USER} ${INSTALL_BIN} rotate-token --config ${CONFIG_FILE} --kick-existing"
