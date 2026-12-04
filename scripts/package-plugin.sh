#!/usr/bin/env bash
# Package the mvid Mumble plugin as a .mumble_plugin bundle (a plain-Deflate
# zip with manifest.xml at the top level), from whatever platform libraries
# exist under dist/plugin/:
#
#   dist/plugin/windows-x64/mvid_plugin.dll        -> windows/x64
#   dist/plugin/linux-x64/libmvid_plugin.so        -> linux/x64
#   dist/plugin/linux-arm64/libmvid_plugin.so      -> linux/arm64
#   dist/plugin/macos-universal/libmvid_plugin.dylib
#                       -> macos/arm64, macos/x86_64, macos/x64, macos/universal
#
# plus, for Swimble only (see "Swimble engine" below):
#
#   dist/plugin/macos-universal/libmvid_engine.dylib -> swimble/libmvid_engine.dylib
#
# LICENSE, THIRD_PARTY_NOTICES.md and (if generated) THIRD_PARTY_LICENSES.html
# are added next to manifest.xml (Mumble only extracts the library the
# manifest names and ignores other entries).
#
# Swimble engine: when dist/plugin/macos-universal/libmvid_engine.dylib exists
# (scripts/build-engine.sh), it is added as swimble/libmvid_engine.dylib, with
# libwebrtc's license and the webrtc-sys notice next to it, and the manifest
# gets the <swimble abi="1"> block of packaging/plugin/manifest.xml.in with
# the engine's SHA-256 filled in. Stock Mumble never extracts it. Without an
# engine the <swimble> block is left out, and the bundle is exactly the plain
# Mumble plugin bundle ("lite"; in Swimble mvid then uses the companion app).
#
# Output: dist/mvid-<version>.mumble_plugin (version from the workspace
# Cargo.toml). Users install it by double-clicking it (or Settings > Plugins >
# Install plugin in Mumble), then enable "mvid" in Settings > Plugins.
#
# Usage: scripts/package-plugin.sh [--build] [--out FILE]
#   --build     run scripts/build-plugin.sh for this host first
#   --out FILE  write the bundle to FILE instead of the default path
#
# Environment:
#   MVID_PACKAGE_ENGINE  auto (default): include the engine if it was built;
#                        1: require it (release builds); 0: never include it
#                        (lite bundle, identical to a bundle without engine)
#   MVID_STRICT_NOTICES  1 = fail if the engine's libwebrtc LICENSE.md is
#                        missing
set -euo pipefail

# shellcheck source=scripts/lib.sh
. "$(dirname "$0")/lib.sh"

