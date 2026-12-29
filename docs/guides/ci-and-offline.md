---
title: CI and offline use
description: Run checks in CI, isolate commands, prepare offline builds and manage disk space.
---

# CI and offline use

Choose a runner that supports [local builds](/installation#platform-requirements) if your project needs to compile anything. Use `jdix build --no-build` to prevent local builds. jdix can still download fixed outputs directly by pinned hash.

## Using `jdix` in CI

::: warning Review what the runner can access
By default, setting `CI=true` lets project code run for that job, including a dev shell's `shellHook`. Keep untrusted changes away from credentials, writable shared caches and privileged runners. [Check the exceptions](#trust-in-ci) before choosing a trust policy.
:::

After [installing jdix](/installation) and checking out a trusted flake with its lock file, run the checks it defines for the runner's platform.

```sh
jdix doctor
jdix check
```

A flake without checks produces a warning and can still pass. If the project runs tests inside a development shell instead, invoke the test command directly.

```sh
jdix dev -- cargo test
```

For [mise projects](/guides/mise-integration), use `mise exec --flake -- cargo test` after enabling experimental features and reviewing the project for `mise trust`.

Reuse `~/.jdix` and `~/.cache/jdix` between trusted jobs on the same platform. Keep the absolute paths stable.

### Copying a build into an image

Local builds share the files of their signed dependencies in `~/.jdix/jdixs`. So copy all of `~/.jdix` to the same path, or build with `--self-contained`:

```sh
jdix build --self-contained .#app -o result
```

The directory that `result` leads into, `~/.jdix/<id>`, then has everything that the build uses, and works alone at the same path.

### Trust in CI

With `CI` set, `jdix` trusts the project of a command for that run: its `shellHook` runs and its variables apply. It prints a line that says so and records nothing. This doesn't apply to

- a project that you ignored with `jdix trust --ignore`,
- a checkout that belongs to another account, as in some container jobs, or in the home directory itself: run `jdix trust <DIR>` in the job first, or make the checkout the job's own,
- [`strict-trust`](../architecture/security.md#strict-trust).

In other non-interactive shells, `jdix dev` fails until the project is trusted, and prints the `jdix trust <DIR>` command. `jdix env` and `jdix x` leave out variables that carry code, except those with an earlier `env:<VAR>` grant, name them, and go on. In both, `jdix` never prompts.

### Caches in CI

A yes to the project doesn't cover the binary caches that it asks for, and neither does `CI`. Without a grant, `jdix` goes on without them and prints a warning with the values to allow. Set them in the configuration of the job, so that a pull request can't change them:

```yaml
env:
  JDIX_EXTRA_SUBSTITUTERS: https://my-team.cachix.org
  JDIX_EXTRA_TRUSTED_PUBLIC_KEYS: my-team.cachix.org-1:BASE64_KEY=
```

`jdix` then uses these caches without a question or a warning, and still warns about any other that the project asks for. The keys count for every cache and every project of the job. Both are lists with commas. The commands under `jdix nix` don't read these variables, only `nix.conf` and `NIX_CONFIG`.

### Go modules in CI

Public Go modules need no grant: `jdix` gets them from `proxy.golang.org` and prints a line that says so. If the job sets `GOPRIVATE`, `GONOPROXY` or `GOPROXY`, the build stops before it sends a name if it needs a module that these keep from the public proxy ([details](../architecture/security.md#go-modules)). To let the proxy learn these names anyway, allow the module paths: `jdix trust --allow 'go-proxy:module=github.com/acme/*'`. A remote flake cannot get this grant: clone it and build the clone. A Go fetcher that `jdix` can't replace, such as a `goModules` with its own `installPhase`, is refused with such settings, and no grant changes that.

With [`strict-trust`](../architecture/security.md#strict-trust), a yes covers only the current code, so a job needs a new one after each change to its dev shell. For CI, leave it off, unless that is what you want.

`jdix` asks a question only when stdin and stderr are both terminals, `CI` is unset or `0`/`false`, no AI coding agent runs the command, and `JDIX_PROMPT` (or `MISE_PROMPT`) is not `false`. CI systems such as Buildkite give steps a pseudo-terminal that nobody types into, which is why `CI` alone turns questions off. A command that needs a confirmation it cannot get fails with the exact command to run, such as `jdix store setup --yes`. For caches, [name them beforehand](#caches-in-ci). In CI and for agents, progress is printed as plain lines instead of spinners.

### Proxies

`jdix` itself uses `https_proxy` or `all_proxy`, and passes all proxy variables to builders with [network access](../architecture/security.md#fixed-outputs-with-network-access). Those can't reach the machine that `jdix` runs on. So if the proxy is on `localhost` or another address of that machine, a build that needs such a builder is refused. Use a proxy on another host, or a binary cache that has the output. The dependencies of Yarn 2 and later (`fetchYarnBerryDeps`) are refused with any proxy if their download program would go around it, as that of nixpkgs 25.05 and 25.11 does. If a direct connection is fine, unset the variables for that run.

### Linux containers & Bubblewrap

On Linux, local builds run inside Bubblewrap (`/usr/bin/bwrap`) with unprivileged user namespaces (`--unshare-all --unshare-user`).

- **Standard Linux hosts:** Works out of the box once `bubblewrap` is installed (verify with `jdix doctor`).
- **NixOS:** Add `pkgs.bubblewrap` to `environment.systemPackages`. `jdix` then runs `/run/current-system/sw/bin/bwrap`, if only root can change it and nothing is at `/usr/bin/bwrap`. A dangling link there counts too, so remove it. A `bwrap` from `nix shell` or your own profile is not used.
- **Ubuntu 24.04+ AppArmor:** If `kernel.apparmor_restrict_unprivileged_userns=1` blocks `bwrap`, install or enable Ubuntu's standard `bwrap` AppArmor profile.
- **Docker / Podman containers:** Enable user namespaces and unmasked `/proc` (`--security-opt seccomp=unconfined --security-opt apparmor=unconfined --security-opt systempaths=unconfined`, or rootless Podman) when local builds are needed — note that relaxing these security options weakens isolation between the container and the host. If all dependencies come from signed binary caches, substitution (`--no-build`) works without user namespaces.
- **Running as root:** As root, usual in containers, every local build also needs `/bin/sh`, `/usr/bin/nsenter`, `/bin/mount` and one more level of user namespaces, to protect the device files in `/dev`. Nearly every image has these programs, and those of BusyBox suffice. The packages are `util-linux` and, on Debian, Ubuntu and Alpine, `mount`. Without them, `jdix` makes its own device files in `/dev/jdix-devices`. That needs the capabilities `MKNOD` and `CHOWN`. Docker gives root both by default, but rootful Podman leaves out `MKNOD`, and there `jdix` refuses the build until you install the packages. The directory stays until the container ends, or on the host if the container uses the host's `/dev`. You can remove it while no `jdix` runs. `jdix doctor` reports whether local builds work.

#### Packages that download with their own builder

Some packages have a dependency download that `jdix` can't do itself. The npm, pnpm, Yarn Berry and Composer dependencies of nixpkgs' builders are the most common ones. If such a download is not in a binary cache, its own builder runs, in the sandbox and [with network access](../architecture/security.md#fixed-outputs-with-network-access). On Linux that needs the device `/dev/net/tun` and the program `ip` from iproute2. Linux hosts and virtual machines have the device, but containers don't by default, and many images lack `ip`. `jdix` then stops before it builds anything, says what is missing, and names the packages that need it. By then it has downloaded the sources of the flake and what the build needs from the binary cache.

Install these packages in the image:

- **Debian / Ubuntu:** `apt-get install -y bubblewrap iproute2`
- **Fedora:** `dnf install -y bubblewrap iproute`
- **Alpine:** `apk add bubblewrap iproute2 util-linux-misc mount`. The `ip`, `nsenter` and `mount` of BusyBox lack options that `jdix` needs.

Then give the container the device:

- **Docker / Podman:** add `--device /dev/net/tun` to the options above:

  ```sh
  docker run --device /dev/net/tun \
    --security-opt seccomp=unconfined \
    --security-opt apparmor=unconfined \
    --security-opt systempaths=unconfined \
    ...
  ```

- **Docker Compose:** `devices: ["/dev/net/tun:/dev/net/tun"]` on the service.
- **CI services:** jobs that run on a virtual machine need nothing. For jobs in a container, set the same options, such as `container.options` in GitHub Actions. Where a service doesn't let you set them, use a virtual machine, or a binary cache that has the packages.
- **Kubernetes:** a pod has no option for a single device. Your cluster needs a device plugin that offers `/dev/net/tun`, and the pod must allow the sandbox as above. Without these, use a binary cache that has the packages.

The device lets a process make network interfaces in a network namespace of its own. It gives no access to the host's network.

`jdix` always fails closed when a sandbox cannot be initialized — it never silently falls back to unsandboxed builds.

## Hermetic execution flags

The build sandbox protects the build step. Programs started by `jdix run`, `jdix x` and `jdix dev`, including shell hooks, normally inherit your access. These commands currently reject `--deny-net`, `--deny-write` and `--deny-all` and exit without launching the program.

If the workload needs isolation, configure a sandboxed runner, container or VM **before the first launch**. Disable its network, limit mounts and remove credentials as needed. `--offline` controls downloads by jdix. The program itself can still use any network access the runner provides.

## Busy servers

Shared CI addresses often hit rate limits. When a source host or binary cache answers with a temporary error (HTTP 408, 429, 500, 502, 503 or 504), `jdix` sends the request up to five times, waiting 1, 2, 4 and 8 seconds, or as long as `Retry-After` asks if that is a minute or less. If several binary caches are configured, it asks each of them once, then repeats the request only to those that gave a temporary error. Failed connections, other errors and failed verification are never retried.

## Offline workflows

Prepare the inputs and packages without launching the workload. For example, in a trusted preparation job, `jdix build .#app` can populate the store for a package named `app` without launching its main program. A dev shell may need additional inputs and a saved environment.

On the [isolated runner](#hermetic-execution-flags), restore the store and cache at the same paths. Keep the checkout at the same canonical path too. If a shell needs setup again, jdix can reuse [finished downloads](/architecture/security#finished-downloads) only from that project directory. Give unrelated projects separate checkout paths or separate `JDIX_ROOT` directories so they cannot reuse each other's downloads.

If you use an extra binary cache, [configure its URL and trusted public key](#caches-in-ci) on the isolated runner too. Restoring files doesn't grant trust to a signer. An object can appear missing when the runner doesn't trust its signing key. The default `cache.nixos.org` key is built in.

Check `jdix trust --show` **on the isolated runner**. The store and cache exclude [trust records](/installation#storage-locations). Review the checkout there and establish any [required approvals](#trust-in-ci) before launching a shell. Without them, a non-interactive `jdix dev` can refuse to run a `shellHook`.

With the runner restrictions in place, choose the command you need.

```sh
jdix --offline build
jdix --offline dev -- cargo test
jdix --offline run .#app -- --version
```

jdix checks receipts, source digests and cached store objects locally. If an input is missing, the error names it. A missing store object may appear only as a hash or a derivation name. Fetch missing dependencies in the preparation job and retry on the isolated runner.

You can also change a project and build it again offline, if everything the new build needs is on this machine. For that, `jdix` keeps the signed metadata (narinfo) of each object that it installs from a binary cache. It uses this only with `--offline`, and checks the signature against your trusted keys every time. If such a file is damaged, `jdix` names it and stops. Refresh the damaged metadata in the preparation job before retrying offline. Downloads that an earlier build of the same project finished are [used again](/architecture/security#finished-downloads). A new one, such as npm packages after a change of the lock file, still needs the network.

## Several commands at once

Only one `jdix` at a time builds in `~/.jdix` or downloads packages into it from a binary cache. Another one that needs to do so waits. The sources of flakes and their inputs are in a separate cache directory, and getting them never waits for another `jdix`.

If the result is already finished, as for an unchanged build or a development shell that you opened before, `jdix` checks it and uses it without waiting. Local builds that `jdix` 1.5 or earlier made still wait, until they are built again after a change.

After a second of waiting, `jdix` says so on stderr, unless you use `--quiet`. On Linux it also says which of your commands it waits for, if it can tell:

```text
waiting for another jdix to finish: jdix build in /home/me/project (process 4242)
```

## Garbage collection & live roots

`jdix` tracks every active prefix, build result, and running shell/app with **shared leases and live roots**, so garbage collection never deletes objects in use by another terminal or background build.

A server that a program or shell leaves running in the background is protected too, if `jdix` can tell that it uses the packages. It can't if the server only has a file of them open. On Linux it also misses a server that starts to use them more than a second after the program or shell has ended, or one that hides what it runs, as `ssh-agent` does. On macOS it misses a program of Apple, such as `/bin/sh`, that has the packages only in its environment. To be safe, keep the packages with a `result` link or a profile.

**Automatic garbage collection** is enabled by default across both standalone `jdix` and `mise`:

- **Throttled & non-blocking:** Routine collection checks at most once every 24 hours (`gc-interval-hours`) and skips silently if another process is using the store. Only if the collection of old local builds is more than a day overdue, a build waits up to 10 seconds for its turn when it is done. Low-space collection triggered when free space drops below `min-free` bypasses `gc-interval-hours`.
- **Grace period (LRU):** Keeps unrooted outputs for 7 days since last use (`gc-grace-days`) so recently reused `jdix run`, `jdix x`, and `jdix dev` closures stay warm.
- **Disk-space thresholds:** Honors `min-free` and `max-free` (from `config.toml` or `nix.conf`), evicting oldest unrooted outputs when free space drops below `min-free`.
- **Local builds:** Keeps the signed objects that a local build used as long as the build's directory in `local` exists, so that the next edit needs no download. An earlier jdix (1.5 or older) that uses the same directory doesn't know about them and may remove them. They are then downloaded again. Every build after an edit adds such a directory, with its own sources, downloads and outputs. See [old local builds](#old-local-builds) for when they go.
- **Shared files:** Deletes a signed dependency in `~/.jdix/jdixs` once no remaining build or development shell uses it. If the list of what one uses (`shared.json`) can't be read, it deletes nothing there and `jdix store gc` says why.
- **Development shells of `jdix` 1.7 or older on macOS:** Each has its own copy of all its packages. A newer version goes on using it until the shell changes. The space comes back with the next `jdix store gc` once no terminal has the shell open, or with the automatic collection after 7 unused days. A copy that a profile keeps stays.
- **Opt-out:** For all of this, set `auto-gc = false` in `$XDG_CONFIG_HOME/jdix/config.toml` or export `JDIX_AUTO_GC=false`.

You can also run collection manually at any time:

```sh
# Delete the outputs that no link or running program uses, without the grace period
jdix store gc

# Preview what would be removed without deleting anything
jdix store gc --dry-run

# Inspect store paths, NAR hashes, references, and closure sizes
jdix store info .#default
```

If other commands are building, `jdix store gc` waits up to a minute for its turn before it looks for old local builds, and up to another minute before it deletes them. After that it leaves them alone. A dry run does not wait.

`jdix store gc` leaves the signed objects as downloaded (`runtime/store`) alone. The automatic collection removes them once no output, development shell or local build needs them.

### Old local builds

`jdix` keeps the directory of each local build in `local`, so that it can open the build again without building it, and take its finished downloads for the next one. Programs don't need it. After it is deleted, going back to that build means building it again, and perhaps downloading.

The same goes for a development shell with inputs that no cache has. They are built in such a directory, too, a new one after each change of the shell. An open shell works without it. A closed one opens without it, also offline, as long as its packages are there: `jdix store gc` can delete those at once, the automatic collection after 7 unused days or when space is low. Then `jdix` sets the shell up again. It takes the finished downloads from that directory, so for a shell of a project on this machine this also works offline if everything else is there. If the setup fails or is stopped, the downloads stay for the next try. A shell of a remote flake has to download them again.

| | `jdix store gc` | Automatic collection |
| --- | --- | --- |
| A build whose output a `result` link, a profile, a running program or an open shell uses | stays | stays |
| The last build of each output and each development shell of a project | stays | goes after 7 unused days (`gc-grace-days`) |
| Older builds | go at once | go after 7 unused days |
| Builds of remote flakes | go after 7 unused days | go after 7 unused days |
| Builds of `jdix` 1.5 or older that no newer version has used | stay | go after 7 unused days, counted from when a newer version first saw them |
| What evaluation built to read it ([import from derivation](/architecture/security#builds-during-evaluation)), unless a command uses it now | stays | goes after 7 unused days, and is built again if it is needed. The shared copy of a large locked input goes with the last such build that used it |

- The last build is the one used last, not the one made last. After you go back to an older commit and build it or open its development shell, `jdix store gc` keeps that one and deletes the one made later.
- A build that failed, or a shell whose setup failed, doesn't replace one that works. For a shell of `jdix` 1.6.0, that holds only once a newer version has opened it. Until then, `jdix store gc` can delete it after a newer one failed, and its inputs may have to be built again.
- In two rare cases `jdix store gc` can take the wrong build for the last one: the clock was behind when the newest one was made or used, or `jdix` 1.5 or older was the last to use it. At worst, that build has to be built again.
- `jdix store gc` keeps the development shell used last. If the last used shell was made for another checkout, the next change can need a download again.
- When free space drops below `min-free`, the automatic collection doesn't wait: it deletes shared inputs that no build uses, then the oldest builds first, and the last one of each output only after all others. Builds of `jdix` 1.5 or older count as last ones. `min-free` is about the file system of the root directory: if `local` is on another one, deleting its builds frees nothing there, so they go after 7 unused days as usual.
- Builds of `jdix` 1.5 or older don't say which project they are for, so `jdix store gc` can't tell which one is the last. It keeps them and says how many there are and how much space they take. With `auto-gc = false` nothing deletes them: remove their directories in `local` yourself while no `jdix` runs, if you need the space.
- To keep a build, keep a link to it: `jdix build -o my-build`.
- `jdix store gc --dry-run` says how many builds would go and how much space that frees. Add `-v` to list them.
- `jdix` deletes a directory in `local` only if it has the private state directory that every version of `jdix` makes in it. It never changes any other directory there, or one that it can't read. `jdix store gc` says how many there are and how much space they take.
- Nothing is deleted while another `jdix` builds, or if a record that says what is needed can't be read. `jdix store gc` tells you so. For a record that can't be read, the automatic collection does, too, and names the file.
- The first automatic collection, and one after a break of a week or more, only looks. The next one deletes.

When used through `mise`, automatic GC, `mise prune`, and `mise nix store gc` work on mise's own store and preserve active tool installs, `[packages]` library groups, and live flake roots.
