#!/usr/bin/env bats

setup() {
  script="$BATS_TEST_DIRNAME/../scripts/release-fuzz-lock.sh"
  export RUNNER_TEMP="$BATS_TEST_TMPDIR" GITHUB_REPOSITORY=fixture/pkg
  export GITHUB_REF_NAME=release-plz-test
  export GIT_AUTHOR_NAME=Fixture GIT_AUTHOR_EMAIL=fixture@example.com
  export GIT_COMMITTER_NAME="$GIT_AUTHOR_NAME" GIT_COMMITTER_EMAIL="$GIT_AUTHOR_EMAIL"
  export CARGO_NET_OFFLINE=true
  git init -q -b main "$RUNNER_TEMP/repo"
  cd "$RUNNER_TEMP/repo" || return 1
  mkdir -p src fuzz/src
  touch src/lib.rs fuzz/src/lib.rs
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
  cargo generate-lockfile --manifest-path fuzz/Cargo.toml
  git add .
  git commit -qm initial
  git switch -qc release-plz-test
  sed 's/1.0.0/1.0.1/' Cargo.toml > changed
  mv changed Cargo.toml
  git commit -qam release
  GITHUB_SHA=$(git rev-parse HEAD)
  export GITHUB_SHA
}

@test "release updates only the fuzz lockfile and guards the exact generated head" {
  bash "$script"
  file="$RUNNER_TEMP/fuzz-lock-commit.json"
  jq -e --arg head "$(git rev-parse HEAD)" '
    .variables.input | .expectedHeadOid == $head and
    .branch.branchName == "release-plz-test" and
    (.fileChanges.additions | map(.path)) == ["fuzz/Cargo.lock"]
  ' "$file"
  jq -r '.variables.input.fileChanges.additions[0].contents' "$file" | base64 -d > fuzz/Cargo.lock
  cargo metadata --manifest-path fuzz/Cargo.toml --locked --format-version 1 >/dev/null
}

@test "release already carrying the updated lockfile needs no second commit" {
  cargo update --workspace --manifest-path fuzz/Cargo.toml
  git commit --amend --no-edit -qa
  GITHUB_SHA=$(git rev-parse HEAD)
  bash "$script"
  [ ! -f "$RUNNER_TEMP/fuzz-lock-commit.json" ]
}

@test "release leaves a changed branch alone" {
  git commit --allow-empty --amend -qm replacement
  run bash "$script"
  [ "$status" -ne 0 ]
  [ ! -f "$RUNNER_TEMP/fuzz-lock-commit.json" ]
}

@test "release ignores temporary branches" {
  export GITHUB_REF_NAME=release-plz-test-tmp-1
  run bash "$script"
  [ "$status" -ne 0 ]
  [ ! -f "$RUNNER_TEMP/fuzz-lock-commit.json" ]
}
