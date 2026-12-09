#!/usr/bin/env bash
set -euo pipefail

REPO="${RELAY_REPO:-SatenRuiko-Lv0/relay-desktop}"
VERSION="${RELAY_VERSION:-latest}"
LOCAL_BIN=""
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
VERIFY_SHA256=1
ROOT_PREFIX=""
EXTRA_SANS=()
HEALTH_RETRIES="${RELAY_HEALTH_RETRIES:-15}"
HEALTH_INTERVAL="${RELAY_HEALTH_INTERVAL:-0.5}"

usage() {
  cat <<'EOF'
Usage: install-relay-vps.sh [OPTIONS]

One-command Linux x86_64 VPS installer & updater for relay-server (downloads
prebuilt static binary from GitHub Releases, verifies SHA-256 checksum & ELF
header, installs atomically without ETXTBSY, generates fresh relay_token +
ECDSA TLS cert on first install, configures hardened systemd service, and
verifies /health).

Options:
  --repo <OWNER/REPO>   GitHub repo (default: SatenRuiko-Lv0/relay-desktop)
  --version <TAG>       Release tag or 'latest' (default: latest)
  --update              Upgrade binary in place, preserving relay.toml & certs
                        (fails if config does not exist yet)
  --bin <PATH>          Install or upgrade from a local relay-server binary
  --public-host <HOST>  Public IP or DNS domain (auto-detected on fresh install)
  --wss-port <PORT>     TCP listen port for Raw TCP + WSS (default: 9443)
  --quic-port <PORT>    QUIC UDP listen port (default: 9444)
  --admin-port <PORT>   Localhost Admin HTTP port (default: 9445)
  --config-dir <DIR>    Config & cert directory (default: /etc/relay-server)
  --user <USER>         Dedicated system user (default: relay)
  --san <HOST_OR_IP>    Additional TLS SAN (repeatable)
  --force-init          Regenerate relay.toml and TLS certificate even if present
  --no-verify-sha256    Skip SHA256SUMS.txt verification when downloading
  --root <DIR>          Optional installation root prefix (default: /)
  -h, --help            Show this help message

Private repository usage:
  Pass GITHUB_TOKEN=<fine-grained-PAT-with-contents:read> in the environment
  (with `sudo -E`) to download releases from a private repository.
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
    --repo)             require_arg "$@"; REPO="$2"; shift 2 ;;
    --version)          require_arg "$@"; VERSION="$2"; shift 2 ;;
    --update)           UPDATE_ONLY=1; shift ;;
    --bin)              require_arg "$@"; LOCAL_BIN="$2"; shift 2 ;;
    --public-host)      require_arg "$@"; PUBLIC_HOST="$2"; shift 2 ;;
    --wss-port)         require_arg "$@"; WSS_PORT="$2"; WSS_PORT_SET=1; shift 2 ;;
    --quic-port)        require_arg "$@"; QUIC_PORT="$2"; QUIC_PORT_SET=1; shift 2 ;;
    --admin-port)       require_arg "$@"; ADMIN_PORT="$2"; ADMIN_PORT_SET=1; shift 2 ;;
    --config-dir)       require_arg "$@"; CONFIG_DIR="$2"; shift 2 ;;
    --user)             require_arg "$@"; RELAY_USER="$2"; shift 2 ;;
    --san)              require_arg "$@"; EXTRA_SANS+=("$2"); shift 2 ;;
    --force-init)       FORCE_INIT=1; shift ;;
    --no-verify-sha256) VERIFY_SHA256=0; shift ;;
    --root)             require_arg "$@"; ROOT_PREFIX="${2%/}"; shift 2 ;;
    -h|--help)          usage; exit 0 ;;
    *)                  echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

if [[ "$UPDATE_ONLY" -eq 1 && "$FORCE_INIT" -eq 1 ]]; then
  echo "Error: --update and --force-init cannot be combined." >&2
  exit 2
fi

if [[ "${EUID:-$(id -u)}" -ne 0 ]]; then
  if [[ -z "$ROOT_PREFIX" || "${RELAY_SKIP_ROOT_CHECK:-0}" != "1" ]]; then
    echo "Error: please run as root (e.g. sudo -E bash ...)" >&2
    exit 1
  fi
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

INSTALL_BIN="${ROOT_PREFIX}/usr/local/bin/relay-server"
EFFECTIVE_CONFIG_DIR="${ROOT_PREFIX}${CONFIG_DIR}"
CONFIG_FILE="${EFFECTIVE_CONFIG_DIR}/relay.toml"
UNIT_FILE="${ROOT_PREFIX}/etc/systemd/system/relay-server.service"

