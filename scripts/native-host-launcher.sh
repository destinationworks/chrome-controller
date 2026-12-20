#!/usr/bin/env bash
# Launcher for Chrome Controller Native Host (single Rust binary)
set -euo pipefail
unset CDPATH
SCRIPT_DIR="$( cd "$( dirname "${BASH_SOURCE[0]}" )" && pwd -P )"
DIR="$( cd "$SCRIPT_DIR/.." && pwd -P )"
export PATH="/opt/homebrew/bin:/usr/local/bin:${HOME:+$HOME/.cargo/bin:}$PATH"

if [[ -n "${CHROME_CONTROLLER_BIN:-}" ]]; then
  if [[ -f "${CHROME_CONTROLLER_BIN}" && -x "${CHROME_CONTROLLER_BIN}" ]]; then
    BIN="${CHROME_CONTROLLER_BIN}"
  else
    echo "Error: CHROME_CONTROLLER_BIN (${CHROME_CONTROLLER_BIN}) is not an executable file." >&2
    exit 1
  fi
elif [[ -f "$DIR/target/release/chrome-controller" && -x "$DIR/target/release/chrome-controller" ]]; then
  BIN="$DIR/target/release/chrome-controller"
elif [[ -n "${HOME:-}" && -f "${HOME}/.chrome-controller/bin/chrome-controller" && -x "${HOME}/.chrome-controller/bin/chrome-controller" ]]; then
  BIN="${HOME}/.chrome-controller/bin/chrome-controller"
elif [[ -f "$DIR/target/debug/chrome-controller" && -x "$DIR/target/debug/chrome-controller" ]]; then
  BIN="$DIR/target/debug/chrome-controller"
elif command -v chrome-controller >/dev/null 2>&1; then
  BIN="$(command -v chrome-controller)"
else
  echo "Error: chrome-controller binary not found. Run 'scripts/install.sh' or 'cargo build --release' in $DIR." >&2
  exit 1
fi

exec "$BIN" native-host "$@"
