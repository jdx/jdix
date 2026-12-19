# Stage an offline package catalog

This private tool consumes one local `mise_pkg_index::Resolution` JSON object
per file. It never fetches upstream data or uploads the result. The jq input
pins nixpkgs revision `39ad350a0602fa0a58a544344e3e9187526ea45c`.
The publisher is responsible for checking each mapping against its source.

From the workspace root, with dependencies already cached, reproduce the
fixture using an intentionally public all-zero **test seed** and a fixed clock.
Never trust this seed for distribution.

```sh
cargo build --offline --locked -p mise-pkg-catalog -p mise-pkg-cli
out=$(mktemp -d)/jq
head -c 32 /dev/zero | target/debug/mise-pkg-catalog stage-install "$out" 1 100 200 \
  tests/fixtures/jq-1.8.2/cache \
  tests/fixtures/jq-1.8.2/resolution.json
target/debug/mise-pkg-catalog verify-install "$out/catalog" "$out/public.key" 150 new \
  tests/fixtures/jq-1.8.2/cache tests/fixtures/jq-1.8.2/resolution.json
target/debug/mise-pkg lookup --index "$out/catalog" --key "$out/public.key" \
  --now 150 --system x86_64-linux --output bin jq 1.8.2
```

The last command prints `/nix/store/m3y7hqmy20nd1ps6qy8410a326255bf0-jq-1.8.2-bin`.

## Prepare reviewed rows for immutable storage

`bundle-rows` prepares a new local directory from a JSON array of approved
resolutions. It sorts the rows by tool, system, attribute, version and output
in byte order, so any order of the same rows gives identical bytes. Each
tool's rows become one compact JSON object at `rows/tools/<sha256>.json`.
Each of 256 buckets, chosen by the first byte of the SHA-256 of the tool
name, lists its tools and their object digests at `rows/buckets/<sha256>.json`.
A root at `rows/roots/<sha256>.json` lists every bucket digest. Each key is
the SHA-256 of the object's exact bytes, so an approval changes only the
objects of the tools it touches, their buckets and the root.

`review.json` holds `schema` (`mise-pkg-approved-rows-v3`), the root digest in
`sha256`, the digest of the full canonical array in `rows_sha256` and
`row_count`. Keep the descriptor with the approval in Git.

```sh
work=$(mktemp -d)
cli=$(python3 -B -m catalog.build)
python3 -B -m catalog.rows fetch "$cli" >"$work/approved.json"
"$cli" catalog bundle-rows "$work/bundle" "$work/approved.json"
"$cli" catalog verify-rows "$work/bundle/review.json" "$work/bundle" \
  > "$work/verified-rows.json"
```

Supply `verify-rows` with the descriptor from an independently trusted review
and a directory holding the objects under `rows/`. It checks the root, every
bucket and every tool object against the digests that name them, then the
schema, row count, resolution validity, preferences and canonical encoding
before writing the exact verified array to stdout. The array must match
`rows_sha256`. The commands read local files and require neither a signing
seed nor network access. Descriptors are limited to 4 KiB, roots to 32 KiB,
buckets and tool objects to 1 MiB, bundling inputs to 256 MiB and the
canonical approved array to 16 MiB,
the size discovery reads.

## Installer metadata

Use `stage-install DEST SEQUENCE ISSUED EXPIRES CACHE ROW.json...` to build
an index. Supply a local directory of raw `<hash>.narinfo` files. The store
client checks the pinned path and cache.nixos.org-1 signatures for every
reachable object before signing. Missing or invalid metadata aborts staging.
No archives or network access are needed.

To designate the result for `latest`, wrap that input file's resolution in
`{"preferred": <resolution>}`. Each tool and system may have one marked
resolution. Other input files keep the plain resolution form. Use the same
marks for `verify-install` and `promote-install` as for `stage-install`. The
snapshot signature covers the preference through the root, bucket and shard
digests.

