#!/usr/bin/env bash
# Prepare the data directory for run.py. This is the only step that uses the
# network: shallow Git fetches of the pinned commits and verified downloads
# of every locked input. Nothing from a project is built or run.
#
#   MISE_PKG_TEST_NIX_ARCHIVE=.../nix-2.36.0-x86_64-linux.tar.xz \
#     bash prepare.sh DATA_DIR [ID...]
#
# The archive is the Linux one for the host's architecture (aarch64 on an
# arm64 Mac).
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
data=$(mkdir -p "$1" && cd "$1" && pwd)
shift
cp -- "$here/cohort.tsv" "$data/cohort.tsv"
case $(uname -m) in
    x86_64) arch=x86_64 digest=c4d1aed088f62aa729823cffa3269e880de6ce6102fecb8909f2821eedb2f2eb ;;
    aarch64 | arm64) arch=aarch64 digest=ee696971de946d311699f6dd639cccc8c6734aec9a061b8e205de0ce6515e5ae ;;
    *) echo "unsupported architecture $(uname -m)" >&2; exit 1 ;;
esac
archive="$data/nix-2.36.0-$arch-linux.tar.xz"
if [[ ! -f $archive ]]; then
    cp -- "${MISE_PKG_TEST_NIX_ARCHIVE:?expected the Linux $arch Nix 2.36.0 archive}" "$archive"
fi
# Same release and digests as mise-pkg-nix-runtime's provisioning.
echo "$digest  $archive" | sha256sum -c - >&2
# REAL_FLAKES_BINARY: a tool built elsewhere, for a host with no Rust
# toolchain (a sandboxed test box).
binary=${REAL_FLAKES_BINARY:-$(bash "$here/build.sh")}
mkdir -p "$data/git" "$data/nars" "$data/fetch"
# Git runs without the operator's environment, global or system config,
# so no credential helper, configured header or prompt can apply.
home=$(mktemp -d)
trap 'rm -rf -- "$home"' EXIT
# An HTTP proxy is kept: on a sandboxed test box it is the only way out.
proxy=()
for name in http_proxy https_proxy all_proxy no_proxy HTTP_PROXY HTTPS_PROXY ALL_PROXY NO_PROXY; do
    [[ -n ${!name:-} ]] && proxy+=("$name=${!name}")
done
git=(env -i "PATH=$PATH" "HOME=$home" "${proxy[@]}" GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
     GIT_TERMINAL_PROMPT=0 git -c core.hooksPath=/dev/null -c protocol.version=2
     -c advice.detachedHead=false -c credential.helper= -c init.defaultBranch=main)
while IFS=$'\t' read -r id slug commit _; do
    if (($#)) && [[ " $* " != *" $id "* ]]; then
        continue
    fi
    dir="$data/git/$id"
    if [[ ! -f $dir.meta ]]; then
        rm -rf -- "$dir"
        "${git[@]}" init -q "$dir"
        # The recorded commit only. Never refresh HEAD.
        "${git[@]}" -C "$dir" fetch -q --depth=1 "https://github.com/$slug" "$commit"
        "${git[@]}" -C "$dir" checkout -q FETCH_HEAD
        test "$("${git[@]}" -C "$dir" rev-parse HEAD)" = "$commit"
        "${git[@]}" -C "$dir" ls-files -s -z > "$dir.tracked"
        echo "$commit $("${git[@]}" -C "$dir" log -1 --format=%ct)" > "$dir.meta"
    elif [[ $(cut -d' ' -f1 "$dir.meta") != "$commit" ]] ||
        [[ $("${git[@]}" -C "$dir" rev-parse HEAD) != "$commit" ]] ||
        ! "${git[@]}" -C "$dir" diff --quiet HEAD -- ||
        ! cmp -s <("${git[@]}" -C "$dir" ls-files -s -z) "$dir.tracked"; then
        # Never refresh HEAD: a stale or edited checkout needs a fresh fetch.
        echo "$id: $dir is not the unchanged commit $commit; remove $dir.meta to fetch it again" >&2
        exit 1
    fi
    read -r rev modified < "$dir.meta"
    "$binary" fetch "$data/nars" "$dir" "$dir.tracked" "$rev" "$modified" > "$data/fetch/$id.json"
    echo "$id $slug $(cat "$data/fetch/$id.json")" >&2
done < "$data/cohort.tsv"
echo "$binary"
