# Interactive `mise nix dev`, the flake shell as a mise env layer, and one trust store

Status: **accepted 2026-12-19, then revised the same day for jdx's final calls.**
jdx accepted the five recommendations in "What jdx has to decide", then made
the final calls listed next, which override anything below that disagrees.
Open questions 1–3, 5, 7–9 and 11 are still open and default to their
recommendations until decided.
Scope: mise's Nix integration (jdx/mise draft stack `nix/01`–`nix/16`) and the
mise-pkg APIs it needs. References to mise source are to
`origin/nix/15-develop-go-proxy`. References to mise-pkg are to `main` at `d3f391d2`.

## jdx's final calls (2026-12-19)

1. **Commands.** `mise flake *` is dropped. Standalone Nix commands live under
   `mise nix <cmd>` and mirror `jdix <cmd>` one to one: `mise nix dev` (alias
   `develop`) replaces `mise flake develop`, beside `build`, `run`, `eval`,
   `info`, `ls`, `lock`, `update`, `prefetch`, `store` and `doctor`. `--flake`
   on `mise x`, `mise run`, `mise shell`, `mise env` and `mise activate`,
   `[flake]` in `mise.toml`, and `MISE_FLAKE` stay.
2. **Precedence follows mise's rule: an explicit CLI selection beats the
   project's `mise.toml`, which beats base layers** (see "Precedence"):
   - a persistent selection (`[flake]`, a task's `flake =`, `flake.activate`)
     sits below `[tools]` and `[env]`, so a mixed project's `mise.toml`
     extends or overrides the flake;
   - an explicit selection (`--flake`, or `MISE_FLAKE` from `mise shell
     --flake`) sits above every config layer, as `mise x node@24` beats
     `[tools] node = "20"`;
   - `mise nix dev` puts the flake shell on top as the primary environment,
     and `--with-packages` opts `[packages]` in.

   This reverses answer 2 in "What jdx has to decide" and correction 1 under
   "Testing the leaning".
3. **Code-bearing variables** are still dropped on data-only paths. The
   global `flake.env_accept_code` is replaced by per-project `env:<VAR>`
   grants, offered in the trust flow for runtime search paths. Shell and
   loader injection variables stay behind `--hook`, `mise nix dev` or an
   explicit `env:<VAR>` grant. Each drop prints one stderr line with the exact
   `mise trust --allow env:<VAR>` command (see "Code-bearing variables").
4. **One persistent trust and grant store**, shared by `mise trust` and
   `jdix trust`, replaces directory trust, hook approval, `nixConfig`
   acceptance and the Go, shallow-Git and eval flags (see "Part 3").
5. **Sandbox.** `mise nix dev` uses mise's `--deny-*` flags instead of a
   separate `--sandbox` (answer 4 in "What jdx has to decide").

## The central question: `mise x --flake` or develop-only?

jdx, on 2026-12-19: "i know originally we discussed `mise x --flake`. i'm not
sure if that's better or not." This section compares the two shapes and
recommends one. Everything after it follows the recommendation.

### The two options

**A. Develop-only.**
- The flake shell has one ad hoc entry point, `mise nix dev`.
- A `mise.toml` key makes `mise x`, `mise run` and activation use the shell
  persistently.
- There is no way to apply a flake shell ad hoc to a single `mise x` or
  `mise run`, other than nesting: `mise nix dev -- mise run test`.

**B. One layer, selected four ways** (the lead's leaning):

| Scope | mise today, for tools | Flake shell under B |
|---|---|---|
| One command | `mise x node@24 -- cmd` | `mise x --flake[=.#name] -- cmd`, `mise run --flake[=…] task` |
| This shell session | `mise shell node@24` (sets `MISE_NODE_VERSION`) | `mise shell --flake[=…]` (sets `MISE_FLAKE`) |
| Persistent | `[tools] node = "24"` | `[flake] shell = "name"` |
| Every prompt | `mise activate` | `mise activate`, unchanged |
| Nix muscle memory | — | `mise nix dev [.#name]`, a thin alias for `mise x --flake=.#name --hook -- <launcher>` |

All of these resolve to one selection and run through one implementation:
evaluate, realize, make the inputs host-visible, capture, then compose at a
fixed position.

### How they compare

| Criterion | A: develop-only | B: one layer, four selectors |
|---|---|---|
| **Discoverability** | Good for Nix users (`develop` is what they type). mise users must find a separate subcommand. | Same for Nix users, because `mise nix dev` remains. mise users find `--flake` in `mise x --help` and `mise run --help`, next to the tool args they already use. |
| **Consistency with `x`/`shell`/`activate`** | Breaks the pattern. A flake env is the only mise env you can't get through `x` or `shell`. | Matches it exactly: ad hoc, session, persistent and prompt, the same four scopes as tools. `MISE_FLAKE` works like `MISE_NODE_VERSION`. |
| **Ad hoc CI use** | `mise nix dev -- mise run test` nests. The inner mise sees the flake env as *inherited* (layer 0), *below* outer tools. That differs from the persistent key's precedence, so one project gives two answers. | `mise run --flake test` gives the same precedence as the key. |
| **Trust prompts** | One place, develop. | Prompt wherever the user *names* the flake on the command line (`--flake`, `mise shell --flake`, develop). That is the same rule as today's `trust_check` prompt, which fires on explicit commands, and hook-env never prompts. Key-based use goes through the existing config trust (the key lives in a config file that must be trusted). |
| **Precedence** | Two rules: develop is flake-on-top, and the key is flake-under-tools. | One rule. A selector chooses *which* shell; it never moves the layer. This is how `mise x node@24` picks a node without moving node's place in `PATH`. |
| **Hook** | Simple: the hook runs in develop. | Needs a rule (below). The rule is still simple: the hook runs only with `--hook`, which `develop` implies. |
| **Code paths** | Develop has its own launch path, and the layer is a second path. | One path. Develop is the same path with `--hook` and a launcher. |
| **Surface area** | Smaller: one subcommand plus a key. | Larger: `--flake` on `x`, `run`, `shell` and `env`, `MISE_FLAKE`, and the key. It adds no new concepts, just one flag on existing commands. |
| **Flake-only projects, no `mise.toml`** | `develop` works. | `develop` and `mise x --flake` both work, because neither needs a config. |

### Testing the leaning

The leaning holds, with three corrections.

1. **"Applies it on top of the mise env" should be "at the flake layer's
   fixed position."** (Reversed by jdx's final calls: an explicit `--flake`
   goes on top.)
   - If `--flake` put the flake on top, `mise x --flake -- go` would run the
     flake's `go`. Meanwhile `[flake] shell = "default"` plus `mise x -- go`
     would run mise's `go`. The same project would give two answers depending
     on how the flake was selected.
   - mise's own precedent decides it. CLI tool args and `MISE_<TOOL>_VERSION`
     change *what* is selected, never *where* it sits.
   - A user who wants the flake's toolchain over mise's uses
     `mise nix dev --flake-only`. That skips the mise layers entirely, as
     today's develop does.
2. **`mise nix dev` is `x --flake` plus two things:**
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
it: `mise nix dev` (implied, `--no-hook` to skip), or `--hook` on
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
  is the natural CI form. `mise nix dev --sandbox` can become an alias
  for it rather than a separate Bubblewrap path.
- Setup capture keeps using mise-pkg's sandbox either way.
- This is decision 4 below. jdx decided it: `mise nix dev` uses the
  `--deny-*` flags and has no `--sandbox`.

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
- It keeps `mise nix dev` for Nix users, and works with no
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
4. **Sandbox.** Should `mise nix dev --sandbox` fold into `mise x`'s
   existing `--deny-*` flags once inputs are host-visible, or stay a separate
   Bubblewrap/Seatbelt mode? *Recommendation:* fold it, after nix/18 shows the
   `--deny-*` flags cover the current tests.
5. **Which commands get `--flake`.** `x`, `run`, `shell` and `env`
   (recommended)? Or a subset, starting with `x` and `run`?

## Decision summary

0. **One layer, several selectors (option B above).** The flake shell is a
   single env layer. It is selected by
   `mise x`/`run`/`env --flake[=REF]`, `mise shell --flake`, `MISE_FLAKE`, or
   the `[flake]` key. `mise nix dev` is the same path with `--hook`, an
   interactive launcher and the layer on top. Where the layer sits depends on
   how it was selected (item 7).
1. **`mise nix dev` becomes a real dev shell.** With no command it opens
   an interactive shell, and with `-- cmd` it runs one command. Either way it
   runs on the **live checkout** with the user's TTY, stdin, network, `$HOME`
   and credentials, like `nix develop`. It is unsandboxed and inherits the
   environment, so it is impure. It runs the same way on Linux and macOS.
2. **The sandbox uses mise's `--deny-*` flags**, for CI and for reviewing a
   project you don't trust yet. `mise nix dev --deny-net --deny-write` is
   today's sandbox: a read-only checkout on Linux, no network and a temporary
   home. `--snapshot` runs on a disposable copy instead, and `--deny-all`
   adds mise's read and env restrictions.
3. **stdenv setup runs in the sandbox, once per shell, and its result is cached
   as data.** mise runs setup in the existing Bubblewrap or Seatbelt sandbox
   and records the exported variables (and, for bash, the functions). This
   captured environment is what both interactive develop and the mise env layer
   use. Package code never runs to compute an environment on `cd`.
4. **`shellHook` runs only when the command line asks for it, in an
   explicitly trusted project.** That means `mise nix dev` (`--no-hook`
   skips it) or `--hook` on `mise x`/`mise run`. Implicit trust never covers
   the hook. The first run asks to approve the evaluated hook, and a changed
   hook asks again (see "Trust prompt"). It never runs from `hook-env`,
   `mise shell`, `mise env`, the `[flake]` key alone, `MISE_FLAKE`, or
   directory discovery. A project can opt into **hook capture**: an explicit
   develop records the variables the hook exported, and activation replays
   them as data. Variables that carry code (`BASH_ENV`, `LD_PRELOAD`,
   `PROMPT_COMMAND`, …) are not applied as data: an explicit, trusted hook
   run applies them, and so does a per-project `env:<VAR>` grant (see
   "Code-bearing variables").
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
7. **Precedence, from lowest to highest:**
   - the inherited env;
   - tools from outer configs (global and parent dirs);
   - the **flake shell, when selected persistently** (`[flake]`, a task's
     `flake =`, `flake.activate`);
   - the project's `[tools]`;
   - every `[env]` (unchanged order);
   - `[packages]`, where mise applies them today;
   - the task's tools, env and packages;
   - the **flake shell, when selected explicitly** (`--flake`, `MISE_FLAKE`,
     `mise nix dev`).

   Put simply, a persistent flake is the project's base system, and
   `mise.toml` extends and overrides it. A global default tool does not shadow
   it. A flake named on the command line wins, as any explicit CLI selection
   does in mise.
8. **Activation never evaluates, fetches, builds or runs setup.** `hook-env`
   only applies cached, verified data. When the flake has changed, it keeps the
   last good layer and prints one line pointing to `mise install` or
   `mise nix dev`, which refresh it. Explicit commands (`mise install`,
   `mise x`, `mise run`, `mise nix dev`) refresh the layer as they
   auto-install tools today.
9. **Locks stay separate.** `flake.lock` pins the flake layer and `mise.lock`
   pins mise's layers. mise never writes `flake.lock`, `mise lock` never
   records the flake shell, and per-user build pins and captured environments
   are caches outside the repo, not locks.
10. **Fewer flags.** `--shell-hook`, `--go-vendor`, `--go-toolchain`,
    `--build-import`, `--large-eval` and `--allow-shallow-git` go away.
    `--public-go-module` and `--public-go-sum` become the per-project
    `go-proxy` **trust grant**, and a flake's `nixConfig` caches the
    `nix-config` grant. mise and jdix ask once in a TTY and record the answer
    in the shared trust store, so offline runs don't need them repeated.
    `--with-packages` stays, on `mise nix dev` only. `--no-build` stays.
11. **Host-visible paths.** The env layer has to work outside any namespace, so
    the shell's inputs live at paths the host can see. By default that is a
    durable relocated copy under the private Nix root, on Linux as well as
    macOS. With the opt-in system store (jdx/jdix#463), it is
    `/nix/store` itself, with no relocation.
12. **Delivery.** mise-pkg comes first, in five small PRs: env capture, Linux
    host-visible inputs, the interactive launcher, hook capture, and layer
    composition helpers. mise follows as five new stack layers on top of
    `nix/16` (`nix/17`, then `nix/19`–`nix/22` on the stack session's
    `nix/18`), not as rewrites of `nix/05`–`nix/15`.

## Open questions for jdx

1. **Default hook policy for the env layer.** Should it be `develop` (hook only
   inside `mise nix dev`), or `capture` (activation replays the hook's
   recorded exports)? `numtide/devshell` shells only get a usable `PATH` from
   their hook (`naked-stdenv` sets `PATH=/path-not-set`), so `develop` leaves
   them broken under activation. *Recommendation:* default to `develop` and
   detect devshell-style shells. When the captured `PATH` is unusable,
   activation prints a single hint about `[flake] hook = "capture"`.
2. **Default shell.** Should `mise nix dev` open `$SHELL` (like direnv)
   or bash (like `nix develop`)? *Recommendation:* `$SHELL`, with `--bash`.
   Which bash should `--bash` use? *Recommendation:* the closure's
   `bashInteractive` if present, then the host's `bash`, then stdenv's
   non-interactive bash with a warning.
3. **Stale layer on `cd`.** When the flake has changed and has not been
   refreshed yet, should activation keep the last good layer and warn
   (nix-direnv's behavior), or drop the layer and warn? *Recommendation:* keep
   it and warn.
4. **Decided:** the `--flake` decisions, by "What jdx has to decide" and
   jdx's final calls.
5. **Where the flake-only opt-in lives.** Is a global `flake.activate = true`
   (trusted directories only) acceptable for directories with no `mise.toml`,
   or should flake-only users write a one-line `mise.local.toml`?
6. **Decided:** grants replace the approval flags, and without a TTY the
   command fails with the exact `trust --allow` command (Part 3).
7. **Linux interactive develop over a namespace instead of relocation?** A
   non-isolating `bwrap --bind / /` that only adds `/nix/store` would start
   faster on a cold run. But the env layer needs host-visible paths anyway, so
   this design relocates on both platforms. Should the namespace be an
   optimization for develop only?
8. **Stack shape.** Should these be new layers `nix/17`–`nix/22` on top, with
   earlier layer descriptions noting what they supersede? Or should
   `nix/05`/`06`/`08`/`15` be rewritten so that flags which are later removed
   never appear? *Recommendation:* add new layers.
9. **`nix:` tools following the flake's nixpkgs.** Out of scope here, but a
   natural follow-up: a mixed project could make `nix:` tools resolve against
   the flake's `nixpkgs` input instead of mise's pinned source, giving one
   nixpkgs. Is that worth a separate design?
10. **Decided:** `mise nix update` exists, mirroring `jdix update`.
11. **Implicit trust and the env layer.** mise implicitly trusts the active
    config for `mise x`, `mise run` and `mise install` outside CI. Should that
    trust also allow the flake layer's sandboxed setup capture?
    *Recommendation:* yes for the sandboxed setup capture, as it allows tasks
    and `_.source` today. Never for the hook: `--hook` on any command, and
    `mise nix dev`, need an explicit `project` grant and the `hook` grant
    (see "Trust prompt").

## Background: what exists today

- `mise flake develop` is in `src/cli/flake/develop.rs` and
  `src/backend/nix_backend/flake/develop.rs`. It requires `-- cmd` and runs it
  in mise-pkg's `DevShellPlan`
  (`crates/jdix-nix-build/src/derivation/develop.rs`):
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
- jdix#464 (open) adds `ActivationCache`. It reuses an evaluation when
  nothing it read has changed. A hit costs about 0.4 ms to check, and callers
  can store their own `payload`.
- The cold-run-speed work adds stat-fingerprint reuse of relocated prefixes.
  It records fingerprints after the seal and verifies fail-closed, falling back
  to reading bytes.
- jdix#463 (open) adds the opt-in user-owned `/nix/store`, plus
  `DevShellPlan::run_in_system_store_trusted` on macOS.

## Part 1: interactive `mise nix dev`

### Command surface

```text
mise nix dev [FLAKE] [--bash] [--no-hook] [--with-packages]
             [--deny-net] [--deny-write] [--deny-all] [--snapshot]
             [--no-build] [-- COMMAND...]
```

`mise nix develop` is an alias, and `jdix dev` takes the same arguments.

| Invocation | Behavior |
|---|---|
| `mise nix dev` | Interactive `$SHELL` with the flake shell on top of the mise env, with the hook, in the cwd on the live checkout |
| `mise nix dev --bash` | Interactive bash with stdenv functions; the hook runs inside it |
| `mise nix dev -- make test` | Runs `make test` after the hook, then exits with its status (`nix develop -c`) |
| `mise nix dev --no-hook -- make` | Same, without the hook |
| `mise nix dev --with-packages` | Also applies `[packages]`, below the flake shell |
| `mise nix dev --deny-net --deny-write -- make` | Today's sandbox: read-only checkout (Linux), no network, temp home |
| `mise nix dev --snapshot -- make` | Today's `--snapshot`: a disposable copy of the checkout, no network, temp home |

Removed: `--shell-hook`, `--sandbox`, `--flake-only` (the flake shell is on
top, so it already wins every conflict), and the approval flags listed under
"Fewer flags" below.

Under option B, develop is not its own implementation:
`mise nix dev REF -- cmd` runs exactly `mise x --flake=REF --hook -- cmd`,
with `[packages]` left out unless `--with-packages` is given, and the
interactive form runs the launcher in place of `cmd`. Every row above except
`--bash` has a `mise x` spelling.

`IN_NIX_SHELL` is `impure` in live mode and `pure` under a `--deny-*` flag or
`--snapshot`. mise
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
   stdenv's functions, runs the hook, and starts the shell or command in the
   cwd. When the layer is not on top (`mise x --hook` with a persistent
   selection), it first sets the layers above the flake again (see
   "Precedence"). Nothing is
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
classifies them in `jdix_core::is_code_bearing` (`crates/jdix-core/src/env_code.rs`), and `DevShellEnv` and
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
| Libraries and plugins | `GCONV_PATH`, `GTK_MODULES`, `GTK3_MODULES`, `GTK_PATH`, `GTK_EXE_PREFIX`, `GTK_IM_MODULE`, `GTK_IM_MODULE_FILE`, `GDK_PIXBUF_MODULE_FILE`, `GDK_PIXBUF_MODULEDIR`, `GIO_EXTRA_MODULES`, `GIO_MODULE_DIR`, `QT_PLUGIN_PATH`, `QT_QPA_PLATFORM_PLUGIN_PATH`, `GST_PLUGIN_*`, `VK_*`, `LIBGL_DRIVERS_PATH`, `__EGL_VENDOR_LIBRARY_DIRS`, `__EGL_VENDOR_LIBRARY_FILENAMES`, `GBM_BACKENDS_PATH`, `OPENSSL_CONF`, `OPENSSL_CONF_INCLUDE`, `OPENSSL_MODULES`, `OPENSSL_ENGINES` | modules, plugins, drivers or providers loaded into unrelated programs |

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

Code-bearing names come in two classes (`jdix_core::code_class(name) ->
Option<CodeClass>`):

- **`CodeClass::RuntimePath`**: a list of directories a runtime or the loader
  searches for libraries, modules or plugins, plus `NODE_OPTIONS`. These are
  `PYTHONPATH`, `RUBYLIB`, `PERL5LIB`, `PERLLIB`, `GEM_PATH`, `R_LIBS`,
  `R_LIBS_USER`, `R_LIBS_SITE`, `LD_LIBRARY_PATH`, `DYLD_LIBRARY_PATH`,
  `DYLD_FALLBACK_LIBRARY_PATH`, `QT_PLUGIN_PATH`, `GIO_EXTRA_MODULES`,
  `GST_PLUGIN_PATH*`, `GST_PLUGIN_SYSTEM_PATH*` and `NODE_OPTIONS`. A dev
  shell sets them routinely and a developer usually wants them, so the trust
  flow offers them.
- **`CodeClass::Injection`**: every other code-bearing name. The value is a
  command, a startup file, a preloaded library, an exported function or
  options naming code (`BASH_ENV`, `PROMPT_COMMAND`, `LD_PRELOAD`,
  `DYLD_INSERT_LIBRARIES`, `BASH_FUNC_*`, `GIT_SSH_COMMAND`, …). The trust
  flow never offers them; only an explicit `trust --allow env:<VAR>` grants
  one.

The rules:

- **Data-only consumers** drop code-bearing variables that the project has
  no `env:<VAR>` grant for: activation, `mise shell`, `mise env`,
  `mise x`/`mise run` without `--hook`, and the composition of the layer
  (`DevShellLayer { policy: Some(..) }`). Each dropped name gets one stderr
  line, never the value, once per command, and once per change under
  activation:
  ```
  mise: left out PYTHONPATH from the flake shell (it loads code into Python); allow it with: mise trust --allow env:PYTHONPATH
  mise: left out BASH_ENV from the flake shell (it runs code in every bash); run with --hook, or allow it with: mise trust --allow env:BASH_ENV
  ```
- **Explicit, trusted hook runs** (`mise nix dev`, `--hook`) apply every
  captured variable and the functions, as `nix develop` does, after the hook
  approval.
- **`env:<VAR>` grants.** A grant lets this project's flake layer set that
  one variable on data-only paths. It lives in the trust store, never in a
  project's config: a project must not grant itself code on the host. In a
  TTY, when the project has an explicit `project` grant, the first
  data-only command that would drop a `RuntimePath` variable asks once,
  listing the names and the flake output that sets them; `y` records one
  grant per name. Implicit trust never records a grant, so without an
  explicit `project` grant there is no prompt, and the stderr line names
  both: `mise trust --allow project --allow env:PYTHONPATH`. Without a TTY,
  or for an `Injection` name, the stderr line is the only prompt. mise passes the granted names as
  `EnvPolicy::DenylistExcept(granted)`. The grant pins the name, not the
  value: values are store paths that change with every `flake.lock` update,
  and asking again on each update would train users to say yes.
- **Allowlist mode.** `EnvPolicy::Allowlist` keeps only reviewed names, and
  never a code-bearing one. mise exposes it as a setting,
  `flake.env_allowlist = [...]`, for users who want the layer to carry only
  named variables. It ignores `env:<VAR>` grants, and says so once when the
  project has any.
- A recorded hook export is replayed under the same rule, so a hook that sets
  `PROMPT_COMMAND` takes effect only when the hook runs again, explicitly, or
  when the project has an `env:PROMPT_COMMAND` grant.

### `$SHELL` versus bash

- **Default (`$SHELL`).** mise writes a short launcher script into a private
  0700 runtime dir. The script runs in a non-interactive bash on the live
  checkout, with the composed env. It defines stdenv's captured functions,
  so a hook can call `addToSearchPath` and the like as under `nix develop`,
  then runs the hook. If the hook exits, the session ends with its status,
  as in `nix develop`. Otherwise, when the layer is not on top, the script
  sets the layers above the flake again (see "Precedence"). Then it `exec`s
  `$SHELL` (or the command). The
  functions are not exported, so they are gone after the `exec`. The user
  keeps their own prompt, completions and rc files. They get the hook's
  exports but not its functions or aliases, the same trade direnv and
  nix-direnv make. If `$SHELL` is unset,
  or is a shell mise can't identify, mise falls back to bash.
- **`--bash`.** An interactive bash with `--rcfile` set to a generated file.
  That file defines the `declare -f` functions and runs the hook, then sets
  the layers above the flake again when the layer is not on top.
  `genericBuild`, `unpackPhase` and the other phase functions work,
  for people who use the dev shell to debug builds. Which bash to use is open
  question 2.
- **Rules for generated files.** mise never interpolates user arguments into
  generated shell text. Values are passed as `declare -x` lines produced by
  mise's own quoting, and argv goes through `"$@"`. The files are removed when
  the session ends. They never live in the checkout.

### Trust prompt

A trusted directory may run its code on explicit commands. That code
includes `[env] _.source`, tasks, and now stdenv setup in a sandbox plus the
hook on the host. Both steps below record grants in the shared trust store
(Part 3).

Trust comes in two steps, because the hook is known only after evaluation,
and evaluation needs trust.

1. **The `project` grant, before anything is evaluated.** It covers
   evaluation, realizing inputs and the sandboxed setup capture.
   - **Untrusted, TTY.** The first command that needs the layer prompts once,
     with mise's existing trust prompt and flake-specific text. It names what
     will run, without evaluating:
     ```
     mise runs the stdenv setup of the flake in /home/u/proj, in a sandbox,
     and puts its development shell in this command's environment.
     Trust /home/u/proj? [y/N]
     ```
     `y` records the `project` grant, as `mise trust` does.
   - **Untrusted, no TTY.** The command fails with today's message and the
     exact command, `mise trust --allow project /home/u/proj`.
   - **Implicit trust.** mise implicitly trusts the active config for `exec`,
     `run` and `install` outside CI and paranoid mode. That covers this step,
     the same way it covers tasks and `_.source` today, and nothing more.
2. **The `hook` grant, after evaluation, before the hook first runs on the
   host.** `mise nix dev` and `--hook` on `mise x`/`mise run` need an
   explicit `project` grant (implicit trust is not enough), and then show the
   evaluated hook:
   ```
   The shellHook of /home/u/proj#default runs with your permissions,
   network and files (24 lines, sha256 3f9a…). [v]iew, [y]es, [N]o?
   ```
   `v` pages the hook text. `y` records a `hook` grant pinned to the
   attribute and the hook's SHA-256. A changed hook asks again, in every
   mode: the grant approves this text, not the project's future hooks.
   Without a TTY the command fails with the exact pinned command,
   `mise trust --allow hook:.#devShells.x86_64-linux.default=sha256:3f9a…`.
   `mise trust --show hook` evaluates and prints the current hook text and
   its digest, so it can be reviewed first.
   - **`yes` and `MISE_YES` never record a grant.** Only the prompt's answer
     or `trust --allow` does, so a CI setting meant for other prompts cannot
     approve a hook nobody read.

- **The sandbox flags.** Under `--deny-*` or `--snapshot`, develop runs the
  hook in the sandbox too, by default, and `--no-hook` skips it, the same
  rule as live develop. CI can run setup-only shells with
  `--deny-net --deny-write --no-hook`. The `project` grant stays required,
  because setup and builders run regardless. The `hook` grant is not
  needed when the sandbox the hook finally gets has no network and no
  write access outside its own private temporary directory:
  `--deny-net` with `--deny-write`, `--deny-all`, or `--snapshot`. The
  check is on the resolved sandbox, not on the deny flags: any
  `--allow-write` or `--allow-net`, on the command line or from settings,
  brings the `hook` grant back, as does a single deny flag alone. The rule
  is the same on every command, so
  `mise x --flake --hook --deny-net --deny-write -- make` needs no `hook`
  grant either.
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
| `--deny-*`, `--snapshot` | Bubblewrap, ro checkout or snapshot | Seatbelt, snapshot only (no live checkout), buffered output as today |
| Hook under the sandbox flags | Yes (today's `HOOK`) | New: run the hook in Seatbelt too, so the flags match |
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
- **The sandbox flags offline** work exactly as today.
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
  - **Develop's selection lasts the session.** `mise nix dev` puts the
    flake shell on top as the session's primary environment, as
    `nix develop` does. Inside that shell, `hook-env` and `mise x` compare
    their own selection with the marker's, never the cwd: `cd` alone, into
    a subdirectory, a sibling, or another project with no selection of its
    own, keeps the layer. The marker's selection stays active while the
    cached drv path still matches.
  - **Only another explicit selection replaces it.** Develop's selection is
    explicit, so it beats config, as any CLI selection does: a `[flake]`
    key, a task's `flake =` or `flake.activate` in the directory now in use
    does not replace it, and adds no second flake layer below it. A new
    `MISE_FLAKE` (from `mise shell --flake`), `--flake=REF` naming another
    shell, or `--no-flake` replaces it. mise
    reverts `__MISE_FLAKE_DIFF` from the base, removes both markers for
    children, and composes the new selection (or none). The hook's live
    side effects stay, as they do after leaving a `nix develop` shell.
  - `mise nix dev` inside develop starts a fresh composition from the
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
  - Which shell, weakest to strongest: key, `MISE_FLAKE`, `--flake`, the
    task's own `flake =`. The task declares what it needs, so its `flake =`
    still picks the shell when `--flake` is given.
  - Where the layer sits follows the selector that won. A config selection
    (key, task `flake =`, `flake.activate`) puts it at layer 2. An explicit
    one (`--flake`, `MISE_FLAKE`) puts it at layer 7, above every config
    layer. `mise shell --flake` is explicit: it is the session form of
    `mise x --flake`, as `mise shell node@24` is of `mise x node@24`.
  - **The anchor.** Layers 1 and 3 split configs by an anchor directory,
    which depends only on where the flake is, never on the selector: the
    root of the Git worktree that contains the flake's directory, or,
    outside Git, the flake's own directory. Configs in the anchor directory
    or below it are project tools (layer 3). Configs above it, and the
    global config, are outer tools (layer 1). In a monorepo, every config
    inside the repository is the project's. Outside Git there is no
    repository boundary: a flake kept in a subdirectory then puts the root
    config's tools below it. The anchor matters only at layer 2; an explicit
    selection is above every config however they split.
- **Flake-only, no `mise.toml`:** set `flake.activate = true` in the global
  config. Activation then treats a trusted directory with `flake.nix` as if a
  config there said `shell = "default"`. `mise x` and `mise run` do the same.
  Without the setting, nothing changes for flake-only directories:
  `mise nix dev/run/build` still work with no config.

### Precedence

Lowest to highest. Each layer is computed from the one below it. The flake
shell is at layer 2 or layer 7, never both (see "Opt-in").

| # | Layer | Source | Notes |
|---|---|---|---|
| 0 | Inherited env | `PRISTINE_ENV` (the process env with `__MISE_DIFF` reversed) | |
| 1 | Outer tools | `[tools]` from configs above the anchor (global, parent dirs): bins and `exec_env` | e.g. a global `node` |
| 2 | **Flake shell, persistent** | captured setup env (+ captured hook exports if `hook = "capture"`, or the live hook's exports with `--hook`) | `PATH`, `XDG_DATA_DIRS` prepend; others replace; code-bearing ones only with `--hook` or an `env:<VAR>` grant |
| 3 | Project tools | `[tools]` from configs in the anchor directory or below: bins and `exec_env` (`GOROOT`, `JAVA_HOME`, …) | tool bins go **before** a layer-2 flake's `PATH` |
| 4 | `[env]`, all configs | non-tool directives, global first and closest last, then `tools = true` directives, as today | templates see layers 0–3 (`{{env.PKG_CONFIG_PATH}}` includes a layer-2 flake's); `_.path` stays ahead of tool bins |
| 5 | `[packages]` | where mise applies them today (`mise x`, tasks; not hook-env); under `mise nix dev` only with `--with-packages` | prepends pkg-config/CMake dirs onto what 0–4 produced (`jdix_env::activation`) |
| 6 | Task | task tools, `env`, task `[packages]`, task `flake =` override | computed per task from a fresh base, as `prepare_task_context` does today |
| 7 | **Flake shell, explicit** | as layer 2, selected by `--flake`, `MISE_FLAKE` or `mise nix dev` | the same prepend and replace rules over 0–6, so its `PATH` entries come first and its variables win |

Where this goes in the code:

- **Layers 1 and 3** split today's single tool layer in `env_from_tools`
  (`toolset_env.rs:698-727`) and `list_paths` by each tool's source config
  (`ToolSource`).
- **Layer 2** is inserted between them, both for variables and for
  `tool_paths` in `list_final_paths_split`.
- **Layer 7** is `dev_shell_layer` applied over the finished env, as
  `[packages]` is applied today. A live hook at layer 7 runs last and needs
  nothing below: its exports win, as under `nix develop`.
- **A live hook stays at layer 2.** The hook runs after the whole env is
  composed, so its exports would otherwise replace layers 3–6. The launcher
  therefore gets what layers 3–6 set (`DevShellLaunch::above`) and sets it
  again after the hook: their variables win, and the project's tool bins go
  back ahead of the hook's `PATH` entries. Variables only the hook sets stay.
- **Layers that read the hook's exports.** Setting saved values again is
  exact only when layers 3–6 do not read layer 2. `[env]` templates
  (`{{env.PKG_CONFIG_PATH}}`) and `tools = true` directives do. When the
  composition has any of them, the launcher records the hook's exports and
  runs mise's internal `mise nix __compose --exports=<file>`. That
  recomposes layers 3–6 over layer 2 plus the recorded exports, as data,
  and prints the changed variables NUL-separated. The variables the hook
  unset (`HookExports::removed`) are removed from the whole base, layers
  0–2, not only from layer 2: the live shell no longer has them, so a
  template must not read an inherited or outer-tool value back either.
  Layers 3–6 may still set them, as they could after any unset. The
  output is a list of NUL-terminated records, in order: `name=value` sets
  a variable, and a bare `name`, with no `=`, unsets one. For a variable
  the launcher set from `above` that the recomposition no longer sets,
  such as a template that reads a variable the hook removed, `__compose`
  prints the value the base gives it (layers 0–2 with the recorded
  exports, less the hook's removals), since setting `above` replaced that
  value in the live shell; it prints an unset only when the base has none.
  `__compose` already composes that base, so it needs no other input. The
  hook's own unsets need no record, since the live shell already lacks
  them. `PATH` is always a full value, never a
  prefix. The launcher applies the records in the same Bash, after
  `above`, with the same checks: each name is cleared first, a set value
  is compared in full afterwards, and a record it cannot apply, a
  malformed record or a non-zero exit from `__compose` ends the session
  with status 125. For a command it then
  `exec`s the command; for `--bash` the interactive shell stays, with
  stdenv's functions. The hook runs once. This step applies only when the
  hook runs live at layer 2 (`--hook` with a persistent selection), even
  with a recorded capture: the live exports can differ from the record,
  and the record leaves out code-bearing variables and `PATH` changes it
  cannot replay. At layer 7 (`mise nix dev`, `--flake --hook`) nothing is
  above the flake, so the hook runs last, its exports win, and nothing is
  set again or recomposed. Only runs that do not run the hook use a
  matching `hook = "capture"` record as part of layer 2.
- **Layer 4 is unchanged.** Every `[env]` stays above the flake, including the
  global config's, because an explicit `[env]` entry is always user intent.
  Keeping it unchanged also leaves `Config::load_env` and its cache untouched.

What this means in practice:

- **A persistent flake is the project's base system, and `mise.toml`
  extends and overrides it.** If the flake provides `go` 1.22 and `mise.toml` says
  `go = "1.23"`, `go` is 1.23. If the flake sets `RUST_LOG` and `[env]` sets
  it too, `[env]` wins.
- **The flake beats less specific tools.** A global `node = "22"` does not
  shadow the project flake's node 18, and a global `go`'s `GOROOT` does not
  override the flake's. Without this rule, a user's global tool defaults would
  silently override every project's flake. A global `[env]` entry still wins,
  because it names a variable explicitly.
- **A flake named on the command line wins.** `mise x --flake -- go`
  runs the flake's `go` even when `mise.toml` says `go = "1.23"`, and
  `mise run --flake test` gives the task the flake's variables over its
  `env`. Without `--flake` the same project gives mise's `go`: the user
  chose, as with `mise x go@1.22`.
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
  `mise run` and shared as immutable data, plus that task's layers 5 and 6,
  then layer 7 when the flake was selected explicitly (`mise run --flake`,
  `MISE_FLAKE`), so the flake is above the task's own `env`. Nothing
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

| `hook =` | `mise nix dev`, `mise x --hook`, `mise run --hook` | `hook-env`, `mise shell`, `mise env`, `mise x`/`run` without `--hook` |
|---|---|---|
| `develop` (default) | runs the hook | setup env only |
| `capture` | runs the hook. `mise nix dev` and `mise x --hook` then record which exported variables it added or changed, as data; `mise run --hook` does not record | applies setup env + recorded hook exports, if the recording matches the current hook text and setup env; otherwise setup env only + one warning |
| `never` | doesn't run it (same as `--no-hook`) | setup env only |

- **`--hook` in tasks.** With `mise run --hook`, each task that uses the layer
  runs the hook in its own bash before its command, so no hook *environment*
  crosses tasks: variables, functions and options stay in that task's bash.
  Side effects on the checkout do cross: hooks share the live checkout, and
  many write to it (git-hooks.nix installs `.git/hooks`). mise therefore
  runs hooks one at a time per checkout, under a lock in the runtime
  directory, so two tasks never run the same hook at once. The task commands
  still run in parallel. A hook or task running under the lock may itself
  start `mise run --hook` (or develop) for the same checkout. Waiting for
  the lock its ancestor holds would deadlock, so locks are nested by depth:
  the holder of the lock at depth N passes N to its children through the
  environment, and a nested invocation takes the lock at depth N+1. Sibling
  hooks inside that nested run still go one at a time on it, while the
  ancestor keeps depth N. Depth only grows down the chain, so no two
  processes wait for each other. A hook that writes a file a sibling task
  reads affects that task, as it would under `nix develop` in two
  terminals.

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
- **Refreshing a capture.** `mise nix dev` and `mise x --hook` refresh
  it; develop is `mise x --flake --hook` under option B, so this is one rule.
  `mise run --hook` runs the hook once per task, possibly in parallel, and
  does not record. Activation never does.

### Activation (`mise activate`, `hook-env`)

**The rule:** activation applies only cached, verified data. It never
evaluates, fetches, builds, runs setup, or runs the hook.

- **Prompt path (nothing changed).**
  - mise's existing hook-env fast path compares its watch files and session
    state, and returns early.
  - The flake adds `flake.nix`, `flake.lock`, the project's trust file, the project's
    **layer generation file**, and files from the `ActivationCache` trace
    (stored in the payload) to the session's `watch_files`.
  - **Layer generation.** Every successful prepare (`mise install`, or a
    refreshing `mise x`/`mise run`/`mise nix dev`) rewrites
    `$MISE_STATE_DIR/flake/<project key>/generation` with a new value: 128
    random bits in hex, written to a temporary file and renamed into place
    under the project's prepare lock. A random value, unlike a counter,
    never repeats one a session stored, even after the file was deleted or
    damaged. The session stores the value it last applied (a missing file
    counts as empty), and every prompt reads the file and compares its
    value with the stored one. The order matters: prepare stores the layer
    in the `ActivationCache` before it writes the new value, and every
    recompute reads the file before it looks up the layer, whatever started
    it: a prompt that saw a new value, a changed watched file, or a `cd`
    into the project (step 0 of the change path). The value a session
    stores is then never newer than the layer it applied; a prepare that
    finishes between the two reads costs one more recompute at the next
    prompt, never a stale layer kept. A
    different value recomputes, even when no layer is prepared yet, so after
    a "not prepared" prompt the next prompt picks up the layer as soon as
    `mise install` finishes. This is a direct comparison, not hook-env's
    mtime check: `latest_update` only notices a file whose mtime is newer
    than the newest one it saw, so a watched file with a future timestamp,
    or a rewrite within the same millisecond, could hide the change. The
    read is one small file per prompt; a file that cannot be read or holds
    no valid value recomputes too.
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
  0. **Read the layer generation file** and keep its value for the session
     to store. This comes first on every entry to this path, so the stored
     value is never newer than the layer step 1 finds.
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
  3. **Compose** layers 0–7 as `mise x` would, and emit the diff. With
     `MISE_FLAKE` set (`mise shell --flake`), the flake is layer 7, above
     the project's tools and `[env]`.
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
| `mise nix dev` | Refresh, then launch. In `capture` mode it also refreshes the hook capture. |
| `mise env` | Like `mise x`. |
| `mise shell --flake` | Refresh like `mise x`, then set `MISE_FLAKE`. Later prompts apply the layer from the cache. |
| `hook-env` | Never refreshes (see above). |

**Offline.** `mise x` and `mise run` refresh from local receipts and pins as
develop does today. They fail closed with the named missing input when
something would need the network. Activation needs no network at all.

### Fail-closed rules

- A capture or input tree that fails verification is never applied. Explicit
  commands error. Activation omits the layer and warns.
- A layer whose grants changed (`mise trust --revoke`, `--untrust`) is
  never applied from a cache built under the old grants. Each payload
  records the digest of the grants it used (Part 3), and activation
  compares it with the project's trust file, which it watches.
- A capture never contains sandbox-only paths: they are rejected at capture
  time (see "What the capture contains").

## Part 3: one trust and grant store for mise and jdix

> **Changed since:** a project now has one answer: trusted, not trusted or ignored.
> A yes covers its hook and its variables, so the `hook` and `env:<VAR>` grants below
> are deprecated, and public Go modules need no grant. Caches keep theirs. The store
> and its files are as described here, plus the answer. The [security
> page](../architecture/security.md#one-answer-for-each-project) has the rules that
> count.

### What it replaces

Five approval mechanisms become one store with five grant kinds:

| Today | Grant |
|---|---|
| mise directory trust (`trusted-configs`) and jdix's project trust | `project` |
| hook approvals (`$MISE_STATE_DIR/flake-hooks`, nix/17) | `hook` |
| jdix's `trusted-settings.json` for caches and keys | `nix-config`. `--accept-flake-config` stays a one-shot flag for prompts that run code, never recorded |
| `--public-go-module`, `--public-go-sum` | `go-proxy` |
| `flake.env_accept_code` | `env:<VAR>` |

`--allow-shallow-git` and `--large-eval` need no grant (see "Fewer
user-facing flags"). mise's paranoid mode keeps its per-file config hashes
on top of the `project` grant.

### Where it lives

- **Crate:** `jdix-trust`, a new crate (name pending the integration
  lead's reservation). It holds the file format, matching, locking and
  revocation, and has no CLI, prompt or evaluation code. Each CLI owns its
  prompts and its `trust` command. Its dependencies are serde, sha2 and file
  locking, so a mise path with no flake (directory trust, `env:<VAR>`)
  does not pull in evaluation or builds.
- **Directory:** `$JDIX_TRUST_DIR` when set (for tests), else
  `$XDG_STATE_HOME/jdix/trust`, defaulting to `~/.local/state/jdix/trust` on
  Linux and macOS, and `%LOCALAPPDATA%\jdix\state\trust` on Windows. mise
  and jdix resolve it the same way, and `MISE_STATE_DIR` does not move it,
  so the two tools always see the same grants. It is state, not data or
  cache: store teardown, GC and cache cleaning never touch it.
- **Permissions:** the directory is 0700 and each file 0600, owned by the
  user. Opening refuses a directory or file owned by someone else, writable
  by group or others, or reached through a symlink, and then no grant
  applies. Anyone who can write a grant can run code as the user, so a store
  that might have been written by another user fails closed. Windows checks
  only ownership (security descriptor owner SID matching the current user's
  token SID, or `BUILTIN\Administrators` for elevated writes) and refuses
  reparse points where Unix refuses symlinks.

### File format

One JSON file per project, `v1/projects/<id>.json`, where `<id>` is the
lowercase SHA-256 of the canonical project root path. On Windows, a verbatim
disk prefix (`\\?\C:\...`) is stripped and an ASCII drive letter is
uppercased before hashing UTF-8 bytes so `\\?\c:\app`, `\\?\C:\app`, `c:\app`,
and `C:\app` share one id. Writes to two
projects never touch the same file, and `--untrust` deletes one file.

```json
{
  "format": 1,
  "root": "/home/u/src/app",
  "grants": [
    { "kind": "project", "granted": "2026-12-19T20:15:03Z", "via": "mise 2026.12.4" },
    { "kind": "hook", "flake": "nix", "attribute": "devShells.x86_64-linux.ci",
      "sha256": "3f9a…", "granted": "…", "via": "jdix 0.1.0" },
    { "kind": "nix-config", "substituters": ["https://cache.example.org"],
      "trusted_public_keys": ["cache.example.org-1:…"], "granted": "…", "via": "…" },
    { "kind": "go-proxy", "go_sum_sha256": "9c1e…", "granted": "…", "via": "…" },
    { "kind": "go-proxy", "module": "github.com/acme-public/*", "granted": "…", "via": "…" },
    { "kind": "env", "name": "PYTHONPATH", "granted": "…", "via": "…" }
  ]
}
```

- **The project root** is the directory a grant covers, canonicalized: for
  mise, the config root that `mise trust` names today; for a flake with no
  config, and for jdix, the flake's anchor (the Git worktree holding it, or
  the flake's directory outside Git). Grants cover every flake inside it.
  `flake` in a `hook` grant is the flake's directory relative to the root.
- **Machine-local paths** are fine here: the file never leaves the machine
  and is not a lock. Nothing from it goes into `flake.lock` or `mise.lock`.
- **Versions.** An unknown `format` fails closed, naming the version that
  wrote it. An unknown grant `kind` inside format 1 matches nothing but is
  kept on rewrite, so an older mise does not delete a newer jdix's grants.
- **`granted` and `via`** are for `--show`. Matching never reads them.

### Pins and matching

| Grant | Pin | Covers |
|---|---|---|
| `project` | none | evaluation, realizing inputs, sandboxed setup capture, mise's tasks and `_.source` |
| `hook` | the flake directory relative to the root, the attribute, and the hook text's SHA-256 | running that exact hook of that flake's attribute on the host. Two flakes in one project never share a grant. A new approval for the flake and attribute replaces the old pin, so going back to an old hook asks again |
| `nix-config` | the exact substituter URLs and public keys | a flake's `nixConfig` when every substituter and key it asks for is in the grant. A new one asks for the flake's current set, and `y` replaces the grant with it. It pins nothing else. The prompt settings are judged together, as the one `PS1` they compose: `bash-prompt-prefix`, `bash-prompt` and `bash-prompt-suffix` joined in that order, since an escape can be split across them. The composed prompt applies without asking only when it is inert: every backslash starts a display escape from a fixed list (`\u`, `\h`, `\H`, `\w`, `\W`, `\n`, `\r`, `\e`, `\a`, `\[`, `\]`, `\\`, `\t`, `\T`, `\@`, `\A`, `\d`, `\j`, `\l`, `\s`, `\v`, `\V`, `\!`, `\#`), `\$` is followed only by the end or a space, and there is no other `$` and no backquote. A piece the flake does not set (nix.conf's value, or the inherited `PS1` when there is no `bash-prompt`) joins as unknown text, never judged, so the user's own prompt never causes a refusal. The flake's pieces must then be inert next to any text: each passes on its own, one before unknown text does not end in `\$`, and one after unknown text starts with neither an octal digit, since unknown text ending in a backslash would turn it into a numeric escape (`\4` followed by `4(id)` is `$(id)`), nor `(`, `{` or `[`, since unknown text can end in `$` or `\$` (`\w\$` followed by `(id)` is `$(id)`). It may start with a backslash only for an escape whose output is fixed (`\[`, `\]`, `\e`, `\a`, `\n`, `\r`): the others insert text from the host, such as the directory, user or host name, which can itself start with `(`. Letters and the digits 8 and 9 stay allowed: `$name` and `$9` only show values. An empty flake value does not separate unknown text from the next piece. A user prompt that leaves `$(` or a backquote open is not guarded: it is broken on its own. Any other prompt, including one with a numeric escape such as `\044` or `\44`, may run code in the user's shell: it applies only for one run with `--accept-flake-config`, and is never recorded. A project's `jdix.toml` adds substituters only through this grant, like a flake's `nixConfig`. Other `nixConfig` settings follow #499's rules |
| `go-proxy` | a `go.sum` SHA-256, or a module pattern | a proxy fetch whose `go.sum` digest is granted, or whose every module path matches a granted pattern. mise-pkg still checks each `module@version` against the list before fetching |
| `env:<VAR>` | the name, compared without ASCII case | this project's flake layer setting that variable on data-only paths |

Every grant except `project` needs an explicit `project` grant as well.
mise's implicit trust records none, so no other grant is offered or applied
under it alone. `--untrust` removes
them all.

### Prompts, CI and the `trust` command

- **TTY.** The first command that needs a grant shows the concrete artifact
  and asks once: the path and what will run (`project`); the attribute,
  line count, digest and `[v]iew` (`hook`); each URL and key
  (`nix-config`); the count, `go.sum` digest and `[v]iew` for the names
  (`go-proxy`); the names, their class and the output that sets them
  (`env:<VAR>`). `y` persists the grant, online or offline, until its pin
  changes. `n` refuses this run and records nothing.
- **No TTY.** The command fails closed and prints the exact pinned command
  for the CLI that ran it, such as
  `mise trust --allow hook:.#devShells.x86_64-linux.default=sha256:3f9a… /home/u/proj`
  or the same arguments to `jdix trust`. CI runs that command, with the pin
  it reviewed, before the build. There is no environment-variable form: a
  nested mise inherits variables that a project's `[env]` or a task sets,
  and a project must not grant itself anything.
- **`trust --allow <grant>`** accepts `project`,
  `hook:<flake>#<attribute>=sha256:<hex>` (`<flake>` relative to the root,
  `.` for the root),
  `nix-config=sha256:<digest of the sorted URLs and keys>`,
  `go-proxy=sha256:<hex>`, `go-proxy:module=<pattern>` and `env:<VAR>`.
  Before recording a pinned grant it checks the pin against the current
  artifact, so a typo or a stale pin is refused. In a TTY, a bare `hook`,
  `nix-config` or `go-proxy` shows the current artifact and pins it after
  `y`. Without a TTY a bare form is refused: it would approve something
  nobody saw.
- **`trust --show [kind]`** lists the project's grants with their pins,
  `granted` and `via`. With a kind it also evaluates the current artifact
  and prints it with its pin (the hook text, the `nixConfig` set, the Go
  module list), so it can be reviewed before `--allow`.
- **`trust --revoke <grant>`** removes matching grants (`hook` removes every
  hook grant, `hook:<flake>#<attribute>` one). **`trust --untrust`** deletes the
  project's file.
- **`yes` and `MISE_YES`** never record a grant.

### Writing and caches

- **Writes** take an exclusive lock on `v1/lock`, read the project file,
  write a temporary file in the same directory, fsync it and rename it over
  the old one. Readers take no lock: a rename is atomic, so they see the old
  file or the new one.
- **Caches** record the grants digest they were built under: the SHA-256 of
  the canonical JSON of the grants they used, kind and pin only. A cached
  layer or `ActivationCache` payload whose digest no longer matches is not
  applied, so a revoke takes effect at the next prompt.
- **Migration.** mise keeps honoring its existing `trusted-configs` entries
  as `project` grants and writes new ones to this store. `mise trust
  --untrust` removes both. The nix/17 hook records are dropped: nothing has
  shipped. jdix's `trusted-settings.json` is not carried over.

### What jdx/jdix#495 and #513 provide

- `is_code_bearing(name)` decides what a data-only consumer drops.
- `code_class(name)` decides whether the trust flow offers an `env:<VAR>`
  grant (`RuntimePath`) or only prints the command (`Injection`).
- `EnvPolicy::DenylistExcept(granted)` applies the project's `env:<VAR>`
  grants. Its names come only from the trust store.

## Fewer user-facing flags

| Flag today | Proposal | Why it's safe |
|---|---|---|
| `--shell-hook` | gone; the hook runs in develop, `--no-hook` opts out | explicit command, trusted project |
| `--sandbox` | mise's `--deny-net --deny-write` | same behavior, and the flags mise users know |
| `--snapshot` | stays | same behavior |
| `--with-packages` | stays on `mise nix dev`, a boolean: every `[packages]` group, below the flake shell | `mise x` and tasks compose `[packages]` per Part 2 |
| `--build-import <DRV^OUT>` | gone. Import-from-derivation follows `nix.local_builds` (the generator builds in the sandbox like any other local build, announced first). New setting `nix.import_from_derivation = true` to refuse it. | builders are already sandboxed and announced; IFD only adds *when* they run |
| `--large-eval` | gone. Evaluate with the standard profile, then retry once with the large profile on a budget error, and log it. Setting `nix.eval_memory = "standard" \| "large" \| "auto"` (default `auto`). | grants no trust today |
| `--go-vendor <DRV>`, `--go-toolchain <PATH>` | gone. The planner identifies Go vendor derivations and their toolchain structurally. They run under the same local-build policy plus the Go proxy grant below. | the grant that matters is what may reach proxy.golang.org |
| `--public-go-module`, `--public-go-sum` | **trust grant** `go-proxy`, pinned to the reviewed `go.sum`'s SHA-256 or to explicit module patterns (see below). Setting `nix.go_proxy = "ask" \| "never"`. | the risk is leaking private module names; the user sees every name before any is sent, and recording the grant removes "repeat offline" |
| `--allow-shallow-git <PIN>` | gone. mise computes the pin from the `flake.lock` entry and the fetched tree itself, and records it in the per-user cache, keyed by that entry. The `project` grant covers it. | the pin is about reproducibility, not about what may run or leave the machine, so it needs no review |
| `--no-build` | stays (backed by `nix.local_builds`) | |
| `mise nix run --deny-*` | stays | |

- **The Go proxy grant.** The risk is disclosure of private module names.
  - `mise trust --show go-proxy` lists every `module@version` that the build
    would request from proxy.golang.org, sorted, one per line, with the
    count and the SHA-256 of the `go.sum` it comes from. It sends nothing.
    The list is exactly what the fetch is allowed to request,
    metadata-only (`/go.mod`) entries included, and mise-pkg refuses any
    request outside it.
  - In a TTY, the first build that needs the proxy shows the count, the
    `go.sum` digest and `[v]iew` for the names, and asks once. `y` records a
    `go-proxy` grant pinned to that `go.sum`'s SHA-256.
  - Without a TTY, the build fails with the exact command,
    `mise trust --allow go-proxy=sha256:<go.sum digest>`.
  - A changed `go.sum` asks again. Offline runs reuse the recorded grant.
  - **Module patterns** grant by name instead: `go-proxy:module=<pattern>`,
    in Go's `GOPRIVATE` glob syntax (`github.com/acme-public/*`). A request
    is covered when every module path matches a granted pattern, so
    `go.sum` changes don't ask again. A pattern's first element must name a
    host, so no pattern matches every module.
  - jdx's call replaces the earlier rule that a digest of the printed list
    is the evidence of review. Anyone can hash a `go.sum` without reading
    it, so the pin records what was approved, not that it was read. The
    TTY prompt is where the names are seen.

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
- **`jdix-trust`**, the trust and grant store (Part 3).
- **`jdix_core::is_code_bearing`, `code_class` and `EnvPolicy`**, used by
  `DevShellEnv::data_variables`, `HookExports::data_variables` and
  `DevShellLayer::policy`.
- **`DevShellEnv::capture_hook(cwd)`** runs the hook on the live checkout in a
  non-interactive bash and returns the exported diff.
- **`jdix_env::flake_layer(inherited, &DevShellEnv) -> overrides`** applies
  the prepend and replace rules. It is a pure function, so it's unit-testable,
  and it composes with the existing `activation()` for `[packages]`.

What stays in mise: config keys, trust prompts and the `mise trust`
command, precedence across configs and tools, hook-env integration, and the
CLI.

## Migration of the mise draft stack

The stack is draft and nobody merges it, so there's no compatibility to keep.
The plan adds new layers on top of the stack and leaves earlier layers in
place, adding a note to each earlier layer's description saying what is
superseded (open question 8).

| Layer | PR | Change |
|---|---|---|
| nix/01–04 | #17141–#17144 | none |
| nix/05 libraries and apps | #17145 | none in code. Description: note that develop's sandbox-only behavior becomes the `--deny-*` flags in nix/19. |
| nix/06 flake builds | #17146 | `--shell-hook` and macOS Seatbelt develop are superseded by nix/19 (Seatbelt stays for the sandbox flags and capture) |
| nix/07 install recovery | #17147 | none |
| nix/08 flake isolation | #17148 | `--snapshot` stays. `--build-import`, `--allow-shallow-git`, Go flags and `--large-eval` are superseded by nix/22. Interrupt handling is unchanged and is reused by live develop (Ctrl-C goes to the foreground job via the TTY, not mise). |
| nix/09 store prune | #17149 | prune must keep the relocated host-visible input trees, captures and hook captures that a live `ActivationCache` entry references (leases already exist) |
| nix/10 workflow e2e | #17159 | the precedence doc text is replaced. `test_nix_mixed_workflow_slow` and `test_nix_flake_workflow_slow` are rewritten in nix/20 and nix/19. `scripts/nix-real-workflows.sh` gains a live-develop pass. |
| nix/11 local builds | #17161 | none; the same planner feeds capture |
| nix/12 locked fetches | #17172 | none |
| nix/13 store links | #17177 | none; hard-linked unchanged files make the Linux relocated tree cheap |
| nix/14 macOS reuse | #17179 | `develop/reuse.rs` becomes the shared host-visible input tree on both platforms (moves into mise-pkg `DevShellInputs`) |
| nix/15 develop Go proxy | #17181 | flags superseded by the `go-proxy` grant in nix/22 |
| nix/16 system store | (in progress) | live develop and the env layer use `/nix/store` in place when the system store is set up |
| **nix/17** flake-layer | #17195 | the one layer: precedence insertion, `mise x`/`run`/`env --flake`, `--hook`, `--no-flake`. Still to change for jdx's final calls: an explicit `--flake` goes on top (layer 7), the hook grant is pinned in every mode, and `yes` no longer approves the hook |
| **nix/18** nix-cli | new | `mise flake *` and `mise nix store *` move under `mise nix <cmd>`, mirroring jdix |
| **nix/19** develop-interactive | new | Part 1 as `mise nix dev`, built on nix/18 |
| **nix/20** flake-config | new | `[flake]` key, task `flake =`, `MISE_FLAKE`, `mise shell --flake`, `mise install` prepares, `capture` |
| **nix/21** flake-activation | new | hook-env, `flake.activate`, stale handling, `mise env --explain` |
| **nix/22** flake-trust-policy | new | the shared trust store behind `mise trust`; flags → settings and grants |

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
5. **`feat(env): compose a dev shell layer`.** `jdix_env::flake_layer`.
   - Tests: PATH and XDG_DATA_DIRS prepend, others replace, composes under
     `activation()` so package dirs come first.

6. **`feat(trust): one trust and grant store for mise and jdix`.** The new
   `jdix-trust` crate (Part 3).
   - Tests: round trip; pins checked on `--allow`; unknown kinds kept on
     rewrite; an unknown format, a foreign owner, group-writable files and a
     symlinked directory fail closed; concurrent writers to one project lose
     no grant; the grants digest changes on revoke.
7. **`feat(core): tell runtime search paths from injected code`**
   (jdx/jdix#513): `code_class` with `RuntimePath` and `Injection`.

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
- **nix/18 `feat(nix): move Nix commands under mise nix`** (the stack
  session). `mise flake *` and `mise nix store *` become `mise nix <cmd>`.
- **nix/19 `feat(nix): interactive dev on the live checkout`.**
  - `mise nix dev` re-implemented as `x --flake --hook` plus the
    launcher, with the layer on top.
  - Adds `--bash`, `--no-hook`, `--with-packages`, the `--deny-*` flags,
    `--snapshot` and `MISE_FLAKE_SHELL`.
  - Removes `--shell-hook` and `--sandbox`.
- **nix/20 `feat(config): select a flake dev shell in mise.toml and per session`.**
  - `[flake]` and task `flake =`, with the schema.
  - `MISE_FLAKE` and `mise shell --flake`.
  - `mise install` prepares the layer, and `capture` mode.
- **nix/21 `feat(activate): apply the flake layer from cache in hook-env`.**
  - Watch files, the payload fast path and stale handling.
  - `flake.activate`, `mise env --explain`.
- **nix/22 `feat(trust): one trust store for directories, hooks and build approvals`.**
  - `mise trust` on `jdix-trust`: every grant kind, `--allow`,
    `--show`, `--revoke`, `--untrust`, and the `env:<VAR>` prompt.
  - `nix.eval_memory`, `nix.import_from_derivation`, `nix.go_proxy`.
  - Removes the flags.

### End-to-end tests that prove each workflow

All use the synthetic fixture (`e2e/fixtures/nix_flake_workflow.sh`, extended
with a shell whose hook writes a marker file and exports a variable). They use
an isolated home, a short `MISE_NIX_ROOT`, no ambient Nix and no credentials,
and run on linux-x64 and macos-arm64.

| Test | Workflow | Proves |
|---|---|---|
| `test_flake_selectors` (new, nix/17) | flake only + mixed | `mise x --flake -- cmd` and `mise run --flake` work with no `mise.toml`; with `--flake` the flake's `go` beats mise's, and with the key mise's beats the flake's; `--flake=.#ci` replaces the key's selection and `--no-flake` drops it; a task's own `flake =` beats `--flake`; the hook marker appears only with `--hook`; an untrusted flake named by `--flake` prompts in a TTY and fails without one; a code-bearing export (`BASH_ENV`) reaches the command only with `--hook` or an `env:BASH_ENV` grant, and is reported otherwise with the exact `mise trust --allow` line; with the key, a `--hook` export does not override project `go` or `[env]` |
| `test_nix_flake_workflow_slow` (rewritten, nix/19) | flake only | develop via `script`: TTY, stdin, a write to the live checkout persists; hook ran exactly once; `--no-hook`; `--deny-net --deny-write` still leaves `git status --ignored` clean; `--with-packages` adds `[packages]` below the flake; `--bash` has `genericBuild`; offline rerun with a dead proxy; no `mise.toml`/`mise.lock` created |
| `test_flake_develop_trust` (new, nix/19) | flake only | untrusted: TTY prompt, non-TTY error with the exact `mise trust --allow project` command; implicit trust runs setup but `--hook` still asks for the hook grant; the prompt shows the hook digest; a changed hook asks again; `MISE_YES` does not approve it; the sandbox flags run the hook and `--no-hook` does not; inside develop, `cd` keeps the layer, and another project's `[flake]` or `mise x --no-flake` replaces it |
| `test_flake_trust_grants` (new, nix/22) | flake only | `mise trust --show go-proxy` lists the names and sends nothing; a non-TTY `--allow go-proxy=sha256:<hex>` with a wrong digest is refused; the grant is reused offline; a changed `go.sum` asks again, a matching module pattern does not; `nix.go_proxy = "never"` refuses; `env:PYTHONPATH` lets activation set it and `--revoke` removes it at the next prompt; `jdix trust --show` lists the grants `mise trust` recorded; a bare `--allow hook` without a TTY is refused |
| `test_nix_project_workflow_slow` (unchanged) | mise project | no `[flake]` means no layer and today's behavior |
| `test_nix_mixed_workflow_slow` (rewritten, nix/20) | mixed | precedence matrix: mise `go` beats flake `go`, flake beats a global tool, `[env]` beats a flake var, `{{env.X}}` sees the flake var, task env on top; two parallel tasks with different `flake =` and packages don't leak; `hook = "develop"` never writes the marker from `mise x`/`mise run`; `capture` replays the export without the marker; `MISE_FLAKE` and `mise shell --flake` select a shell for the session without running the hook; `flake.lock` edit leaves `mise.lock` alone and vice versa |
| `test_flake_activate` (new, nix/21) | mixed + flake only | `cd` before `mise install`: "not prepared" and no layer; after `mise install` the next prompt applies the layer without a `cd`; hook marker absent; `PATH` composes against the current shell's `PATH`, not the one `mise install` ran in; an edit to a file only the trace names is noticed; a devshell-style hook capture replays its `PATH` (placeholder removed); edit `flake.nix`: stale warning, last good kept; `mise install` refreshes; leaving reverts every flake var; offline activation works; untrusted dir gets nothing; `flake.activate = true` covers a flake-only dir |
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
