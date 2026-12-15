#!/usr/bin/env bash
# Build LinuxRDP and install it for the current user on Ubuntu.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")" && pwd)"
cd "$ROOT"

if [[ "${LINUXRDP_NONINTERACTIVE:-}" == "1" ]]; then
  SUDO=(sudo -n)
else
  SUDO=(sudo)
fi

echo "Installing build packages…"
"${SUDO[@]}" apt-get update
"${SUDO[@]}" apt-get install -y \
  build-essential \
  pkg-config \
  cmake \
  nasm \
  clang \
  libwayland-dev \
  libxkbcommon-dev \
  libxcb1-dev \
  libx11-dev \
  libasound2-dev \
  curl \
  ca-certificates

if ! command -v cargo >/dev/null 2>&1; then
  echo "Installing Rust…"
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
fi
if [[ -f "$HOME/.cargo/env" ]]; then
  # shellcheck disable=SC1091
  source "$HOME/.cargo/env"
fi

cargo clean -p linuxrdp >/dev/null 2>&1 || true
echo "Building LinuxRDP. The first release build is the slow step."
cargo build --release --features openh264,entra-auth

BIN_DIR="$HOME/.local/bin"
APP_DIR="$HOME/.local/share/applications"
LIBEXEC="$HOME/.local/libexec"
ICON_DIR="$HOME/.local/share/icons/hicolor/512x512/apps"
mkdir -p "$BIN_DIR" "$APP_DIR" "$LIBEXEC" "$ICON_DIR"

install -m 755 "$ROOT/target/release/linuxrdp" "$LIBEXEC/linuxrdp"
if [[ -f "$ROOT/assets/linuxrdp.png" ]]; then
  install -m 644 "$ROOT/assets/linuxrdp.png" "$ICON_DIR/linuxrdp.png"
  if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -f -t "$HOME/.local/share/icons/hicolor" >/dev/null 2>&1 || true
  fi
fi
cat > "$BIN_DIR/linuxrdp" <<EOF
#!/bin/bash
exec "$LIBEXEC/linuxrdp" "\$@"
EOF
chmod 755 "$BIN_DIR/linuxrdp"

cat > "$APP_DIR/linuxrdp.desktop" <<EOF
[Desktop Entry]
Name=LinuxRDP
Comment=Fullscreen remote desktop
Exec=$BIN_DIR/linuxrdp %u
Icon=linuxrdp
Terminal=false
Type=Application
Categories=Network;RemoteAccess;
MimeType=x-scheme-handler/msauth.com.microsoft.rdc.macos;
StartupNotify=true
StartupWMClass=linuxrdp
EOF

if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database "$APP_DIR" || true
fi
if command -v xdg-mime >/dev/null 2>&1; then
  xdg-mime default linuxrdp.desktop x-scheme-handler/msauth.com.microsoft.rdc.macos || true
fi

echo
echo "LinuxRDP is installed."
echo "  Run: $BIN_DIR/linuxrdp"
echo "  Right Ctrl gives the next keys to Ubuntu."
echo "  Ctrl+Alt+Home opens the bar. Ctrl+Alt+End is Ctrl+Alt+Del."
