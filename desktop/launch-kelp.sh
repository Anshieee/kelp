#!/bin/sh
# Launch the installed Kelp desktop app against the running local stack.
# The stack publishes its port in stack.log and its owner token in
# desktop_token; both are read here so nobody has to export them by hand.
set -eu

STACK_STATE_DIR="${KELP_STATE_DIR:-$HOME/kelp-local-state}"
STACK_LOG="${KELP_STACK_LOG:-$STACK_STATE_DIR/stack.log}"
TOKEN_FILE="${KELP_OWNER_TOKEN_FILE:-$STACK_STATE_DIR/desktop_token}"
APP_BIN="${KELP_APP_BIN:-/usr/bin/kelp-desktop}"

PORT=$(grep -o '"port"[[:space:]]*:[[:space:]]*[0-9][0-9]*' "$STACK_LOG" 2>/dev/null \
  | head -n 1 \
  | grep -o '[0-9][0-9]*$') || true
if [ -z "$PORT" ]; then
  echo "Kelp launcher: could not read a port from $STACK_LOG" >&2
  exit 1
fi

TOKEN=$(cat "$TOKEN_FILE" 2>/dev/null) || true
if [ -z "$TOKEN" ]; then
  echo "Kelp launcher: could not read the owner token from $TOKEN_FILE" >&2
  exit 1
fi

export KELP_SERVER_URL="http://127.0.0.1:${PORT}"
export KELP_LOCAL_OWNER_TOKEN="$TOKEN"
exec "$APP_BIN" "$@"
