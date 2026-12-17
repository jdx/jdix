#!/usr/bin/env bash
# Fail when a workspace package does not inherit [workspace.lints].
#
# Cargo includes every crate under crates/ automatically, but a new manifest
# only applies the shared lints when it opts in with `[lints] workspace = true`.
# mise parses each manifest as TOML, so comments and multiline strings that
# merely mention the table cannot change the result.
set -euo pipefail

status=0
for manifest in Cargo.toml crates/*/Cargo.toml; do
  value=$(mise config get --file "$manifest" lints.workspace 2>/dev/null || true)
  if [[ $value != true ]]; then
    echo "$manifest: add \`[lints] workspace = true\`" >&2
    status=1
  fi
done
exit "$status"
