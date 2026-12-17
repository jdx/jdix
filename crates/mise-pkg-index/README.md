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

After checking freshness, verifying the manifest and opening the tool/system
shard, call `shard.select_install("jq", ["1.8.2"], "bin")?`. Supply concrete
versions in provider preference order. A missing match yields `None`. A v1
shard returns `Error::MissingInstallMetadata`. Existing path lookups work
with either version.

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
