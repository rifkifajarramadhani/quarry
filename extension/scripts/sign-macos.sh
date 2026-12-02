#!/usr/bin/env bash
set -euo pipefail

binary="$1"
: "${APPLE_SIGNING_CERTIFICATE:?Set APPLE_SIGNING_CERTIFICATE}"
: "${APPLE_CERTIFICATE_PASSWORD:?Set APPLE_CERTIFICATE_PASSWORD}"
: "${APPLE_SIGNING_IDENTITY:?Set APPLE_SIGNING_IDENTITY}"
: "${APPLE_NOTARY_KEY:?Set APPLE_NOTARY_KEY}"
: "${APPLE_NOTARY_KEY_ID:?Set APPLE_NOTARY_KEY_ID}"
: "${APPLE_NOTARY_ISSUER_ID:?Set APPLE_NOTARY_ISSUER_ID}"

scratch="$(mktemp -d)"
keychain="$scratch/quarry.keychain-db"
cleanup() {
  security delete-keychain "$keychain" >/dev/null 2>&1 || true
  rm -rf -- "$scratch"
}
trap cleanup EXIT
umask 077
password="$(openssl rand -hex 24)"
printf '%s' "$APPLE_SIGNING_CERTIFICATE" | base64 -D > "$scratch/signing.p12"
printf '%s' "$APPLE_NOTARY_KEY" | base64 -D > "$scratch/AuthKey.p8"

security create-keychain -p "$password" "$keychain"
security unlock-keychain -p "$password" "$keychain"
security import "$scratch/signing.p12" -k "$keychain" -P "$APPLE_CERTIFICATE_PASSWORD" -T /usr/bin/codesign
security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$password" "$keychain" >/dev/null

codesign --force --timestamp --options runtime --keychain "$keychain" --sign "$APPLE_SIGNING_IDENTITY" "$binary"
codesign --verify --strict --verbose=2 "$binary"
ditto -c -k --keepParent "$binary" "$scratch/dbcored.zip"
xcrun notarytool submit "$scratch/dbcored.zip" --wait --timeout 15m --output-format json \
  --key "$scratch/AuthKey.p8" --key-id "$APPLE_NOTARY_KEY_ID" --issuer "$APPLE_NOTARY_ISSUER_ID" \
  > "$scratch/notarization.json"
python3 - "$scratch/notarization.json" <<'PY'
import json
import sys

with open(sys.argv[1], encoding="utf-8") as receipt:
    result = json.load(receipt)

print(f"Notarization {result['id']}: {result['status']}")
if result["status"] != "Accepted":
    sys.exit("Apple did not accept the sidecar")
PY