The catalog pins the exact root narinfo bytes, including transport fields
outside the cache signature. A transport change requires a new catalog.
Before promotion, run `verify-install CATALOG PUBLIC.key NOW CHECKPOINT CACHE ROW.json...`
with an independent, fresh capture of raw metadata from the intended serving
cache and the approved resolutions. This checks the signed tree, rebuilds the
index offline without a seed and requires an identical root digest before
printing the checkpoint. Only the offline example reuses the same fixture.
Ordinary `verify` checks internal consistency and cannot detect a staging copy
that already differs from the serving cache. Stop promotion on a mismatch.
For an already published discrepancy, issue corrected pins at a higher sequence.

For each distinct store path length in the verified closure, staging reserves
a slash and enough base32 alias bytes for all objects of that length. The
smallest remaining budget is the maximum prefix length in bytes. For jq the
shortest dependency path has 52 bytes and leaves 50 bytes.

## Artifacts

`stage-install` reads exactly 32 raw Ed25519 seed bytes from standard input.
Use a fresh destination under a private, single-writer parent directory. The
tool prepares a sibling temporary tree, checks it at the issue time and
renames it into place. Input order, filenames and the host clock have no
effect on artifact bytes.

```text
DEST/
  public.key                 raw 32-byte verification key
  catalog/
    snapshot.json            mise-pkg-snapshot-v2
    snapshot.sig             raw 64-byte Ed25519 signature over snapshot.json
    root.json                mise-pkg-index-v3 root listing 256 bucket digests
    buckets/<sha256>         one per distinct bucket, including the empty one
    shards/<sha256>          one per tool and system
```

Only the contents of `catalog/` belong in a distribution tree. Pin the key
independently through a trusted channel. The snapshot is the only signed
object. It signs a positive sequence, issue and expiry times in Unix seconds
and the full lowercase SHA-256 digest of the root. The root names every
bucket by digest, and each bucket names its shards the same way. A root is
limited to 32 KiB, a bucket to 1 MiB and a shard to 4 MiB, matching the
lookup client. See the [index format](../mise-pkg-index/README.md).

## Freshness and rollback

Run `verify CATALOG PUBLIC.key NOW CHECKPOINT` against a private, stable copy.
Supply trusted current Unix time. Verification requires `issued <= NOW < expires`,
checks the signature, the root, every bucket and every shard, rejects any
other file in the tree, and prints
`sequence:sha256-of-snapshot-json` on success. `mise-pkg lookup` checks the
signed snapshot, the root, the tool's bucket and the selected shard only.
Run verification before activation.

Use `new` only for initial trust with no prior state. A first client can accept
any unexpired signed snapshot, so ship a trusted minimum checkpoint with the
key when initial rollback protection matters. Persist the last accepted
checkpoint outside the catalog per trusted feed. Serialize updates and
atomically replace that checkpoint after verification, before exposing the
verified catalog. A missing checkpoint after bootstrap must stop the update.
A lower sequence or a different snapshot at the same sequence fails. Advance
the sequence for every renewal, including a deliberate return to older rows.
Key rotation requires independent trust provisioning. This tool leaves
checkpoint storage, clock trust and promotion to the caller.

## Rehearse installer promotion

`promote-install DEST CATALOG PUBLIC.key NOW CHECKPOINT STAGING_CACHE SERVING_CACHE ROW.json...`
prepares a local mirror for one signing key. It never uploads objects or reads
a signing seed. Use a private, stable workspace on a filesystem with file locks
and atomic rename. Use the approved rows and an independently pinned public
key. Keep both captures unchanged from collection through verification.

1. Run `stage-install` with the staging capture. Independently check the
   approved tool, version, system and output against their pinned source.
2. Recapture the serving narinfos in a separate directory. Run
   `verify-install` with that capture and the approved rows.
3. Run `promote-install` with the **previous** trusted checkpoint. It repeats
   verification, compares the two captures byte for byte for every reachable
   narinfo (including unsigned dependency transport fields), and emits the
   independently rebuilt bundle with the verified signatures. Distinct paths
   alone cannot prove independent collection. The two captures are publisher
   evidence, not part of the public feed.

For example, after the offline jq example above, simulate a second capture:

```sh
cp -R tests/fixtures/jq-1.8.2/cache "$out/serving"
target/debug/mise-pkg-catalog promote-install "$out/mirror" "$out/catalog" \
  "$out/public.key" 150 new tests/fixtures/jq-1.8.2/cache "$out/serving" \
  tests/fixtures/jq-1.8.2/resolution.json
```

