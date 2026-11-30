#!/usr/bin/env bash
# Create (or inspect) the mvid-bridge bot's persistent Mumble client
# certificate and print its Mumble certificate hash plus the root-description
# trust tag.
#
# The hash is the lowercase hex SHA-1 of the DER certificate, which is what
# Mumble's getUserHash() reports and what mvid clients compare against.
#
# Usage:
#   scripts/gen-bridge-cert.sh [DIR]          create DIR/cert.pem + DIR/key.pem
#                                             (default: ./bridge-identity),
#                                             refuses to overwrite
#   scripts/gen-bridge-cert.sh --hash CERT    print hash and tag of CERT (PEM)
#
# Key type: ECDSA P-256, PKCS#8 PEM, the same format mvid-bridge generates
# itself on first start. Copy the files into the bridge's data volume, e.g.:
#   docker compose cp bridge-identity/. mvid-bridge:/var/lib/mvid-bridge/
set -euo pipefail

# shellcheck source=scripts/lib.sh
. "$(dirname "$0")/lib.sh"

need openssl

sha1_hex() {
    if command -v sha1sum >/dev/null 2>&1; then
        sha1sum | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 1 | awk '{print $1}'
    else
        openssl dgst -sha1 -r | awk '{print $1}'
    fi
}

print_hash() {
    local cert="$1" hash
    [ -f "$cert" ] || die "no such certificate: $cert"
    hash="$(openssl x509 -in "$cert" -outform DER | sha1_hex | tr 'A-F' 'a-f')"
    [[ "$hash" =~ ^[0-9a-f]{40}$ ]] || die "could not compute the certificate hash"
    printf 'certificate: %s\n' "$cert"
    printf 'mumble hash: %s\n' "$hash"
    printf 'root tag:    mvid:v1;h=%s\n' "$hash"
    cat <<EOF

Add the root tag to the ROOT channel description and keep the whole
description (HTML included) under 128 characters, or clients will not see it
without hovering the channel first. See docs/ADMIN.md.
EOF
}

case "${1:-}" in
    -h | --help)
        sed -n '2,19p' "$0"
        exit 0
        ;;
    --hash)
        [ $# -ge 2 ] || die "--hash needs a certificate path"
        print_hash "$2"
        exit 0
        ;;
esac

dir="${1:-bridge-identity}"
cert="$dir/cert.pem"
key="$dir/key.pem"
if [ -e "$cert" ] || [ -e "$key" ]; then
    die "$cert or $key already exists; not overwriting (the hash is what users trust). Use --hash to inspect it."
fi

mkdir -p "$dir"
umask 077
openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out "$key"
# Murmur accepts self-signed client certificates. Use a long lifetime:
# a new certificate means a new hash.
openssl req -new -x509 -key "$key" -out "$cert" -days 36500 -sha256 \
    -subj "/CN=mvid-bridge"
chmod 600 "$key"
chmod 644 "$cert"
log "created $cert and $key"
print_hash "$cert"
