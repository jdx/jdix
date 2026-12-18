# Review paired native observations

Run this from the repository root with Python 3.10+ and cryptography. Keep the
candidate tree, inputs, ZIPs, API captures and report in a private directory.
No command here approves, signs, installs, executes or publishes a package.

Before review, authenticate the discovery run, checkpoint and native run by
workflow identity on main. Pin all archive digests from the authenticated
Actions response. Use a single native run and attempt. Independently replay
the discovery checkpoint with the matching baseline and checkout. Use
the worker code from the verified native run for the review. Changing
the runner, fetcher or sandbox policy invalidates its receipt binding.
Compare the rebuilt candidate manifest digest to the checkpoint. Regenerate worker
inputs with catalog.discovery.native_plan and compare them byte for byte
to the native input artifact. Supply the resulting per-file digests in
lowercase hex, together with the corresponding worker ZIP digests.

```sh
umask 077
mkdir "$private/evidence"
python3 -B -m tools.native_review "$tree" "$manifest_sha256" "$private/evidence" \
  --worker "$darwin_input" "$darwin_input_sha" "$darwin_zip" "$darwin_zip_sha" \
  --worker "$linux_input" "$linux_input_sha" "$linux_zip" "$linux_zip_sha" \
  > "$private/report.json"
```

The default is offline. To populate a fresh evidence directory, add
`--requests 180` to the command. Only public GitHub API metadata for
recipe trees, recipe blobs, repositories, tags and releases is requested.
The existing discovery client sends GH_TOKEN to api.github.com if set.
Run without credentials for unauthenticated requests. A low rate limit
can leave missing observations. The budget is capped at 256 requests.
Run again with the same directory to fill gaps. Retry online failures
before relying on the offline report. Use a new directory for fresh tag
and release observations. Keep the observation digests with the report.
The cache is private input and cannot authenticate itself.

Supply all pages, at most four workers. To retry both sides of one pair,
[dispatch a paired retry](../catalog/discovery/README.md#verify-new-native-candidates)
and use only the new run's two workers. The report verifies each ZIP and
recomputes plan keys using the recorded installer digest and worker policy.
It joins receipts to jobs by test digest regardless of input or receipt
order and rejects duplicates. It compares each record to the candidate manifest including its closure,
checks summary coverage and excludes expired passes. Counts on each worker
describe historical results. Only still-valid observations for a new tool
on both platforms contribute to passed_pairs. Reports cannot combine
platforms from different checkpoints. Existing tools gaining a platform
are outside this review.

A corroborated result identifies a **review candidate**. It binds a
conventional by-name Nixpkgs recipe to the release Git tree, recognizes
a narrow literal fetchFromGitHub source with a fixed hash and numeric
version, matches release metadata to the project, and checks the exact
tag, target commit and published release against the captured GitHub API.
Versions are compared only for equality. Other recipes remain on hold.

This static evidence does not prove that a tag never moved, validate a
tag signature, evaluate Nix overrides, rebuild sources or independently
verify the installer binary. Check for obsolete projects, name conflicts,
unsupported outputs and mutable upstream tags. A public workflow pass
cannot replace independent review or a trusted private verification.
Never pass this report to the approval or publishing path.
