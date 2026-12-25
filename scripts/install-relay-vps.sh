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
GEO_POLICY="auto"
GEO_POLICY_SET=0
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
header, installs atomically without ETXTBSY, backs up previous binary/config
with automatic rollback on failed /health, configures hardened systemd service,
and tunes UDP socket buffers).

Options:
  --repo <OWNER/REPO>   GitHub repo (default: SatenRuiko-Lv0/relay-desktop)
  --version <TAG>       Release tag or 'latest' (default: latest)
  --update              Upgrade binary in place, preserving relay.toml & keys
                        (fails if config does not exist yet)
  --bin <PATH>          Install or upgrade from a local relay-server binary
  --public-host <HOST>  Public IP or DNS domain (auto-detected on fresh install)
  --wss-port <PORT>     Legacy TCP listen port (default: 9443; unused in udp-only)
  --quic-port <PORT>    Noise-UDP listen port (default: 9444)
  --admin-port <PORT>   Localhost Admin HTTP port (default: 9445)
  --config-dir <DIR>    Config directory (default: /etc/relay-server)
  --user <USER>         Dedicated system user (default: relay)
  --san <HOST_OR_IP>    Additional TLS SAN (repeatable; legacy mode)
  --geo-policy <MODE>   GeoIP access guard: auto, block_cn, block_non_cn, or
                        allow_all (default: auto; live editable via clients)
  --force-init          Regenerate relay.toml even if present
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

validate_geo_policy() {
  case "$1" in
    auto|block_cn|block_non_cn|allow_all) return 0 ;;
    *)
      echo "Error: invalid --geo-policy '$1' (expected: auto, block_cn, block_non_cn, or allow_all)." >&2
      exit 2
      ;;
  esac
}

validate_port() {
  local flag="$1"
  local val="$2"
  if [[ ! "$val" =~ ^[0-9]+$ ]] || (( 10#$val < 1 || 10#$val > 65535 )); then
    echo "Error: invalid ${flag} '${val}' (expected integer 1..65535)." >&2
    exit 2
  fi
}

validate_user() {
  local val="$1"
  if [[ ! "$val" =~ ^[a-z_][a-z0-9_-]{0,31}$ ]]; then
    echo "Error: invalid --user '${val}' (expected POSIX system username)." >&2
    exit 2
  fi
}

validate_ipv4() {
  local ip="$1"
  local IFS='.'
  local -a octets=()
  read -r -a octets <<<"$ip"
  if [[ ${#octets[@]} -ne 4 ]]; then
    return 1
  fi
  local o
  for o in "${octets[@]}"; do
    if [[ ! "$o" =~ ^[0-9]{1,3}$ ]] || (( 10#$o > 255 )); then
      return 1
    fi
  done
  return 0
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --repo)             require_arg "$@"; REPO="$2"; shift 2 ;;
    --version)          require_arg "$@"; VERSION="$2"; shift 2 ;;
    --update)           UPDATE_ONLY=1; shift ;;
    --bin)              require_arg "$@"; LOCAL_BIN="$2"; shift 2 ;;
    --public-host)      require_arg "$@"; PUBLIC_HOST="$2"; shift 2 ;;
    --wss-port)         require_arg "$@"; validate_port "--wss-port" "$2"; WSS_PORT="$2"; WSS_PORT_SET=1; shift 2 ;;
    --quic-port)        require_arg "$@"; validate_port "--quic-port" "$2"; QUIC_PORT="$2"; QUIC_PORT_SET=1; shift 2 ;;
    --admin-port)       require_arg "$@"; validate_port "--admin-port" "$2"; ADMIN_PORT="$2"; ADMIN_PORT_SET=1; shift 2 ;;
    --config-dir)       require_arg "$@"; CONFIG_DIR="$2"; shift 2 ;;
    --user)             require_arg "$@"; validate_user "$2"; RELAY_USER="$2"; shift 2 ;;
    --san)              require_arg "$@"; EXTRA_SANS+=("$2"); shift 2 ;;
    --geo-policy)       require_arg "$@"; validate_geo_policy "$2"; GEO_POLICY="$2"; GEO_POLICY_SET=1; shift 2 ;;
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

