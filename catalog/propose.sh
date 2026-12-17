#!/usr/bin/env bash
# Open one review at a time from an immutable proposal branch.
set -euo pipefail
file=catalog/review.json
candidate="$RUNNER_TEMP/candidate/review.json"
test -s "$candidate"
if cmp -s "$file" "$candidate"; then
  echo "No new releases."
  exit 0
fi
before=$(jq -er '.sha256 | select(test("^[0-9a-f]{64}$"))' "$file")
after=$(jq -er '.sha256 | select(test("^[0-9a-f]{64}$"))' "$candidate")
repository=jdx/mise-pkg
repo="repos/$repository"
prefix=codex/nix-index-update
title="chore: refresh Nix catalog candidates"
open=$(gh api --method GET "$repo/pulls" --paginate -f state=open -f base=main -f per_page=100 \
  --jq ".[] | select(.head.repo.full_name == \"$repository\" and (.head.ref | test(\"^$prefix(-[0-9a-f]{40}-[0-9a-f]{40})?$\"))) | .number")
if [[ -n "$open" ]]; then
  echo "An index refresh is already open."
  exit 0
fi

test "$(gh api "$repo/git/ref/heads/main" --jq .object.sha)" = "$GITHUB_SHA"
base_tree=$(git rev-parse "$GITHUB_SHA^{tree}")
mode=$(git ls-tree "$GITHUB_SHA" -- "$file" | cut -d' ' -f1)
tree=$(gh api --method POST "$repo/git/trees" -f base_tree="$base_tree" \
  -f 'tree[][path]'="$file" -f 'tree[][mode]'="$mode" -f 'tree[][type]=blob' \
  -F 'tree[][content]'="@$candidate" --jq .sha)

# Publish the complete commit in one ref creation. An identical retry can
# resume at PR creation, while a new base or tree gets its own branch.
branch="$prefix-$GITHUB_SHA-$tree"
ref="refs/heads/$branch"
git check-ref-format "$ref"
head=$(gh api "$repo/git/matching-refs/heads/$branch" --jq ".[] | select(.ref == \"$ref\") | .object.sha")
if [[ -z "$head" ]]; then
  head=$(gh api --method POST "$repo/git/commits" -f message="$title" -f tree="$tree" \
    -f 'parents[]'="$GITHUB_SHA" --jq .sha)
  gh api --method POST "$repo/git/refs" -f ref="$ref" -f sha="$head" >/dev/null
elif [[ $(gh api "$repo/git/commits/$head" --jq '[.tree.sha, .parents[].sha] | @tsv') != "$tree"$'\t'"$GITHUB_SHA" ]]; then
  echo "Proposal branch $branch contains unexpected changes." >&2
  exit 1
fi

gh pr create --repo "$repository" --head "$branch" --base main --title "$title" --body-file - <<BODY
Review the [current rows](https://nix.jdx.dev/rows/$before.json) and [proposed rows](https://nix.jdx.dev/rows/$after.json) in the [discovery diff](https://github.com/$repository/actions/runs/$GITHUB_RUN_ID). Both native Buildkite jobs must verify and install the proposed outputs before approval. The daily publisher uses only the reviewed digest on main.

*AI-assisted — Tool: Codex; model: OpenAI/GPT-6; version: unavailable.*
BODY
