# mise-pkg-index

Version 1 maps a tool, system, attribute, concrete version and output to a
pinned GitHub flake and upstream Nix store path. It operates on bytes in memory.

## Generate

Pass owned `Resolution` rows to `generate`. The jq fixture in
`tests/fixtures/jq-1.8.2/resolution.json` at the workspace root is one row.
The returned `Bundle` contains compact UTF-8 JSON without trailing newlines.

- The manifest has `format` set to `mise-pkg-index-v1` and a `shards` array.
  Each entry contains `tool`, `system` and `sha256`, in that order. Entries are
  unique and sorted by the UTF-8 bytes of the tool and then the system.
- Each shard is a nonempty array of rows for that tool and system, in fixture
  field order. Rows are unique and sorted by attribute, version and output
  using the same byte ordering. Outputs for one attribute and version must
  share a flake identity. The shard key is the full lowercase SHA-256 hex
  digest of its bytes.

Sign the exact manifest bytes with a dedicated Ed25519 key outside this crate.
Changing one shard leaves unrelated shard keys intact.

## Resolve

1. Call `Manifest::verify` with the raw bytes, detached 64-byte signature and
   an independently trusted 32-byte public key. The caller owns key distribution,
   download limits and freshness or rollback policy.
2. Use `digest("jq", "x86_64-linux")` to locate the shard. Pass those same
   identifiers and the retrieved bytes to `open`. Propagate verification errors.
3. Call `lookup("jq", "1.8.2", "bin")` for an exact match. For a provider
   request, filter and order `versions("jq")` using provider rules, expand
   default outputs and pass both to `select`. It returns the first candidate
   satisfying all outputs in request order. A missing match returns `None`.

Providers still own group solving, lock compatibility and verification of
downloaded store objects.

## Installer records

For installation, use a `mise-pkg-index-v2` manifest. Its directory layout
and ordering match v1. Each shard row wraps a full v1 `resolution` with
`narinfo_sha256` (lowercase hex SHA-256 of the raw root narinfo) and
`max_prefix_bytes` (the relocation transform 2 prefix budget for that closure).
The catalog's `stage-install` command verifies cache metadata before calling
`generate_install`. The encoder itself only checks structure and ordering.

A publisher can call `generate_install_with_preference` to mark one installer
record per tool and system. The shard encodes the marked row as
`{"preferred": <installer record>}`. The manifest's shard digest authenticates
the preference and the record together. Two marked rows invalidate the shard.

After checking freshness, verifying the manifest and opening the tool/system
shard, call `shard.select_install("jq", ["1.8.2"], "bin")?`. Supply concrete
versions in provider preference order. A missing match yields `None`. A v1
shard returns `Error::MissingInstallMetadata`. Existing path lookups work
with either version.

For a request that follows the publisher's preference, call
`shard.preferred_install()?` and check the requested attribute and output
against the returned record. A shard with one installer record selects that
record. A shard with several records needs a marked row to return a preference.

Use the returned record's `resolution.store_path` as the pinned root. Compare
the absolute prefix byte length with `max_prefix_bytes` before installation.
Require `record.matches_narinfo(bytes)` on the exact root response passed to
the store client, including the final newline. Stop on mismatch. Continue to
verify the full closure and archives during installation. The prefix budget
only describes alias capacity. The relocator still checks the actual prefix
and binaries.

## Refresh a signed feed

The portable `feed` module is also exposed as `mise_pkg::nix::catalog::feed`.
The publisher writes `v1/<sha256-of-trusted-public-key>/stable.json` last.
Resolve all paths below that independently chosen feed root.

1. Bound the pointer to 256 bytes and call `Checkpoint::from_pointer`. It
   validates the locator only. Never use it as the previous trusted checkpoint.
2. Read `snapshots/<locator.snapshot_sha256()>/snapshot.json` (at most
   4096 bytes) and its raw 64-byte `snapshot.sig`. Call
   `locator.verify_snapshot(bytes, signature, trusted_key, now, previous)`.
   Use trusted Unix seconds. It checks both pointer fields, the signature,
   `issued <= now < expires` and monotonicity against the previously accepted
   checkpoint. Only an identical snapshot can repeat a sequence.
3. Under `manifests/<snapshot.manifest_sha256()>/`, read `manifest.json` and
   the raw 64-byte `manifest.sig`. Call `snapshot.open_manifest(bytes, signature)`.
   Use the returned manifest for `shards/<digest>` as above. Bound both manifest
   and shard downloads to 16 MiB before buffering. Check cached bytes too.
4. After verifying the required shards, atomically persist
   `snapshot.checkpoint().to_string()` before exposing the result. Restore it
   with `parse::<Checkpoint>()`. Serialize refreshes across processes, or
   recheck the previous checkpoint under lock before committing.

Pin a minimum checkpoint with the trusted key to prevent bootstrap replay.
Only an explicit first use without such a floor should supply `None`.
Missing or corrupt state after initialization must fail closed. Keep a
separate checkpoint for each trusted feed, including during key rotation.
The library leaves clock trust, HTTP policy and state storage to the caller.

## Selective installer client on Unix

`mise_pkg::nix::catalog::feed::Client` implements the refresh protocol above
for v2 installer catalogs. Provide a trusted public key and minimum checkpoint
out of band. Use a persistent absolute directory under private trusted parents
on a filesystem with exclusive file locking, atomic replacement and directory
sync. Other platforms can use the portable verifier above with their own
durable checkpoint store. Protect
the state against local replacement and rollback. Never put it in a project
or in a directory that cache cleanup can remove.

