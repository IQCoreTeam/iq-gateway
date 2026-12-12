#!/usr/bin/env bash
set -euo pipefail

export XDG_DATA_HOME="${XDG_DATA_HOME:-/data}"
export XDG_CONFIG_HOME="${XDG_CONFIG_HOME:-/config}"
export UPSTREAM_ORIGIN="${UPSTREAM_ORIGIN:-https://gateway.solanainternet.com}"

caddy run --config /etc/caddy/Caddyfile --adapter caddyfile &
CADDY_PID=$!

IQ_BT_PEER_ONLY=1 \
IQ_BT_PEER_BIND="${IQ_BT_PEER_BIND:-127.0.0.1:6889}" \
IQ_BT_UPSTREAM_GATEWAY="${IQ_BT_UPSTREAM_GATEWAY:-https://gateway.solanainternet.com}" \
  /usr/local/bin/iq-gateway &
BT_PID=$!

MUX_LISTEN="${MUX_LISTEN:-0.0.0.0:443}" \
MUX_BT_TARGET="${MUX_BT_TARGET:-127.0.0.1:6889}" \
MUX_TLS_TARGET="${MUX_TLS_TARGET:-127.0.0.1:8443}" \
  /usr/local/bin/bt-tls-mux &
MUX_PID=$!

cleanup() {
  kill "$MUX_PID" "$CADDY_PID" "$BT_PID" 2>/dev/null || true
}
trap cleanup TERM INT

set +e
wait -n "$MUX_PID" "$CADDY_PID" "$BT_PID"
EXIT_CODE=$?
cleanup
wait "$MUX_PID" "$CADDY_PID" "$BT_PID" 2>/dev/null || true
exit "$EXIT_CODE"
