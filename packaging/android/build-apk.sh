#!/usr/bin/env bash
# Build a signed release FiLink APK for Android and copy it to dist/.
#
# Usage:
#   packaging/android/build-apk.sh                    # arm64-v8a
#   packaging/android/build-apk.sh arm64-v8a,armeabi-v7a
#   packaging/android/build-apk.sh arm64-v8a x86_64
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

if [[ -z "${ANDROID_HOME:-}" ]]; then
    for candidate in "${ANDROID_SDK_ROOT:-}" "$HOME/Library/Android/sdk" "$HOME/Android/Sdk"; do
        if [[ -n "$candidate" && -d "$candidate" ]]; then
            export ANDROID_HOME="$candidate"
            break
        fi
    done
fi

ABIS="${1:-arm64-v8a}"
OUT_DIR="$ROOT/target/android/filink-app"
rm -rf "$OUT_DIR"
mkdir -p "$OUT_DIR"

BUILD_ARGS=(
    android build
    --manifest-path "$ROOT/crates/filink-app/Cargo.toml"
    --release
    -o "$OUT_DIR"
)
IFS=',' read -r -a abi_list <<< "$ABIS"
for abi in "${abi_list[@]}"; do
    BUILD_ARGS+=(--abi "$abi")
done

rune "${BUILD_ARGS[@]}"

shopt -s nullglob
apks=("$OUT_DIR"/*.apk)
shopt -u nullglob
if [[ ${#apks[@]} -eq 0 ]]; then
    echo "error: rune android build produced no APK in $OUT_DIR" >&2
    exit 1
fi
if [[ ${#apks[@]} -gt 1 ]]; then
    echo "error: expected one APK in $OUT_DIR, found:" >&2
    printf '  %s\n' "${apks[@]}" >&2
    exit 1
fi

ABI_LABEL="${ABIS//,/-}"
mkdir -p "$ROOT/dist"
APK="$ROOT/dist/FiLink-${VERSION}-android-${ABI_LABEL}.apk"
cp "${apks[0]}" "$APK"

SHA256="$(shasum -a 256 "$APK" | awk '{print $1}')"
BUILT="$(date -u '+%Y-%m-%d %H:%M:%SZ')"
cat > "$ROOT/dist/build-info-android.txt" <<INFO
name=FiLink
version=${VERSION}
built=${BUILT}
target=android-${ABI_LABEL}
kind=apk
sha256=${SHA256}
INFO

echo "APK:    $APK"
echo "SHA256: $SHA256"
