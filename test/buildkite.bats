#!/usr/bin/env bats

setup() {
  bats_require_minimum_version 1.12.0
  export PATH="$BATS_TEST_TMPDIR:$PATH"
  save=(python3 -I "$BATS_TEST_DIRNAME/../.buildkite/save-cache.py")
  cat > "$BATS_TEST_TMPDIR/buildkite-agent" <<'SH'
#!/usr/bin/env bash
printf '%s\n' "$@"
if [[ $* == *hang* ]]; then
  # Do not let an orphan keep Bats' output pipe open and hide a failed kill.
  sleep 60 >/dev/null 2>&1 3>&- &
  echo "$!" > "$BATS_TEST_TMPDIR/descendant"
  if [[ $* == *cancel* ]]; then
    kill -TERM "$PPID"
  fi
  wait
fi
exit 17
SH
  chmod +x "$BATS_TEST_TMPDIR/buildkite-agent"
}

# A terminated orphan can be a zombie until the host's init process reaps it.
child_running() {
  local state
  state=$(ps -o stat= -p "$1") || return 1
  [[ $state != Z* ]]
}

assert_child_stopped() {
  local pid attempt
  read -r pid < "$BATS_TEST_TMPDIR/descendant"
  for attempt in {1..40}; do
    child_running "$pid" || return 0
    sleep 0.05
  done
  echo "uploader child $pid is still running" >&2
  return 1
}

teardown() {
  local pid
  if [[ -f "$BATS_TEST_TMPDIR/descendant" ]]; then
    read -r pid < "$BATS_TEST_TMPDIR/descendant"
    if child_running "$pid"; then
      kill -KILL "$pid" || true
    fi
  fi
}

@test "cache uploads preserve arguments and the agent exit status" {
  run -17 "${save[@]}" 5 --registry mise-pkg --force --name mbx
  [ "$output" = $'cache\nsave\n--registry\nmise-pkg\n--force\n--name\nmbx' ]
}

@test "a stalled upload and its child cannot hold the test job open" {
  run -124 "${save[@]}" 1 --name hang
  assert_child_stopped
  [[ $output == *'Cache save timed out after 1s'* ]]
}

@test "cancelling the supervisor stops a detached uploader and its child" {
  run -143 "${save[@]}" 5 --name cancel-hang
  assert_child_stopped
  [[ $output != *'timed out'* ]]
}

@test "cancellation takes precedence if the agent exits successfully during wait" {
  python3 -I - "${save[2]}" <<'PYTHON'
import runpy
import signal
import sys
from unittest.mock import patch

save = runpy.run_path(sys.argv[1])["save"]

def cancel_during_wait(timeout):
    signal.raise_signal(signal.SIGTERM)
    return 0

with patch("subprocess.Popen") as start, patch("os.killpg") as kill:
    agent = start.return_value.__enter__.return_value
    agent.wait.side_effect = cancel_during_wait
    assert save(5, []) == 143
    kill.assert_not_called()
PYTHON
}

# Build a throwaway git repo with a local `origin` remote and a PR branch.
make_pr_repo() {
  local base="$BATS_TEST_TMPDIR/pr-test"
  mkdir -p "$base/origin.git" "$base/work"
  git -c init.templateDir= init --bare --quiet --initial-branch=main "$base/origin.git"
  git -c init.templateDir= init --quiet --initial-branch=main "$base/work"
  git -C "$base/work" config user.name Fixture
  git -C "$base/work" config user.email fixture@example.com
  git -C "$base/work" config core.hooksPath /dev/null
  git -C "$base/work" remote add origin "$base/origin.git"
  mkdir -p "$base/work/.buildkite" "$base/work/docs" "$base/work/src" "$base/work/catalog" "$base/work/crates/mise-pkg-nix-eval/src"
  cp "$BATS_TEST_DIRNAME/../.buildkite/run.sh" "$base/work/.buildkite/run.sh"
  cat > "$base/work/.buildkite/bootstrap.sh" <<'SH'
echo "REACHED_BOOTSTRAP"
exit 99
SH
  printf '# root\n' > "$base/work/README.md"
  printf '# doc\n' > "$base/work/docs/guide.md"
  printf '// lib\n' > "$base/work/src/lib.rs"
  printf '{}\n' > "$base/work/catalog/review.json"
  printf '// eval\n' > "$base/work/crates/mise-pkg-nix-eval/src/lib.rs"
  git -C "$base/work" add .
  git -C "$base/work" commit --quiet --no-gpg-sign -m initial
  git -C "$base/work" push --quiet origin main
  git -C "$base/work" switch --quiet -c pr-branch
  echo "$base/work"
}

