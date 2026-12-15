#!/usr/bin/env bash
# From Linux, macOS, WSL, or Git Bash: upload sources and rebuild on the Ubuntu laptop.
set -euo pipefail

TARGET="${LINUXRDP_SSH:?Set LINUXRDP_SSH=user@host before running push-laptop.sh}"
REMOTE_DIR=LinuxRDP
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PARENT="$(dirname "$ROOT")"
NAME="$(basename "$ROOT")"

LIST="$(mktemp)"
ARCHIVE="$(mktemp -t linuxrdp-src.XXXXXX.tar.gz)"

cleanup() {
  rm -f "$LIST" "$ARCHIVE"
}
trap cleanup EXIT

{
  for rel in .gitignore Cargo.toml install.sh README.md; do
  [[ -f "${ROOT}/${rel}" ]] && printf '%s/%s\n' "$NAME" "$rel"
  done
  find "${ROOT}/src" -type f | while read -r path; do
    printf '%s/%s\n' "$NAME" "${path#"${ROOT}/"}"
  done
  find "${ROOT}/scripts" -type f | while read -r path; do
    printf '%s/%s\n' "$NAME" "${path#"${ROOT}/"}"
  done
} >"$LIST"

echo "Checking SSH to ${TARGET}"
ssh -o BatchMode=yes -o ConnectTimeout=8 -o StrictHostKeyChecking=accept-new "${TARGET}" "echo connected"

echo "Packing source"
tar -czf "$ARCHIVE" -C "$PARENT" -T "$LIST"

echo "Uploading"
scp -o BatchMode=yes "$ARCHIVE" "${TARGET}:/tmp/linuxrdp-src.tar.gz"

echo "Extracting and building on laptop"
ssh -o BatchMode=yes "${TARGET}" bash -s <<EOF
set -euo pipefail
rm -rf "\${HOME}/${REMOTE_DIR}"
mkdir -p "\${HOME}/${REMOTE_DIR}"
tar -xzf /tmp/linuxrdp-src.tar.gz -C "\${HOME}"
chmod +x "\${HOME}/${REMOTE_DIR}/install.sh" "\${HOME}/${REMOTE_DIR}/scripts/"*.sh
bash "\${HOME}/${REMOTE_DIR}/scripts/remote-build.sh"
EOF

echo "Done. On the laptop run: ~/.local/bin/linuxrdp"