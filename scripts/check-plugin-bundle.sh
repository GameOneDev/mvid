#!/usr/bin/env bash
# Check a packaged .mumble_plugin (scripts/package-plugin.sh):
#
#   * it is a zip with manifest.xml at the top, every <assets> library and
#     every <swimble> component named there is inside, and nothing is
#     compressed with a method Mumble cannot read (Store/Deflate only);
#   * --engine: the <swimble abi="1"> block is there, declares
#     swimble/libmvid_engine.dylib for macos/universal, and its sha256 is the
#     SHA-256 of that file in the zip (what Swimble verifies at install);
#     libwebrtc's license and the webrtc-sys notice ship next to it;
#   * --lite: no <swimble> block and no swimble/ entries (the bundle is a
#     plain Mumble plugin bundle).
#
# Usage: scripts/check-plugin-bundle.sh (--engine | --lite) BUNDLE
set -euo pipefail

# shellcheck source=scripts/lib.sh
. "$(dirname "$0")/lib.sh"

mode=""
bundle=""
while [ $# -gt 0 ]; do
    case "$1" in
        --engine) mode=engine ;;
        --lite) mode=lite ;;
        -h | --help)
            sed -n '2,15p' "$0"
            exit 0
            ;;
        -*) die "unknown argument: $1" ;;
        *) bundle="$1" ;;
    esac
    shift
done
if [ -z "$mode" ] || [ -z "$bundle" ]; then
    die "usage: scripts/check-plugin-bundle.sh (--engine | --lite) BUNDLE"
fi
[ -f "$bundle" ] || die "bundle not found: $bundle"
need python3

python3 -I - "$mode" "$bundle" <<'PY'
import hashlib, re, sys, zipfile
import xml.etree.ElementTree as ET

mode, path = sys.argv[1:]
errors = []
with zipfile.ZipFile(path) as z:
    names = set(z.namelist())
    for info in z.infolist():
        if info.compress_type not in (zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED):
            errors.append(f"{info.filename}: compression method {info.compress_type} (Mumble reads Store/Deflate only)")
    if "manifest.xml" not in names:
        sys.exit("error: no manifest.xml at the top of the bundle")
    root = ET.fromstring(z.read("manifest.xml"))
    if root.tag != "bundle" or root.get("version") != "1.0.0":
        errors.append("root element must be <bundle version=\"1.0.0\">")
    libs = [p.text.strip() for p in root.iterfind("assets/plugin")]
    if not libs:
        errors.append("no <assets><plugin> entries")
    for lib in libs:
        if lib not in names:
            errors.append(f"<assets> names {lib}, which is not in the bundle")
    blocks = root.findall("swimble")
    swimble_entries = sorted(n for n in names if n.startswith("swimble/"))
    if mode == "lite":
        if blocks:
            errors.append("lite bundle has a <swimble> block")
        if swimble_entries:
            errors.append(f"lite bundle has swimble/ entries: {swimble_entries}")
    else:
        if len(blocks) != 1 or blocks[0].get("abi") != "1":
            errors.append("expected exactly one <swimble abi=\"1\"> block")
        else:
            comps = {c.get("id"): c for c in blocks[0].iterfind("component")}
            engine = comps.get("engine")
            if engine is None:
                errors.append("no <component id=\"engine\">")
            else:
                rel = (engine.text or "").strip()
                sha = (engine.get("sha256") or "").lower()
                if rel != "swimble/libmvid_engine.dylib":
                    errors.append(f"engine path is {rel!r}")
                if (engine.get("os"), engine.get("arch")) != ("macos", "universal"):
                    errors.append("engine must be os=\"macos\" arch=\"universal\"")
                if engine.get("href"):
                    errors.append("engine must ship inside the bundle (no href)")
                if not re.fullmatch(r"[0-9a-f]{64}", sha):
                    errors.append(f"engine sha256 {sha!r} is not 64 hex digits")
                elif rel in names:
                    actual = hashlib.sha256(z.read(rel)).hexdigest()
                    if actual != sha:
                        errors.append(f"engine sha256 mismatch: manifest {sha}, file {actual}")
                    else:
                        print(f"==> engine {rel}: {z.getinfo(rel).file_size} bytes, sha256 {sha}")
                else:
                    errors.append(f"{rel} is not in the bundle")
            perms = [p.text.strip() for p in blocks[0].iterfind("permission")]
            if "ui" not in perms or "video" not in perms:
                errors.append(f"permissions lack ui/video: {perms}")
        for f in ("swimble/LICENSE-libwebrtc.md", "swimble/NOTICE-webrtc-sys.md"):
            if f not in names:
                errors.append(f"{f} is missing (the engine links libwebrtc)")
    total = sum(i.file_size for i in z.infolist())
    print(f"==> {len(names)} entries, {total} bytes uncompressed")
if errors:
    for e in errors:
        print(f"::error::{e}", file=sys.stderr)
    sys.exit(1)
print(f"==> bundle checks passed ({mode})")
PY
size="$(wc -c <"$bundle" | tr -d ' ')"
log "${bundle##*/}: $size bytes ($((size / 1024)) KiB)"
