#!/usr/bin/env bash
# Runs one mise task on a Buildkite hosted agent, with cached tools and builds.
# Usage: bash .buildkite/run.sh <task>
set -euo pipefail
task=$1

cache_names() {
  local name
  for name; do
    printf -- '--name\n%s\n' "$name"
  done
}
restore() {
  local args
  mapfile -t args < <(cache_names "$@")
  buildkite-agent cache restore --registry mise-pkg "${args[@]}" || echo "Continuing without cached $*"
}

echo "--- Restore tool caches"
restore cargo mise rustup

echo "--- Bootstrap"
# shellcheck source=.buildkite/bootstrap.sh
source .buildkite/bootstrap.sh
mise install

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
  ! git diff --quiet "origin/$base...HEAD" -- Cargo.lock ':(glob)**/Cargo.toml' deny.toml
}

status=0
echo "+++ mise run $task"
mise run "$task" || status=$?
if [[ $task == lint && $status == 0 ]] && advisories_needed; then
  echo "+++ mise run advisories"
  mise run advisories || status=$?
fi

# A failed build still leaves valid caches. The registry scopes saves to this
# branch and skips keys it already has. On main, replace them so other branches
# restore current tools and builds.
echo "--- Save caches"
mapfile -t save_args < <(cache_names cargo mise rustup mbx)
[[ ${BUILDKITE_BRANCH:-} == main && ${BUILDKITE_PULL_REQUEST:-false} == false ]] && save_args+=(--force)
buildkite-agent cache save --registry mise-pkg "${save_args[@]}" || echo "Caches were not saved"
exit "$status"
