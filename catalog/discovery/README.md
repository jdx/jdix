# Discover new Nix package candidates

The candidate replay joins an immutable nixpkgs-unstable release with saved
Hydra jobs and cache metadata. It can inventory any release attribute that
passes the selection checks. The daily updater in `discover.py` continues to
propose upstream release changes for existing mapped tools.

Run from the repository root with Python 3.10+, `cryptography` and Node.js.
Node supplies the Brotli decoder. Supply a private capture directory and a new
output directory on a case-sensitive filesystem. The tool reads local inputs
and writes a candidate tree that `tools/native_batches.py` can consume.

```sh
umask 077
python3 -B -m catalog.discovery.candidates "$capture" "$candidates" \
  --approved "$verified_rows" --approved-sha256 "$approved_digest"
```

Obtain the approved bytes with `python3 -B -m catalog.rows fetch "$cli"` or
from a previously verified capture. Use the `rows_sha256` digest from the
reviewed Git descriptor. The replay checks that digest before comparing the approvals.

## Collect metadata for a release

Choose an immutable `nixpkgs-<version>pre<sequence>.<revision-prefix>` release
name and a private capture directory. Initialize the release, then collect
specific `attribute.system` jobs from its package metadata.

```sh
umask 077
python3 -B -m catalog.discovery.collect init "$release" "$capture"
python3 -B -m catalog.discovery.collect batch "$capture" \
  --job gofumpt.x86_64-linux --job gofumpt.aarch64-darwin --narinfos 16
```

Initialization can make up to six requests for the release page, the three
files it checksums, the Hydra evaluation and the nixpkgs commit. The seed is
recorded together after all six observations agree and the linked metadata
decodes successfully. Node.js is required to decode the package metadata. `batch`
accepts up to 20 distinct jobs and makes at most two Hydra requests per job.
The job lookup is scoped to the release's exact Hydra evaluation.
`--narinfos` limits new cache requests and defaults to 64, with an allowed
range of 0 to 128. Zero reuses only previously collected cache observations.
The collector uses public metadata endpoints, makes no archive requests and
opens a cache closure only after verifying the build against the release.
Throttling, transport failures and invalid redirects or response framing stop
requests to that origin for the run.

Each batch prints a result per requested job. `signed_closure` means the
batch checked a complete signed cache closure. Budget exhaustion can leave
partial evidence. Rerun with the same capture to reuse the verified
observations and continue with a fresh request budget. Newly fetched unfinished
builds, invalid metadata and 404s remain available to retry. Ledger updates are
atomic, so an interrupted write preserves prior entries.
When collection reuses a capture with a saved 404, only a verified successful
response replaces that entry. If a saved positive response fails verification,
keep the archive and run `init` and `batch` in a fresh private capture directory.

## Capture layout

Each of the three capture directories can contain `sources.jsonl`. Each line
records one observation with `file` relative to that directory, the exact
`url`, saved `size` in bytes and the lowercase hex `sha256`
of the saved bytes. A missing job can have `status` 404 in place of the size
and digest. Record acquisition time in `time` if available.

| Directory | Saved files |
|---|---|
| `inputs` | `release.html`, `git-revision`, `packages.json.br`, `store-paths.xz`, `eval-<id>` and `commit.json`. Save the HTML from the immutable channel release, the metadata from its linked files, the JSON evaluation from Hydra and the JSON commit from GitHub. This ledger is required. |
| `hydra` | `evaluation-jobs/<attr>.<system>` with the exact `Location` from `/eval/<id>/job/<attr>.<system>` for the pinned release evaluation, then `builds/<id>.json` with the corresponding build response. |
| `evidence` | `narinfo/<store-hash>.narinfo` with the raw cache response. |

Archive the capture with independently pinned ledger digests. Store absent
responses as absent observations and take another capture for an updated
release. To select jobs from pinned candidate shards, use the batch planner
below. Each root can contribute at most 48 signed objects. An optional
`inputs/priority.txt` lists preferred attributes, one per line, and
changes inventory order only.

## What the reports establish

