# Plan private native checks

Use Python 3.10+ with an independently reviewed, immutable
`mise-pkg-candidates-v1` tree. Keep inputs, plans and receipts outside Git.

```sh
umask 077
python3 -B tools/native_batches.py "$tree" "$manifest_sha256" x86_64-linux \
  "$policy_sha256" "$installer_sha256" --size 10 > "$private/plan.json"
```

This emits all pending jobs in attribute order, at most ten per batch.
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
