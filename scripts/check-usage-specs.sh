#!/usr/bin/env bash
set -euo pipefail

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

cargo run --locked --quiet -p mise-pkg-cli -- usage >"$tmp/mise-pkg.usage.kdl"
cargo run --locked --quiet -p jdix -- usage >"$tmp/jdix.usage.kdl"

status=0
if ! diff -u mise-pkg.usage.kdl "$tmp/mise-pkg.usage.kdl"; then
  echo "mise-pkg.usage.kdl is out of date; run 'mise run render'" >&2
  status=1
fi
if ! diff -u jdix.usage.kdl "$tmp/jdix.usage.kdl"; then
  echo "jdix.usage.kdl is out of date; run 'mise run render'" >&2
  status=1
fi
exit "$status"
