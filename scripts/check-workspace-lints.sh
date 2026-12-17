#!/usr/bin/env bash
# Fail when a workspace package does not inherit [workspace.lints].
#
# Cargo includes every crate under crates/ automatically, but a new manifest
# only applies the shared lints when it opts in with `[lints] workspace = true`.
# mise parses each manifest as TOML, so comments and multiline strings that
# merely mention the table cannot change the result. The quoted key reads only
# the real [lints] table, not a top-level key literally named "lints.workspace".
# mise prints the table back as TOML, which keeps the string "true" distinct
# from the boolean. Cargo allows no other keys beside `workspace = true`.
set -euo pipefail

status=0
for manifest in Cargo.toml crates/*/Cargo.toml; do
  table=$(mise config get --file "$manifest" '"lints"' 2>/dev/null || true)
  table=$(grep -v '^[[:space:]]*$' <<<"$table" || true)
  if [[ $table != 'workspace = true' ]]; then
    echo "$manifest: add \`[lints] workspace = true\`" >&2
    status=1
  fi
done
exit "$status"
