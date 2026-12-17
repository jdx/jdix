#!/usr/bin/env bash
# Install the approved host outputs as data. Never run a package or its loader.
set -euo pipefail
cd "$(dirname "$0")/.."

cargo test --locked -p mise-pkg --example check_platform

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
cargo build --locked -p mise-pkg-cli
python3 -B -m catalog.rows fetch >"$work/approved.json"

# Let Cargo locate its binary but keep the job environment out of the installer.
cargo run --locked -p mise-pkg --example check_platform \
    --config "target.'cfg(unix)'.runner = ['/usr/bin/env', '-i', 'HOME=$work', 'TMPDIR=$work', 'PATH=/usr/bin:/bin']" \
    -- "$work" <"$work/approved.json"
