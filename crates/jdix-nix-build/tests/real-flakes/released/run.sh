#!/usr/bin/env bash
# Measure a released jdix command beside official Nix on the selections of
# selections.tsv. Every step on a project runs in its own run-untrusted
# container. See "A released command" in ../README.md.
#
#   MISE_PKG_TEST_NIX_ARCHIVE=.../nix-2.36.0-x86_64-linux.tar.xz \
#     bash run.sh VERSION WORK_DIR [PROJECT_ID...]
#
# Start it again after a stop: finished tasks are kept.
set -euo pipefail
version=${1:?expected a jdix version, such as 1.7.0}
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "not a release: $version" >&2; exit 2; }
work=$(mkdir -p "${2:?expected a work directory}" && cd "$2" && pwd)
shift 2
only=("$@")
here=$(cd "$(dirname "$0")" && pwd)
harness=$(dirname "$here")

limit=${LIMIT:-10800}       # seconds for one build, the same for jdix and Nix
jobs=${JOBS:-3}             # small projects at once
large_jobs=${LARGE_JOBS:-3} # large projects at once, beside the small ones
min_free=${MIN_FREE_GB:-130} # start no task with less free disk space
cpus=4                      # for each task
memory=18g
disk=150g

for tool in run-untrusted cargo curl flock python3 sha256sum; do
    command -v "$tool" > /dev/null || { echo "run.sh needs $tool" >&2; exit 2; }
done
# Relative paths are the caller's.
nix_archive=${MISE_PKG_TEST_NIX_ARCHIVE:+$(realpath -- "$MISE_PKG_TEST_NIX_ARCHIVE")}
nix_results=${NIX_RESULTS:+$(realpath -- "$NIX_RESULTS")}
cd "$work"
exec 9> lock
flock -n 9 || { echo "another run uses $work" >&2; exit 1; }
mkdir -p in out "done"
if [[ -e version && $(< version) != "$version" ]]; then
    echo "$work has results of $(< version): use a new directory" >&2
    exit 1
fi

if [[ ! -e version ]]; then
    release=https://github.com/jdx/jdix/releases/download/v$version
    archive=jdix-x86_64-unknown-linux-gnu.tar.gz
    unpacked=$(mktemp -d "$work/release.XXXXXXXX")
    for file in "$archive" SHA256SUMS; do
        curl -fsSL --retry 5 -o "$unpacked/$file" "$release/$file"
    done
    (cd "$unpacked" && grep " [*]\?$archive\$" SHA256SUMS | sha256sum -c -)
    tar -xzf "$unpacked/$archive" -C "$unpacked"
    cp -- "$(find "$unpacked" -type f -name jdix | head -n 1)" in/jdix
    [[ $(in/jdix --version) == "jdix $version "* ]]
    cp -- "${nix_archive:?expected the Linux x86-64 Nix 2.36.0 archive}" in/nix.tar.xz
    (cd "$harness" && cargo fetch --locked)
    cp -- "$(bash "$harness/build.sh")" in/real-flakes
    cp -- "$here/released.py" "$here/nix.sh" in/
    # An earlier run's Nix results, to keep the ones that still apply.
    if [[ -n $nix_results ]]; then cp -- "$nix_results" in/nix-reuse.json; else echo '{}' > in/nix-reuse.json; fi
    tar -C "$harness" --exclude='.probe.*' --exclude=__pycache__ -cf in/harness.tar .
    echo "$version" > version
fi

allow=()
while read -r host; do allow+=(--allow "$host"); done < "$here/hosts.txt"

# Whether a task has a result. One of jdix counts only if it is newer than the
# result of Nix that it was planned from.
finished() {
    local id
    id=$(cut -d- -f2 <<< "$1")
    [[ -e done/$1 && ($1 == nix-* || done/$1 -nt done/nix-$id) ]]
}

# Run one task: nix-ID, eval-ID, or build-ID with an optional selection.
task() {
    local name=$1 id input inputs=() command attempt dir
    if finished "$name"; then return; fi
    id=$(cut -d- -f2 <<< "$name")
    case $name in
        nix-*) inputs=(harness.tar real-flakes nix.tar.xz nix.sh nix-reuse.json) command=(bash nix.sh) ;;
        eval-*) inputs=(jdix released.py expected.json) command=(python3 -I released.py eval) ;;
        build-*) inputs=(jdix released.py tasks.json) command=(python3 -I released.py build) ;;
    esac
    local args=()
    for input in "${inputs[@]}"; do args+=(--in "in/$input"); done
    for attempt in 1 2; do
        until (($(df --output=avail -BG . | tail -n 1 | tr -dc 0-9) >= min_free)); do sleep 30; done
        dir=out/$name.$(date +%s)
        echo "$(date -u '+%F %T') $name start"
        run-untrusted "${args[@]}" --tag jdix-released "${allow[@]}" \
            --cpus "$cpus" --memory "$memory" --disk "$disk" --timeout 24h \
            --env "ID=$id" --env "TASK=$name" --env "LIMIT=$limit" --env "VERSION=$version" \
            --env "SCOREBOARD_PHASE_TIMEOUT=$limit" --env "SCOREBOARD_NIX_CORES=$cpus" \
            --out "$dir" -- "${command[@]}" > "$dir.log" 2>&1 || true
        if [[ -e $dir/out/finished ]]; then
            # The marker names the attempt that counts.
            echo "$dir" > "done/$name"
            echo "$(date -u '+%F %T') $name finished"
            return
        fi
        echo "$(date -u '+%F %T') $name stopped early, attempt $attempt"
        sleep 30
    done
}

# Run the tasks of a file, large projects in their own queue: several of them at
# once can fill the disk.
queue() {
    local count=$1 name
    while read -r name; do
        while (($(jobs -rp | wc -l) >= count)); do wait -n || true; done
        task "$name" 9>&- < /dev/null &
    done
    wait
}
run_tasks() {
    python3 -I "$here/released.py" tasks "$work" "$1" large "${only[@]}" | queue "$large_jobs" &
    python3 -I "$here/released.py" tasks "$work" "$1" small "${only[@]}" | queue "$jobs" &
    wait
}

# Nix goes first: its evaluation says which program a package runs and which
# derivation jdix has to find.
run_tasks nix
python3 -I "$here/released.py" plan "$work"
run_tasks jdix

missing=()
for part in nix jdix; do
    for size in large small; do
        while read -r name; do
            finished "$name" || missing+=("$name")
        done < <(python3 -I "$here/released.py" tasks "$work" "$part" "$size" "${only[@]}")
    done
done
if ((${#missing[@]})); then
    echo "no result, run again: ${missing[*]}" >&2
    exit 1
fi
