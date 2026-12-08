#!/usr/bin/env bash
set -euo pipefail

# Packages a compiled release binary into a standalone macOS `makiwm.app` bundle
# (with LSUIElement=true and stable bundle ID `dev.chauveau.makiwm`) so TCC
# permissions stay tied to `/Applications/makiwm.app` across Homebrew Cask upgrades.
#
# Usage:
#   scripts/package-app.sh [version] [binary_path] [out_dir]

VERSION="${1:-$(grep -m1 '^version = ' Cargo.toml | sed -E 's/version = "(.*)"/\1/')}"
BINARY="${2:-target/release/makiwm}"
OUT_DIR="${3:-dist}"

if [[ ! -x "$BINARY" ]]; then
  echo "error: binary not found or not executable at $BINARY (run cargo build --release first)" >&2
  exit 1
fi

APP_DIR="$OUT_DIR/makiwm.app"
rm -rf "$APP_DIR"
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"

cp "$BINARY" "$APP_DIR/Contents/MacOS/makiwm"
chmod +x "$APP_DIR/Contents/MacOS/makiwm"

DOCK_DYLIB="${4:-$(dirname "$BINARY")/libmakiwm_dock.dylib}"
if [[ -f "$DOCK_DYLIB" ]]; then
  cp "$DOCK_DYLIB" "$APP_DIR/Contents/MacOS/libmakiwm_dock.dylib"
fi

cat > "$APP_DIR/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>en</string>
  <key>CFBundleExecutable</key>
  <string>makiwm</string>
  <key>CFBundleIdentifier</key>
  <string>dev.chauveau.makiwm</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>makiwm</string>
  <key>CFBundleDisplayName</key>
  <string>makiwm</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>${VERSION}</string>
  <key>CFBundleVersion</key>
  <string>${VERSION}</string>
  <key>LSMinimumSystemVersion</key>
  <string>14.0</string>
  <key>LSUIElement</key>
  <true/>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>NSAccessibilityUsageDescription</key>
  <string>makiwm needs Accessibility access to tile, move, resize, and focus windows.</string>
  <key>NSInputMonitoringUsageDescription</key>
  <string>makiwm needs Input Monitoring access to intercept global keyboard shortcuts and mouse binds.</string>
  <key>NSScreenCaptureUsageDescription</key>
  <string>makiwm uses Screen Recording to render live window thumbnails in Overview mode.</string>
</dict>
</plist>
EOF

# Sign with Developer ID if provided, otherwise ad-hoc sign with a stable designated requirement
# anchored to the bundle identifier so macOS recognizes the app bundle cleanly.
SIGN_ID="${CODESIGN_IDENTITY:--}"
codesign --force --deep --sign "$SIGN_ID" --identifier "dev.chauveau.makiwm" "$APP_DIR"

mkdir -p "$OUT_DIR"
ZIP_PATH="$OUT_DIR/makiwm_${VERSION}_darwin_arm64.app.zip"
TAR_PATH="$OUT_DIR/makiwm_${VERSION}_darwin_arm64.tar.gz"

rm -f "$ZIP_PATH" "$TAR_PATH"
(cd "$OUT_DIR" && ditto -c -k --sequesterRsrc --keepParent "makiwm.app" "$(basename "$ZIP_PATH")")

STAGE_DIR="$(mktemp -d)"
cp "$BINARY" LICENSE README.md "$STAGE_DIR/"
TAR_FILES=(makiwm LICENSE README.md)
if [[ -f "$DOCK_DYLIB" ]]; then
  cp "$DOCK_DYLIB" "$STAGE_DIR/libmakiwm_dock.dylib"
  TAR_FILES+=(libmakiwm_dock.dylib)
fi
tar -czf "$TAR_PATH" -C "$STAGE_DIR" "${TAR_FILES[@]}"
rm -rf "$STAGE_DIR"

(cd "$OUT_DIR" && shasum -a 256 "$(basename "$TAR_PATH")" "$(basename "$ZIP_PATH")" > checksums.txt)

echo "Packaged:"
ls -lh "$TAR_PATH" "$ZIP_PATH" "$OUT_DIR/checksums.txt"
cat "$OUT_DIR/checksums.txt"
