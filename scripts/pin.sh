#!/bin/sh
# Moves every pin on kumikit/kumikit (Cargo.toml rev, and optionally the setup-kumikit tag) together.
# Usage:
#   sh scripts/pin.sh <40-character commit> [release-tag]
set -eu
rev=${1:?usage: sh scripts/pin.sh <commit> [release-tag]}
tag=${2:-}
case $rev in *[!0-9a-f]*) echo "not a commit: $rev" >&2; exit 1 ;; esac
[ ${#rev} -eq 40 ] || { echo "give the full 40-character commit" >&2; exit 1; }
here=$(cd "$(dirname "$0")/.." && pwd)
sed -i.bak -E "s/rev = \"[0-9a-f]{40}\"/rev = \"$rev\"/g" "$here/Cargo.toml"
rm -f "$here/Cargo.toml.bak"
if [ -n "$tag" ]; then
  for wf in "$here/.github/workflows/ci.yml" "$here/.github/workflows/release.yml"; do
    sed -i.bak -E "s|(setup-kumikit@)[^[:space:]]+|\1$tag|g" "$wf"
    rm -f "$wf.bak"
  done
  echo "pinned to $rev ($tag)"
else
  echo "pinned to $rev"
fi
