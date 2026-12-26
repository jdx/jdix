#!/usr/bin/env bats

setup() {
  bats_require_minimum_version 1.12.0
  propose=(bash "$BATS_TEST_DIRNAME/../catalog/propose.sh")
  export RUNNER_TEMP="$BATS_TEST_TMPDIR" GITHUB_RUN_ID=12345
  export GITHUB_OUTPUT="$BATS_TEST_TMPDIR/output"
  mkdir -p "$RUNNER_TEMP/candidate"
  export GIT_AUTHOR_NAME=Fixture GIT_AUTHOR_EMAIL=fixture@example.com
  export GIT_COMMITTER_NAME="$GIT_AUTHOR_NAME" GIT_COMMITTER_EMAIL="$GIT_AUTHOR_EMAIL"
  export PATH="$RUNNER_TEMP/bin:$PATH"
  mkdir -p "$RUNNER_TEMP/bin" "$RUNNER_TEMP/repo/catalog"
  cd "$RUNNER_TEMP/repo" || return 1
  git -c init.templateDir= init --quiet --object-format=sha1 --initial-branch=main
  git config core.hooksPath /dev/null
  printf '{"sha256":"1111111111111111111111111111111111111111111111111111111111111111"}\n' > catalog/review.json
  printf '{"sha256":"2222222222222222222222222222222222222222222222222222222222222222"}\n' > "$RUNNER_TEMP/candidate/review.json"
  git add catalog/review.json
  git commit --quiet --no-gpg-sign -m 'Initial pins'
  GITHUB_SHA=$(git rev-parse HEAD)
  export GITHUB_SHA

  cat > "$RUNNER_TEMP/bin/gh" <<'GH'
#!/usr/bin/env bash
set -euo pipefail

field() {
  local name=$1 argument
  shift
  for argument; do
    if [[ "$argument" == "$name="* ]]; then
      printf '%s\n' "${argument#*=}"
      return
    fi
  done
  return 1
}

if [[ $1 == pr && $2 == create ]]; then
  [[ ${FAIL_STEP:-} != pr ]] || exit 1
  shift 2
  body=-
  for ((i = 1; i < $#; i++)); do
    if [[ ${!i} == --body-file ]]; then j=$((i + 1)); body=${!j}; fi
  done
  while [[ $1 != --head ]]; do shift; done
  git show-ref --verify --quiet "refs/heads/$2"
  if [[ $body == - ]]; then cat > "$RUNNER_TEMP/body"; else cp "$body" "$RUNNER_TEMP/body"; fi
  printf '%s\n' "$2" > "$RUNNER_TEMP/open-pr"
  echo https://github.com/jdx/jdix/pull/2
  exit 0
fi
if [[ $1 == pr && $2 == close ]]; then
  printf '%s\n' "$3" > "$RUNNER_TEMP/closed"
  exit 0
fi

[[ $1 == api ]]
shift
method=GET
if [[ $1 == --method ]]; then
  method=$2
  shift 2
fi
endpoint=${1#repos/jdx/jdix/}
shift
case "$method $endpoint" in
  'GET pulls')
    # A racing proposal from the other workflow appears after this one is created.
    if [[ -f "$RUNNER_TEMP/open-pr" ]]; then
      [[ ! -f "$RUNNER_TEMP/racer" ]] || cat "$RUNNER_TEMP/racer"
      echo 2
    fi
    ;;
  'GET git/ref/heads/main') git rev-parse refs/heads/main ;;
  'POST git/trees')
    export GIT_INDEX_FILE="$RUNNER_TEMP/fake-index"
    git read-tree "$(field base_tree "$@")"
    path=$(field 'tree[][path]' "$@")
    mode=$(field 'tree[][mode]' "$@")
    content=$(field 'tree[][content]' "$@")
    blob=$(git hash-object -w "${content#@}")
    git update-index --cacheinfo "$mode,$blob,$path"
    git write-tree
    ;;
  'GET git/matching-refs/'*)
    git show-ref --verify --hash "refs/${endpoint#git/matching-refs/}" 2>/dev/null || :
    ;;
  'POST git/commits')
    echo commit >> "$RUNNER_TEMP/commits"
    git commit-tree "$(field tree "$@")" -p "$(field 'parents[]' "$@")" -m "$(field message "$@")"
    ;;
  'GET git/commits/'*) git show -s --format='%T%x09%P' "${endpoint#git/commits/}" ;;
  'POST git/refs')
    git update-ref "$(field ref "$@")" "$(field sha "$@")" ''
    [[ ${FAIL_STEP:-} != ref ]]
    ;;
  *) printf 'Unexpected gh request: %s %s\n' "$method" "$endpoint" >&2; exit 1 ;;
