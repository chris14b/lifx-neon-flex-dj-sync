#!/usr/bin/env bash
set -euo pipefail

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
RKBX_DIR="${RKBX_DIR:-$HOME/Tools/rkbx_link}"
RKBX_BIN="$RKBX_DIR/target/release/rkbx_link"
STARTED_RKBX=0

cleanup() {
  if [[ "$STARTED_RKBX" -eq 1 ]]; then
    sudo pkill -x rkbx_link >/dev/null 2>&1 || true
    sleep 0.5
    sudo pkill -9 -x rkbx_link >/dev/null 2>&1 || true
  fi
}
trap cleanup EXIT

if ! pgrep -x rkbx_link >/dev/null 2>&1; then
  if [[ -x "$RKBX_BIN" ]]; then
    echo "Starting rkbx_link (requires sudo)..."
    sudo -v
    (cd "$RKBX_DIR" && sudo -b "$RKBX_BIN" >/tmp/rkbx_link.log 2>&1)
    STARTED_RKBX=1
  else
    echo "Warning: $RKBX_BIN not found; starting lights without rkbx_link."
  fi
fi

cd "$REPO_DIR"
cargo run --release
