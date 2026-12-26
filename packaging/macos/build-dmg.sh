#!/usr/bin/env bash
# Build FiLink as a macOS .app bundle and pack it into a .dmg.
#
# Usage:
#   packaging/macos/build-dmg.sh            # native arch (arm64 or x86_64)
#   packaging/macos/build-dmg.sh universal  # arm64 + x86_64 in one binary
#   packaging/macos/build-dmg.sh arm64
#   packaging/macos/build-dmg.sh x86_64
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

VERSION="$(awk '
    /^\[workspace\.package\]/ { in_pkg = 1; next }
    /^\[/ { in_pkg = 0 }
    in_pkg && /^version[[:space:]]*=/ {
        gsub(/"/, "", $3); print $3; exit
    }
' Cargo.toml)"
if [[ -z "$VERSION" ]]; then
    echo "error: failed to read workspace version from Cargo.toml" >&2
    exit 1
fi

HOST_ARCH="$(uname -m)"
case "$HOST_ARCH" in
    arm64) HOST_RUST=aarch64-apple-darwin ;;
    x86_64) HOST_RUST=x86_64-apple-darwin ;;
    *) echo "error: unsupported host arch $HOST_ARCH" >&2; exit 1 ;;
esac

REQUESTED="${1:-$HOST_ARCH}"
BUILD_DIR="$ROOT/target/macos"
APP="$BUILD_DIR/FiLink.app"
STAGING="$BUILD_DIR/dmg"
DMG_LABEL=""

case "$REQUESTED" in
    arm64|aarch64)
        cargo build --release --target aarch64-apple-darwin -p filink-app
        BINARY="$ROOT/target/aarch64-apple-darwin/release/filink"
        DMG_LABEL="arm64"
        ;;
    x86_64|x64)
        cargo build --release --target x86_64-apple-darwin -p filink-app
        BINARY="$ROOT/target/x86_64-apple-darwin/release/filink"
        DMG_LABEL="x86_64"
        ;;
    universal|universal2)
        cargo build --release --target aarch64-apple-darwin -p filink-app
        cargo build --release --target x86_64-apple-darwin -p filink-app
        mkdir -p "$BUILD_DIR/universal"
        lipo -create \
            "$ROOT/target/aarch64-apple-darwin/release/filink" \
            "$ROOT/target/x86_64-apple-darwin/release/filink" \
            -output "$BUILD_DIR/universal/filink"
        BINARY="$BUILD_DIR/universal/filink"
        DMG_LABEL="universal"
        ;;
    *)
        # Native build for the host architecture.
        if [[ "$REQUESTED" == "$HOST_ARCH" ]]; then
            cargo build --release -p filink-app
            BINARY="$ROOT/target/release/filink"
            DMG_LABEL="${HOST_RUST%%-*}"
        else
            echo "error: unknown arch '$REQUESTED' (use arm64, x86_64 or universal)" >&2
            exit 1
        fi
        ;;
esac

if [[ ! -x "$BINARY" ]]; then
    echo "error: built binary not found: $BINARY" >&2
    exit 1
fi

rm -rf "$APP" "$STAGING"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"

cp "$BINARY" "$APP/Contents/MacOS/filink"
chmod 755 "$APP/Contents/MacOS/filink"
cp "$ROOT/packaging/macos/FiLink.icns" "$APP/Contents/Resources/FiLink.icns"
printf 'APPL????' > "$APP/Contents/PkgInfo"

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>en</string>
  <key>CFBundleDisplayName</key>
  <string>FiLink</string>
  <key>CFBundleExecutable</key>
  <string>filink</string>
  <key>CFBundleIconFile</key>
  <string>FiLink.icns</string>
  <key>CFBundleIdentifier</key>
  <string>com.filink.app</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>FiLink</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>${VERSION}</string>
  <key>CFBundleVersion</key>
  <string>${VERSION}</string>
  <key>LSApplicationCategoryType</key>
  <string>public.app-category.utilities</string>
  <key>LSMinimumSystemVersion</key>
  <string>13.0</string>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>NSSupportsAutomaticGraphicsSwitching</key>
  <true/>
  <key>NSLocalNetworkUsageDescription</key>
  <string>FiLink ищет другие устройства FiLink в локальной сети и обменивается с ними файлами.</string>
</dict>
</plist>
PLIST

# Ad-hoc signature: lets the app run locally without a Gatekeeper "damaged" error.
codesign --force --deep --sign - --timestamp=none "$APP" >/dev/null
codesign --verify --deep --strict "$APP"

mkdir -p "$STAGING" "$ROOT/dist"
cp -R "$APP" "$STAGING/FiLink.app"
ln -s /Applications "$STAGING/Applications"

DMG="$ROOT/dist/FiLink-${VERSION}-macos-${DMG_LABEL}.dmg"
rm -f "$DMG"
hdiutil create \
    -volname "FiLink" \
    -srcfolder "$STAGING" \
    -fs HFS+ \
    -format UDZO \
    -ov \
    "$DMG" >/dev/null

SHA256="$(shasum -a 256 "$DMG" | awk '{print $1}')"
BUILT="$(date -u '+%Y-%m-%d %H:%M:%SZ')"
cat > "$ROOT/dist/build-info-macos.txt" <<INFO
name=FiLink
version=${VERSION}
built=${BUILT}
target=macos-${DMG_LABEL}
kind=dmg
sha256=${SHA256}
INFO

echo "DMG:    $DMG"
echo "SHA256: $SHA256"
