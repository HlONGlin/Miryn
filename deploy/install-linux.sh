#!/usr/bin/env bash
set -euo pipefail

# Miryn Linux Installer & systemd Service Registration
# Supports: Linux X11, Linux Wayland, and Linux Headless (auto-detected)
# Usage:
#   sudo ./deploy/install-linux.sh [--mode server|host|desktop] [--bin /path/to/binary] [--uninstall]

MODE="server"
BINARY_PATH=""
UNINSTALL="false"
INSTALL_DIR="/usr/local/bin"
DATA_DIR="/var/lib/miryn"
CONFIG_DIR="/etc/miryn"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --mode)
      MODE="${2:-server}"
      shift 2
      ;;
    --bin)
      BINARY_PATH="${2:-}"
      shift 2
      ;;
    --uninstall)
      UNINSTALL="true"
      shift
      ;;
    -h|--help)
      echo "Miryn Linux Installer"
      echo "  --mode server|host|desktop  Install the server, unattended host, or desktop app"
      echo "  --bin <path>            Explicit prebuilt binary path (defaults to local cargo release output)"
      echo "  --uninstall             Stop service and remove installed Miryn unit & binaries"
      exit 0
      ;;
    *)
      echo "Unknown argument: $1" >&2
      exit 1
      ;;
  esac
done

SESSION_USER=""
SESSION_DISPLAY="${DISPLAY:-}"
SESSION_AUTHORITY="${XAUTHORITY:-}"

detect_session() {
  SESSION_KIND="linux_headless"
  if [[ -n "${WAYLAND_DISPLAY:-}" ]] || [[ "${XDG_SESSION_TYPE:-}" == "wayland" ]]; then
    SESSION_KIND="linux_wayland"
  elif [[ -n "${DISPLAY:-}" ]] || [[ "${XDG_SESSION_TYPE:-}" == "x11" ]]; then
    SESSION_KIND="linux_x11"
  fi

  if ! command -v loginctl >/dev/null 2>&1; then
    return
  fi
  local session type display leader
  while read -r session _; do
    [[ -n "$session" ]] || continue
    [[ "$(loginctl show-session "$session" -p Active --value 2>/dev/null)" == yes ]] || continue
    [[ "$(loginctl show-session "$session" -p Remote --value 2>/dev/null)" == no ]] || continue
    type="$(loginctl show-session "$session" -p Type --value 2>/dev/null || true)"
    case "$type" in x11|wayland) ;; *) continue ;; esac
    SESSION_KIND="linux_${type}"
    SESSION_USER="$(loginctl show-session "$session" -p Name --value 2>/dev/null || true)"
    if [[ "$type" == x11 ]]; then
      display="$(loginctl show-session "$session" -p Display --value 2>/dev/null || true)"
      SESSION_DISPLAY="${display:-$SESSION_DISPLAY}"
      leader="$(loginctl show-session "$session" -p Leader --value 2>/dev/null || true)"
      if [[ -z "$SESSION_AUTHORITY" && "$leader" =~ ^[0-9]+$ && -r "/proc/$leader/environ" ]]; then
        SESSION_AUTHORITY="$(tr '\0' '\n' < "/proc/$leader/environ" |
          sed -n 's/^XAUTHORITY=//p' | sed -n '1p' || true)"
      fi
    fi
    break
  done < <(loginctl list-sessions --no-legend --no-pager 2>/dev/null || true)
}

random_hex() {
  head -c "$1" /dev/urandom | od -An -tx1 | tr -d ' \n'
}

env_line() {
  local value="$2"
  value="${value//\\/\\\\}"
  value="${value//\"/\\\"}"
  printf '%s="%s"\n' "$1" "$value"
}

enable_service() {
  local unit="$1"
  systemctl daemon-reload
  systemctl enable "$unit"
  systemctl restart "$unit"
  systemctl status --no-pager "$unit" || true
}

if [[ "$UNINSTALL" == "true" ]]; then
  echo "[miryn] Uninstalling systemd services and binaries..."
  if command -v systemctl >/dev/null 2>&1; then
    systemctl disable --now miryn-server.service miryn-host.service miryn-easytier.service 2>/dev/null || true
    rm -f /etc/systemd/system/miryn-server.service /etc/systemd/system/miryn-host.service /etc/systemd/system/miryn-easytier.service
    systemctl daemon-reload
  fi
  rm -f "${INSTALL_DIR}/miryn-server" "${INSTALL_DIR}/miryn-host" "${INSTALL_DIR}/miryn"
  echo "[miryn] Uninstall completed. Data preserved under ${DATA_DIR}."
  exit 0
fi

detect_session
echo "[miryn] Detected Linux session mode: ${SESSION_KIND}"

