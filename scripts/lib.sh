#!/usr/bin/env bash
# Shared helpers for the mvid scripts. Source it, do not execute it:
#   # shellcheck source=scripts/lib.sh
#   . "$(dirname "$0")/lib.sh"

# Repository root (parent of scripts/).
MVID_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
export MVID_ROOT

# Never let macOS tar/cp/zip add AppleDouble "._*" files (the repo may live on
# an exFAT volume where every xattr turns into one).
export COPYFILE_DISABLE=1

log() { printf '==> %s\n' "$*" >&2; }
warn() { printf 'warning: %s\n' "$*" >&2; }
die() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

# Print the version from [workspace.package] in the root Cargo.toml.
workspace_version() {
    local v
    v="$(awk '
        /^\[workspace\.package\]/ { in_ws = 1; next }
        /^\[/                     { in_ws = 0 }
        in_ws && /^[[:space:]]*version[[:space:]]*=/ {
            gsub(/.*=[[:space:]]*"/, ""); gsub(/".*/, ""); print; exit
        }' "$MVID_ROOT/Cargo.toml")"
    [ -n "$v" ] || die "could not read [workspace.package] version from $MVID_ROOT/Cargo.toml"
    printf '%s\n' "$v"
}

# Strip any pre-release/build suffix: Mumble's manifest wants X.Y.Z and the
# macOS CFBundleShortVersionString wants dotted integers.
numeric_version() {
    local v="${1%%[-+]*}"
    [[ "$v" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "version '$1' is not of the form X.Y.Z"
    printf '%s\n' "$v"
}

# Cargo's target directory (honours CARGO_TARGET_DIR).
cargo_target_dir() {
    printf '%s\n' "${CARGO_TARGET_DIR:-$MVID_ROOT/target}"
}

# Host OS in Mumble's vocabulary: macos | linux | windows.
host_os() {
    case "$(uname -s)" in
        Darwin) echo macos ;;
        Linux) echo linux ;;
        MINGW* | MSYS* | CYGWIN* | Windows_NT) echo windows ;;
        *) die "unsupported host OS: $(uname -s)" ;;
    esac
}

# Host CPU in Mumble's vocabulary: x64 | arm64.
host_arch() {
    case "$(uname -m)" in
        x86_64 | amd64 | AMD64) echo x64 ;;
        arm64 | aarch64) echo arm64 ;;
        *) die "unsupported host CPU: $(uname -m)" ;;
    esac
}

need() {
    command -v "$1" >/dev/null 2>&1 || die "'$1' is required but was not found in PATH"
}

# Ask a yes/no question on the terminal; default is "no".
confirm() {
    local reply
    printf '%s [y/N] ' "$1" >&2
    if ! read -r reply </dev/tty; then
        return 1
    fi
    case "$reply" in
        y | Y | yes | YES | Yes) return 0 ;;
        *) return 1 ;;
    esac
}

# Print the LICENSE.md of the prebuilt libwebrtc that webrtc-sys linked into
# mvid-app (third-party notices that must ship with every app binary). Looks
# at LK_CUSTOM_WEBRTC first, then at webrtc-sys' download location inside the
# cargo target dir (<target>/[<triple>/]<profile>/build/scratch-*/out/ or,
# with Cargo's newer build-dir layout, .../build/scratch/*/out/, then
# livekit_webrtc/livekit/<triple>-<tag>/<triple>/LICENSE.md). Prints nothing
# and returns 1 when none is found.
libwebrtc_license_file() {
    local tdir f
    if [ -n "${LK_CUSTOM_WEBRTC:-}" ] && [ -f "$LK_CUSTOM_WEBRTC/LICENSE.md" ]; then
        printf '%s\n' "$LK_CUSTOM_WEBRTC/LICENSE.md"
        return 0
    fi
    tdir="$(cargo_target_dir)"
    for f in "$tdir"/*/build/scratch-*/out/livekit_webrtc/livekit/*/*/LICENSE.md \
        "$tdir"/*/*/build/scratch-*/out/livekit_webrtc/livekit/*/*/LICENSE.md \
        "$tdir"/*/build/scratch/*/out/livekit_webrtc/livekit/*/*/LICENSE.md \
        "$tdir"/*/*/build/scratch/*/out/livekit_webrtc/livekit/*/*/LICENSE.md; do
        if [ -f "$f" ]; then
            printf '%s\n' "$f"
            return 0
        fi
    done
    return 1
}

# LiveKit's name for the libwebrtc build of a Rust target triple
# (e.g. aarch64-apple-darwin -> mac-arm64-release).
lk_triple_for() {
    local os arch
    case "$1" in
        *-apple-darwin) os=mac ;;
        *-windows-*) os=win ;;
        *-linux-*) os=linux ;;
        *) return 1 ;;
    esac
    case "$1" in
        x86_64-*) arch=x64 ;;
        aarch64-*) arch=arm64 ;;
        *) return 1 ;;
    esac
    printf '%s-%s-release\n' "$os" "$arch"
}

# Print the libwebrtc version (WEBRTC_TAG, e.g. webrtc-a545de4) that the
# webrtc-sys-build pinned in Cargo.lock expects, read from its sources in the
# cargo registry (nothing is fetched). Returns 1 when they are not there.
expected_webrtc_tag() {
    local ver f tag
    ver="$(awk '
        $0 == "name = \"webrtc-sys-build\"" { found = 1; next }
        found && /^version = / { gsub(/version = |"/, ""); print; exit }' "$MVID_ROOT/Cargo.lock")"
    [ -n "$ver" ] || return 1
    for f in "${CARGO_HOME:-$HOME/.cargo}"/registry/src/*/"webrtc-sys-build-$ver"/src/lib.rs; do
        [ -f "$f" ] || continue
        tag="$(sed -n 's/^pub const WEBRTC_TAG: &str = "\(.*\)";.*/\1/p' "$f" | head -n1)"
        [ -n "$tag" ] && { printf '%s\n' "$tag"; return 0; }
    done
    return 1
}

# Print an already extracted libwebrtc for LiveKit triple $1 (see
# lk_triple_for), usable as LK_CUSTOM_WEBRTC, so a build in another profile
# (release after debug) or target dir does not download it again. Looks in
# scripts/fetch-libwebrtc.sh's cache, then where webrtc-sys extracted it in
# the cargo target dir. Only the version webrtc-sys expects
# (expected_webrtc_tag) is accepted, so a stale extraction left by an older
# webrtc-sys is never linked. Returns 1 when there is none (or the expected
# version cannot be determined).
find_libwebrtc_dir() {
    local tdir d tag
    tag="$(expected_webrtc_tag)" || return 1
    tdir="$(cargo_target_dir)"
    for d in "${MVID_WEBRTC_CACHE:-$HOME/.cache/mvid/libwebrtc}/$tag/$1" \
        "$tdir"/*/build/scratch-*/out/livekit_webrtc/livekit/"$1-$tag/$1" \
        "$tdir"/*/*/build/scratch-*/out/livekit_webrtc/livekit/"$1-$tag/$1" \
        "$tdir"/*/build/scratch/*/out/livekit_webrtc/livekit/"$1-$tag/$1" \
        "$tdir"/*/*/build/scratch/*/out/livekit_webrtc/livekit/"$1-$tag/$1"; do
        if [ -d "$d/lib" ] && [ -d "$d/include" ] && [ -f "$d/LICENSE.md" ]; then
            printf '%s\n' "$d"
            return 0
        fi
    done
    return 1
}
