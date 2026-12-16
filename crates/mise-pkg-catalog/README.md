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
  --system x86_64-linux --output bin jq 1.8.2
```

The last command prints `/nix/store/m3y7hqmy20nd1ps6qy8410a326255bf0-jq-1.8.2-bin`.

## Installer metadata

Use `stage-install DEST SEQUENCE ISSUED EXPIRES CACHE ROW.json...` to build
a v2 index. Supply a local directory of raw `<hash>.narinfo` files. The store
client checks the pinned path and cache.nixos.org-1 signatures for every
reachable object before signing. Missing or invalid metadata aborts staging.
No archives or network access are needed.

The catalog pins the exact root narinfo bytes, including transport fields
outside the cache signature. A transport change requires a new catalog.
Before promotion, run `verify-install CATALOG PUBLIC.key NOW CHECKPOINT CACHE ROW.json...`
with an independent, fresh capture of raw metadata from the intended serving
cache and the approved resolutions. This checks the signed tree, rebuilds the
index offline without a seed and requires an identical manifest digest before
printing the checkpoint. Only the offline example reuses the same fixture.
Ordinary `verify` checks internal consistency and cannot detect a staging copy
that already differs from the serving cache. Stop promotion on a mismatch.
For an already published discrepancy, issue corrected pins at a higher sequence.

For each distinct store path length in the verified closure, staging reserves
a slash and enough base32 alias bytes for all objects of that length. The
smallest remaining budget is the maximum prefix length in bytes. For jq the
shortest dependency path has 52 bytes and leaves 50 bytes.

## Artifacts

`stage DEST SEQUENCE ISSUED EXPIRES ROW.json...` creates a path-only v1 index.
Both commands read exactly 32 raw Ed25519
seed bytes from standard input. Use a fresh destination under a private,
single-writer parent directory. The tool prepares a sibling temporary tree,
checks it at the issue time and renames it into place. Input order, filenames
and the host clock have no effect on artifact bytes.

```text
DEST/
  public.key                 raw 32-byte verification key
  catalog/
    manifest.json            mise-pkg-index-v1 or mise-pkg-index-v2
    manifest.sig             raw 64-byte Ed25519 signature over manifest.json
    shards/<sha256>          one per tool and system
    snapshot.json            mise-pkg-snapshot-v1
    snapshot.sig             raw 64-byte Ed25519 signature over snapshot.json
```

Only the contents of `catalog/` belong in a distribution tree. Pin the key
independently through a trusted channel. Both signatures cover exact file
bytes. The snapshot signs a positive sequence, issue and expiry times in Unix
seconds and the full lowercase SHA-256 digest of the manifest. Each manifest
and shard is limited to 16 MiB to match the lookup client.

## Freshness and rollback

Run `verify CATALOG PUBLIC.key NOW CHECKPOINT` against a private, stable copy.
Supply trusted current Unix time. Verification requires `issued <= NOW < expires`,
checks both signatures and every shard, and prints
`sequence:sha256-of-snapshot-json` on success. The existing `mise-pkg lookup`
checks the manifest and selected shard only. Run verification before activation.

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
