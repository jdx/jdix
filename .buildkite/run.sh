#!/usr/bin/env bash
# Runs one mise task on a Buildkite hosted agent, with cached tools and builds.
# Usage: bash .buildkite/run.sh <task>
set -euo pipefail
task=$1

# Run `buildkite-agent cache <action> [--force]` on the named caches. Plain
# loops keep this working under macOS's /bin/bash 3.2, which has no mapfile.
cache() {
  local args=("$1" --registry mise-pkg) name
  shift
  if [[ ${1:-} == --force ]]; then
    args+=(--force)
    shift
  fi
  for name; do
    args+=(--name "$name")
  done
  # Saving is best effort. A stalled upload after the tests must not run
  # out the entire job timeout. Never interrupt a restore mid-extraction.
  if [[ ${args[0]} == save ]]; then
    python3 -I .buildkite/save-cache.py 180 "${args[@]:1}"
  else
    buildkite-agent cache "${args[@]}"
  fi
}
restore() {
  cache restore "$@" || echo "Continuing without cached $*"
}

echo "--- Restore tool caches"
restore cargo mise rustup

echo "--- Bootstrap"
# shellcheck source=.buildkite/bootstrap.sh
source .buildkite/bootstrap.sh
# Install only what this task runs, so a failed install of an unrelated tool
# (communique, hk) cannot stop it. mise run and mise x would otherwise install
# every tool in mise.toml first. The cargo wrapper needs mr-boxington.
case $task in
  lint) tools=(mr-boxington cargo-deny arbitre shellcheck) ;;
  test) tools=(mr-boxington bats) ;;
  test:cargo | catalog:check) tools=(mr-boxington) ;;
  *)
    echo "No CI tool list for task $task" >&2
    exit 1
    ;;
esac
export MISE_TASK_RUN_AUTO_INSTALL=0 MISE_EXEC_AUTO_INSTALL=0
mise install "${tools[@]}"

# mbx results only apply to the compiler that produced them. Key the cache on
# it, so a new stable release starts a new entry instead of reusing a stale one.
CI_RUSTC_COMMIT=$(rustc -vV | sed -n 's/^commit-hash: //p')
export CI_RUSTC_COMMIT
echo "--- Restore build cache for rustc $CI_RUSTC_COMMIT"
restore mbx

# Fetch the pull request's base branch. Git has no connect timeout, and a
# stalled TLS handshake to GitHub once held a job for five minutes, so stop
# waiting after a minute. Callers treat a failure as "check everything".
fetch_base() {
  # Keep both off stdout: a caller may run this inside $(...), which would
  # otherwise wait for the watchdog's sleep to exit.
  git fetch --quiet --no-tags origin "+refs/heads/$1:refs/remotes/origin/$1" >&2 &
  local fetch=$! watchdog status=0
  (sleep 60 && kill "$fetch") >/dev/null 2>&1 &
  watchdog=$!
  wait "$fetch" || status=$?
  kill "$watchdog" 2>/dev/null || true
  wait "$watchdog" 2>/dev/null || true
  return "$status"
}

# RustSec changes without any commit here, so pull requests check advisories
# only when they touch dependencies. Branch builds always check them.
advisories_needed() {
  [[ ${BUILDKITE_PULL_REQUEST:-false} == false ]] && return 0
  local base=${BUILDKITE_PULL_REQUEST_BASE_BRANCH:-main}
  # The checkout may not have the base branch. If it cannot be fetched or
  # compared, check advisories anyway.
  fetch_base "$base" || return 0
  ! git diff --quiet "origin/$base...HEAD" -- ':(glob)**/Cargo.lock' ':(glob)**/Cargo.toml' deny.toml
}

# The publisher trusts final on the exact main commit, so branch builds install
# every approved row on both platforms. A pull request that leaves the install
# path alone installs only the rows it adds, plus a fixed sample. Print the
# merge base to compare against, or fail to check every row.
catalog_check_since() {
  [[ ${BUILDKITE_PULL_REQUEST:-false} == false ]] && return 1
  local branch=${BUILDKITE_PULL_REQUEST_BASE_BRANCH:-main} base
  fetch_base "$branch" || return 1
  base=$(git merge-base "origin/$branch" HEAD) || return 1
  # Code that fetches, verifies, relocates or selects rows, and this CI.
  git diff --quiet "$base" HEAD -- .buildkite Cargo.lock Cargo.toml mise.toml mise.lock src \
    catalog/build.py catalog/rows.py catalog/r2.py catalog/select.py catalog/check-platform.sh \
    examples/check_platform.rs crates/mise-pkg-core crates/mise-pkg-index crates/mise-pkg-store \
    crates/mise-pkg-relocate crates/mise-pkg-nix-runtime crates/mise-pkg-catalog crates/mise-pkg-cli ||
    return 1
  echo "$base"
}

args=()
if [[ $task == catalog:check ]]; then
  if since=$(catalog_check_since); then
    echo "Checking rows added since $since and a fixed sample"
    args=(--since "$since")
  else
    echo "Checking every approved row"
  fi
  # A step with parallelism splits each system's rows between its jobs.
  if ((${BUILDKITE_PARALLEL_JOB_COUNT:-1} > 1)); then
    args+=(--shard "$BUILDKITE_PARALLEL_JOB/$BUILDKITE_PARALLEL_JOB_COUNT")
  fi
fi

status=0
echo "+++ mise run $task"
mise run "$task" ${args[@]+"${args[@]}"} || status=$?
if [[ $task == lint && $status == 0 ]] && advisories_needed; then
  echo "+++ mise run advisories"
  mise run advisories || status=$?
fi

# A failed build still leaves valid caches. The registry scopes saves to this
# branch and skips keys it already has. On main, replace them so other branches
# restore current tools and builds.
echo "--- Save caches"
# Drop managed targets left by earlier jobs' checkouts and other stale state,
# so the saved mbx cache does not grow with every build that replaces it. Keep
# this checkout's target: the next job copies registry builds from it. Then
# cap the store, which otherwise grows to mbx's 20 GiB default and costs
# restore time in every later job. A build's working set is about 2 GiB on
# Linux and 3 GiB on macOS. mbx ranks recency coarsely, so leave headroom
# rather than trim to the working set.
case $(uname -s) in
  Darwin) budget=7GiB ;;
  *) budget=5GiB ;;
esac
mbx() { mise x mr-boxington -- mbx "$@"; }
mbx gc --max-size "$budget" || echo "mbx gc failed; saving the cache as it is"
mbx cache stats || true
caches=(cargo mise rustup mbx)
if [[ ${BUILDKITE_BRANCH:-} == main && ${BUILDKITE_PULL_REQUEST:-false} == false ]]; then
  cache save --force "${caches[@]}" || echo "Caches were not saved"
else
  cache save "${caches[@]}" || echo "Caches were not saved"
fi
exit "$status"
