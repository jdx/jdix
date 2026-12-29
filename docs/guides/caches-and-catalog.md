---
title: Caches and catalog
description: Configure a signed binary cache and learn how mise resolves package versions with the optional catalog.
---

# Caches and catalog

A **binary cache** answers “Can I download this exact package instead of building it?” A **catalog** answers “Which store path corresponds to this tool and version?” You can use jdix with the default binary cache without configuring either service.

## Binary caches (substituters)

By default, `jdix` substitutes from `https://cache.nixos.org` using the official NixOS public key (`cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=`).

To use a team cache, get its URL and public key from the operator. Replace both placeholders below. A trusted key can authenticate objects from **any** configured cache. Add it only if you trust the signer. For project-supplied settings, see [cache approvals](/architecture/security#caches-of-a-project).

::: tabs
== jdix.toml / config.toml
```toml
extra-substituters = ["https://my-team.cachix.org"]
extra-trusted-public-keys = [
  "my-team.cachix.org-1:BASE64_PUBLIC_KEY_HERE=",
]
```
== nix.conf
```ini
extra-substituters = https://my-team.cachix.org
extra-trusted-public-keys = my-team.cachix.org-1:BASE64_PUBLIC_KEY_HERE=
```
:::

*(Canonical keys use `kebab-case`, matching `nix.conf`; `snake_case` aliases are also accepted.)*

### Local `file://` caches & disabling substitution

Binary caches can be `https://` URLs or local `file://` directories (for example an air-gapped mirror exported with `nix copy --to file:///mnt/cache`):

```toml
# ~/.config/jdix/config.toml
extra-substituters = ["file:///mnt/nix-cache"]
extra-trusted-public-keys = [
  "local-mirror-1:BASE64_PUBLIC_KEY_HERE=",
]
```

To replace `cache.nixos.org` completely (for example in a restricted corporate network), set `substituters` and `trusted-public-keys` in global `config.toml` or via `JDIX_SUBSTITUTERS` / `JDIX_TRUSTED_PUBLIC_KEYS`. Note that `extra-substituters` in the same file still apply alongside `substituters = []`, so remove them as well when disabling substitution in `config.toml`. Setting `JDIX_SUBSTITUTERS=""` clears caches from lower-precedence layers so every derivation builds locally.

To inspect which caches, keys, and config files are active — and why — run:

```sh
jdix config explain substituters
jdix config explain trusted-public-keys
```

### Verification guarantees

Every substituted object passes four checks before entering the store:

1. **Keyed Ed25519 signature:** The `.narinfo` signature must verify against one of your trusted public keys.
2. **Exact path binding:** The signed `StorePath` and `References` must match the requested derivation output.
<<<<<<< HEAD
3. **Signed contents:** The unpacked archive must match the signed `NarHash` and `NarSize`. The compressed download is not compared with `FileHash` and `FileSize`, which nobody signs, and which some caches leave out or state wrongly. It is limited in size instead.
=======
3. **Signed contents:** The unpacked archive must match the signed `NarHash` and `NarSize`. The compressed download is not compared with `FileHash` and `FileSize`, which nobody signs and which some caches state wrongly. It is limited in size instead.
>>>>>>> origin/main
4. **Atomic publication:** Objects extract into a private staging directory, verify, sync, and publish atomically. Any mismatch fails closed and leaves nothing behind.

`jdix` 1.10.0 and earlier need `FileHash` and `FileSize`, and stop with `missing narinfo field` if a cache such as `cache.numtide.com` leaves them out. They can't use such a package offline either, after a newer `jdix` installed it. Their `jdix store gc` still works, as it doesn't read this metadata.

### Trusting `flake.nix` `nixConfig`

Flakes can suggest custom `extra-substituters` and `extra-trusted-public-keys` in `nixConfig`. `jdix` **never** trusts them silently:

- On a terminal, `jdix` shows the exact URLs and public keys, asks once, and records a `nix-config` grant for them. `jdix trust` alone doesn't cover them.
- Everywhere else, it goes on without them and prints a warning with the command that allows them for the project. A job with neither a home directory nor `JDIX_TRUST_DIR` has no place for such a grant and fails instead, unless your own configuration has the caches and keys.
- A flake from the internet, such as `github:owner/repo`, can't get a grant, so `jdix` doesn't ask and prints no command for one. Allow the caches and keys in your own configuration, or clone the flake.
- In CI, set `JDIX_EXTRA_SUBSTITUTERS` and `JDIX_EXTRA_TRUSTED_PUBLIC_KEYS` in the job instead ([example](./ci-and-offline.md#caches-in-ci)).
- Caches and keys that your own configuration has already need none of this.
- The commands under `jdix nix` work like Nix: they also know `--accept-flake-config`, which takes whatever the flake asks for.

## The signed catalog (`nix.jdx.dev`)

Evaluating all of nixpkgs just to install a single CLI tool like `jq`, `ripgrep`, or `fd` adds unnecessary latency. `jdix` and `mise` support an optional hosted catalog at `https://nix.jdx.dev` that maps `(tool, version, system)` directly to verified nixpkgs store paths and closures.

### Bucketed, content-addressed trust chain

The catalog is designed to scale to 100,000+ packages while keeping warm refreshes tiny (~18 KiB) and cryptographically provable:

```text
stable.json ─► snapshots/<sha>/snapshot.{json,sig}   Single Ed25519-signed snapshot
               roots/<sha>                           256 bucket digests (~17 KiB)
               buckets/<sha>                         Sorted {tool, system, sha256} entries
               shards/<sha>                          Pinned tool resolutions & installer metadata
```

- **One signed root:** Every client pins the publisher's Ed25519 public key and a monotonic rollback floor (`sequence` + snapshot digest). Older or tampered snapshots are rejected.
- **Provable absence:** Each tool hashes to a deterministic bucket (`sha256(tool)[0]`). A tool missing from its verified bucket is provably absent, triggering native nixpkgs fallback rather than silent failure.
- **Cache-friendly:** Unchanged buckets keep their content hash across daily renewals, so clients only download what changed.
- **Optional by design:** If an entry is missing or `nix.jdx.dev` is unreachable (timeout, DNS, HTTP 5xx), `mise` falls back to pinned nixpkgs evaluation automatically. Invalid signatures or damaged metadata always fail closed.

### Automated discovery & verification

Catalog updates are proposed automatically via GitHub Actions, verified natively on Buildkite across Linux and Apple Silicon in temporary prefixes (without executing third-party package code), and signed only from green `main` in an isolated release environment.
