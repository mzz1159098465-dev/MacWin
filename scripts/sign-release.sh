#!/usr/bin/env bash
set -euo pipefail

tag="$1"
assets="$2"
key="$3"

public_key=$(openssl pkey -in "$key" -pubout -outform DER | tail -c 32 | xxd -p -c 64)
test "$public_key" = "$(cat assets/update-public-key.hex)"
python3 scripts/release-manifest.py "$tag" "$assets"
openssl pkeyutl -sign -rawin -inkey "$key" -in "$assets/update.json" -out "$assets/update.sig"
