#!/usr/bin/env bash
# Fail unless a binary was built with names that the recorded profile has.
#
# LLVM skips a function that its profile doesn't name, and says nothing. One
# changed build setting renames every function, so the whole profile can be lost
# in a build that succeeds.
#
#   scripts/pgo/check.sh <binary>
#
# Keep this compatible with macOS's Bash 3.2.
set -euo pipefail

if (($# != 1)); then
  echo "usage: $0 <binary>" >&2
  exit 1
fi
root=$(cd "$(dirname "$0")/../.." && pwd)
host=$(rustc -vV | sed -n 's/^host: //p')
profdata=${LLVM_PROFDATA:-$(rustc --print sysroot)/lib/rustlib/$host/bin/llvm-profdata}

work=$(mktemp -d "${TMPDIR:-/tmp}/jdix-pgo-check.XXXXXX")
trap 'rm -rf "$work"' EXIT
export LC_ALL=C

# Only the evaluator's functions. Generic ones may be inlined away, so expect
# many of them and not all. macOS puts an extra underscore before each name.
"$profdata" show --all-functions "$root/target/pgo/jdix.profdata" |
  grep -oE '_R[A-Za-z0-9_]*jdix_nix_eval[A-Za-z0-9_]*' | sort -u >"$work/profile"
nm "$1" | grep -oE '_R[A-Za-z0-9_]*jdix_nix_eval[A-Za-z0-9_]*' | sort -u >"$work/binary"
total=$(wc -l <"$work/binary")
shared=$(comm -12 "$work/profile" "$work/binary" | wc -l)
echo "The profile names $((shared)) of the $((total)) evaluator functions in $1"
if ((total == 0 || shared * 2 < total)); then
  echo "The binary was not optimized with the recorded profile" >&2
  exit 1
fi