```rust
use mise_pkg::nix::catalog::{self, feed::{Checkpoint, Client}};

let floor: Checkpoint = trusted_checkpoint.parse()?;
let client = Client::new(state, key, floor);
if first_use {
    client.initialize()?;
}
let shard = client.refresh("jq", "x86_64-linux", now, fetch)?;
let output = catalog::select(&shard, "jq", "x86_64-linux", "jq", ["1.8.2"], "bin")?;
let locked = output.record().clone();
// A later offline lookup checks the full saved identity.
let cached = client.cached("jq", "x86_64-linux", now)?;
catalog::select_locked(&cached, "jq", "x86_64-linux", "jq", "1.8.2", "bin", &locked)?;
```

- Call `initialize` only during explicit first-use provisioning for this key.
  It creates a new key namespace below the existing directory. Lost or broken
  state requires trusted recovery. Never infer first use from a failed read.
- For fresh resolution, `refresh` reads the pointer and reuses verified immutable
  bytes. A cold lookup reads one pointer, two signed documents with detached
  signatures and at most one requested shard. A verified manifest omission
  returns `ClientError::Index(mise_pkg_index::Error::Missing)` after committing
  the proofs and checkpoint, so a subsequent offline lookup can verify the
  absence. A listed shard must pass verification before an online refresh
  commits. The exclusive publication lock rechecks the durable floor.
  Concurrent fetches run outside the lock. A losing stale refresh fails.
- For a lock, `current` skips the pointer and reads through immutable cache
  misses at the effective checkpoint. Use `cached` to forbid network access.
  Pass the shard to `select_locked` with an independently retained record
  and the exact requested identity. No expired snapshot or alternative release
  is accepted. On expiry, explicitly refresh and check the same lock again.
- The host supplies trusted Unix seconds at the start of each operation.
  The callback receives relative paths under `v1/<key-sha256>/`. Stream bytes
  from a fixed trusted origin, reject redirects off origin and unsuccessful
  responses, and enforce timeouts. The client limits each read before parsing.
  A failed download or corrupt cached object fails the request. It never
  silently retries with older state. Immutable files accumulate across renewals.

### Distinguish offline misses

`cached` and `with_cached` return `ClientError::Unfetched` only for a shard
listed by the authenticated manifest whose digest has never been accepted
and whose file is absent. Use `with_cached` with a live clock to recheck time
and state immediately before acting. Missing proofs, expiry, rollback,
damaged objects and deletion of an accepted shard fail verification.
Online transport errors never become offline misses. Hosts may use verified
absence or an offline unfetched result to choose an independently trusted
source only for unlocked automatic selection.

The trusted local checkpoint file now contains the SHA-256 digest of a
history file binding the publisher namespace, snapshot checkpoint and
sorted set of accepted shard digests. Only verified shards enter the set.
If a new digest would exceed the 16 MiB history budget, the same commit
permanently marks that namespace saturated. Missing files can no longer
produce `Unfetched`. Signed manifest absences, verified fills, cached reads
and lock matching continue normally. This is local state, separate from
publisher signatures. The caller must prevent
replacement or rollback of the entire state including its trusted checkpoint.
The old prerelease cache format is rejected. Provision new state under
exclusive host control with a trusted floor at least as recent as the last
accepted checkpoint. Do not treat an old directory as a fresh cache.

### Recover an interrupted update

The checkpoint covers the entire feed. A successful refresh prepares only
the requested shard. Before going offline, call `current` for each other
required tool and system, check each saved record with `select_locked` and
confirm the checkpoint did not change during that pass. Serialize this
preparation with other refreshes if offline availability is essential.

The writer syncs the selected objects and staged history before replacing
the checkpoint, even for a new shard at the same sequence. It then syncs the
directory, promotes the history and syncs again. A reader can finish this
promotion only when the staged bytes match the trusted checkpoint.
A final sync error is an **uncertain commit**.
The new checkpoint may already be visible even though the call failed. Once
storage recovers, call `checkpoint()` to confirm the effective floor and use
`current` to fetch any missing objects at that floor. Repeat the exact lock
checks above. If expired, refresh explicitly to a valid snapshot retaining
the required records. If an immutable file is corrupt, repair it under
exclusive host control with the correct authenticated bytes before retrying.
Never restore a previous pointer, reset the floor or assume an earlier
snapshot is still usable because its files remain on disk.

### Size a feed

Count distinct tool/system pairs. Versions and outputs for the same pair
share a shard. For a nonempty compact v2 manifest, start with 41 bytes and
add 100 bytes per pair plus the JSON-escaped UTF-8 lengths of both names
(excluding quotes). For example, 100,000 pairs shaped like `tool-000000`
and `x86_64-linux` occupy 12,300,041 bytes. Check the actual encoded bytes
against the 16 MiB limit for the manifest and separately for each shard.

The Unix client reads and verifies the entire manifest on each lookup,
including cache hits. It borrows unescaped strings from the signed bytes
and reads only the requested shard. The byte limits bound individual reads.
Budget additional memory for decoded entries and set timeouts in the transport.

To measure local file refresh and cached lookup times on synthetic feeds,
run `cargo test --release -p mise-pkg-index --test client -- --ignored --nocapture`
on Unix. The test runs each client in a fresh process and reports peak resident
memory on Linux. Timings include filesystem synchronization and exclude feed
generation and network latency.
