#!/usr/bin/env bash
# Build the mvid Mumble plugin (crate mvid-plugin, a cdylib) for this host and
# copy the library to the layout scripts/package-plugin.sh expects:
#
#   dist/plugin/macos-universal/libmvid_plugin.dylib   (lipo of arm64 + x86_64)
#   dist/plugin/linux-x64/libmvid_plugin.so
#   dist/plugin/linux-arm64/libmvid_plugin.so
#   dist/plugin/windows-x64/mvid_plugin.dll
#
# On macOS both Apple targets are always built: official Mumble builds for
# macOS may be x86_64-only (running under Rosetta on Apple Silicon), so the
# plugin must be universal.
#
# Usage: scripts/build-plugin.sh [--debug] [--target <rust-triple>]
#   --debug          build the debug profile instead of release
#   --target TRIPLE  Linux/Windows only: cross-compile for TRIPLE
#                    (e.g. aarch64-unknown-linux-gnu); output dir is derived
#                    from the triple.
#
# Environment:
#   CARGO_TARGET_DIR             honoured
#   MACOSX_DEPLOYMENT_TARGET     default 10.15
#   MVID_SIGN_IDENTITY           macOS: "Developer ID Application: ..." to sign
#                                the dylib (hardened runtime + timestamp);
#                                unset = ad-hoc signature.
#   MVID_INSTALL_URL             compiled into the plugin as the download link
#                                of its "app not installed" hint (default: the
#                                project's latest GitHub release; set it to an
#                                empty string for no link).
set -euo pipefail

# shellcheck source=scripts/lib.sh
. "$(dirname "$0")/lib.sh"

profile=release
target=""
while [ $# -gt 0 ]; do
    case "$1" in
        --debug) profile=debug ;;
        --target)
            [ $# -ge 2 ] || die "--target needs a value"
            target="$2"
            shift
            ;;
        -h | --help)
            sed -n '2,29p' "$0"
            exit 0
            ;;
        *) die "unknown argument: $1" ;;
    esac
    shift
done

need cargo
# Read at compile time by crates/mvid-plugin (option_env!); cargo rebuilds the
# plugin when it changes. An explicitly empty value is kept (no link).
export MVID_INSTALL_URL="${MVID_INSTALL_URL-https://github.com/GameOneDev/mvid/releases/latest}"
cargo_profile_args=()
[ "$profile" = release ] && cargo_profile_args=(--release)

tdir="$(cargo_target_dir)"
dist="$MVID_ROOT/dist/plugin"
os="$(host_os)"

build_one() {
    # $1 = rust target triple
    log "cargo build -p mvid-plugin --target $1 (${profile})"
    (cd "$MVID_ROOT" && cargo build --locked -p mvid-plugin ${cargo_profile_args[@]+"${cargo_profile_args[@]}"} --target "$1")
}

case "$os" in
    macos)
        [ -z "$target" ] || die "--target is not supported on macOS (always builds universal)"
        need lipo
        export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-10.15}"
        for t in aarch64-apple-darwin x86_64-apple-darwin; do
            if command -v rustup >/dev/null 2>&1 && ! rustup target list --installed | grep -qx "$t"; then
                die "Rust target $t is not installed; run: rustup target add $t"
            fi
            build_one "$t"
        done
        out="$dist/macos-universal"
        mkdir -p "$out"
        lipo -create \
            "$tdir/aarch64-apple-darwin/$profile/libmvid_plugin.dylib" \
            "$tdir/x86_64-apple-darwin/$profile/libmvid_plugin.dylib" \
            -output "$out/libmvid_plugin.dylib"
        lipo -info "$out/libmvid_plugin.dylib" >&2
        if [ -n "${MVID_SIGN_IDENTITY:-}" ]; then
            log "signing dylib with '$MVID_SIGN_IDENTITY'"
            codesign --force --timestamp --options runtime \
                --sign "$MVID_SIGN_IDENTITY" "$out/libmvid_plugin.dylib"
        else
            log "ad-hoc signing dylib (set MVID_SIGN_IDENTITY for a real signature)"
            codesign --force --sign - "$out/libmvid_plugin.dylib"
        fi
        ;;
    linux)
        if [ -n "$target" ]; then
            case "$target" in
                x86_64-*) arch=x64 ;;
                aarch64-*) arch=arm64 ;;
                *) die "unsupported Linux target: $target" ;;
            esac
            build_one "$target"
            src="$tdir/$target/$profile/libmvid_plugin.so"
        else
            arch="$(host_arch)"
            log "cargo build -p mvid-plugin (${profile})"
            (cd "$MVID_ROOT" && cargo build --locked -p mvid-plugin ${cargo_profile_args[@]+"${cargo_profile_args[@]}"})
            src="$tdir/$profile/libmvid_plugin.so"
        fi
        mkdir -p "$dist/linux-$arch"
        cp "$src" "$dist/linux-$arch/libmvid_plugin.so"
        out="$dist/linux-$arch"
        ;;
    windows)
        if [ -n "$target" ]; then
            case "$target" in
                x86_64-pc-windows-*) ;;
                *) die "only x86_64 Windows targets are packaged (got $target)" ;;
            esac
            build_one "$target"
            src="$tdir/$target/$profile/mvid_plugin.dll"
        else
            log "cargo build -p mvid-plugin (${profile})"
            (cd "$MVID_ROOT" && cargo build --locked -p mvid-plugin ${cargo_profile_args[@]+"${cargo_profile_args[@]}"})
            src="$tdir/$profile/mvid_plugin.dll"
        fi
        mkdir -p "$dist/windows-x64"
        cp "$src" "$dist/windows-x64/mvid_plugin.dll"
        out="$dist/windows-x64"
        ;;
esac

log "plugin library ready in ${out#"$MVID_ROOT"/}"
