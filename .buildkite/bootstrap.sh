# shellcheck shell=bash
# Sourced by run.sh. Prepares a Buildkite hosted agent to run this repo's mise
# tasks with cached tools and the current stable Rust.

ci_dir=/tmp/mise-pkg-ci
export CARGO_HOME="$ci_dir/cargo"
export MISE_DATA_DIR="$ci_dir/mise"
export MBX_CACHE_DIR="$ci_dir/mbx"
# Hosted agents check out under /buildkite/builds/<agent name>/ (Linux) or a
# per-agent folder (macOS), and the agent changes every job. rustc discards
# incremental state from another path, so storing it only grows the cache.
export MBX_SHARED_INCREMENTAL=0
# mbx collects garbage in the background after a build returns, which deleted
# files while the cache save was archiving them. run.sh collects in the
# foreground before saving instead.
export MBX_GC_AUTO=0
export MISE_LOCKED=1 MISE_YES=1 MISE_TRUSTED_CONFIG_PATHS="$PWD"
# Read only this repository's mise config, not any the image or user provides.
export MISE_CONFIG_DIR="$ci_dir/config" MISE_GLOBAL_CONFIG_FILE="$ci_dir/config/config.toml"
export MISE_SYSTEM_CONFIG_DIR="$ci_dir/config/system"
export MISE_SYSTEM_CONFIG_FILE="$ci_dir/config/system/config.toml" MISE_CEILING_PATHS="${PWD%/*}"
# The cargo cache holds only Cargo's downloads, never its config or binaries.
mkdir -p "$CARGO_HOME/registry/index" "$CARGO_HOME/registry/cache" "$CARGO_HOME/git/db" \
  "$MISE_DATA_DIR" "$MBX_CACHE_DIR"

# Hosted images put an older mise's shims on PATH. A shim would pass for an
# installed tool, such as shellcheck, then fail on this repo's mise.toml.
path=
IFS=: read -ra dirs <<<"$PATH"
for dir in "${dirs[@]}"; do
  [[ $dir == */mise/shims ]] || path+=${path:+:}$dir
done
export PATH=$path

mise_version=2026.12.15
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

sha256() {
  if command -v sha256sum >/dev/null; then
    sha256sum "$1" | cut -d' ' -f1
  else
    shasum -a 256 "$1" | cut -d' ' -f1
  fi
}

