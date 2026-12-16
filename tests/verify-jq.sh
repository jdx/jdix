#!/usr/bin/env bash
# Opt-in on x86_64 Linux. Supply a read-only cache containing the seven NARs.
# No network or access to the original store while the relocated jq runs.
set -euo pipefail
cache=$(realpath "${1:?usage: verify-jq.sh CACHE}")
cd "$(dirname "$0")/.."
probe=$(cargo build --locked --example verify_jq --message-format=json-render-diagnostics | python3 -c '
import json, sys
artifacts = (json.loads(line) for line in sys.stdin)
[executable] = [a["executable"] for a in artifacts
                if a["reason"] == "compiler-artifact" and a["target"]["name"] == "verify_jq"
                and "example" in a["target"]["kind"] and a["executable"]]
print(executable)
')
sandbox=(bwrap --new-session --unshare-all --die-with-parent --clearenv --dev /dev --proc /proc
    --dir /home/test --setenv HOME /home/test --chdir /home/test)
installer=("${sandbox[@]}" --ro-bind /usr /usr --symlink usr/lib /lib --symlink usr/lib64 /lib64
    --tmpfs /tmp --ro-bind "$cache" /cache --ro-bind "$probe" /install)
work=$(mktemp -d)
cleanup() {
    chmod -R u+w "$work"
    python3 -c 'import shutil,sys;shutil.rmtree(sys.argv[1])' "$work"
}
trap cleanup EXIT
# Exercise the same reservation the probe accepts after an interrupted run.
mkdir -m 700 "$work/out"
bin=$("${installer[@]}" --bind "$work" /p /install /cache /p/original /p/out)
[[ $bin == /p/out/*/bin/jq ]]
runner=("${sandbox[@]}" --ro-bind "$work/out" /p/out "$bin")
version=$("${runner[@]}" --version)
test "$version" = jq-1.8.2
result=$("${runner[@]}" -en '"answer=42" | capture("answer=(?<value>[0-9]+)") | .value | tonumber')
test "$result" = 42
printf '%s returned %s in isolation\n' "$version" "$result"
