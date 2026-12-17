#!/usr/bin/env bash
# Build the local parity probe outside the published crates and workspace graph.
set -euo pipefail
cd "$(dirname "$0")/../../../../.."
tool=crates/mise-pkg-nix-runtime/tests/differential/parity
probe=$(mktemp -d "$tool/.probe.XXXXXXXX")
trap 'rm -rf -- "$probe"' EXIT
cp Cargo.lock "$probe/"
cat > "$probe/Cargo.toml" <<'TOML'
[workspace]

[package]
name = "nix-parity"
version = "0.0.0"
edition = "2024"
publish = false

[[bin]]
name = "nix-parity"
path = "../main.rs"

[dependencies]
mise-pkg-nix-eval = { version = "0.0", path = "../../../../../mise-pkg-nix-eval", features = ["verified-sources"] }
mise-pkg-nix-runtime = { version = "0.0", path = "../../../.." }
mise-pkg-store = { version = "0.0", path = "../../../../../mise-pkg-store" }
serde_json = "1"
sha2 = "0.10"
tempfile = "3"
TOML

# Resolve only the scratch package against a copy of the workspace lock.
export CARGO_TARGET_DIR="$PWD/target/nix-parity"
manifest="$probe/Cargo.toml"
cargo test --offline --release --manifest-path "$manifest" >&2
cargo run --offline --locked --release --manifest-path "$manifest" -- "$@"
