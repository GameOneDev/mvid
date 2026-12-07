#!/usr/bin/env bash
# Build the Swimble video engine (crate mvid-engine-swimble, a cdylib that
# links libwebrtc) and copy it to the layout scripts/package-plugin.sh expects:
#
#   dist/plugin/macos-universal/libmvid_engine.dylib   (lipo of arm64 + x86_64,
#                                                       strip -x, signed)
#   dist/plugin/macos-universal/LICENSE-libwebrtc.md   (of the libwebrtc linked)
#
# Only macOS builds are packaged (Swimble is a Mac app). On Linux the script
# builds dist/engine/linux-<arch>/libmvid_engine.so for tests and size
# measurements; package-plugin.sh never picks that up.
#
# The engine is built on its own (cargo build -p mvid-engine-swimble), never
# as part of a workspace build: there, feature unification would turn on
# mvid-app's `gui`/`updater` features and link egui/wgpu/reqwest into it.
#
# libwebrtc: each target needs its prebuilt libwebrtc (115-280 MB zipped).
# The script uses LK_CUSTOM_WEBRTC when it is set (single-target builds only),
# else an already extracted copy (scripts/fetch-libwebrtc.sh's cache, or an
# earlier build's download in the cargo target dir), else it runs
# scripts/fetch-libwebrtc.sh, which downloads the zip once into
# ~/.cache/mvid/libwebrtc (MVID_WEBRTC_CACHE) and reuses it afterwards.
#
# Usage: scripts/build-engine.sh [--debug] [--host-only] [--target TRIPLE]
#   --debug          build the debug profile instead of release (much slower
#                    video; never ship it)
#   --host-only      macOS: only build this Mac's architecture (no universal
#                    binary; for local testing, package-plugin.sh warns)
#   --target TRIPLE  Linux: cross-compile for TRIPLE (output dir is derived
#                    from it)
#
# Environment:
#   CARGO_TARGET_DIR          honoured
#   LK_CUSTOM_WEBRTC          prebuilt libwebrtc to link (one target only)
#   MVID_WEBRTC_CACHE         libwebrtc zip cache (scripts/fetch-libwebrtc.sh)
#   MACOSX_DEPLOYMENT_TARGET  default 12.3 (ScreenCaptureKit, as the app)
#   MVID_SIGN_IDENTITY        macOS: "Developer ID Application: ..." to sign
#                             the dylib (hardened runtime + timestamp);
#                             unset = ad-hoc signature. Sign before packaging:
#                             package-plugin.sh hashes the file as it is.
#   MVID_ENGINE_NO_STRIP      1 = keep local symbols (debugging)
set -euo pipefail

# shellcheck source=scripts/lib.sh
. "$(dirname "$0")/lib.sh"

profile=release
host_only=0
target=""
while [ $# -gt 0 ]; do
    case "$1" in
        --debug) profile=debug ;;
        --host-only) host_only=1 ;;
        --target)
            [ $# -ge 2 ] || die "--target needs a value"
            target="$2"
            shift
            ;;
        -h | --help)
            sed -n '2,41p' "$0"
            exit 0
            ;;
        *) die "unknown argument: $1" ;;
    esac
    shift
done

need cargo
cargo_profile_args=()
[ "$profile" = release ] && cargo_profile_args=(--release)
tdir="$(cargo_target_dir)"
os="$(host_os)"

# webrtc_dir_for <rust triple>: print the libwebrtc to use as LK_CUSTOM_WEBRTC.
webrtc_dir_for() {
    local lk d
    lk="$(lk_triple_for "$1")" || die "no prebuilt libwebrtc for $1"
    if d="$(find_libwebrtc_dir "$lk")"; then
        printf '%s\n' "$d"
        return 0
    fi
    # Download once into the cache (stdout: the extracted directory). Do not
    # let it export LK_CUSTOM_WEBRTC to later CI steps: this script picks one
    # per target.
    GITHUB_ENV='' bash "$MVID_ROOT/scripts/fetch-libwebrtc.sh" --target "$1"
}

# build_one <rust triple|""> : cargo build of the engine alone; prints the
# path of the built library.
build_one() {
    local t="$1" lib_name webrtc out_dir
    case "$os" in
        macos) lib_name=libmvid_engine.dylib ;;
        windows) die "the Swimble engine is not built for Windows" ;;
        *) lib_name=libmvid_engine.so ;;
    esac
    if [ -n "${LK_CUSTOM_WEBRTC:-}" ]; then
        webrtc="$LK_CUSTOM_WEBRTC"
    else
        webrtc="$(webrtc_dir_for "${t:-$(rustc -vV | awk '/^host:/ { print $2 }')}")"
    fi
    [ -f "$webrtc/LICENSE.md" ] || die "no LICENSE.md in libwebrtc dir $webrtc"
    local target_args=()
    if [ -n "$t" ]; then
        target_args=(--target "$t")
        out_dir="$tdir/$t/$profile"
    else
        out_dir="$tdir/$profile"
    fi
    log "cargo build -p mvid-engine-swimble ${t:+--target $t }($profile, libwebrtc: $webrtc)"
    (cd "$MVID_ROOT" && LK_CUSTOM_WEBRTC="$webrtc" \
        cargo build --locked -p mvid-engine-swimble \
        ${cargo_profile_args[@]+"${cargo_profile_args[@]}"} ${target_args[@]+"${target_args[@]}"} >&2)
    [ -f "$out_dir/$lib_name" ] || die "cargo did not produce $out_dir/$lib_name"
    # Remember which libwebrtc was linked (its license ships with the engine).
    printf '%s\n' "$webrtc" >"$out_dir/.mvid-engine-libwebrtc"
    printf '%s\n' "$out_dir/$lib_name"
}

