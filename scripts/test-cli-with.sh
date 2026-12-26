#!/usr/bin/env bash
# Run the command-line tests against a given jdix, without network access.
# Needs Linux, sudo, which only creates the network namespace, and everything
# that the tests use: Bubblewrap, a static BusyBox, pasta, script(1), fish and
# direnv. A test that can't run without one of them fails here.
# Usage: bash scripts/test-cli-with.sh JDIX CARGO_JSON
# CARGO_JSON is the output of
#   CARGO_PROFILE_DEV_DEBUG_ASSERTIONS=false cargo test -p jdix --test cli \
#     --no-run --message-format=json-render-diagnostics
# Some tests kill jdix at a step that only builds with debug assertions stop at.
# This leaves them out, because a released jdix has no such steps.
# It replaces the jdix that Cargo compiled and leaves the given one there, so use
# a target directory of its own. Only for files that we built ourselves.
set -euo pipefail
jdix=$(realpath "$1")
cargo_json=$(realpath "$2")
cd "$(dirname "$0")/../crates/jdix"

executable() {
  jq -er --arg name "$1" --arg kind "$2" 'select(.reason == "compiler-artifact" and .target.name == $name
    and .target.kind == [$kind] and .executable != null) | .executable' "$cargo_json"
}
tests=$(executable cli test)
compiled=$(executable jdix bin)

# Only loopback, for the tests' own servers, and none of this shell's variables.
run_tests() {
  # shellcheck disable=SC2016 # The inner shell expands these.
  sudo unshare --net -- sh -c 'ip link set lo up && exec setpriv --reuid "$SUDO_UID" --regid "$SUDO_GID" \
    --init-groups --reset-env -- env TMPDIR=/var/tmp JDIX_TEST_REQUIRE_SETUP=1 "$@"' sh "$tests" "$@"
}

# The tests have the path of the jdix that Cargo compiled, which can be a second
# link to the same file. Replace every one, and leave any link elsewhere, such as
# in a build cache, alone.
mapfile -t places < <(find "$(dirname "$compiled")" -samefile "$compiled")
install_jdix() {
  for place in "${places[@]}"; do cp --remove-destination "$1" "$place"; done
}
# First make sure that the tests notice: with an empty file, this one has to fail.
install_jdix /dev/null
if run_tests --exact native_self_update_offline_fails_closed >/dev/null 2>&1; then
  echo "the tests don't use $compiled" >&2
  exit 1
fi
install_jdix "$jdix"
run_tests
cmp "$jdix" "$compiled"