# Fetch a release artifact over HTTPS and check it against a pinned SHA-256.
download() {
  echo "Downloading ${1##*/}"
  # Bound each attempt so a stalled transfer can retry before the job times out.
  curl --proto '=https' --proto-redir '=https' --fail --silent --show-error \
    --location --connect-timeout 15 --max-time 90 --retry 2 "$1" -o "$2" || return 1
  if [[ $(sha256 "$2") != "$3" ]]; then
    echo "Checksum mismatch for $1" >&2
    return 1
  fi
  echo "$2: OK"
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
    mise_checksum=9dc994017cf6af3c8f73cd9ab06539bc76282561259d6b34af4577e36a08eaec
    rust_target=x86_64-unknown-linux-gnu
    rustup_checksum=b1c8cb14e30889e7e2999e6b69e62d9e9b9ffc0f4df8180564d306d9680e6c55
    # Native tests need pkg-config and a C toolchain. Install only what the
    # image lacks. shellcheck, which arbitre runs, comes from mise.toml.
    packages=()
    missing cc && packages+=(build-essential)
    missing pkg-config && packages+=(pkg-config)
    # Without these, many tests end early and still pass.
    if [[ $task == test ]]; then
      packages+=(bubblewrap busybox-static cmake direnv fish iproute2 jq passt strace)
    fi
    if ((${#packages[@]})); then
      apt-get update -qq
      apt-get install -y --no-install-recommends "${packages[@]}"
    fi
    ;;
  'Darwin arm64')
    mise_platform=macos-arm64
    mise_checksum=faabf95980a7394b976e059c09f95d33cc25ea2f7f896950e3d80103bc8520e4
    rust_target=aarch64-apple-darwin
    rustup_checksum=63752a1919a3a4793173ec70f8f212621a7ce38ba6a246095984482f4de20f9f
    export PATH="/opt/homebrew/bin:$PATH"
    if missing pkg-config; then
      HOMEBREW_NO_AUTO_UPDATE=1 brew install pkgconf
    fi
    ;;
  *)
    echo "Unsupported Buildkite agent: $(uname -sm)" >&2
    exit 1
    ;;
esac

# Images ship Rust that lags the stable release, and macOS images cannot be
# customized. Keep rustup in a cached directory, apart from CARGO_HOME, and
# follow stable. With a cached toolchain, the install is only a version check.
# The cache only restores entries saved by this branch's or main's own builds.
export RUSTUP_HOME="$ci_dir/rustup/home" RUSTUP_TOOLCHAIN=stable
rustup_bin="$ci_dir/rustup/cargo/bin"

# The commands rustup 1.29.3 installs beside itself, each a link to rustup.
rustup_proxies=(cargo cargo-clippy cargo-fmt cargo-miri clippy-driver rls rust-analyzer
  rust-gdb rust-gdbgui rust-lldb rustc rustdoc rustfmt)

# rustup installs itself unchanged, so a restored copy must match the pinned
# installer. Its bin directory must hold exactly rustup and its own commands,
# so none can be missing and fall through to the image's Rust. This runs
# before that directory joins PATH, so nothing restored runs or shadows a tool.
rustup_verified() {
  local cmd entries=0
  [[ -x $rustup_bin/rustup && ! -L $rustup_bin/rustup ]] || return 1
  [[ $(sha256 "$rustup_bin/rustup") == "$rustup_checksum" ]] || return 1
  for cmd in "${rustup_proxies[@]}"; do
    [[ -L $rustup_bin/$cmd && $(readlink "$rustup_bin/$cmd") == rustup ]] || return 1
  done
  for cmd in "$rustup_bin"/*; do
    entries=$((entries + 1))
  done
  ((entries == ${#rustup_proxies[@]} + 1))
}
install_rustup() {
  rm -rf "$ci_dir/rustup"
  download "https://static.rust-lang.org/rustup/archive/1.29.3/$rust_target/rustup-init" \
    "$tmp/rustup-init" "$rustup_checksum"
  chmod 700 "$tmp/rustup-init"
  # Any Rust the image has stays behind rustup on PATH.
  CARGO_HOME="$ci_dir/rustup/cargo" RUSTUP_INIT_SKIP_PATH_CHECK=yes \
    "$tmp/rustup-init" -y --no-modify-path --profile minimal --default-toolchain none
}
install_stable() {
  rustup toolchain install stable --profile minimal --component rustfmt,clippy --no-self-update
}

# Pure-metadata fingerprint of files under a directory (no restored binaries
# are executed). Used to detect whether rustup/stable changed during bootstrap.
rustup_fingerprint() {
  python3 -I -c '
import os, sys
count = 0
total = 0
for root in sys.argv[1:]:
    if not os.path.isdir(root):
        continue
    for base, _, files in os.walk(root):
        for name in files:
            try:
                st = os.lstat(os.path.join(base, name))
            except OSError:
                continue
            count += 1
            total += st.st_size
print("{}:{}".format(count, total))
' "$@" 2>/dev/null || echo "unknown"
}

rustup_before=unknown
if rustup_verified; then
  rustup_before=$(rustup_fingerprint "$ci_dir/rustup")
else
  [[ -e $rustup_bin/rustup ]] && echo "Cached rustup failed verification; reinstalling"
  install_rustup
fi
export PATH="$rustup_bin:$PATH"
# Start over once if the restored toolchain cannot be updated, so a bad cache
# entry cannot fail every later build.
if ! install_stable; then
  echo "Reinstalling Rust without the cached toolchain"
  rustup_before=unknown
  install_rustup
  install_stable
fi
hash -r
for cmd in cargo rustc rustfmt cargo-clippy; do
  if [[ $(command -v "$cmd") != "$rustup_bin/$cmd" ]]; then
    echo "$cmd resolves to $(command -v "$cmd"), not the provisioned stable Rust" >&2
    exit 1
  fi
done
CI_RUSTC_COMMIT=$(rustc -vV | sed -n 's/^commit-hash: //p')
export CI_RUSTC_COMMIT
rustup_after=$(rustup_fingerprint "$ci_dir/rustup")
if [[ $rustup_before != unknown && $rustup_before == "$rustup_after" ]]; then
  CI_RUSTUP_CHANGED=0
else
  CI_RUSTUP_CHANGED=1
fi
export CI_RUSTUP_CHANGED

# Reuse the cached mise release tarball when it still matches the pinned
# checksum, avoiding a GitHub download in every job.
mise_cache_dir="$MISE_DATA_DIR/ci-mise"
mise_tar="$mise_cache_dir/mise-v$mise_version-$mise_platform.tar.gz"
if [[ -f $mise_tar && ! -L $mise_tar && $(sha256 "$mise_tar") == "$mise_checksum" ]]; then
  echo "Using cached mise v$mise_version"
else
  download "https://github.com/jdx/mise/releases/download/v$mise_version/mise-v$mise_version-$mise_platform.tar.gz" \
    "$tmp/mise.tar.gz" "$mise_checksum"
  mkdir -p "$mise_cache_dir"
  rm -f "$mise_cache_dir"/mise-v*.tar.gz
  cp "$tmp/mise.tar.gz" "$mise_tar"
fi
mkdir -p "$ci_dir/bin"
tar -xzf "$mise_tar" -C "$tmp" mise/bin/mise
mv "$tmp/mise/bin/mise" "$ci_dir/bin/mise"
export PATH="$ci_dir/bin:$PATH"

mise --version
rustc --version
cargo --version
