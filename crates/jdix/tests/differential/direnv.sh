#!/usr/bin/env bash
# The direnv demo: direnv's own `use flake` on the np fixture (nixpkgs),
# with jdix linked as `nix` and no Nix installed. Third-party code: run it as
# e2e on elm-e2e only, like run.sh. Prints the transcript.
#
#   direnv.sh <linux jdix binary>
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
jdix=$(realpath "${1:?usage: direnv.sh <jdix binary>}")
command -v run-untrusted >/dev/null \
  || { echo "direnv.sh needs run-untrusted: run it as e2e on elm-e2e" >&2; exit 2; }
[ "$(uname -m)" = x86_64 ] \
  || { echo "the fixtures are x86_64-linux only: run this on elm-e2e" >&2; exit 2; }
out=${OUT:-$(mktemp -d -t jdix-direnv.XXXXXX)}
mkdir -p "$out/in"
cp "$jdix" "$out/in/jdix"
cp -R "$here/fixtures/np" "$out/in/np"
rm -rf "${out:?}/run"
# As run-untrusted's unprivileged runner, so Bubblewrap can make its own user
# namespace for the dev-shell build; the container's root cannot.
run-untrusted --quiet --timeout 30m --out "$out/run" \
  --in "$out/in/jdix" --in "$out/in/np" -- bash -c '
set -euo pipefail
bin=$HOME/.local/bin && mkdir -p "$bin" && export PATH=$bin:$PATH
mkdir -p /tmp/harness && mv /work/* /tmp/harness/
install -m 755 /tmp/harness/jdix "$bin/jdix"
ln -s jdix "$bin/nix"
url=$(curl -fsSL https://api.github.com/repos/direnv/direnv/releases/latest \
  | grep -o "\"browser_download_url\": *\"[^\"]*direnv.linux-amd64\"" | cut -d"\"" -f4)
curl -fsSL -o "$bin/direnv" "$url" && chmod 755 "$bin/direnv"
cp -R /tmp/harness/np /work/proj && cd /work/proj
echo "use flake" > .envrc
{
  echo "--- $(direnv version 2>&1 | head -1) (direnv), $(nix --version); /nix: $(test -e /nix && echo present || echo absent)"
  direnv allow .
  echo "--- direnv exec, first load"
  direnv exec . sh -c "echo FOO=\$FOO HOOKED=\${HOOKED-unset} IN_NIX_SHELL=\$IN_NIX_SHELL; command -v hello; hello -g from-direnv" 2>&1 \
    | grep -v "^direnv: export" | sed -E "s#$HOME/\.jdix/[^ ]*#<jdix-store>#g"
  echo "--- .direnv"; ls .direnv
  echo "--- second load (cached)"
  start=$(date +%s%N); direnv exec . hello 2>&1 | tail -1
  echo "took $(( ($(date +%s%N) - start) / 1000000 )) ms"
} > /out/demo.txt 2>&1
' || { cat "$out/run/out/demo.txt" 2>/dev/null; tail -20 "$out/run/output.log"; exit 1; }
cat "$out/run/out/demo.txt"
