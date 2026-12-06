#!/usr/bin/env bash
set -euo pipefail

REPO="${RELAY_REPO:-SatenRuiko-Lv0/relay-desktop}"
VERSION="${RELAY_VERSION:-latest}"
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
Usage: install-relay-vps.sh [OPTIONS]

One-command Linux x86_64 VPS installer for relay-server (downloads prebuilt
static binary from GitHub Releases, generates fresh relay_token + ECDSA TLS
cert, configures hardened systemd service, and prints rp-cfg://v1/... URI).

Options:
  --repo <OWNER/REPO>   GitHub repo (default: SatenRuiko-Lv0/relay-desktop)
  --version <TAG>       Release tag or 'latest' (default: latest)
  --public-host <HOST>  Public IP or DNS domain (auto-detected if omitted)
  --wss-port <PORT>     WSS TCP listen port (default: 9443)
  --quic-port <PORT>    QUIC UDP listen port (default: 9444)
  --admin-port <PORT>   Localhost Admin HTTP port (default: 9445)
  --config-dir <DIR>    Config & cert directory (default: /etc/relay-server)
  --user <USER>         Dedicated system user (default: relay)
  --san <HOST_OR_IP>    Additional TLS SAN (repeatable)
  --force-init          Regenerate relay.toml and TLS certificate even if present
  -h, --help            Show this help message

Private repository usage:
  Pass GITHUB_TOKEN=<fine-grained-PAT-with-contents:read> in the environment
  (with `sudo -E`) to download releases from a private repository.
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --repo)        REPO="$2"; shift 2 ;;
    --version)     VERSION="$2"; shift 2 ;;
    --public-host) PUBLIC_HOST="$2"; shift 2 ;;
    --wss-port)    WSS_PORT="$2"; shift 2 ;;
    --quic-port)   QUIC_PORT="$2"; shift 2 ;;
    --admin-port)  ADMIN_PORT="$2"; shift 2 ;;
    --config-dir)  CONFIG_DIR="$2"; shift 2 ;;
    --user)        RELAY_USER="$2"; shift 2 ;;
    --san)         EXTRA_SANS+=("$2"); shift 2 ;;
    --force-init)  FORCE_INIT=1; shift ;;
    -h|--help)     usage; exit 0 ;;
    *)             echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

if [[ "${EUID:-$(id -u)}" -ne 0 ]]; then
  echo "Error: please run as root (e.g. sudo -E bash ...)" >&2
  exit 1
fi

ARCH="$(uname -m)"
if [[ "$ARCH" != "x86_64" && "$ARCH" != "amd64" ]]; then
  echo "Error: prebuilt release binary currently targets Linux x86_64 (detected: $ARCH)." >&2
  echo "You can still build from source with cargo and run scripts/deploy-relay-vps.sh." >&2
  exit 1
fi

if ! command -v curl >/dev/null 2>&1; then
  echo "Error: curl is required." >&2
  exit 1
fi

if [[ -z "$PUBLIC_HOST" ]]; then
  PUBLIC_HOST="$(curl -4fsSL --max-time 5 https://api.ipify.org 2>/dev/null || curl -4fsSL --max-time 5 https://ifconfig.me/ip 2>/dev/null || true)"
  PUBLIC_HOST="${PUBLIC_HOST//[[:space:]]/}"
  if [[ -z "$PUBLIC_HOST" ]]; then
    echo "Error: failed to auto-detect public IPv4; please pass --public-host <IP_OR_DOMAIN>." >&2
    exit 1
  fi
  echo "[install] Auto-detected public IPv4: ${PUBLIC_HOST}"
fi

ASSET_NAME="relay-server-linux-x86_64"
TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

BIN_TMP="${TMP_DIR}/${ASSET_NAME}"

download_asset() {
  local api_url
  if [[ "$VERSION" == "latest" ]]; then
    api_url="https://api.github.com/repos/${REPO}/releases/latest"
  else
    api_url="https://api.github.com/repos/${REPO}/releases/tags/${VERSION}"
  fi

  if [[ -n "${GITHUB_TOKEN:-}" ]]; then
    echo "[install] Downloading ${ASSET_NAME} from private/authenticated GitHub Release (${REPO} @ ${VERSION})..."
    local release_json asset_id
    release_json="$(curl -fsSL \
      -H "Accept: application/vnd.github+json" \
      -H "Authorization: Bearer ${GITHUB_TOKEN}" \
      "$api_url")"
    asset_id="$(printf '%s' "$release_json" | tr '\n' ' ' | sed -n "s/.*\"id\":[[:space:]]*\([0-9][0-9]*\)[^}]*\"name\":[[:space:]]*\"${ASSET_NAME}\".*/\1/p")"
    if [[ -z "$asset_id" ]]; then
      echo "Error: could not locate asset '${ASSET_NAME}' in release ${REPO}@${VERSION}." >&2
      exit 1
    fi
    curl -fsSL \
      -H "Accept: application/octet-stream" \
      -H "Authorization: Bearer ${GITHUB_TOKEN}" \
      -o "$BIN_TMP" \
      "https://api.github.com/repos/${REPO}/releases/assets/${asset_id}"
  else
    local dl_url
    if [[ "$VERSION" == "latest" ]]; then
      dl_url="https://github.com/${REPO}/releases/latest/download/${ASSET_NAME}"
    else
      dl_url="https://github.com/${REPO}/releases/download/${VERSION}/${ASSET_NAME}"
    fi
    echo "[install] Downloading ${dl_url}..."
    curl -fsSL -o "$BIN_TMP" "$dl_url"
  fi
}

download_asset
chmod 0755 "$BIN_TMP"

INSTALL_BIN="/usr/local/bin/relay-server"
install -m 0755 "$BIN_TMP" "$INSTALL_BIN"

if ! id -u "$RELAY_USER" >/dev/null 2>&1; then
  useradd --system --no-create-home --shell /usr/sbin/nologin "$RELAY_USER"
fi

install -d -m 0700 -o "$RELAY_USER" -g "$RELAY_USER" "$CONFIG_DIR"

CONFIG_FILE="${CONFIG_DIR}/relay.toml"
if [[ ! -f "$CONFIG_FILE" || "$FORCE_INIT" -eq 1 ]]; then
  INIT_ARGS=(
    init
    --out "$CONFIG_FILE"
    --listen "0.0.0.0:${WSS_PORT}"
    --quic-listen "0.0.0.0:${QUIC_PORT}"
    --admin-listen "127.0.0.1:${ADMIN_PORT}"
    --public-host "$PUBLIC_HOST"
  )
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
  echo "[install] Preserving existing config at ${CONFIG_FILE} (pass --force-init to regenerate)."
fi

chown -R "${RELAY_USER}:${RELAY_USER}" "$CONFIG_DIR"
chmod 0700 "$CONFIG_DIR"
chmod 0600 "$CONFIG_FILE" "${CONFIG_DIR}/relay.key"
chmod 0644 "${CONFIG_DIR}/relay.crt"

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

sleep 1
echo ""
echo "=== relay-server status ==="
systemctl is-active relay-server.service || true
curl -fsS "http://127.0.0.1:${ADMIN_PORT}/health" 2>/dev/null || true
echo ""
echo "Firewall reminder: open TCP ${WSS_PORT} (WSS) and UDP ${QUIC_PORT} (QUIC); keep TCP ${ADMIN_PORT} localhost-only."
echo "Rotate token anytime: sudo -u ${RELAY_USER} ${INSTALL_BIN} rotate-token --config ${CONFIG_FILE} --kick-existing"
