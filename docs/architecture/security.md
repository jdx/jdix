---
title: Security and trust
description: Find out which commands save trust, when project code runs and how jdix verifies downloads and isolates builds.
---

# Security and trust

A valid package signature tells you who signed the package. It doesn't tell you whether to run a project's code. Review the flake and its inputs before opening a shell, running an app or loading environment variables.

<figure class="diagram">
  <figcaption>What runs when you enter a dev shell?</figcaption>
  <div class="step boundary"><b>Inside the build sandbox</b>Prepare dependencies and capture the shell environment.</div>
  <div class="crossing">↓ Apply the environment</div>
  <div class="step"><b>On your machine, as your user</b>
    <div class="branch">
      <div>Project hook<br>Can run at startup</div>
      <div>Programs on PATH<br>Can run by name</div>
    </div>
  </div>
</figure>

With `jdix dev --no-hook` the hook stays off. Your shell can still find a project's programs on `PATH`. [Project approval](#one-answer-for-each-project) and [trusting a cache signer](#caches-of-a-project) are separate decisions.

| Decision | Where to check |
| --- | --- |
| Will this command remember my approval? | [Project trust](#one-answer-for-each-project) and [direct terminal commands](#what-counts-as-typed) |
| Can I review changes to a hook? | [Strict trust](#strict-trust) |
| Can this project choose a cache or send module names to a proxy? | [Cache grants](#caches-of-a-project) and [Go modules](#go-modules) |
| Can the builder access the network? | [Sandbox rules](#build-sandboxing) and [fixed outputs](#fixed-outputs-with-network-access) |
| What can run after activation? | [Programs on the project's PATH](#programs-of-a-project-you-do-not-trust) |

## Core invariants

- **Verification.** A bad signature or a lock mismatch stops the operation. jdix rejects content that fails a hash check. If a [previously downloaded file](#finished-downloads) is damaged, jdix can fetch and verify a replacement online. If a required sandbox can't start, jdix reports the error. A missing object and a failed verification have different consequences.
- **Directory changes.** jdix installs no automatic shell hook. `jdix info` and `jdix ls` don't grant project trust. A shell integration calling `jdix env` on entry normally uses the existing decision. [CI can grant trust for one run](/guides/ci-and-offline#trust-in-ci). [direnv's `use flake`](/guides/dev-shells#direnv-use-flake-devenv) uses its own approval.
- **Identity.** Upstream identities and hashes stay separate from local relocated copies. Keep credentials and machine-specific install paths out of lock files.
- **Dependencies.** The workspace forbids unsafe Rust. CI checks dependency licenses, bans and sources. A daily job checks RustSec advisories.

## Unified persistent trust & grant model

jdix stores one decision per project. [mise maintains its own decisions](/guides/mise-integration#trust-and-stores). Ignoring a project in one tool leaves the other tool's approval intact.

### One answer for each project

| Command | Answer | Effect |
|---|---|---|
| `jdix trust [DIR]` | trusted | The project's code runs without a question: its `shellHook` and its code-bearing and steering variables, also after they change. Ends an earlier `--untrust` or `--ignore`, and brings no grant from before that back. |
| `jdix trust --untrust [DIR]` | not trusted | Every grant is removed, until a typed command, a yes to a question, or CI trusts the project again. |
| `jdix trust --ignore [DIR]` | ignored | Every grant is removed, and nothing trusts the project again except `jdix trust`. `jdix` never asks about it. |
| `jdix trust --show [DIR]` | — | Shows the answer, when and by what it was recorded, the grants, and the store path. |

Without a recorded yes, behavior depends on who runs the command:

| Situation | `jdix dev`, `jdix x --hook`, `jdix env --hook` with a `shellHook` | `jdix env`, `jdix x -- CMD` | `jdix run`, `jdix x REF`, `jdix build`, a shell without a hook |
|---|---|---|---|
| You [type the command](#what-counts-as-typed) on a terminal | trusts the project, says so, and runs | trusts the project, says so, and applies every variable | runs, trusts the project and says so |
| A terminal, but not typed (`make`, a script, or redirected output like `jdix dev > log`) | asks | leaves variables out | runs |
| No terminal, backgrounded, `.envrc`/shell hook, AI coding agent, or prompts disabled | fails with the command to run | leaves variables out | runs |
| CI (`CI` set and not `0`/`false`) | runs, for this run only | applies every variable, for this run only | runs |
| Project belongs to another account, or is/holds your home directory | asks on a terminal, else fails (also in CI) | leaves variables out (also in CI) | runs |
| Ignored (`jdix trust --ignore`) | fails | leaves variables out | fails, except `jdix build` works |

#### Key rules

- **Entering a directory never asks to run code and never trusts:** `jdix env` for a shell, or anything in an `.envrc`, uses only an existing answer (also with strict trust). The exception is CI without strict trust, where the CI row applies in `.envrc` for that run. A prompt for a binary cache can still appear in `.envrc`. After you type `jdix dev` or run `jdix trust`, the project's variables apply when you enter it.
- **`--no-hook` and `jdix nix`:** `jdix dev --no-hook` runs without an answer and records none, unless the project is ignored. Commands under `jdix nix` run hooks as Nix does without prompting for trust, except on an ignored project. The script that `jdix nix print-dev-env` prints runs the hook too, when `direnv` or another tool loads it.
- **CI detection:** `CI` is treated as active whenever it is set to anything other than empty, `0`, or `false`. `jdix` prints a line when trusting a project for CI and writes nothing to the trust store.
- **Remote flakes:** A flake from the internet (such as `github:owner/repo`) runs once when named on the command line and records nothing. `jdix env` leaves its code-bearing variables out and starts no [builder with network access](#fixed-outputs-with-network-access) for it.
- **Code trust is separate from caches:** Trusting a project does not cover [caches and their keys](#caches-of-a-project), which have their own prompt and grant. [Public Go modules](#go-modules) need no trust grant.
- **A "no" always wins:** While a project is ignored or untrusted, no grant counts in any command (even one written later by an older `jdix`), and its caches are not used. `--ignore` is permanent until `jdix trust`: `jdix` starts nothing of the project outside the sandbox by itself (`jdix x -- CMD` still runs the `CMD` you name with the project's `PATH`; `jdix build` and `jdix eval` work without Go modules; `--accept-flake-config` still uses its caches).

#### Scope, legacy grants & edge cases

- **Directory & Git scope:** An answer belongs to one exact directory. If that directory later becomes part of a Git repository, the repository's answer counts instead. A Git repository's answer also applies to a `path:` flake inside it; such a flake can have its own answer, and a "no" on either wins.
- **Legacy grants (`hook`, `env:<VAR>`):** Earlier grants keep their meaning (`hook` pins `shellHook` text; `env:<VAR>` allows one variable; neither trusts the project as a whole). Where the table leaves variables out, an existing `env:<VAR>` grant still lets that variable through unless the project is ignored or untrusted. `jdix trust --allow hook` and `--allow env:<VAR>` still work with a deprecation warning (`jdix trust` covers both).
- **`--allow` and `--revoke`:** Record or remove single grants without making a project trusted as a whole. After `--untrust`, `--allow` (or accepting a cache prompt) clears the untrusted state and starts fresh with only that grant (printing a notice). On an ignored project, `--allow` fails until you run `jdix trust`. `--revoke project` on a trusted project acts like `--untrust`.
- **Deleted directories & invalid `jdix.toml`:** `--untrust` and `--ignore` work even after a directory is deleted if you pass the trusted path. Revocation commands do not depend on valid caches/keys in `jdix.toml`, and `--show` only warns about them.
- **Unreadable trust records:** If a record is damaged or from a newer format, it could have been an ignore, so neither a typed command nor CI trusts the project and `jdix` does not prompt. The error names the file and the `jdix trust` commands to replace it (`--ignore` also replaces it). Commands that need no yes (`jdix run`, `jdix x REF`, `jdix dev --no-hook`, `jdix nix`) still run with a warning; `jdix env` and `jdix x -- CMD` leave variables out (or fail if the grants file is unreadable).
- **No home directory / no `JDIX_TRUST_DIR`:** Without a writable trust location, set `JDIX_ROOT` and `JDIX_CACHE_DIR` (or `XDG_CACHE_HOME`). Commands that need no yes (`build`, `eval`, `run`, `x REF`, `dev --no-hook`) and caches covered by your own settings still work; `env` and `x -- CMD` drop variables (or apply them in CI when the home directory can be resolved from the account database). Commands that require writing a record (`dev`/`x --hook` with `shellHook`, unconfigured project caches, strict-trust approvals) fail. If a directory variable is set to an unusable path, `jdix` refuses to start project code and names the variable.
- **Running under `sudo`, `doas`, or `pkexec`:** `jdix` refuses to create a root-owned trust store inside the invoking user's home (detected via `SUDO_UID`, `PKEXEC_UID`, or `DOAS_USER` + `/etc/passwd`). Run as your normal user or set `JDIX_TRUST_DIR` to a root-owned directory. (In containers without those variables, the store is created normally.)
- **Unwritable store on `--untrust`:** Succeeds with a warning if nothing needs revoking; fails if a recorded yes (including on an enclosing Git repository) might exist.
- **Older `mise`/`jdix` releases:** Older binaries that do not understand the project-level answer still see all individual grants removed after `--untrust` or `--ignore`, though not the negative record itself.

### What counts as typed

- **Typed directly on a terminal:** A shell started `jdix` directly on your terminal: stdin, stdout, and stderr are all terminals, `jdix` leads the terminal's foreground process group, `CI` and AI coding agent variables are unset, and prompts are enabled. Interactive commands, aliases, and shell functions meet this under job control. Commands launched by `make`, scripts, or other programs run in that parent's process group, so `jdix` prompts instead.
  - *Cannot be distinguished from typing:* a hooked `cd`/`PROMPT_COMMAND`/`chpwd` invoking `jdix`, a script using `exec jdix dev` or `set -m`, or a program allocating a fresh PTY/foreground group.
  - *Always prompts instead of auto-trusting:* subshells or wrappers like `(cd DIR; jdix dev; true)` or `timeout 60 jdix dev`.
- **Environment isolation:** Without trust, `jdix env` and `jdix x` strip every variable these checks read. Setting one of them to empty, `0`, `false`, `no`, or `off` also prevents auto-trust and causes `jdix` to prompt.

### Strict trust

By default, trusting a project outlives edits to it. With `strict-trust = true` in your global `config.toml` or `JDIX_STRICT_TRUST=1`, `jdix` runs local project code only after explicit approval of **that exact content**:

| Command | Without a yes to the current code |
|---|---|
| `jdix dev`, `jdix x --hook`, `jdix env --hook`, `jdix run`, `jdix x REF`, and `jdix nix` commands that run code | prompt on a terminal; fail otherwise |
| `jdix env`, `jdix x` | prompt on a terminal; otherwise drop code-bearing variables and shell functions with a warning (`jdix env` never prompts when piped/captured) |
| `jdix build`, `jdix check`, `jdix eval` | unchanged (run nothing of the project outside the sandbox) |

- **What gets hashed:**
  - *Dev shells:* the full derivation — hook, variables, functions, and every store-path program/script they reference. Plain `mkShell` ignores edits to unrelated project files; shells referencing `src = ./.`, `${self}`, or a project package re-prompt when those inputs change. Files read dynamically at runtime (e.g. `source ./setup.sh`) are not part of the derivation, whereas `source ${./setup.sh}` is.
  - *Packages & apps:* the outputs or program (one approval covers all programs in a package).
  - *`--gpu`:* Mesa from the project's locked nixpkgs requires its own approval and re-prompts when it changes.
- **Approving attributes:** `jdix trust` approves the default dev shell; `jdix trust --attribute <ATTR>` approves another attribute (e.g. `packages.x86_64-linux.hello`, or `.packages.x86_64-linux.hello` for that attribute's dev shell). On a terminal it prints the code and asks; non-interactively it requires `--digest <SHA256>` (printed by the refusal error) and fails if the code changed. Legacy `hook`/`env:<VAR>` grants and plain project trust do not count under strict trust.
- **Hardening:** Project `jdix.toml` files cannot set `strict-trust`, and `JDIX_STRICT_TRUST` can only turn it on. `jdix env` and `jdix x` also strip `HOME`, `XDG_CONFIG_HOME`, `XDG_CONFIG_DIRS`, `XDG_STATE_HOME`, and `JDIX_TRUST_DIR` until trusted so a project cannot redirect config lookup. Neither typed commands nor `CI` auto-trust under strict trust. If `config.toml` is unreadable or malformed while naming `strict-trust`, no local project code runs until it is fixed.
- **Interaction with other grants:** Cache and Go-proxy grants keep their own records (active after `jdix trust --allow project`, which allows no code while strict trust is on — note that turning strict trust back off re-activates any earlier `hook`/`env:<VAR>` grants, inspectable with `jdix trust --show`). Remote flakes behave as before.

### Projects of another account

If a project — or any file that controls what `jdix` runs from it — is owned by or writable by another account, every prompt and error flags it and names the owner.

- A `path:` flake inside a Git repository inherits the repository's trust, so all Git-tracked files in the repo count (untracked files are ignored except those of the flake itself). Write access by another account to any tracked file or directory in a trusted project lets them alter what runs — refuse writable subtrees with `jdix trust --ignore path:<DIR>`.
- Neither typed commands nor `CI` auto-trust a project owned by another account, your home directory, an ancestor of your home directory, or `/` — explicit `jdix trust` or an interactive prompt is required. (Commands that need no yes, such as `jdix build` inside a container with a different checkout UID, continue to work.)
- A link counts with everything on the way to its target. If `jdix` looks for a file in the directory behind a link, such as `.config/jdix.toml`, that directory counts even without the file: other accounts must not be able to add one. If the target doesn't exist, the link is fine as long as the target would be inside the project, in a directory that only you can write to, and the way there never leaves the project. Any other link to a missing file counts as another account's, because somebody else may be able to create that file.
- On discovery paths where nothing could trust the project anyway, `jdix` inspects only the files it directly reads, so messages may not list the owner.

### Grant kinds

| Grant | Scope & pinning |
|---|---|
| `project` | Base trust for a directory: other grants count only with it |
| `hook` | Deprecated. Pinned to the SHA-256 of `shellHook` (another text needs a new yes) |
| `nix-config` | Exact substituter URLs and trusted public keys that `nixConfig` or `jdix.toml` [asks for](#caches-of-a-project) |
| `go-proxy` | `go.sum` SHA-256 or Go module patterns whose names the public Go proxy may learn although your [Go settings](#go-modules) keep them from it. Public modules need no grant |
| `env:<VAR>` | Deprecated. Per-project approval for a specific code-bearing or [steering](#steering-variables) environment variable exported by a flake |

### Caches of a project

A project can request extra binary caches and signing keys in `nixConfig` or `jdix.toml`. Because a trusted key vouches for everything its cache serves, neither project trust nor `CI` covers them:

- **On a terminal:** `jdix` shows the exact URLs and keys, asks once, and records a pinned `nix-config` grant. New URLs or keys prompt again.
- **Non-interactively:** `jdix` continues without them and prints a warning with both the `jdix trust --allow nix-config=…` command and the CI environment variables.
- **Remote flakes:** Cannot hold grants; `jdix` never prompts and prints only the environment variables (or clone the flake locally).
- **No trust directory:** Without a home directory or `JDIX_TRUST_DIR`, unconfigured project caches fail closed. Set `JDIX_TRUST_DIR` or configure the caches globally/via env vars.
- **Operator-configured caches:** `extra-substituters` and `extra-trusted-public-keys` in your own `config.toml`/`nix.conf`, or `JDIX_EXTRA_SUBSTITUTERS` and `JDIX_EXTRA_TRUSTED_PUBLIC_KEYS` in CI ([example](../guides/ci-and-offline.md#caches-in-ci)), need no prompt or grant. Project files and untrusted dev shells cannot set these for `jdix`.

Every signature is checked against all allowed keys, and each key counts for every active cache — only allow keys you trust globally.

### Go modules

A build that vendors Go modules fetches them from `proxy.golang.org` (which may redirect large modules to `storage.googleapis.com`; redirects to any other host fail, and `jdix` never contacts `sum.golang.org`). Public modules require no prompt, and `jdix` logs one line per run:

```text
jdix: getting 212 Go modules from proxy.golang.org, which learns their names. GOPRIVATE keeps names private.
```

- `jdix` resolves all `go.sum` sources for a build and checks every module before issuing any proxy request for that build (with `jdix build A B`, `A`'s public modules may be fetched before `B` is checked, while private module names remain protected). Each module is verified against its `go.sum` hash and the flake's pinned output hash.
- Applies to untrusted projects and remote flakes alike; an [ignored](#one-answer-for-each-project) project fetches no Go modules and leaks no names.

#### Private modules & Go settings

Your own Go settings (environment variables, then `$GOENV` or `go/env` in your user config dir — never project files or `nixConfig`) control which module names may reach the public proxy:

- **`GOPRIVATE` / `GONOPROXY`:** Uses [standard Go module patterns](https://go.dev/ref/mod#private-modules) (`GONOPROXY` overrides `GOPRIVATE`; `GONOPROXY=none` marks nothing private). Because `jdix` cannot fetch private modules from private hosts, vendor them (`go mod vendor`, commit `vendor/`, set `vendorHash = null` in `buildGoModule`).
- **`GOPROXY`:** Must be unset or list `https://proxy.golang.org` first; any other proxy, `direct`, or `off` stops the fetch.
- **Strict parsing:** Unlike `go`, `jdix` fails closed on malformed patterns, unreadable/non-regular `go/env` files, or relative `$GOENV` paths (`GOENV=/dev/null` and `GOENV=off` are accepted). It does not read distro defaults in a Go installation's `go.env` — configure them via `go env -w`.
- **Unused `go.sum` entries:** Private modules listed in `go.sum` that `go.mod` no longer requires do not block the build (and are never requested). With `proxyVendor`, hooks that may edit `go.mod`, or Go < 1.17, any private module in `go.sum` stops the build.
- **Explicit fetches:** URLs fetched directly by a flake (e.g. `builtins.fetchurl`) are requested as written.

#### Unknown Go fetchers (network builders)

A Go fetcher `jdix` cannot replace natively (such as `goModules` with a custom `installPhase`) [runs as its own network builder](#fixed-outputs-with-network-access), where `jdix` cannot inspect requested modules and Go may also contact `sum.golang.org`:

- If the builder may contain Go, `jdix` refuses it before starting whenever:
  1. `GOPRIVATE`, `GONOPROXY`, or `GONOSUMDB` has any pattern (other than `none`, with `GONOPROXY`+`GONOSUMDB` superseding `GOPRIVATE`),
  2. `GOPROXY` does not put the public proxy first (unless it is set in the environment, is not `off`, is listed in `impureEnvVars` without being referenced elsewhere in the derivation, and `GOSUMDB` is unset or `sum.golang.org`), or
  3. Go settings cannot be read.
- No grant overrides this refusal. Vendor the modules, supply the output from a binary cache, or override with e.g. `GOPRIVATE=none` for one run if public lookup is acceptable.
- `jdix` detects Go/Bazel derivations via naming (`*-go-modules`), inputs, command/env references (`GOPROXY`, `GOFLAGS`), or `bin`/`share/go/bin` executables in build inputs. Other builders (e.g. npm) run with `GOPROXY=off`, `GONOPROXY=none`, and `GOSUMDB=off` whenever those settings are active (defense-in-depth, not a hard barrier against custom scripts).

#### Overriding with `go-proxy` grants

When you intentionally allow the public proxy to see a private module name (or override a custom `GOPROXY`):

- `go-proxy:module=<pattern>` allows a module path in any version (e.g. `github.com/acme/*`) or a pinned version (`github.com/acme/lib@v1.2.0`).
- `go-proxy=sha256:<digest>` pins one exact `go.sum` (including unused private entries); any edit invalidates it. Inspect with `jdix trust --show go-proxy` (sends no network requests).
- A dependency's `go.sum` outside your project can be inspected and pinned after a refused build. Remote flakes must be cloned locally to attach grants.

### Interactive vs. CI behavior

- **Code of the project:** Follow the [table above](#one-answer-for-each-project). Prompts show the `shellHook` and any external owner; answering yes trusts the project.
- **Caches:** Prompts once on a terminal (unless ignored) and [skips them](#caches-of-a-project) everywhere else.
- **Go modules never prompt:** Public modules fetch automatically with a one-line notice; blocked private modules fail with the exact grant command.
- **Variables never prompt:** Dropped without trust, reported in one line on stderr with the `jdix trust` command.
- **Inspect & revoke anytime:**
  ```sh
  jdix trust --show                # show the answer, grants and pinned digests
  jdix trust --revoke nix-config   # remove a grant
  jdix trust --untrust             # take trust back, until you type jdix dev there or CI runs it
  jdix trust --ignore              # take trust back for good
  ```

### Code-bearing environment variables

On data-only paths (`jdix env`, and `jdix x` without `--hook`), code-bearing variables of an untrusted project are dropped and reported on stderr. (`mise` [refuses an untrusted flake](/guides/mise-integration#trust-and-stores) instead, also with `mise exec --flake`, and `mise activate` and `mise shell` load none.) They are:

- **Runtime search paths:** `PYTHONPATH`, `RUBYLIB`, `PERL5LIB`, `LD_LIBRARY_PATH`, `NODE_OPTIONS`.
- **Shell & loader injection vectors:** `BASH_ENV`, `PROMPT_COMMAND`, `LD_PRELOAD`, `DYLD_INSERT_LIBRARIES`, `BASH_FUNC_*`, `GIT_SSH_COMMAND`, `DIRENV_*`, plus prompt/shell tool variables (`STARSHIP_*`, `POSH_*`, `POWERLEVEL9K_*`, `ATUIN_*`, `FZF_*`).
- **Shell history:** `HISTFILE`, `HISTFILESIZE`, `HISTSIZE`, `SAVEHIST`.

`PATH` is not filtered: putting the project's tools first on `PATH` is the purpose of a dev shell.

- **Format consistency:** `jdix env` filters in every format including `--json` (keeping the JSON structure and `shellHook` text for inspection). `--hook` brings code-bearing variables in only when running a `shellHook`. Remote flakes always have code-bearing variables stripped by `jdix env`.
- **Bash functions & scripts:** Without trust, `jdix env` omits Bash functions (such as `buildPhase`) in every format (`bashFunctions` is `{}` in `--json`). `jdix x` never passes Bash functions to the command, sets variables directly rather than via the shell's Bash when no `shellHook` runs, and executes scripts without a `#!` line via `/bin/sh`.
- **Shell numeric evaluation:** Bash and zsh evaluate arithmetic expressions in integer variables (`SECONDS`, `COLUMNS`, `TMOUT`, etc.), so these are treated as code-bearing unless they hold a plain integer like `80`. Shell variables you marked integer keep their value; associative arrays require Bash 4+. Consumers turning `jdix env --json` into Bash/zsh code must skip variables declared as integers in the target shell.
- **Full environment commands:** `jdix dev`, `jdix nix develop`, and `jdix nix print-dev-env` apply or emit the complete environment including functions, as Nix scripts expect.

### Programs of a project you do not trust

Leaving variables out limits what a project can change. It doesn't make its environment safe to work in. Once the environment is applied, a program that is started by name can be the project's, also one that your prompt, your editor or another tool starts. It runs as your user, outside of the build sandbox.

If you don't trust a project, don't work in its shell, and don't run builds there either. `jdix build` itself builds in the [sandbox](#build-sandboxing).

### Steering variables

`jdix env` and `jdix x` also strip variables that steer `jdix`, `mise`, Nix, or Go themselves, under the same rules (applied in every format, restored by project trust, an approved `shellHook`, or a legacy `env:<VAR>` grant):

| Category | Variables | What they control |
|---|---|---|
| **Interactivity & CI** | `CI`, AI coding agent variables (53 vars), CI provider variables (53 vars) | Whether prompts are enabled or CI auto-trust applies (full lists below) |
| **jdix & mise** | `JDIX_*`, `MISE_*`, `__MISE_*` | All `jdix` and `mise` settings (caches, keys, trust store) |
| **XDG & user dirs** | `XDG_CACHE_HOME`, `XDG_CONFIG_DIRS`, `XDG_DATA_HOME`, `XDG_STATE_HOME`; Windows `APPDATA`, `LOCALAPPDATA`, `PROGRAMDATA`, `USERPROFILE` | Locations of settings, trust records, caches, and plugins |
| **Proxies & TLS** | `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, `NO_PROXY`, `SSL_CERT_FILE`, `SSL_CERT_DIR`, `NIX_SSL_CERT_FILE`, `CURL_HOME`, `CURL_CA_BUNDLE`, `GIT_SSL_NO_VERIFY`, `GIT_SSL_CAINFO`, `GIT_SSL_CAPATH` | Download proxies and trusted TLS certificates (including for Git and curl) |
| **Nix config & store** | `NIX_CONFIG`, `NIX_CONF_DIR`, `NIX_USER_CONF_FILES`, `NIX_CONFIG_HOME`, `NIX_REMOTE`, `NIX_DAEMON_SOCKET_PATH`, `NIX_STORE_DIR`, `NIX_STORE`, `NIX_STATE_DIR`, `NIX_STATE_HOME`, `NIX_CACHE_HOME`, `NIX_BUILD_SHELL`, `NIX_SSHOPTS` | Nix configuration, store/state paths, and helper commands |
| **mise tool mirrors & shims** | `RUSTUP_DIST_SERVER`, `RUSTUP_UPDATE_ROOT`, `NODE_BUILD_MIRROR_URL`, `CARGO_REGISTRY_INDEX`, `NODE_DEFAULT_PACKAGES_FILE`, `NODENV_ROOT`, `NVM_DIR`, `PYENV_ROOT` | Upstream tool mirrors and version-manager roots |
| **Go proxy & toolchain** | `GOENV`, `GOPROXY`, `GOPRIVATE`, `GONOPROXY`, `GOSUMDB`, `GONOSUMDB`, `GOINSECURE`, `GOVCS`, `GIT_ALLOW_PROTOCOL`, `GOAUTH`, `GOCACHEPROG`, `GOPACKAGESDRIVER`, `GOFLAGS` | Go module privacy, verification, and helper programs |

<details>
<summary>Full list of filtered AI coding agent and CI provider variables</summary>

- **AI coding agents:** `AGENT_CONTEXT_OUT`, `AGENT_DISPLAY_OUT`, `AI_AGENT`, `AMP_CURRENT_THREAD_ID`, `ANTIGRAVITY_AGENT`, `AUGMENT_AGENT`, `AWS_EXECUTION_ENV`, `CLAUDECODE`, `CLAUDE_CODE`, `CLAUDE_CODE_ENTRYPOINT`, `CLAUDE_CODE_EXECPATH`, `CLAUDE_CODE_IS_COWORK`, `CLAUDE_CODE_SESSION_ID`, `CLINE_ACTIVE`, `CLINE_TASK_ID`, `CODEBUDDY`, `CODEBUDDY_PROJECT_DIR`, `CODEBUDDY_SESSION_ID`, `CODEX_CI`, `CODEX_SANDBOX`, `CODEX_SANDBOX_NETWORK_DISABLED`, `CODEX_THREAD_ID`, `COPILOT_AGENT`, `COPILOT_AGENT_JOB_ID`, `COPILOT_AGENT_SESSION_ID`, `COPILOT_CLI`, `CRUSH`, `CURSOR_AGENT`, `CURSOR_EXTENSION_HOST_ROLE`, `CURSOR_SANDBOX`, `CURSOR_TRACE_ID`, `FIREBENDER_TERMINAL`, `GEMINI_CLI`, `GOOSE_TERMINAL`, `GROK_AGENT`, `IFLOW_CLI`, `KIRO_AGENT_PATH`, `OPENCODE`, `OPENCODE_APP_INFO`, `OPENCODE_BIN_PATH`, `OPENCODE_CLIENT`, `OPENCODE_MODES`, `OPENCODE_PID`, `OPENCODE_SERVER`, `OZ_RUN_ID`, `PI_CODING_AGENT`, `QWEN_CODE`, `REPLIT_MODE`, `REPL_ID`, `ROO_CODE_TASK_ID`, `TRAE_AI_SHELL_ID`, `VECLI_DIR`, `VECLI_SANDBOX`.
- **CI providers (recognized by `mise`):** `AC_APPCIRCLE`, `AGOLA_REPOSITORY_URL`, `APPCENTER_BUILD_ID`, `APPVEYOR`, `bamboo_planKey`, `BITBUCKET_COMMIT`, `BITRISE_IO`, `BUDDY_WORKSPACE_ID`, `BUILDER_OUTPUT`, `BUILDKITE`, `BUILD_ID`, `BUILD_NUMBER`, `CF_BUILD_ID`, `CIRCLECI`, `CIRRUS_CI`, `CI_NAME`, `CI_XCODE_PROJECT`, `CM_BUILD_ID`, `CODEBUILD_BUILD_ARN`, `CONTINUOUS_INTEGRATION`, `DRONE`, `DSARI`, `EARTHLY_CI`, `FLOWCI_JOB_BUILD_NUM`, `GERRIT_PROJECT`, `GITEA_ACTIONS`, `GITHUB_ACTIONS`, `GITLAB_CI`, `GO_PIPELINE_LABEL`, `HARNESS_BUILD_ID`, `HUDSON_URL`, `JENKINS_URL`, `JX_CHART_REPOSITORY`, `LAYERCI`, `MAGNUM`, `NETLIFY`, `NEVERCODE`, `NOW_BUILDER`, `PROW_JOB_ID`, `RENDER`, `RUN_ID`, `SAILCI`, `SCREWDRIVER`, `SEMAPHORE`, `STRIDER`, `TASK_ID`, `TEAMCITY_VERSION`, `TF_BUILD`, `TRAVIS`, `VELA_BUILD_NUMBER`, `VERCEL`, `XCS`; plus `NODE` containing `heroku` and `JOB_URL` containing `builds.sr.ht`.

</details>

- If an untrusted project sets `GOPRIVATE` or `GONOPROXY`, Go will not see it under `jdix x -- go build`. Configure them yourself (e.g. `go env -w`) or trust the project.
- `SHELL`, `BASH`, and `XDG_DATA_DIRS` are stripped silently (nixpkgs sets them in nearly every shell); yours remain until you trust the project.
- Matching is case-insensitive (`https_proxy` is filtered too, and `env:https_proxy` covers `HTTPS_PROXY`). `GOFLAGS` containing only ordinary build flags (like `-mod=vendor -trimpath`) is kept, and so is `NIX_STORE` if it is `/nix/store` or not exported. `GOFLAGS`, `NODE`, and `JOB_URL` are always stripped if they reference the dev shell's own output path. Ordinary toolchain paths (`PATH`, `NIX_PATH`, `GOPATH`, `GOROOT`, `GOTOOLCHAIN`) stay.

## Single-user store model

`jdix` deliberately runs without `nix-daemon` or multi-user `_nixbld*` accounts:

- Stores are owned exclusively by the current user (`0700`) and guarded with advisory locks, leases, and per-output build claims.
- Multiple users do not share a writable store.
- When opting into `/nix/store`, `jdix` verifies ownership, permissions, and the `/nix/.mise-pkg-store` user marker, and refuses any store managed by Nix or owned by another user.

### Objects shared between builds

Objects that a binary cache signed are in one store, `runtime/store` in jdix's directory, for packages, development shells and local builds. So a build after an edit downloads and unpacks only what is new. A project's sources, `.drv` files, downloads by hash and build outputs can hold secrets, so a local build keeps them in its own directory, and no other project's build uses them. Within a project, a new build takes [finished downloads](#finished-downloads) from earlier ones. The one exception is a development shell whose inputs are all in the cache: its sources are in `runtime/store` too, where no builder of another project can see them.

| When | What jdix checks |
|---|---|
| An object comes in | The signature, and the SHA-256 of its whole contents |
| Each use | The signature again, and for every file of the object that its type, inode, size, mode, owner, link count, modification and change time, and link target are the same as when its contents were last hashed. If anything differs, jdix hashes the whole contents again |

A normal user can't set a file's change time, so an edit shows even if it restores everything else. These checks do **not** notice:

- corruption on the disk itself (bit rot), where no file is written
- a change by root, or by writing to the disk directly, that keeps or restores the change time

Within one plan, and between the outputs that one evaluation [reads from earlier builds](#builds-during-evaluation), jdix checks the files of each object only once. For the next uses it compares only the signature or hash, the object's own directory and the record of the check. **What that misses:** if another program of the same user changes a file deep inside an object in the seconds between two such uses, this plan or evaluation doesn't notice. The next command does. No other `jdix` can delete or replace an object in that time, because the evaluation holds the lock. A build during an evaluation checks everything it reads itself.

A builder can't reach the store or the record of these checks. On Linux it sees only its own inputs, mounted read-only. On macOS it gets copies of them, which [other builds may share](#macos-seatbelt), and its profile allows no access to the store.

For `--offline`, `jdix` also keeps the signed metadata (narinfo) of these objects in `runtime/narinfos`:

- **No extra trust:** A file there counts no more than an answer from a cache. With `--offline`, `jdix` checks its signature against the keys trusted at that moment, and the object against it as above. If caches with different keys signed the same contents, one file has the signatures of all of them, at most 16, and each project uses those of its own keys. Metadata that only other keys signed counts as missing. Without `--offline`, `jdix` always asks the cache.
- **What it shows:** Only the fields that `jdix` needs, without the address of the cache. The signature line names the key, though, and that is often the cache's host (such as `cache.nixos.org-1`).
- **Removal:** The automatic collection removes the files with their objects.

If the contents of an object are wrong, jdix says so and downloads it again before it builds anything. The old object stays until the new one is verified. With `--offline`, only a cache on this machine (`file://`) can send it. If that fails, jdix stops with an error. If no cache lists the object any more, jdix builds the package itself without `--offline`, and the damaged object stays unused.

### Links out of the store

A package can have links to files of your system. A normal install of a signed package, as for a `nix:` tool in `mise`, and a build on your machine accept such a link only if the target is one of these, spelled exactly like this:

- `/dev/null` and `/proc/mounts`
- `/etc/fonts/fonts.conf`
- `/etc/environment`
- `/etc/bluetooth/input.conf`, `/etc/bluetooth/main.conf` and `/etc/bluetooth/network.conf`
- `/var/lib/cups`
- `/run/systemd/resolve/stub-resolv.conf` and `/run/systemd/resolve/resolv.conf`
- `/run/opengl-driver/share/egl/egl_external_platform.d/`
- a path below `/etc/zoneinfo/`

`/etc/environment` can also be the target of a relative link that leads there from `/nix/store`.

These links count only at one place in the package, because nixpkgs' `buildFHSEnv` makes them there:

- `bin`, `sbin`, `lib`, `lib32`, `lib64` and `libexec` at the top of the package, each to the folder of the same name in `/usr`
- `usr/lib`, to `/usr/lib64` or `/usr/lib32`
- `usr/lib64/ld-linux.so.2`, to `/usr/lib32/ld-linux.so.2`

Both lists were made for certain packages, such as BlueZ for `/etc/bluetooth`, but they hold for every package. `jdix` keeps such a link as it is and never follows it. A program that you run can follow it, and then reads the file of your system, if there is one. The normal install refuses a package with any other link out of the store, and a build whose output has one fails.

Signed packages that `jdix` downloads unchanged, to build with them or to run them, keep every link inside them as it was signed, also one that isn't on the lists. The same goes for packages in `/nix/store`. `jdix` doesn't follow these links when it checks such a package either. When it copies a package into a private directory with new paths, it accepts the lists and any path below `/etc` and `/run`, and refuses other links out of the store.

A package whose `bin` is a link to `/usr/bin` has no programs for `jdix`: the folder doesn't go into the `PATH` of `jdix x` and `jdix nix shell`, and `jdix run` starts nothing from it. In the same way, its `lib` or `lib64` is no folder with libraries. The packages that `buildFHSEnv` makes for you to run have a real `bin`, and only a package inside them has these links. Their start script puts that package's own `/usr` in place first.

That start script expects the store in `/nix`. In its own copy, `jdix` changes two lines of it: `/nix` is optional, and the folders of your system come before the package's library list instead of after it. The program sees the same folders of your system as before. `jdix` only does this if the whole script is exactly the one of a nixpkgs release since 22.11 and all packages in it are ones that it relocated, and leaves any other script alone, such as one with commands of its own in `extraPreBwrapCmds`. A development shell that `jdix` 1.8.1 or earlier made is set up again when you open it, but one with such a program from nixpkgs 22.11 only once something in the shell changes. If that can't finish, for example offline without the originals, the old shell opens unchanged with a warning, and the program may still not start. If you also use `jdix` 1.8.1 or earlier with the same data directory and it builds the package again, the program doesn't start until a newer `jdix` builds or opens it. The verified original stays as it was signed or built. Where a system restricts unprivileged user namespaces, as Ubuntu 24.04 and later do by default, such a program may still not start, because it brings its own Bubblewrap.

### Finished downloads

After an edit, a download with a pinned hash (such as the packages of an npm lock file) often has another derivation but the same hash and name. A new local build then takes it from an earlier build of the same project. A development shell that has to be set up again, or a package whose build failed or was stopped, takes it from its own earlier attempts, too. Neither the download nor its builder starts, so it needs no yes for builders with network access. It needs no network either, with one exception: if `jdix` has its own fetcher for it, planning still wants what that fetcher would read, such as nixpkgs' list of mirrors for a `mirror://` URL. If that is not on the machine, it comes from a binary cache, or it is downloaded or built under the same rules as any other input.

- **Checked twice:** `jdix` looks for one only if the build may need it and no binary cache has it. It hashes the whole contents against the pinned hash (SHA-256 or SHA-512) before it uses them, then makes a copy for the new build and hashes that too. It leaves incomplete or damaged ones alone and downloads them again, with a warning if the earlier build had finished.
- **Same project only:** Whoever knows a hash could otherwise get contents that are private. So only builds of the same canonical directory count, the one that [trust](#one-answer-for-each-project) goes by. Two checkouts are two projects, and a remote flake is none. `jdix` writes a digest of that directory beside each new build, where no builder can change it. An empty file beside it, with a digest of the directory and the output in its name, has the time of the last use. The path is all that counts: a project that is later put at the same path gets the finished downloads of the earlier one if it names their hashes. This matters on CI machines that keep jdix's directory and check out different projects at one path. If those must not share downloads, give each project its own path or its own `JDIX_ROOT`.
- **The hash alone decides, as in Nix:** If you change a lock file but not its hash in the flake, you still get the old contents, without an error about the hash. `jdix` says when it reuses a download. A machine without the old download still reports the wrong hash. So set the new hash too. A changed hash is always a new download.
- **Limits:** `jdix` looks into the 64 newest builds of the project, and never takes outputs of ordinary builds this way. Builds of jdix 1.5 and earlier have no record of their project, so the first build after an update downloads once more.

## Build sandboxing

On Linux and macOS, sandboxed builders and the setup of a development shell write to pipes, and `jdix` copies what they print. They never get your terminal. A shell's hook and the programs that you start in it do, and so does everything that a caller of the Rust API starts with inherited streams, such as `DevShellPlan::status_trusted` and `SandboxedProgram::status_trusted`: the caller hands over its own streams.

### Linux (Bubblewrap)

Every local build runs under `/usr/bin/bwrap` with the options below. If that file doesn't exist, as on NixOS, `jdix` runs `/run/current-system/sw/bin/bwrap`, but only if root alone can change what that path leads to and the program gets no extra rights (setuid, setgid, file capabilities or `/run/wrappers`). It never takes one from `PATH`.

- `--unshare-all --unshare-user --uid 1000 --gid 100 --hostname localhost`
- `--die-with-parent --new-session --cap-drop ALL`
- Cleared environment (`env_clear`) and closed ambient file descriptors (`fdguard`)
- Only declared inputs mounted read-only at `/nix/store/<path>`, plus a private writable build directory and `/dev` + `/proc`
- Kernel settings in `/proc` mounted read-only where the user could modify them (such as root); the build aborts if that fails
- The device files in `/dev` are the host's. Where the user of `jdix` owns them, as root does, each has a read-only mount: programs can read and write the device, but not change its mode, owner, times or attributes. On a host without the programs for such mounts, a sandbox gets device files that `jdix` made, which belong to another user. The build aborts if that fails
- Matching permissions for `/`, `/nix`, `/nix/store`, `/build`, `/tmp`, `/etc`, and `/dev/shm` and umask `022` to match Nix's sandbox (Bubblewrap < 0.5.0 can only set a subset of modes)
- Matching Nix's syscall-filter errors for `chmod` setuid/setgid bits and extended attributes where the kernel supports seccomp filtering (for output parity; no output retains setuid/setgid bits regardless)

### Builds during evaluation

A flake can read the output of a derivation while it is evaluated, for example to import a generated Nix file (import from derivation). As Nix does by default, `jdix` then gets that output from a binary cache or builds it, and goes on. So **every command that evaluates a flake can start its builders**: not only `jdix build`, but also `jdix eval`, `jdix ls`, `jdix nix flake show`, `jdix check` and `jdix nix path-info`.

The rules are those for all other local builds: always in the sandbox above, and no build without a sandbox. The difference before you trust a project is what a builder [with network access](#fixed-outputs-with-network-access) may do, because it can send its inputs, which can be the project's files, anywhere:

| Command | Builders without network access | Builders with network access |
| --- | --- | --- |
| Builds or runs what you name: `jdix build`, `run`, `x`, `dev`, `check`, and `jdix nix build`, `run`, `shell`, `develop` | start at once | start at once |
| Prints an environment: `jdix env`, `jdix nix print-dev-env` | start at once | only for a trusted project. Typing the command is enough, see [below](#fixed-outputs-with-network-access) |
| Only looks at a project: `jdix eval`, `ls`, `store info`, and `jdix nix eval`, `flake show`, `path-info` | start at once | only for a trusted project. Typing the command does not trust it |
| Reviews a dev shell: `jdix trust --show hook`, `--allow hook` | start at once | the shell's own inputs: at once. What evaluation reads: only for a trusted project |
| Any command in an `.envrc` | start at once | only for a trusted project |

- **Without the trust:** the command stops before that builder or anything it needs starts, and prints the `jdix trust` command for the project. Builds without network access that the same evaluation needed earlier are done by then. After `jdix trust --ignore` the table is the same as before trust. In CI, your own project counts as trusted.
- **Flakes from elsewhere:** a flake that you name with a remote reference, such as `github:` or a tarball URL, can't be trusted. To let `jdix eval` and the like start its builders with network access, get a local copy and trust that.
- **Announced:** each is listed under "will be built" before it starts.
- **What is read:** only the output that the derivation declares, with the bytes that were built or signed, and other store objects only if they are in its closure. The code in it has the limits of any other file of the flake. One evaluation reads at most 64 outputs and 1 GiB of them (512 MiB on a 32-bit system).
- **One build for both:** a builder doesn't always make the same bytes twice. A package or shell that needs the same derivation takes a copy of what evaluation read, checked against the hash from that build, instead of building it again.
- **Shared inputs:** on Linux, `jdix` unpacks a large locked input (from 16 MiB or 5,000 files and directories on) only once for all such builds, into `inputs` in its private root. A project gets that copy only after `jdix` has read and checked the input for this project, so knowing an input's hash is not enough. Builders can only read it, and see only the inputs of their own derivation. Before each build, and once in each evaluation that reads earlier builds, `jdix` checks that no file of it changed, by size, times, mode, owner and inode, and unpacks a changed one again.
- **Turned off:** `allow-import-from-derivation = false` in `nix.conf`, with `--option`, or in the flake's `nixConfig` makes such a read an error. A flake can't turn it on again. `--no-build`, `--dry-run`, `max-jobs = 0` and the tools of `jdix mcp` allow only what a cache or an earlier build has.
- **Rust API:** off by default, see `Session::import_from_derivation` and `DerivationImports`.

### Fixed outputs with network access

`jdix` downloads most fixed-output derivations (FODs) itself. For fetchers it does not reimplement natively (such as npm, pnpm, Yarn Berry, or Composer builders), it runs the derivation's own builder inside the sandbox with network access, as Nix does. Such a builder can reach the internet or local network and transmit its declared inputs (which may include project files).

- **Visibility & flags:** Listed with `(with network access)` before starting; refused under `--offline` or `--no-build`. Always requires sandboxing (refused if sandboxing is disabled). Output must match its pinned hash and may not reference any store path.
- **No surprise network builds on directory entry:** `jdix env`, non-typed `jdix nix print-dev-env`, and commands in `.envrc` start network builders only for a [trusted](#one-answer-for-each-project) project (otherwise failing with the derivation names and `jdix trust` command). Typing `jdix env` or running in CI trusts as usual; under [strict trust](#strict-trust), `jdix trust` itself runs the builders. Remote flakes need `jdix dev` first before `jdix env` can reuse the captured environment. Already-captured environments, binary-cache hits, and offline builds are unaffected; explicit commands like `jdix build` and `jdix x -- CMD` run network builders without prompting (even on ignored projects).
- **Proxy handling:** Passes host proxy variables (`http_proxy`, `https_proxy`, `ftp_proxy`, `all_proxy`, `no_proxy`, case-insensitively) unless overridden by the derivation without `impureEnvVars`; `GOPROXY` passes only when listed in `impureEnvVars`. Refuses any proxy URL containing credentials, a path other than `/`, a query, or a fragment (even non-secret paths like `https://host/goproxy/`). Also refuses loopback or host-local proxy addresses (e.g. `127.0.0.1`, `localhost`) because the builder cannot reach the host. (Native Go module fetches are unaffected.)
- **Go privacy:** Builders that may invoke Go are refused when private Go settings are active; see [Go modules](#go-modules).
- **Host network isolation:**
  - *Linux:* Runs in an isolated network namespace bridged by `pasta`, blocking access to every address assigned to the host at build start (plus keeping multicast/broadcast inside the namespace). `jdix` accepts `pasta` from a binary cache only if its contents match a hash pinned in `jdix`'s source; otherwise it uses `/usr/bin/pasta`.
  - *macOS:* Seatbelt allows only outbound TCP over IPv4 and blocks all current host addresses (closing IPv6 and UDP). `jdix` sets `JAVA_TOOL_OPTIONS` and `DOTNET_SYSTEM_NET_DISABLEIPV6` so Java and .NET use IPv4. Containers/VMs with their own addresses count as the local network. A builder using `pnpm` shares the user's pnpm lock files in `/tmp` (it may hold locks, not remove/replace them).

### macOS (Seatbelt)

Every local build runs under `/usr/bin/sandbox-exec` with:

- Default-deny profile blocking network access (except for the fixed outputs above), IPC, Mach services (except narrowly scoped derivations requesting `configd`), host files, and lists and details of processes that aren't the build's own
- Builds that `jdix` runs at store paths, without network access, may list `/private` and `/tmp`, because some programs open every directory above the one they use, and these builds are below `/private/tmp`. Nothing else can list either directory: not builds with network access, not the recorded setup of a development shell, and not builds that a Rust program starts with `BuildPlan` or `RelocatedBuildGraph`.
  - *Visible:* the names of the entries directly in these two directories, and all details that macOS gives when listing them, such as type, size, times, owner, permissions, Finder info, whether there are extended attributes, and how many entries a subdirectory has. None of the rules we tried hides them.
  - *Closed:* file contents, link targets, the names in subdirectories such as `/private/etc`, access control lists, and the names and values of extended attributes. A build cannot change or create an entry in the two directories, apart from its own files.
  - A build can save these names and details in its output, and a build with network access can use that output.
- Builds that `jdix` runs at store paths share one directory with relocated copies of their inputs, `/tmp/ujdix`, which only your user can enter. While no build runs, it is in `/private/var/tmp/jdix-builds-<uid>`. `JDIX_SHARE_BUILD_INPUTS=false` turns this off: every build then has a private directory at another path, as described below. The path can change linker IDs in a build's output, so turning this on or off can change those.
  - *Closed:* A build can read only its own inputs there, and create, change or delete only its own outputs. It can't list the directory. If it asks for the name of a package that isn't among its own, the answer is "Operation not permitted", whether that is there or not. The same goes for `/private/var/tmp/jdix-builds-<uid>` and all names in it, and for every build that `jdix` runs, also with sharing turned off.
  - *Visible:* all metadata of its own inputs, with their times. These say when `jdix` made the copy, which can be before this build. So a build can tell that a package among its inputs was used on this Mac before, by any project of the same user, and when it was first copied. With sharing turned off, the copies are always new.
  - The names of all inputs are in this directory, also of packages from a local cache that only you sign with your private key. Other builds of the same user can ask for such a name if they know or guess it, and get the refusal above.
  - `jdix` compares every input with its record before a build and after it, and rejects the result if one changed meanwhile. This is for a process that an earlier build left running: macOS lets it keep the permission to write to that build's outputs, and a later build may have a copy of one of them as an input. An input that is a single file and has the name of an output built since the Mac started is copied only while no build runs, in a directory where no build may write, so such a process can't open it before the record is made.
- Some of these builds, and nothing else, may list their own store directory, because programs such as rsync open it to write to an output. These always get a private directory at another path, `/tmp/` and five characters of the package's hash, that `jdix` makes for one build and removes afterwards. So do all before macOS 15, those with too many inputs for the rules above, those with an input that is a single file made by a derivation, those for which another user has the path, and all with sharing turned off. If an input can't be added to the shared directory, a build runs alone, in a private directory at the shared path.
  - *Visible:* the names of the entries directly in it, and all details that macOS gives when listing them. These are the build's inputs, which it can read anyway, and its outputs. In a directory at another path there are also the files `.alive` and `.builder` of `jdix` and, after the builder exits, the `.done` directory described below.
  - *Closed:* the contents, access control lists and extended attributes of `.alive` and `.builder`, everything inside `.done`, and the directory of a build at another path. A build cannot create, change, rename or delete anything there except its outputs.
  - The rule is for the path, so a process that keeps running after its build could also list the directory of a later build that has a private directory at the same path, with the names of that build's inputs. It can't list the shared directory, which has a mode (0300) that lets nobody list it while builds run.
  - A build that lists this directory and writes the names into its output refers to those inputs, as on Linux. Such a build can fail if it limits its references or if the `jdix` folder has a long path.
- Builds that `jdix` runs at store paths may follow the link `/etc`. So a program that looks for an optional file there, such as `/etc/gitconfig`, gets "No such file" when it is missing. A build still can't list `/etc`, but it can find out whether a file with a guessed name exists there, as before. Files that exist there are refused, except for `hosts`, `resolv.conf` and `services` in builds with network access.
- In home directories and on other volumes (`/Users` and `/Volumes`), a build can only find out whether a file exists if it may read it. Everything else there is refused, so a missing file looks forbidden, not missing. Elsewhere on the system volume, except in the [directories of shared inputs](#macos-seatbelt), a build can still ask whether a path that it knows or guesses exists.
- Of `/dev`, a build can use `null`, `zero`, `random`, `urandom` and its own descriptors in `/dev/fd`. Builds that `jdix` runs at store paths may also use the names `/dev/stdin`, `/dev/stdout` and `/dev/stderr`, which are links to the first three of these descriptors. A build's input is always empty and its output goes to a pipe, so none of them leads to your terminal.
- Signals restricted to processes in the same sandbox. A build that knows or guesses the PID of another process can still learn that it exists, its process group and session, its priority, how it is signed, and when it forks, runs another program or ends.
- All filesystem paths passed strictly as `-D` parameters rather than interpolated into profile text
- `/usr/bin/env` trampoline to pass derivation variables safely across SIP
- Outputs moved into a write-protected `.done` staging directory immediately upon exit before auditing and publication

::: info Known macOS single-user boundary
Because macOS builds run as your user UID without a daemon, a malicious builder process that deliberately detaches from its process group and closes inherited descriptors cannot be distinguished from your own processes by the kernel. Moving outputs to `.done` protects output integrity; treat untrusted local builds with the same caution you would apply to `cargo build` or `npm install`.

If you stop `jdix` with Ctrl-C, SIGTERM or SIGHUP, it kills the process groups of running builds and removes their directories before it ends. It waits for that for up to 10 seconds, and not at all if you press Ctrl-C again. After that, directories can stay until the next build of the same package. A process that left its group runs on, and after SIGKILL so does the builder.

The same goes for the recorded setup of a development shell, which `jdix env` runs before you trust the project, as on Linux. On Linux every process of the setup ends with its sandbox. On macOS a setup can leave a process running. It stays in the Seatbelt sandbox: no network, no access to your files or the project, and nowhere to write once `jdix` has removed the setup's directory. `jdix` does not wait for it. If you stop `jdix` with Ctrl-C or a kill, a setup that ignores the signal runs on and keeps its directory until `jdix store gc`.

On macOS, `DEVELOPER_DIR`, `SDKROOT`, `TOOLCHAINS`, `COMPILER_PATH`, `CCC_OVERRIDE_OPTIONS` and `CFFIXED_USER_HOME` are not passed on before you trust the project.

A builder or a setup can put file flags or access control lists on its files. `jdix` takes them off when it removes its own directory, without following links.

The hook, and anything else outside of the sandbox, still needs your yes.
:::

## Signed binary caches & catalog

- **Binary caches:** Every `.narinfo` is checked against pinned Ed25519 public keys, and the unpacked archive must match the signed `NarHash` and `NarSize` before anything is installed. The hash and size of the compressed download (`FileHash` and `FileSize`) are not signed, so `jdix` only checks their form, if they are there. The download is limited in size instead.
- **Hosted catalog (`nix.jdx.dev`):** Clients pin the publisher's Ed25519 key and a monotonic rollback floor (`sequence` + snapshot digest). Every level of the bucketed tree (`snapshot → root → bucket → shard`) is bounded in size and hash-verified before parsing. Signing happens only from green `main` in an isolated GitHub Actions environment.
- **FileVault `/nix/store` on macOS:** On FileVault-enabled Macs, setup refuses unencrypted volumes, generates a 256-bit passphrase stored in `/Library/Keychains/System.keychain` scoped to `diskutil` and `security`, and installs a `root:wheel` (`0644`) boot unlock LaunchDaemon whose permissions and targets are audited by `jdix store status`.
