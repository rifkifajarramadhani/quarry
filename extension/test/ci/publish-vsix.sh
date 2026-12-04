#!/usr/bin/env bash
set -euo pipefail

extension_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
version=$(node -p 'require(process.argv[1]).version' "$extension_dir/package.json")
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
export PATH="$scratch:$PATH"
export PUBLISH_CALLS="$scratch/publish-calls"
export REGISTRY_PACKAGE="$scratch/registry.vsix"
alpine="$scratch/quarry-alpine-x64-$version.vsix"
linux="$scratch/quarry-linux-x64-$version.vsix"
printf 'Alpine package\n' > "$alpine"
printf 'Linux package\n' > "$linux"
cp -- "$alpine" "$REGISTRY_PACKAGE"

cat > "$scratch/pnpm" <<'BASH'
#!/usr/bin/env bash
set -euo pipefail
package=${!#}
printf '%s\n' "${package##*/}" >> "$PUBLISH_CALLS"
case "$PUBLISH_SCENARIO" in
  transient|rate-limited|unavailable)
    if [[ "$PUBLISH_SCENARIO" != unavailable && ( "$package" != *-alpine-* || $(wc -l < "$PUBLISH_CALLS") -gt 1 ) ]]; then
      exit 0
    fi
    if [[ "$PUBLISH_SCENARIO" == rate-limited ]]; then
      echo '##[error]Marketplace OIDC token exchange failed with 429 Too Many Requests.' >&2
    else
      echo '##[error]Marketplace OIDC token exchange failed with 500 Internal Server Error: TF400898' >&2
    fi
    exit 1
    ;;
  forbidden)
    echo '##[error]Marketplace OIDC token exchange failed with 403 Forbidden.' >&2
    exit 1
    ;;
  upload-failed) echo 'HTTP 500 during package upload.' >&2; exit 1 ;;
  duplicate)
    if [[ "$package" != *-alpine-* ]]; then exit 0; fi
    echo 'This platform and version already exists.' >&2
    exit 1
    ;;
  *) exit 2 ;;
esac
BASH
cat > "$scratch/curl" <<'BASH'
#!/usr/bin/env bash
cp -- "$REGISTRY_PACKAGE" "${@: -2:1}"
BASH
cat > "$scratch/sleep" <<'BASH'
#!/usr/bin/env bash
exit 0
BASH
chmod +x "$scratch/pnpm" "$scratch/curl" "$scratch/sleep"

assert_publish() {
  local scenario=$1 expected_status=$2
  shift 2
  local status=0
  : > "$PUBLISH_CALLS"
  PUBLISH_SCENARIO="$scenario" bash "$extension_dir/scripts/publish-vsix.sh" "$@" \
    > "$scratch/output" 2>&1 || status=$?
  if [[ "$status" != "$expected_status" ]]; then
    cat "$scratch/output" >&2
    echo "$scenario returned $status, expected $expected_status." >&2
    exit 1
  fi
}

for scenario in transient rate-limited; do
  assert_publish "$scenario" 0 marketplace false "$alpine" "$linux"
  printf '%s\n' "${alpine##*/}" "${alpine##*/}" "${linux##*/}" | cmp "$PUBLISH_CALLS" -
  if grep -F '##[error]' "$scratch/output"; then exit 1; fi
done

assert_publish unavailable 1 marketplace false "$alpine" "$linux"
printf '%s\n' "${alpine##*/}" "${alpine##*/}" "${alpine##*/}" | cmp "$PUBLISH_CALLS" -

for scenario in forbidden upload-failed duplicate; do
  assert_publish "$scenario" 1 marketplace false "$alpine" "$linux"
  printf '%s\n' "${alpine##*/}" | cmp "$PUBLISH_CALLS" -
done

assert_publish unavailable 1 open-vsx false "$alpine" "$linux"
printf '%s\n' "${alpine##*/}" | cmp "$PUBLISH_CALLS" -

assert_publish duplicate 0 marketplace true "$alpine" "$linux"
printf '%s\n' "${alpine##*/}" "${linux##*/}" | cmp "$PUBLISH_CALLS" -

printf 'Different package\n' > "$REGISTRY_PACKAGE"
assert_publish duplicate 1 marketplace true "$alpine" "$linux"
printf '%s\n' "${alpine##*/}" | cmp "$PUBLISH_CALLS" -
