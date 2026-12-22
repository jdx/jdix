#!/usr/bin/env bats

setup() {
  script="$BATS_TEST_DIRNAME/../scripts/upgrade-fixup.sh"
  out="$BATS_TEST_TMPDIR/changes.json"
  export GIT_AUTHOR_NAME=Fixture GIT_AUTHOR_EMAIL=fixture@example.com
  export GIT_COMMITTER_NAME="$GIT_AUTHOR_NAME" GIT_COMMITTER_EMAIL="$GIT_AUTHOR_EMAIL"
  export CARGO_NET_OFFLINE=true
  # Stands in for `mise run render`.
  mkdir -p "$BATS_TEST_TMPDIR/bin"
  printf '#!/bin/sh\neval "$RENDER"\n' > "$BATS_TEST_TMPDIR/bin/mise"
  chmod +x "$BATS_TEST_TMPDIR/bin/mise"
  export PATH="$BATS_TEST_TMPDIR/bin:$PATH" RENDER=true
  git init -q -b main "$BATS_TEST_TMPDIR/repo"
  cd "$BATS_TEST_TMPDIR/repo" || return 1
  mkdir -p src fuzz/src docs/cli
  touch src/lib.rs fuzz/src/lib.rs
  echo spec | tee mise-pkg.usage.kdl jdix.usage.kdl docs/cli/old.md >docs/cli/index.md
  printf '[package]\nname="demo"\nversion="1.0.0"\nedition="2024"\n' > Cargo.toml
  cat > fuzz/Cargo.toml <<'TOML'
[package]
name = "demo-fuzz"
version = "0.0.0"
edition = "2024"
[workspace]
[dependencies]
demo = { path = ".." }
TOML
  cargo generate-lockfile
  cargo generate-lockfile --manifest-path fuzz/Cargo.toml
  git add .
  git commit -qm initial
}

stale_fuzz_lock() {
  sed 's/1.0.0/1.0.1/' Cargo.toml > changed
  mv changed Cargo.toml
  cargo update --workspace
  git commit -qam update
}

@test "upgrade fixup writes nothing when the generated files are current" {
  bash "$script" "$out"
  [ ! -e "$out" ]
}

@test "upgrade fixup syncs a stale fuzz lockfile" {
  stale_fuzz_lock
  bash "$script" "$out"
  jq -e '(.additions | map(.path)) == ["fuzz/Cargo.lock"] and .deletions == []' "$out"
  jq -r '.additions[0].contents' "$out" | base64 -d > fuzz/Cargo.lock
  cargo metadata --manifest-path fuzz/Cargo.toml --locked --format-version 1 >/dev/null
}

@test "upgrade fixup reports added, changed and removed docs" {
  export RENDER='rm docs/cli/old.md; echo new > docs/cli/new.md; echo changed > jdix.usage.kdl'
  bash "$script" "$out"
  jq -e '(.additions | map(.path)) == ["docs/cli/new.md", "jdix.usage.kdl"] and
    .deletions == [{path: "docs/cli/old.md"}]' "$out"
}

@test "upgrade fixup keeps the lockfile when the docs cannot be rendered" {
  stale_fuzz_lock
  export RENDER=': > jdix.usage.kdl; echo partial > docs/cli/new.md; exit 1'
  run bash "$script" "$out"
  [ "$status" -eq 3 ]
  jq -e '(.additions | map(.path)) == ["fuzz/Cargo.lock"] and .deletions == []' "$out"
}

@test "upgrade fixup refuses untracked files in the generated paths" {
  echo mine > docs/cli/draft.md
  export RENDER='exit 1'
  run bash "$script" "$out"
  [ "$status" -eq 1 ]
  [ "$(cat docs/cli/draft.md)" = mine ]
  [ ! -e "$out" ]
}

@test "upgrade fixup refuses symlinks in the generated paths" {
  echo private > "$BATS_TEST_TMPDIR/private"
  export RENDER='ln -s ../../../private docs/cli/new.md'
  run bash "$script" "$out"
  [ "$status" -eq 1 ]
  [[ "$output" == *"docs/cli/new.md is not a regular file"* ]]
  [ ! -e "$out" ]
}

# Serves the given versions of the crate `dep` in place of crates.io.
vendor_dep() {
  local registry="$BATS_TEST_TMPDIR/registry" version crate
  mkdir -p .cargo "$registry/index/3/d"
  printf '[source.crates-io]\nreplace-with="local"\n[source.local]\nlocal-registry="%s"\n' \
    "$registry" > .cargo/config.toml
  for version in "$@"; do
    crate="$BATS_TEST_TMPDIR/dep-$version"
    mkdir -p "$crate/src"
    touch "$crate/src/lib.rs"
    printf '[package]\nname="dep"\nversion="%s"\nedition="2024"\n' "$version" > "$crate/Cargo.toml"
    tar -czf "$registry/dep-$version.crate" -C "$BATS_TEST_TMPDIR" "dep-$version"
    jq -cn --arg vers "$version" \
      --arg cksum "$(sha256sum "$registry/dep-$version.crate" | cut -d' ' -f1)" \
      '{name: "dep", $vers, deps: [], $cksum, features: {}, yanked: false}' >> "$registry/index/3/d/dep"
  done
}

@test "upgrade fixup holds new fuzz versions to the root lockfile" {
  vendor_dep 1.0.0 1.0.1 1.0.2
  printf '[dependencies]\ndep="1.0.1"\n' >> Cargo.toml
  cargo update --workspace
  cargo update -p dep --precise 1.0.1
  git add .
  git commit -qm update
  bash "$script" "$out"
  jq -r '.additions[0].contents' "$out" | base64 -d > "$BATS_TEST_TMPDIR/new.lock"
  grep -A1 'name = "dep"' "$BATS_TEST_TMPDIR/new.lock" | grep -F 'version = "1.0.1"'
}

@test "upgrade fixup rejects a new fuzz version the root lockfile lacks" {
  vendor_dep 1.0.0
  echo 'dep="1.0.0"' >> fuzz/Cargo.toml
  git add .
  git commit -qm update
  run bash "$script" "$out"
  [ "$status" -eq 1 ]
  [[ "$output" == *"dep@1.0.0 -"* ]]
  [ ! -e "$out" ]
}