TARGET_BIN="/usr/local/bin/relay-server"
TARGET_CONFIG_DIR="${CONFIG_DIR%/}"
[[ -z "$TARGET_CONFIG_DIR" ]] && TARGET_CONFIG_DIR="/"
if [[ "$TARGET_CONFIG_DIR" == "/" ]]; then
  TARGET_CONFIG_FILE="/relay.toml"
else
  TARGET_CONFIG_FILE="${TARGET_CONFIG_DIR}/relay.toml"
fi
INSTALL_BIN="${ROOT_PREFIX}${TARGET_BIN}"
BIN_BACKUP="${INSTALL_BIN}.prev"
EFFECTIVE_CONFIG_DIR="${ROOT_PREFIX}${TARGET_CONFIG_DIR}"
CONFIG_FILE="${ROOT_PREFIX}${TARGET_CONFIG_FILE}"
CFG_BACKUP="${CONFIG_FILE}.prev"
UNIT_FILE="${ROOT_PREFIX}/etc/systemd/system/relay-server.service"

RUN_HOST_HOOKS=0
if [[ -z "$ROOT_PREFIX" || "${RELAY_TEST_RUN_HOST_HOOKS:-0}" == "1" ]]; then
  RUN_HOST_HOOKS=1
fi

if [[ "$UPDATE_ONLY" -eq 1 && ! -f "$CONFIG_FILE" ]]; then
  echo "Error: --update requested, but ${CONFIG_FILE} does not exist. Re-run without --update for a fresh install." >&2
  exit 1
fi

NEEDS_INIT=0
if [[ ! -f "$CONFIG_FILE" || "$FORCE_INIT" -eq 1 ]]; then
  NEEDS_INIT=1
fi

read_toml_value() {
  local file="$1"
  local key="$2"
  awk -F'=' -v k="$key" '
    BEGIN { sq = sprintf("%c", 39) }
    /^[[:space:]]*#/ { next }
    /^[[:space:]]*\[/ { exit }
    {
      lhs = $1
      gsub(/^[[:space:]]+|[[:space:]]+$/, "", lhs)
      if (lhs == k) {
        rhs = substr($0, index($0, "=") + 1)
        sub(/[[:space:]]*#.*/, "", rhs)
        gsub(/^[[:space:]]+|[[:space:]\r]+$/, "", rhs)
        if (length(rhs) >= 2 && ((substr(rhs, 1, 1) == "\"" && substr(rhs, length(rhs), 1) == "\"") || (substr(rhs, 1, 1) == sq && substr(rhs, length(rhs), 1) == sq))) {
          rhs = substr(rhs, 2, length(rhs) - 2)
        }
        print rhs
        exit
      }
    }
  ' "$file"
}

read_toml_port() {
  local file="$1"
  local key="$2"
  local fallback="$3"
  local val
  val="$(read_toml_value "$file" "$key")"
  if [[ "$val" =~ :([0-9]+)$ ]]; then
    printf '%s' "${BASH_REMATCH[1]}"
  else
    printf '%s' "$fallback"
  fi
}

build_health_url() {
  local raw="$1"
  local port_override="$2"
  local host="127.0.0.1"
  local port="$port_override"
  if [[ "$raw" =~ ^\[([^\]]+)\]:([0-9]+)$ ]]; then
    host="${BASH_REMATCH[1]}"
    [[ -z "$port" ]] && port="${BASH_REMATCH[2]}"
    case "$host" in
      "::"|"::0"|"0:0:0:0:0:0:0:0") host="::1" ;;
    esac
    printf 'http://[%s]:%s/health' "$host" "$port"
  elif [[ "$raw" =~ ^([^:]+):([0-9]+)$ ]]; then
    host="${BASH_REMATCH[1]}"
    [[ -z "$port" ]] && port="${BASH_REMATCH[2]}"
    if [[ "$host" == "0.0.0.0" ]]; then
      host="127.0.0.1"
    fi
    printf 'http://%s:%s/health' "$host" "$port"
  else
    printf 'http://127.0.0.1:%s/health' "${port:-9445}"
  fi
}

