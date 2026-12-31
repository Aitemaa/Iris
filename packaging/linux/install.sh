#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
BIN_SRC="$ROOT_DIR/target/release/iris"
if [ -x "$ROOT_DIR/iris" ]; then
    BIN_SRC="$ROOT_DIR/iris"
fi
BIN_DIR="${XDG_BIN_HOME:-$HOME/.local/bin}"
DATA_DIR="${XDG_DATA_HOME:-$HOME/.local/share}"
APP_DIR="$DATA_DIR/applications"
ICON_DIR="$DATA_DIR/icons/hicolor/scalable/apps"

if [ ! -x "$BIN_SRC" ] || [ "${1:-}" = "--rebuild" ]; then
    echo "Building iris (release)..."
    cargo build --release -p iris-app --manifest-path "$ROOT_DIR/Cargo.toml"
fi

mkdir -p "$BIN_DIR" "$APP_DIR" "$ICON_DIR"
install -Dm755 "$BIN_SRC" "$BIN_DIR/iris"
install -Dm644 "$ROOT_DIR/packaging/linux/iris.desktop" "$APP_DIR/iris.desktop"
install -Dm644 "$ROOT_DIR/assets/icon.svg" "$ICON_DIR/iris.svg"

if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$APP_DIR" >/dev/null 2>&1 || true
fi

if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -f -t "$DATA_DIR/icons/hicolor" >/dev/null 2>&1 || true
fi

echo "Installed:"
echo "  binary:  $BIN_DIR/iris"
echo "  desktop: $APP_DIR/iris.desktop"
echo "  icon:    $ICON_DIR/iris.svg"
echo ""
echo "Optional — make Iris Loupe the default viewer for common image types:"
echo "  xdg-mime default iris.desktop image/jpeg image/png image/gif image/webp image/bmp image/tiff"
