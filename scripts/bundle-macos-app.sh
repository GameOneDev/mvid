#!/usr/bin/env bash
# Assemble dist/mvid.app (the mvid-app companion) from a built mvid-app binary,
# sign it, and optionally notarize it. Also writes dist/mvid-<version>-macos.zip
# (<version> = the full workspace version, including any -rc.N suffix).
#
# Usage: scripts/bundle-macos-app.sh [--binary PATH] [--build [--host-only]]
#   --binary PATH  use this (ideally universal) mvid-app executable
#   --build        cargo build -p mvid-app --release for aarch64-apple-darwin
#                  and x86_64-apple-darwin and lipo them together
#   --host-only    with --build: only build for this Mac's architecture
#                  (each target downloads its own ~200 MB libwebrtc, unless
#                  LK_CUSTOM_WEBRTC is set or an extracted one is found:
#                  scripts/fetch-libwebrtc.sh's cache, or an earlier build's
#                  download in the cargo target dir, e.g. from a debug build)
#   Without --binary/--build, an existing release build in the cargo target
#   dir is used: both Apple targets if present (lipo), else
#   target/release/mvid-app.
#   Always ship a release build: a debug mvid-app uses many times the CPU
#   while showing video.
#
# Environment:
#   MVID_BUNDLE_ID       CFBundleIdentifier (default io.github.gameonedev.mvid)
#   MVID_BUILD_NUMBER    CFBundleVersion (default: the version)
#   MVID_SIGN_IDENTITY   e.g. "Developer ID Application: Name (TEAMID)".
#                        Unset = ad-hoc signature (runs locally only; TCC
#                        permissions are re-requested after every rebuild).
#   Notarization (only with MVID_SIGN_IDENTITY), one of:
#     MVID_NOTARY_PROFILE                      notarytool keychain profile
#     MVID_NOTARY_KEY + MVID_NOTARY_KEY_ID + MVID_NOTARY_ISSUER
#                                              App Store Connect API key (.p8)
#     MVID_NOTARY_APPLE_ID + MVID_NOTARY_TEAM_ID + MVID_NOTARY_PASSWORD
#                                              Apple ID + app-specific password
#   MACOSX_DEPLOYMENT_TARGET  default 12.3 (ScreenCaptureKit)
#   MVID_STRICT_NOTICES  1 = fail if a notice (libwebrtc LICENSE.md, crate report) is missing
set -euo pipefail

# shellcheck source=scripts/lib.sh
. "$(dirname "$0")/lib.sh"

[ "$(host_os)" = macos ] || die "this script only runs on macOS"
need codesign
need plutil
need ditto

binary=""
do_build=0
host_only=0
while [ $# -gt 0 ]; do
    case "$1" in
        --binary)
            [ $# -ge 2 ] || die "--binary needs a value"
            binary="$2"
            shift
            ;;
        --build) do_build=1 ;;
        --host-only) host_only=1 ;;
        -h | --help)
            sed -n '2,34p' "$0"
            exit 0
            ;;
        *) die "unknown argument: $1" ;;
    esac
    shift
done

export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-12.3}"
tdir="$(cargo_target_dir)"
raw_version="$(workspace_version)"
# Info.plist wants dotted integers; file names keep the full version.
version="$(numeric_version "$raw_version")"
bundle_id="${MVID_BUNDLE_ID:-io.github.gameonedev.mvid}"
build_number="${MVID_BUILD_NUMBER:-$version}"
dist="$MVID_ROOT/dist"
pkg="$MVID_ROOT/packaging/macos"

# Work on the local (APFS) temp volume: codesign refuses bundles that carry
# AppleDouble/xattr "detritus", which exFAT volumes produce.
work="$(mktemp -d "${TMPDIR:-/tmp}/mvid-app.XXXXXX")"
trap 'rm -rf "$work"' EXIT

if [ "$do_build" = 1 ]; then
    need cargo
    targets=(aarch64-apple-darwin x86_64-apple-darwin)
    if [ "$host_only" = 1 ]; then
        case "$(host_arch)" in
            arm64) targets=(aarch64-apple-darwin) ;;
            x64) targets=(x86_64-apple-darwin) ;;
        esac
    fi
    slices=()
    found_webrtc=""
    for t in "${targets[@]}"; do
        webrtc_env=()
        if [ -z "${LK_CUSTOM_WEBRTC:-}" ] && lk="$(lk_triple_for "$t")" &&
            d="$(find_libwebrtc_dir "$lk")"; then
            log "reusing the libwebrtc in $d for $t (LK_CUSTOM_WEBRTC)"
            webrtc_env=("LK_CUSTOM_WEBRTC=$d")
            found_webrtc="$d"
        fi
        log "cargo build -p mvid-app --release --target $t"
        (cd "$MVID_ROOT" && env ${webrtc_env[@]+"${webrtc_env[@]}"} \
            cargo build --locked -p mvid-app --release --target "$t")
        slices+=("$tdir/$t/release/mvid-app")
    done
    # The libwebrtc notices staged below come from the same place.
    if [ -z "${LK_CUSTOM_WEBRTC:-}" ] && [ -n "$found_webrtc" ]; then
        export LK_CUSTOM_WEBRTC="$found_webrtc"
    fi
    binary="$work/mvid-app"
    lipo -create "${slices[@]}" -output "$binary"
