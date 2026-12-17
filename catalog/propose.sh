#!/usr/bin/env bash
# Create a single review branch. Never force-push over a maintainer's changes.
set -euo pipefail
file=catalog/approved.json
candidate="$RUNNER_TEMP/proposed.json"
test -s "$candidate"
if cmp -s "$file" "$candidate"; then
  echo "No new releases."
  exit 0
fi
branch=codex/nix-index-update
if [[ -n $(gh pr list --state open --base main --head "$branch" --json number --jq '.[].number') ]]; then
  echo "An index refresh is already open."
  exit 0
fi
# Do not replace a stale branch, or base a proposal on a different main.
repo=repos/jdx/mise-pkg
test "$(gh api "$repo/git/ref/heads/main" --jq .object.sha)" = "$GITHUB_SHA"
git check-ref-format "refs/heads/$branch"
gh api --method POST "$repo/git/refs" -f ref="refs/heads/$branch" -f sha="$GITHUB_SHA" >/dev/null
gh api --method PUT "$repo/contents/$file" -f branch="$branch" \
  -f message="chore: refresh Nix catalog candidates" -f sha="$(git rev-parse "HEAD:$file")" \
  -f content="$(base64 -w0 "$candidate")" >/dev/null
gh pr create --head "$branch" --base main --title "chore: refresh Nix catalog candidates" --body-file - <<'BODY'
New upstream versions are available for tools in the Nix index. The diff shows each proposed source revision, version and store path. Both native Buildkite jobs must install their outputs before approval. The daily publisher uses only approved pins on main.

*AI-assisted — Tool: Codex; model: OpenAI/GPT-6; version: unavailable.*
BODY
