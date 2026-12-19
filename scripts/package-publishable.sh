#!/usr/bin/env bash
# Package and verify every crate release-plz will publish. Extra arguments go
# to `cargo package`.
#
# `cargo package --workspace` also packages `publish = false` members, and a
# member that depends on another unpublished member (mise-pkg-cli on
# mise-pkg-catalog) cannot resolve it from crates.io. Exclude those members, as
# the publish itself does.
#
# Keep this compatible with macOS's Bash 3.2.
set -euo pipefail

# A command substitution, unlike a process substitution, fails the script if
# cargo or python fails.
unpublished=$(
  cargo metadata --no-deps --format-version 1 --locked |
    python3 -I -c '
import json, sys
for package in json.load(sys.stdin)["packages"]:
    if package["publish"] == []:
        print(package["name"])
'
)
args=(--workspace --locked)
while IFS= read -r name; do
  if [[ -n "$name" ]]; then
    args+=("--exclude=$name")
  fi
done <<<"$unpublished"
cargo package "${args[@]}" "$@"
