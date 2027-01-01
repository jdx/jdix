#!/usr/bin/env bash
# Wait until Buildkite's `final` check has passed on a release commit.
# Used by release-plz.yml. Fails as soon as waiting longer can't help.
set -euo pipefail

# Only a check of Buildkite's own app counts. If the CI provider changes, update
# this and the required check on main together.
app=805657
commit=${1:-}
repo=${GITHUB_REPOSITORY:?}
pause=${WAIT_SECONDS:-60}
# Most of a CI run, and the time that Buildkite may need to start one.
tries=${WAIT_TRIES:-90}

fail() {
  echo "::error::$1"
  exit 1
}

[[ $commit =~ ^[0-9a-f]{40}$ ]] || fail "expected a full commit hash, got: $commit"

errors=0
for ((try = 1; try <= tries; try++)); do
  # A failed request says nothing about the check, but must not wait forever.
  if answer=$(gh api "repos/$repo/commits/$commit/check-runs?check_name=final&filter=latest&per_page=100") &&
    state=$(jq -er --argjson app "$app" --arg commit "$commit" '
      [.check_runs[] | select(.app.id == $app and .name == "final" and .head_sha == $commit)
        | .conclusion // "pending"]
      | if length == 0 or any(. == "pending") then "pending"
        elif all(. == "success") then "success"
        else map(select(. != "success"))[0] end' <<<"$answer"); then
    errors=0
  else
    errors=$((errors + 1))
    ((errors < 5)) || fail "can't read the checks of $commit"
    state="unknown, because GitHub didn't answer"
  fi
  case $state in
    success)
      echo "final has passed on $commit"
      exit 0
      ;;
    pending | unknown*) echo "$(date -u +%H:%M) final is $state" ;;
    *) fail "final ended as $state on $commit. Repeat it on Buildkite and then this job, or merge a fix into main and run start-release.yml with replace" ;;
  esac
  ((try == tries)) || sleep "$pause"
done
fail "final hasn't finished on $commit. Look at the build on Buildkite, and then repeat this job"