ADMIN_LISTEN_RAW=""
if [[ "$NEEDS_INIT" -eq 0 ]]; then
  [[ "$WSS_PORT_SET" -eq 0 ]] && WSS_PORT="$(read_toml_port "$CONFIG_FILE" "wss_listen" "$WSS_PORT")"
  [[ "$QUIC_PORT_SET" -eq 0 ]] && QUIC_PORT="$(read_toml_port "$CONFIG_FILE" "quic_listen" "$QUIC_PORT")"
  ADMIN_LISTEN_RAW="$(read_toml_value "$CONFIG_FILE" "admin_listen")"
  if [[ "$ADMIN_PORT_SET" -eq 1 ]]; then
    echo "Warning: --admin-port does not rewrite existing ${CONFIG_FILE}; /health check will use configured admin_listen." >&2
  fi
  ADMIN_PORT="$(read_toml_port "$CONFIG_FILE" "admin_listen" "$ADMIN_PORT")"
elif [[ -z "$PUBLIC_HOST" ]]; then
  PUBLIC_HOST="$(curl -4fsSL --proto '=https' --tlsv1.2 --connect-timeout 5 --max-time 10 https://api.ipify.org 2>/dev/null || curl -4fsSL --proto '=https' --tlsv1.2 --connect-timeout 5 --max-time 10 https://ifconfig.me/ip 2>/dev/null || true)"
  PUBLIC_HOST="${PUBLIC_HOST//[[:space:]]/}"
  if ! validate_ipv4 "$PUBLIC_HOST"; then
    echo "Error: failed to auto-detect a valid public IPv4 (got '${PUBLIC_HOST}'); please pass --public-host <IP_OR_DOMAIN>." >&2
    exit 1
  fi
  echo "[install] Auto-detected public IPv4: ${PUBLIC_HOST}"
fi

ASSET_NAME="relay-server-linux-x86_64"
SUMS_NAME="SHA256SUMS.txt"
TMP_DIR="$(umask 077 && mktemp -d)"
STAGE_BIN=""
STAGE_CFG=""
STAGE_UNIT=""
STAGE_BAK=""
cleanup() {
  [[ -n "$STAGE_BIN" && -e "$STAGE_BIN" ]] && rm -f "$STAGE_BIN"
  [[ -n "$STAGE_CFG" && -e "$STAGE_CFG" ]] && rm -f "$STAGE_CFG"
  [[ -n "$STAGE_UNIT" && -e "$STAGE_UNIT" ]] && rm -f "$STAGE_UNIT"
  [[ -n "$STAGE_BAK" && -e "$STAGE_BAK" ]] && rm -f "$STAGE_BAK"
  rm -rf "$TMP_DIR"
}
trap cleanup EXIT INT TERM

BIN_TMP="${TMP_DIR}/${ASSET_NAME}"
SUMS_TMP="${TMP_DIR}/${SUMS_NAME}"
SUMS_READY=0
CURL_DL_OPTS=(--proto '=https' --tlsv1.2 --connect-timeout 15 --max-time 120)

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
            target_re = target
            gsub(/\./, "[.]", target_re)
            name_pat = "\"name\"[[:space:]]*:[[:space:]]*\"" target_re "\""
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
    echo "Error: none of sha256sum, shasum, or openssl is available to verify SHA-256 checksum (install one, or re-run with --no-verify-sha256 to explicitly opt out)." >&2
    exit 1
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

write_curl_auth_config() {
  local cfg_path="$1"
  local token="$2"
  if [[ "$token" == *$'\n'* || "$token" == *$'\r'* ]]; then
    echo "Error: GITHUB_TOKEN must not contain newline characters." >&2
    exit 1
  fi
  local escaped="${token//\\/\\\\}"
  escaped="${escaped//\"/\\\"}"
  (
    umask 077
    printf 'header = "Authorization: Bearer %s"\n' "$escaped" >"$cfg_path"
  )
  chmod 0600 "$cfg_path"
}