- `inventory.json` records the package name, version, executable name hint,
  homepage, source position and platform declarations from the channel.
  `excluded.json` records why other attributes were skipped. Attributes in
  `HELD` in `release.py` are always skipped, because people know another
  project by that name: `helm` is a synthesizer, and Helm for Kubernetes is
  `kubernetes-helm`. The channel's
  package metadata is evaluated on Linux, so the Apple Silicon platform
  declarations and program names are hints until checked on that host.
- Each candidate's recorded Hydra build must be successful, name the exact
  job and system, and belong to the channel's nixpkgs evaluation in both
  directions. The selected output's full store path must appear in the
  release store list. The report records the exact build URL and response
  digest, and the manifest binds the release revision, tree and input ledgers.
- Only complete signed cache closures yield files under `rows/`. The upstream
  signatures cover the store paths, NAR hashes, NAR sizes and references.
  The stock native planner also requires the package's program hint to match
  the executable the checker selects for its public tool name.
  `comparison.json` separates new tools and platforms from identical
  approvals, same-version changes and other existing-pin alternatives. It
  compares nixpkgs attributes even when their public catalog names differ,
  and reports an occupied public name for an unknown attribute as
  `tool_name_conflict`. `aliases.json` shows attributes sharing the very same
  store output on a system, which can prevent duplicate review.
- Review upstream project identity and the intended executable for each
  addition. A name, homepage or store-path match alone leaves identity open.
  Require fresh independent cache evidence and authenticated native receipts
  before using `tools/native_batches.py` to export a reviewed shortlist.

The manifest digest authenticates the generated report when pinned
independently. The candidate tree sets `approved` to false and fits the
existing native batch planner. Keep the capture and generated reports in a
private workspace. The replay itself runs offline.

## Plan collection across shards

Use the candidate manifest and the approved rows bound to it to plan up to
20 jobs for new tools or platforms, with a tool's platforms adjacent in
the sweep. The planner reads the recorded job status and uses the native
checker's executable names. Existing approved platform pins enter the
release comparison path below.

```sh
python3 -B -m catalog.discovery.plan_jobs "$candidates" "$manifest_digest" \
  --approved "$verified_rows" "$approved_digest" --limit 20 > "$job_plan"
```

Pass the entries from `jobs` to `collect batch` as `--job` arguments
against the same release capture. Resume unfinished jobs in the batch.
Pass `next_cursor` as `--after` to continue the sweep. For a sweep started
with `--shard`, supply the same two-digit hexadecimal bucket on resume.
The cursor stays tied to its sweep scope, release evaluation and approval
baseline even after replaying fresh observations. A null cursor completes
the selected shard or the whole release, according to the sweep scope.

If rebuilding a capture without its old observations, replay the replacement
capture into a fresh candidate directory first. Use that directory and its
new manifest digest to restart the sweep without `--after`.

## Advance a daily discovery scan

```sh
python3 -B -m catalog.discovery.daily_scan "$release" "$workspace" "$output" "$catalog_cli" \
  --shard "$bucket" --jobs 20 --narinfos 64 \
  --native x86_64-linux "$policy_digest" "$installer_digest" \
  --trusted x86_64-linux "$receipts" "$receipt_digest"
```

For scheduled runs, use `current` in place of `"$release"`. On the first run
for a shard (or the full sweep) and approval digest, the scan resolves the
nixpkgs-unstable redirect and full revision over HTTPS. It compares that
revision with the verified capture before saving the release, evaluation,
commit tree, input ledger digest and capture generation. The sweep starts
when that pin is saved, before the first batch. Earlier failures can trigger
another channel lookup. Once pinned, interrupted sweeps resume even if the
channel has moved. The next invocation after completion checks the channel
again. An unchanged release reuses its completed checkpoint.

Use `current` with a durable private workspace mounted across runs. Serialize
jobs sharing it. A missing or changed pinned capture stops the scan. Restore
the original workspace or use a fresh one to start over.

If runners have only snapshots, persist an immutable release name in trusted
storage **before** starting collection. Pass that name explicitly to every
run until completion. A runner lost before its first snapshot would otherwise
lose the new `current` pin. Restore the entire workspace from trusted storage
and save it after each run, including failures. Preserve dotfiles and directory
permissions.

