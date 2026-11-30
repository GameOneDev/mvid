#!/usr/bin/env bash
# Check that the shipped bridge configuration templates and the compose file
# match what mvid-bridge actually accepts:
#
#   * deploy/mvid-bridge.example.toml and crates/mvid-bridge/mvid-bridge.example.toml
#     pass `mvid-bridge check-config` (strict schema: unknown keys fail), with
#     the LiveKit secret supplied the way docker-compose.yml supplies it;
#   * every MVID_* variable docker-compose.yml passes is one the bridge reads.
#
# Usage: scripts/check-deploy-config.sh
# Honours CARGO_TARGET_DIR. Builds mvid-bridge (debug) if needed.
set -euo pipefail

# shellcheck source=scripts/lib.sh
. "$(dirname "$0")/lib.sh"

need cargo
cd "$MVID_ROOT"

log "building mvid-bridge"
cargo build --quiet --locked -p mvid-bridge
bin="$(cargo_target_dir)/debug/mvid-bridge"
[ -x "$bin" ] || bin="$bin.exe"
[ -x "$bin" ] || die "mvid-bridge binary not found under $(cargo_target_dir)/debug"

failed=0

check_config() {
    local file="$1" out
    log "check-config $file"
    # Same overrides as docker-compose.yml; MVID_BRIDGE_CONFIG is ignored
    # because -c is given.
    if out="$(MVID_LIVEKIT_API_KEY=mvid \
        MVID_LIVEKIT_API_SECRET=check-deploy-config-dummy-secret-0123456789 \
        "$bin" check-config -c "$file" 2>&1)"; then
        printf '%s\n' "$out" | sed 's/^/    /'
    else
        printf '%s\n' "$out" | sed 's/^/    /' >&2
        warn "$file is rejected by mvid-bridge"
        failed=1
    fi
}

check_config deploy/mvid-bridge.example.toml
check_config crates/mvid-bridge/mvid-bridge.example.toml

# Environment variables the bridge reads: the MVID_* string literals in its
# sources (config.rs constants, clap `env =` attributes in main.rs).
known="$(grep -rhoE '"MVID_[A-Z0-9_]+"' crates/mvid-bridge/src | tr -d '"' | sort -u)"
[ -n "$known" ] || die "found no MVID_* variables in crates/mvid-bridge/src"

log "MVID_* variables in deploy/docker-compose.yml"
while IFS= read -r var; do
    if grep -qxF "$var" <<<"$known"; then
        printf '    %s: read by mvid-bridge\n' "$var"
    else
        warn "deploy/docker-compose.yml sets $var, which mvid-bridge never reads (known: $(tr '\n' ' ' <<<"$known"))"
        failed=1
    fi
done < <(grep -oE '^[[:space:]]+MVID_[A-Z0-9_]+:' deploy/docker-compose.yml | tr -d ' :' | sort -u)

[ "$failed" -eq 0 ] || die "deploy configuration does not match mvid-bridge"
log "deploy configuration OK"
