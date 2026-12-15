#!/usr/bin/env bash
set -euo pipefail

# Build an Apple Silicon (arm64) LinuxRDP.app bundle and macOS .pkg installer.
# Must be run on macOS (or a macos-14 GitHub Actions runner).

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

VERSION="$(awk -F'"' '/^version[[:space:]]*=/ { print $2; exit }' Cargo.toml)"
TARGET="${TARGET:-aarch64-apple-darwin}"
APP_NAME="LinuxRDP"
BUNDLE_ID="com.linuxrdp.app"
DIST_DIR="$ROOT/dist"
STAGE_DIR="$DIST_DIR/pkg-root"
APP_DIR="$STAGE_DIR/Applications/${APP_NAME}.app"
COMPONENT_PKG="$DIST_DIR/${APP_NAME}-${VERSION}-arm64-component.pkg"
FINAL_PKG="$DIST_DIR/${APP_NAME}-${VERSION}-arm64.pkg"

echo "==> Building ${APP_NAME} v${VERSION} (${TARGET}, openh264 + entra-auth)..."
cargo build --release --target "$TARGET" --features openh264,entra-auth

BIN_PATH="$ROOT/target/${TARGET}/release/linuxrdp"
if [[ ! -x "$BIN_PATH" ]]; then
    echo "ERROR: expected binary at $BIN_PATH" >&2
    exit 1
fi

echo "==> Assembling ${APP_NAME}.app bundle..."
rm -rf "$STAGE_DIR" "$COMPONENT_PKG" "$FINAL_PKG" "$DIST_DIR/${APP_NAME}.app"
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"

cp "$BIN_PATH" "$APP_DIR/Contents/MacOS/linuxrdp"
chmod 0755 "$APP_DIR/Contents/MacOS/linuxrdp"

# Generate .icns from assets/linuxrdp.png using native macOS sips + iconutil.
ICONSET_DIR="$DIST_DIR/LinuxRDP.iconset"
rm -rf "$ICONSET_DIR"
mkdir -p "$ICONSET_DIR"
SRC_PNG="$ROOT/assets/linuxrdp.png"
if [[ -f "$SRC_PNG" ]]; then
    sips -z 16 16     "$SRC_PNG" --out "$ICONSET_DIR/icon_16x16.png"      >/dev/null
    sips -z 32 32     "$SRC_PNG" --out "$ICONSET_DIR/icon_16x16@2x.png"   >/dev/null
    sips -z 32 32     "$SRC_PNG" --out "$ICONSET_DIR/icon_32x32.png"      >/dev/null
    sips -z 64 64     "$SRC_PNG" --out "$ICONSET_DIR/icon_32x32@2x.png"   >/dev/null
    sips -z 128 128   "$SRC_PNG" --out "$ICONSET_DIR/icon_128x128.png"   >/dev/null
    sips -z 256 256   "$SRC_PNG" --out "$ICONSET_DIR/icon_128x128@2x.png" >/dev/null
    sips -z 256 256   "$SRC_PNG" --out "$ICONSET_DIR/icon_256x256.png"   >/dev/null
    sips -z 512 512   "$SRC_PNG" --out "$ICONSET_DIR/icon_256x256@2x.png" >/dev/null
    sips -z 512 512   "$SRC_PNG" --out "$ICONSET_DIR/icon_512x512.png"   >/dev/null
    sips -z 1024 1024 "$SRC_PNG" --out "$ICONSET_DIR/icon_512x512@2x.png" >/dev/null
    iconutil -c icns "$ICONSET_DIR" -o "$APP_DIR/Contents/Resources/LinuxRDP.icns"
    rm -rf "$ICONSET_DIR"
fi

cat > "$APP_DIR/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleDisplayName</key>
    <string>${APP_NAME}</string>
    <key>CFBundleExecutable</key>
    <string>linuxrdp</string>
    <key>CFBundleIconFile</key>
    <string>LinuxRDP</string>
    <key>CFBundleIdentifier</key>
    <string>${BUNDLE_ID}</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>${APP_NAME}</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${VERSION}</string>
    <key>CFBundleVersion</key>
    <string>${VERSION}</string>
    <key>LSMinimumSystemVersion</key>
    <string>12.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>CFBundleURLTypes</key>
    <array>
        <dict>
            <key>CFBundleTypeRole</key>
            <string>Viewer</string>
            <key>CFBundleURLName</key>
            <string>${BUNDLE_ID}.entra-callback</string>
            <key>CFBundleURLSchemes</key>
            <array>
                <string>msauth.com.microsoft.rdc.macos</string>
            </array>
        </dict>
    </array>
</dict>
</plist>
EOF

echo "==> Ad-hoc signing ${APP_NAME}.app..."
codesign --force --deep --sign - "$APP_DIR"
codesign --verify --deep --strict "$APP_DIR"

# Keep a copy of the .app next to the .pkg for local inspection.
cp -R "$APP_DIR" "$DIST_DIR/${APP_NAME}.app"

echo "==> Building component and distribution .pkg installers..."
pkgbuild \
    --root "$STAGE_DIR" \
    --identifier "$BUNDLE_ID" \
    --version "$VERSION" \
    --install-location "/" \
    "$COMPONENT_PKG"

DIST_XML="$DIST_DIR/distribution.xml"
cat > "$DIST_XML" <<EOF
<?xml version="1.0" encoding="utf-8"?>
<installer-gui-script minSpecVersion="2">
    <title>${APP_NAME} ${VERSION}</title>
    <organization>${BUNDLE_ID}</organization>
    <options customize="never" require-scripts="false" hostArchitectures="arm64"/>
    <domains enable_localSystem="true"/>
    <choices-outline>
        <line choice="default">
            <line choice="${BUNDLE_ID}"/>
        </line>
    </choices-outline>
    <choice id="default"/>
    <choice id="${BUNDLE_ID}" visible="false">
        <pkg-ref id="${BUNDLE_ID}"/>
    </choice>
    <pkg-ref id="${BUNDLE_ID}" version="${VERSION}" onConclusion="none">${APP_NAME}-${VERSION}-arm64-component.pkg</pkg-ref>
</installer-gui-script>
EOF

productbuild \
    --distribution "$DIST_XML" \
    --package-path "$DIST_DIR" \
    "$FINAL_PKG"

rm -f "$COMPONENT_PKG" "$DIST_XML"
rm -rf "$STAGE_DIR"

echo "==> Built Apple Silicon installer:"
ls -lh "$FINAL_PKG"
file "$DIST_DIR/${APP_NAME}.app/Contents/MacOS/linuxrdp"