Under `DEST/v1/<sha256-of-raw-public-key>/` the only mutable object is
`stable.json`. All hashes are full lowercase SHA-256 hex over exact bytes.
The wire path version is independent of the snapshot and index format versions.

```text
shards/<shard-hash>
buckets/<bucket-hash>
roots/<root-hash>
snapshots/<snapshot-hash>/snapshot.json
snapshots/<snapshot-hash>/snapshot.sig
stable.json    {"sequence":42,"snapshot_sha256":"<snapshot-hash>"}
```

The mirror writes children before parents: shards, buckets, the root, the
snapshot and finally the pointer, so every published digest resolves.

The pointer is an untrusted locator. Validate its shape and digest before
constructing paths. Require the signed snapshot to match both fields. Check
freshness and the trusted checkpoint, then the covered root digest, the
tool's bucket and the selected shard. Do not use the pointer to choose a
key or bootstrap trust. Pin the new key and minimum checkpoint independently
for a rotation. Never silently fall back to an older feed on failure.

### R2 publication contract

Use one trusted publication journal shared by all publishers, independent of
the public bucket. Serialize sequence allocation and record each issued
sequence against its signing key before signing. Never reuse a reservation.
Before attempting the channel write, durably record the exact candidate
pointer and verified checkpoint in that journal. Keep pending attempts
distinct from confirmed commits. Without this independent evidence an
unobserved advance can expire before another writer can verify it.

- Preserve the mirror between runs. A local writer holds `DEST/.publish.lock`.
  Upload only the named objects under `v1/`.
  Create the immutable objects first, conditionally on absence. Reuse an
  existing object only after comparing its exact bytes. On any conflict stop.
  Long-lived immutable caching is appropriate for these objects.
- Verify the immutable tree from its serving origin before advancing the
  channel. Recheck the clock. Use one conditional write for `stable.json`
  against the previously read object ETag, or create only if absent at
  bootstrap. Require that previous pointer to match the trusted checkpoint.
  Revalidate this small object on every refresh. Avoid caching missing objects.
- On a lost response, re-read the channel. An identical intended pointer and
  verified objects mean success. A different competing update requires a new
  preflight. The local command likewise checks the pointer under lock,
  refuses missing state after bootstrap and can resume partial immutable writes.
  Atomic visibility does not guarantee crash durability. Recheck the mirror
  after interruption.
- If a locally prepared snapshot expires before R2 advances, or a competing
  publisher wins, leave the divergent mirror alone. Confirm the remote state
  against the durable checkpoint (verify any advance before accepting it).
  Use a fresh DEST and that confirmed checkpoint to prepare a replacement
  above every previously issued sequence, including abandoned candidates.
  A fresh mirror needs only the replacement objects. Keep remote history
  intact. Never reset the checkpoint to `new` to recover an existing channel.
  If initial preparation of a fresh mirror stops before its first pointer,
  another fresh DEST is safe with the same confirmed checkpoint.

#### Recovery after an unconfirmed remote advance expires

Read the current pointer and ETag directly from the authenticated origin.
If it differs from the durable confirmed checkpoint, match its exact bytes
to a previously verified attempt for this key in the trusted journal.
Reject a lower sequence or a different hash at the same sequence. With an
exact match, record that observed remote write as confirmed under the
publisher lock, even if its validity period has since ended. This supplies
only a publisher rollback floor. It never authorizes installation, resets
client state or changes the verification clock. From a fresh DEST, prepare
a currently valid higher sequence against this floor, then condition the
replacement on that observed ETag. Restart reconciliation on a lost race.

If the journal is missing or the pointer cannot be matched, stop automated
promotion. Restore the independent journal or obtain the exact checkpoint
and highest reserved sequence through the signing authority's trusted
recovery process. If that evidence is irrecoverable, provision a new key
and bootstrap floor through the independent rotation channel. Never infer
trust from the public pointer or use a backdated clock.
- The printed checkpoint describes **local** success. Commit the publisher's
  trusted checkpoint only after confirming the remote update. Retain immutable
  history. Renew before expiry even if the root is unchanged, and use a
  higher sequence for rollbacks. The operator supplies trusted time and must
  bound the validity period and monitor renewal.
