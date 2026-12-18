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
  lint) tools=(mr-boxington cargo-deny jactionlint) ;;
  test) tools=(mr-boxington bats) ;;
  test:cargo) tools=(mr-boxington) ;;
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

# RustSec changes without any commit here, so pull requests check advisories
# only when they touch dependencies. Branch builds always check them.
advisories_needed() {
  [[ ${BUILDKITE_PULL_REQUEST:-false} == false ]] && return 0
  local base=${BUILDKITE_PULL_REQUEST_BASE_BRANCH:-main}
  # The checkout may not have the base branch. If it cannot be fetched or
  # compared, check advisories anyway.
  git fetch --quiet --no-tags origin "+refs/heads/${base}:refs/remotes/origin/${base}" || return 0
  ! git diff --quiet "origin/$base...HEAD" -- ':(glob)**/Cargo.lock' ':(glob)**/Cargo.toml' deny.toml
}

# The publisher trusts final on the exact main commit. Always validate that
# tree on both platforms, even when one push contains several commits.
catalog_check_needed() {
  [[ ${BUILDKITE_PULL_REQUEST:-false} == false ]] && return 0
  local branch=${BUILDKITE_PULL_REQUEST_BASE_BRANCH:-main}
  git fetch --quiet --no-tags origin "+refs/heads/${branch}:refs/remotes/origin/${branch}" || return 0
  local base="origin/$branch...HEAD"
  ! git diff --quiet "$base" -- catalog/review.json catalog/build.py catalog/rows.py catalog/r2.py catalog/check-platform.sh examples/check_platform.rs
}

status=0
echo "+++ mise run $task"
mise run "$task" || status=$?
if [[ $task == test* && $status == 0 ]] && catalog_check_needed; then
  echo "+++ Check approved Nix installs"
  mise run catalog:check || status=$?
fi
if [[ $task == lint && $status == 0 ]] && advisories_needed; then
  echo "+++ mise run advisories"
  mise run advisories || status=$?
fi

# A failed build still leaves valid caches. The registry scopes saves to this
# branch and skips keys it already has. On main, replace them so other branches
# restore current tools and builds.
echo "--- Save caches"
# Drop managed targets left by earlier jobs' checkouts and other stale state,
# so the saved mbx cache does not grow with every build that replaces it.
mise x mr-boxington -- mbx gc || echo "mbx gc failed; saving the cache as it is"
caches=(cargo mise rustup mbx)
if [[ ${BUILDKITE_BRANCH:-} == main && ${BUILDKITE_PULL_REQUEST:-false} == false ]]; then
  cache save --force "${caches[@]}" || echo "Caches were not saved"
else
  cache save "${caches[@]}" || echo "Caches were not saved"
fi
exit "$status"
