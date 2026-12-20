#!/usr/bin/env bash
# Evaluate only. The package runtime's plan_closure selects packages, so
# query explicit devShells attributes with the same offline restrictions.
set -euo pipefail
umask 077
here=$(cd "$(dirname "$0")" && pwd)
scratch=$(mktemp -d)
scratch=$(realpath -- "$scratch")
cleanup() {
    # Nix makes nested store directories read-only.
    chmod -R u+w -- "$scratch"
    rm -rf -- "$scratch"
}
trap cleanup EXIT
mkdir "$scratch/work"
cp -- "${MISE_PKG_TEST_NIX_ARCHIVE:?expected the Linux x86-64 Nix 2.36.0 archive}" "$scratch/nix.tar.xz"
# Same release and digest as src/provision.rs. Extract only the runtime store.
(
    cd "$scratch"
    echo 'c4d1aed088f62aa729823cffa3269e880de6ce6102fecb8909f2821eedb2f2eb  nix.tar.xz' | sha256sum -c - >&2
)
tar -xJf "$scratch/nix.tar.xz" -C "$scratch" --strip-components=1 nix-2.36.0-x86_64-linux/store

mounts=(--ro-bind "$here/shells" /minimal)
official() {
    timeout -k 5 120 prlimit --as=4294967296 --core=0 --fsize=536870912 -- \
        /usr/bin/bwrap --unshare-all --die-with-parent --new-session --clearenv \
        --ro-bind "$scratch/store" /nix/store "${mounts[@]}" \
        --bind "$scratch/work" /work --chdir /work --proc /proc --remount-ro /proc --dev /dev \
        --setenv HOME /work --setenv TMPDIR /work --setenv NIX_REMOTE /work/root -- \
        /nix/store/wmva6d5hsanyh2lbl08fcc5a3xhn1szq-nix-2.36.0/bin/nix \
        --extra-experimental-features 'nix-command flakes' --offline --pure-eval \
        --no-accept-flake-config --no-eval-cache --no-substitute --option substituters '' \
        --option builders '' --option max-jobs 0 --option allow-import-from-derivation false "$@"
}

reference() {
    official derivation show --no-update-lock-file --no-use-registries \
        "path:/$1#.devShells.x86_64-linux.$2" > "$scratch/$1-$2.json"
}

official nar pack /minimal > "$scratch/minimal.nar"
reference minimal default
reference minimal tools
if [[ -n ${MISE_PKG_TEST_NIX_UPDATE:-} ]]; then
    mounts+=(--ro-bind "$MISE_PKG_TEST_NIX_UPDATE" /nix-update
             --ro-bind "${MISE_PKG_TEST_NIXPKGS:?expected the nix-update input}" /nixpkgs)
    # Check the exact bytes given to the native evaluator before querying
    # either flake. These are the SHA-256 NAR hashes in hexadecimal.
    official nar pack /nix-update > "$scratch/nix-update.nar"
    official nar pack /nixpkgs > "$scratch/nixpkgs.nar"
    (
        cd "$scratch"
        sha256sum -c - >&2 <<'HASHES'
549bb0b6eb35c9e385676f8b2036d665c9961fcc89898f5976534af8a45923db  nix-update.nar
ac1c2952befaef09db1ac6ffed7f847c3ce46d8fff1cf76ec358122b63398c62  nixpkgs.nar
HASHES
    )
    # Seed the exact locked source so the GitHub input resolves offline.
    official store add --name source /nixpkgs >&2
    reference nix-update default
    # Hold the input constant and change only the root expression.
    mounts+=(--ro-bind "$here/shell-control.nix" /control/flake.nix
             --ro-bind "$MISE_PKG_TEST_NIX_UPDATE/flake.lock" /control/flake.lock)
    official nar pack /control > "$scratch/control.nar"
    reference control default
fi
bash "$here/run.sh" --dev-shells "$scratch"
