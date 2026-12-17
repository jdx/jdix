#!/usr/bin/env bash
# Install the approved host outputs as data. Never run a package or its loader.
set -euo pipefail
cd "$(dirname "$0")/.."

cargo test --locked -p mise-pkg -p mise-pkg-cli --example check_platform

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

# Check every resolution in the same verified object used by the publisher.
checker=$(python3 -B -m catalog.build --check "$work/approved.json")

# Keep the job environment out of the installer.
env -i HOME="$work" TMPDIR="$work" PATH=/usr/bin:/bin \
    "$checker" "$work" <"$work/approved.json"
