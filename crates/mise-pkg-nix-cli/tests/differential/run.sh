#!/usr/bin/env bash
# Differential test: run the same commands with upstream Nix and with jdix,
# each in its own container over identical /work fixtures, and compare
# stdout, stderr and exit status. Third-party code runs: use elm-e2e or
# dogwood-e2e only (see README.md).
#
#   run.sh <linux jdix binary> [case-name-regex]
#
# NIX_IMAGE selects upstream (default nixos/nix:2.36.1). OUT keeps results.
# Exit status 1 means a difference that expected.txt does not explain.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
jdix=$(realpath "${1:?usage: run.sh <jdix binary> [regex]}")
filter=${2:-}
nix_image=${NIX_IMAGE:-nixos/nix:2.36.1}
jdix_image=jdix-differential:ubuntu-26.04
out=${OUT:-$(mktemp -d -t jdix-differential.XXXXXX)}
mkdir -p "$out"

docker build -q -t "$jdix_image" - >/dev/null <<'DOCKER'
FROM ubuntu:26.04
RUN apt-get update && apt-get install -y --no-install-recommends bash ca-certificates curl git \
 && rm -rf /var/lib/apt/lists/*
DOCKER

# Fixed identities and dates, so both sides see the same revisions.
pristine=$out/pristine
rm -rf "$pristine"; mkdir -p "$pristine"
cp -r "$here/fixtures/." "$pristine/"
export GIT_AUTHOR_DATE=2026-12-19T19:14:45Z GIT_COMMITTER_DATE=2026-12-19T19:14:45Z
for d in "$pristine"/*/; do
  (cd "$d" && git init -q -b main && git add -A \
    && git -c user.name=t -c user.email=t@example.invalid commit -qm init)
done
# path: flakes take lastModified from the newest mtime.
find "$pristine" -exec touch -h -d @1797707685 {} +

# The nix side builds the sx fixture into a signed file:// cache that the
# jdix side substitutes from.
rm -rf "$out/cache"; mkdir -p "$out/cache"
for side in nix jdix; do
  rm -rf "${out:?}/$side"; mkdir -p "$out/$side/results"
  cp -a "$pristine" "$out/$side/work"
  args=(--rm -v "$out/$side/work:/fixtures:ro" -v "$out/$side/results:/results" -e "HOST_ID=$(id -u):$(id -g)"
        -v "$here:/harness:ro" -e "FILTER=$filter" -e "SIDE=$side" -v "$out/cache:/cache")
  if [ "$side" = nix ]; then
    docker run "${args[@]}" "$nix_image" bash /harness/inside.sh
  else
    # Default container isolation. jdix's dev-shell builds need Bubblewrap,
    # which that isolation blocks, so those cases are expected to differ.
    docker run "${args[@]}" -v "$jdix:/usr/local/bin/jdix:ro" "$jdix_image" bash /harness/inside.sh
  fi
done

# Compare. Only jdix's private store paths are rewritten; everything else
# must match byte for byte, or be listed in expected.txt with a reason.
normalize() { sed -E 's#/root/\.jdix/[^ "'\'':]*#<jdix-store>#g' "$1"; }
report=$out/report.txt; : > "$report"
unexpected=0 same=0 expected=0
for dir in "$out/nix/results"/*/; do
  name=$(basename "$dir")
  other=$out/jdix/results/$name
  differs=
  for f in stdout stderr exit; do
    if ! diff -q <(normalize "$dir/$f") <(normalize "$other/$f") >/dev/null 2>&1; then
      differs="$differs $f"
    fi
  done
  if [ -z "$differs" ]; then same=$((same+1)); continue; fi
  reason=$(awk -v n="${name#*-}" -F': ' '$1==n {sub(/^[^:]*: /,""); print; exit}' "$here/expected.txt")
  if [ -n "$reason" ]; then
    expected=$((expected+1)); echo "expected  $name:$differs  ($reason)" >> "$report"
  else
    unexpected=$((unexpected+1)); echo "UNEXPECTED $name:$differs" >> "$report"
    for f in $differs; do
      diff -u --label "nix/$f" --label "jdix/$f" <(normalize "$dir/$f") <(normalize "$other/$f") \
        | sed 's/^/    /' >> "$report" || true
    done
  fi
done
cat "$report"
echo "same: $same, expected differences: $expected, unexpected: $unexpected (results in $out)"
[ "$unexpected" -eq 0 ]
