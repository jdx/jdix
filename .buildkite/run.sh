#!/usr/bin/env bash
# Runs one mise task on a Buildkite hosted agent, with cached tools and builds.
# Usage: bash .buildkite/run.sh <task>
set -euo pipefail
task=$1

caches=(cargo mise mbx)
[[ $(uname -s) == Darwin ]] && caches+=(rustup)
cache_args=(--registry mise-pkg)
for name in "${caches[@]}"; do
  cache_args+=(--name "$name")
done

echo "--- Restore caches"
buildkite-agent cache restore "${cache_args[@]}" || echo "Continuing with cold caches"

echo "--- Bootstrap"
# shellcheck source=.buildkite/bootstrap.sh
source .buildkite/bootstrap.sh
mise install
if [[ $task == lint ]] && ! { rustfmt --version && cargo-clippy --version; }; then
  echo "Lint needs the rustfmt and clippy components of the agent's Rust." >&2
  exit 1
fi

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
[[ ${BUILDKITE_BRANCH:-} == main && ${BUILDKITE_PULL_REQUEST:-false} == false ]] && cache_args+=(--force)
buildkite-agent cache save "${cache_args[@]}" || echo "Caches were not saved"
exit "$status"
