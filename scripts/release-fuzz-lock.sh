#!/usr/bin/env bash
# release-plz updates the root lockfile. The fuzz targets have an independent
# lockfile with path dependencies that inherit the new workspace version.
set -euo pipefail

branch=$GITHUB_REF_NAME
head=$GITHUB_SHA
[[ "$branch" == release-plz-* && "$branch" != *-tmp-* ]] || exit 1
[[ $(git rev-parse HEAD) == "$head" ]] || exit 1
git diff --quiet HEAD -- fuzz/Cargo.lock || exit 1

cargo update --workspace --manifest-path fuzz/Cargo.toml
git diff --quiet HEAD -- fuzz/Cargo.lock && exit 0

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