esac
GH
  chmod +x "$RUNNER_TEMP/bin/gh"
}

proposal_ref() {
  git for-each-ref --format='%(refname)' 'refs/heads/codex/nix-index-rows-*'
}

@test "retry resumes after GitHub creates the ref but the response is lost" {
  run -1 env FAIL_STEP=ref "${propose[@]}"
  ref=$(proposal_ref)
  head=$(git rev-parse "$ref")
  [ "$(git rev-parse "$head^")" = "$GITHUB_SHA" ]
  [ "$(git diff-tree --no-commit-id --name-only -r "$head")" = catalog/review.json ]
  git show "$head:catalog/review.json" | cmp "$RUNNER_TEMP/candidate/review.json" -

  printf '| jq | — | [rows](https://nix.jdx.dev/rows/tools/x.json) |\n' >"$RUNNER_TEMP/changes.md"
  run -0 "${propose[@]}"
  [ "$(cat "$GITHUB_OUTPUT")" = "number=2"$'\n'"head=$head" ]
  : >"$GITHUB_OUTPUT"
  grep -Fq 'This needs a manual review and merge.' "$RUNNER_TEMP/body"
  [ "$(cat "$RUNNER_TEMP/open-pr")" = "${ref#refs/heads/}" ]
  grep -Fxq '| jq | — | [rows](https://nix.jdx.dev/rows/tools/x.json) |' "$RUNNER_TEMP/body"
  grep -Fq "https://nix.jdx.dev/rows/roots/$(jq -r .sha256 catalog/review.json).json" "$RUNNER_TEMP/body"
  grep -Fq "https://nix.jdx.dev/rows/roots/$(jq -r .sha256 "$RUNNER_TEMP/candidate/review.json").json" "$RUNNER_TEMP/body"
  grep -Fq "actions/runs/$GITHUB_RUN_ID" "$RUNNER_TEMP/body"
  [ "$(git rev-parse "$ref")" = "$head" ]
  [ "$(cat "$RUNNER_TEMP/commits")" = commit ]

  run -0 "${propose[@]}"
  [ "$output" = 'A catalog proposal is already open: #2' ]
  [ ! -s "$GITHUB_OUTPUT" ]

  run -0 "${propose[@]}" --open
  [ "$output" = 2 ]
  [ ! -f "$RUNNER_TEMP/closed" ]
}

@test "a proposal that lost a race with the other workflow closes itself" {
  echo 1 > "$RUNNER_TEMP/racer"
  run -0 "${propose[@]}"
  [ "$(cat "$RUNNER_TEMP/closed")" = 2 ]
  [[ $output == *'Closed #2 in favor of #1.'* ]]
  [ ! -s "$GITHUB_OUTPUT" ]

  rm "$RUNNER_TEMP/closed" "$RUNNER_TEMP/open-pr"
  echo 3 > "$RUNNER_TEMP/racer"
  printf '{"sha256":"3333333333333333333333333333333333333333333333333333333333333333"}\n' > "$RUNNER_TEMP/candidate/review.json"
  run -0 "${propose[@]}"
  [ ! -f "$RUNNER_TEMP/closed" ]
}

@test "a routine proposal says that it merges itself" {
  run -0 env PROPOSAL_ROUTINE=true "${propose[@]}"
  grep -Fq 'This only bumps versions of approved tools.' "$RUNNER_TEMP/body"
  run ! grep -Fq 'manual review' "$RUNNER_TEMP/body"
}

