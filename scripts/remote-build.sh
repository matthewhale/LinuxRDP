#!/usr/bin/env bash
# Rebuild and install the LinuxRDP binary for the current user (no apt/sudo).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

if [[ -f "${HOME}/.cargo/env" ]]; then
  # shellcheck disable=SC1091
  source "${HOME}/.cargo/env"
fi

echo "Building LinuxRDP (release, openh264)…"
cargo build --release --features openh264,entra-auth

BIN_DIR="${HOME}/.local/bin"
LIBEXEC="${HOME}/.local/libexec"
APP_DIR="${HOME}/.local/share/applications"
ICON_DIR="${HOME}/.local/share/icons/hicolor/512x512/apps"
mkdir -p "$BIN_DIR" "$LIBEXEC" "$APP_DIR" "$ICON_DIR"
install -m 755 "${ROOT}/target/release/linuxrdp" "${LIBEXEC}/linuxrdp"

if [[ -f "${ROOT}/assets/linuxrdp.png" ]]; then
  install -m 644 "${ROOT}/assets/linuxrdp.png" "${ICON_DIR}/linuxrdp.png"
  if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -f -t "${HOME}/.local/share/icons/hicolor" >/dev/null 2>&1 || true
  fi
fi

if [[ ! -x "${BIN_DIR}/linuxrdp" ]] || ! grep -q libexec/linuxrdp "${BIN_DIR}/linuxrdp" 2>/dev/null; then
  cat >"${BIN_DIR}/linuxrdp" <<EOF
#!/bin/bash
exec "${LIBEXEC}/linuxrdp" "\$@"
EOF
  chmod 755 "${BIN_DIR}/linuxrdp"
fi

cat >"${APP_DIR}/linuxrdp.desktop" <<EOF
[Desktop Entry]
Name=LinuxRDP
Comment=Fullscreen remote desktop
Exec=${BIN_DIR}/linuxrdp %u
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

echo "Installed ${LIBEXEC}/linuxrdp"