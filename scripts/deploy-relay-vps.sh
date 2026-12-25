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
GEO_POLICY="auto"
GEO_POLICY_SET=0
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
fresh cargo release build (single-port Noise-UDP --udp-only mode, hardened
systemd, 16 MiB UDP sysctls, atomic swap, and automatic .prev rollback on
failed /health).

Options:
  --bin <PATH>          Path to prebuilt relay-server binary (default: build via cargo)
  --update              Upgrade binary in place, preserving relay.toml & keys
  --public-host <HOST>  Public IP or DNS domain for rp-key:// URI
  --wss-port <PORT>     Legacy TCP listen port (default: 9443; unused in udp-only)
  --quic-port <PORT>    Noise-UDP listen port (default: 9444)
  --admin-port <PORT>   Localhost Admin HTTP port (default: 9445)
  --config-dir <DIR>    Config directory (default: /etc/relay-server)
  --user <USER>         Dedicated system user (default: relay)
  --san <HOST_OR_IP>    Additional TLS SAN (repeatable; legacy mode)
  --geo-policy <MODE>   GeoIP access guard: auto, block_cn, block_non_cn, or
                        allow_all (default: auto; live editable via clients)
  --force-init          Re-generate relay.toml even if present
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

while [[ $# -gt 0 ]]; do
  case "$1" in
    --bin)         require_arg "$@"; RELAY_BIN="$2"; shift 2 ;;
    --update)      UPDATE_ONLY=1; shift ;;
    --public-host) require_arg "$@"; PUBLIC_HOST="$2"; shift 2 ;;
    --wss-port)    require_arg "$@"; validate_port "--wss-port" "$2"; WSS_PORT="$2"; WSS_PORT_SET=1; shift 2 ;;
    --quic-port)   require_arg "$@"; validate_port "--quic-port" "$2"; QUIC_PORT="$2"; QUIC_PORT_SET=1; shift 2 ;;
    --admin-port)  require_arg "$@"; validate_port "--admin-port" "$2"; ADMIN_PORT="$2"; ADMIN_PORT_SET=1; shift 2 ;;
    --config-dir)  require_arg "$@"; CONFIG_DIR="$2"; shift 2 ;;
    --user)        require_arg "$@"; validate_user "$2"; RELAY_USER="$2"; shift 2 ;;
    --san)         require_arg "$@"; EXTRA_SANS+=("$2"); shift 2 ;;
    --geo-policy)  require_arg "$@"; validate_geo_policy "$2"; GEO_POLICY="$2"; GEO_POLICY_SET=1; shift 2 ;;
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
  echo "Error: --update requested, but ${CONFIG_FILE} does not exist." >&2
  exit 1
fi

STAGE_BIN=""
STAGE_CFG=""
STAGE_UNIT=""
STAGE_BAK=""
cleanup() {
  [[ -n "$STAGE_BIN" && -e "$STAGE_BIN" ]] && rm -f "$STAGE_BIN"
  [[ -n "$STAGE_CFG" && -e "$STAGE_CFG" ]] && rm -f "$STAGE_CFG"
  [[ -n "$STAGE_UNIT" && -e "$STAGE_UNIT" ]] && rm -f "$STAGE_UNIT"
  [[ -n "$STAGE_BAK" && -e "$STAGE_BAK" ]] && rm -f "$STAGE_BAK"
}
trap cleanup EXIT INT TERM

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

