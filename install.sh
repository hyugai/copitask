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
TARGET_DIR="$REPO_DIR/.copitask"
LINK_PATH="$DATA_HOME/copitask"

mkdir -p "$DATA_HOME" "$TARGET_DIR/events" "$TARGET_DIR/projects"

if [ -L "$LINK_PATH" ]; then
  ln -sfn "$TARGET_DIR" "$LINK_PATH"
  echo "Linked $LINK_PATH -> $TARGET_DIR"
elif [ -e "$LINK_PATH" ]; then
  echo "Warning: $LINK_PATH already exists and is not a symlink; leaving it untouched." >&2
  echo "Back it up or remove it if you want global copitask runs to use $TARGET_DIR." >&2
else
  ln -s "$TARGET_DIR" "$LINK_PATH"
  echo "Linked $LINK_PATH -> $TARGET_DIR"
fi

case ":${PATH}:" in
  *":$HOME/.cargo/bin:"*) ;;
  *)
    echo "Note: add \"$HOME/.cargo/bin\" to your PATH to run \`copitask\` globally."
    ;;
esac

echo "Done. Run \`copitask\` from any directory."
