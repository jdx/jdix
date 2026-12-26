#!/usr/bin/env bash
# Open one review at a time from an immutable proposal branch. Release
# updates and new tools both change catalog/review.json, so neither opens
# while a proposal of either kind is open. PROPOSAL_PREFIX, PROPOSAL_TITLE
# and PROPOSAL_BODY (a Markdown file) select a new-tool proposal.
# PROPOSAL_LISTED=true says a maintainer listed the tools: fail rather than skip.
# PROPOSAL_ROUTINE=true says nix-index.yml will merge the proposal itself.
# With --open it only prints the number of an open proposal, if any.
set -euo pipefail
repository=jdx/jdix
repo="repos/$repository"
proposals() {
  gh api --method GET "$repo/pulls" --paginate -f state=open -f base=main -f per_page=100 \
    --jq ".[] | select(.head.repo.full_name == \"$repository\" and (.head.ref | test(\"^codex/nix-(index-rows|catalog-new)-[0-9a-f]{40}-[0-9a-f]{40}$\"))) | .number"
}
open=$(proposals)
if [[ ${1-} == --open ]]; then
  echo "$open"
  exit 0
fi
file=catalog/review.json
candidate="$RUNNER_TEMP/candidate/review.json"
test -s "$candidate"
if cmp -s "$file" "$candidate"; then
  echo "No new releases."
  exit 0
fi
before=$(jq -er '.sha256 | select(test("^[0-9a-f]{64}$"))' "$file")
after=$(jq -er '.sha256 | select(test("^[0-9a-f]{64}$"))' "$candidate")
prefix=${PROPOSAL_PREFIX:-codex/nix-index-rows}
title=${PROPOSAL_TITLE:-"chore: refresh Nix catalog candidates"}
case $prefix in
codex/nix-index-rows | codex/nix-catalog-new) ;;
*) echo "unexpected proposal prefix" >&2; exit 1 ;;
esac
if [[ -n "$open" ]]; then
  echo "A catalog proposal is already open: #$open"
  [[ ${PROPOSAL_LISTED:-} != true ]] || exit 1
  exit 0
fi

# A list of tools may continue on a newer main that leaves the catalog alone.
if [[ ${PROPOSAL_LISTED:-} == true ]]; then
  python3 -B -c 'from catalog.refresh import check_unmoved; check_unmoved()'
else
  test "$(gh api "$repo/git/ref/heads/main" --jq .object.sha)" = "$GITHUB_SHA"
fi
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

if [[ -n ${PROPOSAL_BODY:-} ]]; then
  url=$(gh pr create --repo "$repository" --head "$branch" --base main --title "$title" --body-file "$PROPOSAL_BODY")
else
  # The changed tools come from `python3 -m catalog.rows changes`, if run.
  body="$RUNNER_TEMP/proposal-body.md"
  if [[ ${PROPOSAL_ROUTINE:-} == true ]]; then
    review="This only bumps versions of approved tools. The same run verifies the changed Apple Silicon outputs, then sets this PR to merge once Buildkite verifies the Linux ones. If either check fails, it stays open for review."
  else
    review="This needs a manual review and merge. Buildkite verifies the changed Linux outputs. Apple Silicon outputs are verified before publishing."
  fi
  cat >"$body" <<BODY
Review the changes between the [current rows](https://nix.jdx.dev/rows/roots/$before.json) and [proposed rows](https://nix.jdx.dev/rows/roots/$after.json) in the [discovery run](https://github.com/$repository/actions/runs/$GITHUB_RUN_ID). $review The daily publisher uses only the digest on main.

BODY
  if [[ -s $RUNNER_TEMP/changes.md ]]; then
    cat "$RUNNER_TEMP/changes.md" >>"$body"
    echo >>"$body"
  fi
  echo "*AI-assisted — Tool: Codex; model: OpenAI/GPT-6; version: unavailable.*" >>"$body"
  url=$(gh pr create --repo "$repository" --head "$branch" --base main --title "$title" --body-file "$body")
fi
echo "$url"

# Both workflows open proposals inside the nix-catalog-proposal concurrency
# group, so they never race. If one ever runs outside it, whichever PR GitHub
# numbered first stays open and a later one closes itself.
number=${url##*/}
[[ $number =~ ^[0-9]+$ ]]
first=$(proposals | sort -n | head -n 1)
if [[ -n $first && $first != "$number" ]]; then
  gh pr close "$number" --repo "$repository" --comment "Closed: catalog proposal #$first opened first. The next run proposes again against the updated catalog."
  echo "Closed #$number in favor of #$first."
elif [[ -n ${GITHUB_OUTPUT:-} ]]; then
  printf 'number=%s\nhead=%s\n' "$number" "$head" >>"$GITHUB_OUTPUT"
fi
