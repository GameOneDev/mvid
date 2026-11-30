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
# LICENSE, THIRD_PARTY_NOTICES.md and (if generated) THIRD_PARTY_LICENSES.html
# are added next to manifest.xml (Mumble only extracts the library the
# manifest names and ignores other entries).
#
# Output: dist/mvid-<version>.mumble_plugin (version from the workspace
# Cargo.toml). Users install it by double-clicking it (or Settings > Plugins >
# Install plugin in Mumble), then enable "mvid" in Settings > Plugins.
#
# Usage: scripts/package-plugin.sh [--build] [--out FILE]
#   --build     run scripts/build-plugin.sh for this host first
#   --out FILE  write the bundle to FILE instead of the default path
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
            sed -n '2,22p' "$0"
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

# Render the manifest: @VERSION@ inline, @ASSETS@ is a line of its own. The
# template's explanatory XML comment is dropped to keep the shipped file
# minimal.
manifest="$stage/manifest.xml"
in_comment=0
while IFS= read -r line || [ -n "$line" ]; do
    if [ "$in_comment" = 1 ]; then
        case "$line" in *"-->"*) in_comment=0 ;; esac
        continue
    fi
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

mkdir -p "$(dirname "$out")"
rm -f "$out"
bash "$MVID_ROOT/scripts/stage-notices.sh" "$stage"
entries=(manifest.xml LICENSE THIRD_PARTY_NOTICES.md)
[ -f "$stage/THIRD_PARTY_LICENSES.html" ] && entries+=(THIRD_PARTY_LICENSES.html)
for d in windows linux macos; do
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
log "wrote ${out#"$MVID_ROOT"/} ($count librar$([ "$count" = 1 ] && echo y || echo ies), version $version)"