if [[ "$UPDATE_ONLY" -eq 1 && ! -f "$CONFIG_FILE" ]]; then
  echo "Error: --update requested, but ${CONFIG_FILE} does not exist. Re-run without --update for a fresh install." >&2
  exit 1
fi

NEEDS_INIT=0
if [[ ! -f "$CONFIG_FILE" || "$FORCE_INIT" -eq 1 ]]; then
  NEEDS_INIT=1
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

if [[ "$NEEDS_INIT" -eq 0 ]]; then
  [[ "$WSS_PORT_SET" -eq 0 ]] && WSS_PORT="$(read_toml_port "$CONFIG_FILE" "listen" "$WSS_PORT")"
  [[ "$QUIC_PORT_SET" -eq 0 ]] && QUIC_PORT="$(read_toml_port "$CONFIG_FILE" "quic_listen" "$QUIC_PORT")"
  [[ "$ADMIN_PORT_SET" -eq 0 ]] && ADMIN_PORT="$(read_toml_port "$CONFIG_FILE" "admin_listen" "$ADMIN_PORT")"
elif [[ -z "$PUBLIC_HOST" ]]; then
  PUBLIC_HOST="$(curl -4fsSL --max-time 5 https://api.ipify.org 2>/dev/null || curl -4fsSL --max-time 5 https://ifconfig.me/ip 2>/dev/null || true)"
  PUBLIC_HOST="${PUBLIC_HOST//[[:space:]]/}"
  if [[ -z "$PUBLIC_HOST" ]]; then
    echo "Error: failed to auto-detect public IPv4; please pass --public-host <IP_OR_DOMAIN>." >&2
    exit 1
  fi
  echo "[install] Auto-detected public IPv4: ${PUBLIC_HOST}"
fi

ASSET_NAME="relay-server-linux-x86_64"
SUMS_NAME="SHA256SUMS.txt"
TMP_DIR="$(mktemp -d)"
STAGE_BIN=""
cleanup() {
  if [[ -n "$STAGE_BIN" && -e "$STAGE_BIN" ]]; then
    rm -f "$STAGE_BIN"
  fi
  rm -rf "$TMP_DIR"
}
trap cleanup EXIT

BIN_TMP="${TMP_DIR}/${ASSET_NAME}"
SUMS_TMP="${TMP_DIR}/${SUMS_NAME}"
SUMS_READY=0

resolve_github_asset_id() {
  local json_file="$1"
  local target_name="$2"

  if command -v python3 >/dev/null 2>&1; then
    python3 - "$json_file" "$target_name" <<'PY'
import json, sys
with open(sys.argv[1], "r", encoding="utf-8") as fh:
    data = json.load(fh)
for asset in data.get("assets", []):
    if isinstance(asset, dict) and asset.get("name") == sys.argv[2]:
        aid = asset.get("id")
        if aid is not None:
            print(aid)
            sys.exit(0)
sys.exit(0)
PY
    return 0
  fi

  if command -v jq >/dev/null 2>&1; then
    jq -r --arg name "$target_name" '.assets[]? | select(.name == $name) | .id // empty' "$json_file" | head -n 1
    return 0
  fi

  # POSIX awk state machine (compatible with gawk, mawk on Debian/Ubuntu, and BusyBox awk):
  # slice top-level objects inside the "assets" array so multi-asset releases and nested
  # "uploader":{"id":...} blocks never collide.
  awk -v target="$target_name" '
    { buf = buf $0 "\n" }
    END {
      s = buf
      idx = index(s, "\"assets\"")
      if (idx == 0) exit 0
      s = substr(s, idx + 8)
      arr = index(s, "[")
      if (arr == 0) exit 0
      n = length(s)
      depth = 0
      in_str = 0
      esc = 0
      obj = ""
      for (i = arr + 1; i <= n; i++) {
        c = substr(s, i, 1)
        if (in_str) {
          if (depth == 1) obj = obj c
          if (esc) { esc = 0 }
          else if (c == "\\") { esc = 1 }
          else if (c == "\"") { in_str = 0 }
          continue
        }
        if (c == "\"") {
          in_str = 1
          if (depth == 1) obj = obj c
        } else if (c == "{") {
          depth++
          if (depth == 1) obj = "{"
        } else if (c == "}") {
          if (depth == 1) {
            obj = obj "}"
            name_pat = "\"name\"[[:space:]]*:[[:space:]]*\"" target "\""
            if (obj ~ name_pat) {
              if (match(obj, /"id"[[:space:]]*:[[:space:]]*[0-9]+/)) {
                seg = substr(obj, RSTART, RLENGTH)
                sub(/^"id"[[:space:]]*:[[:space:]]*/, "", seg)
                print seg
                exit 0
              }
            }
            obj = ""
          }
          depth--
        } else if (c == "]" && depth == 0) {
          exit 0
        } else if (depth == 1) {
          obj = obj c
        }
      }
    }
  ' "$json_file"
}