do_build=0
out=""
while [ $# -gt 0 ]; do
    case "$1" in
        --build) do_build=1 ;;
        --out)
            [ $# -ge 2 ] || die "--out needs a value"
            out="$2"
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

if [ "$do_build" = 1 ]; then
    bash "$MVID_ROOT/scripts/build-plugin.sh"
fi

raw_version="$(workspace_version)"
version="$(numeric_version "$raw_version")"
[ "$version" = "$raw_version" ] || warn "manifest uses $version (Mumble needs X.Y.Z) instead of $raw_version"

src="$MVID_ROOT/dist/plugin"
template="$MVID_ROOT/packaging/plugin/manifest.xml.in"
[ -f "$template" ] || die "missing $template"
# The file name keeps the full version (e.g. 0.2.0-rc.1); only the manifest
# needs X.Y.Z.
[ -n "$out" ] || out="$MVID_ROOT/dist/mvid-$raw_version.mumble_plugin"
case "$out" in
    /*) ;;
    *) out="$PWD/$out" ;;
esac

# Stage outside the (possibly exFAT) repo so no AppleDouble files sneak in.
stage="$(mktemp -d "${TMPDIR:-/tmp}/mvid-plugin.XXXXXX")"
trap 'rm -rf "$stage"' EXIT

assets=""
count=0

# add_asset <source file> <path in bundle> <os> <arch>...
add_asset() {
    local file="$1" path="$2" os="$3"
    shift 3
    [ -f "$file" ] || return 0
    mkdir -p "$stage/$(dirname "$path")"
    cp "$file" "$stage/$path"
    local arch
    for arch in "$@"; do
        assets="${assets}    <plugin os=\"$os\" arch=\"$arch\">$path</plugin>
"
    done
    count=$((count + 1))
    log "including $os ($*): $path"
}

add_asset "$src/windows-x64/mvid_plugin.dll" "windows/x64/mvid_plugin.dll" windows x64
add_asset "$src/linux-x64/libmvid_plugin.so" "linux/x64/libmvid_plugin.so" linux x64
add_asset "$src/linux-arm64/libmvid_plugin.so" "linux/arm64/libmvid_plugin.so" linux arm64

mac="$src/macos-universal/libmvid_plugin.dylib"
if [ -f "$mac" ] && command -v lipo >/dev/null 2>&1; then
    archs="$(lipo -archs "$mac" 2>/dev/null || true)"
    case " $archs " in
        *" arm64 "*) ;;
        *) warn "$mac has no arm64 slice (lipo: $archs)" ;;
    esac
    case " $archs " in
        *" x86_64 "*) ;;
        *) warn "$mac has no x86_64 slice (lipo: $archs); x86_64 Mumble cannot load it" ;;
    esac
fi
# Mumble compares its compile-time MUMBLE_TARGET_ARCH verbatim. For macOS that
# is "arm64"/"x64" (compiler probe), "x86_64" (CMAKE_OSX_ARCHITECTURES=x86_64)
# or "universal" (several CMAKE_OSX_ARCHITECTURES). One universal dylib serves
# all of them.
add_asset "$mac" "macos/libmvid_plugin.dylib" macos arm64 x86_64 x64 universal

[ "$count" -gt 0 ] || die "no plugin libraries found under ${src#"$MVID_ROOT"/}/ (run scripts/build-plugin.sh, or pass --build)"

# sha256_of <file>: lower-case hex digest.
sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum -- "$1" | awk '{ print $1 }'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 -- "$1" | awk '{ print $1 }'
    else
        die "need 'sha256sum' or 'shasum' to hash the engine"
    fi
}

# Swimble engine (see the header). The path under swimble/ is the one the
# manifest template names and mvid-plugin's engine loader looks for.
engine="$src/macos-universal/libmvid_engine.dylib"
engine_mode="${MVID_PACKAGE_ENGINE:-auto}"
engine_sha=""
case "$engine_mode" in
    0 | no | false | off) engine_mode=0 ;;
    1 | yes | true | on)
        engine_mode=1
        [ -f "$engine" ] || die "MVID_PACKAGE_ENGINE=1 but ${engine#"$MVID_ROOT"/} does not exist (run scripts/build-engine.sh on macOS)"
        ;;
    auto | "") engine_mode=auto ;;
    *) die "MVID_PACKAGE_ENGINE must be 0, 1 or auto (got '$engine_mode')" ;;
esac
if [ "$engine_mode" != 0 ] && [ -f "$engine" ]; then
    [ -f "$mac" ] || warn "packaging the Swimble engine without a macOS plugin library; Swimble cannot use it"
    if command -v lipo >/dev/null 2>&1; then
        archs="$(lipo -archs "$engine" 2>/dev/null || true)"
        case " $archs " in
            *" arm64 "*" x86_64 "* | *" x86_64 "*" arm64 "*) ;;
            *) warn "$engine is not universal (lipo: $archs); the manifest declares arch=\"universal\"" ;;
        esac
    fi
    mkdir -p "$stage/swimble"
    cp "$engine" "$stage/swimble/libmvid_engine.dylib"
    engine_sha="$(sha256_of "$stage/swimble/libmvid_engine.dylib")"
    [[ "$engine_sha" =~ ^[0-9a-f]{64}$ ]] || die "bad SHA-256 for the engine: '$engine_sha'"
    # The engine links libwebrtc: ship its notices next to it.
    # build-engine.sh leaves the LICENSE.md of the libwebrtc it linked next to
    # the engine; else look where stage-notices.sh does.
    cp "$MVID_ROOT/packaging/notices/webrtc-sys-NOTICE.md" "$stage/swimble/NOTICE-webrtc-sys.md"
    if [ -f "$src/macos-universal/LICENSE-libwebrtc.md" ]; then
        cp "$src/macos-universal/LICENSE-libwebrtc.md" "$stage/swimble/LICENSE-libwebrtc.md"
    elif lic="$(libwebrtc_license_file)"; then
        cp "$lic" "$stage/swimble/LICENSE-libwebrtc.md"
    elif [ "${MVID_STRICT_NOTICES:-0}" = 1 ]; then
        die "libwebrtc LICENSE.md for the engine not found (expected ${src#"$MVID_ROOT"/}/macos-universal/LICENSE-libwebrtc.md from scripts/build-engine.sh)"
    else
        warn "libwebrtc LICENSE.md not found; swimble/LICENSE-libwebrtc.md is missing from the bundle"
    fi
    log "including Swimble engine: swimble/libmvid_engine.dylib (sha256 $engine_sha)"
elif [ "$engine_mode" = 0 ]; then
    log "MVID_PACKAGE_ENGINE=0: lite bundle (no Swimble engine, no <swimble> block)"
else
    log "no Swimble engine in ${src#"$MVID_ROOT"/}/macos-universal/: lite bundle (no <swimble> block)"
fi

# Render the manifest: @VERSION@ and @ENGINE_SHA256@ inline, @ASSETS@ is a
# line of its own. The template's explanatory XML comment is dropped to keep
# the shipped file minimal, and so is the <swimble> block (from the line with
# "<swimble " to the line with "</swimble>") when no engine is packaged.
manifest="$stage/manifest.xml"
in_comment=0
in_swimble=0
while IFS= read -r line || [ -n "$line" ]; do
    if [ "$in_comment" = 1 ]; then
        case "$line" in *"-->"*) in_comment=0 ;; esac
        continue
    fi
    if [ -z "$engine_sha" ]; then
        if [ "$in_swimble" = 1 ]; then
            case "$line" in *"</swimble>"*) in_swimble=0 ;; esac
            continue
        fi
        case "$line" in
            *"<swimble "*)
                in_swimble=1
                continue
                ;;
        esac
    fi
    line="${line//@ENGINE_SHA256@/$engine_sha}"
    case "$line" in
        *"<!--"*"-->"*) continue ;;
        *"<!--"*)
            in_comment=1
            continue
            ;;
        *@ASSETS@*) printf '%s' "$assets" ;;
        *) printf '%s\n' "${line//@VERSION@/$version}" ;;
    esac
done <"$template" >"$manifest"

if command -v xmllint >/dev/null 2>&1; then
    xmllint --noout "$manifest" || die "generated manifest.xml is not well-formed"
fi
if grep -q '@[A-Z0-9_]*@' "$manifest"; then
    die "generated manifest.xml still contains a placeholder: $(grep -o '@[A-Z0-9_]*@' "$manifest" | head -n1)"
fi
if [ -n "$engine_sha" ]; then
    grep -q "sha256=\"$engine_sha\">swimble/libmvid_engine.dylib</component>" "$manifest" ||
        die "generated manifest.xml does not declare swimble/libmvid_engine.dylib with its SHA-256"
elif grep -q '<swimble' "$manifest"; then
    die "lite bundle: generated manifest.xml must not contain a <swimble> block"
fi

mkdir -p "$(dirname "$out")"
rm -f "$out"
bash "$MVID_ROOT/scripts/stage-notices.sh" "$stage"
entries=(manifest.xml LICENSE THIRD_PARTY_NOTICES.md)
[ -f "$stage/THIRD_PARTY_LICENSES.html" ] && entries+=(THIRD_PARTY_LICENSES.html)
for d in windows linux macos swimble; do
    [ -d "$stage/$d" ] && entries+=("$d")
done

if command -v zip >/dev/null 2>&1; then
    # Info-ZIP writes Deflate (method 8), or Store for incompressible files,
    # and never Deflate64, which Mumble cannot read.
    (cd "$stage" && zip -q -X -D -r -9 "$out" "${entries[@]}" -x '._*' '*/._*' '.DS_Store' '*/.DS_Store')
elif command -v python3 >/dev/null 2>&1; then
    python3 -I - "$stage" "$out" "${entries[@]}" <<'PY'
import os, sys, zipfile
stage, out, *entries = sys.argv[1:]
with zipfile.ZipFile(out, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as z:
    for e in entries:
        p = os.path.join(stage, e)
        if os.path.isfile(p):
            z.write(p, e)
            continue
        for root, _dirs, files in os.walk(p):
            for f in sorted(files):
                if f.startswith("._") or f == ".DS_Store":
                    continue
                full = os.path.join(root, f)
                z.write(full, os.path.relpath(full, stage).replace(os.sep, "/"))
PY
else
    die "need 'zip' or 'python3' to create the bundle"
fi

log "manifest.xml:"
sed 's/^/    /' "$manifest" >&2
log "wrote ${out#"$MVID_ROOT"/} ($count librar$([ "$count" = 1 ] && echo y || echo ies)$([ -n "$engine_sha" ] && echo ", Swimble engine" || echo ", lite"), version $version)"
