#!/usr/bin/env bash
# Rename the workspace crates from mise-pkg-* to jdix-*. Idempotent: run it
# again after merging origin/main to rename whatever landed since.
#
# It renames crate identities only: package names, crates/ directories, Rust
# paths, dependency entries and the configs and docs that name them. It keeps
# runtime identifiers that name the product, because changing them changes
# behavior: on-disk and signed format tags (mise-pkg-index-v3, ...), system
# store markers (dev.jdx.mise-pkg.nix-volume, ...), MISE_PKG_TEST_* variables,
# the Buildkite cache registry and paths, and the internal `mise-pkg` binary
# with its `mise-pkg-cli` package.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

crates=(core store nix-eval nix-build relocate flake trust http env index
  nix-runtime brew conda catalog compat)

for c in "${crates[@]}"; do
  old=crates/mise-pkg-$c new=crates/jdix-$c
  if [[ -d $old && ! -e $new ]]; then
    git mv "$old" "$new"
  elif [[ -d $old ]]; then
    # Files that landed in the old directory after the first run.
    git ls-files -z -- "$old" | while IFS= read -r -d '' f; do
      mkdir -p "$(dirname "$new/${f#"$old"/}")"
      git mv "$f" "$new/${f#"$old"/}"
    done
  fi
done

alt=$(IFS='|'; echo "${crates[*]}")
alt_rs=${alt//-/_}

# Text files that still name the old crates. Changelogs are history, Cargo
# regenerates the lockfiles, and test fixtures keep their bytes, which hashes
# in the tests may cover.
git grep -lzI -i -e 'mise[-_]pkg' -- . ':!*CHANGELOG.md' ':!Cargo.lock' \
  ':!fuzz/Cargo.lock' ':!scripts/rename-jdix.sh' ':!**/fixtures/**' ':!*.nix' |
  ALT="$alt" ALT_RS="$alt_rs" xargs -0 -r perl -pi -e '
    BEGIN { $alt = $ENV{ALT}; $alt_rs = $ENV{ALT_RS} }
    # Repository URLs and issue references.
    s{github\.com/jdx/mise-pkg(?=[/#)\s"\x27>]|$)}{github.com/jdx/jdix}g;
    s{\bjdx/mise-pkg#(\d)}{jdx/jdix#$1}g;
    s{(?<![\w/.-])mise-pkg#(\d)}{jdix#$1}g;
    # Crate names and Rust paths. The lookarounds skip runtime names built from
    # them: /nix/.mise-pkg-store and its "mise-pkg-store v1" text,
    # .mise-pkg-brew.lock, the mise-pkg-http/ and mise-pkg-index/1 user
    # agents, and the mise_pkg_store key in scoreboard.py.
    s{(?<![.\w])mise-pkg-($alt)(?![-\w]|/["\d]| v\d)}{jdix-$1}g;
    s{(?<![\w"])mise_pkg_($alt_rs)(?![\w"])}{jdix_$1}g;
    # Cargo names the path variable of a binary target after it.
    s{CARGO_BIN_EXE_mise-pkg-($alt)(?![-\w])}{CARGO_BIN_EXE_jdix-$1}g;
    s{\bmise-pkg-fuzz\b}{jdix-fuzz}g;
    # The root package, mise-pkg -> jdix-lib.
    s{\bmise_pkg(?=::)}{jdix_lib}g;
    s{-p mise-pkg(?![-\w])}{-p jdix-lib}g;
    s{"-p", "mise-pkg"}{"-p", "jdix-lib"}g;
    s{== "mise-pkg"}{== "jdix-lib"}g;
    # crates.io descriptions.
    s{^(description = ".*)\bmise-pkg\b(?!-)}{$1jdix}g;
  '

# The root package's own name. crates/mise-pkg-cli names its binary the same
# way, so only these two files change.
perl -pi -e 's{^name = "mise-pkg"$}{name = "jdix-lib"}' Cargo.toml release-plz.toml

# Cargo renames the packages in both lockfiles without touching other
# resolutions, and rustfmt re-sorts the renamed imports.
cargo update --workspace
cargo update --workspace --manifest-path fuzz/Cargo.toml
cargo fmt --all
cargo fmt --all --manifest-path fuzz/Cargo.toml
