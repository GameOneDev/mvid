#!/usr/bin/env bash
# Install a local development build of mvid for the current macOS user.
# Interactive: shows every command and asks before running it. Nothing outside
# your home directory is touched and nothing needs sudo.
#
#   plugin: dist/plugin/macos-universal/libmvid_plugin.dylib
#        -> ~/Library/Application Support/Mumble/Mumble/Plugins/
#   app:    dist/mvid.app -> ~/Applications/mvid.app   (+ LaunchServices
#           registration so mvid:// links open it)
#
# Build first with scripts/build-plugin.sh and scripts/bundle-macos-app.sh.
#
# Usage: scripts/install-dev-macos.sh [--print]
#   --print   only print the commands, do not ask or run anything
#
# Prefer installing the plugin the way users do (double-click the
# .mumble_plugin from scripts/package-plugin.sh); this script is a shortcut
# for iterating. After copying, restart Mumble (or reload the plugin in
# Settings > Plugins) and make sure "mvid" is enabled there.
set -euo pipefail

# shellcheck source=scripts/lib.sh
. "$(dirname "$0")/lib.sh"

[ "$(host_os)" = macos ] || die "this script only runs on macOS"

print_only=0
case "${1:-}" in
    --print) print_only=1 ;;
    "") ;;
    -h | --help)
        sed -n '2,20p' "$0"
        exit 0
        ;;
    *) die "unknown argument: $1" ;;
esac

plugin_src="$MVID_ROOT/dist/plugin/macos-universal/libmvid_plugin.dylib"
plugin_dir="$HOME/Library/Application Support/Mumble/Mumble/Plugins"
app_src="$MVID_ROOT/dist/mvid.app"
app_dir="$HOME/Applications"
lsregister="/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister"

# step <description> <command...>: print, ask, run.
step() {
    local desc="$1"
    shift
    printf '\n# %s\n' "$desc"
    printf '%q ' "$@"
    printf '\n'
    if [ "$print_only" = 1 ]; then
        return 0
    fi
    if confirm "Run this?"; then
        "$@"
    else
        echo "skipped."
    fi
}

if [ -f "$plugin_src" ]; then
    if pgrep -xq Mumble 2>/dev/null; then
        warn "Mumble is running; quit it before replacing the plugin library"
    fi
    step "Create Mumble's per-user plugin directory" mkdir -p "$plugin_dir"
    step "Copy the universal plugin library (no extended attributes)" \
        ditto --norsrc --noextattr "$plugin_src" "$plugin_dir/libmvid_plugin.dylib"
else
    warn "no plugin at ${plugin_src#"$MVID_ROOT"/}; run scripts/build-plugin.sh first"
fi

if [ -d "$app_src" ]; then
    step "Create ~/Applications" mkdir -p "$app_dir"
    if [ -e "$app_dir/mvid.app" ]; then
        step "Remove the previously installed mvid.app" rm -rf "$app_dir/mvid.app"
    fi
    step "Copy mvid.app" ditto --norsrc --noextattr "$app_src" "$app_dir/mvid.app"
    step "Register mvid.app (and its mvid:// URL scheme) with LaunchServices" \
        "$lsregister" -f "$app_dir/mvid.app"
else
    warn "no app at ${app_src#"$MVID_ROOT"/}; run scripts/bundle-macos-app.sh first"
fi

cat <<EOF

Next steps:
  1. Start Mumble, open Settings > Plugins, tick "mvid" (plugins are disabled
     by default) and click OK.
  2. The first time you share your screen or turn on the camera, macOS asks
     for Screen Recording / Camera permission for "mvid".
     To test the first-run prompts again:
       tccutil reset Camera ${MVID_BUNDLE_ID:-io.github.gameonedev.mvid}
       tccutil reset ScreenCapture ${MVID_BUNDLE_ID:-io.github.gameonedev.mvid}
EOF
