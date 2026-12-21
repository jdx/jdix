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
tool=crates/jdix-nix-build/tests/real-flakes
probe=$(mktemp -d "$tool/.probe.XXXXXXXX")
trap 'rm -rf -- "$probe"' EXIT
version=$(awk '
    /^\[workspace\.package\]([[:space:]]*(#.*)?)?$/ { in_section = 1; next }
    /^\[/ { in_section = 0 }
    in_section && /^version[[:space:]]*=[[:space:]]*"/ {
        sub(/^[^"]*"/, "")
        sub(/".*/, "")
        print
        exit
    }
' Cargo.toml)
: "${version:?failed to read workspace.package.version from Cargo.toml}"
cp Cargo.lock "$probe/"
cat > "$probe/Cargo.toml" <<TOML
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
jdix-nix-build = { version = "$version", path = "../../.." }
jdix-store = { version = "$version", path = "../../../../jdix-store" }
jdix-nix-eval = { version = "$version", path = "../../../../jdix-nix-eval", features = ["verified-sources"] }
serde_json = "1"
sha2 = "0.10"
TOML
export CARGO_TARGET_DIR="${REAL_FLAKES_TARGET:-$PWD/target/real-flakes}"
cargo build --offline --release --manifest-path "$probe/Cargo.toml" >&2
echo "$CARGO_TARGET_DIR/release/real-flakes"