elif [ -z "$binary" ]; then
    a="$tdir/aarch64-apple-darwin/release/mvid-app"
    x="$tdir/x86_64-apple-darwin/release/mvid-app"
    if [ -f "$a" ] && [ -f "$x" ]; then
        binary="$work/mvid-app"
        lipo -create "$a" "$x" -output "$binary"
    elif [ -f "$tdir/release/mvid-app" ]; then
        binary="$tdir/release/mvid-app"
        warn "using single-architecture $binary (pass --build for a universal app)"
    else
        die "no mvid-app binary found; pass --binary PATH or --build"
    fi
fi
[ -f "$binary" ] || die "binary not found: $binary"
case "$binary" in
    */debug/*) warn "$binary looks like a debug build: it uses many times the CPU of a release build while showing video; ship a release build (--build)" ;;
esac
log "binary architectures: $(lipo -archs "$binary")"

app="$work/mvid.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$binary" "$app/Contents/MacOS/mvid-app"
chmod 755 "$app/Contents/MacOS/mvid-app"
printf 'APPL????' >"$app/Contents/PkgInfo"

sed -e "s/@VERSION@/$version/g" \
    -e "s/@BUILD@/$build_number/g" \
    -e "s/@BUNDLE_ID@/$bundle_id/g" \
    "$pkg/Info.plist.in" >"$app/Contents/Info.plist"
plutil -lint "$app/Contents/Info.plist" >/dev/null || die "rendered Info.plist is invalid"
# Core Audio process taps (screen-share audio) need this privacy string; without
# it macOS refuses system audio recording without asking.
for key in NSCameraUsageDescription NSScreenCaptureUsageDescription NSAudioCaptureUsageDescription; do
    plutil -extract "$key" raw "$app/Contents/Info.plist" >/dev/null 2>&1 ||
        die "rendered Info.plist lacks $key"
done

if [ -f "$pkg/mvid.icns" ]; then
    cp "$pkg/mvid.icns" "$app/Contents/Resources/mvid.icns"
else
    warn "packaging/macos/mvid.icns not found; the app gets a generic icon"
fi
# LICENSE, THIRD_PARTY_NOTICES.md and the libwebrtc notices
# (MVID_STRICT_NOTICES=1 makes a missing libwebrtc LICENSE.md fatal).
notice_args=(--app)
[ "${MVID_STRICT_NOTICES:-0}" = 1 ] && notice_args+=(--strict)
bash "$MVID_ROOT/scripts/stage-notices.sh" "${notice_args[@]}" "$app/Contents/Resources"
# Drop anything that would upset codesign.
find "$app" -name '._*' -delete
xattr -cr "$app" 2>/dev/null || true

entitlements="$pkg/entitlements.plist"
if [ -n "${MVID_SIGN_IDENTITY:-}" ]; then
    log "signing with '$MVID_SIGN_IDENTITY' (hardened runtime)"
    codesign --force --timestamp --options runtime \
        --entitlements "$entitlements" \
        --sign "$MVID_SIGN_IDENTITY" "$app"
else
    log "ad-hoc signing (set MVID_SIGN_IDENTITY for distribution)"
    codesign --force --options runtime \
        --entitlements "$entitlements" \
        --sign - "$app"
fi
codesign --verify --strict --verbose=2 "$app"

zip_name="mvid-$raw_version-macos.zip"
ditto -c -k --keepParent "$app" "$work/$zip_name"

notary_args=()
if [ -n "${MVID_NOTARY_PROFILE:-}" ]; then
    notary_args=(--keychain-profile "$MVID_NOTARY_PROFILE")
elif [ -n "${MVID_NOTARY_KEY:-}" ] && [ -n "${MVID_NOTARY_KEY_ID:-}" ] && [ -n "${MVID_NOTARY_ISSUER:-}" ]; then
    notary_args=(--key "$MVID_NOTARY_KEY" --key-id "$MVID_NOTARY_KEY_ID" --issuer "$MVID_NOTARY_ISSUER")
elif [ -n "${MVID_NOTARY_APPLE_ID:-}" ] && [ -n "${MVID_NOTARY_TEAM_ID:-}" ] && [ -n "${MVID_NOTARY_PASSWORD:-}" ]; then
    notary_args=(--apple-id "$MVID_NOTARY_APPLE_ID" --team-id "$MVID_NOTARY_TEAM_ID" --password "$MVID_NOTARY_PASSWORD")
fi

if [ "${#notary_args[@]}" -gt 0 ]; then
    if [ -z "${MVID_SIGN_IDENTITY:-}" ]; then
        warn "notarization credentials set but MVID_SIGN_IDENTITY is not; skipping notarization"
    else
        log "submitting to Apple notary service (this can take minutes)"
        xcrun notarytool submit "$work/$zip_name" --wait "${notary_args[@]}"
        xcrun stapler staple "$app"
        xcrun stapler validate "$app"
        rm -f "$work/$zip_name"
        ditto -c -k --keepParent "$app" "$work/$zip_name"
    fi
fi

if [ -n "${MVID_SIGN_IDENTITY:-}" ]; then
    spctl --assess --type execute --verbose=2 "$app" || warn "Gatekeeper assessment failed (expected before notarization)"
fi

mkdir -p "$dist"
rm -rf "${dist:?}/mvid.app" "${dist:?}/${zip_name:?}"
# --norsrc/--noextattr: keep the signed bundle free of xattrs on exFAT.
ditto --norsrc --noextattr --noqtn "$app" "$dist/mvid.app"
cp "$work/$zip_name" "$dist/$zip_name"
find "$dist/mvid.app" -name '._*' -delete 2>/dev/null || true

log "wrote dist/mvid.app and dist/$zip_name (bundle id $bundle_id, version $version)"