if [[ "$MODE" == "server" ]]; then
  EASYTIER_BIN=""
  if [[ -n "${MIRYN_EASYTIER_PEER:-}" ]]; then
    EASYTIER_BIN="$(command -v easytier-core || true)"
    if [[ -z "$EASYTIER_BIN" || ! -x "$EASYTIER_BIN" ]] || ! command -v systemctl >/dev/null 2>&1; then
      echo "[miryn] EasyTier coordination requires easytier-core in PATH and systemd." >&2
      exit 1
    fi
  fi
  SRC_BIN="${BINARY_PATH:-target/release/miryn-server}"
  if [[ ! -f "$SRC_BIN" ]]; then
    if command -v cargo >/dev/null 2>&1; then
      echo "[miryn] Building miryn-server in release mode..."
      cargo build --release -p miryn-server
      SRC_BIN="target/release/miryn-server"
    else
      echo "[miryn] Binary not found at ${SRC_BIN} and cargo is not installed." >&2
      exit 1
    fi
  fi

  install -d -m 0755 "${DATA_DIR}" "${CONFIG_DIR}"
  install -m 0755 "${SRC_BIN}" "${INSTALL_DIR}/miryn-server"

  if [[ ! -f "${CONFIG_DIR}/server.env" ]]; then
    (umask 077; cat > "${CONFIG_DIR}/server.env" <<EOF
MIRYN_HTTP_BIND=0.0.0.0:8787
MIRYN_QUIC_BIND=0.0.0.0:14433
MIRYN_DB_URL=sqlite://${DATA_DIR}/miryn.db?mode=rwc
MIRYN_NODE_NAME=$(hostname)
MIRYN_SECRET=$(random_hex 24)
MIRYN_API_TOKEN=$(random_hex 32)
MIRYN_PUBLIC_QUIC_ADDR=127.0.0.1:14433
MIRYN_CONTROL_URL=http://127.0.0.1:8787
RUST_LOG=miryn_server=info
EOF
    )
  else
    token_setting="$(sed -n 's/^[[:space:]]*MIRYN_API_TOKEN[[:space:]]*=[[:space:]]*//p' "${CONFIG_DIR}/server.env" |
      sed 's/[[:space:]]*$//' | tail -n 1)"
    case "$token_setting" in
      ""|"''"|'""'|\#*)
        (umask 077; printf '\nMIRYN_API_TOKEN=%s\n' "$(random_hex 32)" >> "${CONFIG_DIR}/server.env")
        ;;
    esac
  fi
  for name in MIRYN_SECRET MIRYN_API_TOKEN MIRYN_PUBLIC_QUIC_ADDR MIRYN_CONTROL_URL MIRYN_EASYTIER_PEER; do
    if [[ -n "${!name:-}" ]]; then
      if [[ "${!name}" == *$'\n'* || "${!name}" == *$'\r'* ]]; then
        echo "[miryn] ${name} must contain a single line." >&2
        exit 1
      fi
      sed -i "/^[[:space:]]*${name}[[:space:]]*=/d" "${CONFIG_DIR}/server.env"
      (umask 077; env_line "$name" "${!name}" >> "${CONFIG_DIR}/server.env")
    fi
  done
  chmod 0600 "${CONFIG_DIR}/server.env"

  if [[ -n "$EASYTIER_BIN" ]]; then
    cat > /etc/systemd/system/miryn-easytier.service <<EOF
[Unit]
Description=Miryn EasyTier Relay
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart="${EASYTIER_BIN}" --no-tun --relay-all-peer-rpc --network-name miryn-mesh -l tcp://0.0.0.0:11010 -l udp://0.0.0.0:11010
Restart=on-failure
RestartSec=3
NoNewPrivileges=true

[Install]
WantedBy=multi-user.target
EOF
    enable_service miryn-easytier.service
  fi

  if command -v systemctl >/dev/null 2>&1; then
    cat > /etc/systemd/system/miryn-server.service <<EOF
[Unit]
Description=Miryn Control Plane & QUIC Relay Server
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
EnvironmentFile=${CONFIG_DIR}/server.env
ExecStart=${INSTALL_DIR}/miryn-server
WorkingDirectory=${DATA_DIR}
Restart=always
RestartSec=3
NoNewPrivileges=true
ProtectSystem=strict
ReadWritePaths=${DATA_DIR}

[Install]
WantedBy=multi-user.target
EOF
    enable_service miryn-server.service
    echo "[miryn] miryn-server.service installed and started."
  else
    echo "[miryn] Installed ${INSTALL_DIR}/miryn-server (systemd unavailable; launch manually)."
  fi
  echo "[miryn] Use the MIRYN_API_TOKEN from ${CONFIG_DIR}/server.env on controllers and registered hosts."
