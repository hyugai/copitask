#!/usr/bin/env bash
set -euo pipefail

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

if ! command -v cargo >/dev/null 2>&1; then
  echo "Error: cargo is not installed. Install Rust via https://rustup.rs first." >&2
  exit 1
fi

echo "Installing copitask from $REPO_DIR..."
cargo install --path "$REPO_DIR"

DATA_HOME="${XDG_DATA_HOME:-$HOME/.local/share}"
DATA_DIR="$DATA_HOME/copitask"

if [ -L "$DATA_DIR" ]; then
  rm "$DATA_DIR"
fi
mkdir -p "$DATA_DIR/events" "$DATA_DIR/projects"
echo "Initialized data directory at $DATA_DIR"

case ":${PATH}:" in
  *":$HOME/.cargo/bin:"*) ;;
  *)
    echo "Note: add \"$HOME/.cargo/bin\" to your PATH to run \`copitask\` globally."
    ;;
esac

echo "Done. Run \`copitask\` from any directory."
