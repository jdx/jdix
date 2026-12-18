#!/usr/bin/env bash
# Prepare the data directory for run.py. This is the only step that uses the
# network: shallow Git fetches of the pinned commits and verified downloads
# of every locked input. Nothing from a project is built or run.
#
#   MISE_PKG_TEST_NIX_ARCHIVE=.../nix-2.36.0-x86_64-linux.tar.xz \
#     bash prepare.sh DATA_DIR [ID...]
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
data=$(mkdir -p "$1" && cd "$1" && pwd)
shift
cp -- "$here/cohort.tsv" "$data/cohort.tsv"
archive="$data/nix-2.36.0-x86_64-linux.tar.xz"
if [[ ! -f $archive ]]; then
    cp -- "${MISE_PKG_TEST_NIX_ARCHIVE:?expected the Linux x86-64 Nix 2.36.0 archive}" "$archive"
fi
# Same release and digest as mise-pkg-nix-runtime's provisioning.
echo "c4d1aed088f62aa729823cffa3269e880de6ce6102fecb8909f2821eedb2f2eb  $archive" | sha256sum -c - >&2
binary=$(bash "$here/build.sh")
mkdir -p "$data/git" "$data/nars" "$data/fetch"
git=(git -c core.hooksPath=/dev/null -c protocol.version=2 -c advice.detachedHead=false
     -c credential.helper= -c init.defaultBranch=main)
while IFS=$'\t' read -r id slug commit; do
    if (($#)) && [[ " $* " != *" $id "* ]]; then
        continue
    fi
    dir="$data/git/$id"
    if [[ ! -f $dir.meta ]]; then
        rm -rf -- "$dir"
        "${git[@]}" init -q "$dir"
        # The recorded commit only. Never refresh HEAD.
        GIT_TERMINAL_PROMPT=0 "${git[@]}" -C "$dir" fetch -q --depth=1 "https://github.com/$slug" "$commit"
        "${git[@]}" -C "$dir" checkout -q FETCH_HEAD
        test "$("${git[@]}" -C "$dir" rev-parse HEAD)" = "$commit"
        "${git[@]}" -C "$dir" ls-files -s -z > "$dir.tracked"
        echo "$commit $("${git[@]}" -C "$dir" log -1 --format=%ct)" > "$dir.meta"
    fi
    read -r rev modified < "$dir.meta"
    "$binary" fetch "$data/nars" "$dir" "$dir.tracked" "$rev" "$modified" > "$data/fetch/$id.json"
    echo "$id $slug $(cat "$data/fetch/$id.json")" >&2
done < "$data/cohort.tsv"
echo "$binary"
