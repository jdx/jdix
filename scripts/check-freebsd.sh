#!/usr/bin/env bash
# mise builds these libraries on FreeBSD, where nothing else here compiles them.
# Checking needs no FreeBSD machine or linker, only the target's std.
set -euo pipefail

# Cross-compiling the C dependencies is only known to work from Linux, where CI
# runs lint.
if [[ $(uname -s) != Linux ]]; then
  echo "Skipping the FreeBSD check: it runs on Linux only"
  exit 0
fi

target=x86_64-unknown-freebsd
rustup target add "$target"
# jdix-index, jdix-nix-build and the rest of the workspace are Linux and macOS only.
cargo check --locked --target "$target" \
  -p jdix-brew -p jdix-conda -p jdix-core -p jdix-env -p jdix-lib
