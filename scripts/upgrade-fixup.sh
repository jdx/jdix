#!/usr/bin/env bash
# Regenerates what `mise upgrade --pr` cannot: the separate fuzz lockfile and
# the CLI specs and docs. Writes the changed files to $1 as GitHub's
# FileChanges JSON, and writes nothing when they are already current. This runs
# code from updated dependencies, so the workflow gives it no credentials.
# Exits 3 when the specs and docs could not be regenerated; $1 is still valid.
set -euo pipefail

out=$1
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
generated=(mise-pkg.usage.kdl jdix.usage.kdl docs/cli)
dirty=$(git status --porcelain --untracked-files=all -- fuzz/Cargo.lock "${generated[@]}")
[[ -z $dirty ]] || {
  echo "commit or discard changes to the generated files first" >&2
  exit 1
}

# Lists each version the update brought in that neither the old fuzz lockfile nor
# the root lockfile has, with the root's compatible version, or - without one.
unheld() {
  python3 -I - "$tmp/before.lock" <<'PY'
import re, sys

# Cargo writes one field per line. tomllib needs Python 3.11.
def versions(path):
    found = {}
    with open(path, encoding="utf-8") as f:
        for block in f.read().split("[[package]]\n")[1:]:
            p = dict(re.findall(r'^(name|version|source) = "([^"]*)"$', block, re.M))
            if p.get("source", "").startswith("registry+"):
                found.setdefault(p["name"], set()).add(p["version"])
    return found

def line(version):
    parts = version.split("+")[0].split("-")[0].split(".")
    keep = next((i for i, part in enumerate(parts) if part != "0"), 2)
    return parts[: keep + 1]

before, root = versions(sys.argv[1]), versions("Cargo.lock")
for name, now in versions("fuzz/Cargo.lock").items():
    for version in sorted(now - before.get(name, set()) - root.get(name, set())):
        same = [v for v in root.get(name, ()) if line(v) == line(version)]
        print(f"{name}@{version}", same[0] if len(same) == 1 else "-")
PY
}

if ! cargo metadata --locked --format-version 1 --manifest-path fuzz/Cargo.toml >/dev/null 2>&1; then
  cp fuzz/Cargo.lock "$tmp/before.lock"
  # This keeps locked versions that still satisfy their requirements. For the
  # rest Cargo picks the newest release, which may be younger than the group's
  # minimum_release_age, so hold those to the root lockfile's versions.
  cargo update --workspace --manifest-path fuzz/Cargo.toml
  unheld >"$tmp/pins"
  # Pinning one crate can unblock another, so go around until nothing is left.
  for _ in 1 2 3 4 5; do
    [[ -s "$tmp/pins" ]] || break
    while read -r spec version; do
      [[ $version == - ]] ||
        cargo update --manifest-path fuzz/Cargo.toml -p "$spec" --precise "$version" || true
    done <"$tmp/pins"
    unheld >"$tmp/pins"
  done
  if [[ -s "$tmp/pins" ]]; then
    echo "fuzz/Cargo.lock needs versions the root lockfile does not have:" >&2
    cat "$tmp/pins" >&2
    exit 1
  fi
fi

# A breaking update may not compile. Still commit the lockfile, and report the
# failure: the pull request's own checks do not cover all of docs/cli.
status=0
if ! mise run render; then
  status=3
  echo "could not regenerate the CLI specs and docs" >&2
  git checkout -q HEAD -- "${generated[@]}"
  git clean -fdq -- docs/cli
fi

git add -A -- fuzz/Cargo.lock "${generated[@]}"
: >"$tmp/changes"
while IFS= read -r -d '' change && IFS= read -r -d '' path; do
  if [[ $change == D ]]; then
    jq -cn --arg path "$path" '{deletions: {path: $path}}'
  else
    # Reading a symlink would commit the contents of whatever it points to.
    [[ -f $path && ! -L $path ]] || {
      echo "$path is not a regular file" >&2
      exit 1
    }
    # Through a file: the generated JSON is too long for an argument.
    base64 <"$path" | tr -d '\n' >"$tmp/contents"
    jq -cn --arg path "$path" --rawfile contents "$tmp/contents" \
      '{additions: {path: $path, contents: $contents}}'
  fi >>"$tmp/changes"
done < <(git diff --cached --no-renames --name-status -z HEAD -- fuzz/Cargo.lock "${generated[@]}")
[[ -s "$tmp/changes" ]] || exit "$status"
jq -s '{additions: map(.additions // empty), deletions: map(.deletions // empty)}' "$tmp/changes" >"$out"
exit "$status"
