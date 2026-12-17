#!/usr/bin/env bats

setup() {
  bats_require_minimum_version 1.12.0
  propose=(bash "$BATS_TEST_DIRNAME/../catalog/propose.sh")
  export RUNNER_TEMP="$BATS_TEST_TMPDIR"
  export GIT_AUTHOR_NAME=Fixture GIT_AUTHOR_EMAIL=fixture@example.com
  export GIT_COMMITTER_NAME="$GIT_AUTHOR_NAME" GIT_COMMITTER_EMAIL="$GIT_AUTHOR_EMAIL"
  export PATH="$RUNNER_TEMP/bin:$PATH"
  mkdir -p "$RUNNER_TEMP/bin" "$RUNNER_TEMP/repo/catalog"
  cd "$RUNNER_TEMP/repo" || return 1
  git -c init.templateDir= init --quiet --object-format=sha1 --initial-branch=main
  git config core.hooksPath /dev/null
  printf '{"version":1}\n' > catalog/approved.json
  printf '{"version":2}\n' > "$RUNNER_TEMP/proposed.json"
  git add catalog/approved.json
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
  while [[ $1 != --head ]]; do shift; done
  git show-ref --verify --quiet "refs/heads/$2"
  printf '%s\n' "$2" > "$RUNNER_TEMP/open-pr"
  exit 0
fi

[[ $1 == api ]]
shift
method=GET
if [[ $1 == --method ]]; then
  method=$2
  shift 2
fi
endpoint=${1#repos/jdx/mise-pkg/}
shift
case "$method $endpoint" in
  'GET pulls')
    [[ ! -f "$RUNNER_TEMP/open-pr" ]] || echo 1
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
  git for-each-ref --format='%(refname)' 'refs/heads/codex/nix-index-update-*'
}

@test "retry resumes after GitHub creates the ref but the response is lost" {
  run -1 env FAIL_STEP=ref "${propose[@]}"
  ref=$(proposal_ref)
  head=$(git rev-parse "$ref")
  [ "$(git rev-parse "$head^")" = "$GITHUB_SHA" ]
  [ "$(git diff-tree --no-commit-id --name-only -r "$head")" = catalog/approved.json ]
  git show "$head:catalog/approved.json" | cmp "$RUNNER_TEMP/proposed.json" -

  run -0 "${propose[@]}"
  [ "$(cat "$RUNNER_TEMP/open-pr")" = "${ref#refs/heads/}" ]
  [ "$(git rev-parse "$ref")" = "$head" ]
  [ "$(cat "$RUNNER_TEMP/commits")" = commit ]

  run -0 "${propose[@]}"
  [ "$output" = 'An index refresh is already open.' ]
}

@test "a changed candidate can be proposed after a failed PR request" {
  run -1 env FAIL_STEP=pr "${propose[@]}"
  stale_ref=$(proposal_ref)
  stale_head=$(git rev-parse "$stale_ref")
  printf '{"version":3}\n' > "$RUNNER_TEMP/proposed.json"

  run -0 "${propose[@]}"
  branch=$(cat "$RUNNER_TEMP/open-pr")
  [ "$branch" != "${stale_ref#refs/heads/}" ]
  [ "$(git rev-parse "$stale_ref")" = "$stale_head" ]
  git show "$branch:catalog/approved.json" | cmp "$RUNNER_TEMP/proposed.json" -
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
