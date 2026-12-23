#!/usr/bin/env bash
# Record a profile of jdix evaluating Nix code, for profile-guided optimization.
#
# Builds an instrumented jdix for a target that this machine can run, runs
# train.sh with it, and prints the environment for the optimized build, one
# NAME=value per line. Everything else goes to stderr.
#
#   scripts/pgo/record.sh <target> [cargo|cross]
#
# Needs the llvm-tools component: rustup component add llvm-tools. Set
# LLVM_PROFDATA to use another llvm-profdata of the same LLVM version as rustc.
#
# Keep this compatible with macOS's Bash 3.2.
set -euo pipefail

if (($# < 1 || $# > 2)); then
  echo "usage: $0 <target> [cargo|cross]" >&2
  exit 1
fi
target=$1
tool=${2:-cargo}
root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"

host=$(rustc -vV | sed -n 's/^host: //p')
profdata=${LLVM_PROFDATA:-$(rustc --print sysroot)/lib/rustlib/$host/bin/llvm-profdata}
if [[ ! -x $profdata ]]; then
  echo "no llvm-profdata at $profdata. Run rustup component add llvm-tools" >&2
  exit 1
fi

data="$root/target/pgo"
rm -rf "$data"
mkdir -p "$data/raw"

# cross builds in a container that has the repository at another path, and keeps
# RUSTFLAGS out of it. Mount the profiles at the path they have here, which is
# the one RUSTFLAGS names, and pass the variable on.
if [[ $tool == cross ]]; then
  export CROSS_CONTAINER_OPTS="${CROSS_CONTAINER_OPTS:-} -v $data:$data"
  export CROSS_BUILD_ENV_PASSTHROUGH="${CROSS_BUILD_ENV_PASSTHROUGH:-} RUSTFLAGS"
fi

# The C dependencies would be instrumented too, by the cc crate. Apple's clang
# writes another profile version than rustc, which breaks the recording.
cflags=${CFLAGS:-}
if [[ $(uname -s) == Darwin ]]; then
  cflags="$cflags -fno-profile-generate -fno-profile-use"
fi

# Build with the profile settings of the final build, LTO included. Cargo puts
# them into every symbol name, and LLVM ignores a function whose name differs
# without a warning. check.sh catches that.
CFLAGS=$cflags RUSTFLAGS="${RUSTFLAGS:-} -Cprofile-generate=$data/raw" \
  "$tool" build --locked --profile dist --target "$target" \
  --target-dir target/pgo-build -p jdix --bin jdix >&2

LLVM_PROFILE_FILE="$data/raw/jdix-%m-%p.profraw" \
  scripts/pgo/train.sh "target/pgo-build/$target/dist/jdix" >&2

if ! compgen -G "$data/raw/*.profraw" >/dev/null; then
  echo "the training run wrote no profile" >&2
  exit 1
fi
"$profdata" merge -o "$data/jdix.profdata" "$data/raw" >&2

# Functions that the training never reached are expected, so don't list them.
echo "RUSTFLAGS=${RUSTFLAGS:-} -Cprofile-use=$data/jdix.profdata -Cllvm-args=-pgo-warn-missing-function=false"
if [[ $tool == cross ]]; then
  echo "CROSS_CONTAINER_OPTS=$CROSS_CONTAINER_OPTS"
  echo "CROSS_BUILD_ENV_PASSTHROUGH=$CROSS_BUILD_ENV_PASSTHROUGH"
fi
if [[ -n $cflags ]]; then
  echo "CFLAGS=$cflags"
fi
