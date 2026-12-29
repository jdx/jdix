# jdix: a native flake CLI with a Nix-compatible shim

Status: proposed, phase 1. Owner: the jdix session, reporting to the integration lead.

`jdix` runs flakes with mise-pkg's evaluator, store and sandboxed builds directly, with
no daemon, no root and no Nix installation. One binary has two faces (jdx, 2026-12-19):

- **The native CLI**, `jdix <verb>`: flat verbs shared with mise's `mise nix <verb>`,
  jdix's own configuration and trust grants, and no Nix UX baggage. This is the
  interface people use.
- **The Nix shim**, run as `nix` through an opt-in symlink or as `jdix nix <args>`: a
  strict copy of upstream Nix 2.36's flake commands, byte for byte where it was
  recorded, so direnv, devenv, Makefiles and CI scripts run unchanged. It exists only
  for drop-in compatibility.

Both faces call the same library code, so they differ in arguments and output, never in
what gets built or trusted.

This document fixes the phase-1 surface of both. For the shim it gives the flags jdix
accepts and refuses, the exact output and exit codes, and the mise-pkg code each command
maps to. Where mise-pkg lacks something, the doc names the gap. The shim's contract
comes from black-box runs of upstream Nix 2.36.1 (see [How the contract was recorded](#how-the-contract-was-recorded)).

## Goals and non-goals

Phase 1 covers:

- the native verbs in [Native CLI](#native-cli): `dev`, `x`, `run`, `env`, `build`,
  `check`, `eval`, `info`, `ls`, `lock`, `update`, `prefetch`, `store`, `trust`, `doctor` and
  `nix`;
- the shim's `build`, `run`, `shell`, `develop` (with `-c`/`--command`) and
  `print-dev-env`; `flake metadata`, `show`, `lock`, `update` and `prefetch`; `eval`
  (with `--raw` and `--json`), `path-info`, `store gc` and `--version`;
- the shim's `profile wipe-history --profile <path>` and nothing else from `nix profile`.
  direnv's `use flake` calls it right after `print-dev-env` (see [direnv](#direnv-use-flake));
- reading `nix.conf` for substituters and trusted keys, in both faces;
- applying a flake's `nixConfig` only after an explicit trust decision, recorded in the
  trust store that mise shares.

Currently out of scope: the rest of `nix profile`, `nix-env`, the daemon protocol, remote builders,
`--store` URIs to remote stores, `nix copy` and `nixos-rebuild`. The legacy commands
(`nix-shell -p`, `nix-build`, `nix-instantiate`, `nix-store`) come in phase 2, in the
shim only.

## Crate layout

jdx decided the crate layout on 2026-12-19. The crate names are reserved on crates.io.

- `crates/jdix`, package `jdix`, publishable, so `cargo install jdix` works once it is
  released. Its binary is `jdix`. It stays thin: argument parsing with `usage-rs`, like
  `crates/mise-pkg-cli`, the two faces' output formatting, configuration files, prompts
  and links. Nothing else.
- `jdix-flake` holds the flake orchestration from the start: opening a local or
  remote flake (snapshot plus Git metadata), fetching its inputs into the source cache,
  resolving installables, substitute-then-build, relocation into private prefixes, GC
  roots and collection, dev-shell environments, and lock resolution's orchestration.
  Every native verb and every shim command is formatting over it.
- `jdix-http` is the HTTPS client: rustls with the `ring` provider and the system's
  root certificates, blocking and HTTPS only. It never reads credentials itself: a
  caller passes request headers, and `jdix-flake` adds an access token only as
  [nix.conf](#nixconf) describes. It drops `Authorization` on every redirect. It reads
  no proxy variables either: jdix reads `https_proxy`, `HTTPS_PROXY`, `all_proxy` and
  `ALL_PROXY` in that order and uses the first nonempty one, with `no_proxy` or
  `NO_PROXY`, as upstream's downloads do, and passes them in. A bare `host:port` means
  `http://`. The schemes are upstream's: `http://` and `https://` proxies tunnel with
  `CONNECT`, and `socks4://`, `socks4a://`, `socks5://` and `socks5h://` are SOCKS
  proxies. Credentials in the proxy URL go only to the proxy: as Basic authentication to
  an `http://` or `https://` proxy, and as RFC 1929 username and password to SOCKS5.
  SOCKS4 has no password, so a `socks4://` or `socks4a://` URL with credentials is an
  error. Credentials are redacted from every message, including URL userinfo in flake, Git
  and download errors. Every download goes through this client, Git
  included: `jdix-nix-build` speaks Git's smart HTTP protocol over the caller's
  transport, and jdix builds gix without network features, using it only for local
  repositories. It is a library crate so mise can share it later.
- The trust and grant store is the one jdx/jdix#479 specifies in its Part 3 (proposed
  crate `jdix-trust`, name pending the lead's reservation). jdix and mise read and
  write the same files. jdix owns only its prompts and its `trust` command.
- Library crates take no CLI dependencies. New subsystem behavior goes into the crates
  that own the subsystem: dev-shell capture and lock resolution in `jdix-nix-build`,
  attribute evaluation in `jdix-nix-eval`, trust anchors in `jdix-store`.

### `jdix-flake` for mise

mise's own flake pipeline (`src/backend/nix_backend/flake`, about 5,000 lines, built on
mise's settings, tokio and reqwest) moves onto `jdix-flake` later, and
`mise nix <verb>` mirrors `jdix <verb>` one to one. The API is shaped for that move:

- Settings arrive as a plain struct: store root, cache directory, substituters, trusted
  keys, offline, system. The crate never reads `nix.conf`, `jdix.toml`, environment
  variables or mise's settings; each caller maps its own configuration into the struct.
- Network access goes through a caller-supplied transport (the same
  `FnMut(&Request) -> io::Result<R>` shape `jdix-nix-build` uses), with
  `jdix-http` as the default. mise can pass its own client instead.
- Calls are blocking and synchronous. mise calls them from `spawn_blocking`.
- Results are data: realised paths with their logical identities, dev-shell
  environments as values, lock changes as a list. Warnings and progress go to a
  caller-supplied reporter; the crate never prints.
- Trust decisions (a flake's `nixConfig`, a hook) come from a caller-supplied policy
  backed by the shared grant store. The crate never prompts.

"Thin binary" is true of all of jdix. The gap table below lists what had to be written.

## Two faces

### Dispatch

jdix chooses its face before parsing anything else:

| Invocation | Face |
|---|---|
| `argv[0]` basename `nix` | Shim. Every message names `nix` exactly as upstream does, such as `Try 'nix --help' for more information.` |
| `jdix nix <args...>` | Shim, without a symlink. Messages name `nix` too, since the arguments are upstream's. |
| `argv[0]` basename `jdix`, or any other name | Native CLI. Usage errors say `Try 'jdix --help'`. |
| `argv[0]` basename `nix-shell`, `nix-build`, `nix-instantiate`, `nix-store`, `nix-env`, `nix-channel`, `nix-collect-garbage`, `nix-daemon` | Refused with `error: jdix does not implement '<name>'; see https://github.com/jdx/jdix/blob/main/docs/design/jdix-cli.md` and exit 1. The legacy commands are phase 2. |

The symlink is opt-in. jdix never creates one by itself, never replaces an existing `nix`
on `PATH`, and does not search `PATH` for a real Nix to fall back on. Users create it,
and `jdix doctor` reports whether it exists and where it points:

```sh
ln -s "$(command -v jdix)" ~/.local/bin/nix
```

### `--version`

- `jdix --version` prints `jdix <version> (Nix 2.36 compatible)` and exits 0
  (jdx, 2026-12-19).
- In the shim, `nix --version` and `jdix nix --version` print exactly `nix (Nix) 2.36.1`
  and exit 0. Tools match that line with a regular expression or compare the third field
  as a version, so a suffix such as `+jdix` would break some of them. The number is the
  upstream release whose behavior jdix's tests pin, not jdix's own version. It changes
  only when the differential suite moves to a new release. Both lines come from one
  constant.

## Native CLI

The native face drops what only exists for Nix's history (jdx, 2026-12-19):

- flat verbs, no nested `flake` subcommands for common operations;
- no `./result` symlink unless `-o`/`--out-link` asks for one;
- no `--extra-experimental-features`, `--option`, `--accept-flake-config` or
  `profile wipe-history`;
- no `jdix shell`: `mise shell` changes the current shell, so a verb that starts a
  subshell would collide with it. `dev` and `x` cover that use;
- sandboxing with `--deny-net`, `--deny-write` and `--deny-all`, as in mise, instead of
  a separate `--sandbox` flag;
- one grant store with `mise trust` instead of per-invocation approval flags.

Its output is jdix's own, not upstream's. Human output may change between releases;
`--json` output is versioned and documented with each verb.

### Commands

| Verb | Does | Shim equivalent |
|---|---|---|
| `jdix dev [ref] [-- cmd...]`, alias `develop` | Interactive dev shell on the live checkout with `$SHELL`, or `--bash` for stdenv's phase functions. Runs the `shellHook` once a `hook` grant covers it. With `-- cmd`, runs the command in that environment. | `develop` |
| `jdix x [ref...] -- cmd...`, alias `exec` | Without a ref, runs a command with the dev-shell environment of the flake here; with refs, with those packages' `bin` on `PATH`. Skips the `shellHook` unless `--hook`, and without an approved hook leaves out code-bearing and steering variables that have no `env:<VAR>` grant. | `shell -c`, `develop -c` |
| `jdix run [ref] [-- args...]` | Runs a flake app, or a package's `mainProgram`. | `run` |
| `jdix env [ref]` | Prints the dev-shell environment as exports: `--bash` (default), `--zsh`, `--fish` or `--json`. Skips the `shellHook` unless `--hook`, and leaves out code-bearing and steering variables as `jdix x` does, in every format. | `print-dev-env` |
| `jdix build [ref...]` | Builds or substitutes outputs and prints their realised paths, one per line. No link unless `-o`/`--out-link`. `^out,dev`, `^*`, `--json`, `--dry-run`, `--offline`, `--no-build` (substitute only, fail on a miss). With `--all`, every package of the flakes (see [Checks and all packages](#checks-and-all-packages)). | `build --print-out-paths --no-link` |
| `jdix check [name...]` | Builds the flake's checks, or the named ones, and reports every failure. `--flake <ref>`, `--fail-fast`, `--json`, `--dry-run`, `--no-build` (see [Checks and all packages](#checks-and-all-packages)). | none yet (`flake check`) |
| `jdix eval <ref-or-expr>` | Flake attributes, `-f <file>` or `--expr`, with `--json`, `--raw`, `--apply` and `--impure`. | `eval` |
| `jdix info [ref]` | The flake's description, locked URL, revision and inputs. `--json`. | `flake metadata` |
| `jdix ls [ref]` | The flake's outputs as a tree. `--json`, `--all-systems`. | `flake show` |
| `jdix lock [ref]`, `jdix update [input...]` | Create or refresh `flake.lock`, beside the `flake.nix` found by searching upward from a plain path. When Git does not track the file, they print the `git add` command and leave the index alone. | `flake lock`, `flake update` |
| `jdix prefetch <ref>` | Fetch a source and print its locked reference and `narHash`. | `flake prefetch` |
| `jdix store setup\|status\|teardown` | The opt-in single-user `/nix/store` (`jdix_store::system`), with FileVault checks on macOS. The rootless store stays the default. | none |
| `jdix store gc` | Collects objects no root reaches. | `store gc` |
| `jdix store info <path-or-ref>` | Verified narinfo metadata of a realised object, under its logical `/nix/store` path. | `path-info` |
| `jdix trust [path]` | Grants for a project: with no flag, allows `project`; `--show [kind]` (with a kind, also the artifact as it is now and its pin), `--allow <grant>`, `--revoke <grant>`, `--untrust`. | `--accept-flake-config` (one run only) |
| `jdix config [subcommand]`, alias `settings` | Resolved settings and provenance (`list`, `get`, `set`, `unset`, `explain`/`why`, `files`, `--json`). | `config show` |
| `jdix doctor` | Sandbox (Bubblewrap or Seatbelt), store health, prefix length, caches and the `nix` symlink. | none |
| `jdix nix <args...>` | The shim, without a symlink. | all |

`dev`, `x`, `run`, `env`, `build`, `check`, `eval` and `ls` accept `--override-input <input> <ref>`,
which replaces a locked input for that command and does not write `flake.lock`. A kept
dev shell is found by its derivation, so it is only used for the inputs that it was made
from.

The same verbs and `store info` accept `--impure`, with the meaning it has in the
[shim](#global-flags): `builtins.getEnv` reads the process environment. nixpkgs needs it to
see `NIXPKGS_ALLOW_UNFREE`.

Selection, substitution, building and environment capture are the shim commands' (see
[Nix shim commands](#nix-shim-commands)). Where the native verb differs, it differs only
in what it prints and in the `result` link. `mise nix <verb>` takes the same verbs.

### Checks and all packages

jdx approved this interface on 2026-12-23.

```text
jdix check [name...] [--flake <ref>] [--fail-fast] [--dry-run] [--json] [--no-build] [-L] [--impure] [--override-input <input> <ref>]
jdix build --all [flake-ref...]   # with build's other flags, except -o
```

**`jdix check`** builds `checks.<system>`: every check, or only the named ones.

- A name is the literal attribute name, so `foo.bar` needs no quotes. The flake is `.`
  unless `--flake` names another, as in `jdix update [input...] --flake <ref>`. An
  unknown name is an error that lists the checks there are, before any check runs. An
  unknown name that looks like a flake reference also gets a hint about `--flake`.
- It runs every selected check even after one fails, unlike `build`, because a CI run
  should report all failures. `--fail-fast` stops at the first one. Exit 1 if any
  check failed to evaluate or build, otherwise 0.
- stdout has one line per check, in name order: `passed <name>`, `failed <name>`,
  `planned <name>` with `--dry-run`, and `skipped <name>` for the checks that
  `--fail-fast` did not reach. Errors and logs go to stderr, which ends with a summary
  such as `2 of 14 checks failed: clippy, fmt`. Control characters in a name are shown
  as escapes such as `\n`, so a name cannot add a line. The JSON has the name itself.
- `--json` prints one object instead of those lines:
  `{"checks":[{"drvPath":"/nix/store/...","error":"...","name":"fmt","status":"failed"}],"system":"x86_64-linux"}`.
  `status` is `passed`, `failed`, `skipped` or `planned`. `drvPath` is absent if the
  check did not evaluate or was skipped, and `error` is there only for `failed`.
- `--dry-run` evaluates every selected check and lists what would be built, and exits 1
  if one does not evaluate. `--no-build` keeps its meaning from `jdix build`:
  substitute, and fail on a miss. In Nix, `flake check --no-build` only evaluates, which
  is `--dry-run` here. The help text says so.
- It validates only the checks, plus what every command verifies: `flake.lock` matches
  `flake.nix`, and hashes and signatures. It does not evaluate packages, dev shells or
  NixOS configurations. Adding that to the default later would fail projects that pass
  today, so it would have to be a new flag.
- A check that nixpkgs marks as broken or unsupported fails. Skipping it would report
  success for something that never ran. So does one that is not a derivation.
- A check whose name is empty or contains `"` or `^` fails too: like `jdix build`, jdix has
  no attribute path that selects it. The same goes for a package of `build --all`,
  unless it is skipped.
- A flake with no checks for this system warns and exits 0.

**`jdix build --all`** builds every package in `packages.<system>`, in name order. It
leaves out `legacyPackages`, which can be all of nixpkgs.

- Each argument is a flake without `#attribute`. The default is `.`.
- After a failure it does what `build` does: stop, or continue with `-k`. Paths,
  `--dry-run` and `--no-build` are `build`'s too. Two names for the same package, such as
  `default` and `hello`, print its path twice.
- `--json` entries gain `name` and `status`, which is `built`, or `planned` with
  `--dry-run`. A package that is skipped has an entry too, in its place in the order and
  without `drvPath` and `outputs`, so a script can tell that something was left out:
  `{"name":"foo","reason":"broken","status":"skipped"}`. `reason` is `broken` or
  `unsupported`. A package that failed with `-k` has no entry, as in `build`; the exit
  status is 1. More statuses may be added, so scripts should select by `status`.
  Without `--all` the JSON is unchanged.
- A package is skipped with a warning when `meta.available` is false and `meta.broken`
  or `meta.unsupported` is true. Nixpkgs sets these, and they respect its `allowBroken`
  and `allowUnsupportedSystem`. An unfree or insecure package still fails, since only
  the flake's author can decide to allow it. So does a package named explicitly.
- `-o` is refused for now: `result-3` would name another package whenever one is added.
- A flake with no packages for this system warns and exits 0.

Both evaluate the names first (`Session::outputs`), then each output on its own as
`build` does for several installables, so an output that does not evaluate cannot hide
the others. Outputs are built one after another; the derivations of one output build in
parallel. A warning is printed once, and a flake's `nixConfig` is decided on once. Each
flake's source is read once (`Session::keep_sources`), and the target of an
`--override-input` is pinned once, so an edit during a run cannot add an output that is
neither built nor reported. `flake.lock` pins the other inputs.

`build --all` that a person types trusts the project, as every `jdix build` does. `check`
does not: checking somebody's branch should not record a yes to run its code. Neither
runs anything of the project outside of the sandbox.

**`nix flake check` in the shim** is a separate decision. The shim refuses it for now.
Nix 2.36.1, run as a black box, also evaluates packages, apps, dev shells, overlays and
the formatter, warns about unknown outputs, stops at the first failure without
`--keep-going`, and has no `--json`, `--dry-run` or way to name one check.

### Configuration

Settings are declared once on a `usage_rs::Config` registry and resolved with origin tracking across these layers (later wins):

1. `nix.conf`, for `substituters`, `extra-substituters`, `trusted-public-keys`,
   `extra-trusted-public-keys` and `access-tokens` only, from the files the shim reads
   (see [nix.conf](#nixconf)). Tokens follow the shim's rule exactly, so a private
   source that works with `nix` works with `jdix` (gap 14);
2. `$XDG_CONFIG_DIRS/jdix/config.toml` (default `/etc/xdg/jdix/config.toml`), then
   `$XDG_CONFIG_HOME/jdix/config.toml` (default `~/.config/jdix/config.toml`);
3. project TOML files from farthest ancestor to the current directory, and within each
   directory `.config/jdix.toml`, `.config/jdix.local.toml`, `jdix.toml`, then
   `jdix.local.toml`;
4. `JDIX_*` environment variables;
5. command-line flags.

```toml
substituters = ["https://cache.nixos.org"]
trusted-public-keys = ["cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY="]
offline = false
```

`kebab-case` is canonical and `snake_case` aliases are accepted. Global-only paths (`root`,
`cache-dir`) are refused in project files, as are unknown keys and type mismatches.
A project TOML file cannot change which caches or signatures jdix trusts on its own,
exactly as a flake's `nixConfig` cannot. Its `substituters`, `extra-substituters`,
`trusted-public-keys` and `extra-trusted-public-keys` apply only when a `nix-config`
grant covers every URL and key they name, and then only add to the user's settings:
they never replace them. A file that sets only keys needs the grant too. Without one,
jdix warns and prints the `jdix trust --allow nix-config=sha256:<digest>` command.

### Trust

`jdix trust` and every prompt use the grant store of jdx/jdix#479, Part 3. The kinds
that matter to jdix are `project`, `hook` (pinned to the `shellHook` SHA-256 and named
by the attribute the evaluator selected, such as `devShells.x86_64-linux.default`, so
`.#dev` and its expanded form are one grant) and
`nix-config` (the exact substituter URLs and keys). In a terminal the first command that
needs a grant shows the artifact and asks once; `y` records the grant. Without a
terminal the command fails and prints the exact `jdix trust --allow <grant> <path>`
command. jdix asks only when stdin and stderr are both terminals and `CI` is unset,
empty, `0` or `false`: CI agents such as Buildkite run steps in a pseudo-terminal that
nobody answers, and a prompt there would wait until the step times out. `jdix store`
follows the same rule for its `sudo` commands. Grants made by `mise trust` count for
jdix and the other way round.

### Sandboxing

`--deny-net`, `--deny-write` and `--deny-all` restrict the command jdix starts for `dev`,
`x` and `run`, with mise's meanings: no network; no writes except temporary and device
paths; and no reads, writes, network or inherited environment. mise's allow flags open
exceptions to them: `--allow-read <path>`, `--allow-write <path>` (both repeatable) and
`--allow-env <NAME>` (repeatable), so a restricted command can be given exactly the
paths and variables it needs.
Builds and dev-shell capture are always sandboxed, whatever the flags. Without a working
sandbox (`jdix doctor` says why) a `--deny-*` flag fails instead of running
unrestricted. Phase 1 has no sandbox for host commands yet (gap 16), so every
`--deny-*` flag fails for now.

## Nix shim

The shim reproduces upstream's flags, messages and exit codes. [Store and paths](#store-and-paths)
and [Flake references](#flake-references) apply to both faces.

### Global flags

Upstream accepts global flags before or after the subcommand. jdix does the same. Flags
not in this table are refused with upstream's usage error,
`error: unrecognised flag '<flag>'` and `Try 'nix --help' for more information.`, exit 1.

| Flag | Behavior |
|---|---|
| `--extra-experimental-features <list>`, `--experimental-features <list>` | Accepted and ignored. jdix always behaves as if `nix-command` and `flakes` are enabled. Upstream with them disabled exits 1 with `error: experimental Nix feature 'nix-command' is disabled; ...`. jdix never prints that. |
| `--option <name> <value>` | Applies one setting from the [settings table](#nixconf). Unknown names warn, as below. |
| `--accept-flake-config`, `--no-accept-flake-config` | The [nixConfig trust decision](#nixconfig-in-a-flake). |
| `-v`, `--verbose`, `--quiet`, `--debug` | Raise or lower stderr verbosity. Never changes stdout. |
| `-L`, `--print-build-logs` | Stream builder output, each line prefixed `<name>> `, as upstream. |
| `--offline` | No network. Substitutes from local `file://` caches and builds locally when all required inputs are cached; a missing input fails. |
| `--refresh` | Accepted, with no effect: jdix keeps no resolution of unlocked references and resolves them on every command. Its caches hold only hash-verified locked sources. |
| `--impure` | `builtins.getEnv` reads the process environment in every command that evaluates a flake: `build`, `run`, `shell`, `develop`, `print-dev-env`, `eval`, `path-info` and `flake show`. Other impure builtins stay unsupported, and such an evaluation is never saved. Every other command refuses it (jdx/jdix#536). |
| `--system <system>` | Evaluates for this system. Building for another system fails. |
| `--no-warn-dirty` | Suppresses the dirty Git tree warning. |
| `--override-input <input> <ref>` | Replaces a locked input for this command. The lock file is not written, except by `flake lock`. |
| `--keep-going`, `-k` | Continue with other installables after a failed build. In `develop`, `-k <name>` is `--keep <name>`. |
| `-j`, `--max-jobs <n>`, `--cores <n>` | How many derivations build at once, and `NIX_BUILD_CORES` for each. `--max-jobs` is a number or `auto`, one build per CPU. `--max-jobs 0` is refused, also through `--option`, since there are no remote builders. `--cores` is a number, and `0` means every CPU. Without them, see [parallelism](#parallelism). Value options also accept `--name=value`. |
| `-h`, `--help` | Prints jdix's own help to stdout, exit 0. The text is jdix's, not upstream's. |
| `--version` | See [`--version`](#--version). |

Refused everywhere, each with a sentence that says why: `--store` with any value but the
local store, `--builders`, `--eval-store`, `--repair`, `--check`, `--rebuild`, `--json`
on commands that do not list it, `--file`/`-f` with any command except `eval`, and
`--expr` with any command except `eval`.

### Messages and exit codes

- Every error is `error: <message>` on stderr and exit 1, as upstream. Multi-line errors
  indent continuation lines by seven spaces, as upstream does.
- Usage errors add a second line, `Try 'nix --help' for more information.` (or `jdix`).
- Warnings are `warning: <message>` on stderr.
- A refused flag or unsupported case says so explicitly:
  `error: jdix does not support <thing> yet: <reason>`, exit 1. It is never silently
  ignored.
- `run`, `shell -c` and `develop -c` exit with the child's status. A child killed by
  a signal exits with 128 plus the signal number.
- jdix never prints upstream's `warning: you don't have Internet access; disabling some
  network-dependent features`, since it does not probe the network.

### Progress output on stderr

When stderr is not a terminal, upstream prints these lines in order, and so does jdix:

```text
this derivation will be built:
  /nix/store/<hash>-<name>.drv
these 2 paths will be fetched (7.9 MiB download, 34.2 MiB unpacked):
  /nix/store/<hash>-<name>
copying path '/nix/store/<hash>-<name>' from 'https://cache.nixos.org'...
building '/nix/store/<hash>-<name>.drv'...
```

The plural headers are `these <n> derivations will be built:` and
`these <n> paths will be fetched (...)`. Nothing is printed when everything is already
realised. On a terminal jdix prints the same lines and no progress bar.

A failed build prints:

```text
error: Cannot build '/nix/store/<hash>-broken.drv'.
       Reason: builder failed with exit code 1.
       Output paths:
         /nix/store/<hash>-broken
       Last 2 log lines:
       > building broken
       > oops
       For full logs, run:
         nix log /nix/store/<hash>-broken.drv
```

With `-L` the log lines were already streamed, so the `Last <n> log lines` and
`For full logs` blocks are left out. `nix log` is not in phase 1, so jdix prints
`For full logs, see:` followed by the path of the log file it kept. With `--keep-going`
and more than one failure, upstream ends with
`error: build of '<drv>^out', '<drv>^out' failed`. jdix does the same.

## Store and paths

jdix runs mise-pkg's rootless store by default: private prefixes under `~/.jdix`, or
under `JDIX_ROOT` when it is set. The root is short on purpose: a relocated path must
fit in the bytes of `/nix/store/<hash>-<name>`. Every directory above it must be
private to the user (no group- or world-writable parent without the sticky bit);
otherwise relocation refuses it. Objects keep their logical
`/nix/store/<hash>-<name>` identity in metadata, locks and `.drv` paths. On disk they
are relocated into the private prefix (`jdix_relocate`), because there is no
`/nix/store` to put them in.

This is the one deliberate difference from upstream that every command shows. Paths
that the user or a tool will open on this machine are realised host paths. Paths that
only identify something stay logical:

| Field | Value |
|---|---|
| `build --print-out-paths`, `build --json` `outputs`, `path-info` lines, `eval` of a derivation's `outPath` | realised host path when realised; logical path otherwise |
| `result` symlink target, `--profile` link target | realised host path |
| `drvPath`, `«derivation ...»`, `.drv` names in messages, `flake.lock`, `flake metadata` `path` | logical `/nix/store` path |
| `PATH` and every variable from `print-dev-env` and `develop` | realised host paths, rewritten from the logical paths |

With the opt-in real `/nix/store` (jdx/jdix#463, `jdix_store::system`), the
realised path is the logical path and jdix's output matches upstream byte for byte.
jdix never writes into a `/nix/store` that belongs to an existing Nix installation: it
uses `/nix/store` only when `jdix_store::system::status()` reports a healthy store
that mise-pkg set up. Otherwise it uses the private prefix.

`result` links, `--profile` links and the `--out-link` target are GC roots. jdix records
each one in its root registry (`jdix_store::gc::Registry`) and checks on collection
that the link still exists and still points into the store.

## Flake references

| Form | Support |
|---|---|
| `.`, `./sub`, `/abs/path`, each with `[?dir=&narHash=]` | Local. `dir` starts from the flake that is found without it, which has to be at the top of its Git worktree. The other parameters are those of `git+file` or `path`. A Git worktree is treated as `git+file`, otherwise `path`. As upstream, only files Git tracks are in the snapshot. A dirty tree warns `warning: Git tree '<dir>' is dirty` unless `--no-warn-dirty`. |
| `path:<dir>[?dir=&narHash=&lastModified=]` | Local, every file. |
| `git+file://<dir>[?ref=&rev=&dir=&narHash=&shallow=]` | Local Git. `ref` and `rev` are honored by `flake prefetch` and by lock inputs; an installable or `flake metadata`, which read the worktree, refuses them rather than ignoring them, and so do `lock` and `update`. With `dir`, `<dir>` is the top of the worktree. `submodules`, `allRefs`, `lfs` and `exportIgnore` can only be off. |
| `github:<owner>/<repo>[/<ref-or-rev>][?dir=]` | Remote, through the GitHub archive endpoint. The ref may contain slashes, as in the manual's `github:NixOS/nixpkgs/pull/357207/head`. As in Nix, empty path components are ignored, as in `github:/<owner>//<repo>`. After `//` comes a host, and only `github.com` is accepted there: Nix would ignore any other one. |
| `git+https://<host>/<path>[?ref=&rev=]` | Remote Git over smart HTTP. |
| `https://.../*.tar.gz`, `tarball+https://...` | Remote tarball, `narHash` required once locked. `dir` selects a flake and a `narHash` query parameter is the pin. Every other parameter goes to the server, but `rev`, `revCount`, `lastModified`, `name`, `unpack` and `url`, which Nix reads itself, are refused on the command line. In an input of a `flake.nix`, `rev`, `revCount` and `lastModified` become attributes of the lock, as in Nix. `name`, `unpack`, `url` and a count or time that is no number are left out with a warning. A `rev` that is no full commit is sent and locked with a warning. The path and the parameters for the server are encoded as in Nix, and the parameters are sorted. So `x.tar%2Egz` names an archive. Only the first of a repeated parameter counts, with a warning, but two different values of `narHash` or `rev` are refused. A declared `rev` has to be the one of the immutable link that the server names, if it names one. An attribute beside the URL may not contradict the URL. Beside a `type`, the whole URL goes to the server, as in Nix, but jdix also checks a `narHash` in it. |
| `nixpkgs` and other registry names | Only `nixpkgs`, built in as `github:NixOS/nixpkgs/nixpkgs-unstable`. jdix does not download the global registry. Any other name fails with `error: jdix does not support flake registry lookups yet: '<name>'`. |
| `file:///dev/null`, `file:/dev/null`, with or without `file+` | A lock input declared with `flake = false`. It is always one empty file, and nothing opens the path. |
| `gitlab:`, `sourcehut:`, `hg+`, any other local `file+` URL, `flake:` with a custom registry | Refused with the `does not support` error. |
| `<ref>#<attr>`, `<ref>#<attr>^<outputs>` | Attribute paths with `^out,dev` and `^*` selectors. |
| `/nix/store/<hash>-<name>` (an installable that is a store path) | Accepted by `build`, `path-info`, `shell` and `run` when the object is in jdix's store. |

The parameters of a reference are decoded and checked in one place. None is
silently ignored: jdix honors it, passes it to the server of a download, warns
about it or refuses it by name, and refuses one that is given twice or has no value. A `narHash` is
compared before anything in the source is evaluated and before a lock is
written, for local references too. Nix ignores it for a local Git repository.

Attribute lookup follows upstream's search order, which mise-pkg already implements in
`jdix_nix_eval::verified::Installable`. A miss prints upstream's message, which names
every path it tried, for example:

```text
error: flake 'git+file:///work/fx' does not provide attribute 'packages.x86_64-linux.nope', 'legacyPackages.x86_64-linux.nope' or 'nope'
```

One more line follows if the flake has something like it. It names up to three similar
attributes (`did you mean hello?`), or the systems that do have it (`hello exists only for
aarch64-darwin`, without `only` if another system could have it too). An error about a
name in the flake's own code can have that line too.
jdix compares only the names that evaluation had already found, so this evaluates and
fetches nothing.

The flake URL in that message is the resolved URL, not what the user typed.

## Nix shim commands

Each section gives the shim's flags, its output contract and the mise-pkg mapping. The
usage lines say `jdix`, but the shim runs as `nix` or `jdix nix`. "Gap" marks something
that has to be written before the command works end to end.

### `build`

```text
jdix build [installable...] [--no-link] [-o|--out-link <path>] [--print-out-paths] [--json] [--dry-run] [-L] [--keep-going]
```

- No installable means `.`, which selects `packages.<system>.default`, then
  `defaultPackage.<system>`.
- Supported: `--no-link`, `-o`/`--out-link`, `--print-out-paths`, `--json`, `--dry-run`,
  `-L`, `--keep-going`, `--offline`, `--override-input`.
- Refused: `--rebuild`, `--check` and `--repair`, because jdix cannot compare a fresh
  build with a substituted one yet. Also `--store` with a remote store and `--builders`.
  Upstream rejects `--derivation` as an unknown flag, and so does jdix.
- stdout:
  - default: nothing;
  - `--print-out-paths`: one realised path per line. For several outputs the order
    is the sorted logical store paths, as upstream prints them (`^*` on `multi`
    printed `multi-dev` before `multi`);
  - `--json`: one line, an array with one object per installable,
    `{"drvPath":"<logical .drv>","outputs":{"<name>":"<path>"}}`. Keys are sorted
    with no spaces. `--dry-run --json` prints the same shape with logical paths.
- Links: `result`, or the `--out-link` path. Without `^`, a multi-output package
  selects only `outputName`, or `out` (`.#multi` linked only `result`). Link names follow
  the `nix build` manual: `result[-<N>][-<output>]`, where `<N>` is the installable's
  index (omitted for the first) and `-<output>` is omitted only for `out`, so `.#multi^dev`
  links `result-dev` and `.#multi^out,dev` links `result` and `result-dev`.
- `.#multi.dev` selects the same output as `.#multi`, since `.dev` is just an attribute
  holding the same derivation. Upstream printed `multi`, not `multi-dev`, and so does jdix.
- stderr: the progress lines above. `--dry-run` prints only the `will be built` and
  `will be fetched` blocks.
- Several installables evaluate concurrently, one evaluator each. Another evaluation
  starts only while the available memory covers 2 GiB for itself and for each one that
  is running or whose result still waits for its turn, and at most one runs per CPU.
  Large evaluations can use over 4 GiB, so several of them at once can still run out of
  memory. Naming fewer installables or checks per command avoids that.
  Warnings, trust questions, errors and results come in the order of the installables,
  as if they ran one by one. Each installable is built before the next one starts to
  build, and no evaluation runs during a build. After a failure without `--keep-going`,
  jdix waits for the evaluations already running before it exits. It may by then have
  fetched the sources of later installables. A flake that changes while the command runs
  may be used as it was at the start. A source that fails verification early is reported
  on its turn, not fetched again. If an evaluation fails while one of the flake's inputs
  could not be had, jdix opens the flake and evaluates it again on its turn.
- Exit: 0, or 1 on any failure.

Mapping, all inside `jdix-flake` (jdix only formats the result):

1. Flake reference → snapshot: `LocalFlake::snapshot_at_with_gitlinks`, then
   `with_git_revision` or `with_dirty_git_revision`, with revision metadata read through
   gix as mise does.
2. Inputs: `LocalFlake::substitute_paths` for locked nixpkgs store paths, then
   `LocalFlake::fetch_with(cache, transport)`, both with jdix's `SourceCache`.
3. Evaluation: `LocalFlake::resolve_installable_with_fetches(.., Installable::Package, ..)`,
   returning a `FlakeClosure`.
4. Substitution: `ClosurePlan::substitute_recorded` against the configured substituters.
5. Local build when objects are missing: `LocalFlake::plan_recorded_with_fetches`,
   then `RecordedPlan::realize_trusted_with_downloads`.
6. Relocation into the private prefix (`jdix_relocate::relocate_linked`) and root
   registration (`jdix_store::gc::Registry`).

Gaps:

- `jdix_store::Client` holds one trusted key, and mise hardcodes one cache URL.
  jdix needs several substituters and several keys (see [nix.conf](#nixconf)).
- Output selection by `^out,dev` and `^*`: `FlakeClosure` has every output, but
  realisation selects one, `output_name`. Realising several outputs of one derivation
  needs a planner call that takes a set of outputs.
- Store-path installables need a lookup from a logical path to an object in the private
  store's metadata (`jdix_store::metadata`).
- Logs: the builder's output has to be kept to a file per derivation so the failure block
  can point at it.

### `run`

```text
jdix run [installable] [-- args...]
```

- Selects `apps.<system>.<name>`, then the package search. For a package, the program
  is `<out>/bin/<meta.mainProgram | pname | name without its version>`
  (`hello-1.0` → `bin/hello`). `Installable::App` already reports this as
  `ResolvedInstallable::program`.
- Supported: `--offline`, `--override-input`, `-L`.
- stdout and stderr: the program's own. Before that, the same build progress as `build`.
- Exit: the program's status. A program that is missing or not executable is
  `error: unable to execute '<path>': <strerror>`, exit 1 (upstream:
  `... '/nix/store/<hash>-multi/bin/multi': Not a directory`).
- The program runs on the host, not in a sandbox, with the caller's environment,
  as upstream. jdix does not inject `IN_NIX_SHELL` or anything else.

Mapping: `build` with `Installable::App`, then `AppProgram` for the path in the
realised output, then `exec` (replacing the jdix process, so signals and the exit status
pass straight through).

### `shell`

```text
jdix shell [installable...] [-c|--command cmd args...]
```

- Builds each installable, prepends `<out>/bin` of each, in order, to `PATH`, and runs
  `cmd`. Without `-c`, it runs `$SHELL`, or `bash` if unset.
- Nothing else in the environment changes. The output upstream recorded shows exactly
  `PATH=<hello>/bin:<old PATH>` and the caller's other variables.
- Exit: the command's status. A command that is not found is
  `error: unable to execute 'does-not-exist': No such file or directory`, exit 1.

Mapping: `Installable::Package` for each installable, not `run`'s app-first order, so
`.#tool` puts the package `tool` on `PATH` even when an app of that name exists. Then
every selected output's `bin`.

### `print-dev-env`

```text
jdix print-dev-env [installable] [--json] [--profile <path>]
```

This is the command direnv's `use flake` runs, so its output is the most important
contract in phase 1.

- `Installable::DevShell` selects the shell. With a fragment, `.#tool` tries
  `devShells.<system>.tool`, then `packages.<system>.tool`, then
  `legacyPackages.<system>.tool`, then the root attribute `tool`. Without one, it tries
  `devShells.<system>.default`, then `devShell.<system>`, then
  `packages.<system>.default`, then `defaultPackage.<system>`. A package also works and
  prints its build environment.
- Upstream builds a modified copy of the derivation (`<name>-env`, with a fixed
  environment-capture script as its builder), runs the stdenv setup, and records
  every Bash variable and function. jdix gets the same data by running the dev shell's
  stdenv setup in mise-pkg's sandbox, then capturing variables and functions as typed
  records (see the gap below).
- `--json` prints one line: `{"bashFunctions":{"<name>":"<body>"},"variables":{"<name>":{"type":"exported"|"var"|"array"|"associative","value":...}}}`.
  `value` is a string, a list of strings for `array` or an object for `associative`.
  Upstream's recorded output for a `mkShell` had 76 exported variables, 25 plain ones and
  21 arrays.
- Without `--json`, stdout is a Bash script in this order:
  1. `unset shellHook`;
  2. `PATH=${PATH:-}`, `nix_saved_PATH="$PATH"`, `XDG_DATA_DIRS=${XDG_DATA_DIRS:-}` and
     `nix_saved_XDG_DATA_DIRS="$XDG_DATA_DIRS"`;
  3. `export NIX_BUILD_TOP="$(command mktemp -d -t nix-shell.XXXXXX)"`, then
     `export TMP="$NIX_BUILD_TOP"` and the same for `TMPDIR`, `TEMP` and `TEMPDIR`,
     before the captured `PATH` replaces the caller's;
  4. every variable in byte order of its name: `NAME='value'`, single-quoted with `'`
     written as `'\''`, then `export NAME` for an exported one;
     `declare -a NAME=('a' 'b' )` for an array, and `declare -A` for an associative array,
     inside `if [[ ${BASH_VERSINFO[0]} -ge 4 ]]`, since older Bash has none;
  5. `PATH="$PATH${nix_saved_PATH:+:$nix_saved_PATH}"` and the same for `XDG_DATA_DIRS`;
  6. every function, inside one `{ ... }` group parsed with `extglob` on, whose first
     command restores the caller's `extglob` setting before any definition runs. A
     function is written `name ()` followed by its body, or `function name ()` for a name
     Bash reserves (such as `then`); a name Bash could not define is refused;
  7. `eval "${shellHook:-}"`. The scripts of `jdix env`, `jdix x` and `jdix dev` have this
     line only when a hook is to run. Without one, `shellHook` stays unset, and the group in
     step 6 keeps the functions from being exported: it turns `set -a` off and removes the
     caller's functions of the same names first, and turns `set -a` back on last if it was
     on, without calling any function. A function named `builtin` is left out.
     If the caller has a `builtin` function of their own and `set -a` on, only POSIX mode can
     do that safely. Leaving it turns `inherit_errexit` on, and in a script turns
     `expand_aliases` off.
- On macOS, jdix adds lines before step 1, which upstream doesn't have. Where the script is
  loaded, they set `NIX_SSL_CERT_FILE` to macOS's own certificates if nothing else chooses
  any, such as an `SSL_CERT_DIR` that the shell itself exports. The script names no file that it doesn't check first, since direnv and others keep
  it. `--json` can't check, so it has no such value. With a hook, lines after step 7 take
  the value back if the hook chose. They work whatever functions and aliases the hook
  leaves, also one named `builtin`: then they use POSIX mode for a moment, with the effects
  named in step 7. Without a hook nothing follows step 6, where the shell's functions exist.
- Left out of the script but kept in `--json`: `HOME`, `NIX_BUILD_TOP`,
  `NIX_ENFORCE_PURITY`, `NIX_LOG_FD`, `TEMP`, `TEMPDIR`, `TERM`, `TMP`, `TMPDIR` and `TZ`.
- Every occurrence of the shell's own output path in a value or function body is replaced
  with `$PWD/outputs/<output>`, quoted for where it lands, as upstream did (`out='/work/np/outputs/out'`,
  `NIX_LDFLAGS='-rpath /work/np/outputs/out/lib '`). In `--json` `out` stays the logical
  path, as upstream.
- In the rootless store, every logical store path in values and function bodies is then
  rewritten to its realised host path. The shell is sourced on the host, where only those
  paths exist. With the real `/nix/store` the rewrite is the identity.
- `IN_NIX_SHELL='impure'` and `dontAddDisableDepTrack='1'` are exported, as upstream's
  environment always has them.
- Variables with the integer attribute (`declare -i`, such as stdenv's hook guard
  `noBrokenSymlinksHookInstalled`) are left out, as upstream leaves them out.
- `--profile <path>`: makes `<path>` a link to `<path>-<n>-link`, which links to the
  environment's store object, as upstream. The same environment keeps generation `<n>`,
  and a changed one adds `<n+1>`, both under an exclusive lock on `<path>.lock` held from
  reading the current generation until the links change. The lock file is removed
  before the lock is released, so none is left beside the profile, as upstream; a
  waiter that then holds a removed file opens it again. A regular file at `<path>` is
  refused. The parent directory must exist (direnv creates it): upstream fails with
  `error: cannot read directory "<dir>": No such file or directory`, and so does jdix.
  In the rootless store, the target is a jdix-owned object holding the captured
  environment. It is a GC root for the whole dev-shell closure.
- stderr: build progress only. The shell hook does not run.
- Exit: 0, or 1 on failure.

Mapping: snapshot, fetch and evaluate as for `build` with `Installable::DevShell`; then
`LocalFlake::dev_shell_recorded` (substitute the shell's inputs) or
`plan_dev_shell_recorded_with_fetches` and `realize_dev_shell_trusted_with_downloads`
(build missing inputs); then capture the environment.

Gaps:

- **Environment capture (jdix-nix-build).** `DevShellPlan` runs a command in the
  dev-shell sandbox but exposes no environment. It needs
  `DevShellPlan::environment_trusted() -> DevEnvironment`, where `DevEnvironment` holds
  variables (exported, plain, indexed array or associative array) and function bodies.
  It runs the same `SETUP` fragment, then a fixed capture script that writes
  NUL-separated typed records using Bash builtins only (`compgen -v`, `${name@a}`,
  `declare -f`) to a file the host reads. It never parses `declare -p` output.
  No hook runs.
- **Host relocation of the dev-shell closure.** On Linux, dev-shell inputs sit
  unrelocated in the runtime store and are mounted at `/nix/store` in the sandbox. A
  shell on the host needs them relocated into the published prefix
  (`jdix_relocate::relocate_linked`), with the logical-to-host path map taken from
  the relocation report. macOS already relocates for `develop` (`develop/darwin.rs`).
- **Captured values contain sandbox paths** (`/build`, the sandbox `HOME`). jdix drops
  the variables upstream drops and rewrites `/build/out` to `$PWD/outputs/out`.

### `develop`

```text
jdix develop [installable] [-c|--command cmd args...] [-i|--ignore-environment] [--profile <path>]
```

- Same selection and environment as `print-dev-env`.
- With `-c`, jdix writes the `print-dev-env` script to a temporary file whose first line
  removes the file and whose last lines are `POSIXLY_CORRECT=1` and
  `\exec -- 'cmd' 'args'...`, so neither a function nor an alias named `exec`,
  `builtin` or `command` can take it over. Each word is
  single-quoted, with every `'` inside it written as `'\''`, so Bash reads back exactly
  the original bytes. jdix runs `bash --noprofile --norc <tmp>` on the host with
  the caller's environment. The command is literal text after everything the script
  sources, so no captured variable and no hook (`set --`, an assignment, `unset`) can
  replace it. The shell hook runs, as upstream: the recorded run printed `hook-ran` and
  saw `HOOKED=1`.
- Exit: the command's status. Upstream runs the command with Bash's `exec`, so a missing
  command prints Bash's `<script>: line <n>: exec: does-not-exist: not found` and exits
  127. jdix does the same from its temporary file, so only the file name and line
  number differ.
- Without `-c`, jdix starts an interactive `bash --rcfile <tmp>`. The rcfile removes
  itself, sources the environment, runs the hook and sets `PS1` from `bash-prompt`, `bash-prompt-prefix` and
  `bash-prompt-suffix` when set. `NIX_GCROOT` is exported before the environment, and
  everything jdix adds after it (`NIX_GCROOT` again, the prompt, the final `exec`) is a
  plain assignment or `\exec` under `POSIXLY_CORRECT=1`, so a captured function named
  `export`, `exec`, `builtin` or `command` cannot replace it.
- Upstream with stdin from a pipe (`echo '...' | nix develop`) ran the piped commands
  in a shell where the hook had **not** run and `FOO` was empty. jdix does the same:
  without a terminal and without `-c`, it reads commands from stdin in a plain
  `bash --norc` with no environment loaded. This matches upstream's recorded behavior,
  and the test pins it.
- `-i`, `--ignore-environment`: starts from an empty environment and keeps only what the
  script sets, plus `--keep <name>` variables. The lines for macOS's certificates are left
  out then.
- Refused: `--phase`, `--unpack`, `--configure`, `--build`, `--check`, `--install`,
  `--installcheck` and `--redirect`. They are rarely called and need the phase machinery.
- `--profile` as in `print-dev-env`.

Difference from mise: `mise develop` runs commands inside the dev-shell sandbox
(`DevShellPlan::status_trusted_in`, no network, no inherited environment). `nix develop`
does not, and tools rely on that, for example to reach `~/.cargo` or the network. jdix
follows upstream: the build-time setup runs in the sandbox, and the user's command runs
on the host.

### `profile wipe-history`

Only `jdix profile wipe-history --profile <path>`, which direnv runs after
`print-dev-env`. It removes every `<path>-<n>-link` except the one `<path>` points to,
prints nothing and exits 0. It holds the same `<path>.lock` while it works. With no
generation links it succeeds whatever `<path>` is, missing or dangling, as upstream.
Otherwise it fails, keeping every link, when `<path>` cannot be read or names none of
its generations. A profile whose directory is missing fails as upstream:
`error: opening lock file "<path>.lock": No such file or directory`, exit 1. Every other
`profile` subcommand, and `wipe-history` without `--profile`, is refused.

### `eval`

```text
jdix eval [installable] [--expr <expr>] [-f|--file <file>] [--raw|--json] [--apply <fn>] [--impure]
```

- With no installable, `.` selects `packages.<system>.default` and prints
  `«derivation /nix/store/<hash>-<name>.drv»`.
- An attribute path is searched like `build`: `packages.<system>.<path>`,
  `legacyPackages.<system>.<path>`, then `<path>`. A miss prints upstream's message.
- Default output: the value in Nix syntax, then a newline. Recorded forms:
  - integers `42`; floats in C's `%g` (`0.333333`, `1e+08`, `1e-07`, `2`);
    `true`, `false` and `null`;
  - strings in double quotes, escaping `"`, `\`, `${`, `\n`, `\r` and `\t`
    (`"a\"b\\c\${x}"`, `"line1\nline2"`);
  - paths unquoted (`/tmp/x`);
  - sets `{ a = 1; b = [ true null "x" ]; }` with names in byte order, `{ }` when empty;
  - lists `[ 1 "a" [ ] { } ]`;
  - derivations `«derivation /nix/store/<hash>-<name>.drv»`;
  - functions `«lambda @ «string»:1:1»`, or `«lambda <name> @ <file>:<line>:<col>»`
    when bound to a name;
  - a set or list already printed earlier in the same value is `«repeated»`.
- `--json`: one line. A set with `__toString` becomes the string it returns, and
  otherwise a set with `outPath` (a derivation included) becomes that value, without
  forcing its other fields, nested sets too: `{ a = { outPath = "x"; b = throw "u"; }; }`
  prints `{"a":"x"}`. Floats print with at
  least one decimal (`[1.5,100000000.0,1e-07,2.0,0.1]`). Functions fail with
  `error: cannot convert a function to JSON`.
- `--raw`: the string with no quotes and no trailing newline. Sets coerce as in `--json`.
  A set that cannot be coerced fails without forcing its fields:
  `error: cannot coerce a set to a string: { a = «thunk»; }`. Other types fail with
  `error:` / `… while generating the eval command output` / `error: cannot coerce an integer to a string: 42`.
- `--apply <fn>` applies a function to the value first.
- Default output forces every field, so a field that fails fails the command, where
  Nix 2.36.1 prints it inline as `«error: unused»` (jdx/jdix#537).
- `--expr` and `-f <file> [attr]` evaluate outside a flake. A path relative to the
  `-f` file is refused with `jdix does not support paths relative to an 'eval --file'
  file yet` (jdx/jdix#535). An `--expr` in pure mode
  sees `builtins.getEnv` return `""`. With `--impure` it reads the process environment.
- Exit: 0, or 1 on any evaluation error. Errors print upstream's frame format
  (`error:` / `… while calling the 'throw' builtin` / position / `error: boom`) as far as
  mise-pkg knows the frames. Frame text that mise-pkg cannot produce is left out, and the
  last line, the error itself, always matches.

Mapping and gaps:

- **Attribute evaluation (jdix-nix-eval).** The public API resolves installables to
  derivation closures (`resolve_installable_at_with_sources`) and evaluates plain
  expressions (`evaluate`, `evaluate_output`), but cannot evaluate an arbitrary attribute
  of a locked flake with its full input graph. jdix needs
  `verified::evaluate_attribute(lock, root, root_dir, inputs, system, attr_path, apply, options) -> Printed`.
  It walks the search order, forces the value to the depth printing needs, and returns a
  tree that keeps what `Value` throws away: floats, paths, derivations (as `.drv` and
  `outPath`), functions with their position, and the shared-value marker for
  `«repeated»`. The internal evaluator has floats (`eval.rs`). That tree is a separate
  `Printed` type. The public `Value` stays as it is: it derives `Eq`, which `f64`
  cannot, and derivation arguments never take a float.
- `--expr` and `-f` map to `evaluate` with `CompatibilityTarget::Nix2_36`, extended with
  an `impure_env` option for `--impure`.
- Error frames: `Error::At` carries the innermost position. Upstream's `…` trace lines
  need the evaluator to keep a frame stack. Until it does, jdix prints only the final
  line and the position it knows.

### `flake metadata`

```text
jdix flake metadata [flake-ref] [--json]
```

Recorded text output for a clean Git flake:

```text
Resolved URL:  git+file:///work/fx
Locked URL:    git+file:///work/fx?ref=refs/heads/main&rev=<rev>
Description:   jdix observation fixture
Path:          /nix/store/<hash>-source
Revision:      <rev>
Revisions:     2
Last modified: 2026-12-19 19:14:45
Fingerprint:   <64 hex>
Inputs:
└───dep: git+file:///work/dep?ref=refs/heads/main&rev=<rev> (2026-12-19 19:14:45)
```

- Labels are padded to 15 columns. `Description`, `Revision` and `Revisions` are left out
  when not known (a `path:` flake has none). `Last modified` is `%Y-%m-%d %H:%M:%S`.
  The container ran in UTC, so whether upstream uses local time is not settled. jdix
  uses local time, and the suite runs both with `TZ` set to check. Nested inputs draw a tree with `├───`, `└───` and `│   `, and a
  `follows` input prints `follows input '<path>'`.
- A dirty tree prints neither `Revision` nor `Revisions`, and `--json` has
  `dirtyRevision` and `dirtyShortRev` (`<rev>-dirty`, `<short>-dirty`).
- `--json` keys, sorted: `description`, `dirtyRevision`, `fingerprint`, `lastModified`,
  `locked` (with `"__final":true`), `locks` (the whole lock file), `original`,
  `originalUrl`, `path`, `resolved`, `resolvedUrl`, `revCount`, `revision`, `url`.
- **Fingerprint.** Upstream's fingerprint is a SHA-256 whose input is not documented and
  cannot be derived from black-box runs. jdix prints its own: SHA-256 over the locked
  root's `narHash` and the lock file bytes. It is stable for the same inputs, but it
  never equals upstream's. Tools that compare fingerprints across jdix and Nix will see
  a difference. This is listed as an unsupported case.
- `Path` is the logical source path, computed from the NAR hash with
  `LargeSource::source_path`. Nothing is written to a store.

Mapping: snapshot and Git metadata as for `build`, then the root and lock JSON. No
evaluation besides reading `description`, a literal in `flake.nix`. Gap: reading
`description` needs a small accessor next to `requests_submodules` in
`jdix_nix_eval::verified`, which already parses the manifest literally.

### `flake show`

```text
jdix flake show [flake-ref] [--json] [--all-systems] [--legacy]
```

Recorded tree (first line is the locked URL):

```text
git+file:///work/show?ref=refs/heads/main&rev=<rev>
├───apps
│   └───x86_64-linux
│       └───x: app: app desc
├───checks
│   └───x86_64-linux
│       └───c: derivation 'c'
├───formatter
│   └───x86_64-linux: package 'fmt'
├───hydraJobs
├───legacyPackages
│   └───x86_64-linux omitted (use '--legacy' to show)
├───nixosModules
│   └───default: NixOS module
├───other: unknown
├───overlays
│   └───default: Nixpkgs overlay
├───packages
│   ├───aarch64-darwin
│   │   └───a omitted (use '--all-systems' to show)
│   └───x86_64-linux
│       └───a: package 'a-1'
└───templates
    └───default: template: a template
```

- Kinds: `package '<name>'` (packages, formatter), `development environment '<name>'`
  (devShells), `derivation '<name>'` (checks), `app: <description>` or
  `app: no description`, `NixOS module`, `Nixpkgs overlay`, `template: <description>`,
  `unknown` for anything else.
- Other systems print `<attr> omitted (use '--all-systems' to show)`. `legacyPackages`
  prints `<system> omitted (use '--legacy' to show)`.
- `--json` is one line: derivations are
  `{"description":"<meta.description or empty>","name":"<name>","type":"derivation"}`,
  apps `{"description"?,"type":"app"}`, modules `{"type":"nixos-module"}`, overlays
  `{"type":"nixpkgs-overlay"}`, templates `{"description","type":"template"}`, and
  others `{"type":"unknown"}`. Omitted items are `{}`. Each omission is also a warning
  on stderr, such as `warning: packages.aarch64-darwin.a omitted (use '--all-systems' to show)`.

Mapping and gap: `flake show` needs to walk the outputs without building anything and
without forcing whole package sets. It uses the same `evaluate_attribute` entry point
with a jdix-supplied classifier expression, which is fixed text in jdix that only uses
`builtins.attrNames`, `isAttrs`, `isFunction` and `x.type or null`. It forces
`name` and `meta.description` only for the selected system, so other systems and
`legacyPackages` are never evaluated.

### `flake lock` and `flake update`

```text
jdix flake lock [flake-ref] [--override-input <input> <ref>]
jdix flake update [input...] [--flake <flake-ref>]
```

- `lock` adds missing inputs and keeps the existing ones. `update` re-resolves all inputs,
  or only the named ones.
- Lock file format: version 7; `nodes` with `root`; each input node has `locked`,
  `original`, and `inputs` when it has its own; `flake: false` for non-flake inputs;
  `follows` as a list path. Written with 2-space indentation, keys sorted, and a
  trailing newline, byte for byte as upstream writes it. The recorded files are the test
  oracle.
- stderr on creation:

  ```text
  warning: creating lock file "/work/fx/flake.lock":
  • Added input 'dep':
      'git+file:///work/dep?ref=refs/heads/main&rev=<rev>' (2026-12-19)
  ```

  On update: `warning: updating lock file "<path>":`, then
  `• Updated input 'dep':`, the old URL, and `  → '<new url>' (<date>)`. A trailing
  space follows `":` on the first line when creating, and not when updating, as
  upstream prints them. Other change kinds (removed inputs, `follows`) were not
  recorded. The differential suite pins them.
- A lock file that Git does not track, new or not: the shim adds it to the index without
  its contents, as `git add --intent-to-add` does and as Nix 2.36.1 does, so that the next
  command reads it. A tracked or ignored file, and a `path:` reference, leave the index
  alone. When the index cannot be changed, the lock file is still written and the command
  fails. `jdix lock` and `jdix update` do not change the index. They warn and print the
  `git add` command instead, and the shim does so for an ignored file. The shim uses gix, so it runs no Git hook and reads ignore rules from
  the repository only, not from the user's Git configuration.
- No change: nothing printed, file untouched.
- `update <name>` for an unknown input: `warning: '<name>' does not match any input of this flake`, exit 0.
- `--override-input` with `lock` writes the override into the file as Nix 2.36.1 does: only
  `locked` is from the override, and `original` stays what `flake.nix` declares. A later
  `lock` without the option keeps it, and `update` of that input drops it.
- Commands that evaluate a flake use such a lock and print one warning for each replaced
  input, then their number if there are several. Nix prints none. Hosts are never
  shortened. `jdix mcp` adds the warnings to a tool's answer as a second text and in
  `_meta`. The library refuses such an input until its caller accepts it. Trust of a
  project covers whatever it contains, so it covers another locked source too, but the
  warning still appears. With `strict-trust`, a yes is to the exact code, so code from
  another source asks again.
- A flake below the root can have an input of its dependency follow another one, while the
  lock has a pin there. Overriding the dependency leaves one in Nix 2.36.0 and jdix. Like
  Nix, commands use the pin, and they print one warning with the `jdix update` command that
  locks the `follows`. This needs a complete pin whose `original` is what the dependency
  itself declares. If the dependency can't be read, or the root's `flake.nix` has the
  `follows`, the lock is refused. Only the declarations of the inputs show such a pin, so
  the evaluation is never saved. The library refuses it until its caller accepts it.
- A dirty Git tree prints the dirty warning first.
- The flake directory is locked (`flock`) from reading `flake.lock` to replacing it. The
  new file is written to a temporary file, synced and renamed over the old one, keeping its
  mode. A lock file that changed during resolution is not overwritten.
- Every `follows` must lead to an input, without a cycle, and a lock larger than the
  4 MiB jdix reads back is refused before anything is written.
- Removing a nested override (`inputs.dep.inputs.child.url`) keeps its pin until
  `flake update dep`, as Nix 2.36.1 does: the v7 lock cannot tell an overridden pin from
  the input's own.
- An absolute `path:` or `git+file:` input is resolved only if the user names it: in the
  top-level local flake, in a flake that this one names by a local path, or with
  `--override-input`. A flake at a relative path belongs to the flake that names it.
  The path never leaves the source of that flake, also not through a link, and its lock
  entry is made from the declaration, not from an older entry. If the flakes above name
  the path for another place than the entry does, the input is resolved again. Nix 2.36.0
  can keep the entry of a dependency's lock there.
  One that a downloaded flake or its `flake.lock` names is refused
  before the path is opened. Nix 2.36.0 accepts it. An entry that the current lock of the
  user's own flake already has is kept until that input or one above it is updated:
  updating `mid` also resolves `mid/x` again, and can refuse it.
- Every command that evaluates a flake named by URL refuses it if its own `flake.lock` has
  an absolute local path, also in a complete and pinned entry, unless `--override-input`
  replaces that input. The check comes before anything opens that path. With
  `--override-input`, other inputs may be fetched first. The
  exception is nixpkgs as the exact `/nix/store/<hash>-source` path that its `narHash`
  gives: its contents come from the source cache or a signed binary cache, and the path is
  never opened.
- jdix never fetches the global registry (see [Flake references](#flake-references)).
  Upstream's `flake prefetch` did, and failed offline even for a `git+file` reference.

Mapping and gaps: mise-pkg has no lock resolution. mise only consumes locks
(`LocalFlake::fetch_with`), and `locked_inputs::reconcile` only checks a lock against
declarations. Phase 1 adds a lock resolver, either in `jdix-nix-eval`'s
`locked_inputs` or a new `jdix-nix-build` module:

- Parse declarations from `flake.nix` with the existing literal reader
  (`check_declarations`, `locked_inputs::reconcile`). That includes `url`, attribute-set
  forms, `flake = false` and `follows`.
- Resolve each reference through a caller-supplied transport:
  - `github:` via smart HTTP `info/refs` to get the commit for a branch or tag, and
    the commit's committer time for `lastModified`;
  - `git+file` and `git+https` via gix, giving `rev`, `revCount`, `lastModified` and
    `ref`;
  - `path:` from the directory, giving `lastModified` from the newest mtime;
  - tarballs by download.
- Compute `narHash` from the fetched tree with `jdix_store::source::nar_from_directory`
  or the archive NAR the source cache already makes.
- Recurse into input flakes' own locks, as upstream does.
- Diff old and new locks for the messages above.

### `flake prefetch`

```text
jdix flake prefetch <flake-ref> [--json]
```

- stderr without `--json`:
  `Downloaded '<locked url>' to '/nix/store/<hash>-source' (hash 'sha256-...').`
- `--json` on stdout: `{"hash":"sha256-...","locked":{...},"original":{...},"storePath":"/nix/store/<hash>-source"}`.
- The store path is logical. jdix keeps the tree in its source cache, keyed by the NAR
  hash, and does not put it in the object store.

Mapping: the lock resolver's fetch step for one reference, then `source_path`.

### `path-info`

```text
jdix path-info [installable...] [-r|--recursive] [-s|--size] [-S|--closure-size] [-h|--human-readable] [--json [--json-format 1|2]]
```

- Plain: one path per line. An installable that is not built still prints its output
  path; upstream printed the path of the unbuilt `.#fail`. A store path that is not in
  the store fails: `don't know how to build these paths:` / the path, then
  `error: path '<path>' is not valid`, exit 1.
- `-r`: the closure in reference order, dependencies first.
- `-s`/`-S`: tab, then the NAR size or closure size right-aligned in 11 columns
  (`\t     279592`, `\t   38515520`). With `-h`, `%6.1f <unit>` with KiB, MiB or GiB
  (`\t 197.5 KiB`). With `-r`, paths are padded to the longest.
- `--json` without `--json-format` warns
  `warning: '--json' without '--json-format' is deprecated; please specify '--json-format 1' or '--json-format 2'. This will become an error in a future release.`
  and prints format 1.
- Format 1: `{"<path>":{"ca":null,"deriver":"<drv>","narHash":"sha256-...","narSize":<n>,"references":[...],"registrationTime":<s>,"signatures":[...],"storeDir":"/nix/store","ultimate":<bool>,"version":1}}`.
- Format 2: `{"info":{"<hash>-<name>":{... paths as base names ...,"version":2}},"storeDir":"/nix/store","version":2}`.
- `ultimate` is true for locally built objects, false for substituted ones. `signatures`
  are the narinfo signatures jdix verified.

Mapping: jdix's store metadata (`jdix_store::metadata`), which records the
authenticated narinfo fields, plus the relocation receipt for host paths. Paths in the
output are logical `/nix/store` paths, since `path-info` reports identities.
`registrationTime` is when jdix installed the object.

Gap: the metadata records must keep `deriver`, `signatures` and `registrationTime`. Today
`jdix_store::Object` keeps the path, NAR hash, size and references.

### `store gc`

```text
jdix store gc [--dry-run] [--max <bytes>]
```

- stdout: `<n> store paths deleted, <size> freed`, or with `--dry-run`
  `<n> store paths would be deleted`. Sizes use the `-h` format.
- stderr: `finding garbage collector roots...`, then `deleting garbage...` and one
  `deleting '<path>'` per object, then `deleting unused links...`. `--max <n>` stops once
  at least `n` bytes are freed, after printing `deleted more than <n> bytes; stopping`.
- Old local builds in `<root>/local` are not store paths, so stdout doesn't count them.
  stderr says `<n> old local builds deleted, <size> freed`, or with `--dry-run`
  `<n> old local builds would be deleted too, <size> freed`. With `-v`, `--dry-run`
  lists them. They go after the store paths, and `--max` counts both. Builds of jdix 1.5
  or earlier stay, and one line says how many there are, their size and what deletes them.
- Upstream rejects extra arguments (`error: unexpected argument '<arg>'`) and `--json`.
  jdix does the same.
- Paths printed are the logical paths of the objects removed.

Mapping: `jdix_store::gc::Registry`: `plan` over jdix's roots (result links,
profiles and the registry's own leases), then reclaim. A root whose link no longer exists,
is not a symlink, or no longer points into the store is retired: its record is dropped at
the end of a real collection, never by `--dry-run`, which changes nothing. A root link
that cannot be read for another reason (such as permission) stops collection with an
error rather than counting as retired. Registering a root takes the store-wide lock
shared and requires its target to exist; each deletion takes that lock exclusively and
reads the roots again first, so a root registered after the scan still protects its
prefix.

A prefix in use is never collected, root or not. Every jdix process holds a shared
`flock` on each prefix it creates or uses until it exits. Before it execs a program
(`run`, `shell`, `develop`), it starts a detached helper, outside the program's process
tree and process group, that takes its own shared locks on the same prefixes and holds
them until that pid exits. jdix keeps its own locks until the helper reports that it
holds them, and only then execs; its lock descriptors are close-on-exec, so the program
inherits no lock and cannot drop one by closing its descriptors. jdix waits for exactly
one outcome: the helper's ready report, or the end of its output (it exited, or could not
take a lock). Any outcome but the report, or a helper that cannot start, means the program
runs anyway, without that protection, and jdix warns that `store gc` may remove what it
uses. The helper writes and flushes the report only once it holds every lock, and it
exits only after that pid has, so a report always means held locks; a helper killed
later ends the protection, as killing a jdix that holds its own locks would. Creating a prefix holds a store-wide lock
shared; collection holds it exclusively while it picks, and skips any prefix it cannot
lock exclusively without waiting.

Builds, downloads and relocations take an exclusive `flock` on `<root>/runtime`, one at a
time. A command that finds it taken first looks for a finished result without it. It
takes the shared lock on the prefix, reads the record that names the prefix after that,
and makes every check that it would make with the lock. It writes nothing but the date of
the prefix. The prefix lock keeps the prefix, and with it the list of the shared files that
it uses, so collection keeps those too. The signed objects and the directory of a local
build are only needed for the check. If one is removed or replaced meanwhile, or
anything else is missing or different, the command waits for the lock and starts
again. As it leaves no note of its use in the directory of a local build, collection
can keep one build too many until the next command leaves one.

## `nix.conf`

jdix reads, in order (later wins, as upstream), and never writes:

1. `$NIX_CONF_DIR/nix.conf`, default `/etc/nix/nix.conf`;
2. `nix/nix.conf` under each `$XDG_CONFIG_DIRS` entry (default `/etc/xdg`), lowest
   priority first;
3. `$XDG_CONFIG_HOME/nix/nix.conf` (default `~/.config/nix/nix.conf`);
4. `$NIX_USER_CONF_FILES`, a colon-separated list that replaces 2 and 3 when set;
5. `$NIX_CONFIG`, as file contents;
6. `--option` and the dedicated flags.

Syntax: `name = value`, `#` comments, `include <path>` and `!include <path>` (the latter
ignores a missing file), and the `extra-` prefix, which appends instead of replacing.

| Setting | Use |
|---|---|
| `substituters`, `extra-substituters` | Binary caches in order. `https://` and `file://` URLs. Other schemes warn and are skipped. An empty list makes every lookup a miss, so everything is built locally. A cache that fails (network or server error) passes to the next; its error is reported only if no later cache supplies the object. A signature or verification failure stops at once, except for a fixed-output root: if its cache entry can't be used, a warning says why and it is fetched from its source. The same goes for any other fixed output if the entry's NAR hash already shows that it is not the pinned one. A cached package that needs such an output is built instead. |
| `trusted-public-keys`, `extra-trusted-public-keys` | Ed25519 keys `name:base64`. A narinfo is accepted only with a valid signature from one of these. An empty list trusts nothing: every signature is refused. |
| `require-sigs` | `true` only. `false` is refused with an error, since every object in jdix's store must be authenticated. |
| `accept-flake-config` | The nixConfig trust decision. |
| `experimental-features`, `extra-experimental-features` | Ignored. |
| `max-jobs`, `cores` | [Parallelism](#parallelism). `max-jobs = 0` forbids local builds, as `--no-build` does. A flake's package that only a local build can provide is refused, even if an earlier run built it. Anything that needs no build still works, such as a download from a cache or by pinned hash, a store path named directly, or a development environment that jdix kept. |
| `warn-dirty` | `false` suppresses the dirty warning. |
| `system` | Default for `--system`. |
| `bash-prompt`, `bash-prompt-prefix`, `bash-prompt-suffix` | Interactive `develop`. |
| `connect-timeout`, `stalled-download-timeout` | HTTP timeouts. |
| `access-tokens` | Whitespace-separated `scope=token` entries, as upstream: a scope is a host (`github.com`, port included when given) or a host and path prefix (`github.com/ORG` or `github.com/ORG/REPO`), and a host may appear more than once. For an HTTPS request, `jdix-flake` uses the first host entry whose host equals the request URL's host exactly, and sends it in the form the forge expects: for GitHub, `Authorization: Bearer <token>`; for GitLab, a `PAT:<token>` value as `PRIVATE-TOKEN: <token>` and an `OAuth2:<token>` value as `Authorization: Bearer <token>`. The token goes to its configured host and port even when the lockfile chose the URL, so a locked plain `https` file or tarball on that host gets it too. The same holds for a URL that evaluated code chose, as with `builtins.fetchTarball`, so an untrusted flake can make requests to that host with the token. Hosts on a private network are not blocked. Path scopes are not implemented yet, and an entry whose scope has a path is ignored. Once they are, the entry whose path is the longest whole-segment prefix of the request's repository path is to win. Never sent to another host or port, never forwarded on a redirect, never logged and never written to a lock or a cache. Gap 14, jdx/jdix#515. |
| `netrc-file` | Not read in phase 1. A private source fails with the server's status. Gap 14. |

#### Parallelism

`max-jobs` limits how many derivations build at once, and `cores` is what each builder
gets as `NIX_BUILD_CORES`. A derivation starts once everything it depends on is built.
Fixed-output downloads are not builds: they run one at a time, and beside the builds when
several of those can run at once. With one job, or a single build, everything runs in
graph order. After a failure no other build starts, and those already running finish.

Upstream defaults to `max-jobs = 1` and `cores = 0`, one build with every CPU. jdix
shares the same CPUs between several builds. Without either setting, jobs times cores is
never more than the CPUs. A setting is always used as it is, so either one can ask for
more than that:

| Set | Jobs | Cores |
|---|---|---|
| Neither | Half the CPUs, at least 1 and at most 8 | CPUs / jobs |
| `max-jobs` | As set | CPUs / jobs, at least 1 |
| `cores` | CPUs / cores, at least 1 and at most 8 | As set |
| Both | As set | As set |

There are never more jobs than derivations to build, so a lone build gets every CPU
unless `cores` is set. The limit of 8 bounds memory and disk use on large hosts. Neither
setting is part of a derivation, a recipe ID or a receipt, so changing one never causes a
rebuild. Builds without a sandbox always run one at a time.

Any other setting is ignored, with `warning: jdix ignores the setting '<name>'` at
`-v` and above, so a shared `nix.conf` does not spam every command.

Single-user note: upstream ignores substituters that are not in `trusted-substituters`
for a client that is not a trusted user of a multi-user daemon. jdix has no daemon. The
store is the user's own, so the user's configuration is applied as written. With the
shared real `/nix/store` (jdx/jdix#463), only the system `nix.conf` is read for substituters
and keys, because a shared store needs the trust of every user of it. There, "system"
means a fixed path whose contents the caller cannot choose: `/etc/nix/nix.conf` itself,
never `$NIX_CONF_DIR`, `$NIX_CONFIG`, `--option` or a user file. It and every file it
includes must be owned by root and writable by no one else, along with each directory
above them. A symlink anywhere on those paths (NixOS links `/etc/nix/nix.conf` into
`/etc/static`) is followed. The link itself must be owned by root, and the directory
holding it is checked as above; its own mode bits mean nothing (Linux and macOS report
`0777`) and are not checked. Its target, and every directory above the target, are then
checked the same way. jdix walks each path one component at a time with
`openat(O_NOFOLLOW)`, checks every directory and link it reaches, and reads the file
from the descriptor it checked, so nothing can be swapped between the check and the
read. Otherwise jdix substitutes nothing into the shared store and says which file
failed the check.

Gaps:

- `jdix_store::Client` is "a single named Ed25519 trust anchor". It has to accept a
  set of keys and report which one verified a narinfo (for `path-info --json`).
- mise's substitution transport fetches one origin (`cache.nixos.org`). jdix needs an
  ordered list with fallthrough on a narinfo 404, and `file://` caches, which the CI
  fixtures use.

## nixConfig in a flake

A flake's `nixConfig` is never applied without an explicit trust decision. Upstream's
recorded behavior without one, for each setting it does not consider safe:

```text
warning: ignoring untrusted flake configuration setting 'extra-substituters'.
Pass '--accept-flake-config' to trust it
```

The second line has no `warning:` prefix. In the same run, `bash-prompt` produced no
warning, so upstream applies prompt settings without asking. Bash expands parameters,
commands and arithmetic in `PS1`, so a prompt value can run code as the user. Bash also
decodes prompt escapes before it expands, so `\044`, or the short `\44`, becomes `$`
and `\140` a backquote. Bash also joins `bash-prompt-prefix`, `bash-prompt` and
`bash-prompt-suffix` in that order, so an escape can be split across them: `\4` in the
prefix and `4` in the prompt decode to `$`. jdix therefore judges the joined `PS1`, and
each of the flake's values on its own as well. A piece the flake leaves to the user
(nix.conf's value, or the inherited `PS1` when no `bash-prompt` is set) counts as
unknown text: it can complete an escape the flake starts, and the user's own prompt
never makes the flake's untrusted. Unknown text can also end in `$` or `\$`, as `\w\$`
does, so flake text right after it must not start with `(`, `{` or `[`, which would make
`$(`, `${` or `$[`. Nor may it start with an escape that inserts host text, such as `\u`
(a user name), `\h` or `\W` (a directory's own name), which could start with one of
those: only `\[`, `\]`, `\e`, `\a`, `\n` and `\r` may come first. It can end in a
backslash or in an unfinished numeric escape, and Bash reads up to three octal digits,
so that text must not start with an octal digit at all: `x\4` then `4(id)` is `\44(id)`,
and `x\04` then `4(id)` is `\044(id)`; both decode to `$(id)`. A user prompt that leaves
`$(` or a backquote open is already broken and is not guarded. A prompt is inert only if every backslash starts
one of the display escapes `\u`, `\h`, `\H`, `\w`, `\W`, `\n`, `\r`, `\e`, `\a`, `\[`,
`\]`, `\\`, `\t`, `\T`, `\@`, `\A`, `\d`, `\j`, `\l`, `\s`, `\v`, `\V`, `\!` and `\#`,
there is no other `$` and no backquote, and `\$` comes only before the end or a space,
so the usual `\$ ` ending stays inert. Inert prompts apply without asking. Anything else,
including any numeric escape and `\D{...}`, applies only with `--accept-flake-config`
for that run and is never recorded: the `nix-config` grant pins caches and keys, not
prompts.

jdix's decision, in order:

- An explicit refusal, `--no-accept-flake-config` or
  `--option accept-flake-config false`: ignore, with upstream's warning. A remembered
  answer or a prompt cannot override it.
- `--accept-flake-config` or `accept-flake-config = true`: apply.
- A `nix-config` grant for the project that covers every substituter and key the flake
  asks for: apply them. The grant lives in the store that mise shares (jdx/jdix#479,
  Part 3), so a grant made by `mise trust` or `jdix trust` counts here.
- Otherwise, when stdin and stderr are both terminals: show each URL and key and ask
  once. `y` records a `nix-config` grant pinned to exactly that set and applies it. `n`
  ignores the settings for this run and records nothing. The prompt was not recorded
  (the recordings had no terminal), so the wording is jdix's own. jdix never reads or
  writes Nix's `trusted-settings.json`.
- Otherwise: warn as upstream and ignore.

`--accept-flake-config` applies the settings for this run only and records nothing, as
upstream. The native CLI has no such flag: `jdix trust --allow nix-config=sha256:<digest>`
records the grant instead.

Only `substituters`, `extra-substituters`, `trusted-public-keys`,
`extra-trusted-public-keys` and the three prompt settings can be applied. Others warn
`warning: jdix ignores the flake configuration setting '<name>'`. Applied substituter
keys extend `trusted-public-keys` only for this command. A flake key that does not parse
trusts nothing and, as upstream, fails nothing.

With the shared real `/nix/store`, a flake's cache settings are never applied, whatever
the decision: admission to a shared store needs keys that the system `nix.conf`
authorized, and a key scoped to one command cannot undo an object it admitted.

Gap: `jdix_nix_eval` accepts only a fixed set of `nixConfig` names and fails the
evaluation on any other ("unsupported"). Phase 1 adds the settings above, as literals
only, and settings that cannot change evaluation (`warn-dirty`, `max-jobs`, `cores`,
`keep-going`, `keep-outputs`, `keep-derivations`, timeouts, `fallback`, `log-lines` and
the like) with a literal string, integer or boolean value. Those reach jdix's
`ignores the flake configuration setting` warning without being evaluated. Settings that
could change evaluation (`pure-eval`, `allow-unsafe-native-code-during-evaluation`
and any name not on the list) still fail it. `allow-import-from-derivation` takes a
literal `true` or `false`: jdix obeys a `false` without asking, because it only takes
something away, and a `true` changes nothing. This is about the flake that a command names. The `nixConfig` of its locked inputs is
ignored whatever it has, without a question or a warning, as in Nix 2.36.0. So is that of
a flake that `builtins.getFlake` loads, but its values must be literals.

## direnv `use flake`

direnv 2.37's stdlib (MIT) runs exactly:

```sh
nix --extra-experimental-features "nix-command flakes" print-dev-env --profile "$(direnv_layout_dir)/flake-profile" "$@"
nix --extra-experimental-features "nix-command flakes" profile wipe-history --profile "$(direnv_layout_dir)/flake-profile"
```

and `eval`s the first command's stdout. With the `nix` symlink, jdix must accept the
global flag before the subcommand, `print-dev-env --profile`, and
`profile wipe-history --profile`. The demo in PR 2 runs this with no Nix on the machine.

## How the contract was recorded

Every output above came from upstream Nix 2.36.1 in the `nixos/nix` container on bamboo,
as the `jdx` user, with no credentials. That was before jdx's rule for third-party code
(see [Testing](#testing)); new recordings follow the rule:

- offline (`--network none`): a fixture flake with a `git+file` input, packages
  (including multi-output, failing and exit-3 programs), apps, a dev shell and `lib`
  values; 104 cases covering build, run, shell, eval, metadata, show, lock, update,
  prefetch, path-info and gc;
- online: a flake pinned to nixpkgs `dd3cfcaf` with `hello` and a `mkShell`; 41 cases
  covering substitution, `print-dev-env` and `--json`, `develop`, prefetch of `github:`,
  `git+file` and `path:`, nixConfig trust, and registry `nixpkgs#hello`;
- a third run of 38 cases: the direnv sequence, `flake show` for every output kind,
  eval printing edge cases and path-info sizes.

PR 2 checks in the recording script and the fixtures under
`crates/jdix/tests/differential/`. It runs the same cases against upstream
and jdix and compares stdout, stderr and exit status after normalising store hashes,
dates, temp paths and the rootless prefix. Each mismatch becomes a regression case or a
documented unsupported case.

## Testing

- **CI (Buildkite, synthetic, offline).** A fixture flake, and a `file://` binary cache
  built at test time and signed with a test key listed in a test `nix.conf`. The tests
  run every phase-1 command end to end against the built `jdix` binary, invoked both as
  `jdix` and through a `nix` symlink, with an isolated `HOME` and XDG directories. No
  builder runs: every package is substituted from the signed cache, and the tests also
  check that a bad signature, a tampered NAR and an uncached offline source fail closed,
  while an offline cache miss with cached sources builds locally. Dev
  shells need a real stdenv, so CI covers them only through unit tests; the differential
  suite and the direnv demo cover them end to end.
- **Third-party code.** Upstream Nix, real projects' flakes, their dev-shell hooks and
  their tests run only on `elm-e2e` (x86_64 Linux) or `dogwood-e2e` (aarch64 Linux),
  which are rented, off the home network and hold no credentials, or on macOS in a
  throwaway tart VM on jdx-mini-m4 that is deleted after the run. Never on cedar, bamboo
  or a Mac host. Only results come back, as text or JSON. jdix's own tests and synthetic
  fixtures run anywhere. jdx/ci-fleet's README has the full policy.
- **Differential (`elm-e2e`/`dogwood-e2e`, not CI).** `crates/jdix/tests/differential/run.sh`
  runs one case list twice, in two containers over identical `/work` fixtures: upstream
  in `nixos/nix:2.36.1`, and jdix as `nix` in plain Ubuntu with no Nix. The upstream side
  first publishes the synthetic packages to a signed `file://` cache that the jdix side
  trusts. It compares stdout, stderr and exit status, rewriting only jdix's private
  store paths, and fails on any difference that `expected.txt` does not explain.
- **Native CLI.** The same CI fixtures run every native verb, with `--json` output
  checked against fixed values, and `jdix trust` against a temporary `JDIX_TRUST_DIR`.
  The native face has no upstream to compare with.
- **direnv demo.** A clean container or user with no Nix, `jdix` on `PATH` as `nix`, a
  nixpkgs `mkShell` flake and an `.envrc` with `use flake`. `direnv exec . hello` must
  run the dev shell's `hello`.

## Known differences

Measured with the differential suite and the recorded cases. Each one is listed in
`tests/differential/expected.txt`, or covered by a regression test, or both.

- Realised paths are private (`~/.jdix/<id>/r/<alias>`), as [Store and paths](#store-and-paths)
  describes, so `--print-out-paths`, `result` targets and `PATH` differ by design.
- `flake metadata` has no `Fingerprint` line and no `fingerprint` key (gap 12).
- Evaluation errors lack upstream's `… while calling the 'throw' builtin` trace lines
  and the source excerpt under `cannot convert a function to JSON` (gap 7).
- `print-dev-env`: `LINENO` differs, `NIX_CFLAGS_COMPILE` keeps `-frandom-seed=out`
  where upstream has the output hash prefix, `dontAddDisableDepTrack` is missing and
  `noBrokenSymlinksHookInstalled` is extra. None of these changes the shell.
- `NIX_STORE` of a dev shell is jdix's root, or the directory with its inputs if the shell
  has its own copy of them. It is not exported, since Nix would use it as its store
  directory. On macOS, dev shells with structured attributes, `passAsFile` or a reference
  graph are refused there.
- A downloaded flake cannot name an absolute local path as an input, as
  [`flake lock` and `flake update`](#flake-lock-and-flake-update) describes. An absolute
  `path:` input of the user's own flake can be locked but not evaluated yet. Remote inputs
  are fetched over HTTPS.
- Substitution is quiet: jdix does not print upstream's `these N paths will be fetched
  (...)` and `copying path '...' from '...'...` progress lines, in `build` or in
  `path-info` of an output that is not realised.
- In the differential suite, jdix's dev-shell cases run in a default Docker container,
  where Bubblewrap cannot mount `/proc`. They are expected to differ there and are
  checked on the host instead, through the direnv demo and the recorded cases.

## Gap summary

| # | Gap | Where | Needed by |
|---|---|---|---|
| 1 | Orchestration (snapshot plus Git metadata, input transport, source cache, substitute-then-build, relocation, roots) exists only in mise | `jdix-flake` | all |
| 2 | HTTP transport for a standalone binary | `jdix-http` | all network |
| 3 | Several substituters and trusted keys, `file://` caches | `jdix-store::Client` | build, run, shell, develop |
| 4 | Dev-shell environment capture | `jdix-nix-build::DevShellPlan` | print-dev-env, develop |
| 5 | Host relocation of the dev-shell closure and the path map | `jdix-nix-build`, `jdix-relocate` | print-dev-env, develop |
| 6 | Evaluate an attribute path with printable values (floats, paths, functions, derivations, `«repeated»`) | `jdix-nix-eval` | eval, flake show |
| 7 | Error frame trace | `jdix-nix-eval` | eval errors |
| 8 | Lock resolution and lock diff | `jdix-nix-eval` or `jdix-nix-build` | flake lock, update, prefetch |
| 9 | `nixConfig` cache and prompt settings as literals | `jdix-nix-eval` | nixConfig |
| 10 | Several outputs per installable (`^out,dev`, `^*`) | `jdix-nix-build` | build |
| 11 | `deriver`, `signatures` and `registrationTime` in store metadata | `jdix-store` | path-info |
| 12 | Upstream's flake fingerprint | none | flake metadata (unsupported) |
| 13 | Global flake registry | none, by design | registry refs other than `nixpkgs` |
| 14 | `access-tokens` scoped per host; `netrc-file` | `jdix-flake` | private sources |
| 15 | Shared trust and grant store | `jdix-trust` (jdx/jdix#479) | `trust`, `dev`, nixConfig |
| 16 | `--deny-*` sandbox for host commands | `jdix-nix-build` sandbox | `dev`, `x`, `run` |

## Decisions

jdx answered the design's open questions on 2026-12-19:

1. **TLS.** ISC is allowed, for rustls in jdix. `deny.toml` lists it with that note, and
   `jdix-http` uses rustls with the `ring` provider. jdix does not shell out to
   `curl`. Every download is still checked against a narinfo signature or a `narHash`,
   except lock-time ref resolution, which upstream also trusts on first use.
2. **Orchestration.** It lives in `jdix-flake` from the start, not in the CLI crate,
   and mise moves onto it later (see [Crate layout](#crate-layout)).
3. **`--version`.** As `nix`, exactly `nix (Nix) 2.36.1`. As `jdix`,
   `jdix <version> (Nix 2.36 compatible)`. The compatible version is one constant.
4. **Two faces.** One binary: the native CLI as `jdix`, and the strict Nix 2.36 shim as
   `nix` or `jdix nix`. The native verbs are flat and shared with `mise nix <verb>`;
   there is no `jdix shell`; `build` makes no link without `-o`; sandboxing uses
   `--deny-net`, `--deny-write` and `--deny-all`; configuration is `jdix.toml` and
   `$XDG_CONFIG_HOME/jdix/config.toml`, plus `nix.conf`'s caches and keys.
5. **Trust.** One grant store with `mise trust` (jdx/jdix#479, Part 3) replaces
   jdix's `trusted-settings.json` and the per-invocation approval flags.