HAVE_BIN_BACKUP=0
atomic_install_bin() {
  local src="$1"
  install -d -m 0755 "$(dirname "$INSTALL_BIN")"
  if [[ -f "$INSTALL_BIN" ]]; then
    backup_file_atomic "$INSTALL_BIN" "$BIN_BACKUP" 0755
    HAVE_BIN_BACKUP=1
  fi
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
elif command -v cargo >/dev/null 2>&1 && [[ -f "./Cargo.toml" ]]; then
  echo "Building relay-server in release mode..."
  cargo build --release -p relay-server
  atomic_install_bin "./target/release/relay-server"
elif [[ -x "./target/release/relay-server" ]]; then
  echo "Warning: cargo unavailable; using existing ./target/release/relay-server." >&2
  atomic_install_bin "./target/release/relay-server"
elif [[ ! -x "$INSTALL_BIN" ]]; then
  echo "Error: relay-server binary not found; pass --bin <path> or run from repo root with cargo." >&2
  exit 1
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

ADMIN_LISTEN_RAW=""
if [[ ! -f "$CONFIG_FILE" || "$FORCE_INIT" -eq 1 ]]; then
  INIT_ARGS=(
    init
    --udp-only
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
  set_toml_geo_policy "$CONFIG_FILE" "$GEO_POLICY" 1
else
  echo "Preserving existing config at $CONFIG_FILE (single-port Noise-UDP 0-RTT; use --force-init to regenerate)."
  if run_show_key_migrate; then
    true
  else
    echo "Warning: show-key migration returned non-zero; continuing." >&2
  fi
  if [[ "$GEO_POLICY_SET" -eq 1 ]]; then
    set_toml_geo_policy "$CONFIG_FILE" "$GEO_POLICY" 0
  fi
  [[ "$WSS_PORT_SET" -eq 0 ]] && WSS_PORT="$(read_toml_port "$CONFIG_FILE" "wss_listen" "$WSS_PORT")"
  [[ "$QUIC_PORT_SET" -eq 0 ]] && QUIC_PORT="$(read_toml_port "$CONFIG_FILE" "quic_listen" "$QUIC_PORT")"
  ADMIN_LISTEN_RAW="$(read_toml_value "$CONFIG_FILE" "admin_listen")"
  if [[ "$ADMIN_PORT_SET" -eq 1 ]]; then
    echo "Warning: --admin-port does not rewrite existing ${CONFIG_FILE}; /health check will use configured admin_listen." >&2
  fi
  ADMIN_PORT="$(read_toml_port "$CONFIG_FILE" "admin_listen" "$ADMIN_PORT")"
fi

if [[ "$RUN_HOST_HOOKS" -eq 1 ]]; then
  chown -R "$RELAY_USER:$RELAY_USER" "$EFFECTIVE_CONFIG_DIR"
fi
chmod 0700 "$EFFECTIVE_CONFIG_DIR"
[[ -f "$CONFIG_FILE" ]] && chmod 0600 "$CONFIG_FILE"
[[ -f "$EFFECTIVE_CONFIG_DIR/relay.key" ]] && chmod 0600 "$EFFECTIVE_CONFIG_DIR/relay.key"
[[ -f "$EFFECTIVE_CONFIG_DIR/relay.crt" ]] && chmod 0644 "$EFFECTIVE_CONFIG_DIR/relay.crt"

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

  if ! systemctl is-active relay-server.service; then
    rollback_and_exit "relay-server.service failed to enter active state."
  fi

  if command -v curl >/dev/null 2>&1; then
    if [[ -z "$ADMIN_LISTEN_RAW" && -f "$CONFIG_FILE" ]]; then
      ADMIN_LISTEN_RAW="$(read_toml_value "$CONFIG_FILE" "admin_listen")"
    fi
    HEALTH_URL="$(build_health_url "$ADMIN_LISTEN_RAW" "$ADMIN_PORT")"
    HEALTH_OK=0
    for ((i = 1; i <= HEALTH_RETRIES; i++)); do
      if curl -g -fsS --connect-timeout 2 --max-time 2 "$HEALTH_URL" >/dev/null 2>&1; then
        HEALTH_OK=1
        break
      fi
      sleep "$HEALTH_INTERVAL"
    done
    if [[ "$HEALTH_OK" -ne 1 ]]; then
      rollback_and_exit "relay-server did not pass health check at ${HEALTH_URL}."
    fi
  fi

  echo ""
  echo "relay-server deployed and started via systemd (relay-server.service)."
else
  echo ""
  echo "relay-server staged under --root ${ROOT_PREFIX} (skipped host user/group creation, systemd activation, and /health check)."
fi
echo "Firewall reminder (single-port UDP, IPv4 & IPv6 dual-stack): open UDP ${QUIC_PORT} (TCP ${WSS_PORT} is NO longer needed); keep TCP ${ADMIN_PORT} localhost-only."
echo "To rotate relay_token live: sudo -u ${RELAY_USER} ${TARGET_BIN} rotate-token --config ${TARGET_CONFIG_FILE} --kick-existing"
