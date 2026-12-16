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
