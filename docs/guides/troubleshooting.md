---
title: Troubleshooting
description: Diagnose and fix common jdix errors — long $HOME prefixes, Bubblewrap/AppArmor sandboxes, /dev/net/tun, untracked flake.lock, GPU drivers, Go proxies, and receipts.
---

# Troubleshooting

Run `jdix doctor` first. It reports the sandbox, store root, path budget, caches and `nix` symlink. Use `jdix doctor --json` in scripts.

| Where it fails | What to check |
| --- | --- |
| Reading the project | [Git tracking](#git-ignores-flake-lock-or-a-new-file) and `jdix ls` |
| Downloading dependencies | [Cache approvals](/architecture/security#caches-of-a-project) and [private Go modules](/architecture/security#go-modules) |
| Starting a local build | [Sandbox support](/installation#platform-requirements) and `jdix build -L` for builder logs |
| Installing the result | [Path length](#long-home-relocation-prefix-errors) and [binary formats](/reference/relocation) |
| Loading a shell | `jdix trust --show` and [environment filtering](/guides/dev-shells#how-shellhook-and-code-bearing-env-vars-work) |

Repeat the failing command with `-v` or `-vv` to see evaluation and cache decisions.

## Long `$HOME` / relocation prefix errors

**Symptom:** An error reporting that the relocation prefix is too long or that an ELF binary references a truncated package name.

**Why:** Rootless mode rewrites `/nix/store/<32>-<name>` paths in place using an alias prefix of your store root plus 5 bytes (hard limit ~45 bytes). Keeping the alias prefix at **41 bytes or less** (40 above 32 packages, 39 above 1,024) preserves full package names, and keeping it at **34 bytes or less** (store root ≤ 29 bytes, with no name/digest-prefix collision) also preserves prebuilt Fontconfig caches.

Choose a shorter, persistent directory that only your user controls. Set `JDIX_ROOT` to its absolute path or set `root` in `~/.config/jdix/config.toml`. Run `jdix doctor` again to confirm the new path budget. If that still leaves too little room, [review the dedicated store option](/guides/system-store).

See [Binary relocation](/reference/relocation#prefix-length-names-shared-strings) for exact byte budgets.

## `store reference in an unsupported binary format`

**Symptom:** Installation stops in rootless mode because a file embeds a `/nix/store/...` path inside an unsupported format (e.g. a checksummed ZIP/JAR, signed kernel module, or unsupported binary layout).

**Fix:** `jdix` refuses rather than corrupting checksummed files. Opt into the single-user `/nix/store` to run the closure verbatim with no relocation:

```sh
jdix store setup
```

## Linux Bubblewrap, AppArmor & container errors

**Symptom:** Local builds fail to start with a Bubblewrap or user-namespace error.

- **Missing `bwrap`:** Install `bubblewrap` from your distro package manager (`apt-get install -y bubblewrap`, `dnf install -y bubblewrap`, `pacman -S bubblewrap`). On NixOS, add `pkgs.bubblewrap` to `environment.systemPackages` and rebuild. `jdix` never takes a `bwrap` from `PATH`, so `nix shell nixpkgs#bubblewrap` doesn't help.
- **Ubuntu 24.04+ AppArmor:** When `kernel.apparmor_restrict_unprivileged_userns=1` blocks unprivileged user namespaces, install/enable Ubuntu's `bwrap` AppArmor profile.
- **Docker / Podman:** Prefer `--no-build` when all outputs are available from binary caches (no sandbox or container privilege changes needed), or rootless Podman / a targeted AppArmor profile where supported. If you must run local builds inside Docker, unprivileged user namespaces and unmasked `/proc` require relaxing the outer container's confinement:
  ```sh
  docker run --security-opt seccomp=unconfined \
    --security-opt apparmor=unconfined \
    --security-opt systempaths=unconfined ...
  ```
  ::: warning Outer container vs. inner sandbox boundary
  These flags disable Docker's default seccomp filter and AppArmor confinement and unmask system paths for **every process in the container**, not just `jdix` builders. Bubblewrap isolates only `jdix`'s build subprocesses and cannot restore outer container protections for other processes. Prefer cache-only (`--no-build`) runs or a narrower AppArmor profile where feasible, and recreate any temporarily relaxed container with its normal security options afterward.
  :::

## Missing `/dev/net/tun` or `ip` in Linux containers

**Symptom:** A build stops before starting, naming derivations that require network access (commonly npm, pnpm, Yarn Berry, or Composer fixed-output fetchers) and reporting missing `/dev/net/tun` or `ip`.

**Fix:** Install `iproute2` (`iproute` on Fedora; plus `util-linux-misc mount` on Alpine) and pass `--device /dev/net/tun` to Docker/Podman, or supply the output from a binary cache. See [Packages that download with their own builder](/guides/ci-and-offline#packages-that-download-with-their-own-builder).

## Git ignores `flake.lock` or a new file

**Symptom:** Evaluation fails claiming a file in your repository does not exist, or `jdix lock` warns that Git does not track `flake.lock`.

**Why:** Matching upstream Nix, Git-backed flakes only see **Git-tracked** files.

**Fix:** Stage the file with `git add` (or `git add -N <file>` for intent-to-add), or pass `path:.` to include untracked files temporarily:

```sh
git add flake.lock
# or evaluate including untracked files:
jdix build path:.
```

## Graphical programs fail with `eglInitialize failed` or `ERROR_INCOMPATIBLE_DRIVER`

**Symptom:** OpenGL or Vulkan applications from nixpkgs fail to initialize on non-NixOS Linux.

**Fix:** Pass `--gpu` (or set `gpu = true` in `~/.config/jdix/config.toml`) to supply Mesa from the flake's locked nixpkgs:

```sh
jdix run --gpu nixpkgs#alacritty
```

`jdix` never builds Mesa for `--gpu`. If none of your binary caches has the Mesa of that nixpkgs, use another revision. For a program of your own project, run `jdix update nixpkgs`. For one named directly, put the revision in the reference: `github:NixOS/nixpkgs/<revision>#alacritty`. To run it without Mesa, leave out `--gpu`. If your settings turn it on, set `JDIX_GPU=false` too.

See [OpenGL and Vulkan programs on Linux](/guides/flakes#opengl-and-vulkan-programs-on-linux) for NVIDIA and environment-variable caveats.

## HTTPS fails on macOS with `unable to get local issuer certificate`

**Symptom:** Git, curl, Python or another program from nixpkgs refuses an HTTPS server that Safari accepts.

**Why:** These programs read a certificate file, not the keychain. jdix gives them the one of macOS, which lacks your company's authority and some newer public ones.

**Fix:** Set `NIX_SSL_CERT_FILE` to a file with the authorities you need. If `SSL_CERT_FILE` or `SSL_CERT_DIR` is set, jdix doesn't supply the file of macOS. See [HTTPS certificates on macOS](/guides/dev-shells#https-certificates-on-macos).

## Private Go modules or custom `GOPROXY` blocked

**Symptom:** A build stops before fetching Go modules because `GOPRIVATE`, `GONOPROXY`, or `GOPROXY` keeps a module from `proxy.golang.org`.

**Fix:**
- **Recommended for private modules:** Vendor them (`go mod vendor`, commit `vendor/`, set `vendorHash = null` in `buildGoModule`).
- **If the public proxy may see the module name:** Grant the module pattern or `go.sum` hash printed in the error:
  ```sh
  jdix trust --allow 'go-proxy:module=github.com/acme/*'
  ```

See [Go modules](/architecture/security#go-modules) for full rules including network builders.

## Project caches or environment variables skipped

- **Skipped `nixConfig` caches:** A project's binary caches require explicit approval. Accept the prompt interactively, run the printed `jdix trust --allow nix-config=...` command, or set `JDIX_EXTRA_SUBSTITUTERS` and `JDIX_EXTRA_TRUSTED_PUBLIC_KEYS` in CI.
- **Dropped env vars (`PYTHONPATH`, `LD_LIBRARY_PATH`, etc.):** Data-only commands (`jdix env`, `jdix x`) strip code-bearing and steering variables until you trust the project. Run `jdix trust` in the project directory (or `jdix dev` directly).

## Forcing re-verification (`jdix store forget-receipt`)

`jdix` records signed verification receipts for realized store objects and captured dev shells so warm runs can skip redundant work. If you want to force `jdix` to re-verify a store path, output, or dev shell from scratch on the next run:

```sh
jdix store forget-receipt /nix/store/<hash>-<name>
jdix store forget-receipt devshell:<drv>
jdix store forget-receipt output:<path>
```

To clear cached flake evaluations, delete `$XDG_CACHE_HOME/jdix/evaluations` (always safe to remove).