Keep the private workspace between invocations and choose a new output
directory for each run. The scan verifies the checkout's reviewed rows,
collects one bounded page and checkpoints progress for the release,
approval digest, scope and capture generation. On interruption, rerun with
the same workspace and scope to resume the recorded page. The scan records
batch outcomes before generating the report and syncs the output before
advancing the checkpoint. If an output ancestor denies the read access
needed for syncing, the scan retains a complete copy in an `output-*`
directory beside its checkpoint and reports its path in `retained_output`.
Retained reports share unchanged files through hard links where supported.
On filesystems that restrict links, each report keeps independent copies.
Identical reruns reuse the same retained directory. A completed sweep retains a new
copy only when clearing holds requires a checkpoint and an ancestor denies sync. A stop before an outcome is recorded can
repeat the bounded request. An exhausted request budget keeps the job
pending without consuming its retry.
A completed sweep makes no further collection requests. For a whole-release
sweep, omit `--shard`.

Repeat `--native` for Apple Silicon with that worker's policy and installer
digests. Repeat `--trusted` for independently pinned receipt batches for
either platform, or omit it until checks have run. A current receipt must
match the exact platform, closure, policy and installer. An active failing
receipt holds the matching job even if another file records a pass. Each
platform's work order contains up to ten unchecked jobs, the distinct closure's
object count and byte totals, and the number of remaining jobs.

Use the independent approval path to review project identity and verify
serving-cache evidence before exporting rows.

## Schedule discovery on GitHub Actions

On `main`, dispatch **Nix candidate discovery** with `restart` once. This
saves the verified channel pin before the first collection request. Dispatch
again without `restart` to advance it. Set the repository variable
`NIX_DISCOVERY_ENABLED=true` to run every two hours. GitHub drops or
delays many scheduled ticks, so frequent ticks keep the gaps short. This
workflow needs only read access to repository contents and Actions. It has
no publishing, signing or native execution steps. Each run's job page
summarizes the signed jobs it collected and every held or retried job with
its outcome.

Each run restores the latest successful main run of this workflow, checks
the artifact digest and the inventory of workspace files, then advances up
to twelve pages of 20 jobs and 128 cache requests each. If only completed, failed Hydra builds
need their one retry, the next page can retry them within the same run.
At the page or time limit they stay pending for the next run. Throttling,
transport failures and other pending retries still stop the run early.
No new page starts after the first 20 minutes
of the 45-minute job, leaving time for the final page and artifact upload.
The runner carries only the active release into the next artifact.

When preparing a new release capture, the workflow fetches one pinned
`jdx/mise` source archive from public GitHub codeload without credentials.
The [registry reader](registry_hints.py) caps the download at 56 MiB and
the decompressed tar at 112 MiB. It reads only regular registry TOML files
in memory, checking the aggregate SHA-256 before parsing them. If the archive
is unavailable or invalid, preparation logs a warning and saves ordinary
order for the entire sweep. Resume never fetches hints again. A missing
or changed pinned order still stops the scan. To change the pin, review the
revision and recompute the digest over sorted filenames (including
`.toml`), each followed by a zero byte and its raw SHA-256 content digest.

An exact registry name, bin, program and GitHub project match can move a
pair of host jobs earlier. The scheduler inserts up to two pairs after each
15–16 ordinary jobs, keeps pairs together when packing pages, and limits
each page to four promoted jobs. A pair already ahead of its insertion point
keeps its place. A collection interruption can still split
the results. Hints only influence order. All eligibility, signature,
native verification and review requirements still apply.

The checkpoint keeps only the release-specific insertion points and their
identity. Both the channel pin and journal bind the order digest. Approvals
can remove jobs, including insertion points, without moving the remaining
jobs relative to the cursor. Existing captures retain their original order
until a new release capture or a manual restart.

Scheduled runs keep the verified release pinned through the end of the
ordered queue, even when the approved rows change. A new approval digest
starts a fresh journal. The runner verifies the new baseline, replays the
capture and plans eligible jobs after the last visited position. Only that
ordering boundary crosses journals. Holds, retries and previous results
do not count as evidence for the new approval. A request budget gap stays
eligible. The report records the boundary in `start_after` when present.

