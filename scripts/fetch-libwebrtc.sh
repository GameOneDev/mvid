#!/usr/bin/env bash
# Download (once) and extract the prebuilt libwebrtc that webrtc-sys (LiveKit)
# links into mvid-app, so builds can use it through LK_CUSTOM_WEBRTC instead
# of downloading it again into every fresh cargo target directory.
#
# webrtc-sys normally downloads the archive itself, into the OUT_DIR of the
# `scratch` crate (<target>/[<triple>/]<profile>/build/scratch[-/]*/out/
# livekit_webrtc/). That location is wiped whenever `scratch` is rebuilt
# (new toolchain, cleaned target dir, CI cache miss). This script keeps the
# zip in a cache directory of its own and extracts it wherever you like.
#
# Usage: scripts/fetch-libwebrtc.sh [--target TRIPLE] [--dest DIR]
#   --target TRIPLE  Rust target triple (default: the host's)
#   --dest DIR       where to extract (default: $MVID_WEBRTC_CACHE/<tag>)
#
# Prints the directory to use as LK_CUSTOM_WEBRTC on stdout. In GitHub
# Actions it also appends LK_CUSTOM_WEBRTC=<dir> to $GITHUB_ENV.
#
# Environment:
#   MVID_WEBRTC_CACHE  zip cache (default: ~/.cache/mvid/libwebrtc)
#   CARGO_HOME         honoured when looking for the webrtc-sys-build sources
#
# The libwebrtc version (WEBRTC_TAG) is read from the webrtc-sys-build crate
# that Cargo.lock pins, so it always matches what cargo would download.
set -euo pipefail

# shellcheck source=scripts/lib.sh
. "$(dirname "$0")/lib.sh"

target=""
dest=""
while [ $# -gt 0 ]; do
    case "$1" in
        --target)
            [ $# -ge 2 ] || die "--target needs a value"
            target="$2"
            shift
            ;;
        --dest)
            [ $# -ge 2 ] || die "--dest needs a value"
            dest="$2"
            shift
            ;;
        -h | --help)
            sed -n '2,24p' "$0"
            exit 0
            ;;
        *) die "unknown argument: $1" ;;
    esac
    shift
done

need cargo
need curl

if [ -z "$target" ]; then
    target="$(rustc -vV | awk '/^host:/ { print $2 }')"
    [ -n "$target" ] || die "could not determine the host target triple"
fi

case "$target" in
    *-apple-darwin) lk_os=mac ;;
    *-windows-*) lk_os=win ;;
    *-linux-*) lk_os=linux ;;
    *) die "unsupported target: $target" ;;
esac
case "$target" in
    x86_64-*) lk_arch=x64 ;;
    aarch64-*) lk_arch=arm64 ;;
    *) die "unsupported target CPU: $target" ;;
esac
lk_triple="$lk_os-$lk_arch-release"

# Version of webrtc-sys-build pinned in Cargo.lock.
build_ver="$(awk '
    $0 == "name = \"webrtc-sys-build\"" { found = 1; next }
    found && /^version = / { gsub(/version = |"/, ""); print; exit }' "$MVID_ROOT/Cargo.lock")"
[ -n "$build_ver" ] || die "webrtc-sys-build not found in Cargo.lock"

cargo_home="${CARGO_HOME:-$HOME/.cargo}"
find_src() {
    local f
    for f in "$cargo_home"/registry/src/*/"webrtc-sys-build-$build_ver"/src/lib.rs; do
        [ -f "$f" ] && { printf '%s\n' "$f"; return 0; }
    done
    return 1
}
if ! src="$(find_src)"; then
    log "cargo fetch --locked (to read webrtc-sys-build $build_ver)"
    (cd "$MVID_ROOT" && cargo fetch --locked >&2)
    src="$(find_src)" || die "webrtc-sys-build-$build_ver sources not found under $cargo_home/registry/src"
fi
tag="$(sed -n 's/^pub const WEBRTC_TAG: &str = "\(.*\)";.*/\1/p' "$src" | head -n1)"
[ -n "$tag" ] || die "could not read WEBRTC_TAG from $src"

cache="${MVID_WEBRTC_CACHE:-$HOME/.cache/mvid/libwebrtc}"
[ -n "$dest" ] || dest="$cache/$tag"
zip="$cache/zips/$tag/webrtc-$lk_triple.zip"
out="$dest/$lk_triple"

if [ -f "$out/LICENSE.md" ] && [ -d "$out/lib" ]; then
    log "libwebrtc $tag ($lk_triple) already extracted in $out"
else
    if [ ! -s "$zip" ]; then
        url="https://github.com/livekit/rust-sdks/releases/download/$tag/webrtc-$lk_triple.zip"
        log "downloading $url"
        mkdir -p "$(dirname "$zip")"
        curl -fL --retry 3 --retry-delay 5 -o "$zip.part" "$url"
        mv "$zip.part" "$zip"
    else
        log "using cached $zip"
    fi
    rm -rf "$out"
    mkdir -p "$dest"
    if command -v unzip >/dev/null 2>&1; then
        unzip -q -o "$zip" -d "$dest"
    elif command -v python3 >/dev/null 2>&1; then
        python3 -I -m zipfile -e "$zip" "$dest"
    else
        die "need 'unzip' or 'python3' to extract $zip"
    fi
    [ -d "$out/lib" ] || die "unexpected archive layout: $out/lib missing"
fi

# Windows (Git Bash): cargo needs a native path.
if command -v cygpath >/dev/null 2>&1; then
    out="$(cygpath -w "$out")"
fi
if [ -n "${GITHUB_ENV:-}" ]; then
    printf 'LK_CUSTOM_WEBRTC=%s\n' "$out" >>"$GITHUB_ENV"
fi
printf '%s\n' "$out"
