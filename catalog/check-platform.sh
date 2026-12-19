#!/usr/bin/env bash
# Install the approved host outputs as data. Never run a package or its loader.
# Usage: check-platform.sh [--since REV]
# With --since, install only the rows added since REV's catalog/review.json,
# plus a fixed sample. Without it, install every approved row.
set -euo pipefail
cd "$(dirname "$0")/.."

since=()
case $# in
    0) ;;
    2)
        [[ $1 == --since ]] || { echo "usage: $0 [--since REV]" >&2; exit 2; }
        since=("$2")
        ;;
    *) echo "usage: $0 [--since REV]" >&2; exit 2 ;;
esac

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

# Check resolutions from the same verified object used by the publisher.
select=()
if ((${#since[@]})); then
    git show "${since[0]}:catalog/review.json" >"$work/base-review.json"
    select=(--since "$work/base-review.json")
fi
checker=$(python3 -B -m catalog.build --check "$work/approved.json" ${select[@]+"${select[@]}"})

# Keep the job environment out of the installer. CHECK_JOBS sets its workers.
env -i HOME="$work" TMPDIR="$work" PATH=/usr/bin:/bin ${CHECK_JOBS:+CHECK_JOBS="$CHECK_JOBS"} \
    "$checker" "$work" <"$work/approved.json"