Completion of a suffix means the scheduled pass reached the end, even
if some earlier jobs became eligible during the pass. The next collection run checks
the channel and starts from the beginning, including when the channel
still points to the same release. A completed full pass on an unchanged
release and baseline remains reusable. Manual shard scans and explicit
`--after` cursors keep their original approval binding.

Download `discovery-<run id>` from the successful run. Its `checkpoint.json`
describes the last page, the files used for resumption and the union of
`signed_jobs` collected or repaired across all pages in this run. On a
`verification_only` run this list contains the remaining eligible signed
jobs from the queue after a fresh replay. Both kinds of runs
also include `report/result.json` and `report/candidates/` for independent
review. All evidence comes from public sources. Treat artifacts as public,
unapproved data. Never add secrets or private receipts to this workspace.

Artifacts expire after three days. Use a **new dispatch** to retry. The
workflow queues up to 100 waiting runs so another dispatch cannot replace
a pending restart. The runner walks workflow history across pages, ignoring
disabled schedule ticks with a confirmed skipped job. If a higher-numbered
scan has already succeeded, even a restart or manual recovery stops. Dispatch
a new run to apply that request after the newer checkpoint.

Avoid GitHub's **Re-run all jobs**. Only the first attempt can upload a
checkpoint, and a rerun can remove that artifact. Restore checks the
original attempt and stops if a successful checkpoint is missing or
expired. To recover, find an earlier successful main run with a retained
artifact. Enter the numeric ID from its Actions run URL in `recover_run`
on a new dispatch. This discards progress after that checkpoint and
applies the same identity and digest checks as an automatic resume.
If no checkpoint remains, use `restart` to begin again. The two inputs
are mutually exclusive. The upload limit is 1 GiB uncompressed.

If rolling back to a workflow without `start_after`, dispatch it with
`restart` before resuming scheduled discovery. This discards any in-progress
suffix an older reader cannot interpret. A finished suffix already
leaves a fresh cursor for the next pass.

A workflow without registry ordering cannot resume a checkpoint that binds
an order digest, even one saved after the registry fallback. To roll back,
dispatch the older workflow with `restart`, or with `recover_run` set to a
successful run from before the change. Both discard newer sweep progress.

## Verify new native candidates

Discovery checks signed metadata only. Its `native_passes` stays zero.
**Nix candidate verification** independently replays a successful first-attempt
main discovery run against the current approval digest. It selects new tools
and platforms whose program matches the trusted installation checker. It
stores evidence in separate three-day Actions artifacts. It never updates
the checkpoint, approvals or published catalog.

Dispatch on main with `discovery_run` set to the numeric discovery run ID.
The default selects newly collected jobs and checks zero-based `page` 0
on each platform. Use `all_rows` to include older candidates in the same
snapshot or to inspect checkpoints created before `signed_jobs`. Check the
planner log for page counts and oversized holds before requesting another
page. Plans use deterministic attribute order within each platform.

If a stalled archive used the shared staging budget, retry an independent
closure by keeping the same `discovery_run`, `all_rows` and `page` and setting
`retry_job` to its exact attribute and system, for example `age.x86_64-linux`.
Read the attribute and system from the resolution in `plan.json`. The planner
applies the filter after replay and pagination. An absent job fails planning.
Only the matching row and its original pinned dependencies use the fresh
worker budget. A missing dependency of that row still blocks it.

For a paired review after a failure, use the same discovery checkpoint and
`all_rows` selection, set `page` to zero and enter `age.both` in `retry_job`.
This searches every page for the exact attribute on each platform and
requires both jobs to be eligible. Use the two fresh results together.
Never combine passes from different attempts.

Automatic verification requires the separate repository variable
`NIX_NATIVE_VERIFY_ENABLED=true`. After each successful discovery it
checks up to two pages per platform. A seed-only run or an empty selection
starts no workers. When more pages fit the individual worker limits, discovery
saves their job names and release identity in `workspace/native-queue.json`.
If one platform of an eligible pair overflows, both wait so paired reviews
can use one discovery origin. Manual page numbers stay unchanged.