elif [[ "$MODE" == "host" ]]; then
  SRC_BIN="${BINARY_PATH:-target/release/miryn-host}"
  if [[ ! -f "$SRC_BIN" ]]; then
    if [[ -n "$BINARY_PATH" ]] || ! command -v cargo >/dev/null 2>&1; then
      echo "[miryn] Host binary not found at ${SRC_BIN}." >&2
      exit 1
    fi
    echo "[miryn] Building miryn-host in release mode..."
    cargo build --release -p miryn-host
  fi

  HOST_DATA_DIR="${DATA_DIR}/host"
  HOST_USER="${SESSION_USER:-${SUDO_USER:-}}"
  if [[ -z "$HOST_USER" || "$(id -u "$HOST_USER" 2>/dev/null || echo 0)" == 0 ]]; then
    HOST_USER=miryn-host
    if ! id "$HOST_USER" >/dev/null 2>&1; then
      useradd --system --user-group --home-dir "$HOST_DATA_DIR" --no-create-home "$HOST_USER"
    fi
  fi
  install -d -m 0755 "$CONFIG_DIR" "$DATA_DIR"
  install -d -m 0700 -o "$HOST_USER" "$HOST_DATA_DIR" "${HOST_DATA_DIR}/received"
  install -m 0755 "$SRC_BIN" "${INSTALL_DIR}/miryn-host"

  if [[ ! -f "${CONFIG_DIR}/host.env" ]]; then
    (
      umask 077
      {
        echo "MIRYN_SERVER_URL="
        echo "MIRYN_QUIC_BIND=0.0.0.0:14435"
        echo "MIRYN_ACCESS_KEY=$(random_hex 24)"
        env_line MIRYN_DATA_DIR "$HOST_DATA_DIR"
        env_line MIRYN_RECV_DIR "${HOST_DATA_DIR}/received"
        env_line XDG_SESSION_TYPE "${SESSION_KIND#linux_}"
        if [[ "$SESSION_KIND" == "linux_x11" ]]; then
          env_line MIRYN_DISPLAY "${SESSION_DISPLAY:-:0}"
          if [[ -z "$SESSION_AUTHORITY" ]]; then
            host_home="$(getent passwd "$HOST_USER" | cut -d: -f6)"
            for authority in "/run/user/$(id -u "$HOST_USER")/gdm/Xauthority" "${host_home}/.Xauthority"; do
              if [[ -f "$authority" ]]; then
                SESSION_AUTHORITY="$authority"
                break
              fi
            done
          fi
          if [[ -n "$SESSION_AUTHORITY" ]]; then
            env_line MIRYN_XAUTHORITY "$SESSION_AUTHORITY"
          fi
        else
          echo "MIRYN_DISPLAY="
        fi
        echo "RUST_LOG=miryn_host=info"
      } > "${CONFIG_DIR}/host.env"
    )
  fi
  chmod 0600 "${CONFIG_DIR}/host.env"

  if command -v systemctl >/dev/null 2>&1; then
    cat > /etc/systemd/system/miryn-host.service <<EOF
[Unit]
Description=Miryn Unattended Host
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=${HOST_USER}
EnvironmentFile=${CONFIG_DIR}/host.env
ExecStart=${INSTALL_DIR}/miryn-host
WorkingDirectory=${HOST_DATA_DIR}
Restart=on-failure
RestartSec=3

[Install]
WantedBy=multi-user.target
EOF
    enable_service miryn-host.service
    echo "[miryn] miryn-host.service installed and started as ${HOST_USER}."
  else
    echo "[miryn] Installed ${INSTALL_DIR}/miryn-host (systemd unavailable; launch manually)."
  fi
  echo "[miryn] The unattended access key is in ${CONFIG_DIR}/host.env. Set MIRYN_SERVER_URL there to register with a node."
elif [[ "$MODE" == "desktop" ]]; then
  SRC_BIN="${BINARY_PATH:-target/release/miryn-desktop}"
  if [[ ! -f "$SRC_BIN" ]]; then
    echo "[miryn] Desktop binary not found at ${SRC_BIN}. Build with: pnpm --dir apps/desktop tauri build" >&2
    exit 1
  fi
  install -m 0755 "${SRC_BIN}" "${INSTALL_DIR}/miryn"
  if [[ -f "apps/desktop/src/assets/logo-v5c-backed.svg" ]]; then
    install -d -m 0755 /usr/share/icons/hicolor/scalable/apps /usr/share/applications
    install -m 0644 apps/desktop/src/assets/logo-v5c-backed.svg /usr/share/icons/hicolor/scalable/apps/miryn.svg
    cat > /usr/share/applications/miryn.desktop <<'EOF'
[Desktop Entry]
Name=Miryn
Comment=Cross-platform remote desktop and driverless mesh client
Exec=/usr/local/bin/miryn
Icon=miryn
Terminal=false
Type=Application
Categories=Network;RemoteAccess;
EOF
  fi
  echo "[miryn] Installed ${INSTALL_DIR}/miryn (${SESSION_KIND})."
  if [[ "$SESSION_KIND" == "linux_headless" ]]; then
    echo "[miryn] Headless host detected: remote desktop falls back to Xorg Dummy or built-in SSH tunnel."
  fi
else
  echo "[miryn] Unsupported --mode: ${MODE} (expected server, host, or desktop)" >&2
  exit 1
fi