@test "a new-tool proposal uses its own prefix, title and body" {
  printf 'Adds **1 tools**\n' > "$RUNNER_TEMP/new-body.md"
  run -0 env PROPOSAL_PREFIX=codex/nix-catalog-new PROPOSAL_TITLE='feat(catalog): new tools' \
    PROPOSAL_BODY="$RUNNER_TEMP/new-body.md" "${propose[@]}"
  branch=$(cat "$RUNNER_TEMP/open-pr")
  [[ $branch == codex/nix-catalog-new-$GITHUB_SHA-* ]]
  cmp "$RUNNER_TEMP/new-body.md" "$RUNNER_TEMP/body"
  [ -z "$(proposal_ref)" ]

  run -1 env PROPOSAL_PREFIX=feature/x "${propose[@]}"
  [[ $output == *'unexpected proposal prefix'* ]]
}

@test "a changed candidate can be proposed after a failed PR request" {
  run -1 env FAIL_STEP=pr "${propose[@]}"
  stale_ref=$(proposal_ref)
  stale_head=$(git rev-parse "$stale_ref")
  printf '{"sha256":"3333333333333333333333333333333333333333333333333333333333333333"}\n' > "$RUNNER_TEMP/candidate/review.json"

  run -0 "${propose[@]}"
  branch=$(cat "$RUNNER_TEMP/open-pr")
  [ "$branch" != "${stale_ref#refs/heads/}" ]
  [ "$(git rev-parse "$stale_ref")" = "$stale_head" ]
  git show "$branch:catalog/review.json" | cmp "$RUNNER_TEMP/candidate/review.json" -
}

@test "a maintainer change on a proposal ref prevents automatic reuse" {
  run -1 env FAIL_STEP=pr "${propose[@]}"
  ref=$(proposal_ref)
  head=$(git rev-parse "$ref")
  maintainer_head=$(git commit-tree "$(git rev-parse "$head^{tree}")" -p "$head" -m 'Maintainer change')
  git update-ref "$ref" "$maintainer_head" "$head"

  run -1 "${propose[@]}"
  [[ "$output" == *'contains unexpected changes.' ]]
  [ "$(git rev-parse "$ref")" = "$maintainer_head" ]
  [ ! -f "$RUNNER_TEMP/open-pr" ]
}

@test "unchanged review needs no proposal" {
  cp catalog/review.json "$RUNNER_TEMP/candidate/review.json"
  run -0 "${propose[@]}"
  [ "$output" = "No new releases." ]
  [ -z "$(proposal_ref)" ]
}

@test "refuse a malformed candidate before creating its branch" {
  printf '{"sha256":"../stable"}\n' > "$RUNNER_TEMP/candidate/review.json"
  run ! "${propose[@]}"
  [ -z "$(proposal_ref)" ]
}

@test "a list continues on a newer main only after its own check, and never skips quietly" {
  export PROPOSAL_LISTED=true PROPOSAL_PREFIX=codex/nix-catalog-new
  export PROPOSAL_TITLE="feat(catalog): add uv" PROPOSAL_BODY="$RUNNER_TEMP/sheet.md"
  echo sheet > "$PROPOSAL_BODY"
  # The real check has its own tests. Keep the stand-in out of the commits.
  printf 'import os\ndef check_unmoved():\n    if "MOVED" in os.environ:\n        raise SystemExit("main changed catalog/")\n' \
    > catalog/refresh.py
  git commit --quiet --no-gpg-sign --allow-empty -m 'Newer main'
  run ! env -u PROPOSAL_LISTED "${propose[@]}"
  run -1 env MOVED=1 "${propose[@]}"
  [ ! -f "$RUNNER_TEMP/commits" ]

  run -0 "${propose[@]}"
  ref=$(git for-each-ref --format='%(refname)' 'refs/heads/codex/nix-catalog-new-*')
  [ "$(git rev-parse "$ref^")" = "$GITHUB_SHA" ]
  [ "$(git log -1 --format=%s "$ref")" = "$PROPOSAL_TITLE" ]
  [ "$(cat "$RUNNER_TEMP/body")" = sheet ]

  run -1 "${propose[@]}"
  [ "$output" = 'A catalog proposal is already open: #2' ]
}
