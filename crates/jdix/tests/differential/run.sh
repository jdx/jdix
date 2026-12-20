#!/usr/bin/env bash
# Differential test: run the same commands with upstream Nix and with jdix,
# each in its own run-untrusted container over identical /work fixtures, and
# compare stdout, stderr and exit status. Upstream Nix and nixpkgs are
# third-party code: run this as e2e on elm-e2e only (see README.md). Only
# results leave that host.
#
#   run.sh <linux jdix binary> [case-name-regex]
#
# NIX_IMAGE selects upstream (default docker.io/nixos/nix:2.36.1). OUT keeps
# results. Exit status 1 means a difference that expected.txt does not
# explain.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
jdix=$(realpath "${1:?usage: run.sh <jdix binary> [regex]}")
filter=${2:-}
nix_image=${NIX_IMAGE:-docker.io/nixos/nix:2.36.1}
command -v run-untrusted >/dev/null \
  || { echo "run.sh needs run-untrusted: run it as e2e on elm-e2e" >&2; exit 2; }
[ "$(uname -m)" = x86_64 ] \
  || { echo "the fixtures are x86_64-linux only: run this on elm-e2e" >&2; exit 2; }
out=${OUT:-$(mktemp -d -t jdix-differential.XXXXXX)}
mkdir -p "$out"
# run-untrusted copies inputs into /work, which upstream's image lacks.
# Name the wrapper by the whole image reference, not just its tag.
upstream=localhost/jdix-differential-nix:$(printf %s "$nix_image" | sha256sum | cut -c1-16)
podman image exists "$upstream" || printf 'FROM %s\nRUN mkdir -p /work /out\n' "$nix_image" \
  | podman build -q --network none -t "$upstream" -f - >/dev/null

# Fixed identities and dates, so both sides see the same revisions.
pristine=$out/pristine
rm -rf "$pristine"; mkdir -p "$pristine"
cp -R "$here/fixtures/." "$pristine/"
export GIT_AUTHOR_DATE=2026-12-19T19:14:45Z GIT_COMMITTER_DATE=2026-12-19T19:14:45Z
for d in "$pristine"/*/; do
  (cd "$d" && git init -q -b main && git add -A \
    && git -c user.name=t -c user.email=t@example.invalid commit -qm init)
done
# path: flakes take lastModified from the newest mtime.
find "$pristine" -exec touch -h -d @1797707685 {} +
tar -C "$pristine" -cf "$out/fixtures.tar" .
mkdir -p "$out/bin" && cp "$jdix" "$out/bin/jdix"

# Upstream also downloads the global flake registry.
common=(--root --quiet --timeout 1h --env "FILTER=$filter" --allow channels.nixos.org
        --in "$out/fixtures.tar" --in "$here/inside.sh" --in "$here/cases.sh")
for side in nix jdix; do rm -rf "${out:?}/$side"; done
# The nix side also builds the sx fixture into a signed file:// cache, which
# the jdix side substitutes from.
run-untrusted "${common[@]}" --image "$upstream" --env SIDE=nix --out "$out/nix" \
  -- bash /work/inside.sh \
  || { echo "the nix side failed:"; tail -20 "$out/nix/output.log"; exit 2; }
run-untrusted "${common[@]}" --env SIDE=jdix --in "$out/bin/jdix" --in "$out/nix/out/cache" \
  --out "$out/jdix" -- bash /work/inside.sh \
  || { echo "the jdix side failed:"; tail -20 "$out/jdix/output.log"; exit 2; }

# Compare. Only jdix's private store paths are rewritten; everything else
# must match byte for byte. expected.txt lists, per case, the only files
# that may differ and why. A missing result file is always a difference.
normalize() { sed -E 's#/root/\.jdix/[^ "'\'':]*#<jdix-store>#g' "$1"; }
report=$out/report.txt; : > "$report"
unexpected=0 same=0 expected=0
shopt -s nullglob
cases=("$out/nix/out/results"/*/)
[ "${#cases[@]}" -gt 0 ] || { echo "no cases ran${filter:+ for $filter}" >&2; exit 2; }
for dir in "${cases[@]}"; do
  name=$(basename "$dir")
  other=$out/jdix/out/results/$name
  differs=
  for f in stdout stderr exit; do
    if ! [ -r "$dir/$f" ] || ! [ -r "$other/$f" ] \
      || ! diff -q <(normalize "$dir/$f") <(normalize "$other/$f") >/dev/null 2>&1; then
      differs="$differs $f"
    fi
  done
  if [ -z "$differs" ]; then same=$((same+1)); continue; fi
  # "<case> <file>[,<file>...]: <reason>"
  line=$(awk -v n="${name#*-}" '$1==n {print; exit}' "$here/expected.txt")
  allowed=$(printf '%s' "$line" | awk '{sub(/:.*/, "", $2); print $2}')
  reason=${line#*: }
  outside=
  for f in $differs; do
    case ",$allowed," in *",$f,"*) ;; *) outside="$outside $f" ;; esac
  done
  if [ -n "$line" ] && [ -z "$outside" ]; then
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
