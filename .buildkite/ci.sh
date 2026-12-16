#!/usr/bin/env bash
# Hosted images include extra mise shims. Prefer the tools pinned by this repo.
set -euo pipefail
agent=$(command -v buildkite-agent)
# Hosted cache storage runs the agent's nsc helper, found on the original PATH.
host_path=$PATH
export PATH="$HOME/.cargo/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
export RUSTUP_TOOLCHAIN=stable CARGO_INCREMENTAL=0 CARGO_PROFILE_TEST_DEBUG=0
export MBX_CACHE_DIR="$PWD/.cache-mbx" MBX_REMOTE_URL=""
export MISE_LOCKED=1 MISE_TRUSTED_CONFIG_PATHS="$PWD"

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

download() {
  curl --proto '=https' --proto-redir '=https' --fail --silent --show-error --location --retry 2 "$1" -o "$2"
  if command -v sha256sum >/dev/null; then
    echo "$3  $2" | sha256sum -c -
  else
    echo "$3  $2" | shasum -a 256 -c -
  fi
}

case $(uname -sm) in
  'Darwin arm64')
    sw_vers
    export PATH="/opt/homebrew/bin:$PATH"
    if ! command -v pkg-config >/dev/null; then
      HOMEBREW_NO_AUTO_UPDATE=1 brew install pkgconf
    fi
    platform=macos-arm64
    checksum=45d5e43764a2382a7e8eb32341d38b5d1fd7269eb3208ded959fdf02a6c06c50
    rust_target=aarch64-apple-darwin
    rustup_checksum=63752a1919a3a4793173ec70f8f212621a7ce38ba6a246095984482f4de20f9f
    ;;
  'Linux x86_64')
    platform=linux-x64
    rust_target=x86_64-unknown-linux-gnu
    rustup_checksum=b1c8cb14e30889e7e2999e6b69e62d9e9b9ffc0f4df8180564d306d9680e6c55
    checksum=05e5e54d05d5babc491f7eae3173a55d73a17101c0391d0d9102b09578db1119
    if ! command -v cc >/dev/null || ! command -v shellcheck >/dev/null || ! command -v pkg-config >/dev/null; then
      apt-get update -qq
      apt-get install -y --no-install-recommends build-essential shellcheck pkg-config
    fi
    ;;
  *) echo "Unsupported Buildkite agent" >&2; exit 1 ;;
esac

if ! command -v rustup >/dev/null; then
  download "https://static.rust-lang.org/rustup/archive/1.29.3/$rust_target/rustup-init" "$tmp/rustup-init" "$rustup_checksum"
  chmod 700 "$tmp/rustup-init"
  "$tmp/rustup-init" -y --profile minimal --no-modify-path --default-toolchain stable
elif ! rustup run stable rustc --version >/dev/null 2>&1; then
  rustup toolchain install stable --profile minimal --no-self-update
fi
if [[ $platform == linux-x64 ]]; then
  rustup component add --toolchain stable rustfmt clippy
fi

version=2026.12.10
download "https://github.com/jdx/mise/releases/download/v$version/mise-v$version-$platform.tar.gz" \
  "$tmp/mise.tar.gz" "$checksum"
tar -xzf "$tmp/mise.tar.gz" -C "$tmp" mise/bin/mise
export PATH="$tmp/mise/bin:$PATH"

rustc --version
pkg-config --version
PATH="$host_path" "$agent" cache restore --registry mise-pkg --name mbx || echo "Continuing with a cold compiler cache"
mise install mr-boxington
mbx=$(mise which mbx)
"$mbx" --version
"$mbx" test --workspace --all-features --locked

if [[ $platform == linux-x64 ]]; then
  mise install bats jactionlint cargo-deny
  "$(mise which bats)" test
  cargo fmt --all --check
  "$mbx" clippy --locked --workspace --all-targets --all-features -- -D warnings
  "$(mise which jactionlint)"
  "$(mise which cargo-deny)" --workspace --locked check bans licenses sources
  # RustSec updates independently of PRs. Check main, dependency changes and
  # shallow checkouts without a usable base. A daily workflow also audits main.
  base="origin/${BUILDKITE_PULL_REQUEST_BASE_BRANCH:-main}"
  if [[ ${BUILDKITE_PULL_REQUEST:-false} == false ]] ||
    ! git diff --quiet "$base...HEAD" -- Cargo.lock ':(glob)**/Cargo.toml' deny.toml; then
    "$(mise which cargo-deny)" --workspace --locked check advisories
  fi
fi

# The registry scopes writes to this branch. A cold cache is always valid.
PATH="$host_path" "$agent" cache save --registry mise-pkg --name mbx || echo "Compiler cache was not saved"
