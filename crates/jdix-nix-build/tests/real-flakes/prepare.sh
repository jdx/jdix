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
# REAL_FLAKES_BINARY: a tool built elsewhere, for a container with no Rust
# toolchain.
binary=${REAL_FLAKES_BINARY:-$(bash "$here/build.sh")}
mkdir -p "$data/git" "$data/nars" "$data/fetch"
# Git runs without the operator's environment, global or system config,
# so no credential helper, configured header or prompt can apply.
home=$(mktemp -d)
trap 'rm -rf -- "$home"' EXIT
# REAL_FLAKES_KEEP_PROXY=1 keeps the HTTP proxy, in a container whose only way
# out it is.
proxy=()
if [[ ${REAL_FLAKES_KEEP_PROXY:-} == 1 ]]; then
    for name in http_proxy https_proxy all_proxy no_proxy HTTP_PROXY HTTPS_PROXY ALL_PROXY NO_PROXY; do
        [[ -n ${!name:-} ]] && proxy+=("$name=${!name}")
    done
fi
git=(env -i "PATH=$PATH" "HOME=$home" ${proxy[@]+"${proxy[@]}"} GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
     GIT_TERMINAL_PROMPT=0 git -c core.hooksPath=/dev/null -c protocol.version=2
     -c advice.detachedHead=false -c credential.helper= -c init.defaultBranch=main)
# Lists a submodule's files if it is checked out, and else its commit.
list_tracked() {
    "${git[@]}" -C "$1" ls-files -s -z --recurse-submodules
}
# Whether the checkout has an edit. `ignore` in a .gitmodules file hides
# edits, also from a command that runs in a parent, so ask each repository.
edited() {
    local diff=(diff --quiet --ignore-submodules=none HEAD --)
    ! { "${git[@]}" -C "$1" "${diff[@]}" &&
        "${git[@]}" -C "$1" submodule --quiet foreach --recursive "git ${diff[*]}"; }
}
# Check out the submodules of a flake that asks for them, if they are not there
# yet, and record its files as Git stores them.
checkout_submodules() {
    local dir=$1 slug=$2 commit=$3 modified=$4
    if [[ $("$binary" requests-submodules "$dir" "$dir.tracked" "$commit" "$modified") != true ]]; then
        return
    fi
    # No gitlink is listed if every submodule is checked out.
    if grep -qzE '^160000 ' "$dir.tracked"; then
        # A relative URL is resolved against the origin of the repository that
        # declares it, so set the root's origin in the root only.
        "${git[@]}" -C "$dir" config remote.origin.url "https://github.com/$slug"
        # The commits that the project pins, over HTTPS only.
        "${git[@]}" -c protocol.allow=never -c protocol.https.allow=always \
            -C "$dir" submodule --quiet update --init --recursive --depth=1
    fi
    # With this option Nix reads every file as Git stores it, but without it
    # the converted file in the working tree. So turn off the conversions that
    # .gitattributes asks for, and write the files again. Do so on every run,
    # also without submodules: nothing tells how an older checkout was made.
    # shellcheck disable=SC2016 # The shell that Git starts expands these.
    local store='!attributes=$(git rev-parse --git-path info/attributes) &&
        mkdir -p "$(dirname "$attributes")" &&
        echo "* -text -eol -ident -filter -working-tree-encoding" > "$attributes" &&
        rm "$(git rev-parse --git-path index)" && git reset -q --hard'
    "${git[@]}" -c "alias.store=$store" -C "$dir" store
    "${git[@]}" -c "alias.store=$store" -C "$dir" submodule --quiet foreach --recursive 'git store'
    list_tracked "$dir" > "$dir.tracked"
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
        checkout_submodules "$dir" "$slug" "$commit" "$modified"
        echo "$commit $modified" > "$dir.meta"
    elif [[ $(cut -d' ' -f1 "$dir.meta") != "$commit" ]] ||
        [[ $("${git[@]}" -C "$dir" rev-parse HEAD) != "$commit" ]] ||
        edited "$dir" ||
        ! cmp -s <(list_tracked "$dir") "$dir.tracked"; then
        # Never refresh HEAD: a stale or edited checkout needs a fresh fetch.
        echo "$id: $dir is not the unchanged commit $commit; remove $dir.meta to fetch it again" >&2
        exit 1
    else
        # A checkout from before prepare.sh knew submodules does not have them.
        read -r rev modified < "$dir.meta"
        checkout_submodules "$dir" "$slug" "$rev" "$modified"
    fi
    read -r rev modified < "$dir.meta"
    "$binary" fetch "$data/nars" "$dir" "$dir.tracked" "$rev" "$modified" > "$data/fetch/$id.json"
    echo "$id $slug $(cat "$data/fetch/$id.json")" >&2
    # Not an error: evaluation may not need the input, and the scoreboard lets
    # Nix fetch it. run.py needs every input.
    if [[ $(< "$data/fetch/$id.json") != *'"unavailable":{}'* ]]; then
        echo "$id: not every input was fetched, so it is not ready for run.py" >&2
    fi
done < "$data/cohort.tsv"
echo "$binary"
