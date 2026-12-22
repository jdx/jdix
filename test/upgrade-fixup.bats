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
  bash "$script" "$out"
  jq -e '(.additions | map(.path)) == ["fuzz/Cargo.lock"] and .deletions == []' "$out"
}
