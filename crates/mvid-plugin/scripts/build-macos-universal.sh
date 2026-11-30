#!/usr/bin/env bash
# Build mvid-plugin for arm64 and x86_64 macOS and combine them into one
# universal dylib at dist/libmvid_plugin.dylib (ad-hoc signed).
#
# Mumble 1.5.x official macOS builds are x86_64 (run under Rosetta on Apple
# Silicon); newer builds are arm64/universal. A universal dylib loads in both.
# This script does NOT install anything; copy or bundle the result yourself.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../../.." && pwd)"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target-mvid-plugin}"
DIST="$ROOT/dist"
OUT="$DIST/libmvid_plugin.dylib"

if [[ "$(uname -s)" != "Darwin" ]]; then
    echo "This script must run on macOS." >&2
    exit 1
fi

for t in aarch64-apple-darwin x86_64-apple-darwin; do
    if ! rustup target list --installed | grep -qx "$t"; then
        echo "Rust target $t is not installed (rustup target add $t)." >&2
        exit 1
    fi
done

cd "$ROOT"
# exFAT volumes accumulate AppleDouble files that confuse some tools.
find "$ROOT/crates/mvid-plugin" "$ROOT/crates/mvid-proto" -name '._*' -delete 2>/dev/null || true

for t in aarch64-apple-darwin x86_64-apple-darwin; do
    echo "==> cargo build --release --target $t"
    MVID_INSTALL_URL="${MVID_INSTALL_URL-https://github.com/GameOneDev/mvid/releases/latest}" \
        CARGO_TARGET_DIR="$TARGET_DIR" cargo build -p mvid-plugin --release --locked --target "$t"
done

mkdir -p "$DIST"
lipo -create \
    "$TARGET_DIR/aarch64-apple-darwin/release/libmvid_plugin.dylib" \
    "$TARGET_DIR/x86_64-apple-darwin/release/libmvid_plugin.dylib" \
    -output "$OUT"
codesign --force --sign - --timestamp=none "$OUT"

echo "==> $OUT"
lipo -info "$OUT"
missing=0
for sym in mumble_init mumble_shutdown mumble_getName mumble_getAPIVersion \
           mumble_registerAPIFunctions mumble_releaseResource mumble_onReceiveData \
           mumble_onServerSynchronized; do
    for arch in arm64 x86_64; do
        if ! nm -gU -arch "$arch" "$OUT" | grep -q "_${sym}\$"; then
            echo "missing export $sym ($arch)" >&2
            missing=1
        fi
    done
done
codesign --verify --verbose=1 "$OUT"
exit "$missing"
