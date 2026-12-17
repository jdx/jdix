#!/usr/bin/env bash
# Fail when a workspace package does not inherit [workspace.lints].
#
# Cargo includes every crate under crates/ automatically, but a new manifest
# only applies the shared lints when it opts in with `[lints] workspace = true`.
set -euo pipefail

status=0
for manifest in Cargo.toml crates/*/Cargo.toml; do
  if ! awk '
    /^[[:space:]]*\[/ { section = $0; gsub(/[[:space:]]/, "", section) }
    section == "[lints]" && /^[[:space:]]*workspace[[:space:]]*=[[:space:]]*true[[:space:]]*(#.*)?$/ { found = 1 }
    END { exit !found }
  ' "$manifest"; then
    echo "$manifest: add \`[lints] workspace = true\`" >&2
    status=1
  fi
done
exit "$status"
