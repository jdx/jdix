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
cohort=${COHORT:-$here/cohort.tsv}
if [[ ! $cohort -ef $data/cohort.tsv ]]; then
    cp -- "$cohort" "$data/cohort.tsv"
fi
archive="$data/nix-2.36.0-x86_64-linux.tar.xz"
if [[ ! -f $archive ]]; then
    cp -- "${MISE_PKG_TEST_NIX_ARCHIVE:?expected the Linux x86-64 Nix 2.36.0 archive}" "$archive"
fi
# Same release and digest as jdix-nix-runtime's provisioning.
echo "c4d1aed088f62aa729823cffa3269e880de6ce6102fecb8909f2821eedb2f2eb  $archive" | sha256sum -c - >&2
binary=$(bash "$here/build.sh")
mkdir -p "$data/git" "$data/nars" "$data/fetch"
# Git runs without the operator's environment, global or system config,
# so no credential helper, configured header or prompt can apply.
home=$(mktemp -d)
trap 'rm -rf -- "$home"' EXIT
git=(env -i "PATH=$PATH" "HOME=$home" GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
     GIT_TERMINAL_PROMPT=0 git -c core.hooksPath=/dev/null -c protocol.version=2
     -c advice.detachedHead=false -c credential.helper= -c init.defaultBranch=main)
# Lists a submodule's files if it is checked out, and else its commit.
list_tracked() {
    "${git[@]}" -C "$1" ls-files -s -z --recurse-submodules
}
while IFS=$'\t' read -r id slug commit _ || [[ -n ${id:-} ]]; do
    if (($#)) && [[ " $* " != *" $id "* ]]; then
        continue
    fi
    if [[ ! $id =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ || $id == *.meta || $id == *.tracked ]]; then
        echo "invalid cohort id: $id" >&2
        exit 1
    fi
    dir="$data/git/$id"
    if [[ ! -f $dir.meta ]]; then
        rm -rf -- "$dir"
        "${git[@]}" init -q "$dir"
        # The recorded commit only. Never refresh HEAD.
        "${git[@]}" -C "$dir" fetch -q --depth=1 "https://github.com/$slug" "$commit"
        "${git[@]}" -C "$dir" checkout -q FETCH_HEAD
        test "$("${git[@]}" -C "$dir" rev-parse HEAD)" = "$commit"
        modified=$("${git[@]}" -C "$dir" log -1 --format=%ct)
        list_tracked "$dir" > "$dir.tracked"
        if [[ $("$binary" requests-submodules "$dir" "$dir.tracked" "$commit" "$modified") == true ]]; then
            # The commits that the project pins, over HTTPS only. A relative
            # submodule URL needs the origin.
            "${git[@]}" -c protocol.allow=never -c protocol.https.allow=always \
                -c "remote.origin.url=https://github.com/$slug" \
                -C "$dir" submodule --quiet update --init --recursive --depth=1
            list_tracked "$dir" > "$dir.tracked"
        fi
        echo "$commit $modified" > "$dir.meta"
    elif [[ $(cut -d' ' -f1 "$dir.meta") != "$commit" ]] ||
        [[ $("${git[@]}" -C "$dir" rev-parse HEAD) != "$commit" ]] ||
        ! "${git[@]}" -C "$dir" diff --quiet HEAD -- ||
        ! cmp -s <(list_tracked "$dir") "$dir.tracked"; then
        # Never refresh HEAD: a stale or edited checkout needs a fresh fetch.
        echo "$id: $dir is not the unchanged commit $commit; remove $dir.meta to fetch it again" >&2
        exit 1
    fi
    read -r rev modified < "$dir.meta"
    "$binary" fetch "$data/nars" "$dir" "$dir.tracked" "$rev" "$modified" > "$data/fetch/$id.json"
    echo "$id $slug $(cat "$data/fetch/$id.json")" >&2
done < "$data/cohort.tsv"
echo "$binary"
