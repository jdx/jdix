#!/usr/bin/env bash
# Build the local real-flake tool outside the published crates and workspace
# graph, as the parity probe does. Prints the binary path.
set -euo pipefail
# Resolve an override against the caller's directory before moving.
if [[ -n ${REAL_FLAKES_TARGET:-} ]]; then
    mkdir -p -- "$REAL_FLAKES_TARGET"
    REAL_FLAKES_TARGET=$(cd -- "$REAL_FLAKES_TARGET" && pwd)
fi
cd "$(dirname "$0")/../../../.."
tool=crates/mise-pkg-nix-build/tests/real-flakes
probe=$(mktemp -d "$tool/.probe.XXXXXXXX")
trap 'rm -rf -- "$probe"' EXIT
cp Cargo.lock "$probe/"
cat > "$probe/Cargo.toml" <<'TOML'
[workspace]

[package]
name = "real-flakes"
version = "0.0.0"
edition = "2024"
publish = false

[[bin]]
name = "real-flakes"
path = "../tool.rs"

[dependencies]
mise-pkg-nix-build = { version = "0.0", path = "../../.." }
mise-pkg-store = { version = "0.0", path = "../../../../mise-pkg-store" }
mise-pkg-nix-eval = { version = "0.0", path = "../../../../mise-pkg-nix-eval", features = ["verified-sources"] }
serde_json = "1"
sha2 = "0.10"
TOML
export CARGO_TARGET_DIR="${REAL_FLAKES_TARGET:-$PWD/target/real-flakes}"
cargo build --offline --release --manifest-path "$probe/Cargo.toml" >&2
echo "$CARGO_TARGET_DIR/release/real-flakes"
