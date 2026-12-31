# jdix-index

An index maps a tool, system, attribute, concrete version and output to a
pinned GitHub flake, an upstream Nix store path and the installer metadata
the publisher verified for it. It operates on bytes in memory.

## Generate

Pass `InstallRecord` values to `generate_install`. Each wraps a
`Resolution` (the jq fixture in `tests/fixtures/jq-1.8.2/resolution.json`
at the workspace root is one) with `narinfo_sha256`, the lowercase hex
SHA-256 of the raw root narinfo, and `max_prefix_bytes`, the relocation
transform 2 prefix budget for that closure. The catalog's `stage-install`
command verifies cache metadata before calling `generate_install`. The
encoder itself only checks structure and ordering. Use `check_resolutions`
to apply the same row rules to bare resolutions.

The returned `Bundle` holds compact UTF-8 JSON without trailing newlines in
three levels. Every object is named by the full lowercase SHA-256 hex digest
of its exact bytes.

- **Shard**: a nonempty array of the rows for one tool and system. Rows are
  unique and sorted by attribute, version and output using byte order.
  Outputs for one attribute and version must share a flake identity. A
  shard is at most 4 MiB (`SHARD_LIMIT`).
- **Bucket**: an array of `{"tool", "system", "sha256"}` entries naming
  shards, unique and sorted by the UTF-8 bytes of the tool and then the
  system. A tool belongs to the bucket numbered by the first byte of the
  SHA-256 of its UTF-8 name (`tree::bucket`), and every entry for that tool
  is in that bucket. A bucket is at most 1 MiB (`tree::BUCKET_LIMIT`).
- **Root**: `{"format":"mise-pkg-index-v3","buckets":[...]}` with exactly
  256 bucket digests in bucket order. Empty buckets encode as `[]` and share
  one object. A root is at most 32 KiB (`tree::ROOT_LIMIT`).

Generation fails rather than produce an object above its limit. The output
is byte-identical for any permutation of the same records. Changing one
shard changes only its bucket and the root: every other bucket and shard
keeps its digest. Sign a snapshot over the root digest outside this crate.

## Resolve

1. Obtain the root digest from an authenticated source, such as a verified
   snapshot (below). Call `Index::open(bytes, digest)`. It checks the size
   and digest before parsing, then requires a canonical root.
2. Read the object named by `index.bucket_sha256("jq")` and pass it to
   `index.open_bucket("jq", bytes)`. Size and digest are checked first. A
   bucket that lists a tool from another bucket, or is unsorted, fails.
3. `bucket.digest("jq", "x86_64-linux")` returns the shard digest, or
   `None` when the verified bucket proves the pair absent. Asking a bucket
   about a tool it does not hold is an error, never an absence. Pass the
   shard bytes to `bucket.open` with the same identifiers.
4. Call `lookup("jq", "1.8.2", "bin")` for an exact match. For a provider
   request, filter and order `versions("jq")` using provider rules, expand
   default outputs and pass both to `select`. It returns the first candidate
   satisfying all outputs in request order. A missing match returns `None`.

Propagate every verification error. Providers still own group solving,
lock compatibility and verification of downloaded store objects.

## Installer records

A publisher can call `generate_install_with_preference` to mark one installer
record per tool and system. The shard encodes the marked row as
`{"preferred": <installer record>}`. The bucket's shard digest authenticates
the preference and the record together. Two marked rows invalidate the shard.

After checking freshness and opening the tool/system shard, call
`shard.select_install("jq", ["1.8.2"], "bin")`. Supply concrete versions in
provider preference order. A missing match yields `None`.

For a request that follows the publisher's preference, call
`shard.preferred_install()` and check the requested attribute and output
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

The portable `feed` module is also exposed as `jdix_lib::nix::catalog::feed`.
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
3. Read `roots/<snapshot.root_sha256()>` and call `snapshot.open_root(bytes)`.
   Then read `buckets/<digest>` and `shards/<digest>` as above. The snapshot
   signature is the only signature: it covers the root by digest, and the
   root covers every bucket and shard the same way. Bound each download to
   its level's limit before buffering. Check cached bytes too.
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

