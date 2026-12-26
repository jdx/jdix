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
# Only successes are kept: a failure may come from other limits. The nix stage
# repeats a row whose derivation or smoke command changed.
python3 -I - "$ID" nix-reuse.json "$data/scoreboard/nix.json" <<'PY'
import json, sys
project, source, target = sys.argv[1:]
with open(source) as f:
    rows = {key: row for key, row in json.load(f).items() if key.split("/")[0] == project
            and all((row.get(part) or {}).get("status") == "ok" for part in ("cold", "warm"))
            and (row.get("smoke") or {}).get("status") in ("ok", "skipped", "no-program", None)}
with open(target, "w") as f:
    json.dump(rows, f)
PY
failed=0
for stage in enumerate compare nix; do
    code=0
    python3 -I harness/scoreboard.py "$data" "$binary" "$stage" --jobs 2 --only "$ID" \
        > "/out/logs/$stage.log" 2>&1 || code=$?
    echo "$stage $code" >> /out/logs/stages.log
    ((code == 0)) || failed=1
    save
done
# A selection that fails is a result; a stage that fails is not.
if [[ $failed == 0 ]] && cmp -s "$data/scoreboard/compare.json" /out/compare.json \
    && cmp -s "$data/scoreboard/nix.json" /out/nix.json; then
    echo ok > /out/finished
fi
