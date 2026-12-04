#!/usr/bin/env bash
set -euo pipefail

registry=$1
retry=$2
shift 2
if (( $# == 0 )); then
  echo 'No staged VSIX packages were supplied.' >&2
  exit 1
fi

extension_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
manifest=$(node -e 'const {publisher, name, version} = require(process.argv[1]); console.log(publisher, name, version)' \
  "$extension_dir/package.json")
read -r publisher name version <<< "$manifest"

case "$registry" in
  marketplace) publish=(vsce publish --oidc) ;;
  open-vsx)
    publish=(ovsx publish)
    if [[ -z "${OVSX_PAT:-}" ]]; then publish+=(--trusted-publishing); fi
    ;;
  *) echo "Unknown VSIX registry: $registry" >&2; exit 1 ;;
esac

scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT

publish_package() {
  local package=$1 attempt delay output
  # The pinned vsce CLI identifies token exchange errors separately from upload errors.
  local exchange_error='Marketplace OIDC token exchange failed with (429|5[0-9]{2})([[:space:]:.]|$)'
  for attempt in 1 2 3; do
    if output=$(pnpm --dir "$extension_dir" exec "${publish[@]}" --packagePath "$package" 2>&1); then
      printf '%s\n' "$output"
      return 0
    fi
    if [[ "$registry" != marketplace || "$attempt" -eq 3 || ! "$output" =~ $exchange_error ]]; then
      printf '%s\n' "$output" >&2
      return 1
    fi
    delay=$((attempt * 5))
    printf 'Marketplace OIDC exchange for %s returned HTTP %s. Retrying in %s seconds.\n' \
      "${package##*/}" "${BASH_REMATCH[1]}" "$delay" >&2
    sleep "$delay" || return 1
  done
}

for package in "$@"; do
  if publish_package "$package"; then
    continue
  fi
  if [[ "$retry" != true ]]; then
    exit 1
  fi

  filename=${package##*/}
  target=${filename#quarry-}
  target=${target%-"$version".vsix}
  if [[ "$filename" != "quarry-$target-$version.vsix" || ! "$target" =~ ^[a-z0-9]+-[a-z0-9]+$ ]]; then
    echo "Invalid staged VSIX filename: $filename" >&2
    exit 1
  fi
  downloaded="$scratch/$filename"
  if [[ "$registry" == marketplace ]]; then
    gallery=https://marketplace.visualstudio.com/_apis/public/gallery
    # Compare the VSIX bytes after decoding the Marketplace's HTTP compression.
    curl --fail --silent --show-error --location --compressed --retry 2 --max-time 45 \
      --proto '=https' --proto-redir '=https' --output "$downloaded" \
      "$gallery/publishers/$publisher/vsextensions/$name/$version/vspackage?targetPlatform=$target"
  else
    pnpm --dir "$extension_dir" exec ovsx get "$publisher.$name" \
      --versionRange "$version" --target "$target" --output "$downloaded"
  fi
  if ! cmp -s -- "$package" "$downloaded"; then
    echo "$registry already has a different package for $filename." >&2
    exit 1
  fi
  printf '%s already has the verified package %s.\n' "$registry" "$filename"
done