@test "docs-only PR skips test and catalog jobs before restoring caches" {
  work=$(make_pr_repo)
  printf 'updated\n' >> "$work/docs/guide.md"
  git -C "$work" commit --quiet --no-gpg-sign -am 'docs: update guide'
  cd "$work"

  for task in test test:cargo; do
    run -0 env BUILDKITE_PULL_REQUEST=42 BUILDKITE_PULL_REQUEST_BASE_BRANCH=main \
      bash .buildkite/run.sh "$task"
    [[ $output == *"Skipping $task on docs-only pull request"* ]]
    [[ $output != *REACHED_BOOTSTRAP* ]]
  done

  run -0 env BUILDKITE_PULL_REQUEST=42 BUILDKITE_PULL_REQUEST_BASE_BRANCH=main \
    bash .buildkite/run.sh catalog:check
  [[ $output == *"Skipping catalog:check: no catalog or install-path changes"* ]]
  [[ $output != *REACHED_BOOTSTRAP* ]]

  # Non-PR builds never skip, even for a docs-only commit.
  run -99 env BUILDKITE_PULL_REQUEST=false bash .buildkite/run.sh test
  [[ $output == *REACHED_BOOTSTRAP* ]]
}

@test "root README PR skips catalog:check but still runs test jobs for doc-tests" {
  work=$(make_pr_repo)
  printf 'updated\n' >> "$work/README.md"
  git -C "$work" commit --quiet --no-gpg-sign -am 'docs: update README'
  cd "$work"

  run -0 env BUILDKITE_PULL_REQUEST=42 BUILDKITE_PULL_REQUEST_BASE_BRANCH=main \
    bash .buildkite/run.sh catalog:check
  [[ $output == *"Skipping catalog:check: no catalog or install-path changes"* ]]

  run -99 env BUILDKITE_PULL_REQUEST=42 BUILDKITE_PULL_REQUEST_BASE_BRANCH=main \
    bash .buildkite/run.sh test
  [[ $output == *REACHED_BOOTSTRAP* ]]
}

@test "unrelated crate PR skips catalog:check but runs test jobs" {
  work=$(make_pr_repo)
  printf '// change\n' >> "$work/crates/mise-pkg-nix-eval/src/lib.rs"
  git -C "$work" commit --quiet --no-gpg-sign -am 'feat(nix-eval): change'
  cd "$work"

  run -0 env BUILDKITE_PULL_REQUEST=42 BUILDKITE_PULL_REQUEST_BASE_BRANCH=main \
    bash .buildkite/run.sh catalog:check
  [[ $output == *"Skipping catalog:check: no catalog or install-path changes"* ]]

  run -99 env BUILDKITE_PULL_REQUEST=42 BUILDKITE_PULL_REQUEST_BASE_BRANCH=main \
    bash .buildkite/run.sh test
  [[ $output == *REACHED_BOOTSTRAP* ]]
}

@test "catalog review PR runs catalog:check" {
  work=$(make_pr_repo)
  printf '{"row_count":1}\n' > "$work/catalog/review.json"
  git -C "$work" commit --quiet --no-gpg-sign -am 'chore: refresh catalog'
  cd "$work"

  run -99 env BUILDKITE_PULL_REQUEST=42 BUILDKITE_PULL_REQUEST_BASE_BRANCH=main \
    bash .buildkite/run.sh catalog:check
  [[ $output == *REACHED_BOOTSTRAP* ]]
}

@test "code PR does not skip test or catalog jobs" {
  work=$(make_pr_repo)
  printf '// change\n' >> "$work/src/lib.rs"
  git -C "$work" commit --quiet --no-gpg-sign -am 'feat: change lib'
  cd "$work"

  run -99 env BUILDKITE_PULL_REQUEST=42 BUILDKITE_PULL_REQUEST_BASE_BRANCH=main \
    bash .buildkite/run.sh catalog:check
  [[ $output == *REACHED_BOOTSTRAP* ]]
}

@test "renaming a source file into docs does not skip test or catalog jobs" {
  work=$(make_pr_repo)
  git -C "$work" mv src/lib.rs docs/lib.md
  git -C "$work" commit --quiet --no-gpg-sign -am 'refactor: move lib into docs'
  cd "$work"

  for task in test catalog:check; do
    run -99 env BUILDKITE_PULL_REQUEST=42 BUILDKITE_PULL_REQUEST_BASE_BRANCH=main \
      bash .buildkite/run.sh "$task"
    [[ $output == *REACHED_BOOTSTRAP* ]]
  done
}

@test "mbx fingerprint parses stats JSON without syntax errors" {
  script=$(awk '/^mbx_fingerprint\(\)/,/^}/' "$BATS_TEST_DIRNAME/../.buildkite/run.sh")
  run -0 bash -c "$script
mbx() { printf '{\"objects\":12,\"action_results\":34,\"total_bytes\":5678}\n'; }
mbx_fingerprint"
  [ "$output" = "12:34:5678" ]
}
