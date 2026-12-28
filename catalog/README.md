# Refresh the Nix index

The index maps a tool, release and system to a pinned Nix output. R2 serves
unsigned review objects and the signed client feed. Clients download package
archives from the Nix cache.

Build the internal CLI in this checkout. The online commands use the checkout's
publisher scripts at the build-time checkout path and system Python 3 on Ubuntu.
Use a trusted checkout and rebuild after moving it. Discovery also needs
`python3-cryptography`. The offline catalog commands are Rust.

```sh
cli=$(python3 -B -m catalog.build)
"$cli" catalog --help
work=$(mktemp -d)
python3 -B -m catalog.rows fetch "$cli" >"$work/approved.json"
"$cli" catalog discover --approved "$work/approved.json" --output "$work/proposed.json"
"$cli" catalog bundle-rows "$work/candidate" "$work/proposed.json"
python3 -B -m catalog.rows changes "$work/candidate"
"$cli" catalog rehearse
```

Discovery checks the preferred pin or sole pin for each mapped tool and
system. An update retains the previous pin and marks the new pin preferred.
An unavailable Hydra job or release leaves that pin unchanged. When latest
builds differ, discovery chooses the Hydra evaluation covering the most
eligible updates, breaking ties in favor of the newest evaluation. Other
updates wait for a future run. Discovery checks the upstream stable release, publication date,
nixpkgs ancestry and cache signatures. An unavailable or inconsistent
comparison holds all updates sharing that pair of revisions. If no
comparison succeeds, discovery fails. Only new proposals consume the
256-object discovery budget. Discovery checks each build against the
evaluation's member list and interleaves cache walks across eligible roots.
Only proposals with complete verified closures advance. Discovery fails
if all candidates at either check fail. Pins from other flakes stay unchanged.
Rehearsal and renewal verify every approved version, including history.
If the cache no longer delivers an old closure, renewal leaves that tool out
and [names it](#publish-or-pause). If the catalog exceeds publication limits,
renewal fails. Review the affected locks before explicitly removing
a version and rehearsing the revised set. Additional tools, outputs and historical
pins stay in the proposed array for review. A new build of the same version
needs manual review. Approved rows live in R2 as a content-addressed tree:
one object per tool under `https://nix.jdx.dev/rows/tools/`, 256 buckets
keyed by a hash of the tool name under `rows/buckets/`, and a root under
`rows/roots/`. [The review descriptor](review.json) pins the root, the
SHA-256 of the full canonical array and the row count. A fetch downloads each
object by the digest its parent names and checks it before reading further.
The Rust verifier then checks the whole tree, schema, count and contents
before returning any rows. Fetches can share an object store, so a second
review downloads only the objects it changes.

If R2 does not serve the root a review names (HTTP 404), and only then, a
fetch rebuilds the tree from the published canonical array at
`rows/<rows_sha256>.json`. It checks that array's digest, bundles it with the
Rust CLI and requires the rebuilt `review.json` to match the reviewed one
byte for byte before verifying. Approvals from before the per-tool tree have
such an array, so pull requests and main verify them without credentials.
A missing or damaged object below a served root still fails closed. Each
`nix-index` run on main checks whether the reviewed root is served. If not,
after main passes Buildkite, it rebuilds the tree the same way and stages
it, root last (`python3 -B -m catalog.rows ensure "$cli"`). A manual
dispatch without `publish` does the same, and so does a new-tool proposal
before it links the current root. Staging a candidate reads every bucket of
the current root again from the public origin and uploads the whole tree if
any is missing or altered. Tool objects below unchanged buckets are reused:
published objects are immutable and never deleted. If one is lost, every
fetch of that tree fails closed until its exact bytes are restored.
For a tool and system with several approved resolutions, wrap exactly one
as `{"preferred": <resolution>}`. The publisher signs the reviewed choice as
the default while exact historical versions stay available. Native checks
still verify every resolution in the group.
Adding a tool requires review of its upstream identity and a native executable
check. Enroll it in daily release proposals by adding a release mapping to
`catalog/discovery/discover.py`.

The [Nix index workflow](../.github/workflows/nix-index.yml) runs daily at
06:23 UTC. It stages the changed objects in R2 and opens one PR for the new
root. Uploading rows does not authorize installation. Each PR lists only the
changed tools, each linked to its old and new object. Buildkite installs every
approved Linux x64 package on each main commit in temporary prefixes, checks
the relocated binaries and removes the prefixes. It never runs them. A pull
request skips the catalog check unless it changes `catalog/review.json` (which
checks the added/changed rows plus a fixed sample) or touches the code that
fetches, verifies, relocates or selects packages (which installs every Linux
row). A row that the cache does not deliver only causes a warning on the
build's page if it was approved before: a 404, or a failure of the network or
the server. That covers up to 1% of all rows. A new row in a pull request, and
any failure that can come from jdix itself, such as a wrong signature or a
refused relocation, still fails the build. One case can look alike: if a change
to jdix asks for a wrong address for only a few rows, the cache answers 404 as
well. So check such a warning on a pull request that changes how jdix
downloads. Approved Apple Silicon outputs are verified in the `verify-macos`
job of `nix-index.yml` before every publish (and new tools on both platforms in
`nix-native.yml`).

A daily PR that only bumps versions merges itself. Every changed tool must
keep its systems and all its pins, and gain one new preferred version of the same
nixpkgs attribute and output. The run that opened the PR then verifies its
Apple Silicon rows, waits for publishing to end, since a new commit on main
aborts it, and turns on auto-merge, which waits for Buildkite. The next
publish signs the new pins. To stop a bump, close its PR or turn off its
auto-merge. If a check fails, the PR stays open and blocks later proposals
until someone merges or closes it.

New tools can also merge without a person reading each one. A maintainer
[dispatches a list](discovery/README.md#propose-a-list-of-tools), and the run
opens one PR that merges itself if all of this holds:

- The repository variable `NIX_NEW_TOOLS_MERGE` is `true`. It is unset by
  default. Delete it to stop later runs from merging. For a run that has
  already started, also close its PR or cancel the run.
- After the PR is open, Linux and Apple Silicon install its rows again on new
  machines, with the installer that main has then. Only the result that GitHub
  records for these jobs counts, never a file from a job that installed
  something. No job starts the programs.
- Another job, which installs nothing, works out every new row again from the
  live nixpkgs release, Hydra and the binary cache ([`merge.py`](merge.py)). The
  release must be 3 to 30 days old.
- The PR adds exactly the listed tools and changes no approved one, and it
  changes no file but `catalog/review.json`.
- No more tools enter the index in 24 hours than the maximum below. Tools merged
  by hand count too, and so do tools that were removed again.
- Buildkite passes on the PR within 20 minutes.

The run then merges at once. It never leaves an auto-merge armed. It waits for a
running `nix-index` run to finish first, because publishing aborts when main moves. If a
check fails or is over an hour old by then, the PR stays open for a person. The
same goes if anyone closed the PR before, even if it is open again, if it no longer
targets main, or if main has changed anything but `docs/` since the recheck. The run
looks at all of this right before it merges. A change in the seconds between the two
isn't noticed.

The merge uses the workflow's own token, so GitHub starts no Actions workflow
for that push to main. Buildkite builds such pushes too. `release-plz`, `perf` and
`link-discussions` run at the next other push, and the daily `nix-index` run
publishes the rows.

### How many tools a day

The maximum is `MAX_TOOLS` in [`listed.py`](discovery/listed.py). It never goes
up by itself. Each step up is a small PR that changes this constant and lists
the numbers of the days before it.

| Tools in 24 hours | Next step after | Needed first |
|---|---|---|
| 25 | 3 days with merged lists | |
| 100 | 5 days with merged lists | main and `verify-macos` install only changed rows and a sample ([from about 700 rows](#when-checks-need-a-sample)) |
| 250 | | higher limits than 16,384 objects / 128 MiB metadata in `refresh.py`; the install jobs split over more machines; more time for the `recheck` job |

The days count only if none of these stop rules was hit:

- More than 25% of the installs fail, or a tool fails that passed before.
- Installing new tools takes more than 90 Mac minutes in a day, both installs
  before the merge together.
- The index reaches 80% of one of the publisher's limits.
- Publishing takes more than 15 minutes.
- A client's lookup gets more than 20% slower.

After a hit, go back one step, find the cause and count the days again from the
start. Never weaken a check to add tools faster.

250 follows from the Mac minutes: about 10 seconds for each tool, and each one
is installed twice before the merge, so 250 tools take up to 85 minutes.

These checks show where a package comes from and that it installs. They don't
show that its authors mean well. All other proposals wait for a person: review
the source revision, version, output and store path before merging.
The signing job verifies the rows against the digest on green `main`. Failed
discovery leaves those approvals in place and does not prevent renewal.
If main's Buildkite build has not finished when a job needs it, the job waits
up to 15 minutes. A failed build or a new commit on main stops the job at once.

### When checks need a sample

Build the sample when the index reaches about 700 rows, on both systems
together. Until then main and `verify-macos` install every row each time, which
must stay under 15 minutes per system. On Apple Silicon, 221 rows took about 2.5
minutes on 2026-12-26, plus about 2 minutes to build the checker.

## Stage a manual pin change

The daily workflow stages the trees it proposes. A change made by hand has
no published array to rebuild from, so its tree must be staged before review.
For a same-version rebuild, prepare the full proposed array, bundle it and
list its changes as above. A maintainer with bucket write access checks
the proposed revision and output, then stages the bytes from a trusted main
checkout before opening the digest PR. Build the CLI before supplying any
storage credentials. Keep credentials out of PR jobs and unreviewed code.

```sh
"$cli" catalog bundle-rows "$work/bundle" "$work/proposed.json"
# Use the bucket credentials only for this upload. No signing seed is needed.
python3 -B -m catalog.rows stage "$cli" "$work/bundle"
```

Staging verifies the whole bundle, then uploads only the tool objects and
buckets that differ from the root in `catalog/review.json`, and the root
last. If it cannot read that root it uploads every object. Each upload is
confirmed through the public origin. Then copy `$work/bundle/review.json` to
`catalog/review.json` for review, and include the `changes` output in the PR.
Buildkite fetches the proposed tree without credentials. Only
the publisher on green main can turn reviewed pins into a signed snapshot.

## Publish or pause

A manual dispatch defaults to a rehearsal. It signs with a disposable key,
compares two cache captures and prepares the full mirror locally. Dispatch
from any branch to rehearse its code end to end without the real key, for
example `gh workflow run nix-index.yml --ref <branch>`. Only main can
discover, stage or publish. Set the
repository variable `NIX_INDEX_ENABLED` to `true` for scheduled proposals
and publication. With that variable enabled, select `publish` on a dispatch
to renew early. The separate `propose` input requests an update PR.

Each capture reads up to four narinfo files concurrently and counts shared
objects once across all reviewed rows. Each pass allows 16,384 distinct
objects and 128 MiB of metadata in total, with a 64 KiB limit per file.
Exceeding a limit or encountering conflicting names for one store
hash stops renewal before publication. The Rust verifier still checks the
full signed closure for each row and compares both captures before promotion.

Renewal leaves out a row in three cases. The first is metadata of its closure
that the cache does not deliver: it answers 404, or the network or the server
fails three times in a row. The second is a Linux row with an archive in its
closure that the cache does not have, by the same rule. The third is an Apple
Silicon row that `verify-macos` cannot download, for the same reasons, or
cannot install. The run's summary and its warnings name each such row with the
reason. All rows of that tool on that system go together, so an older version
never replaces the newest one. The rows stay approved, and the next renewal
tries them again.

Nothing is published if more than 1% of all rows would go. Any other failure
stops renewal too, such as a wrong signature or hash, another HTTP status like
403, an archive that jdix cannot unpack, or an object that disappears between
the two captures. Renewal only asks whether the Linux archives exist. Main's
Buildkite build downloads and installs them, and renewal needs that build to
have passed.

Only the `nix-index` environment on the `main` branch holds the base64
Ed25519 seed and the R2 credentials for `mise-nix-index`. The Rust signer
reads a 32-byte seed from stdin. The publisher checks the result against
[the pinned public key](signing-key.hex). The SHA-256 of the decoded key
selects the [channel](https://nix.jdx.dev/v1/a55dc89a3f9014a8c32357f7850cee8485690f535fe73db71e2ca09ad20b8d48/stable.json).
Never obtain the trust key from a channel pointer.

Each snapshot lasts seven days. The publisher reserves a sequence on the
`codex/index-journal` branch before signing. It records the verified candidate
before uploading, checks immutable objects through HTTPS, then conditionally
replaces the channel pointer and confirms the write. The journal stores only
public checkpoints.

The signed snapshot names one index root. The root lists 256 buckets keyed
by a hash of the tool name, and each bucket names the shard for each of its
tools and systems, all by SHA-256. A client reads the root, one bucket and
one shard, and keeps unchanged buckets cached across snapshots. The
publisher uploads children before parents: new shards, new buckets, the
root, then the snapshot. It skips buckets the previous root already lists,
after reading each one again from the serving origin. That publication
verified their shards from the origin, and published objects are immutable
and never deleted. The publisher reaches that root only through digests from
the journal's pointer, and uploads every bucket if any read fails. To repair
a lost shard, restore its exact bytes; its digest names them. See the
[index format](../crates/jdix-index/README.md).

If public delivery of a reviewed object fails, restore the exact bytes at
its digest before renewing. A missing or corrupt object blocks native checks
and renewal. The current pointer remains valid only until its signed expiry.
If rehearsal is blocked, an operator in a trusted main checkout can run
`python3 -B -c 'from catalog.refresh import reconcile; reconcile()'` with the
journal and R2 credentials to confirm a completed write independently. This
requires no signing seed and neither uploads data nor reserves a sequence.

If an upload stopped, rerun with `publish`. A pointer matching any outstanding
candidate completes the interrupted transition. A different pointer or
missing journal stops publication. Restore independent journal evidence
before retrying. Never reset the sequence for an existing key. To revert a
package, review its earlier pins on main and publish a higher sequence.
To rotate, bootstrap a fresh journal for the new public key and distribute
the new key and minimum checkpoint independently before switching readers.
See the [catalog protocol](../crates/jdix-catalog/README.md).
