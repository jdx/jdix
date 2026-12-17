#!/usr/bin/env bats

setup() {
  bats_require_minimum_version 1.12.0
  export PATH="$BATS_TEST_TMPDIR:$PATH"
  save=(python3 -I "$BATS_TEST_DIRNAME/../.buildkite/save-cache.py")
  cat > "$BATS_TEST_TMPDIR/buildkite-agent" <<'SH'
#!/usr/bin/env bash
printf '%s\n' "$@"
if [[ $* == *cancel-and-exit* ]]; then
  kill -TERM "$PPID"
  exit 0
fi
if [[ $* == *hang* ]]; then
  sleep 60 &
  if [[ $* == *cancel* ]]; then
    kill -TERM "$PPID"
  fi
  wait
fi
exit 17
SH
  chmod +x "$BATS_TEST_TMPDIR/buildkite-agent"
}

@test "cache uploads preserve arguments and the agent exit status" {
  run -17 "${save[@]}" 5 --registry mise-pkg --force --name mbx
  [ "$output" = $'cache\nsave\n--registry\nmise-pkg\n--force\n--name\nmbx' ]
}

@test "a stalled upload and its child cannot hold the test job open" {
  run -124 "${save[@]}" 1 --name hang
  [[ $output == *'Cache save timed out after 1s'* ]]
}

@test "cancelling the supervisor stops a detached uploader and its child" {
  run -143 "${save[@]}" 5 --name cancel-hang
  [[ $output != *'timed out'* ]]
}

@test "cancellation takes precedence if the agent exits successfully during wait" {
  run -143 "${save[@]}" 5 --name cancel-and-exit
}
