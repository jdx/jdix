#!/usr/bin/env bats

setup() {
  bats_require_minimum_version 1.12.0
  export PATH="$BATS_TEST_TMPDIR:$PATH"
  save=(python3 -I "$BATS_TEST_DIRNAME/../.buildkite/save-cache.py")
  cat > "$BATS_TEST_TMPDIR/buildkite-agent" <<'SH'
#!/usr/bin/env bash
printf '%s\n' "$@"
if [[ $* == *hang* ]]; then
  # Do not let an orphan keep Bats' output pipe open and hide a failed kill.
  sleep 60 >/dev/null 2>&1 3>&- &
  echo "$!" > "$BATS_TEST_TMPDIR/descendant"
  if [[ $* == *cancel* ]]; then
    kill -TERM "$PPID"
  fi
  wait
fi
exit 17
SH
  chmod +x "$BATS_TEST_TMPDIR/buildkite-agent"
}

# A terminated orphan can be a zombie until the host's init process reaps it.
child_running() {
  local state
  state=$(ps -o stat= -p "$1") || return 1
  [[ $state != Z* ]]
}

assert_child_stopped() {
  local pid attempt
  read -r pid < "$BATS_TEST_TMPDIR/descendant"
  for attempt in {1..40}; do
    child_running "$pid" || return 0
    sleep 0.05
  done
  echo "uploader child $pid is still running" >&2
  return 1
}

teardown() {
  local pid
  if [[ -f "$BATS_TEST_TMPDIR/descendant" ]]; then
    read -r pid < "$BATS_TEST_TMPDIR/descendant"
    if child_running "$pid"; then
      kill -KILL "$pid" || true
    fi
  fi
}

@test "cache uploads preserve arguments and the agent exit status" {
  run -17 "${save[@]}" 5 --registry mise-pkg --force --name mbx
  [ "$output" = $'cache\nsave\n--registry\nmise-pkg\n--force\n--name\nmbx' ]
}

@test "a stalled upload and its child cannot hold the test job open" {
  run -124 "${save[@]}" 1 --name hang
  assert_child_stopped
  [[ $output == *'Cache save timed out after 1s'* ]]
}

@test "cancelling the supervisor stops a detached uploader and its child" {
  run -143 "${save[@]}" 5 --name cancel-hang
  assert_child_stopped
  [[ $output != *'timed out'* ]]
}

@test "cancellation takes precedence if the agent exits successfully during wait" {
  python3 -I - "${save[2]}" <<'PYTHON'
import runpy
import signal
import sys
from unittest.mock import patch

save = runpy.run_path(sys.argv[1])["save"]

def cancel_during_wait(timeout):
    signal.raise_signal(signal.SIGTERM)
    return 0

with patch("subprocess.Popen") as start, patch("os.killpg") as kill:
    agent = start.return_value.__enter__.return_value
    agent.wait.side_effect = cancel_during_wait
    assert save(5, []) == 143
    kill.assert_not_called()
PYTHON
}
