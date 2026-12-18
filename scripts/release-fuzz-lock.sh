#!/usr/bin/env bash
# release-plz updates the root lockfile. The fuzz targets have an independent
# lockfile with path dependencies that inherit the new workspace version.
set -euo pipefail

branch=$(jq -er 'select(.base_branch == "main") | .head_branch' <<<"$RELEASE_PR")
[[ "$branch" == release-plz-* ]] && git check-ref-format "refs/heads/$branch" || exit 1
git fetch --no-tags origin "refs/heads/$branch"
head=$(git rev-parse FETCH_HEAD)
# Only the generated release commit on the main revision we checked out.
if [[ $(git show -s --format=%P "$head") != "$MAIN_SHA" ]]; then
  echo "::error::Release branch no longer points at the generated release commit"
  exit 1
fi

work=$(mktemp -d "$RUNNER_TEMP/release.XXXXXXXX")
git archive "$head" | tar -xf - -C "$work"
cd "$work"
cp fuzz/Cargo.lock before.lock
cargo update --workspace --manifest-path fuzz/Cargo.toml
cmp -s before.lock fuzz/Cargo.lock && exit 0

# GitHub checks the head again when creating the commit. Never overwrite
# concurrent changes or push to the branch if it has been deleted.
jq -n --arg repo "$GITHUB_REPOSITORY" --arg branch "$branch" --arg head "$head" \
  --arg contents "$(base64 -w0 fuzz/Cargo.lock)" '{
    query: "mutation($input: CreateCommitOnBranchInput!) { createCommitOnBranch(input: $input) { commit { oid } } }",
    variables: {input: {
      branch: {repositoryNameWithOwner: $repo, branchName: $branch},
      expectedHeadOid: $head,
      message: {headline: "chore: sync fuzz lockfile with released crates"},
      fileChanges: {additions: [{path: "fuzz/Cargo.lock", contents: $contents}]}
    }}
  }' > "$RUNNER_TEMP/fuzz-lock-commit.json"