While the queue has entries, discovery spends the next scheduled runs
replaying the same capture against the current verified approval. It pauses
collection and channel lookup until every eligible job has been offered.
The native planner independently checks the replay and deferred selection.
Oversized, ineligible and already offered jobs leave the queue. No previous
passes carry forward. Disabling native verification drops the queue on
the next collection. An offer does not guarantee a completed check. For
missed workflows or failed workers, dispatch against the retained checkpoint.

If the planner refused a changed approval digest, use a fresh **discovery**
dispatch with native verification enabled and `recover_run` set to the refused
discovery run. This discards any later progress. Discovery replays that
checkpoint's offered and deferred names against the current approval before
resuming collection. Only still-eligible jobs are offered. Use the new
discovery run ID for retries. A verification retry against the original
checkpoint still refuses the old digest.

Workers run two at a time on hosted x86-64 Linux and Apple Silicon. The
`xcode-27` runner provides macOS 27. Each has 45
minutes including compilation and downloads. Staging allows six minutes
total and 30 seconds per archive. No installation starts after minute 41,
leaving time for cleanup and evidence upload. Rows that miss the install
cutoff get `worker_deadline` and remain blocked. One page permits up to
60 jobs, 384 distinct objects, 768 MiB of compressed archives, 3 GiB of
distinct NAR data and 8 GiB of NAR data counting repeated installations.

After first attempts, each worker may retry up to eight archives once each
after a transient transport error: a stalled transfer, a dropped
connection, or HTTP 429 or 5xx. A 404 and any length or digest mismatch
never retry. It may also retry two checker timeouts once each. Retries
consume the remaining time, object, job and byte budgets. An archive must
pass the same length and digest checks. A checker retry runs alone in a
fresh directory and records one final receipt with `retried_timeout` set.
Other errors and exhausted budgets get no automatic retry.

Workers share verified archive bytes only within a page. They fetch from
`cache.nixos.org` with a clean environment, then run two offline installations
at a time in fresh directories. Each check may take 60 seconds plus one
second per MiB of NAR data it installs, up to five minutes. Bubblewrap on
Linux and a sandbox profile on macOS restrict access. The checker verifies
signatures, installs and relocates files, and inspects the expected executable.
It never starts the candidate. macOS permits the system codesign tool.
Before staging, the checker tries to publish an empty read-only directory
in the sandbox using the same exclusive rename as the store. The macOS 15
hosted image denied this operation. A failed probe stops the worker before
any downloads, so an incompatible host cannot look like a page of broken
packages. A missing or corrupt archive
blocks every dependent row with `archive_unavailable`. Independent
closures on the same page still run. The summary counts `blocked` rows
separately from `checked` installs.

Each `native-<system>-<page>-<attempt>` artifact has a summary, plan, policy
and receipts. Each failed receipt has a `reason`, and the summary counts
failures by reason. The worker's job page lists each failed row with its
reason and diagnostic. Check `native_passes` and individual diagnostics even when
the workflow succeeds. If every per-row check fails the evidence job can
still succeed with zero passes. Each failed row remains ineligible for
export. Receipts expire in 24 hours and bind the exact
resolution, program, closure, installer and policy. These public observations
are unauthenticated. They cannot substitute for trusted approval evidence.
Never feed them directly to publishing or a reviewed export.

### Propose tools that passed on both platforms

`.github/workflows/nix-propose.yml` turns the receipts into a review. Four
times a day while the `NIX_PROPOSE_ENABLED` repository variable is `true`, or
when dispatched, it reads every successful first-attempt verification run on
main from the last day that started workers (or only the dispatched
`native_run`). Each run is checked on its own, and the most recent current
pass wins for each tool and platform:

```sh
python3 -B -m catalog.discovery.propose_new fetch "$RUN" "$evidence"  # empty RUN: every recent run
# fetch leaves $evidence absent when no run had worker evidence.
test -d "$evidence" &&
  python3 -B -m catalog.discovery.propose_new propose "$evidence" "$discovery" approved.json "$proposal"
```

