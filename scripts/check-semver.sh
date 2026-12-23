#!/usr/bin/env bash
# Fail when a published library's API breaks compatibility with the last
# release. Pass a git revision to compare with that instead.
#
# The baseline is the newest release tag that HEAD contains. A higher major
# version in Cargo.toml than in that tag allows breaking changes.
#
# This sees only the Rust API that rustdoc documents on this platform, not
# changes to the CLI, file formats or behavior.
#
# Keep this compatible with macOS's Bash 3.2.
set -euo pipefail

baseline=${1:-}
if [[ -z $baseline ]]; then
  # Stable releases only: a prerelease promises no compatibility.
  baseline=$(git tag --list 'v[0-9]*' --merged HEAD --sort=-v:refname |
    awk '!/-/ && !found { print; found = 1 }')
  if [[ -z $baseline ]]; then
    echo "HEAD contains no release tag. Run git fetch --tags, with --unshallow in a shallow clone" >&2
    exit 1
  fi
  released=${baseline#v}
  current=$(sed -n '/^\[workspace\.package\]/,/^\[/s/^version = "\(.*\)"$/\1/p' Cargo.toml)
  if [[ -z $current ]]; then
    echo "No workspace version found in Cargo.toml" >&2
    exit 1
  fi
  if ((${current%%.*} > ${released%%.*})); then
    echo "Skipping the API check: $current is a new major version after $baseline"
    exit 0
  fi
fi

# Published libraries. A command substitution, unlike a process substitution,
# fails the script if cargo or python fails.
libraries=$(
  cargo metadata --no-deps --format-version 1 --locked |
    python3 -I -c '
import json, sys
for package in json.load(sys.stdin)["packages"]:
    if package["publish"] != [] and any("lib" in t["kind"] for t in package["targets"]):
        print(package["name"])
'
)
# Look crates up by name, so one that moved to another directory is still
# compared.
baseline_names=$(
  git grep -hE '^name = ' "$baseline" -- ':(top,glob)**/Cargo.toml' |
    sed -E 's/^name = "([^"]*)".*/\1/'
)
args=()
while read -r name; do
  # A crate added since the baseline has nothing to compare with.
  if grep -qxF -- "$name" <<<"$baseline_names"; then
    args+=(--package "$name")
  else
    echo "Skipping $name: not in $baseline"
  fi
done <<<"$libraries"
if ((${#args[@]} == 0)); then
  echo "No published library exists in $baseline" >&2
  exit 1
fi

echo "Comparing the public API with $baseline"
if ! mise x github:obi1kenobi/cargo-semver-checks -- cargo-semver-checks semver-checks \
  --baseline-rev "$baseline" --release-type minor "${args[@]}"; then
  echo "The public API check failed. If it reports a breaking change, keep the old" >&2
  echo "API working and record the change in V2.md. See AGENTS.md." >&2
  exit 1
fi
