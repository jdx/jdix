# shellcheck shell=bash
# Sourced by run.sh. Prepares a Buildkite hosted agent to run this repo's mise
# tasks. Linux uses the image's Rust; macOS installs rustup into the cache.

ci_dir=/tmp/mise-pkg-ci
export CARGO_HOME="$ci_dir/cargo"
export MISE_DATA_DIR="$ci_dir/mise"
export MBX_CACHE_DIR="$ci_dir/mbx"
export MISE_LOCKED=1 MISE_YES=1 MISE_TRUSTED_CONFIG_PATHS="$PWD"
# Read only this repository's mise config, not any the image or user provides.
export MISE_CONFIG_DIR="$ci_dir/config" MISE_GLOBAL_CONFIG_FILE="$ci_dir/config/config.toml"
export MISE_SYSTEM_CONFIG_DIR="$ci_dir/config/system"
export MISE_SYSTEM_CONFIG_FILE="$ci_dir/config/system/config.toml" MISE_CEILING_PATHS="${PWD%/*}"
mkdir -p "$CARGO_HOME" "$MISE_DATA_DIR" "$MBX_CACHE_DIR"

# Hosted images put an older mise's shims on PATH. A shim would pass for an
# installed tool, such as shellcheck, then fail on this repo's mise.toml.
path=
IFS=: read -ra dirs <<<"$PATH"
for dir in "${dirs[@]}"; do
  [[ $dir == */mise/shims ]] || path+=${path:+:}$dir
done
export PATH=$path

mise_version=2026.12.10
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# Fetch a release artifact over HTTPS and check it against a pinned SHA-256.
download() {
  curl --proto '=https' --proto-redir '=https' --fail --silent --show-error \
    --location --retry 2 "$1" -o "$2"
  if command -v sha256sum >/dev/null; then
    echo "$3  $2" | sha256sum -c -
  else
    echo "$3  $2" | shasum -a 256 -c -
  fi
}

missing() {
  local cmd
  for cmd; do
    command -v "$cmd" >/dev/null || return 0
  done
  return 1
}

case $(uname -sm) in
  'Linux x86_64')
    mise_platform=linux-x64
    mise_checksum=05e5e54d05d5babc491f7eae3173a55d73a17101c0391d0d9102b09578db1119
    # The hosted image installs Rust for root under ~/.cargo.
    [[ -d $HOME/.cargo/bin ]] && export PATH="$HOME/.cargo/bin:$PATH"
    for cmd in rustc cargo; do
      if missing "$cmd"; then
        echo "The Linux agent image has no $cmd. Use an image with stable Rust." >&2
        exit 1
      fi
    done
    # jactionlint uses shellcheck for workflow scripts. Native tests need
    # pkg-config and a C toolchain. Install only what the image lacks.
    packages=()
    missing cc && packages+=(build-essential)
    missing pkg-config && packages+=(pkg-config)
    missing shellcheck && packages+=(shellcheck)
    if ((${#packages[@]})); then
      apt-get update -qq
      apt-get install -y --no-install-recommends "${packages[@]}"
    fi
    ;;
  'Darwin arm64')
    mise_platform=macos-arm64
    mise_checksum=45d5e43764a2382a7e8eb32341d38b5d1fd7269eb3208ded959fdf02a6c06c50
    export PATH="/opt/homebrew/bin:$PATH"
    if missing pkg-config; then
      HOMEBREW_NO_AUTO_UPDATE=1 brew install pkgconf
    fi
    # macOS images cannot be customized. Keep rustup in a cached directory,
    # apart from CARGO_HOME, so the toolchain survives between builds.
    export RUSTUP_HOME="$ci_dir/rustup/home" RUSTUP_TOOLCHAIN=stable
    rustup_bin="$ci_dir/rustup/cargo/bin"
    export PATH="$rustup_bin:$PATH"
    if [[ ! -x $rustup_bin/rustup ]]; then
      download https://static.rust-lang.org/rustup/archive/1.29.3/aarch64-apple-darwin/rustup-init \
        "$tmp/rustup-init" 63752a1919a3a4793173ec70f8f212621a7ce38ba6a246095984482f4de20f9f
      chmod 700 "$tmp/rustup-init"
      # Homebrew's Rust in /opt/homebrew/bin stays behind rustup on PATH.
      CARGO_HOME="$ci_dir/rustup/cargo" RUSTUP_INIT_SKIP_PATH_CHECK=yes \
        "$tmp/rustup-init" -y --no-modify-path \
        --profile minimal --default-toolchain none
    fi
    # Follow the current stable release. A cached toolchain makes this a check.
    rustup toolchain install stable --profile minimal --no-self-update
    ;;
  *)
    echo "Unsupported Buildkite agent: $(uname -sm)" >&2
    exit 1
    ;;
esac

download "https://github.com/jdx/mise/releases/download/v$mise_version/mise-v$mise_version-$mise_platform.tar.gz" \
  "$tmp/mise.tar.gz" "$mise_checksum"
mkdir -p "$ci_dir/bin"
tar -xzf "$tmp/mise.tar.gz" -C "$tmp" mise/bin/mise
mv "$tmp/mise/bin/mise" "$ci_dir/bin/mise"
export PATH="$ci_dir/bin:$PATH"

mise --version
rustc --version
cargo --version
