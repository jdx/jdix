#!/usr/bin/env bash
# Runs one mise task on a Buildkite hosted agent, with cached tools and builds.
# Usage: bash .buildkite/run.sh <task>
set -euo pipefail
task=$1

# Fetch the pull request's base branch once. Git has no connect timeout, and a
# stalled TLS handshake to GitHub once held a job for five minutes, so stop
# waiting after a minute. Callers treat a failure as "check everything".
pr_base_fetched=0
pr_merge_base=
fetch_refs() {
  # Bound the fetch without leaving an orphaned sleep holding pipes open.
  python3 -I -c '
import subprocess, sys
try:
    raise SystemExit(subprocess.run(sys.argv[1:], timeout=60, stdout=subprocess.DEVNULL).returncode)
except subprocess.TimeoutExpired:
    raise SystemExit(124)
' git fetch --quiet --no-tags origin "$1"
}
ensure_pr_base() {
  [[ ${BUILDKITE_PULL_REQUEST:-false} == false ]] && return 1
  if ((pr_base_fetched == 0)); then
    pr_base_fetched=1
    local branch=${BUILDKITE_PULL_REQUEST_BASE_BRANCH:-main}
    if fetch_refs "+refs/heads/$branch:refs/remotes/origin/$branch"; then
      pr_merge_base=$(git merge-base "origin/$branch" HEAD 2>/dev/null || true)
    fi
  fi
  [[ -n $pr_merge_base ]]
}

# True when a pull request only edits documentation files. src/lib.rs embeds
# the root README.md for doc-tests, so test jobs still run when README.md
# changes; catalog:check never runs doc-tests and skips it too.
pr_only_docs() {
  local allow_root_readme=${1:-0} changed file count=0
  ensure_pr_base || return 1
  # Disable rename detection so moving code into docs/ or *.md still reports
  # the removed source path and never skips tests or catalog checks.
  changed=$(git diff --no-renames --name-only "$pr_merge_base" HEAD) || return 1
  while IFS= read -r file; do
    [[ -n $file ]] || continue
    count=$((count + 1))
    case $file in
      README.md)
        ((allow_root_readme)) || return 1
        ;;
      docs/* | *.md) ;;
      *) return 1 ;;
    esac
  done <<<"$changed"
  ((count > 0))
}

# Paths that fetch, verify, relocate or select catalog rows, plus this CI.
# A pull request that touches none of these and leaves catalog/review.json
# alone skips catalog:check; touching only catalog/review.json checks the
# changed rows plus a sample; touching any of these checks every row.
catalog_install_paths=(
  .buildkite Cargo.lock Cargo.toml mise.toml mise.lock src
  catalog/build.py catalog/rows.py catalog/r2.py catalog/select.py catalog/check-platform.sh
  examples/check_platform.rs crates/jdix-core crates/jdix-index crates/jdix-store
  crates/jdix-relocate crates/jdix-nix-runtime crates/jdix-catalog crates/mise-pkg-cli
)

pr_catalog_unchanged() {
  ensure_pr_base || return 1
  git diff --no-renames --quiet "$pr_merge_base" HEAD -- catalog/review.json "${catalog_install_paths[@]}"
}

# Skip heavy test jobs on docs-only pull requests, and skip catalog:check on
# pull requests that touch neither catalog/review.json nor the install path,
# before restoring caches or bootstrapping tools. Branch builds always run in full.
case $task in
  test | test:cargo)
    if pr_only_docs 0; then
      echo "Skipping $task on docs-only pull request"
      exit 0
    fi
    ;;
  catalog:check)
    if pr_catalog_unchanged; then
      echo "Skipping $task: no catalog or install-path changes"
      exit 0
    fi
    ;;
esac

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

# Lightweight fingerprint of files under the given directories. Used to skip
# --force cache re-uploads on main when a step downloaded or compiled nothing.
dir_fingerprint() {
  python3 -I -c '
import os, sys
count = 0
total = 0
for root in sys.argv[1:]:
    if not os.path.isdir(root):
        continue
    for base, _, files in os.walk(root):
        for name in files:
            try:
                st = os.lstat(os.path.join(base, name))
            except OSError:
                continue
            count += 1
            total += st.st_size
print(f"{count}:{total}")
' "$@" 2>/dev/null || echo "unknown"
}
mbx() { mise x mr-boxington -- mbx "$@"; }
mbx_fingerprint() {
  mbx cache stats --json 2>/dev/null | python3 -I -c '
import json, sys
d = json.load(sys.stdin)
print("{}:{}:{}".format(d["objects"], d["action_results"], d["total_bytes"]))
' 2>/dev/null || echo "unknown"
}

echo "--- Restore tool caches"
restore cargo mise rustup
cargo_before=$(dir_fingerprint /tmp/mise-pkg-ci/cargo/registry/cache /tmp/mise-pkg-ci/cargo/git/db)
mise_before=$(dir_fingerprint /tmp/mise-pkg-ci/mise)

echo "--- Bootstrap"
# shellcheck source=.buildkite/bootstrap.sh
source .buildkite/bootstrap.sh
# Install only what this task runs, so a failed install of an unrelated tool
# (communique, hk) cannot stop it. mise run and mise x would otherwise install
# every tool in mise.toml first. The cargo wrapper needs mr-boxington.
case $task in
  lint) tools=(mr-boxington cargo-deny arbitre shellcheck github:obi1kenobi/cargo-semver-checks) ;;
  test) tools=(mr-boxington bats cargo-nextest) ;;
  test:cargo) tools=(mr-boxington cargo-nextest) ;;
  catalog:check) tools=(mr-boxington) ;;
  *)
    echo "No CI tool list for task $task" >&2
    exit 1
    ;;
esac
export MISE_TASK_RUN_AUTO_INSTALL=0 MISE_EXEC_AUTO_INSTALL=0
mise install "${tools[@]}"

# mbx results only apply to the compiler that produced them. Key the cache on
# it, so a new stable release starts a new entry instead of reusing a stale one.
echo "--- Restore build cache for rustc $CI_RUSTC_COMMIT"
restore mbx
mbx_before=$(mbx_fingerprint)

# RustSec changes without any commit here, so pull requests check advisories
# only when they touch dependencies. Branch builds always check them.
advisories_needed() {
  [[ ${BUILDKITE_PULL_REQUEST:-false} == false ]] && return 0
  # The checkout may not have the base branch. If it cannot be fetched or
  # compared, check advisories anyway.
  ensure_pr_base || return 0
  ! git diff --quiet "$pr_merge_base" HEAD -- ':(glob)**/Cargo.lock' ':(glob)**/Cargo.toml' deny.toml
}

