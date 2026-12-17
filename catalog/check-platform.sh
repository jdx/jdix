#!/usr/bin/env bash
# Install the approved host outputs as data. Never run a package or its loader.
set -euo pipefail
cd "$(dirname "$0")/.."

# Resolve the CLI and checker together. Switching feature sets in separate
# dev builds can cause rustc to overwrite read-only mbx cache artifacts.
packages=(-p mise-pkg -p mise-pkg-cli)
cargo test --locked "${packages[@]}" --example check_platform
cargo build --locked "${packages[@]}" --bin mise-pkg --example check_platform

# macOS TMPDIR can exceed the relocation budget. Both supported hosts have
# a sticky /tmp, and the installer checks the canonical parents and ownership.
umask 077
work=$(mktemp -d /tmp/pkg.XXXXXXXX)
cleanup() {
    # NAR directories are read-only. Never follow package links during cleanup.
    find "$work" -type d -exec chmod u+rwx {} +
    find "$work" -depth -delete
}
trap cleanup EXIT

# Use the same verified bytes as the publisher, without any R2 credentials.
bin="${CARGO_TARGET_DIR:-target}/${CARGO_BUILD_TARGET:+$CARGO_BUILD_TARGET/}debug"
python3 -B -m catalog.rows fetch "$bin/mise-pkg" >"$work/approved.json"

# Keep the job environment out of the installer.
env -i HOME="$work" TMPDIR="$work" PATH=/usr/bin:/bin \
    "$bin/examples/check_platform" "$work" <"$work/approved.json"
