#!/usr/bin/env bash
# Install the approved host outputs as data. Never run a package or its loader.
# Usage: check-platform.sh [--since REV] [--shard I/N] [--left-out FILE]
# With --since, install only the rows added since REV's catalog/review.json,
# plus a fixed sample. Without it, install every approved row. --shard I/N
# keeps the I-th of N contiguous parts of each system's rows, counting from 0.
# Only publishing passes --left-out: up to 1% of the rows may then fail, if the
# cache does not deliver them or they do not install. FILE names those rows.
set -euo pipefail
cd "$(dirname "$0")/.."

usage() {
    echo "usage: $0 [--since REV] [--shard I/N] [--left-out FILE]" >&2
    exit 2
}
since=
shard=0/1
left_out=
select=()
while (($#)); do
    (($# >= 2)) || usage
    case $1 in
        --since) since=$2 ;;
        --left-out) left_out=$2 ;;
        --shard)
            shard=$2
            select+=(--shard "$2")
            ;;
        *) usage ;;
    esac
    shift 2
done

# The limit counts every approved row, so it needs a check of all of them.
[[ -z $left_out || (-z $since && $shard == 0/1) ]] || usage

cargo test --locked -p jdix-lib -p mise-pkg-cli --example check_platform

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
# A revision without a review descriptor has no base rows: check every row.
if [[ -n $since ]]; then
    if git show "$since:catalog/review.json" >"$work/base-review.json"; then
        select+=(--since "$work/base-review.json")
    else
        echo "Checking every row: no catalog/review.json at $since" >&2
    fi
fi
checker=$(python3 -B -m catalog.build --check "$work/approved.json" ${select[@]+"${select[@]}"})

# A small selection can leave one part of a split check with nothing to do.
# build.py has already refused a catalog with no rows for this host, and
# host-rows fails on a host the check does not support.
if [[ $shard != 0/1 ]]; then
    host_rows=$(python3 -B -m catalog.select host-rows "$work/approved.json")
    if ((host_rows == 0)); then
        echo "No approved outputs for this host in this part of the check"
        exit 0
    fi
fi

# Keep the job environment out of the installer. CHECK_JOBS sets its workers.
status=0
env -i HOME="$work" TMPDIR="$work" PATH=/usr/bin:/bin ${CHECK_JOBS:+CHECK_JOBS="$CHECK_JOBS"} \
    "$checker" "$work" <"$work/approved.json" || status=$?
if [[ -n $left_out ]]; then
    # The checker names the failed rows only if every one can be left out.
    if ((status == 0)); then
        echo '[]' >"$work/unusable.json"
    elif [[ ! -e $work/unusable.json ]]; then
        exit "$status"
    fi
    python3 -B -m catalog.select left-out "$work/approved.json" "$work/unusable.json" >"$left_out"
    exit 0
fi
exit "$status"