# The publisher trusts final on the exact main commit, so branch builds install
# every approved row on both platforms. A pull request that leaves the install
# path alone installs only the rows it adds, plus a fixed sample. Print the
# merge base to compare against, or fail to check every row.
catalog_check_since() {
  ensure_pr_base || return 1
  # Code that fetches, verifies, relocates or selects rows, and this CI.
  git diff --no-renames --quiet "$pr_merge_base" HEAD -- "${catalog_install_paths[@]}" ||
    return 1
  echo "$pr_merge_base"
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

# The API check compares with the newest release tag, which a reused checkout
# may not have. An older tag could report breaks that were already released.
if [[ $task == lint ]]; then
  echo "--- Fetch release tags"
  fetch_refs '+refs/tags/v*:refs/tags/v*'
fi

case $task in
  # A test that lacks something here fails instead of stopping early.
  test | test:cargo) export JDIX_TEST_REQUIRE_SETUP=1 ;;
esac
# The Linux agent runs as root, which may read and write everything, so many
# tests do nothing for it. Another user runs them, and root only a few.
as_user=()
if [[ $task == test && $(uname -s) == Linux && $(id -u) == 0 ]]; then
  echo "--- Hand the checkout to another user"
  useradd --create-home tester
  chown -R tester: . /tmp/mise-pkg-ci
  # pasta needs it, and not every container has it.
  if [[ ! -e /dev/net/tun ]]; then
    mkdir -p /dev/net
    mknod -m 666 /dev/net/tun c 10 200 || echo "Cannot create /dev/net/tun"
  fi
  # Some sandbox tests fail if this is a tmpfs.
  as_user=(setpriv --reuid tester --regid tester --init-groups
    env HOME=/home/tester USER=tester LOGNAME=tester TMPDIR=/var/tmp)
  echo "--- Can Bubblewrap make a sandbox here?"
  bash .buildkite/sandbox-diagnosis.sh
  "${as_user[@]}" bash .buildkite/sandbox-diagnosis.sh
