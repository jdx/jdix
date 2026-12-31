---
title: Packages, apps and checks
description: Choose a flake output, run an app, build packages, run checks and update locked inputs.
---

# Packages, apps and checks

Start with `jdix ls` in a checkout to see what the flake offers on your system. The table uses [your first flake](/guides/first-flake). Later examples assume additional outputs such as `server` and `formatter`. Substitute names from your own project.

| Goal | Command | Where jdix looks |
| --- | --- | --- |
| Get the files | `jdix build .#hello` | [Packages](#building-packages) |
| Launch the program | `jdix run .#greet` | [Apps, then packages](#executing-tools-running-flake-apps) |
| Run your own command | `jdix x -- hello --version` | [Default dev shell](/guides/dev-shells) |
| Test a flake that defines checks | `jdix check` | [Checks](#running-checks) |

Use a project you trust. [Typing a command](/architecture/security#what-counts-as-typed) can record approval for future runs, even if you're only building a package.

## Building packages

Build the default package (`packages.<system>.default`, falling back to `defaultPackage.<system>`):

```sh
jdix build
```

Unlike upstream `nix build`, `jdix build` prints realized output paths and **does not** create a `./result` symlink in your checkout by default. Pass `-o` / `--out-link` when you want a symlink:

```sh
jdix build .#server -o ./result
jdix build .#zlib^dev
jdix build .#openssl^out,dev
jdix build '.#pkg^*'
```

Use `--dry-run` to inspect the plan. Evaluation itself can [require a build](/architecture/security#builds-during-evaluation). Use `--no-build` to refuse local builds. Direct downloads of fixed outputs pinned by hash are still possible. To build and capture the paths in a script, use `--json`.

When invoked with `--json`, `jdix` emits:

```json
[{"drvPath":"/nix/store/...-app.drv","outputs":{"out":"/nix/store/...-app"}}]
```

Build every package of the flake for your system with `--all`:

```sh
jdix build --all
jdix build --all -k          # continue after a failure
jdix build --all --dry-run
```

This builds `packages.<system>`, not `legacyPackages`. A package that nixpkgs marks as broken or unsupported on your system is skipped with a warning. Any other package that does not evaluate or build is a failure. `--all` cannot be combined with `-o`.

With `--json`, each entry also has the package's `name` and a `status`: `built`, `planned` (with `--dry-run`) or `skipped`. A skipped package has a `reason`, `broken` or `unsupported`, and no `outputs`:

```json
[{"drvPath":"/nix/store/...-app.drv","name":"app","outputs":{"out":"/home/you/.jdix/..."},"status":"built"},{"name":"old","reason":"broken","status":"skipped"}]
```

Evaluation is pure, so `builtins.getEnv` reads every variable as empty. Pass `--impure` to let it read your environment, for example to use an unfree package from nixpkgs:

```sh
NIXPKGS_ALLOW_UNFREE=1 jdix build --impure nixpkgs#vscode
```

`build`, `check`, `x`, `run`, `dev`, `env`, `eval`, `ls` and `store info` accept `--impure`. Such an evaluation is never saved.

*(Need upstream `nix build` behavior including automatic `./result` symlinks? Use `jdix nix build` or the `nix` symlink.)*

## Running checks

Build everything in `checks.<system>`, or only the checks you name:

```sh
jdix check
jdix check clippy fmt
jdix check --flake github:OWNER/REPO
```

`jdix check` continues after a failure, so one CI run reports every broken check, and exits 1 if any failed:

```text
failed clippy
passed fmt
passed tests
```

Errors, the output of a failed build and a summary such as `1 of 3 checks failed: clippy` go to stderr. Other options:

- `--fail-fast` stops at the first failure and reports the rest as `skipped`.
- `--dry-run` evaluates the checks and shows what would be built, without building. This is what `nix flake check --no-build` does.
- `--no-build` fails if a check requires a local build. The same download rules apply as for `jdix build`.
- `--json` prints one object:

```json
{"checks":[{"drvPath":"/nix/store/...-clippy.drv","error":"builder failed with exit status: 101","name":"clippy","status":"failed"}],"system":"x86_64-linux"}
```

`status` is `passed`, `failed`, `skipped` or `planned` (with `--dry-run`). `drvPath` is missing if a check did not evaluate or was skipped.

Unlike `nix flake check`, `jdix check` looks only at `checks`. It does not evaluate packages, dev shells or NixOS configurations. To also build the packages, run `jdix build --all`. A flake without checks for your system is a warning, not a failure.

## Executing tools & running flake apps

Run a command with a flake dev shell or ad-hoc packages on `PATH` using `jdix x` (alias `exec`):

```sh
jdix x nixpkgs#ripgrep nixpkgs#fd -- rg TODO src/
jdix x .#ci -- cargo clippy
```

`jdix x` and `jdix run` refuse a program that a named package only links to outside jdix's store, such as in `/var/lib/cups`.

Run a flake app (`apps.<system>.default`, falling back to the matching package's `mainProgram`) or a named app directly with `jdix run`:

```sh
jdix run -- --help
jdix run .#formatter -- --check .
jdix run nixpkgs#jq -- '.version' package.json
```

Everything after `--` is forwarded verbatim to the command or application.

A package without `mainProgram` runs the program in `bin` that has the package's name. If there is none, such as in a library, `jdix run` says `the package has no program to run` and which file it expected. To start another program of the package, name it: `jdix x nixpkgs#ripgrep -- rg TODO`.

## OpenGL and Vulkan programs on Linux

Outside NixOS, graphical programs from nixpkgs find no GPU driver, even if your system has one. They fail with messages such as `eglInitialize failed`, `couldn't find RGB GLX visual or fbconfig` or `ERROR_INCOMPATIBLE_DRIVER`. Add `--gpu` to give them Mesa:

```sh
jdix run --gpu nixpkgs#alacritty
jdix x --gpu nixpkgs#vulkan-tools -- vulkaninfo --summary
jdix dev --gpu
```

`jdix` takes Mesa from the same nixpkgs as the program: the flake's locked `nixpkgs` input, or the flake itself for `nixpkgs#...`. The first use downloads about 250 MB from your binary caches. Mesa is never built locally. If it cannot be had, the program does not start.

If your flake's nixpkgs input has another name, let `nixpkgs` follow it. The `outputs` function must accept the new input, by name or with `...`. Then run `jdix lock`.

```nix
inputs.nixpkgs.follows = "nixpkgs-unstable";
```

To turn it on for every `run`, `x` and `dev`, use your own configuration. A project's `jdix.toml` cannot set it.

```sh
jdix config set gpu true --global
```

- **NVIDIA:** Mesa supports AMD and Intel GPUs, and NVIDIA GPUs with the open `nouveau` driver. It does not support NVIDIA's own driver. `jdix` warns when that driver is loaded, and programs use another GPU or render in software.
- **Programs started by the command** inherit the settings, including your system's own programs in a `jdix dev --gpu` shell. They fall back to your system's drivers if they cannot load this Mesa. The exception is OpenGL through GLX on a system with an older glibc than nixpkgs and no `libGLX_indirect.so.0`, where it can fail.
- **Variables you or the dev shell already set**, such as `GBM_BACKENDS_PATH`, stay as they are, with a warning.
- **Not covered:** video decoding (VA-API and VDPAU), OpenCL and CUDA.

`jdix env`, `mise` activation and the `nix` shim never change these variables. On NixOS, or with drivers in `/run/opengl-driver`, `--gpu` does nothing.

## Inspecting and managing `flake.lock`

`jdix build`, `run`, `x` and `dev` leave `flake.lock` alone. Choose a command based on whether you want to change the file.

| Read the current state | Command |
| --- | --- |
| Show resolved inputs and revisions | `jdix info --json` |
| List outputs for all systems | `jdix ls --all-systems --json` |
| Read an attribute | `jdix eval .#packages.x86_64-linux.default.version --raw` |
| Download a source to the local store | `jdix prefetch github:NixOS/nixpkgs/nixos-25.05` |

To try a different revision for one build, override the input on that command.

```sh
jdix build --override-input nixpkgs github:NixOS/nixpkgs/nixos-unstable
```

To **write** `flake.lock`, choose one of these operations and review the diff before committing.

| Change | Command |
| --- | --- |
| Create the file or fill in missing inputs | `jdix lock` |
| Refresh only nixpkgs | `jdix update nixpkgs` |
| Refresh all inputs | `jdix update` |
| Keep the override until the next update of that input | `jdix lock --override-input nixpkgs github:NixOS/nixpkgs/nixos-unstable` |

### Inputs locked to another source

`jdix lock --override-input` and Nix write an override only to the `locked` part of an input in `flake.lock`. The input is then no longer what `flake.nix` declares, and every command that evaluates the flake says so:

```text
warning: input 'dep' of 'git+file:///work' is locked to 'github:other/dep/<rev>', but declared as 'github:owner/dep'
```

If you didn't expect that, look at who changed `flake.lock`. `jdix update dep` goes back to the declared source. You also see the warning for a flake from the internet, for the inputs of inputs, and in a project that you trust. Every such input gets a line. `--quiet` hides them like all warnings. `jdix mcp` puts them beside the output in the answer of a tool.

### Inputs with a pin of their own

An input can say in its `flake.nix` that an input of its dependency follows another one, for example `inputs.overlay.inputs.nixpkgs.follows = "nixpkgs"`. After an override of that dependency by `jdix lock` or Nix, `flake.lock` can pin a separate nixpkgs there instead. Like Nix, `jdix` uses what `flake.lock` has, and it says so:

```text
warning: input 'dep/overlay/nixpkgs' of 'git+file:///work' is locked to 'github:NixOS/nixpkgs/<rev>', but the flake.nix of 'dep' has it follow 'dep/nixpkgs'. To update 'dep' and lock its inputs as declared, run: jdix update dep
```

The dependency may then use an older nixpkgs than the author of `dep` intended. No command that only reads the flake changes `flake.lock`. `jdix` accepts such a pin only if it is complete, with a hash, and is for the source that the dependency itself declares. If your own `flake.nix` has the `follows`, a lock that differs from it is still an error. An evaluation with such a pin is not saved, so it runs again each time.

## Git source selection & fidelity

`jdix` follows upstream Nix's Git snapshot rules so evaluation matches `nix` byte-for-byte:

- **Git repositories:** Includes tracked files (with their current working-tree contents) and ignores untracked files. When a flake needs a file that Git does not track, the error names it and gives the `git add` command.
- **Dirty metadata:** Clean checkouts receive exact `self.rev`, `self.shortRev`, `self.lastModified`, and `self.revCount`; modified checkouts receive dirty metadata matching Nix.
- **Converted files:** a checkout stays clean if Git itself changed the files, for example to CRLF line endings by `.gitattributes` or by `core.autocrlf` in your Git configuration, or by expanding `$Id$`. `jdix` never runs a Git filter such as Git LFS. As in Nix, a filtered file counts as unchanged while its size and times are the ones in the Git index. Otherwise `jdix` compares it as it is, so what a filter changed makes the checkout dirty. If `jdix` needs your Git configuration for this and its syntax is invalid, evaluation stops and the error names the file and line. A configuration or attribute file that can't be read doesn't count, as in Git, and `jdix` warns if that can matter. As in Nix, `GIT_CONFIG_*` variables don't count here. `jdix lock` uses the same check for a `git+file:` input without a `ref` or `rev`. There it always writes the hash of the committed files, as Nix does for an input with a `ref`, while without one Nix writes the hash of the converted files, which `jdix` refuses as a mismatch until you run `jdix update`.
- **Subdirectory flakes:** `jdix build ./dev` reads `dev/flake.nix` and `dev/flake.lock` while allowing access to tracked files in the repository.
- **Locking from a subdirectory:** like `jdix build`, `jdix lock` and `jdix update` search for `flake.nix` in the directories above, up to the top of the Git repository. They write `flake.lock` beside the `flake.nix` they find and print its path.
- **Untracked locks:** in a Git repository, evaluation and Nix ignore a `flake.lock` that Git does not track. `jdix lock` and `jdix update` warn about one and print a `git add` command that you can copy. It works in any directory, and also if `.gitignore` names the file. `jdix nix flake lock` and `jdix nix flake update` add the file to the Git index without its contents, like `git add --intent-to-add`, as Nix does. They warn only about an ignored file.
- **Selecting a subdirectory with `dir`:** `path:/src?dir=dev`, `git+file:///src?dir=dev` and `.?dir=dev` read the flake in `dev`, and `jdix lock` writes `dev/flake.lock`. A missing `dev/flake.nix` is an error.
- **Parameters:** `jdix` never silently ignores a parameter of a flake reference. It uses it, sends it to the server of a download, or refuses it by name. A `narHash` is always checked, also for local flakes, before anything is evaluated or written. A parameter may be given only once, except in the URL of a tarball or file input, where the first one counts. Two different values of `narHash` or `rev` are refused there too. In such a URL, `narHash`, `rev`, `revCount`, `lastModified` and `dir` go to the lock as attributes, as in Nix, and the others are sorted and encoded as in Nix. The path is encoded as in Nix too, so `x.tar%2Egz` is locked as `x.tar.gz`. `jdix lock` warns about the parameters that Nix ignores, such as a repeated one. If the server names an immutable link with another commit than the declared `rev`, `jdix lock` stops, as Nix does. If the `rev` is not a full commit, `jdix lock` also warns, and evaluation fails only if it needs that input.
- **Explicit `path:` references:** `jdix build path:.` includes untracked files and omits Git metadata.
- **Submodules:** For flake inputs, handled identically to upstream Nix, including `?submodules=1`, replaced checkouts, and missing submodules. A local checkout that is opened with `?submodules=1`, or whose flake sets `inputs.self.submodules = true`, is refused, because `jdix` does not collect its submodule files yet.

## Supported flake inputs

`jdix` evaluates arbitrary lock graphs with `follows` overrides, flake-less inputs (`flake = false`), and locked sources including:

- `github:` (branches, tags, commits, and archive tarballs)
- `git+https://`, `git+ssh://`, and `git+file://` (including shallow pins and pinned commits via `builtins.fetchGit`)
- `tarball` URLs, NixOS channels and FlakeHub releases (see [Channels and other moving tarballs](#channels-and-other-moving-tarballs))
- `path:` and local relative inputs (see [Local inputs](#local-inputs))
- Evaluation-time fetches (`builtins.fetchTarball`, `builtins.fetchTree`, `builtins.fetchGit`).
- Import from derivation (IFD): what evaluation reads is [built first](../architecture/security.md#builds-during-evaluation), as in Nix. Such an evaluation is not saved, so it runs again each time, but it uses its builds again as long as the project's files are the same and the [automatic collection](ci-and-offline.md#old-local-builds) hasn't deleted them. Commands that only look at a project, such as `jdix eval` and `jdix ls`, start builders with network access only [once you trust it](../architecture/security.md#builds-during-evaluation). `jdix eval --expr` and `--file` can't build yet
- `builtins.getFlake "github:OWNER/REPO/REV"` with a full commit, optionally with `dir=` and `narHash=`. A flake that has inputs needs a `flake.lock` that pins them to GitHub commits, or to HTTPS tarballs and files that are also supported as inputs of your own flake. Other references are refused
- `builtins.getFlake "https://HOST/PATH.tar.gz?narHash=sha256-..."`, optionally with `dir=`, under the same rules. The server may report a commit and a time for the tarball that `jdix` does not see, so a flake that reads its own `rev`, `shortRev`, `revCount`, `lastModified` or `lastModifiedDate` is refused, as is one whose result depends on whether the first three exist
- `builtins.getFlake "path:/nix/store/...-source?narHash=sha256-..."`, optionally with `dir=`, under the same rules for inputs. The path must be the root of your flake's source, of one of its locked inputs or of a tree fetched during the same evaluation, and the hash must be the hash of that tree. This lets a flake in a subdirectory load the flake at the root of the same source with `"path:${self.sourceInfo}?narHash=${self.narHash}"`, after `builtins.unsafeDiscardStringContext`. As in Nix, the loaded flake has no `rev`, `lastModified` or `narHash`. Any other local path is refused, and so is a wrong hash, which Nix ignores

Large archives of locked inputs are downloaded and unpacked in the [cache directory](../cli/configuration.md#cache-dir), not in memory, also while `jdix` locks them. An archive is unpacked while it downloads, and at most 64 MiB of it wait in memory for that. One downloaded archive may unpack to 3 GiB on 64-bit systems, and all inputs of a project together to 6 GiB, of which at most 4 GiB may be in memory. In the worst case, `jdix` needs up to 12 GiB of temporary disk space there, besides the inputs that stay in the cache. Git inputs, `jdix prefetch` and a flake that you name directly by a remote reference still need the memory for their whole contents. If the disk is full, `jdix` stops with an error that names the directory, and frees what it used. If it is already clear by then that an input has more than 1 GiB unpacked, and evaluation does not need it, `jdix` leaves it out with a warning instead. A copy of an input with a filter, or of only a part of it, may have 1 GiB.

The files of your project, without what Git doesn't track, may have 1 GiB. `jdix` takes a copy of them before it evaluates the flake, so a file that you edit meanwhile has no effect. If they have more than 8 MiB, this copy is a temporary file in the cache directory and not in memory. It is deleted when the command ends. If there is no disk space for it, or if `ulimit -f` allows only files of less than 1 GiB, `jdix` keeps the copy in memory. With `-v` it says so. Copies that the flake makes with a filter, or of only a part of the project, are in memory.

Every cached input is checked against the hash in `flake.lock` before it is used. If an entry of the cache is damaged, `jdix` says so in one line, fetches the input again and replaces the entry once the new download has the pinned hash. A download with another hash is still an error. Offline, or if the input cannot be fetched, `jdix` stops and names the damaged file, also if evaluation does not need that input. Run the command again with network access, or delete the file. A [saved evaluation](#when-a-flake-is-evaluated-again) uses no inputs, so a command that reuses one and builds nothing does not notice the damage.

### Channels and other moving tarballs

An input can follow a NixOS channel through its tarball instead of `github:NixOS/nixpkgs`:

```nix
inputs.nixpkgs.url = "https://channels.nixos.org/nixos-26.11/nixexprs.tar.xz";
```

`jdix lock` pins it to the release that the channel names at that moment, with its `rev` and `lastModified`, and `jdix update` moves it to the current one. This works for the stable and unstable channels, as `.tar.xz` or `.tar.zst`.

The channel names the release in an immutable link, from Nix's [Lockable HTTP Tarball Protocol](https://nix.dev/manual/nix/2.34/protocols/tarball-fetcher.html). Forgejo and Gitea do the same for a branch archive such as `https://codeberg.org/OWNER/REPO/archive/main.tar.gz`, and FlakeHub does for its releases. `jdix` records such a link as Nix does. If a server sends a link that `jdix` cannot evaluate, `jdix lock` warns and records the URL from your `flake.nix`, as it does for a server without links. In both cases the lock also pins the hash of the contents.

If an earlier `jdix` locked a channel, the entry has the channel's own URL and evaluation refuses it. Run `jdix update nixpkgs` once to replace it.

### Local inputs

Your own flakes can name a Git repository (`git+file:///work/lib`) or a directory (`path:/work/lib`) on your machine as an input. So can a flake that one of your flakes names this way. Any flake in a local directory counts as yours, including a repository that you cloned, so read the inputs of a clone before you lock it. `jdix` can lock an absolute `path:` input, but cannot evaluate it yet.

A flake that `jdix` downloaded cannot. When `jdix lock`, `jdix update` or `--override-input` creates or updates a lock, an absolute local path that comes from a downloaded flake or its `flake.lock` is refused before `jdix` opens it. This is stricter than Nix 2.36.0, which accepts such an input. A flake at a relative path belongs to the flake that names it: `./sub` in your own flake is yours too, and `./sub` in a downloaded flake is not.

An input can also be a relative path, such as `inputs.sub.url = "path:./sub"`, `"../lib"`, `./sub` or `{ type = "path"; path = "./sub"; }`. It starts at the directory of the `flake.nix` that names it, and `jdix lock` records it as Nix does:

- The path cannot leave the source of that flake, also not through a symbolic link. A flake's directory cannot be a link or below one. With `flake = false`, Nix 2.36.0 also locks a path that leaves the source, and `jdix` refuses it.
- In a Git repository, the source has only the files that Git tracks, with your uncommitted changes to them. Outside of one, it has every file.
- The path can have only letters, digits and `+-._/`, and no options. Instead of `path:./sub?dir=x`, which Nix accepts, write `path:./sub/x`.
- `jdix lock` keeps the inputs of `./sub` that `flake.lock` has. After you change them in `sub/flake.nix`, run `jdix update sub`, or `jdix update sub/NAME` for one of them.

The same holds for a flake that you name by URL, such as `jdix build github:OWNER/REPO`. If its own `flake.lock` has an input with an absolute local path, `jdix` refuses the flake before it opens the path, even if the entry is complete and pinned. Replace each such input with `--override-input`, or clone the flake and open your checkout. A lock can still pin nixpkgs to the exact `/nix/store` path that its hash gives, because `jdix` takes those contents from its cache or a signed binary cache and never opens the path.

The error names the input and the flake that declares it. To supply a local path yourself, set it in your `flake.nix`, for example with `inputs.dep.inputs.lib.url = "git+file:///work/lib"`. To use it for one command only, pass it on the command line:

```sh
jdix build --override-input dep/lib git+file:///work/lib
```

`jdix lock` and `jdix update` also accept `--override-input`, and write the path to `flake.lock`. The commands that use the flake then read a local Git repository from there, [with a warning](#inputs-locked-to-another-source). They cannot evaluate an absolute `path:` input yet.

If the `flake.lock` of your own flake already has such an input, it is kept until you update that input or one above it: `jdix update dep` also resolves `dep/lib` again, and can refuse it. A lock does not record who named the path. If you wrote it with `jdix lock --override-input`, `jdix lock` keeps it, but `jdix update dep/lib` needs the option again:

```sh
jdix update dep/lib --override-input dep/lib git+file:///work/lib
```

The same holds below a flake that you replaced with a local one. After `jdix lock --override-input dep git+file:///work/dep`, updating `dep/lib` alone needs that option again if `dep` names a local or relative path for it. So does `jdix lock` after you remove a `follows` for an input of `dep` from your `flake.nix`. An input that `dep` gets from elsewhere is updated without the option, but jdix warns if it can't read what `dep` overrides below it. Repeat the option to keep those overrides.

## Offline & checkout guarantees

- **Saved evaluations:** An unchanged flake is [not evaluated again](#when-a-flake-is-evaluated-again).
- **Zero checkout edits:** Build outputs, receipts, evaluation caches, and relocated prefixes live outside the repository.
- **Offline replay:** Once evaluated and realized, `jdix build --offline`, `jdix run --offline`, `jdix x --offline`, and `jdix dev --offline` verify cached NARs and receipts locally. Without `--offline`, `jdix` asks the binary caches first. If one can't be reached or stops responding, `jdix build`, `run`, `check`, `x` and `nix shell` use the finished build of an unchanged local project with a warning, after the same checks. They don't start a new build then, as the cache may have the package. A bad signature, hash or certificate from any cache still stops the build of that package, and so does a damaged object in the shared store. A proxy that refuses the connection counts as a cache that can't be reached. [Isolate the runner separately](/guides/ci-and-offline#hermetic-execution-flags) if programs or hooks must stay offline.
- **Remote flakes:** `--offline` also works for a flake such as `github:owner/repo` or `nixpkgs#hello` that you used before. See [below](#remote-flakes-that-you-used-before).

## Remote flakes that you used before

`jdix` keeps the last source of a remote flake in the `remotes` folder of the [cache directory](../cli/configuration.md#cache-dir), which only you can read. A Git or archive URL needs HTTPS for that: a source from an `http://` URL is downloaded, but not kept.

- **Online,** `jdix` still asks the server which commit a branch, a tag or the default branch of a `github:` or `git+https:` flake has. If the commit is the same as last time, or the reference names it itself, the source is not downloaded again. The archive of any other URL is downloaded each time.
- **Offline,** `jdix` uses the last source that it has and sends no request. The flake can have changed since, so a warning says which commit is used and when it was last up to date:

  ```text
  warning: offline: using commit 0123456789ab of 'github:owner/repo', which was up to date 3 days ago
  ```

  For an archive without a commit, it names the hash instead. A reference with a full commit can't be outdated, so there is no warning.

Each use checks the source against the hash from its first download. If the source or its record is damaged, `jdix` downloads it again, or fails offline. If the source of a `github:` or `git+https:` flake is damaged or missing and a new download of the same commit has other contents, `jdix` stops and names the folder to delete. If the reference has a `narHash`, the download is checked only against that hash, and then replaces the kept source. The archive of any other URL is downloaded each time, so what the server sends now replaces the kept source, also for the same commit.

This is only for flakes that you name on the command line. `jdix lock`, `jdix update` and `--override-input` still need the network for a reference that they have to resolve.

`jdix` keeps the sources of at most 16 references and 2 GiB in total, and removes the least recently used ones first. It does not keep one over 1 GiB, or one from a URL with a password or an unknown query parameter, or with text like `;key=value` in the name of the branch or directory. It also keeps none that would leave less than 1 GiB of free disk space. If a source cannot be kept, the command goes on without that. The source of a private repository is kept like any other. After you lose access, it stays usable offline, and also online by a reference with the full commit, if you used that same reference while you had access. To force a new download, delete the folder while no `jdix` command is running.

## When a flake is evaluated again

`jdix dev`, `env`, `x`, `build`, `check`, `run` and `nix path-info` save the evaluation of a flake in the `evaluations` folder of the [cache directory](../cli/configuration.md#cache-dir), by default `$XDG_CACHE_HOME/jdix/evaluations`. The next run reuses it if all of these are the same:

- every project file and directory listing that the evaluation read, including `flake.nix` and `flake.lock`
- whether the source is a Git repository and its tree is dirty, and the revision if the flake uses it (for example `self.rev`) or asks whether any Git metadata exists (for example `self ? rev` or `self ? submodules`)
- whether a clean Git tree has a commit count (`self.revCount`), also if the flake does not use it. A shallow clone has none, so the flake is evaluated again after you fetch the rest of the history
- for a source without a commit that has a time, `self.lastModified`, under the same condition as the revision. These are tarballs from a URL and `path:` references with `?lastModified=`. A plain directory has no `self.lastModified`, so the times of its files do not matter
- for a remote flake, the reference, such as `github:owner/repo`. A new commit there only means a new evaluation if it changed one of the things above
- the selected output and the system
- the binary caches, trusted keys and accepted `nixConfig` settings
- the `jdix` binary

Anything else, such as an unreadable entry, also means a new evaluation. Each run still reads the project's files and Git state, or checks the source of a remote flake against its hash, and still checks trust, so a reused evaluation never hides a question or a warning.

A reused evaluation does not fetch the locked inputs or check them again. They were checked when it was saved, and they are checked before a local build uses them. To check them now, for example in CI, run `jdix ls` or `jdix eval`. Both fail if an input does not match its hash in `flake.lock`. They cannot check an input that is unavailable, and they fail then only if the evaluation needs it.

A flake's code can also fetch a source itself, for example with `builtins.fetchTree`, by a commit or a hash. Each run gets every such source again, from the cache or by download, and checks its contents and its time. If one is missing offline or is not the same as before, the flake is evaluated again. An evaluation that fetched from a URL with a password or an unknown query parameter is never saved. jdix does not recognize a secret in the path of a URL, so such a URL is saved in the cache, which only you can read.

These are evaluated every time:

- flakes with an [input that has a pin of its own](#inputs-with-a-pin-of-their-own)
- remote flakes whose URL has a password or an unknown query parameter, or a branch or directory with text like `;key=value` in its name
- `--impure` and `--override-input`
- flakes whose evaluation reads what a derivation builds (import from derivation)
- flakes with a locked input that `jdix` could not get, even if nothing needs it
- `jdix eval` and `jdix ls`
- the list of names that `jdix check` and `jdix build --all` start with. Each check or package is reused as above

`-v` says whether an evaluation was reused, or why not. `jdix` keeps at most 256 evaluations or 512 MiB and removes the least recently used ones first. You can delete the directory at any time.
