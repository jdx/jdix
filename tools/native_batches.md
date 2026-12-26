# Plan private native checks

Use Python 3.10+ with an independently reviewed, immutable
`mise-pkg-candidates-v1` tree. Keep inputs, plans and receipts outside Git.

```sh
umask 077
python3 -B tools/native_batches.py "$tree" "$manifest_sha256" x86_64-linux \
  "$policy_sha256" "$installer_sha256" --size 10 > "$private/plan.json"
```

This emits all pending jobs in attribute order, at most ten per batch.
The planner and exporter accept only rows whose program matches the stock
checker. It uses the public tool name, with `helm` for `kubernetes-helm`, `mlr`
for `miller`, `tofu` for `opentofu`, `rg` for `ripgrep` and `yq` for `yq-go`.
Dispatch only as many batches as the worker budget permits. Size limits the
job count only. Workers must separately limit archive bytes, time and disk.
Use `aarch64-darwin` for Apple Silicon. Pin the actual check_platform binary
by SHA-256 and hash a reviewed policy covering the OS image, sandbox, harness,
prefix, limits and checks. Use lowercase hex throughout.

For each job independently, verify the binary and policy, match all cached
narinfo bytes to the closure SHA-256s and supply a one-element array containing
the job's resolution to check_platform on the matching isolated native worker.
Use a fresh private prefix, offline cache, restricted writes and no credentials.
Check that the expected program matches the executable being checked.
Never execute package code. Keep logs and outcomes with the plan. An install
check says nothing about runtime behavior.

To resume, append `--trusted "$receipts" "$receipts_sha256"`. Supply an
independently authenticated digest of the trusted worker's JSON array with
one latest outcome per test key. Each object has `test_sha256` from the job,
boolean `passed` and integer `expires_at` in Unix seconds. A digest obtained
alongside untrusted data provides no authentication. Only unexpired successes
skip work at planning time. Keys bind the full resolution including flake
revision and system, program, closure records, installer and policy.
Unrelated catalog changes leave keys intact. Replan before dispatch if
receipts may have expired.

This offline tool checks the manifest and consumed file digests. It assumes
the generator and input tree are trusted and does no signature verification,
installation, approval or publication. Run synthetic tests with
`python3 -B -m unittest discover -s tools -p test_native_batches.py`.

## Export reviewed rows

Keep one independently reviewed JSON array per system. Each entry has the
full `resolution` object and the expected `program` string. Review upstream
identity and the exact pin before recording the digest of the array. A name
match alone can identify a different project. Pass `--reviewed "$rows"
"$rows_sha256"` alongside `--size` to schedule checks for only those rows.
The reviewed JSON is limited to 16 MiB.

Once the checks pass, collect the serving cache's raw `<hash>.narinfo` files
independently in a fresh directory. The export reads regular narinfo files up
to 64 KiB each. Use paths without symlinks for the reviewed JSON and serving
cache. `pwd -P` prints the physical path of the current directory.
Use a fresh output filename for each run.

```sh
python3 -B tools/native_batches.py "$tree" "$manifest_sha256" x86_64-linux \
  "$policy_sha256" "$installer_sha256" --export-reviewed \
  --reviewed "$rows" "$rows_sha256" --trusted "$receipts" "$receipts_sha256" \
  --serving-cache "$serving" > "$private/reviewed-resolutions.json"
```

The command emits the exact resolution array only if every reviewed pin and
program matches a complete candidate, every file in its closure matches the
captured metadata bytes bound by the receipt, and its native pass is still
current at the export decision.
An absent pass, missing object, or changed metadata stops the whole export
with a nonzero exit status and no JSON. Keep the input digests, receipts and
export together for review.

Split a successful export into one JSON object per file for the stock catalog
commands.

```sh
python3 -B - "$private/reviewed-resolutions.json" "$private/rows" <<'PY'
import json
import sys
from pathlib import Path

source, output = map(Path, sys.argv[1:])
rows = json.loads(source.read_bytes())
output.mkdir()
for i, row in enumerate(rows):
    (output / f"row-{i}.json").write_text(json.dumps(row) + "\n", encoding="utf-8")
PY
```

Pass `"$private/rows/"*.json` in place of `ROW.json...` to `stage-install`
and `verify-install`. Include the existing pins needed by locks when staging
and verifying the full snapshot. [Stock catalog commands](../crates/jdix-catalog/README.md)
