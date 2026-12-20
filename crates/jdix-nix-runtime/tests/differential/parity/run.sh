#!/usr/bin/env bash
# Build the local parity probe outside the published crates and workspace graph.
set -euo pipefail
cd "$(dirname "$0")/../../../../.."
tool=crates/jdix-nix-runtime/tests/differential/parity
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
jdix-nix-eval = { version = "0.0", path = "../../../../../jdix-nix-eval", features = ["verified-sources"] }
jdix-nix-runtime = { version = "0.0", path = "../../../.." }
jdix-store = { version = "0.0", path = "../../../../../jdix-store" }
serde_json = "1"
sha2 = "0.10"
tempfile = "3"
TOML

# Resolve only the scratch package against a copy of the workspace lock.
export CARGO_TARGET_DIR="$PWD/target/nix-parity"
manifest="$probe/Cargo.toml"
cargo test --offline --release --manifest-path "$manifest" >&2
cargo run --offline --locked --release --manifest-path "$manifest" -- "$@"