download_release_files() {
  local api_url base_url release_json curl_auth_cfg asset_id sums_id http_code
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
    curl_auth_cfg="${TMP_DIR}/curl-auth.cfg"
    write_curl_auth_config "$curl_auth_cfg" "$GITHUB_TOKEN"
    curl -fsSL "${CURL_DL_OPTS[@]}" \
      -K "$curl_auth_cfg" \
      -H "Accept: application/vnd.github+json" \
      -o "$release_json" \
      "$api_url"
    asset_id="$(resolve_github_asset_id "$release_json" "$ASSET_NAME")"
    if [[ -z "$asset_id" ]]; then
      echo "Error: could not locate asset '${ASSET_NAME}' in release ${REPO}@${VERSION}." >&2
      exit 1
    fi
    curl -fsSL "${CURL_DL_OPTS[@]}" \
      -K "$curl_auth_cfg" \
      -H "Accept: application/octet-stream" \
      -o "$BIN_TMP" \
      "https://api.github.com/repos/${REPO}/releases/assets/${asset_id}"
    if [[ "$VERIFY_SHA256" -eq 1 ]]; then
      sums_id="$(resolve_github_asset_id "$release_json" "$SUMS_NAME")"
      if [[ -n "$sums_id" ]]; then
        curl -fsSL "${CURL_DL_OPTS[@]}" \
          -K "$curl_auth_cfg" \
          -H "Accept: application/octet-stream" \
          -o "$SUMS_TMP" \
          "https://api.github.com/repos/${REPO}/releases/assets/${sums_id}"
        SUMS_READY=1
      else
        echo "Error: ${SUMS_NAME} is not attached to release ${REPO}@${VERSION}; refusing to install unverified binary (pass --no-verify-sha256 to explicitly opt out)." >&2
        exit 1
      fi
    fi
  else
    echo "[install] Downloading ${base_url}/${ASSET_NAME}..."
    curl -fsSL "${CURL_DL_OPTS[@]}" -o "$BIN_TMP" "${base_url}/${ASSET_NAME}"
    if [[ "$VERIFY_SHA256" -eq 1 ]]; then
      http_code="$(curl -sSL "${CURL_DL_OPTS[@]}" -w '%{http_code}' -o "$SUMS_TMP" "${base_url}/${SUMS_NAME}" || true)"
      if [[ "$http_code" == "200" ]]; then
        SUMS_READY=1
      elif [[ "$http_code" == "404" ]]; then
        echo "Error: ${SUMS_NAME} not found on release ${REPO}@${VERSION} (HTTP 404); refusing to install unverified binary (pass --no-verify-sha256 to explicitly opt out)." >&2
        exit 1
      else
        echo "Error: failed to download ${base_url}/${SUMS_NAME} (HTTP ${http_code:-000}); pass --no-verify-sha256 only to explicitly opt out." >&2
        exit 1
      fi
    fi
  fi
}

backup_file_atomic() {
  local src="$1"
  local dst="$2"
  local mode="$3"
  STAGE_BAK="${dst}.tmp.$$"
  (umask 077 && cp -p "$src" "$STAGE_BAK")
  chmod "$mode" "$STAGE_BAK"
  mv -f "$STAGE_BAK" "$dst"
  STAGE_BAK=""
}

rollback_and_exit() {
  local reason="$1"
  local need_restart=0
  echo "Error: ${reason}" >&2
  journalctl -u relay-server.service -n 30 --no-pager >&2 || true
  if [[ "$HAVE_BIN_BACKUP" -eq 1 && -f "$BIN_BACKUP" ]]; then
    echo "[rollback] Restoring previous binary from ${BIN_BACKUP}..." >&2
    STAGE_BIN="${INSTALL_BIN}.rb.$$"
    if install -m 0755 "$BIN_BACKUP" "$STAGE_BIN" && mv -f "$STAGE_BIN" "$INSTALL_BIN"; then
      STAGE_BIN=""
      need_restart=1
    fi
  fi
  if [[ "$HAVE_CFG_BACKUP" -eq 1 && -f "$CFG_BACKUP" ]]; then
    echo "[rollback] Restoring previous config from ${CFG_BACKUP}..." >&2
    STAGE_CFG="${CONFIG_FILE}.rb.$$"
    if (umask 077 && cp -p "$CFG_BACKUP" "$STAGE_CFG") && chmod 0600 "$STAGE_CFG"; then
      if [[ "$RUN_HOST_HOOKS" -eq 1 ]]; then
        chown "${RELAY_USER}:${RELAY_USER}" "$STAGE_CFG" || true
      fi
      if mv -f "$STAGE_CFG" "$CONFIG_FILE"; then
        STAGE_CFG=""
        need_restart=1
      fi
    fi
  fi
  if [[ "$need_restart" -eq 1 ]]; then
    systemctl restart relay-server.service || true
  fi
  exit 1
}

