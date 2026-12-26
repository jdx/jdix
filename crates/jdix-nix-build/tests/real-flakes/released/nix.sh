#!/usr/bin/env bash
# Inside a container that run.sh starts, for one project: evaluate with both,
# then build and run with Nix whatever has no usable result from an earlier run.
# Nix's messages stay in files.
set -uo pipefail
cd /work || exit 1
data=/work/data
mkdir -p harness /out/logs "$data/scoreboard"
tar -xf harness.tar -C harness
chmod +x real-flakes
export REAL_FLAKES_BINARY=/work/real-flakes REAL_FLAKES_KEEP_PROXY=1
export MISE_PKG_TEST_NIX_ARCHIVE=/work/nix.tar.xz
save() {
    local file
    for file in compare nix; do
        cp "$data/scoreboard/$file.json" "/out/$file.json" 2> /dev/null
    done
}
trap save EXIT
binary=$(bash harness/prepare.sh "$data" "$ID" 2> /out/logs/prepare.log) || exit 1
python3 -I - "$ID" nix-reuse.json "$data/scoreboard/nix.json" <<'PY'
import json, sys
project, source, target = sys.argv[1:]
with open(source) as f:
    rows = {key: row for key, row in json.load(f).items() if key.split("/")[0] == project}
with open(target, "w") as f:
    json.dump(rows, f)
PY
for stage in enumerate compare nix; do
    code=0
    python3 -I harness/scoreboard.py "$data" "$binary" "$stage" --jobs 2 --only "$ID" \
        > "/out/logs/$stage.log" 2>&1 || code=$?
    echo "$stage $code" >> /out/logs/stages.log
    save
done
if [[ -s /out/compare.json ]]; then echo ok > /out/finished; fi