`fetch` checks each worker artifact against the API digest. `propose` counts a
receipt only when it passed, is unexpired and binds the job its own plan and
policy describe. It adds a tool only when it is new and passed on
`x86_64-linux` and `aarch64-darwin` with the same version, attribute and
source. `report.json` lists what was added, and each tool with at least one
current pass that was not added, with the reason. A tool whose discovery
checkpoint GitHub has already expired is skipped on its own with that reason. Tools that failed on every
platform are not listed; read the worker summaries and diagnostics for those. `propose_new budget proposed.json` then runs the publisher's own
metadata capture over the whole proposed catalog, so a batch that would push
the feed past the publisher's object or metadata limit never reaches review. The workflow stages the rows like a release update and opens one
unsigned `codex/nix-catalog-new-*` PR through `catalog/propose.sh`. While
any catalog proposal is open, a run exits successfully without proposing and
does not resume when that proposal closes: the next scheduled run proposes
again, or, with scheduled runs disabled, dispatch the workflow after the
proposal closes. It shares the `nix-catalog-proposal`
concurrency group with the `nix-index` discover job, so release updates and
new tools never open proposals at the same time.

Receipts only choose candidates here. The approval is the PR itself:
Buildkite reinstalls every proposed Linux row, a reviewer checks identity and
recipe, and the publisher signs only after the merge. `nix-index.yml` installs
every Apple Silicon row again before it publishes.

### Propose a list of tools

To add chosen tools without waiting for the sweep, dispatch the same workflow
on main with their nixpkgs attributes:

```sh
gh workflow run nix-propose.yml --ref main -f tools="uv pnpm"
```

A list has at most 25 plain attribute names. One run does everything:

1. `collect` refuses a bad list, an open proposal and a main without a green
   build. Then [`listed.py`](listed.py) copies the newest discovery checkpoint
   and collects the signed metadata of exactly these tools. The sweep never
   reads the result.
2. `verify` calls `nix-native.yml`, which installs the tools on both platforms.
   The two jobs have only a read-only token.
3. `propose` replays the metadata itself, stages the rows and opens one PR. It
   takes only the artifact whose ID and digest `collect` passed on before
   anything was installed. An installing job can choose among those pins with
   its receipts, but can't supply a pin or any text for the PR. Its review sheet names each project,
   licence, build, size and unusual point.

The list succeeds as a whole. If a tool is unknown, held, already in the index,
not built or signed on both platforms, or fails its installation, the run stops
and names every such tool. New tools also wait until the pinned nixpkgs commit
is three days old, so that nixpkgs can revert a bad change first.

Main may move on during the run if the new commits change only `docs/`, `src/`,
`test/`, `tests/`, Markdown files at the root and crates that the catalog CLI
isn't built from. After any other change, dispatch the list again. Never rerun the old run.

The PR waits for a person until the repository variable `NIX_NEW_TOOLS_MERGE` is
`true`. Then it can merge itself, as described in the [catalog guide](../README.md).

A tool whose program or package has another name needs an entry first: in
`CHECKER_PROGRAMS` in `tools/native_batches.py` and `check_bin` in
`examples/check_platform.rs`, or in `PNAMES` in `release.py`. Add its release
repository to `PROJECTS` in `discover.py` for daily updates. The workflow
doesn't write code.

## Compare pinned releases for updates

To locate archived releases for reviewed nixpkgs revisions, pass their full
hashes to the release locator. The locator starts with the official current
channel and searches the requested release series in the public archive.

```sh
python3 -B -m catalog.discovery.release_locations "$reviewed_revision" \
  --series 27.05 --pages 4 > "$release_locations"
```

Omit `--series` to search the current release series. The result reports
unresolved revisions and any series whose page or revision budget ran out.
Use the located release names with `collect init` to verify their checksums,
Git commit and Hydra evaluation before collecting candidate jobs.

Use the exact approved rows and independently pinned manifests for the old
approved releases and the newer channel. Pass `--previous` for each snapshot
needed to reproduce the approved pins, including disjoint snapshots of one
release. The comparator runs offline
and writes a private `proposed.json` and `report.json`.

```sh
python3 -B -m catalog.discovery.updates "$proposal" \
  --approved "$verified_rows" "$approved_digest" \
  --previous "$previous_tree" "$previous_manifest_digest" \
  --current "$current_tree" "$current_manifest_digest" \
  --evidence "$update_capture" "$evidence_ledger_digest"
```

