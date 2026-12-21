#!/usr/bin/env bash
# Release gates for the Mumble plugin library (what stock Mumble loads):
#
#   1. exports: only the Mumble plugin API (mumble_*) and the Swimble
#      Extension ABI entry points (swimble_plugin_*), and the mandatory ones
#      are all there;
#   2. no libwebrtc: no webrtc/livekit library linked (otool -L / readelf),
#      and no webrtc/livekit symbols inside (nm);
#   3. a size budget, so media code cannot creep into the plugin unnoticed;
#   4. macOS: no static initialisers (__mod_init_func / __init_offsets are
#      absent or empty): loading the library, as Mumble and Swimble do for
#      validation, must not run plugin code. Linux: the .init_array entry
#      count is printed (the toolchain's own entries live there).
#
# The library is the one Mumble loads, so this also guards the "plugin stays
# small and libwebrtc-free" rule for Swimble mode (the engine is a separate
# library, see scripts/build-engine.sh).
#
# Usage: scripts/check-plugin-binary.sh [LIBRARY]
#   LIBRARY  default: dist/plugin/<this platform>/<plugin library>
#
# Environment:
#   MVID_PLUGIN_BUDGET_MIB  size budget in MiB (default: 12 for the macOS
#                           universal dylib, 6 otherwise). Measured: Linux
#                           x86_64 release 4.2 MiB (docs/ARCHITECTURE.md).
set -euo pipefail

# shellcheck source=scripts/lib.sh
. "$(dirname "$0")/lib.sh"

case "${1:-}" in
    -h | --help)
        sed -n '2,25p' "$0"
        exit 0
        ;;
esac

os="$(host_os)"
lib="${1:-}"
if [ -z "$lib" ]; then
    case "$os" in
        macos) lib="$MVID_ROOT/dist/plugin/macos-universal/libmvid_plugin.dylib" ;;
        linux) lib="$MVID_ROOT/dist/plugin/linux-$(host_arch)/libmvid_plugin.so" ;;
        windows) die "check-plugin-binary.sh does not check Windows DLLs" ;;
    esac
fi
[ -f "$lib" ] || die "plugin library not found: $lib (run scripts/build-plugin.sh)"
need nm

fail=0
bad() {
    printf '::error::%s\n' "$*" >&2
    fail=1
}

# --- 1. exports -------------------------------------------------------------
case "$os" in
    macos) exports="$(nm -gU "$lib" | awk 'NF >= 3 && length($2) == 1 { print $3 }' | sed 's/^_//' | sort -u)" ;;
    *) exports="$(nm -D --defined-only "$lib" | awk 'NF >= 3 && length($2) == 1 { print $3 }' | sed 's/@.*//' | sort -u)" ;;
esac
extra="$(printf '%s\n' "$exports" | grep -vE '^(mumble_|swimble_plugin_)' | grep -v '^$' || true)"
if [ -n "$extra" ]; then
    bad "plugin exports symbols outside mumble_*/swimble_plugin_*:"
    printf '%s\n' "$extra" | sed 's/^/    /' >&2
fi
for s in mumble_init mumble_shutdown mumble_getName mumble_getAPIVersion \
    mumble_registerAPIFunctions mumble_releaseResource \
    swimble_plugin_abi_version swimble_plugin_attach; do
    printf '%s\n' "$exports" | grep -qx "$s" || bad "plugin does not export $s"
done
log "exports: $(printf '%s\n' "$exports" | grep -c .) symbols"

# --- 2. no libwebrtc ----------------------------------------------------------
case "$os" in
    macos) linked="$(otool -L "$lib" | tail -n +2)" ;;
    *) linked="$(readelf -d "$lib" | awk '/NEEDED/ { print $NF }')" ;;
esac
if printf '%s\n' "$linked" | grep -qiE 'webrtc|livekit'; then
    bad "plugin links libwebrtc/livekit:"
    printf '%s\n' "$linked" | sed 's/^/    /' >&2
fi
# Symbol table (local symbols included; the plugin is not stripped): the
# webrtc/cricket C++ namespaces, libwebrtc's Objective-C classes, and the Rust
# crates that wrap it (webrtc-sys, libwebrtc, livekit, their cxx bridge). Not
# a bare "webrtc", which the plugin's own engine loader uses in names.
# shellcheck disable=SC2016 # a literal $ in the pattern
hits="$(nm -a "$lib" 2>/dev/null | grep -cE '_ZN6webrtc|_ZN7cricket|RTCPeerConnection|OBJC_CLASS_\$_RTC|webrtc_sys|libwebrtc|livekit|cxxbridge1' || true)"
if [ "${hits:-0}" -gt 0 ]; then
    bad "plugin contains $hits webrtc/livekit symbols (media code must stay out of the plugin)"
fi
log "linked libraries: $(printf '%s\n' "$linked" | awk '{ print $1 }' | xargs) (no webrtc)"

# --- 3. size budget -----------------------------------------------------------
if [ "$os" = macos ]; then
    default_budget=12
else
    default_budget=6
fi
budget_mib="${MVID_PLUGIN_BUDGET_MIB:-$default_budget}"
size="$(wc -c <"$lib" | tr -d ' ')"
if [ "$size" -gt $((budget_mib * 1024 * 1024)) ]; then
    bad "plugin is $size bytes, over the ${budget_mib} MiB budget (MVID_PLUGIN_BUDGET_MIB)"
fi
log "size: $size bytes ($((size / 1024)) KiB; budget ${budget_mib} MiB)"

# --- 4. static initialisers ---------------------------------------------------
if [ "$os" = macos ]; then
    archs="$(lipo -archs "$lib" 2>/dev/null || echo "")"
    [ -n "$archs" ] || archs="$(uname -m)"
    for a in $archs; do
        # Sections that hold initialisers: classic __mod_init_func and, with
        # chained fixups (Xcode 14+ ld), __TEXT,__init_offsets.
        sects="$(otool -arch "$a" -l "$lib" | awk '
            $1 == "sectname" { name = $2 }
            $1 == "size" && (name == "__mod_init_func" || name == "__init_offsets") &&
                $2 !~ /^0x0+$/ { print name " " $2 }')"
        if [ -n "$sects" ]; then
            bad "plugin ($a) has static initialisers: $sects"
        fi
    done
    log "static initialisers: none ($archs)"
else
    init="$(readelf -S --wide "$lib" | awk '$2 == ".init_array" { print $6 }' | head -n1)"
    if [ -n "$init" ]; then
        log ".init_array: $((16#$init / 8)) entries (toolchain/std)"
    else
        log ".init_array: none"
    fi
fi

[ "$fail" = 0 ] || die "plugin binary checks failed for $lib"
log "plugin binary checks passed: ${lib#"$MVID_ROOT"/}"
