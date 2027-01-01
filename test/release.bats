#!/usr/bin/env bats
# scripts/wait-for-final.sh against a stand-in for gh, so nothing reaches GitHub.

setup() {
  script="$BATS_TEST_DIRNAME/../scripts/wait-for-final.sh"
  commit=1111111111111111111111111111111111111111
  bin="$BATS_TEST_TMPDIR/bin"
  mkdir -p "$bin"
  # The Nth call prints the file answer.N, or fails if there is none.
  cat >"$bin/gh" <<'SH'
#!/usr/bin/env bash
n=$(($(cat "$ANSWERS/count" 2>/dev/null || echo 0) + 1))
echo "$n" >"$ANSWERS/count"
echo "$*" >>"$ANSWERS/calls"
cat "$ANSWERS/answer.$n"
SH
  chmod +x "$bin/gh"
}

# conclusion as JSON, app, commit
answer() {
  count=$((${count:-0} + 1))
  printf '{"check_runs":[{"name":"final","app":{"id":%s},"head_sha":"%s","conclusion":%s}]}\n' \
    "${2:-805657}" "${3:-$commit}" "$1" >"$BATS_TEST_TMPDIR/answer.$count"
}

wait_for_final() {
  run env -i PATH="$bin:$PATH" ANSWERS="$BATS_TEST_TMPDIR" GITHUB_REPOSITORY=fixture/pkg \
    WAIT_SECONDS=0 WAIT_TRIES="${tries:-3}" bash "$script" "${1-$commit}"
}

@test "release waits until final has passed on the commit" {
  echo '{"check_runs":[]}' >"$BATS_TEST_TMPDIR/answer.1"
  count=1
  answer null
  answer '"success"'
  wait_for_final
  [ "$status" -eq 0 ]
  [ "$(cat "$BATS_TEST_TMPDIR/count")" -eq 3 ]
  grep -q "repos/fixture/pkg/commits/$commit/check-runs" "$BATS_TEST_TMPDIR/calls"
}

@test "release stops when final did not succeed" {
  for conclusion in failure cancelled skipped timed_out; do
    rm -f "$BATS_TEST_TMPDIR/count"
    count=0
    answer "\"$conclusion\""
    wait_for_final
    [ "$status" -eq 1 ]
    [[ $output == *"::error::final ended as $conclusion"* ]]
  done
}

@test "release ignores final from another app or commit" {
  answer '"success"' 1
  answer '"success"' 805657 2222222222222222222222222222222222222222
  tries=2
  wait_for_final
  [ "$status" -eq 1 ]
  [[ $output == *"hasn't finished"* ]]
}

@test "release survives one failed request but not five" {
  echo '{"message":"Server Error"}' >"$BATS_TEST_TMPDIR/answer.1"
  count=1
  answer '"success"'
  wait_for_final
  [ "$status" -eq 0 ]

  rm "$BATS_TEST_TMPDIR"/answer.* "$BATS_TEST_TMPDIR/count"
  tries=9
  wait_for_final
  [ "$status" -eq 1 ]
  [[ $output == *"can't read the checks"* ]]
  [ "$(cat "$BATS_TEST_TMPDIR/count")" -eq 5 ]
}

@test "release needs a full commit hash" {
  for bad in "" main 1111111; do
    wait_for_final "$bad"
    [ "$status" -eq 1 ]
  done
  [ ! -e "$BATS_TEST_TMPDIR/count" ]
}