compute_sha256() {
  local file="$1"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$file" | awk '{print tolower($1)}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$file" | awk '{print tolower($1)}'
  elif command -v openssl >/dev/null 2>&1; then
    openssl dgst -sha256 "$file" | awk '{print tolower($NF)}'
  else
    return 1
  fi
}

verify_sha256() {
  local file="$1"
  local sums_file="$2"
  local target_name="$3"
  local expected actual

  expected="$(awk -v name="$target_name" '
    {
      sub(/\r$/, "")
      if ($0 ~ /^[[:space:]]*(#|$)/) next
      hash = tolower($1)
      sub(/^[[:space:]]*[^[:space:]]+[[:space:]]+\*?/, "")
      if ($0 == name && hash ~ /^[0-9a-f]{64}$/) {
        print hash
        exit
      }
    }
  ' "$sums_file")"

  if [[ -z "$expected" ]]; then
    echo "Error: ${SUMS_NAME} does not contain a valid entry for '${target_name}'." >&2
    exit 1
  fi

  if ! actual="$(compute_sha256 "$file")"; then
    echo "Warning: sha256sum/shasum/openssl not available; skipping checksum check." >&2
    return 0
  fi

  if [[ "$actual" != "$expected" ]]; then
    echo "Error: SHA-256 mismatch for ${target_name} (expected ${expected}, got ${actual})." >&2
    exit 1
  fi
  echo "[install] SHA-256 verified (${actual})."
}

verify_elf_binary() {
  local file="$1"
  if [[ ! -s "$file" ]]; then
    echo "Error: binary file is empty: ${file}" >&2
    exit 1
  fi
  if [[ "${RELAY_SKIP_ELF_CHECK:-0}" == "1" ]]; then
    return 0
  fi
  local magic
  magic="$(od -An -tx1 -N4 "$file" | tr -d '[:space:]')"
  if [[ "$magic" != "7f454c46" ]]; then
    echo "Error: downloaded file is not a valid Linux ELF binary (magic=${magic:-empty})." >&2
    exit 1
  fi
}

download_release_files() {
  local api_url base_url release_json asset_id sums_id http_code
  if [[ "$VERSION" == "latest" ]]; then
    api_url="https://api.github.com/repos/${REPO}/releases/latest"
    base_url="https://github.com/${REPO}/releases/latest/download"
  else
    api_url="https://api.github.com/repos/${REPO}/releases/tags/${VERSION}"
    base_url="https://github.com/${REPO}/releases/download/${VERSION}"
  fi

  if [[ -n "${GITHUB_TOKEN:-}" ]]; then
    echo "[install] Downloading ${ASSET_NAME} from authenticated GitHub Release (${REPO} @ ${VERSION})..."
    release_json="${TMP_DIR}/release.json"
    curl -fsSL \
      -H "Accept: application/vnd.github+json" \
      -H "Authorization: Bearer ${GITHUB_TOKEN}" \
      -o "$release_json" \
      "$api_url"
    asset_id="$(resolve_github_asset_id "$release_json" "$ASSET_NAME")"
    if [[ -z "$asset_id" ]]; then
      echo "Error: could not locate asset '${ASSET_NAME}' in release ${REPO}@${VERSION}." >&2
      exit 1
    fi
    curl -fsSL \
      -H "Accept: application/octet-stream" \
      -H "Authorization: Bearer ${GITHUB_TOKEN}" \
      -o "$BIN_TMP" \
      "https://api.github.com/repos/${REPO}/releases/assets/${asset_id}"
    if [[ "$VERIFY_SHA256" -eq 1 ]]; then
      sums_id="$(resolve_github_asset_id "$release_json" "$SUMS_NAME")"
      if [[ -n "$sums_id" ]]; then
        curl -fsSL \
          -H "Accept: application/octet-stream" \
          -H "Authorization: Bearer ${GITHUB_TOKEN}" \
          -o "$SUMS_TMP" \
          "https://api.github.com/repos/${REPO}/releases/assets/${sums_id}"
        SUMS_READY=1
      else
        echo "[install] Warning: ${SUMS_NAME} not attached to release ${REPO}@${VERSION}; skipping checksum check." >&2
      fi
    fi
  else
    echo "[install] Downloading ${base_url}/${ASSET_NAME}..."
    curl -fsSL -o "$BIN_TMP" "${base_url}/${ASSET_NAME}"
    if [[ "$VERIFY_SHA256" -eq 1 ]]; then
      http_code="$(curl -sSL -w '%{http_code}' -o "$SUMS_TMP" "${base_url}/${SUMS_NAME}" || true)"
      if [[ "$http_code" == "200" ]]; then
        SUMS_READY=1
      elif [[ "$http_code" == "404" ]]; then
        echo "[install] Warning: ${SUMS_NAME} not found on release ${VERSION}; skipping checksum check." >&2
      else
        echo "Error: failed to download ${base_url}/${SUMS_NAME} (HTTP ${http_code:-000})." >&2
        exit 1
      fi
    fi
  fi
}

if [[ -n "$LOCAL_BIN" ]]; then
  if [[ ! -f "$LOCAL_BIN" ]]; then
    echo "Error: specified binary does not exist: ${LOCAL_BIN}" >&2
    exit 1
  fi
  echo "[install] Using local binary: ${LOCAL_BIN}"
  cp "$LOCAL_BIN" "$BIN_TMP"
else
  download_release_files
  if [[ "$VERIFY_SHA256" -eq 1 && "$SUMS_READY" -eq 1 ]]; then
    verify_sha256 "$BIN_TMP" "$SUMS_TMP" "$ASSET_NAME"
  fi
fi

verify_elf_binary "$BIN_TMP"

install -d -m 0755 "$(dirname "$INSTALL_BIN")"
STAGE_BIN="${INSTALL_BIN}.new.$$"
install -m 0755 "$BIN_TMP" "$STAGE_BIN"
mv -f "$STAGE_BIN" "$INSTALL_BIN"
STAGE_BIN=""

if [[ -z "$ROOT_PREFIX" ]]; then
  if ! id -u "$RELAY_USER" >/dev/null 2>&1; then
    useradd --system --no-create-home --shell /usr/sbin/nologin "$RELAY_USER"
  fi
  install -d -m 0700 -o "$RELAY_USER" -g "$RELAY_USER" "$EFFECTIVE_CONFIG_DIR"
else
  install -d -m 0700 "$EFFECTIVE_CONFIG_DIR"
fi

if [[ "$NEEDS_INIT" -eq 1 ]]; then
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

if [[ -z "$ROOT_PREFIX" ]]; then
  chown -R "${RELAY_USER}:${RELAY_USER}" "$EFFECTIVE_CONFIG_DIR"
fi
chmod 0700 "$EFFECTIVE_CONFIG_DIR"
[[ -f "$CONFIG_FILE" ]] && chmod 0600 "$CONFIG_FILE"
[[ -f "${EFFECTIVE_CONFIG_DIR}/relay.key" ]] && chmod 0600 "${EFFECTIVE_CONFIG_DIR}/relay.key"
[[ -f "${EFFECTIVE_CONFIG_DIR}/relay.crt" ]] && chmod 0644 "${EFFECTIVE_CONFIG_DIR}/relay.crt"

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

echo ""
echo "=== relay-server status ==="
if ! systemctl is-active relay-server.service; then
  echo "Error: relay-server.service failed to enter active state." >&2
  journalctl -u relay-server.service -n 30 --no-pager >&2 || true
  exit 1
fi

HEALTH_URL="http://127.0.0.1:${ADMIN_PORT}/health"
HEALTH_BODY=""
HEALTH_OK=0
for ((i = 1; i <= HEALTH_RETRIES; i++)); do
  if HEALTH_BODY="$(curl -fsS --max-time 2 "$HEALTH_URL" 2>/dev/null)"; then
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

echo "${HEALTH_BODY}"
echo ""
if [[ "$NEEDS_INIT" -eq 0 ]]; then
  echo "Update complete (existing relay.toml, TLS certificate, and rp-cfg://v1/... URI preserved)."
fi
echo "Firewall reminder: open TCP ${WSS_PORT} (Raw TCP + WSS) and UDP ${QUIC_PORT} (QUIC); keep TCP ${ADMIN_PORT} localhost-only."
echo "Rotate token anytime: sudo -u ${RELAY_USER} ${INSTALL_BIN} rotate-token --config ${CONFIG_FILE} --kick-existing"