`jdix_lib::nix::catalog::feed::Client` implements the refresh protocol above
for installer catalogs. Provide a trusted public key and minimum checkpoint
out of band. Use a persistent absolute directory under private trusted parents
on a filesystem with exclusive file locking, atomic replacement and directory
sync. Other platforms can use the portable verifier above with their own
durable checkpoint store. Protect
the state against local replacement and rollback. Never put it in a project
or in a directory that cache cleanup can remove.

```rust
use jdix_lib::nix::catalog::{self, feed::{Checkpoint, Client}};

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
  bytes. A cold lookup reads one pointer, the snapshot and its detached
  signature, the root, the tool's bucket and at most one requested shard.
  After a renewal, an unchanged bucket and shard come from the cache, so a
  warm lookup downloads only the pointer, snapshot, signature and root
  (about 18 KiB). A tool missing from its verified bucket returns
  `ClientError::Index(jdix_index::Error::Missing)` after committing the
  proofs, the bucket and the checkpoint, so a subsequent offline lookup can
  verify the absence. A listed shard must pass verification before an online refresh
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
  A failed download fails the request. It never silently retries with older
  state. Immutable files accumulate across renewals.
- A saved snapshot, signature, root, bucket or shard that fails verification
  counts as missing. The client fetches it once more, holds it to the same
  check and replaces the damaged file. Up to 1.13 it failed the request and
  left the repair to the host, so a damaged file stopped every later request
  as well. A missing file was always fetched again, so this trusts nothing
  new. Offline, the error has a `DamagedFile` with the path. The checkpoint
  and its history hold the rollback floor. The client never repairs those.

### Distinguish offline misses

`cached` and `with_cached` return `ClientError::Unfetched` only for a bucket
listed by the authenticated root, or a shard listed by the tool's verified
bucket, whose digest has never been accepted and whose file is absent.
Offline absence therefore requires the tool's bucket from an earlier online
lookup at this checkpoint or one with the same bucket digest. Use `with_cached` with a live clock to recheck time
and state immediately before acting. Missing proofs, expiry, rollback,
damaged objects and deletion of an accepted bucket or shard fail verification.
Online transport errors never become offline misses. Hosts may use verified
absence or an offline unfetched result to choose an independently trusted
source only for unlocked automatic selection.

The trusted local checkpoint file now contains the SHA-256 digest of a
history file binding the publisher namespace, snapshot checkpoint and
sorted set of accepted bucket and shard digests. Only verified objects enter
the set.
If a new digest would exceed the 16 MiB history budget, the same commit
permanently marks that namespace saturated. Missing files can no longer
produce `Unfetched`. Verified bucket absences, verified fills, cached reads
and lock matching continue normally. This is local state, separate from
publisher signatures. The caller must prevent
replacement or rollback of the entire state including its trusted checkpoint.
The old prerelease cache format is rejected. Provision new state under
exclusive host control with a trusted floor at least as recent as the last
accepted checkpoint. Do not treat an old directory as a fresh cache.

### Recover an interrupted update

The checkpoint covers the entire feed. A successful refresh prepares only
the requested bucket and shard. Before going offline, call `current` for each other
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
the required records. `refresh` and `current` also replace a corrupt
immutable file.
Never restore a previous pointer, reset the floor or assume an earlier
snapshot is still usable because its files remain on disk.

### Size a feed

The root is always about 17 KiB. Count distinct tool/system pairs: versions
and outputs for one pair share a shard, and each pair adds an entry of about
100 bytes plus its name lengths to its tool's bucket. Tools spread evenly
over the 256 buckets by hash. At nixpkgs scale, 100,000 tools on four
systems, the largest synthetic bucket is about 220 KiB, well under the
1 MiB limit. Check the actual encoded bytes: generation fails on an
oversized bucket or shard.

The Unix client verifies the root and one bucket on each lookup, including
cache hits, and reads only the requested shard. The byte limits bound
individual reads. Set timeouts in the transport.

To measure local file refresh and cached lookup times on synthetic feeds,
run `cargo test --release -p jdix-index --test client -- --ignored --nocapture`
on Unix. The test runs each client in a fresh process and reports peak resident
memory on Linux. Timings include filesystem synchronization and exclude feed
generation and network latency.
