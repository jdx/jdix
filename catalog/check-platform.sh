#!/usr/bin/env bash
# Install the approved host outputs as data. Never run a package or its loader.
# Usage: check-platform.sh [--since REV] [--shard I/N]
# With --since, install only the rows added since REV's catalog/review.json,
# plus a fixed sample. Without it, install every approved row. --shard I/N
# keeps the I-th of N contiguous parts of each system's rows, counting from 0.
set -euo pipefail
cd "$(dirname "$0")/.."

usage() {
    echo "usage: $0 [--since REV] [--shard I/N]" >&2
    exit 2
}
since=
select=()
while (($#)); do
    (($# >= 2)) || usage
    case $1 in
        --since) since=$2 ;;
        --shard) select+=(--shard "$2") ;;
        *) usage ;;
    esac
    shift 2
done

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
if [[ -n $since ]]; then
    git show "$since:catalog/review.json" >"$work/base-review.json"
    select+=(--since "$work/base-review.json")
fi
checker=$(python3 -B -m catalog.build --check "$work/approved.json" ${select[@]+"${select[@]}"})

# Keep the job environment out of the installer. CHECK_JOBS sets its workers.
env -i HOME="$work" TMPDIR="$work" PATH=/usr/bin:/bin ${CHECK_JOBS:+CHECK_JOBS="$CHECK_JOBS"} \
    "$checker" "$work" <"$work/approved.json"
