#!/usr/bin/env bash
# Package and verify every crate release-plz will publish.
#
# `cargo package --workspace` also packages `publish = false` members, and a
# member that depends on another unpublished member (mise-pkg-cli on
# mise-pkg-catalog) cannot resolve it from crates.io. Exclude those members, as
# the publish itself does.
set -euo pipefail

mapfile -t excludes < <(
  cargo metadata --no-deps --format-version 1 --locked |
    python3 -I -c '
import json, sys
for package in json.load(sys.stdin)["packages"]:
    if package["publish"] == []:
        print("--exclude=" + package["name"])
'
)
cargo package --workspace --locked "${excludes[@]}" "$@"
