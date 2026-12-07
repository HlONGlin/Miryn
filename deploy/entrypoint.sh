#!/bin/sh
set -eu

mkdir -p /data

EASYTIER_PID=""

cleanup() {
  if [ -n "$EASYTIER_PID" ] && kill -0 "$EASYTIER_PID" 2>/dev/null; then
    kill "$EASYTIER_PID" 2>/dev/null || true
    wait "$EASYTIER_PID" 2>/dev/null || true
  fi
}

trap cleanup INT TERM

if [ "${MIRYN_ENABLE_EASYTIER:-false}" = "true" ] && command -v easytier-core >/dev/null 2>&1; then
  ET_PORT="${MIRYN_EASYTIER_LISTEN_PORT:-11010}"
  ET_WS_PORT="${MIRYN_EASYTIER_WS_PORT:-11011}"
  ET_NET="${MIRYN_EASYTIER_NETWORK:-miryn-mesh}"
  ET_SECRET="${MIRYN_EASYTIER_SECRET:-miryn-change-me}"
  echo "[miryn-entrypoint] Starting EasyTier coordinator (--no-tun) on tcp/udp:${ET_PORT}, ws:${ET_WS_PORT}"
  easytier-core \
    --no-tun \
    --relay-all-peer-rpc \
    --network-name "${ET_NET}" \
    --network-secret "${ET_SECRET}" \
    -l "tcp://0.0.0.0:${ET_PORT}" \
    -l "udp://0.0.0.0:${ET_PORT}" \
    -l "ws://0.0.0.0:${ET_WS_PORT}" &
  EASYTIER_PID=$!
fi

echo "[miryn-entrypoint] Starting miryn-server (HTTP=${MIRYN_HTTP_BIND:-0.0.0.0:8787}, QUIC=${MIRYN_QUIC_BIND:-0.0.0.0:14433})"
/usr/local/bin/miryn-server &
SERVER_PID=$!

wait "$SERVER_PID"
STATUS=$?
cleanup
exit "$STATUS"