The comparator starts from the approved preferred row or sole resolution in
each tool and platform group. Its previous snapshot must reproduce that
exact pin. The newer release must retain the nixpkgs attribute, output and
executable, declare the same upstream GitHub repository and have a complete
signed cache closure. A version-specific GitHub release changelog can
identify the repository when the homepage points to a documentation site.
New versions must match the upstream project's latest
stable GitHub release. Recognized tags are the exact version, `v` followed
by the version, or the nixpkgs attribute followed by a hyphen and the
version. The older stable tag must use the same convention and predate the
latest release. The comparison reads publication dates and checks that
the newer nixpkgs revision descends from the approved revision.

Use the same observation ledger format as capture. The report lists missing
Hydra jobs and exact GitHub URLs with their intended ledger filenames. An
empty `sources.jsonl` starts a comparison with no GitHub observations. A later
run can supply the captured response bytes and updated ledger digest. The
comparator preserves pins with missing evidence, unsupported tag conventions
or same-version rebuilds. It relies on publication timestamps and treats
version strings as opaque.

Each proposed update retains all old pins and places the preferred resolution
in the batch for review. All retained pins require usable cache closures for
publication and renewal. When a retained closure becomes unavailable, restore
its availability or review an approval that removes the affected pin.

Review the proposed batch and run native verification through the approval
path. Before staging and again before accepting the descriptor change, compare
the report baseline with the digest of the current approved rows on main
(`rows_sha256`; `sha256` names the tree root).

```sh
git fetch origin main &&
  baseline=$(jq -er .baseline_sha256 "$proposal/report.json") &&
  current=$(git show origin/main:catalog/review.json | jq -er .rows_sha256) &&
  test "$baseline" = "$current"
```

If the digest changed, rerun the comparison on the current approved rows and
submit the resulting proposal for review and native verification.

### Collect missing update evidence

Use `acquire_updates` with the report from the offline comparison and its
SHA-256. The release capture must be initialized for the same release as the
report. Use a private upstream evidence directory for each candidate release.

```sh
python3 -B -m catalog.discovery.acquire_updates \
  "$proposal/report.json" "$report_digest" "$capture" "$update_capture"
```

The bridge limits each run to 20 jobs, 128 cache requests and 12 GitHub
requests. `--jobs`, `--narinfos` and `--github-requests` set smaller
budgets. The result includes a `next_job_offset` to pass as `--job-offset`
when continuing through the same report. It points to the first incomplete
job in the batch, or the next batch when every job completed. Use a new
comparison or choose a later offset explicitly to work around a job that
continues to fail. A missing or incomplete GitHub
response stays available for retry. A previously verified response is reused,
and a report without pending evidence makes no requests.

The captured GitHub release observations describe one point in time. To
compare against a later upstream stable release for the same channel,
start with a new upstream evidence directory and an empty ledger. Reuse
the release capture and candidate tree, including their Hydra and
cache evidence. The ledger uses the exact tag's SHA-256 in the filenames
for tag observations, so case-distinct tags retain separate evidence.

To reuse an archived upstream response under the current filenames, verify
the archived ledger against its original digest and each response against its
recorded size and SHA-256. In a fresh private evidence directory, copy the
verified bytes under the name returned by `collect.update_observation` for the
recorded URL's path and query. Write a new `sources.jsonl` with the resulting
filenames, preserving the response URLs, digests, sizes and observation times.
Pin the new ledger digest and rerun the offline comparison to generate a
current report before acquiring any still-missing observations.

After acquiring jobs, replay the candidate capture and pass the resulting
manifest digest to a new comparison. Use the ledger digest from acquisition
when it returns one, or the existing digest for a jobs-only run. The new
report may ask for the older release tag after seeing the current one.
Each comparison produces a proposal for review and native verification.

Run the offline fixtures with `python3 -B -m unittest discover -s catalog/discovery`.

## Review paired installations

After native verification, [compare passing Linux and Apple Silicon results](../../tools/native_review.md)
with their pinned nixpkgs recipes and upstream releases. The report lists
each new tool with its repository and version. Publishing still requires
independent approval and private installation checks.