# The engine must be built alone: in a workspace build mvid-app's GUI comes
# along. Run on the unstripped library (Rust symbols are local).
# No `nm | grep -q`: under pipefail grep's early exit kills nm with SIGPIPE
# and the pipeline's status 141 would read as "no match". grep -c reads all
# of its input.
check_no_gui() {
    local hits
    # Demangled crate paths only: a bare substring also matches unrelated
    # symbols (rustls' `deframer` contains "eframe").
    hits="$(nm -C "$1" 2>/dev/null | grep -cE '(^|[^A-Za-z0-9_])(eframe|egui_wgpu|winit)::' || true)"
    if [ "${hits:-0}" -ne 0 ]; then
        die "$1 contains eframe/egui/winit code: build the engine alone (cargo build -p mvid-engine-swimble), not with the workspace"
    fi
}

# Fail early when the result does not export the engine ABI or links a
# dynamic libwebrtc.
check_engine() {
    local lib="$1"
    case "$os" in
        macos)
            if otool -L "$lib" | grep -qi 'webrtc'; then
                die "$lib links a dynamic libwebrtc (it must be linked statically)"
            fi
            ;;
        *)
            if command -v readelf >/dev/null 2>&1 && readelf -d "$lib" | grep -i 'NEEDED' | grep -qi 'webrtc'; then
                die "$lib links a dynamic libwebrtc (it must be linked statically)"
            fi
            ;;
    esac
    local nm_args=(-D --defined-only)
    [ "$os" = macos ] && nm_args=(-gU)
    local syms
    syms="$(nm "${nm_args[@]}" "$lib" 2>/dev/null | awk '{ print $NF }' | sed 's/^_//' | sort -u)"
    for s in mvid_engine_abi mvid_engine_start mvid_engine_on_host_event mvid_engine_stop; do
        grep -qx "$s" <<<"$syms" || die "$lib does not export $s"
    done
}

copy_license() {
    # $1 = the built library, $2 = destination dir
    local lic_dir
    lic_dir="$(cat "$(dirname "$1")/.mvid-engine-libwebrtc")"
    cp "$lic_dir/LICENSE.md" "$2/LICENSE-libwebrtc.md"
}

case "$os" in
    macos)
        [ -z "$target" ] || die "--target is not supported on macOS (builds universal, or --host-only)"
        need lipo
        need codesign
        export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-12.3}"
        targets=(aarch64-apple-darwin x86_64-apple-darwin)
        if [ "$host_only" = 1 ]; then
            case "$(host_arch)" in
                arm64) targets=(aarch64-apple-darwin) ;;
                x64) targets=(x86_64-apple-darwin) ;;
            esac
        fi
        if [ -n "${LK_CUSTOM_WEBRTC:-}" ] && [ "${#targets[@]}" -gt 1 ]; then
            die "LK_CUSTOM_WEBRTC names one libwebrtc but two targets are built; unset it (the script finds one per target) or pass --host-only"
        fi
        slices=()
        for t in "${targets[@]}"; do
            if command -v rustup >/dev/null 2>&1 && ! rustup target list --installed | grep -qx "$t"; then
                die "Rust target $t is not installed; run: rustup target add $t"
            fi
            slices+=("$(build_one "$t")")
            check_no_gui "${slices[${#slices[@]} - 1]}"
        done
        out="$MVID_ROOT/dist/plugin/macos-universal"
        mkdir -p "$out"
        lib="$out/libmvid_engine.dylib"
        rm -f "$lib"
        lipo -create "${slices[@]}" -output "$lib"
        lipo -info "$lib" >&2
        if [ "${MVID_ENGINE_NO_STRIP:-0}" != 1 ]; then
            # Local symbols only; the exported mvid_engine_* entry points stay.
            strip -x "$lib"
        fi
        check_engine "$lib"
        copy_license "${slices[0]}" "$out"
        if [ -n "${MVID_SIGN_IDENTITY:-}" ]; then
            log "signing engine with '$MVID_SIGN_IDENTITY'"
            codesign --force --timestamp --options runtime \
                --sign "$MVID_SIGN_IDENTITY" "$lib"
        else
            log "ad-hoc signing engine (set MVID_SIGN_IDENTITY for a real signature)"
            codesign --force --sign - "$lib"
        fi
        codesign --verify --strict --verbose=2 "$lib"
        ;;
    linux)
        [ "$host_only" = 0 ] || warn "--host-only only matters on macOS"
        if [ -n "$target" ]; then
            case "$target" in
                x86_64-*) arch=x64 ;;
                aarch64-*) arch=arm64 ;;
                *) die "unsupported Linux target: $target" ;;
            esac
        else
            arch="$(host_arch)"
        fi
        built="$(build_one "$target")"
        check_no_gui "$built"
        out="$MVID_ROOT/dist/engine/linux-$arch"
        mkdir -p "$out"
        lib="$out/libmvid_engine.so"
        cp "$built" "$lib"
        if [ "${MVID_ENGINE_NO_STRIP:-0}" != 1 ]; then
            strip -x "$lib"
        fi
        check_engine "$lib"
        copy_license "$built" "$out"
        ;;
    *) die "the Swimble engine is only built on macOS (and on Linux for tests)" ;;
esac

size="$(wc -c <"$lib" | tr -d ' ')"
log "engine ready: ${lib#"$MVID_ROOT"/} ($((size / 1024 / 1024)) MiB, $size bytes)"