run_show_key_migrate() {
  if [[ "$RUN_HOST_HOOKS" -eq 1 ]]; then
    chown "${RELAY_USER}:${RELAY_USER}" "$EFFECTIVE_CONFIG_DIR" "$CONFIG_FILE"
    chmod 0600 "$CONFIG_FILE"
    if command -v runuser >/dev/null 2>&1; then
      runuser -u "$RELAY_USER" -- "$INSTALL_BIN" show-key --config "$CONFIG_FILE" --migrate-udp-only
    else
      su -s /bin/sh "$RELAY_USER" -c "\"$INSTALL_BIN\" show-key --config \"$CONFIG_FILE\" --migrate-udp-only"
    fi
  else
    "$INSTALL_BIN" show-key --config "$CONFIG_FILE" --migrate-udp-only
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
  if [[ "$VERIFY_SHA256" -eq 1 ]]; then
    if [[ "$SUMS_READY" -ne 1 ]]; then
      echo "Error: ${SUMS_NAME} was not downloaded; refusing to install unverified binary (pass --no-verify-sha256 to explicitly opt out)." >&2
      exit 1
    fi
    verify_sha256 "$BIN_TMP" "$SUMS_TMP" "$ASSET_NAME"
  fi
fi

verify_elf_binary "$BIN_TMP"

install -d -m 0755 "$(dirname "$INSTALL_BIN")"
HAVE_BIN_BACKUP=0
if [[ -f "$INSTALL_BIN" ]]; then
  backup_file_atomic "$INSTALL_BIN" "$BIN_BACKUP" 0755
  HAVE_BIN_BACKUP=1
fi

STAGE_BIN="${INSTALL_BIN}.new.$$"
install -m 0755 "$BIN_TMP" "$STAGE_BIN"
mv -f "$STAGE_BIN" "$INSTALL_BIN"
STAGE_BIN=""

ensure_relay_user_and_group() {
  local nologin_shell
  if command -v nologin >/dev/null 2>&1; then
    nologin_shell="$(command -v nologin)"
  elif [[ -x /usr/sbin/nologin ]]; then
    nologin_shell="/usr/sbin/nologin"
  elif [[ -x /sbin/nologin ]]; then
    nologin_shell="/sbin/nologin"
  else
    nologin_shell="/bin/false"
  fi

  local group_exists=0
  if command -v getent >/dev/null 2>&1; then
    if getent group "$RELAY_USER" >/dev/null 2>&1; then
      group_exists=1
    fi
  elif [[ -r /etc/group ]] && grep -q "^${RELAY_USER}:" /etc/group; then
    group_exists=1
  fi

  if [[ "$group_exists" -eq 0 ]]; then
    if command -v groupadd >/dev/null 2>&1; then
      groupadd --system "$RELAY_USER"
    elif command -v addgroup >/dev/null 2>&1; then
      addgroup -S "$RELAY_USER"
    else
      echo "Error: neither groupadd nor addgroup is available to create system group '${RELAY_USER}'." >&2
      exit 1
    fi
  fi

  if ! id -u "$RELAY_USER" >/dev/null 2>&1; then
    if command -v useradd >/dev/null 2>&1; then
      useradd --system -g "$RELAY_USER" --no-create-home --shell "$nologin_shell" "$RELAY_USER"
    elif command -v adduser >/dev/null 2>&1; then
      adduser -S -D -H -G "$RELAY_USER" -s "$nologin_shell" "$RELAY_USER"
    else
      echo "Error: neither useradd nor adduser is available to create system user '${RELAY_USER}'." >&2
      exit 1
    fi
  fi
}

if [[ "$RUN_HOST_HOOKS" -eq 1 ]]; then
  ensure_relay_user_and_group
  install -d -m 0700 -o "$RELAY_USER" -g "$RELAY_USER" "$EFFECTIVE_CONFIG_DIR"
else
  install -d -m 0700 "$EFFECTIVE_CONFIG_DIR"
fi

HAVE_CFG_BACKUP=0
if [[ -f "$CONFIG_FILE" ]]; then
  backup_file_atomic "$CONFIG_FILE" "$CFG_BACKUP" 0600
  HAVE_CFG_BACKUP=1
fi

set_toml_geo_policy() {
  local file="$1"
  local policy="$2"
  local add_comment="${3:-0}"
  STAGE_CFG="${file}.tmp.$$"
  if ! (
    umask 077
    awk -v pol="$policy" -v add_comment="$add_comment" '
      BEGIN {
        done = 0
        in_table = 0
        comment = "# GeoIP access guard: auto = overseas VPS blocks Mainland CN; CN VPS blocks overseas (HK/MO/TW treated as overseas); live editable from Windows & Android clients."
      }
      /^[[:space:]]*\[/ {
        if (!in_table && !done) {
          if (add_comment == "1") print comment
          print "geo_policy = \"" pol "\""
          done = 1
        }
        in_table = 1
      }
      !in_table && $0 ~ /^[[:space:]]*geo_policy[[:space:]]*=/ {
        if (!done) {
          if (add_comment == "1") print comment
          print "geo_policy = \"" pol "\""
          done = 1
        }
        next
      }
      { print }
      END {
        if (!done) {
          if (add_comment == "1") print comment
          print "geo_policy = \"" pol "\""
        }
      }
    ' "$file" > "$STAGE_CFG"
  ); then
    rm -f "$STAGE_CFG"
    STAGE_CFG=""
    return 1
  fi
  chmod 0600 "$STAGE_CFG"
  if [[ "$RUN_HOST_HOOKS" -eq 1 ]]; then
    chown "${RELAY_USER}:${RELAY_USER}" "$STAGE_CFG"
  fi
  mv -f "$STAGE_CFG" "$file"
  STAGE_CFG=""
}

if [[ "$NEEDS_INIT" -eq 1 ]]; then
  INIT_ARGS=(
    init
    --udp-only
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
  set_toml_geo_policy "$CONFIG_FILE" "$GEO_POLICY" 1
  echo "[install] Configured geo_policy = \"${GEO_POLICY}\" in ${CONFIG_FILE}."
else
  echo "[install] Migrating/preserving existing config at ${CONFIG_FILE} (single-port Noise-UDP 0-RTT)..."
  if run_show_key_migrate; then
    echo "[install] Ready: paste your domain + key_uri above into PC & Android clients."
  else
    echo "Warning: show-key migration returned non-zero; continuing." >&2
  fi
  if [[ "$GEO_POLICY_SET" -eq 1 ]]; then
    set_toml_geo_policy "$CONFIG_FILE" "$GEO_POLICY" 0
    echo "[install] Updated geo_policy = \"${GEO_POLICY}\" in ${CONFIG_FILE} (other settings preserved)."
  fi
fi

if [[ "$RUN_HOST_HOOKS" -eq 1 ]]; then
  chown -R "${RELAY_USER}:${RELAY_USER}" "$EFFECTIVE_CONFIG_DIR"
fi
chmod 0700 "$EFFECTIVE_CONFIG_DIR"
[[ -f "$CONFIG_FILE" ]] && chmod 0600 "$CONFIG_FILE"
[[ -f "${EFFECTIVE_CONFIG_DIR}/relay.key" ]] && chmod 0600 "${EFFECTIVE_CONFIG_DIR}/relay.key"
[[ -f "${EFFECTIVE_CONFIG_DIR}/relay.crt" ]] && chmod 0644 "${EFFECTIVE_CONFIG_DIR}/relay.crt"

install -d -m 0755 "$(dirname "$UNIT_FILE")"
STAGE_UNIT="${UNIT_FILE}.tmp.$$"
cat >"$STAGE_UNIT" <<EOF
[Unit]
Description=Zero-Trust Remote Desktop Relay Server
After=network-online.target
Wants=network-online.target
StartLimitIntervalSec=60
StartLimitBurst=5

[Service]
Type=simple
User=${RELAY_USER}
Group=${RELAY_USER}
ExecStart=${TARGET_BIN} run --config ${TARGET_CONFIG_FILE}
Restart=always
RestartSec=3
TimeoutStopSec=10
LimitNOFILE=65536
UMask=0077
NoNewPrivileges=yes
CapabilityBoundingSet=
PrivateTmp=yes
PrivateDevices=yes
ProtectSystem=strict
ProtectHome=yes
ReadWritePaths=${TARGET_CONFIG_DIR}
ProtectKernelTunables=yes
ProtectKernelModules=yes
ProtectKernelLogs=yes
ProtectControlGroups=yes
ProtectClock=yes
ProtectHostname=yes
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX
RestrictNamespaces=yes
RestrictSUIDSGID=yes
LockPersonality=yes
MemoryDenyWriteExecute=yes

[Install]
WantedBy=multi-user.target
EOF
chmod 0644 "$STAGE_UNIT"
mv -f "$STAGE_UNIT" "$UNIT_FILE"
STAGE_UNIT=""

if [[ "$RUN_HOST_HOOKS" -eq 1 ]]; then
  if [[ -d /etc/sysctl.d ]]; then
    cat >/etc/sysctl.d/99-relay-desktop.conf <<'SYSCTL'
# relay-desktop low-latency UDP transport tuning
net.core.rmem_max = 16777216
net.core.wmem_max = 16777216
net.core.rmem_default = 262144
net.core.wmem_default = 262144
net.core.netdev_max_backlog = 16384
net.core.default_qdisc = fq
net.ipv4.tcp_congestion_control = bbr
SYSCTL
    if ! sysctl -p /etc/sysctl.d/99-relay-desktop.conf >/dev/null; then
      echo "Warning: some sysctl parameters in /etc/sysctl.d/99-relay-desktop.conf could not be applied (continuing)." >&2
    fi
  fi
  systemctl daemon-reload
  systemctl enable relay-server.service
  systemctl restart relay-server.service

  echo ""
  echo "=== relay-server status ==="
  if ! systemctl is-active relay-server.service; then
    rollback_and_exit "relay-server.service failed to enter active state."
  fi

  if [[ -z "$ADMIN_LISTEN_RAW" && -f "$CONFIG_FILE" ]]; then
    ADMIN_LISTEN_RAW="$(read_toml_value "$CONFIG_FILE" "admin_listen")"
  fi
  HEALTH_URL="$(build_health_url "$ADMIN_LISTEN_RAW" "$ADMIN_PORT")"
  HEALTH_BODY=""
  HEALTH_OK=0
  for ((i = 1; i <= HEALTH_RETRIES; i++)); do
    if HEALTH_BODY="$(curl -g -fsS --connect-timeout 2 --max-time 2 "$HEALTH_URL" 2>/dev/null)"; then
      HEALTH_OK=1
      break
    fi
    sleep "$HEALTH_INTERVAL"
  done

  if [[ "$HEALTH_OK" -ne 1 ]]; then
    rollback_and_exit "relay-server did not pass health check at ${HEALTH_URL}."
  fi

  echo "${HEALTH_BODY}"
  echo ""
else
  echo ""
  echo "[install] Staged under --root ${ROOT_PREFIX}; skipped host user/group creation, systemd activation, and /health check."
fi

if [[ "$NEEDS_INIT" -eq 0 ]]; then
  echo "Update complete (existing relay.toml preserved; previous binary/config backed up as .prev)."
fi
echo "Firewall reminder (single-port TCP+UDP dual-mode, IPv4 & IPv6): open TCP+UDP ${QUIC_PORT} (legacy TCP ${WSS_PORT} is NO longer needed); keep TCP ${ADMIN_PORT} localhost-only."
echo "Rotate token anytime: sudo -u ${RELAY_USER} ${TARGET_BIN} rotate-token --config ${TARGET_CONFIG_FILE} --kick-existing"