fi

status=0
echo "+++ mise run $task"
${as_user[@]+"${as_user[@]}"} mise run "$task" ${args[@]+"${args[@]}"} || status=$?
if ((${#as_user[@]})); then
  echo "+++ mise run test:root"
  TMPDIR=/var/tmp mise run test:root || status=$?
fi
if [[ $task == lint && $status == 0 ]] && advisories_needed; then
  echo "+++ mise run advisories"
  mise run advisories || status=$?
fi

# A failed build still leaves valid caches. Parallel shards share the same step
# key, so let shard 0 handle saving to avoid duplicate uploads and races.
if ((${BUILDKITE_PARALLEL_JOB:-0} > 0)); then
  echo "--- Save caches (skipped on parallel shard $BUILDKITE_PARALLEL_JOB)"
  exit "$status"
fi

echo "--- Save caches"
# Drop managed targets left by earlier jobs' checkouts and other stale state,
# so the saved mbx cache does not grow with every build that replaces it. Keep
# this checkout's target: the next job copies registry builds from it. mbx 2.4+
# protects objects reached by live checkouts' latest build receipts when
# trimming, so per-step caps can stay close to each task's working set.
case "$(uname -s):$task" in
  Darwin:*) budget=4GiB ;;
  *:catalog:check | *:lint) budget=2GiB ;;
  *) budget=3GiB ;;
esac
cargo_after=$(dir_fingerprint "$CARGO_HOME/registry/cache" "$CARGO_HOME/git/db")
mise_after=$(dir_fingerprint "$MISE_DATA_DIR")

mbx gc --max-size "$budget" || echo "mbx gc failed; saving the cache as it is"
# Measure after GC so trimming an oversized restored cache still updates main.
mbx_after=$(mbx_fingerprint)
mbx cache stats || true

# On main, force-replace only caches that actually changed during this job so
# unchanged lockfile/toolchain/build caches skip uploading in ~1s. Other caches
# are still passed without --force so missing keys are populated.
is_main=0
if [[ ${BUILDKITE_BRANCH:-} == main && ${BUILDKITE_PULL_REQUEST:-false} == false ]]; then
  is_main=1
fi
save_caches=()
force_caches=()
queue_cache() {
  local name=$1 changed=$2 allow_force=${3:-1}
  if ((is_main && changed && allow_force)); then
    force_caches+=("$name")
  else
    save_caches+=("$name")
  fi
}

cargo_changed=1
[[ $cargo_before != unknown && $cargo_before == "$cargo_after" ]] && cargo_changed=0
mise_changed=1
[[ $mise_before != unknown && $mise_before == "$mise_after" ]] && mise_changed=0
mbx_changed=1
[[ $mbx_before != unknown && $mbx_before == "$mbx_after" ]] && mbx_changed=0

queue_cache cargo "$cargo_changed"
queue_cache mise "$mise_changed"
queue_cache mbx "$mbx_changed"

# rustup is shared across all steps on an OS. Skip saving it completely when
# the restored toolchain was unchanged; when a new stable arrives, let one
# primary step per OS force-replace it while other steps only populate misses.
# A task can add to the toolchain, such as lint's FreeBSD target, after
# bootstrap compared it.
[[ $(rustup_fingerprint "$ci_dir/rustup") == "$rustup_after" ]] || CI_RUSTUP_CHANGED=1
if ((${CI_RUSTUP_CHANGED:-1})); then
  rustup_primary=0
  case "$(uname -s):$task" in
    Darwin:test:cargo | Linux:lint) rustup_primary=1 ;;
  esac
  queue_cache rustup 1 "$rustup_primary"
fi

if ((${#force_caches[@]})); then
  cache save --force "${force_caches[@]}" || echo "Caches were not saved"
fi
if ((${#save_caches[@]})); then
  cache save "${save_caches[@]}" || echo "Caches were not saved"
fi
exit "$status"
