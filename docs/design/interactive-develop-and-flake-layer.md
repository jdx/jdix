# Interactive `mise flake develop` and the flake shell as a mise env layer

Status: **accepted 2026-12-19.** jdx accepted all five recommendations in "What
jdx has to decide". Open questions 1–3 and 5–11 below are still open and
default to their recommendations until decided.
Scope: mise's Nix integration (jdx/mise draft stack `nix/01`–`nix/16`) and the
mise-pkg APIs it needs. References to mise source are to
`origin/nix/15-develop-go-proxy`. References to mise-pkg are to `main` at `d3f391d2`.

## The central question: `mise x --flake` or develop-only?

jdx, on 2026-12-19: "i know originally we discussed `mise x --flake`. i'm not
sure if that's better or not." This section compares the two shapes and
recommends one. Everything after it follows the recommendation.

### The two options

**A. Develop-only.**
- The flake shell has one ad hoc entry point, `mise flake develop`.
- A `mise.toml` key makes `mise x`, `mise run` and activation use the shell
  persistently.
- There is no way to apply a flake shell ad hoc to a single `mise x` or
  `mise run`, other than nesting: `mise flake develop -- mise run test`.

**B. One layer, selected four ways** (the lead's leaning):

| Scope | mise today, for tools | Flake shell under B |
|---|---|---|
| One command | `mise x node@24 -- cmd` | `mise x --flake[=.#name] -- cmd`, `mise run --flake[=…] task` |
| This shell session | `mise shell node@24` (sets `MISE_NODE_VERSION`) | `mise shell --flake[=…]` (sets `MISE_FLAKE`) |
| Persistent | `[tools] node = "24"` | `[flake] shell = "name"` |
| Every prompt | `mise activate` | `mise activate`, unchanged |
| Nix muscle memory | — | `mise flake develop [.#name]`, a thin alias for `mise x --flake=.#name --hook -- <launcher>` |

All of these resolve to one selection and run through one implementation:
evaluate, realize, make the inputs host-visible, capture, then compose at a
fixed position.

### How they compare

| Criterion | A: develop-only | B: one layer, four selectors |
|---|---|---|
| **Discoverability** | Good for Nix users (`develop` is what they type). mise users must find a separate subcommand. | Same for Nix users, because `mise flake develop` remains. mise users find `--flake` in `mise x --help` and `mise run --help`, next to the tool args they already use. |
| **Consistency with `x`/`shell`/`activate`** | Breaks the pattern. A flake env is the only mise env you can't get through `x` or `shell`. | Matches it exactly: ad hoc, session, persistent and prompt, the same four scopes as tools. `MISE_FLAKE` works like `MISE_NODE_VERSION`. |
| **Ad hoc CI use** | `mise flake develop -- mise run test` nests. The inner mise sees the flake env as *inherited* (layer 0), *below* outer tools. That differs from the persistent key's precedence, so one project gives two answers. | `mise run --flake test` gives the same precedence as the key. |
| **Trust prompts** | One place, develop. | Prompt wherever the user *names* the flake on the command line (`--flake`, `mise shell --flake`, develop). That is the same rule as today's `trust_check` prompt, which fires on explicit commands, and hook-env never prompts. Key-based use goes through the existing config trust (the key lives in a config file that must be trusted). |
| **Precedence** | Two rules: develop is flake-on-top, and the key is flake-under-tools. | One rule. A selector chooses *which* shell; it never moves the layer. This is how `mise x node@24` picks a node without moving node's place in `PATH`. |
| **Hook** | Simple: the hook runs in develop. | Needs a rule (below). The rule is still simple: the hook runs only with `--hook`, which `develop` implies. |
| **Code paths** | Develop has its own launch path, and the layer is a second path. | One path. Develop is the same path with `--hook` and a launcher. |
| **Surface area** | Smaller: one subcommand plus a key. | Larger: `--flake` on `x`, `run`, `shell` and `env`, `MISE_FLAKE`, and the key. It adds no new concepts, just one flag on existing commands. |
| **Flake-only projects, no `mise.toml`** | `develop` works. | `develop` and `mise x --flake` both work, because neither needs a config. |

### Testing the leaning

The leaning holds, with three corrections.

1. **"Applies it on top of the mise env" should be "at the flake layer's
   fixed position."**
   - If `--flake` put the flake on top, `mise x --flake -- go` would run the
     flake's `go`. Meanwhile `[flake] shell = "default"` plus `mise x -- go`
     would run mise's `go`. The same project would give two answers depending
     on how the flake was selected.
   - mise's own precedent decides it. CLI tool args and `MISE_<TOOL>_VERSION`
     change *what* is selected, never *where* it sits.
   - A user who wants the flake's toolchain over mise's uses
     `mise flake develop --flake-only`. That skips the mise layers entirely, as
     today's develop does.
2. **`mise flake develop` is `x --flake` plus two things:**
   - the hook (`--hook`, see below);
   - a launcher that runs the hook in bash and then `exec`s `$SHELL`, or
     opens `--bash` with stdenv's functions.

   So develop is `mise x --flake=REF --hook -- <launcher>`, not
   `mise x --flake=REF -- $SHELL`. It also sets `IN_NIX_SHELL=impure` and
   points output variables outside the checkout. That is still one code path:
   develop only picks the flags.
3. **`mise shell --flake` can never run the hook.** `mise shell` works by
   setting a variable (`MISE_FLAKE`) that the activated shell's hook-env reads.
   That hook-env may be zsh or fish, and it must not run code. So
   `mise shell --flake` applies the setup env, plus captured hook exports with
   `hook = "capture"`, and nothing more.

**The hook rule under B.** The hook runs only when the command line asks for
it: `mise flake develop` (implied, `--no-hook` to skip), or `--hook` on
`mise x` and `mise run`. It never runs from:
- the key alone;
- `MISE_FLAKE`;
- `mise shell`;
- `mise env`;
- activation.

This keeps "hooks only on explicit commands" literal. Typing `--flake` does
not by itself run project code on the host. Typing `--hook` or `develop`
does.

**The sandbox under B.**
- `mise x` already has a sandbox: `--deny-net`, `--deny-write`, `--deny-all`
  and friends (`src/cli/exec.rs`).
- Once the inputs are host-visible, `mise x --flake --deny-net --deny-write -- make`
  is the natural CI form. `mise flake develop --sandbox` can become an alias
  for it rather than a separate Bubblewrap path.
- Setup capture keeps using mise-pkg's sandbox either way.
- This is decision 4 below. Until it is decided, Part 1 keeps `--sandbox` as
  specified.

**Selection rules.**
- **Per command:** `--flake` replaces the key's selection for that command,
  and `--no-flake` turns it off.
- **In `mise run`:** a task's own `flake =` wins over `--flake`, because the
  task declares what it needs. `--flake` only sets the default for tasks that
  don't declare one.
- **`MISE_FLAKE`:** sits between the key and the CLI flag, like
  `MISE_<TOOL>_VERSION`.

### Recommendation

**B, with the corrections above.**
- It is one mechanism and matches mise's existing scopes.
- It gives one precedence rule however the flake is selected.
- It keeps `mise flake develop` for Nix users, and works with no
  `mise.toml`.

The extra surface is a flag on commands people already know, not a new
concept.

### What jdx has to decide (accepted 2026-12-19: all five recommendations)

1. **A or B.** *Recommendation:* B.
2. **Where an ad hoc `--flake` puts the layer.** Same position as the key
   (recommended), or on top of mise tools?
3. **Hook trigger.** Should it be explicit `--hook` on `x`/`run`, with
   develop implying it (recommended)? Or should `--flake` on the command line
   imply the hook too?
4. **Sandbox.** Should `mise flake develop --sandbox` fold into `mise x`'s
   existing `--deny-*` flags once inputs are host-visible, or stay a separate
   Bubblewrap/Seatbelt mode? *Recommendation:* fold it, after nix/18 shows the
   `--deny-*` flags cover the current tests.
5. **Which commands get `--flake`.** `x`, `run`, `shell` and `env`
   (recommended)? Or a subset, starting with `x` and `run`?

## Decision summary

0. **One layer, several selectors (option B above).** The flake shell is a
   single env layer at a fixed position. It is selected by
   `mise x`/`run`/`env --flake[=REF]`, `mise shell --flake`, `MISE_FLAKE`, or
   the `[flake]` key. `mise flake develop` is the same path with `--hook` and
   an interactive launcher.
1. **`mise flake develop` becomes a real dev shell.** With no command it opens
   an interactive shell, and with `-- cmd` it runs one command. Either way it
   runs on the **live checkout** with the user's TTY, stdin, network, `$HOME`
   and credentials, like `nix develop`. It is unsandboxed and inherits the
   environment, so it is impure. It runs the same way on Linux and macOS.
2. **The sandbox stays as `--sandbox`**, for CI and for reviewing a project you
   don't trust yet. It keeps today's behavior: a read-only checkout on Linux, or
   a disposable copy with `--sandbox=snapshot`, plus no network and a temporary
   home. `--snapshot` becomes `--sandbox=snapshot`.
3. **stdenv setup runs in the sandbox, once per shell, and its result is cached
   as data.** mise runs setup in the existing Bubblewrap or Seatbelt sandbox
   and records the exported variables (and, for bash, the functions). This
   captured environment is what both interactive develop and the mise env layer
   use. Package code never runs to compute an environment on `cd`.
4. **`shellHook` runs only when the command line asks for it, in an
   explicitly trusted project.** That means `mise flake develop` (`--no-hook`
   skips it) or `--hook` on `mise x`/`mise run`. Implicit trust never covers
   the hook, and the first run asks to approve the evaluated hook (see "Trust
   prompt"). It never runs from `hook-env`,
   `mise shell`, `mise env`, the `[flake]` key alone, `MISE_FLAKE`, or
   directory discovery. A project can opt into **hook capture**: an explicit
   develop records the variables the hook exported, and activation replays
   them as data. Variables that carry code (`BASH_ENV`, `LD_PRELOAD`,
   `PROMPT_COMMAND`, …) are never applied as data: only an explicit, trusted
   hook run applies them (see "Code-bearing variables").
5. **`$SHELL` by default, `--bash` for full `nix develop` parity.** The default
   runs the hook in bash with stdenv's functions defined, then `exec`s the
   user's `$SHELL` with the resulting exports. Functions and aliases are lost
   at that point, as with direnv. `--bash` starts an
   interactive bash with stdenv's functions (`genericBuild`, phases) and runs
   the hook in it.
6. **A trusted flake's dev shell is one layer of the mise environment**, opted
   into with a `mise.toml` key:
   ```toml
   [flake]
   shell = "default"   # devShells.<system>.default of the flake beside this file
   ```
   `mise x`, `mise run`, `mise env` and `mise activate`/`hook-env` then use it.
   A global setting, `flake.activate = true`, also activates flake-only
   directories that have no `mise.toml`.
7. **Precedence is fixed, from lowest to highest:**
   - the inherited env;
   - tools from outer configs (global and parent dirs);
   - the **flake shell**;
   - the project's `[tools]`;
   - every `[env]` (unchanged order);
   - `[packages]`, where mise applies them today;
   - the task's tools, env and packages.

   Put simply, the flake is the project's base system, and `mise.toml` extends
   and overrides it. A global default tool does not shadow it. On `PATH`, the
   project's mise tools come before the flake's entries.
8. **Activation never evaluates, fetches, builds or runs setup.** `hook-env`
   only applies cached, verified data. When the flake has changed, it keeps the
   last good layer and prints one line pointing to `mise install` or
   `mise flake develop`, which refresh it. Explicit commands (`mise install`,
   `mise x`, `mise run`, `mise flake develop`) refresh the layer as they
   auto-install tools today.
9. **Locks stay separate.** `flake.lock` pins the flake layer and `mise.lock`
   pins mise's layers. mise never writes `flake.lock`, `mise lock` never
   records the flake shell, and per-user build pins and captured environments
   are caches outside the repo, not locks.
10. **Fewer flags.** `--shell-hook`, `--with-packages`, `--go-vendor`,
    `--go-toolchain`, `--build-import` and `--large-eval` go away.
    `--public-go-module`, `--public-go-sum` and `--allow-shallow-git` become
    per-project **trust grants**. mise asks once in a TTY and records the
    answer in mise's trust store, so offline runs don't need them repeated.
    `--no-build` and `flake run --sandbox` stay.
11. **Host-visible paths.** The env layer has to work outside any namespace, so
    the shell's inputs live at paths the host can see. By default that is a
    durable relocated copy under the private Nix root, on Linux as well as
    macOS. With the opt-in system store (jdx/mise-pkg#463), it is
    `/nix/store` itself, with no relocation.
12. **Delivery.** mise-pkg comes first, in five small PRs: env capture, Linux
    host-visible inputs, the interactive launcher, hook capture, and layer
    composition helpers. mise follows as five new stack layers on top of
    `nix/16` (`nix/17`–`nix/21`), not as rewrites of `nix/05`–`nix/15`.

## Open questions for jdx

1. **Default hook policy for the env layer.** Should it be `develop` (hook only
   inside `mise flake develop`), or `capture` (activation replays the hook's
   recorded exports)? `numtide/devshell` shells only get a usable `PATH` from
   their hook (`naked-stdenv` sets `PATH=/path-not-set`), so `develop` leaves
   them broken under activation. *Recommendation:* default to `develop` and
   detect devshell-style shells. When the captured `PATH` is unusable,
   activation prints a single hint about `[flake] hook = "capture"`.
2. **Default shell.** Should `mise flake develop` open `$SHELL` (like direnv)
   or bash (like `nix develop`)? *Recommendation:* `$SHELL`, with `--bash`.
   Which bash should `--bash` use? *Recommendation:* the closure's
   `bashInteractive` if present, then the host's `bash`, then stdenv's
   non-interactive bash with a warning.
3. **Stale layer on `cd`.** When the flake has changed and has not been
   refreshed yet, should activation keep the last good layer and warn
   (nix-direnv's behavior), or drop the layer and warn? *Recommendation:* keep
   it and warn.
4. **The `--flake` decisions** are listed in "What jdx has to decide" above:
   A or B, where an ad hoc `--flake` puts the layer, the hook trigger, the
   sandbox, and which commands get the flag. Under B, `mise flake develop`
   includes the mise layers, because it is `mise x`. `--flake-only` gives
   today's flake-only shell.
5. **Where the flake-only opt-in lives.** Is a global `flake.activate = true`
   (trusted directories only) acceptable for directories with no `mise.toml`,
   or should flake-only users write a one-line `mise.local.toml`?
6. **Go proxy and shallow Git grants as trust records.** These grants live in
   mise's per-user trust store and are bound to the `go.sum` digest or the
   `flake.lock` entry. Is that acceptable in place of flags? What should the
   non-TTY behavior be? *Recommendation:* fail with the exact `mise trust`
   command to run.
7. **Linux interactive develop over a namespace instead of relocation?** A
   non-isolating `bwrap --bind / /` that only adds `/nix/store` would start
   faster on a cold run. But the env layer needs host-visible paths anyway, so
   this design relocates on both platforms. Should the namespace be an
   optimization for develop only?
8. **Stack shape.** Should these be new layers `nix/17`–`nix/21` on top, with
   earlier layer descriptions noting what they supersede? Or should
   `nix/05`/`06`/`08`/`15` be rewritten so that flags which are later removed
   never appear? *Recommendation:* add new layers.
9. **`nix:` tools following the flake's nixpkgs.** Out of scope here, but a
   natural follow-up: a mixed project could make `nix:` tools resolve against
   the flake's `nixpkgs` input instead of mise's pinned source, giving one
   nixpkgs. Is that worth a separate design?
10. **Updating `flake.lock` without Nix.** Flake-only users have no
    `nix flake update`. Is a `mise flake update` in scope for this line of
    work, or later?
11. **Implicit trust and the env layer.** mise implicitly trusts the active
    config for `mise x`, `mise run` and `mise install` outside CI. Should that
    trust also allow the flake layer's sandboxed setup capture?
    *Recommendation:* yes for the sandboxed setup capture, as it allows tasks
    and `_.source` today. Never for the hook: `--hook` on any command, and
    `mise flake develop`, need an explicit trust entry and the hook approval
    (see "Trust prompt").

## Background: what exists today

- `mise flake develop` is in `src/cli/flake/develop.rs` and
  `src/backend/nix_backend/flake/develop.rs`. It requires `-- cmd` and runs it
  in mise-pkg's `DevShellPlan`
  (`crates/mise-pkg-nix-build/src/derivation/develop.rs`):
  - **Linux:** Bubblewrap with a fresh `/build` home, the private store
    mounted at `/nix/store`, no network, and a read-only checkout at
    `/workspace` (`status_trusted_in`).
    - `--shell-hook` runs the hook after setup (`HOOK`).
    - `--snapshot` uses a tmpfs copy instead of the checkout.
    - `--with-packages` adds one locked `[packages]` group's pkg-config and
      CMake dirs.
  - **macOS:** Seatbelt over a relocated copy of the inputs, with no checkout
    and null stdin. Output is captured and forwarded at exit (`develop/darwin.rs`).
    The relocated inputs are reused across runs (`develop/reuse.rs`, nix/14).
  - **Both platforms:**
    - Inputs come from the signed cache or local sandboxed builds (nix/11).
    - Receipts and local pins replay offline.
    - `IN_NIX_SHELL=pure`.
- Trust: `evaluate_with_trees` refuses a project unless
  `config_file::is_project_dir_trusted`. That check uses the same trust store
  as `mise.toml`, so it works with no `mise.toml`.
- Composition: none. The develop help says so, and
  `test_nix_mixed_workflow_slow` (nix/10) pins that `mise x` gets mise's env
  and `flake develop` gets the flake's.
- How mise builds an env today, in `Toolset::final_env` → `env`
  (`src/toolset/toolset_env.rs:731-856`). Later layers overwrite earlier ones
  on the same key:
  1. tool `exec_env`. When two tools set the same key, the first-listed tool
     wins.
  2. non-tool `[env]`, from global config to the closest config
     (`env_resolution.rs:94-215`).
  3. the uv venv and MANPATH.
  4. `tools = true` directives.

  For `PATH`, `list_final_paths_split` (`toolset_paths.rs:150-185`) puts
  `_.path` entries ahead of tool bins, and both ahead of the inherited `PATH`.
- `[packages]` discovery variables are applied by `mise x`
  (`packages::activation::exec`) and per task (`task_executor/prepare.rs:278-297`),
  but **not by hook-env**. Children inherit the live env, so outer discovery
  paths recorded in `__MISE_DIFF` are removed explicitly (`activation.rs:55-67`).
- `hook-env` keeps `__MISE_DIFF` and `__MISE_SESSION` (watch files, configs,
  `latest_update`). Its fast path (`src/hook_env.rs:218-381`) recomputes only
  when the directory, the `MISE_*` vars, or a watched file's mtime changed.
  On a recompute it runs `_.source` scripts and env modules for trusted
  configs. The optional `env_cache` (`toolset/env_cache.rs`, off by default)
  keys on config mtimes, trust state, tool versions and settings.
- `_.source` already captures env from bash. `EnvDiff::from_bash_script` runs
  `bash --noprofile --norc -c '. script; export -p'` and diffs the result. A
  `PATH` change is kept only as a pure prepend.
- Trust:
  - The prompt is "config files in X are not trusted. Trust them?"
    (`config_file/mod.rs:1288`).
  - `exec`, `run` and `install` implicitly trust the active config outside CI
    and paranoid mode (`src/cli/mod.rs:538-555`).
  - hook-env skips untrusted configs with a warning and never prompts.
- mise-pkg#464 (open) adds `ActivationCache`. It reuses an evaluation when
  nothing it read has changed. A hit costs about 0.4 ms to check, and callers
  can store their own `payload`.
- The cold-run-speed work adds stat-fingerprint reuse of relocated prefixes.
  It records fingerprints after the seal and verifies fail-closed, falling back
  to reading bytes.
- mise-pkg#463 (open) adds the opt-in user-owned `/nix/store`, plus
  `DevShellPlan::run_in_system_store_trusted` on macOS.

## Part 1: interactive `mise flake develop`

### Command surface

```text
mise flake develop [FLAKE] [--bash] [--no-hook] [--flake-only]
                           [--sandbox[=readonly|snapshot]] [--no-build]
                           [-- COMMAND...]
```

| Invocation | Behavior |
|---|---|
| `mise flake develop` | Interactive `$SHELL` in the composed env, with the hook, in the cwd on the live checkout |
| `mise flake develop --bash` | Interactive bash with stdenv functions; the hook runs inside it |
| `mise flake develop -- make test` | Runs `make test` after the hook, then exits with its status (`nix develop -c`) |
| `mise flake develop --no-hook -- make` | Same, without the hook |
| `mise flake develop --sandbox -- make` | Today's behavior: read-only checkout (Linux), no network, temp home |
| `mise flake develop --sandbox=snapshot -- make` | Today's `--snapshot` |

Removed: `--shell-hook`, `--snapshot`, `--with-packages`, and the approval
flags listed under "Fewer flags" below.

Under option B, develop is not its own implementation:
`mise flake develop REF -- cmd` runs exactly `mise x --flake=REF --hook -- cmd`,
and the interactive form runs the launcher in place of `cmd`. Every row above
except `--bash` and `--flake-only` has a `mise x` spelling.

`IN_NIX_SHELL` is `impure` in live mode and `pure` under `--sandbox`. mise
also sets `MISE_FLAKE_SHELL`, bound to the project root, the selection and
the drv path, plus `__MISE_FLAKE_DIFF` with what the layer changed, so nested
mise invocations can recognize the layer and remove it (see "Nesting").

### Pipeline

1. **Trust.** The project root must be trusted (see "Trust prompt"). Nothing
   is evaluated before that.
2. **Evaluate.** Use `ActivationCache` when it hits, and evaluate otherwise,
   exactly as today.
3. **Realize inputs.** Use a receipt or local pin when one exists. Otherwise
   substitute, then build locally (nix/11).
4. **Make inputs host-visible.** Without the system store, this means a durable
   relocated tree (see "Host-visible inputs"). With it, `/nix/store`.
5. **Capture the environment.** Run stdenv setup **inside the sandbox**. It
   gets no checkout, no network and a temp home, over the host-visible tree,
   and dumps its state. The capture is cached and keyed by (shell drv, input
   tree identity, capture format version). This mirrors how `nix develop`
   computes its environment in the build sandbox rather than on the host. It
   is also why the env layer can reuse the capture without running package
   code on `cd`.
6. **Approve the hook** on its first run (see "Trust prompt").
7. **Launch on the host.** The launcher applies the composed env, defines
   stdenv's functions, runs the hook, sets the layers above the flake again
   (see "Precedence"), and starts the shell or command in the cwd. Nothing is
   sandboxed: there is a TTY, stdin, network, the real `$HOME` and the live
   checkout.

Steps 2–5 are the same work `mise install` and `mise x` do for the env layer
(Part 2). Develop adds only the launch.

### What the capture contains

mise-pkg runs a fixed script after `. $stdenv/setup`:

- `env -0` gives the exported variables, NUL-separated, so values never need
  to be parsed as shell.
- `declare -f` gives the shell functions. The launcher defines them before
  the hook, and `--bash` keeps them in the session. They are code, so they
  are never exported and never reach a data-only consumer.
- The hook text is already known from the derivation (`DevShellPlan::shell_hook`).

Filtering, in mise-pkg (`DevShellEnv`):

- **Dropped:** host-identity and sandbox-only variables. These are `HOME`,
  `USER`, `LOGNAME`, `SHELL`, `TERM`, `TZ`, `PWD`, `OLDPWD`, `SHLVL`,
  `TMPDIR`/`TMP`/`TEMP`/`TEMPDIR`, `NIX_BUILD_TOP`, `NIX_LOG_FD`,
  `IN_NIX_SHELL`, `SSL_CERT_FILE` when it is stdenv's `/no-cert-file.crt`,
  `shellHook` and `_`.
- **Rejected:** a value that names the sandbox's private build or home
  directory. mise-pkg already rejects `/build` leaks for packages. The capture
  fails, naming the variable, rather than exporting a path that doesn't exist
  on the host.
- **Output variables** (`out`, `dev`, `outputs`, …) point to a per-user cache
  dir outside the checkout, `$MISE_CACHE_DIR/flake/outputs/<key>/<name>`, and
  only in develop. `nix develop` uses `./outputs` in the cwd, which would edit
  the checkout. The env layer omits output variables.
- **List variables:** `PATH` and `XDG_DATA_DIRS` are *prepended* to the
  inherited values. Every other variable replaces the inherited one. That
  matches `nix develop`'s impure mode closely enough to be predictable, and it
  is the rule Part 2 uses too.

### Code-bearing variables

Setup can export a variable whose value makes a shell or an unrelated host
program run code as soon as it starts, without the user starting anything
from the shell. A data-only consumer must not apply those. mise-pkg
classifies them in `mise_pkg_core::is_code_bearing` (`crates/mise-pkg-core/src/env_code.rs`), and `DevShellEnv` and
`HookExports` mark them (`code_bearing()`, `data_variables(policy)`).

| Group | Names | Why |
|---|---|---|
| Shell startup | `BASH_ENV`, `ENV`, `HOME`, `ZDOTDIR`, `FPATH`, `XDG_CONFIG_HOME`, `STARSHIP_CONFIG` | the next shell, or its prompt, reads startup files or config from there |
| Prompts | `PROMPT_COMMAND`, `PS0`–`PS4`, `PROMPT`, `PROMPT2`–`PROMPT4`, `RPROMPT`, `RPROMPT2`, `RPS1`, `RPS2` | evaluated by the user's interactive shell (prompt expansion runs `$(…)`) |
| Exported functions | `BASH_FUNC_*`, any name containing `%%` | bash imports them as functions |
| Dynamic loader | `LD_*`, `DYLD_*`, `NIX_LD`, `NIX_LD_*` | preloads, audit modules, library search paths and nix-ld's loader reach every dynamically linked host program |
| Commands run for the user | `EDITOR`, `VISUAL`, `SUDO_EDITOR`, `PAGER`, `MANPAGER`, `BROWSER`, `LESSOPEN`, `LESSCLOSE`, `SUDO_ASKPASS`, `SSH_ASKPASS`, `RSYNC_RSH`, `CVS_RSH`, `SVN_SSH`, `RIPGREP_CONFIG_PATH`, `VIMINIT`, `GVIMINIT`, `EXINIT`, `VIMRUNTIME`, `EMACSLOADPATH` | other programs run the value, read arguments that name commands from it, or load startup scripts from it |
| Version control | `GIT_SSH`, `GIT_SSH_COMMAND`, `GIT_ASKPASS`, `GIT_EDITOR`, `GIT_SEQUENCE_EDITOR`, `GIT_PAGER`, `GIT_EXTERNAL_DIFF`, `GIT_PROXY_COMMAND`, `GIT_EXEC_PATH`, `GIT_TEMPLATE_DIR`, `GIT_DIR`, `GIT_COMMON_DIR`, `GIT_CONFIG`, `GIT_CONFIG_*`, `HGRCPATH` | git and hg run or load them; `GIT_DIR` picks a repository whose config can run commands, and `GIT_CONFIG_*` or an hgrc can set any config |
| Runtimes | `PYTHONPATH`, `PYTHONHOME`, `PYTHONUSERBASE`, `PYTHONSTARTUP`, `PERL5LIB`, `PERLLIB`, `PERL5OPT`, `PERL5DB`, `RUBYLIB`, `RUBYOPT`, `GEM_HOME`, `GEM_PATH`, `NODE_OPTIONS`, `NODE_REPL_EXTERNAL_MODULE`, `JAVA_TOOL_OPTIONS`, `_JAVA_OPTIONS`, `JDK_JAVA_OPTIONS`, `DOTNET_STARTUP_HOOKS`, `DOTNET_ROOT`, `DOTNET_ROOT_*`, `DOTNET_ROOT(x86)`, `DOTNET_PROFILER*`, `CORECLR_*`, `COR_*`, `MONO_ENV_OPTIONS`, `LUA_INIT`, `LUA_INIT_*`, `R_PROFILE`, `R_PROFILE_USER`, `R_ENVIRON`, `R_ENVIRON_USER`, `R_LIBS`, `R_LIBS_USER`, `R_LIBS_SITE`, `R_DEFAULT_PACKAGES`, `PHPRC`, `PHP_INI_SCAN_DIR`, `ERL_FLAGS`, `ERL_AFLAGS`, `ERL_ZFLAGS` | startup code, the standard library or runtime it is loaded from, profilers, or options naming code, loaded into every run; CPython imports `encodings` from `PYTHONHOME` and `sitecustomize` from `PYTHONPATH`, and Perl programs load `strict` from `PERL5LIB`, at every start |
| Libraries and plugins | `GCONV_PATH`, `GTK_MODULES`, `GTK3_MODULES`, `GTK_PATH`, `GTK_EXE_PREFIX`, `GTK_IM_MODULE`, `GTK_IM_MODULE_FILE`, `GDK_PIXBUF_MODULE_FILE`, `GDK_PIXBUF_MODULEDIR`, `GIO_EXTRA_MODULES`, `GIO_MODULE_DIR`, `QT_PLUGIN_PATH`, `QT_QPA_PLATFORM_PLUGIN_PATH`, `GST_PLUGIN_*`, `VK_*`, `LIBGL_DRIVERS_PATH`, `__EGL_VENDOR_LIBRARY_DIRS`, `__EGL_VENDOR_LIBRARY_FILENAMES`, `OPENSSL_CONF`, `OPENSSL_CONF_INCLUDE`, `OPENSSL_MODULES`, `OPENSSL_ENGINES` | modules, plugins, drivers or providers loaded into unrelated programs |

The list is best-effort: programs keep adding variables like these. A
consumer that must not miss one uses the allowlist mode below.

Names compare without ASCII case. One name a prefix catches is data:
`LD_DYLD_PATH`, a setting of Nix's macOS linker wrapper, which stdenv exports
in every shell. `GIT_CONFIG_NOSYSTEM` is not exempt: it turns off the
machine's system Git config, and any controls an administrator keeps there,
so it stays with the rest of `GIT_CONFIG_*`.

Search paths such as `PATH`, `PKG_CONFIG_PATH` or `NODE_PATH` stay data:
like `PATH`, they choose what runs only when the user starts that program.
The Python, Perl and Ruby paths above are the exception, because every run
of the interpreter loads startup code from them.

- **Data-only consumers** drop the code-bearing variables and report them:
  activation, `mise shell`, `mise env`, `mise x`/`mise run` without `--hook`,
  and the composition of the layer (`DevShellLayer { policy: Some(..) }`).
  Each command reports the names once on stderr, never the values.
- **Explicit, trusted hook runs** (`mise flake develop`, `--hook`) apply
  every captured variable and the functions, as `nix develop` does, after the
  hook approval.
- **Allowlist mode.** `EnvPolicy::Allowlist` keeps only reviewed names, and
  never a code-bearing one. mise exposes it as a setting,
  `flake.env_allowlist = [...]`, for users who want the layer to carry only
  named variables.
- **Accepting named code-bearing variables.** `EnvPolicy::DenylistExcept`
  lets a user accept specific names as data, for example `PYTHONPATH` for a
  Python developer. mise reads it only from the user's global settings
  (`flake.env_accept_code = ["PYTHONPATH"]`), never from a project's config:
  a project must not grant itself code on the host.
- A recorded hook export is replayed under the same rule, so a hook that sets
  `PROMPT_COMMAND` takes effect only when the hook runs again, explicitly.

### `$SHELL` versus bash

- **Default (`$SHELL`).** mise writes a short launcher script into a private
  0700 runtime dir. The script runs in a non-interactive bash on the live
  checkout, with the composed env. It defines stdenv's captured functions,
  so a hook can call `addToSearchPath` and the like as under `nix develop`,
  then `eval`s the hook. If the hook exits, the session ends with its status,
  as in `nix develop`. Otherwise the script sets the layers above the flake
  again (see "Precedence") and `exec`s `$SHELL` (or the command). The
  functions are not exported, so they are gone after the `exec`. The user
  keeps their own prompt, completions and rc files. They get the hook's
  exports but not its functions or aliases, the same trade direnv and
  nix-direnv make. If `$SHELL` is unset,
  or is a shell mise can't identify, mise falls back to bash.
- **`--bash`.** An interactive bash with `--rcfile` set to a generated file.
  That file defines the `declare -f` functions, `eval`s the hook, then sets
  the layers above the flake again. `genericBuild`, `unpackPhase` and the other phase functions work,
  for people who use the dev shell to debug builds. Which bash to use is open
  question 2.
- **Rules for generated files.** mise never interpolates user arguments into
  generated shell text. Values are passed as `declare -x` lines produced by
  mise's own quoting, and argv goes through `"$@"`. The files are removed when
  the session ends. They never live in the checkout.

### Trust prompt

The trust model stays mise's own: a trusted directory may run its code on
explicit commands. That code includes `[env] _.source`, tasks, and now stdenv
setup in a sandbox plus the hook on the host.

Trust comes in two steps, because the hook is known only after evaluation,
and evaluation needs trust.

1. **Directory trust, before anything is evaluated.** It covers evaluation,
   realizing inputs and the sandboxed setup capture.
   - **Untrusted, TTY.** The first command that needs the layer prompts once,
     with mise's existing trust prompt and flake-specific text. It names what
     will run, without evaluating:
     ```
     mise runs the stdenv setup of the flake in /home/u/proj, in a sandbox,
     and puts its development shell in this command's environment.
     Trust /home/u/proj? [y/N]
     ```
     `y` records the same trust entry as `mise trust`.
   - **Untrusted, no TTY.** The command fails with today's message and hint
     (`project_dir_trust_hint`).
   - **Implicit trust.** mise implicitly trusts the active config for `exec`,
     `run` and `install` outside CI and paranoid mode. That covers this step,
     the same way it covers tasks and `_.source` today, and nothing more.
2. **Hook approval, after evaluation, before the hook first runs on the
   host.** `mise flake develop` and `--hook` on `mise x`/`mise run` need an
   explicit trust entry (implicit trust is not enough), and then show the
   evaluated hook:
   ```
   The shellHook of /home/u/proj#default runs with your permissions,
   network and files (24 lines, sha256 3f9a…). [v]iew, [y]es, [N]o?
   ```
   `v` pages the hook text. `y` records a `hook` grant next to the trust
   entry. Without a TTY the command fails with the exact
   `mise trust --allow hook` command to run. `mise trust --show` prints the
   hook text and its digest, so it can be reviewed first.
   - **Outside paranoid mode** the grant is `{project}`: once approved, later
     hook changes are covered, like tasks. The hook is project code pinned by
     `flake.lock`.
   - **Paranoid mode** binds the grant to the hook's SHA-256. A changed hook
     re-asks, or fails without a TTY.

- **`--sandbox`.** Develop runs the hook in the sandbox too, by default, and
  `--no-hook` skips it, the same rule as live develop. CI can run setup-only
  shells with `--sandbox --no-hook`. Directory trust stays required, because
  setup and builders run regardless. The hook approval is not needed: the
  hook runs without the checkout's write access, the network or the real home.
- **Why this differs from `_.source`.** hook-env already runs a trusted
  config's `_.source` on every recompute. Flake hooks are deliberately
  stricter for two reasons. They routinely have side effects (git-hooks.nix
  installs `.git/hooks`, others start services or print banners). And
  producing the setup env means running stdenv, which is package code. So the
  flake layer on `cd` is data only, without code-bearing variables.

### Linux and macOS

| | Linux | macOS |
|---|---|---|
| Live develop | Unsandboxed, host-visible relocated tree (or `/nix/store`) | Same |
| Env capture | Bubblewrap over the host-visible tree, no checkout, no net | Seatbelt, same |
| `--sandbox` | Bubblewrap, ro checkout or snapshot | Seatbelt, snapshot only (no live checkout), buffered output as today |
| Hook in `--sandbox` | Yes (today's `HOOK`) | New: run the hook in Seatbelt too, so the flags match |
| Store | Relocated by default; `/nix/store` with #463 | Relocated and re-signed by default; `/nix/store` with #463 (no re-signing) |

Live develop needs no sandbox primitive, so it works on any Linux and any
macOS that mise-pkg supports. Bubblewrap is needed only for the capture and
for local builds. On Linux the capture uses the existing `check_sandbox`, and
it fails with today's message when Bubblewrap is missing.

### Offline

- **Live develop offline** works once the inputs are realized. Receipts and
  local pins replay offline today, the `ActivationCache` and captured env are
  local, and the shell itself has whatever network the host has. A missing
  input fails with today's error naming it, such as
  `missing signed development shell receipt in offline mode`.
- **`--sandbox` offline** works exactly as today.
- **Approvals offline.** Trust grants are recorded, so offline runs need no
  repeated flags. That fixes today's "repeat every approval offline".

### Nesting

- **Running develop from an activated shell.** mise reverts its own
  activation diff (`__MISE_DIFF`) before composing, so layers are not applied
  twice and an outer project's tools don't leak in. It keeps the user's
  inherited env.
- **Children of `mise x` and tasks.** These children inherit the live env, so
  a flake layer applied by an outer activation would otherwise leak into
  another project's command. mise removes the outer layer's keys recorded in
  `__MISE_DIFF` for children, as `paths_for_child` does today for package
  discovery paths (`packages/activation.rs:55-67`).
- **Inside a develop shell:**
  - develop sets `MISE_FLAKE_SHELL=<root>\0<flake ref>#<attribute>\0<drv path>`
    (encoded as one value) and `__MISE_FLAKE_DIFF`, the layer's own changes in
    `__MISE_DIFF`'s format.
  - `hook-env` and `mise x` compute their own selection first: the project
    root, the selector (key, `MISE_FLAKE`, `--flake=REF`, or `--no-flake`)
    and the cached drv path. Only when all three match the marker do they
    treat the layer as already applied, and neither re-add nor revert it.
  - **No selector of its own.** A flake-only project, or develop's ad hoc
    `mise flake develop [FLAKE]`, sets no key, `MISE_FLAKE` or `--flake`.
    Inside the marker's project, the develop selection then is the active
    one. The project is the marker's anchor, the same one as for
    precedence: the Git worktree that holds the selected flake, or the
    flake's own directory outside Git. It does not depend on which
    `flake.nix` is nearest, so `mise flake develop ./nix#ci` keeps its layer
    anywhere in the worktree. The marker also records the directory develop
    started in, which can lie outside the anchor (`mise flake develop
    ./nix#ci` outside Git anchors at `./nix`). `hook-env` and `mise x` keep
    the layer while the cwd is under the anchor or under that start
    directory, not inside a nested Git worktree, and the cached drv path
    still matches. A nested `flake.nix` ends it only when
    something selects it (a key, or `flake.activate` in a flake-only
    directory). That is an explicit selection, and so is `--no-flake`; both
    still win.
  - Otherwise the marker is stale: after `cd` out of both of those
    directories or into another project, a nested `mise x` for another project,
    `--flake=REF` naming another shell, or `--no-flake`. mise reverts `__MISE_FLAKE_DIFF` from the base, removes
    both markers for children, and composes the new selection (or none). The
    hook's live side effects stay, as they do after leaving a `nix develop`
    shell's directory.
  - `mise flake develop` inside develop starts a fresh composition from the
    reverted base.

## Part 2: the flake shell as a mise env layer

### Opt-in

In `mise.toml`, or `mise.local.toml` to avoid committing it:

```toml
[flake]
shell = "default"          # devShells.<system>.<name> of the flake beside this file
# shell = "./nix#ci"       # another flake dir (inside the project) and output
# shell = false            # explicit off, e.g. in mise.local.toml
hook = "develop"           # develop | capture | never
```

- `[flake]` is a top-level table, not an `[env]` directive. The layer has to
  sit *below* `[tools]`, and env directives are resolved after tools. A fixed
  layer is also easier to explain than one whose position depends on where a
  directive appears in `[env]`.
- The flake must be inside the trusted project, and a remote flake reference
  is refused. That matches today's "local flake" rule.
- **Per task:** `[tasks.x] flake = ".#ci"` selects another shell for that
  task, and `flake = false` runs the task without the layer.
- **Ad hoc and per session (option B):**
  - `mise x --flake[=REF]`, `mise run --flake[=REF]` and
    `mise env --flake[=REF]` select a shell for one command, and `--no-flake`
    turns it off.
  - `mise shell --flake[=REF]` sets `MISE_FLAKE` for the session, which
    hook-env reads like `MISE_<TOOL>_VERSION`.
  - Order, weakest to strongest: key, `MISE_FLAKE`, `--flake`, the task's own
    `flake =`.
  - None of these selectors moves the layer's position in the precedence
    table below.
  - **The anchor.** Layers 1 and 3 split configs by an anchor directory,
    which depends only on where the flake is, never on the selector: the
    root of the Git worktree that contains the flake's directory, or,
    outside Git, the flake's own directory. Configs in the anchor directory
    or below it are project tools (layer 3). Configs above it, and the
    global config, are outer tools (layer 1). So `[flake] shell = "./nix#ci"`
    in the repository's root `mise.toml` and `mise x --flake=./nix#ci` give
    the same precedence: the root config's tools are above the flake either
    way. In a monorepo, every config inside the repository is the
    project's. Outside Git there is no repository boundary: a flake kept in
    a subdirectory then puts the root config's tools below it, whatever
    selects it.
- **Flake-only, no `mise.toml`:** set `flake.activate = true` in the global
  config. Activation then treats a trusted directory with `flake.nix` as if a
  config there said `shell = "default"`. `mise x` and `mise run` do the same.
  Without the setting, nothing changes for flake-only directories:
  `mise flake develop/run/build` still work with no config.

### Precedence

Lowest to highest. Each layer is computed from the one below it.

| # | Layer | Source | Notes |
|---|---|---|---|
| 0 | Inherited env | `PRISTINE_ENV` (the process env with `__MISE_DIFF` reversed) | |
| 1 | Outer tools | `[tools]` from configs above the anchor (global, parent dirs): bins and `exec_env` | e.g. a global `node` |
| 2 | **Flake shell** | captured setup env (+ captured hook exports if `hook = "capture"`, or the live hook's exports with `--hook`) | `PATH`, `XDG_DATA_DIRS` prepend; others replace; code-bearing ones only with `--hook` |
| 3 | Project tools | `[tools]` from configs in the anchor directory or below: bins and `exec_env` (`GOROOT`, `JAVA_HOME`, …) | tool bins go **before** flake `PATH` |
| 4 | `[env]`, all configs | non-tool directives, global first and closest last, then `tools = true` directives, as today | templates see layers 0–3 (`{{env.PKG_CONFIG_PATH}}` includes the flake's); `_.path` stays ahead of tool bins |
| 5 | `[packages]` | where mise applies them today (`mise x`, tasks; not hook-env) | prepends pkg-config/CMake dirs onto what 0–4 produced (`mise_pkg_env::activation`) |
| 6 | Task | task tools, `env`, task `[packages]`, task `flake =` override | computed per task from a fresh base, as `prepare_task_context` does today |

Where this goes in the code:

- **Layers 1 and 3** split today's single tool layer in `env_from_tools`
  (`toolset_env.rs:698-727`) and `list_paths` by each tool's source config
  (`ToolSource`).
- **Layer 2** is inserted between them, both for variables and for
  `tool_paths` in `list_final_paths_split`.
- **A live hook stays at layer 2.** The hook runs after the whole env is
  composed, so its exports would otherwise replace layers 3–6. The launcher
  therefore gets what layers 3–6 set (`DevShellLaunch::above`) and sets it
  again after the hook: their variables win, and the project's tool bins go
  back ahead of the hook's `PATH` entries. Variables only the hook sets stay.
- **Layers that read the hook's exports.** Setting saved values again is
  exact only when layers 3–6 do not read layer 2. `[env]` templates
  (`{{env.PKG_CONFIG_PATH}}`) and `tools = true` directives do. When the
  composition has any of them, the launcher records the hook's exports and
  runs mise's internal `mise flake __compose --exports=<file>`. That
  recomposes layers 3–6 over layer 2 plus the recorded exports, as data,
  and prints the changed variables NUL-separated. Layer 2 there leaves out
  the variables the hook unset (`HookExports::removed`), so a template does
  not read the setup value back. The launcher applies the output in the same
  Bash, as it applies `above` today. For a command it then
  `exec`s the command; for `--bash` the interactive shell stays, with
  stdenv's functions. The hook runs once. Whenever the hook runs live (develop,
  `--hook`), this step applies, even with a recorded capture: the live
  exports can differ from the record, and the record leaves out code-bearing
  variables and `PATH` changes it cannot replay. Only runs that do not run
  the hook use a matching `hook = "capture"` record as part of layer 2.
- **Layer 4 is unchanged.** Every `[env]` stays above the flake, including the
  global config's, because an explicit `[env]` entry is always user intent.
  Keeping it unchanged also leaves `Config::load_env` and its cache untouched.

What this means in practice:

- **The flake is the project's base system, and `mise.toml` extends and
  overrides it.** If the flake provides `go` 1.22 and `mise.toml` says
  `go = "1.23"`, `go` is 1.23. If the flake sets `RUST_LOG` and `[env]` sets
  it too, `[env]` wins.
- **The flake beats less specific tools.** A global `node = "22"` does not
  shadow the project flake's node 18, and a global `go`'s `GOROOT` does not
  override the flake's. Without this rule, a user's global tool defaults would
  silently override every project's flake. A global `[env]` entry still wins,
  because it names a variable explicitly.
- **Nested configs.** Configs more specific than the naming one, such as
  `sub/mise.toml` inside the project, sit above the layer like layer 3/4. A
  nested `[flake]` replaces the outer one (one flake layer per scope) instead
  of stacking.
- **`mise env --explain`** (new, or `mise doctor`) lists each variable with the
  layer it came from. It also lists flake `PATH` executables that a mise tool
  shadows, so conflicts are visible rather than silent.

This replaces the current documented rule ("only the flake's shell applies",
"`mise exec`, `mise run` and activation never use the flake"). It holds only
when `[flake]` is set. Without `[flake]`, nothing changes.

### No cross-task leakage

- Each task's env is built from a fresh base: layers 0–4 computed once per
  `mise run` and shared as immutable data, plus that task's layer 6. Nothing
  a task does (its `env`, its packages, a hook) reaches another task, including
  in parallel runs.
- `hook = "develop"` never runs the hook in a task. `capture` replays only the
  recorded exports, never code.
- The flake layer is per scope. Two tasks with different `flake =` values get
  independent layers, each from its own capture. They share no mutable state
  (the caches are content-addressed and read-only once sealed).
- The task tests from nix/10 (packages don't leak between tasks) extend to
  flake shells (see "Tests").

### Locks

- **`flake.lock`** stays authoritative for the flake layer: inputs, nixpkgs,
  and everything the shell derivation depends on.
  - mise only reads it, and never writes it.
  - Unlocked fetches stay refused.
  - `mise install --locked` requires every flake input to be locked. It
    already does: evaluation refuses unlocked inputs.
- **`mise.lock`** stays authoritative for layers 1, 3, 5 and 6.
  - `mise lock` doesn't record the flake shell, because the drv path is a
    function of `flake.lock` plus the tree, and recording it would make every
    `flake.lock` update a `mise.lock` conflict.
  - `mise lock --check` doesn't evaluate the flake.
- **Per-user state is cache, not lock.** This covers local build pins,
  receipts, the relocated input tree, captured env and hook captures. It lives
  under mise's data and cache dirs, outside the repo, and holds no
  machine-local paths in anything committed.
- The existing nix/10 checks stay: editing `flake.lock` leaves `mise.lock`
  unchanged, and `mise pkg add` leaves `flake.lock` unchanged.

### Hook policy in the env layer

| `hook =` | `mise flake develop`, `mise x --hook`, `mise run --hook` | `hook-env`, `mise shell`, `mise env`, `mise x`/`run` without `--hook` |
|---|---|---|
| `develop` (default) | runs the hook | setup env only |
| `capture` | runs the hook. `mise flake develop` and `mise x --hook` then record which exported variables it added or changed, as data; `mise run --hook` does not record | applies setup env + recorded hook exports, if the recording matches the current hook text and setup env; otherwise setup env only + one warning |
| `never` | doesn't run it (same as `--no-hook`) | setup env only |

- **`--hook` in tasks.** With `mise run --hook`, each task that uses the layer
  runs the hook in its own bash before its command, so no hook *environment*
  crosses tasks: variables, functions and options stay in that task's bash.
  Side effects on the checkout do cross: hooks share the live checkout, and
  many write to it (git-hooks.nix installs `.git/hooks`). mise therefore
  runs hooks one at a time per checkout, under a lock in the runtime
  directory, so two tasks never run the same hook at once. The task commands
  still run in parallel. The lock covers independent tasks only: a hook or
  command running under it that starts `mise run --hook` (or develop) for
  the same checkout is part of the same invocation chain, and its hooks run
  without waiting for the lock its ancestor holds. mise passes the chain's
  identity to its children through the environment. A hook that writes a file a sibling task reads
  affects that task, as it would under `nix develop` in two terminals.

- **Diff rules for a capture.** Changes are diffed against the env the hook
  started with, as `_.source`'s `EnvDiff::from_bash_script` does, before the
  layers above are set again. A `PATH` change is kept as the entries the hook
  prepended plus the entries it removed (`HookExports::path_prepend` and
  `path_remove`). A replay removes those entries only from the shell's own
  `PATH` entries, which is what numtide's devshell needs: its hook removes
  stdenv's `/path-not-set` (and the bash entry) before prepending its own
  directories. A hook that appends or reorders `PATH`, or removes an
  inherited entry, is not replayed for `PATH`, and activation says so once.
  A variable the hook unsets is recorded by name (`HookExports::removed`):
  a replay leaves out the setup value for it, as `__compose` does. A replay
  is a layer, so it cannot unset a value inherited from below; activation
  says so once. Unsetting `PATH` is not replayed.
  Code-bearing exports are recorded but never replayed as data.
- **What a capture records.** A capture runs on the live checkout, so it can
  record paths in the checkout, such as `PATH=$PWD/bin:$PATH`. It records only
  exports and the names the hook unset: no functions, aliases or side effects. Side effects such as
  git-hooks.nix installing `.git/hooks` happen only when develop runs the hook.
- **How a capture is keyed:** hook text SHA-256, captured setup env digest, and
  project root.
- **Refreshing a capture.** `mise flake develop` and `mise x --hook` refresh
  it; develop is `mise x --flake --hook` under option B, so this is one rule.
  `mise run --hook` runs the hook once per task, possibly in parallel, and
  does not record. Activation never does.

### Activation (`mise activate`, `hook-env`)

**The rule:** activation applies only cached, verified data. It never
evaluates, fetches, builds, runs setup, or runs the hook.

- **Prompt path (nothing changed).**
  - mise's existing hook-env fast path compares its watch files and session
    state, and returns early.
  - The flake adds `flake.nix`, `flake.lock`, the trust entry, the project's
    **layer generation file**, and files from the `ActivationCache` trace
    (stored in the payload) to the session's `watch_files`.
  - **Layer generation.** Every successful prepare (`mise install`, or a
    refreshing `mise x`/`mise run`/`mise flake develop`) rewrites
    `$MISE_STATE_DIR/flake/<project key>/generation`. The session watches it
    even when no layer is prepared yet, so after a "not prepared" prompt the
    next prompt recomputes as soon as `mise install` finishes. hook-env's
    existing `latest_update` comparison is what notices the new mtime.
  - **Trace size.** The trace records every path evaluation read (#464 does
    not truncate it). The session watches all of them up to
    `flake.watch_limit` (default 256 files, about 0.3 ms of `stat`s). Beyond
    that it watches the first files of the trace, which are the flake's own
    `.nix` files, plus the generation file. For a shell whose trace exceeds
    the limit, the change path re-checks the whole trace on every `cd` into
    the project and every explicit command, and activation prints once,
    when the layer is applied: `mise: flake shell .#default reads N files;
    edits to most of them are noticed on cd or "mise install"`. Raising the
    limit trades prompt time for promptness.
  - When `env_cache` is on, `compute_env_cache_key` also includes the cache
    entry identity and the capture digest.
  - Target: no measurable change from today's hook-env fast path.
- **Change path (a watched file changed, or `cd` into the project).**
  1. **`ActivationCache::lookup`** (about 0.4 ms in #464) against the checkout.
     A hit's `payload` holds everything activation needs: the layer's own
     values (the captured variables, and the `PATH`/`XDG_DATA_DIRS` entries it
     prepends), the input-tree identity, and the hook-capture key. It never
     holds values composed against an inherited env: `mise install` runs in
     another shell than the prompt, so composition with the current inherited
     env (`dev_shell_layer`) happens at step 3, on every apply.
     The derivation graph is never decoded on this path (it costs 30–130 ms).
  2. **A seal check of the host-visible input tree.** This stats one seal
     marker per top-level store object, not every file, and costs O(objects).
     That is a few hundred stats for a nixpkgs shell. Full per-file fingerprint
     verification belongs to explicit commands.
  3. **Compose** layers 0–6 as `mise x` would, and emit the diff.
  - Target: under 10 ms beyond today's hook-env on a hit. For comparison,
    nix-direnv's cached reload is in the tens of milliseconds.
- **Miss (the flake or something it read changed).**
  - If an earlier layer for this project and selection exists, apply it and
    print one line to stderr, once per change:
    `mise: flake shell .#default is out of date, run "mise install" to refresh`.
    This is open question 3.
  - With no earlier layer, apply none and print:
    `mise: flake shell .#default is not prepared, run "mise install"`.
  - Nothing is ever evaluated or built from the prompt. Evaluation alone takes
    1–1.7 s warm, and a new derivation would need setup, which is package
    code, so evaluating would not produce a usable layer anyway.
- **Untrusted project.** No layer, and mise's existing untrusted-config
  message.
- **Leaving the directory** reverts the whole layer through `__MISE_DIFF`, like
  any other mise env.

Why trusting the seal on the prompt path is acceptable:

- The relocated tree is read-only, user-owned and under a 0700 private root.
- Changing it needs the same user's write access, which could just as well
  edit `~/.zshrc`.
- Explicit commands still run the fingerprint check, and fall back to reading
  bytes on a mismatch.

### Explicit commands refresh the layer

| Command | Flake layer behavior |
|---|---|
| `mise install` | Evaluate, realize, make inputs host-visible, capture env, store the `ActivationCache` entry with its payload, and bump the layer generation. This is the "prepare" step for activation. |
| `mise x`, `mise run` | Use a cache hit after a full fingerprint check. On a miss, refresh like `mise install` when `exec_auto_install` or `task.run_auto_install` allows it (both default to true). Otherwise fail with the miss. |
| `mise x --hook` | Like `mise x`, then run the hook. In `capture` mode it also refreshes the hook capture. |
| `mise run --hook` | Like `mise run`, then run the hook in each task. Never records a capture. |
| `mise flake develop` | Refresh, then launch. In `capture` mode it also refreshes the hook capture. |
| `mise env` | Like `mise x`. |
| `mise shell --flake` | Refresh like `mise x`, then set `MISE_FLAKE`. Later prompts apply the layer from the cache. |
| `hook-env` | Never refreshes (see above). |

**Offline.** `mise x` and `mise run` refresh from local receipts and pins as
develop does today. They fail closed with the named missing input when
something would need the network. Activation needs no network at all.

### Fail-closed rules

- A capture or input tree that fails verification is never applied. Explicit
  commands error. Activation omits the layer and warns.
- A layer whose trust entry was revoked (`mise trust --untrust`) is never
  applied, even from cache. The payload is bound to the trust entry's identity.
- A capture never contains sandbox-only paths: they are rejected at capture
  time (see "What the capture contains").

## Fewer user-facing flags

| Flag today | Proposal | Why it's safe |
|---|---|---|
| `--shell-hook` | gone; the hook runs in develop, `--no-hook` opts out | explicit command, trusted project |
| `--snapshot` | `--sandbox=snapshot` | same behavior |
| `--with-packages` | gone; `[packages]` compose per Part 2 | layer 5 |
| `--build-import <DRV^OUT>` | gone. Import-from-derivation follows `nix.local_builds` (the generator builds in the sandbox like any other local build, announced first). New setting `nix.import_from_derivation = true` to refuse it. | builders are already sandboxed and announced; IFD only adds *when* they run |
| `--large-eval` | gone. Evaluate with the standard profile, then retry once with the large profile on a budget error, and log it. Setting `nix.eval_memory = "standard" \| "large" \| "auto"` (default `auto`). | grants no trust today |
| `--go-vendor <DRV>`, `--go-toolchain <PATH>` | gone. The planner identifies Go vendor derivations and their toolchain structurally. They run under the same local-build policy plus the Go proxy grant below. | the grant that matters is what may reach proxy.golang.org |
| `--public-go-module`, `--public-go-sum` | **trust grant** `go-proxy`, bound to the exact list of `module@version` names that would go to proxy.golang.org (see below). Setting `nix.go_proxy = "ask" \| "never"`. | the risk is leaking private module names; the user reviews every name before any is sent, and recording the grant removes "repeat offline" |
| `--allow-shallow-git <PIN>` | **trust grant** `shallow-git`: on first need, mise computes the pin itself and asks. It records `{project, flake.lock entry, pin}`, and a changed `flake.lock` entry re-asks. | today the user has to hand-assemble the pin; mise can do that and show it |
| `--no-build` | stays (backed by `nix.local_builds`) | |
| `flake run --sandbox` | stays | |

- **The Go proxy grant.** The risk is disclosure of private module names, so
  approval must come from reviewing those names, not from a count or a
  digest mise derived from the checkout.
  - `mise flake go-modules [FLAKE]` lists every `module@version` that the
    build would request from proxy.golang.org, sorted, one per line, and
    prints the SHA-256 of that list. It sends nothing. The list is exactly
    what the fetch is allowed to request, metadata-only (`/go.mod`) entries
    included. mise-pkg refuses any request outside it, so reviewing the list
    reviews every name that can leave the machine.
  - In a TTY, the first build that needs the proxy shows the same list
    (paged when it is long, with the count first) and asks once. `y` records
    `{project, list digest}`.
  - Without a TTY, the build fails with the list's digest and the commands to
    run: `mise flake go-modules` to review, then
    `mise trust --allow go-proxy=<sha256>`. The digest is supplied by the
    user after their review, as `reviewed_go_modules` requires today, and
    mise records the grant only if it matches the current list. The digest is
    the evidence of review: it can only be learned from the printed list,
    and it binds the grant to exactly those names. mise never fills it in
    itself, and nothing in the project can supply it.
  - Any change to the list (a new module, a new version) re-asks. Offline
    runs reuse the recorded grant.
- **Where grants live.** Grants go in mise's trust store, next to the
  directory's trust entry, with a `kind`, a `binding` digest and a timestamp.
  They don't go in the project, because a project must not grant itself
  permission to send names to a third party.
- **Inspecting and revoking.** `mise trust --show` lists grants, and
  `mise trust --untrust` drops them along with the trust entry.

## Shared mise-pkg pieces

What mise-pkg owns (CLI-independent, synthetic-fixture tested):

- **`DevShellEnv`**, built from a `DevShellPlan` with `capture_env()`. It runs
  setup in the sandbox over a given input tree and returns the filtered
  exports, the functions, the hook text and a digest, all serializable for the
  `ActivationCache` payload.
- **`DevShellInputs`**, the host-visible input tree.
  - **Linux:** generalizes `run_reused_trusted`'s durable relocated inputs
    from `develop/darwin.rs`.
  - **System store:** in place.
  - **Verification:** `seal_check()` (cheap), `verify_fingerprints()`
    (cold-run-speed), and `verify_bytes()` (today's).
- **`DevShellLaunch { env, bash, hook, functions, above, record, runtime }`**
  returns a `Command` with no sandbox and inherited stdio, and writes the
  launcher or rcfile to a caller-supplied private dir. It defines the
  functions before the hook and sets `above` again after it.
- **`mise_pkg_core::is_code_bearing` and `EnvPolicy`**, used by
  `DevShellEnv::data_variables`, `HookExports::data_variables` and
  `DevShellLayer::policy`.
- **`DevShellEnv::capture_hook(cwd)`** runs the hook on the live checkout in a
  non-interactive bash and returns the exported diff.
- **`mise_pkg_env::flake_layer(inherited, &DevShellEnv) -> overrides`** applies
  the prepend and replace rules. It is a pure function, so it's unit-testable,
  and it composes with the existing `activation()` for `[packages]`.

What stays in mise: config keys, trust store and prompts, precedence across
configs and tools, hook-env integration, and the CLI.

## Migration of the mise draft stack

The stack is draft and nobody merges it, so there's no compatibility to keep.
The plan adds new layers on top of the stack and leaves earlier layers in
place, adding a note to each earlier layer's description saying what is
superseded (open question 8).

| Layer | PR | Change |
|---|---|---|
| nix/01–04 | #17141–#17144 | none |
| nix/05 libraries and apps | #17145 | none in code. Description: note that develop's sandbox-only behavior becomes `--sandbox` in nix/18. |
| nix/06 flake builds | #17146 | `--shell-hook` and macOS Seatbelt develop are superseded by nix/18 (Seatbelt stays for `--sandbox` and capture) |
| nix/07 install recovery | #17147 | none |
| nix/08 flake isolation | #17148 | `--snapshot` → `--sandbox=snapshot`. `--build-import`, `--allow-shallow-git`, Go flags and `--large-eval` are superseded by nix/21. Interrupt handling is unchanged and is reused by live develop (Ctrl-C goes to the foreground job via the TTY, not mise). |
| nix/09 store prune | #17149 | prune must keep the relocated host-visible input trees, captures and hook captures that a live `ActivationCache` entry references (leases already exist) |
| nix/10 workflow e2e | #17159 | the precedence doc text is replaced. `test_nix_mixed_workflow_slow` and `test_nix_flake_workflow_slow` are rewritten in nix/19 and nix/18. `scripts/nix-real-workflows.sh` gains a live-develop pass. |
| nix/11 local builds | #17161 | none; the same planner feeds capture |
| nix/12 locked fetches | #17172 | none |
| nix/13 store links | #17177 | none; hard-linked unchanged files make the Linux relocated tree cheap |
| nix/14 macOS reuse | #17179 | `develop/reuse.rs` becomes the shared host-visible input tree on both platforms (moves into mise-pkg `DevShellInputs`) |
| nix/15 develop Go proxy | #17181 | flags superseded by the `go-proxy` grant in nix/21 |
| nix/16 system store | (in progress) | live develop and the env layer use `/nix/store` in place when the system store is set up |
| **nix/17** flake-layer | new | the one layer: precedence insertion, `mise x`/`run`/`env --flake`, `--hook`, `--no-flake` |
| **nix/18** develop-interactive | new | Part 1, built on nix/17 |
| **nix/19** flake-config | new | `[flake]` key, task `flake =`, `MISE_FLAKE`, `mise shell --flake`, `mise install` prepares, `capture` |
| **nix/20** flake-activation | new | hook-env, `flake.activate`, stale handling, `mise env --explain` |
| **nix/21** flake-trust-policy | new | flags → settings and grants |

## Implementation plan

### mise-pkg first (each PR small and independently testable)

1. **`feat(nix-build): capture a dev shell's environment in the sandbox`.**
   `DevShellEnv` and `capture_env` on Linux and macOS, with the filtering and
   sandbox-path rejection rules.
   - Synthetic shells: `SSL_CERT_FILE` placeholder dropped; a leaked `/build`
     path rejected; functions captured; NUL-safe values; capture is
     deterministic across runs.
2. **`feat(nix-build): keep relocated dev shell inputs host-visible on Linux`.**
   Generalize the macOS durable relocated inputs, add `seal_check`, and use the
   fingerprint verification from cold-run-speed. Capture runs over this tree.
   - Tests: tamper after the seal is caught by `verify_fingerprints`; seal
     check cost stays O(objects).
3. **`feat(nix-build): launch an interactive dev shell on the host`.**
   `launch` for `$SHELL` and bash, rcfile and launcher generation, and hook
   exit semantics (hook `exit 0` ends the session).
   - Tests: pty-driven (Linux `script -qec`, macOS `script -q`) synthetic
     shell; `tty -s` true; stdin read; `$PWD` is the live dir and writes
     persist; argv with spaces and quotes survives; functions present only
     with bash.
4. **`feat(nix-build): record the exports a shellHook adds`.** `capture_hook`
   and its key.
   - Tests: only exports recorded; a hook that edits files is not replayed by
     anything; the key changes with the hook text.
5. **`feat(env): compose a dev shell layer`.** `mise_pkg_env::flake_layer`.
   - Tests: PATH and XDG_DATA_DIRS prepend, others replace, composes under
     `activation()` so package dirs come first.

Also needed from mise-pkg, already in flight: #464 (`ActivationCache`, needs
`payload` for the env), the fingerprint reuse from cold-run-speed, and #463
(system store).

### Then mise layers

The order follows option B: the layer comes first, and every entry point is
added on top of it.

- **nix/17 `feat(exec): apply a flake dev shell as an env layer with --flake`.**
  - The single implementation: evaluate, realize, make inputs host-visible,
    capture, and compose.
  - Splits the tool layer by source config to insert layer 2.
  - Adds `mise x`/`mise run`/`mise env --flake[=REF]`, `--no-flake` and
    `--hook`, with the trust prompt when a flag names an untrusted flake.
- **nix/18 `feat(flake): interactive develop on the live checkout`.**
  - `mise flake develop` re-implemented as `x --flake --hook` plus the
    launcher.
  - Adds `--bash`, `--no-hook`, `--sandbox[=snapshot]`, `--flake-only` and
    `MISE_FLAKE_SHELL`.
  - Removes `--shell-hook`, `--snapshot` and `--with-packages`.
- **nix/19 `feat(config): select a flake dev shell in mise.toml and per session`.**
  - `[flake]` and task `flake =`, with the schema.
  - `MISE_FLAKE` and `mise shell --flake`.
  - `mise install` prepares the layer, and `capture` mode.
- **nix/20 `feat(activate): apply the flake layer from cache in hook-env`.**
  - Watch files, the payload fast path and stale handling.
  - `flake.activate`, `mise env --explain`.
- **nix/21 `feat(flake): move build approvals into settings and trust grants`.**
  - `nix.eval_memory`, `nix.import_from_derivation`, `nix.go_proxy`.
  - The `go-proxy` and `shallow-git` grants, plus `mise trust --show`.
  - Removes the flags.
  - Independent of nix/17–nix/20, so it can land at any point.

### End-to-end tests that prove each workflow

All use the synthetic fixture (`e2e/fixtures/nix_flake_workflow.sh`, extended
with a shell whose hook writes a marker file and exports a variable). They use
an isolated home, a short `MISE_NIX_ROOT`, no ambient Nix and no credentials,
and run on linux-x64 and macos-arm64.

| Test | Workflow | Proves |
|---|---|---|
| `test_flake_selectors` (new, nix/17) | flake only + mixed | `mise x --flake -- cmd` and `mise run --flake` work with no `mise.toml`; the same precedence matrix as the key (mise `go` beats flake `go` either way); `--flake=.#ci` replaces the key's selection and `--no-flake` drops it; a task's own `flake =` beats `--flake`; the hook marker appears only with `--hook`; an untrusted flake named by `--flake` prompts in a TTY and fails without one; a code-bearing export (`BASH_ENV`) reaches the command only with `--hook`, and is reported otherwise; a `--hook` export does not override project `go` or `[env]` |
| `test_nix_flake_workflow_slow` (rewritten, nix/18) | flake only | develop via `script`: TTY, stdin, a write to the live checkout persists; hook ran exactly once; `--no-hook`; `--sandbox` still leaves `git status --ignored` clean; `--bash` has `genericBuild`; offline rerun with a dead proxy; no `mise.toml`/`mise.lock` created |
| `test_flake_develop_trust` (new, nix/18) | flake only | untrusted: TTY prompt, non-TTY error with hint; implicit trust runs setup but `--hook` still asks for the hook approval; the approval shows the hook digest; paranoid mode re-prompts on a changed hook; `--sandbox` runs the hook and `--sandbox --no-hook` does not; inside develop, `cd` to another project or `mise x --no-flake` removes the develop layer |
| `test_flake_trust_grants` (new, nix/21) | flake only | `mise flake go-modules` lists the names and sends nothing; the TTY prompt shows every name; a non-TTY `--allow go-proxy=<sha256>` with a wrong digest is refused; Go proxy grant recorded and reused offline; a changed module list re-asks; `nix.go_proxy = "never"` refuses; shallow Git grant bound to the lock entry |
| `test_nix_project_workflow_slow` (unchanged) | mise project | no `[flake]` means no layer and today's behavior |
| `test_nix_mixed_workflow_slow` (rewritten, nix/19) | mixed | precedence matrix: mise `go` beats flake `go`, flake beats a global tool, `[env]` beats a flake var, `{{env.X}}` sees the flake var, task env on top; two parallel tasks with different `flake =` and packages don't leak; `hook = "develop"` never writes the marker from `mise x`/`mise run`; `capture` replays the export without the marker; `MISE_FLAKE` and `mise shell --flake` select a shell for the session without running the hook; `flake.lock` edit leaves `mise.lock` alone and vice versa |
| `test_flake_activate` (new, nix/20) | mixed + flake only | `cd` before `mise install`: "not prepared" and no layer; after `mise install` the next prompt applies the layer without a `cd`; hook marker absent; `PATH` composes against the current shell's `PATH`, not the one `mise install` ran in; an edit to a file only the trace names is noticed; a devshell-style hook capture replays its `PATH` (placeholder removed); edit `flake.nix`: stale warning, last good kept; `mise install` refreshes; leaving reverts every flake var; offline activation works; untrusted dir gets nothing; `flake.activate = true` covers a flake-only dir |
| `test_flake_activate_perf` (mise-pkg harness, not CI-gating) | perf | `hyperfine` of `mise hook-env` on prompt and change paths for nix-direnv and git-hooks.nix shells on bamboo and jdx-mini-m6; target under 10 ms over baseline on a hit |

The real-project script (`scripts/nix-real-workflows.sh`) and mise-pkg's
real-flakes harness gain a live-develop and activation pass. That checks that
every dev shell working today also works as a layer, and records cold, warm
and activation timings.

## Risks

- **Relocating large Linux closures on first use.** A gcc-based shell can be
  gigabytes. Hard-linking unchanged files (nix/13) and the cold-run-speed work
  keep this to a one-time cost, and the system store avoids it entirely.
  Measure it in the harness before nix/17 lands.
- **Shells that need their hook** (numtide/devshell) look broken under
  activation with `hook = "develop"`. That is open question 1, and the
  detection hint keeps it from being silent.
- **`gitignoreSource` shells depend on every tracked file.** #464's precision
  limit means any edit makes the layer stale. Such traces usually exceed
  `flake.watch_limit`, so the prompt path notices edits to the flake's own
  files at once, and edits to the rest on the next `cd` or explicit command
  (see "Trace size"). This is sound but noisy when noticed. The stale warning
  is once per change, and the follow-up in #464 (origin-carrying strings)
  narrows it.
- **IFD evaluations are never cached by #464.** Such projects always miss on
  the change path, and run on their last good layer until `mise install`.
  Document it.
