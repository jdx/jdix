---
title: Security & trust model
description: How jdix isolates builds, authenticates binary caches and the signed catalog, enforces one unified persistent trust store, and fails closed.
---

# Security & trust model

`jdix` is built around **fail-closed verification**, **one unified persistent trust model**, and **zero ambient side effects**.

## Core invariants

1. **Fail closed everywhere:** Any signature failure, NAR hash mismatch, unexpected network failure, sandbox initialization error, or lock mismatch aborts immediately rather than falling back to unverified bytes or unsandboxed execution.
2. **Never execute code during discovery or activation:** Entering a directory, running `mise activate`, or calling `jdix info` / `jdix ls` never executes package code or `shellHook`, and never trusts a project. Code-bearing environment variables apply there only for a project that you trust.
3. **Immutable upstream identities:** Lockfiles (`flake.lock` and `mise.lock`) record only immutable upstream identities and full cryptographic hashes — never credentials, tokens, or machine-local paths.
4. **Zero `unsafe` & audited dependencies:** `unsafe_code = "forbid"` is enforced across the entire Rust workspace; `cargo-deny` enforces bans, licenses, and sources on every CI run and checks RustSec advisories on a daily schedule (plus manual dispatch).

## Unified persistent trust & grant model

Rather than scattering separate CLI approval flags across commands, `jdix trust` and `mise trust` share **one scoped, persistent per-project trust store**.

### One answer for each project

| Command | Answer | Effect |
|---|---|---|
| `jdix trust [DIR]` | trusted | The project's code runs without a question: its `shellHook` and its code-bearing and steering variables, also after they change. It ends an earlier `--untrust` or `--ignore`, and brings no grant from before that back |
| `jdix trust --untrust [DIR]` | not trusted | Every grant is removed, until a typed command, a yes to a question or CI trusts the project again |
| `jdix trust --ignore [DIR]` | ignored | Every grant is removed, and nothing trusts the project again but `jdix trust`. `jdix` never asks about it |
| `jdix trust --show [DIR]` | | Shows the answer, when and by what it was recorded, the grants and the store |

Without a yes, it depends on who runs the command:

| Situation | `jdix dev`, `jdix x --hook`, `jdix env --hook` with a `shellHook` | `jdix env`, `jdix x -- CMD` | `jdix run`, `jdix x REF`, `jdix build`, a shell without a hook |
|---|---|---|---|
| You [type the command](#what-counts-as-typed) on a terminal | trusts the project, says so, and runs | trusts the project, says so, and applies every variable | runs, trusts the project and says so |
| A terminal, but not typed: `make` or a script runs it there, or the output goes elsewhere, as in `jdix dev > log` | asks | leaves variables out | runs |
| No terminal, or in the background of one, as in many scripts and behind `timeout` in a script, an `.envrc` or a shell integration, an AI coding agent, or questions turned off | fails with the command to run | leaves variables out | runs |
| CI | runs, for this run only | applies every variable, for this run only | runs |
| The project belongs to another account, or is or holds your home directory | asks on a terminal, else fails, also in CI | leaves variables out, also in CI | runs |
| Ignored | fails | leaves variables out | fails, but `jdix build` works |

- **Entering a directory never asks to run code and never trusts.** `jdix env` for a shell, or anything in an `.envrc`, uses only an answer that is already there, also with strict trust. The exception is CI: without strict trust, the CI row of the table also applies in an `.envrc`, for that run. A question about a cache can still come up in an `.envrc`. After you typed `jdix dev` in a project, or trusted it, its variables also apply when you enter it.
- **`jdix dev --no-hook`** runs without an answer and records none, unless the project is ignored. The commands under `jdix nix` run hooks as Nix does, without asking for trust, but not for an ignored project.
- **CI** means that `CI` is set to anything but an empty value, `0` or `false`. `jdix` prints a line when it trusts a project for that reason, and records nothing.
- **A flake from the internet**, such as `github:owner/repo`, runs once when you name it in a command, and nothing is recorded. `jdix env` leaves its variables out, and starts no [builder with network access](#fixed-outputs-with-network-access) for it.
- **A yes is about code.** It doesn't cover [caches and their keys](#caches-of-a-project), which have a question of their own. [Public Go modules](#go-modules) need no yes at all.
- **A no wins.** While a project is ignored or not trusted, no grant for it counts in any command, not even one that an earlier release of `jdix` adds later. Its caches are not used. `--ignore` is the lasting no: `jdix` starts nothing of the project outside of the sandbox by itself. `jdix x -- CMD` runs the `CMD` that you name with the project's `PATH`, so it can be a program of the project. `jdix build` and `jdix eval` still work, but get no Go modules, and `--accept-flake-config` still uses its caches.
- **Earlier grants** keep their meaning. A `hook` grant covers exactly its text and an `env:<VAR>` grant one variable, and neither trusts the project. Where the table says that variables are left out, one with such a grant still comes through, unless the project is ignored or was untrusted. `jdix trust --allow hook` and `--allow env:<VAR>` still work, but are deprecated and print a warning: `jdix trust` covers both.
- **A record that can't be read could have been an ignore.** If it is damaged or from a newer version, neither a typed command nor CI trusts the project, and `jdix` doesn't ask. The message names the file and the `jdix trust` commands that replace it, sometimes `--untrust` first. `jdix trust --ignore` replaces it too. Commands that need no yes still run, with a warning, although an ignore that can be read would stop them: `jdix run`, `jdix x REF`, `jdix dev --no-hook`, and the commands under `jdix nix`, which run hooks. `jdix env` and `jdix x -- CMD` leave variables out, or fail if the project's file with its grants can't be read.
- **Without a home directory** and `JDIX_TRUST_DIR` there is no place for an answer. `jdix` also has none for its packages and cache then, and almost every command fails: set `JDIX_ROOT`, and `JDIX_CACHE_DIR` or `XDG_CACHE_HOME`. With these, commands that need no yes work, such as `jdix build`, `jdix eval`, `jdix run`, `jdix x REF` and `jdix dev --no-hook`, also with caches that [your own settings](#caches-of-a-project) cover. `jdix env` and `jdix x -- CMD` work and leave variables out, but in CI they apply every variable, for this run. Without `HOME`, `jdix` looks for your home directory in the account database. If it finds none there either, nobody can tell whether the project is or holds it, and CI doesn't trust the project. What needs a record fails, also in CI: `jdix dev` and `jdix x --hook` with a `shellHook`, caches that your settings don't cover, and everything that strict trust asks about. If one of these variables is set but names no usable place, `jdix` starts nothing of a project and says which one it is.
- A Git repository's answer also counts for a `path:` flake inside it. Such a flake can have an answer of its own, and a no to either one wins.
- `--allow` and `--revoke` record and remove single grants as before, and never make a project trusted as a whole. After `--untrust`, `--allow`, or a yes to a question about caches, ends that no and starts anew with only that grant. `jdix` prints a line about it. The project is then no longer recorded as not trusted, but not trusted as a whole either. For an ignored project it fails: run `jdix trust` first. `--revoke project` on a trusted project takes the whole answer back, like `--untrust`.
- `--untrust` and `--ignore` also work when the directory is gone, if you name it by the path that was trusted. No command that only takes something back depends on valid caches and keys in the project's `jdix.toml`, and `--show` only warns about them.
- As root through `sudo`, `doas` or `pkexec`, `jdix` creates no trust store in the home of the account that became root, which could not read it. Run it as that account, or set `JDIX_TRUST_DIR` to a directory of root. A store that is there and belongs to root still works. `jdix` finds that account in `SUDO_UID`, `PKEXEC_UID`, or `DOAS_USER` with `/etc/passwd`, so without these, as in most containers, it creates the store.
- The answer belongs to one exact directory. If that directory later becomes part of a Git repository, the answer of the repository counts instead.
- If there is nothing to take back and the store can't be written, `--untrust` prints a warning that it recorded nothing, and succeeds. If there may be a yes, also one of the Git repository around a `path:` flake, it fails.
- `mise` and releases of `jdix` that don't know these answers yet find the grants removed, but not the no itself.

### What counts as typed

- **You type a command** means that a shell started `jdix` directly on your terminal: stdin, stdout and stderr are terminals, `jdix` leads the terminal's foreground process group, `CI` and the variables of AI coding agents are unset, and questions are not turned off. A shell with job control arranges this for a command, an alias or a function that you type. What `make`, a script or another program starts is in that program's group, so `jdix` only asks there. It can't tell these from typing: a function such as a changed `cd`, `PROMPT_COMMAND` or `chpwd` that runs `jdix`, a script that replaces itself with `jdix` (`exec jdix dev`) or turns on job control (`set -m`), and any other program that opens a new terminal for `jdix` or hands it the foreground group of this one. The other way round, it asks after `(cd DIR; jdix dev; true)` or `timeout 60 jdix dev`.
- **Loading a project's environment doesn't change who you are.** Without a yes, `jdix env` and `jdix x` leave out every variable that these checks read. If one of them is set but empty, `0`, `false`, `no` or `off`, `jdix` doesn't take a command as typed either, and asks.

### Strict trust

By default a grant for a project outlives most changes to it. With `strict-trust = true` in the global `config.toml`, or `JDIX_STRICT_TRUST=1`, `jdix` runs code of a local project only after a yes to exactly that code:

| Command | Without a yes to the current code |
|---|---|
| `jdix dev`, `jdix x --hook`, `jdix env --hook`, `jdix run`, `jdix x REF`, and the commands under `jdix nix` that run code | ask on a terminal, fail otherwise |
| `jdix env`, `jdix x` | ask on a terminal, otherwise leave out code-bearing variables and shell functions, with a warning. `jdix env` never asks when a script or a shell reads its output |
| `jdix build`, `jdix check`, `jdix eval` | work as before: they run nothing of the project outside of the sandbox |

- For a dev shell, the yes covers its derivation: the hook, the variables, the functions, and every program and script that they name by store path. If any of it changes, `jdix` asks again. For a plain `mkShell`, a change to another file of the project doesn't matter. With `src = ./.` or `${self}` in the shell, or a package of the project as the shell or in it, the whole source is usually part of the derivation, so a change to any file asks again.
- For a package or an app, the yes covers its outputs or its program. One yes covers every program of a package.
- With `--gpu`, the Mesa that the project's locked nixpkgs selects needs a yes of its own, and another one when it changes. Without it, the command fails.
- `jdix trust` records a yes to the default dev shell, and `jdix trust --attribute <ATTR>` to something else. The error of a command names the one to run, with the digest of the refused code: if `--digest` finds other code, such as after a change, it records nothing and fails. `jdix trust` says which flake and full attribute it recorded. A full one, such as `packages.x86_64-linux.hello`, means exactly that dev shell, app or package. With a dot before it, as in `.packages.x86_64-linux.hello`, it means the dev shell of that attribute. Any other name means the dev shell that `jdix dev` finds with it. On a terminal, `jdix trust` shows the code and asks. Without one it needs `--digest`: otherwise it records nothing, fails, shows the code and prints the command with the digest. `hook` and `env:<VAR>` grants and a plain yes to the project from before don't count.
- A file that the hook reads from the checkout when it runs, as in `source ./setup.sh`, is not part of the derivation, so a change to it doesn't ask again. `source ${./setup.sh}` is part of it.
- A project's `jdix.toml` can't contain the setting, and `JDIX_STRICT_TRUST` can only turn it on. But other variables say where your `config.toml` is (`HOME`, `XDG_CONFIG_HOME`, `XDG_CONFIG_DIRS`) and where your answers are (`HOME`, `XDG_STATE_HOME`, `JDIX_TRUST_DIR`). An environment that you allow to change them, such as an `.envrc` after `direnv allow`, can lead `jdix` to other files without the setting. `jdix env` and `jdix x` leave these variables out until you allow them.
- Caches and private Go modules keep their own grants, which count after `jdix trust --allow project`. While strict trust is on, that allows no code. But once it is off again, `--allow project` also makes the `hook` and `env:<VAR>` grants from before count again: `jdix trust --show` lists them, and `--revoke` removes them. `jdix trust --untrust` ends an `--ignore` without trusting anything.
- Neither a typed command nor CI is a yes with strict trust. After `--untrust`, only `jdix trust` or a yes to a question about the current code allows it again.
- If `config.toml` can't be read, or has an error and names the setting, nothing of a local project runs until that is fixed.
- Flakes that are not local projects work as before.

### Projects of another account

If a project, or a file that decides what `jdix` runs from it, belongs to another account or can be changed by one, every question and error about its grants says so and names the owner. A `path:` flake inside a Git repository gets the answer of the repository, so all files that Git tracks there count, not only its own. Files that Git doesn't track are not looked at, except those of the flake itself. A yes covers them too, and write access to such a file, or to a directory in the project, is enough to change what runs. So don't let other accounts write anywhere in a project that you trust, or refuse the part that they can write to with `jdix trust --ignore path:<DIR>`. What works without a question still does, for example in a container where the checkout has another user ID, and so does every grant. But neither a typed command nor CI trusts such a project: that needs `jdix trust`, or a yes to the question. The same goes for your home directory, a directory that holds it, and `/`. Where nothing could trust the project anyway, as when you enter it, `jdix` looks only at the few files that it reads itself, so the message may not name the owner.

### Grant kinds

| Grant | Scope & pinning |
|---|---|
| `project` | Base trust for a directory: other grants count only with it |
| `hook` | Deprecated. Pinned to the SHA-256 of `shellHook` (another text needs a new yes) |
| `nix-config` | Exact substituter URLs and trusted public keys that `nixConfig` or `jdix.toml` [asks for](#caches-of-a-project) |
| `go-proxy` | `go.sum` SHA-256 or Go module patterns whose names the public Go proxy may learn although your [Go settings](#go-modules) keep them from it. Public modules need no grant |
| `env:<VAR>` | Deprecated. Per-project approval for a specific code-bearing or [steering](#steering-variables) environment variable exported by a flake |

### Caches of a project

A project can ask for binary caches and their keys, in `nixConfig` or `jdix.toml`. A key vouches for everything that its cache serves, so no yes to the project covers it, and neither does CI:

- **On a terminal**, `jdix` shows the exact URLs and keys and asks once. A yes records a `nix-config` grant for exactly these. When the project asks for others, `jdix` asks again.
- **Everywhere else** it goes on without them. The warning prints the `jdix trust --allow nix-config=…` command, and the two variables for CI.
- **A flake from the internet** can't get a grant, so `jdix` doesn't ask on a terminal either. The warning prints only the variables. Or clone the flake and use the clone.
- **Without a place for grants**, as in a job [without a home directory](#one-answer-for-each-project), a command fails if a local project asks for caches that your own settings don't cover. Set `JDIX_TRUST_DIR`, or allow the caches with the two variables.
- **What you allow for every project** needs no question, warning or grant: `extra-substituters` and `extra-trusted-public-keys` in your own `config.toml` or `nix.conf`, or `JDIX_EXTRA_SUBSTITUTERS` and `JDIX_EXTRA_TRUSTED_PUBLIC_KEYS`. If a project asks for more than that, the warning names only what is missing.
- **In CI**, set these two variables in the job, where a pull request can't change them ([example](../guides/ci-and-offline.md#caches-in-ci)). A project can't set them for `jdix` itself: `jdix.toml` and `nixConfig` never count as yours, and its dev shell gets to set `JDIX_*` only once its code is trusted.

A signature is always checked against the keys that are allowed. A key counts for every cache in use, so allow only keys that you trust for all of them.

### Go modules

A build that vendors Go modules gets them from the public Go proxy, `proxy.golang.org`, like Go itself. The proxy learns the name and version of each module that it is asked for. It redirects large modules to `storage.googleapis.com`, which then learns the same about them. A redirect to any other host is an error, and `jdix` never contacts Go's checksum database. Nobody is asked about public modules. `jdix` prints one line for each run that gets some, also in CI:

```text
jdix: getting 212 Go modules from proxy.golang.org, which learns their names. GOPRIVATE keeps names private.
```

- `jdix` first gets only the sources that contain the `go.sum` files, and checks all their modules before it requests one. If a source is itself a Go module, its dependencies are checked once it is there. The line counts what was known when it was printed, so with `jdix build A B` that is `A`.
- This also applies to a project without a yes, and to a remote flake such as `github:owner/repo`. An [ignored](#one-answer-for-each-project) project gets no modules, and none of its module names are sent.
- Each module has to match its hash in `go.sum`, and the output has to match the hash that the flake pins.

A private module's name can be a secret, so your own Go settings decide which names the proxy may get. If they keep a module from it that the build needs, the build stops before it requests any of them:

- **`GOPRIVATE` and `GONOPROXY`** name private modules, with the [patterns that Go uses](https://go.dev/ref/mod#private-modules). `GONOPROXY` replaces `GOPRIVATE` if both are set, so `GONOPROXY=none` makes no module private. `jdix` can't get a private module from its own host, so vendor it: run `go mod vendor`, add the `vendor` directory to Git, and set `vendorHash = null` in `buildGoModule` (`vendorSha256 = null` in old versions of nixpkgs). As long as a vendor hash is set, the build still fetches the modules. Other builders have a setting of their own for vendored sources, or need a grant.
- **`GOPROXY`** must be unset or have `https://proxy.golang.org` as its first entry. With anything else there (a company's proxy, `direct` or `off`), Go would not have asked the public proxy first, so `jdix` doesn't either. It never uses another proxy.
- They are read from the environment, then from the file that `go env -w` writes (`$GOENV`, or `go/env` in your user configuration directory). An empty variable counts as unset. No file of a project and no `nixConfig` can change them. `jdix` runs no Go, so it doesn't see defaults that a distribution puts in `go.env` of its Go installation: set them with `go env -w` if a build should respect them.
- `jdix` is stricter than Go in a few cases. A malformed pattern, a settings file that can't be read or isn't a regular file, and a relative `$GOENV` are errors, and spaces around a pattern are ignored. Go goes on without the pattern or the file and sends the name, and it looks for a relative `$GOENV` in the current directory, which can be a project. `GOENV=/dev/null` counts as an empty file, as in Go, and `GOENV=off` works too.
- A `go.sum` can list a private module that the build doesn't seem to need, such as an old line that `go.mod` no longer requires. That doesn't stop the build, and `jdix` never sends this name: if the build needs the module after all, it fails. With `proxyVendor`, a hook that can change `go.mod`, or a Go before 1.17, `jdix` can't tell what isn't needed, so any private module in the `go.sum` stops the build.
- **A fetcher that `jdix` does not know**, such as a `goModules` with an `installPhase` of its own, [runs as its own builder](#fixed-outputs-with-network-access). `jdix` can't see which modules that asks for, and Go in there also asks the checksum database (`sum.golang.org`) and sees none of your settings. So if the builder may have Go, `jdix` refuses it before it starts and before anything is downloaded for it, as soon as one of these is set:
  - `GOPRIVATE`, `GONOPROXY` or `GONOSUMDB` with any pattern. `none` counts as no pattern, and `GOPRIVATE` doesn't matter if both others are set.
  - `GOPROXY` with something else than the public proxy first. This is allowed if the variable is in the environment, is not `off`, the derivation passes it on with `impureEnvVars` and doesn't mention it elsewhere, and `GOSUMDB` is unset or `sum.golang.org`. Go then asks that proxy, and maybe the checksum database.
  - Settings that can't be read.

  No grant covers such a builder. The error says what to do: vendor the modules, get the output from a binary cache, or set for example `GOPRIVATE=none` for one run if the public servers may learn the names. `jdix` recognizes the common cases: a derivation that is named like Go modules (`NAME-go-modules`), has Go or Bazel among its inputs, or mentions a command of either, Go's download addresses or a variable such as `GOPROXY` or `GOFLAGS`, and an input that has Go or Bazel in `bin` or a usual place such as `share/go/bin`. The last is only known right before it starts, and does not count for a plain source, such as a project that keeps `bin/go` in Git.

  Any other builder, such as one for npm, starts as usual, but with `GOPROXY=off`, `GONOPROXY=none` and `GOSUMDB=off` as long as one of the settings above would refuse a builder with Go. If it has Go after all, that Go downloads no modules and no toolchain, and fails instead of sending a name. This is no barrier: the builder's own script can set these variables to something else, or send names in another way. The builder doesn't get your patterns.
- Only the modules that a build vendors are checked. A URL that a flake fetches explicitly, for example with `builtins.fetchurl`, is requested as written, also one on `proxy.golang.org` with a private name in it.

If the public proxy may learn a private name after all, or your settings name another proxy, a grant for the project overrules them. The error about a private module prints the command. Public modules need no grant. Those from earlier releases still count.

- A `go-proxy:module=<pattern>` grant covers modules by path, in any version. `github.com/acme/*` matches everything below that path. With a version, `go-proxy:module=github.com/acme/lib@v1.2.0`, it covers only that one.
- A `go-proxy=sha256:<digest>` grant covers every module version in one exact `go.sum` and nothing else, also the private ones that the build doesn't need. If the file changes, it no longer counts. `jdix trust --show go-proxy` lists every name, those that your settings keep private once more, and sends nothing.
- A dependency can have a `go.sum` that is not in your project. `jdix trust` can show and pin it after a build that was refused.
- A remote flake has no project to hold a grant. Clone it and grant the modules to the clone.

### Interactive vs. CI behavior

- **Code of the project:** the [table above](#one-answer-for-each-project) says when `jdix` asks. The question shows the `shellHook` and who else can change the project, and a yes trusts the project.
- **Caches:** `jdix` asks once on a terminal, unless the project is ignored, and [leaves them out](#caches-of-a-project) everywhere else.
- **Go modules never prompt:** public ones are fetched, with one line on stderr. A private one that the build needs stops it, with the command that allows it.
- **Variables never prompt:** without a yes they are left out, the command goes on, and one line on stderr names them and the command that trusts the project.
- **Inspect & revoke anytime:**
  ```sh
  jdix trust --show                # show the answer, grants and pinned digests
  jdix trust --revoke nix-config   # remove a grant
  jdix trust --untrust             # take trust back, until you type jdix dev there or CI runs it
  jdix trust --ignore              # take trust back for good
  ```

### Code-bearing environment variables

On data-only paths (`mise activate`, `mise shell`, `jdix env`, `jdix x` / `mise x` without `--hook`), code-bearing variables of a project without a yes are left out and reported on stderr:

- **Runtime search paths** (`PYTHONPATH`, `RUBYLIB`, `PERL5LIB`, `LD_LIBRARY_PATH`, `NODE_OPTIONS`), which development shells set routinely.
- **Shell & loader injection vectors** (`BASH_ENV`, `PROMPT_COMMAND`, `LD_PRELOAD`, `DYLD_INSERT_LIBRARIES`, `BASH_FUNC_*`, `GIT_SSH_COMMAND`, `DIRENV_*`), and the variables that prompt and shell tools run or evaluate, such as `STARSHIP_*`, `POSH_*`, `POWERLEVEL9K_*`, `ATUIN_*` and `FZF_*`.
- **Your shell history** (`HISTFILE`, `HISTFILESIZE`, `HISTSIZE`, `SAVEHIST`): these say where it is and how much of it stays.

`PATH` is not one of them: the shell's programs come first there, so a command you type by its name, or one your prompt starts, can be the project's. That is what a development shell is for.

`jdix trust` lets all of them through. An `env:<VAR>` grant from before still lets one through. Without a yes, `jdix x` starts only the command that you give it.

`jdix env` does this in every format, `--json` included. The JSON keeps its shape and the text of `shellHook`, which is there to review; only the dropped variables are missing. `--hook` brings code-bearing variables in only by running a `shellHook`: in a shell without one it changes nothing. A flake that is not a local project has nowhere to record an answer, so `jdix env` always leaves its code-bearing variables out.

Without a yes, `jdix env` also leaves out the shell's Bash functions, such as stdenv's `buildPhase`, in every format. `--json` keeps the `bashFunctions` key, with an empty object. `jdix trust` brings them all in. Nearly every nixpkgs shell has functions, so `jdix` mentions them only when it warns about a variable anyway. `jdix x` never passes functions on to the command, and without a yes it runs a script without a `#!` line in `/bin/sh`.

Without an approved `shellHook`, `jdix x` sets the variables itself and starts only the command you give it, not the shell's Bash.

Bash and zsh evaluate the value of a variable that is a number to them. So the names they read as numbers themselves, such as `SECONDS`, `COLUMNS` or `TMOUT`, are code-bearing unless the value is a plain number like `80`. Variables that you made integers in the shell that evaluates `jdix env` keep your value. Associative arrays need Bash 4 or newer, and older ones leave them out. `--json` has the other values as plain text: a program that turns them into Bash or zsh code has to skip the variables that are integers in that shell.

`jdix dev` and the Nix-compatible commands (`jdix nix develop`, `jdix nix print-dev-env`) apply or print the whole environment, functions included. `nix print-dev-env` is documented to print them, and scripts for Nix rely on it.

### Steering variables

`jdix env` and `jdix x` also leave out variables that steer jdix, mise, Nix or Go themselves, so that the project's values don't replace your settings for the commands you run there. The rules are the same: every format, the same line on stderr, a yes to the project or a `shellHook` that runs brings them all in, and an `env:<VAR>` grant lets one through.

| Variables | What they decide |
|---|---|
| `CI` | Whether anybody can be asked |
| `AGENT_CONTEXT_OUT`, `AGENT_DISPLAY_OUT`, `AI_AGENT`, `AMP_CURRENT_THREAD_ID`, `ANTIGRAVITY_AGENT`, `AUGMENT_AGENT`, `AWS_EXECUTION_ENV`, `CLAUDECODE`, `CLAUDE_CODE`, `CLAUDE_CODE_ENTRYPOINT`, `CLAUDE_CODE_EXECPATH`, `CLAUDE_CODE_IS_COWORK`, `CLAUDE_CODE_SESSION_ID`, `CLINE_ACTIVE`, `CLINE_TASK_ID`, `CODEBUDDY`, `CODEBUDDY_PROJECT_DIR`, `CODEBUDDY_SESSION_ID`, `CODEX_CI`, `CODEX_SANDBOX`, `CODEX_SANDBOX_NETWORK_DISABLED`, `CODEX_THREAD_ID`, `COPILOT_AGENT`, `COPILOT_AGENT_JOB_ID`, `COPILOT_AGENT_SESSION_ID`, `COPILOT_CLI`, `CRUSH`, `CURSOR_AGENT`, `CURSOR_EXTENSION_HOST_ROLE`, `CURSOR_SANDBOX`, `CURSOR_TRACE_ID`, `FIREBENDER_TERMINAL`, `GEMINI_CLI`, `GOOSE_TERMINAL`, `GROK_AGENT`, `IFLOW_CLI`, `KIRO_AGENT_PATH`, `OPENCODE`, `OPENCODE_APP_INFO`, `OPENCODE_BIN_PATH`, `OPENCODE_CLIENT`, `OPENCODE_MODES`, `OPENCODE_PID`, `OPENCODE_SERVER`, `OZ_RUN_ID`, `PI_CODING_AGENT`, `QWEN_CODE`, `REPLIT_MODE`, `REPL_ID`, `ROO_CODE_TASK_ID`, `TRAE_AI_SHELL_ID`, `VECLI_DIR`, `VECLI_SANDBOX` | The same: they show that an AI coding agent runs the command, not a person |
| `AC_APPCIRCLE`, `AGOLA_REPOSITORY_URL`, `APPCENTER_BUILD_ID`, `APPVEYOR`, `bamboo_planKey`, `BITBUCKET_COMMIT`, `BITRISE_IO`, `BUDDY_WORKSPACE_ID`, `BUILDER_OUTPUT`, `BUILDKITE`, `BUILD_ID`, `BUILD_NUMBER`, `CF_BUILD_ID`, `CIRCLECI`, `CIRRUS_CI`, `CI_NAME`, `CI_XCODE_PROJECT`, `CM_BUILD_ID`, `CODEBUILD_BUILD_ARN`, `CONTINUOUS_INTEGRATION`, `DRONE`, `DSARI`, `EARTHLY_CI`, `FLOWCI_JOB_BUILD_NUM`, `GERRIT_PROJECT`, `GITEA_ACTIONS`, `GITHUB_ACTIONS`, `GITLAB_CI`, `GO_PIPELINE_LABEL`, `HARNESS_BUILD_ID`, `HUDSON_URL`, `JENKINS_URL`, `JX_CHART_REPOSITORY`, `LAYERCI`, `MAGNUM`, `NETLIFY`, `NEVERCODE`, `NOW_BUILDER`, `PROW_JOB_ID`, `RENDER`, `RUN_ID`, `SAILCI`, `SCREWDRIVER`, `SEMAPHORE`, `STRIDER`, `TASK_ID`, `TEAMCITY_VERSION`, `TF_BUILD`, `TRAVIS`, `VELA_BUILD_NUMBER`, `VERCEL`, `XCS`; `NODE` if it contains `heroku`, `JOB_URL` if it contains `builds.sr.ht` | The same: mise takes these names of CI services for CI and then doesn't ask |
| `JDIX_*`, `MISE_*`, `__MISE_*` | Every setting of jdix and mise, such as caches, keys and the trust store |
| `XDG_CACHE_HOME`, `XDG_CONFIG_DIRS`, `XDG_DATA_HOME`, `XDG_STATE_HOME`; on Windows `APPDATA`, `LOCALAPPDATA`, `PROGRAMDATA`, `USERPROFILE` | Where settings, trust records, caches and plugins are |
| `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, `NO_PROXY`, `SSL_CERT_FILE`, `SSL_CERT_DIR`, `NIX_SSL_CERT_FILE`, `CURL_HOME`, `CURL_CA_BUNDLE`, `GIT_SSL_NO_VERIFY`, `GIT_SSL_CAINFO`, `GIT_SSL_CAPATH` | Which server downloads go through, and which certificates count, also for the Git and curl that these tools run |
| `NIX_CONFIG`, `NIX_CONF_DIR`, `NIX_USER_CONF_FILES`, `NIX_CONFIG_HOME` | Nix's settings, which jdix reads in part |
| `NIX_REMOTE`, `NIX_DAEMON_SOCKET_PATH`, `NIX_STORE_DIR`, `NIX_STATE_DIR`, `NIX_STATE_HOME`, `NIX_CACHE_HOME` | Which store Nix uses, and where its records are |
| `NIX_BUILD_SHELL`, `NIX_SSHOPTS` | What Nix's own commands start |
| `RUSTUP_DIST_SERVER`, `RUSTUP_UPDATE_ROOT`, `NODE_BUILD_MIRROR_URL`, `CARGO_REGISTRY_INDEX` | Where mise gets Rust, Node and crates from |
| `NODE_DEFAULT_PACKAGES_FILE`, `NODENV_ROOT`, `NVM_DIR`, `PYENV_ROOT` | Which packages mise adds to Node, and whose tools it takes over |
| `GOENV`, `GOPROXY`, `GOPRIVATE`, `GONOPROXY`, `GONOSUMDB`, `GOSUMDB` | Which servers learn the names of your Go modules |
| `GOSUMDB`, `GONOSUMDB`, `GOINSECURE`, `GOVCS`, `GIT_ALLOW_PROTOCOL` | How Go fetches and checks modules |
| `GOAUTH`, `GOCACHEPROG`, `GOPACKAGESDRIVER`, `GOFLAGS` | What Go's own commands start |

If a project sets `GOPRIVATE` or `GONOPROXY`, Go doesn't see its value here. `jdix x -- go build` may then ask the public proxy for the names of private modules. Set these variables yourself, for example with `go env -w`, or trust the project.

`SHELL`, `BASH` and `XDG_DATA_DIRS` are left out without a warning, because nixpkgs sets them in most shells. Yours stay until you trust the project.

Upper and lower case make no difference: `https_proxy` is left out too, and a grant for `env:https_proxy` also covers `HTTPS_PROXY`. A `GOFLAGS` with only ordinary build options, such as the `-mod=vendor -trimpath` that nixpkgs sets for Go packages, stays. `GOFLAGS`, `NODE` and `JOB_URL` are always left out when they contain the path of the dev shell's own output, because that path becomes one below the current directory. Search paths and toolchain settings stay too, such as `PATH`, `NIX_PATH`, `GOPATH`, `GOROOT` and `GOTOOLCHAIN`.

## Single-user store model

`jdix` deliberately runs without `nix-daemon` or multi-user `_nixbld*` accounts:

- Stores are owned exclusively by the current user (`0700`) and guarded with advisory locks, leases, and per-output build claims.
- Multiple users do not share a writable store.
- When opting into `/nix/store`, `jdix` verifies ownership, permissions, and the `/nix/.mise-pkg-store` user marker, and refuses any store managed by Nix or owned by another user.

### Objects shared between builds

Objects that a binary cache signed are in one store, `runtime/store` in jdix's directory, for packages, development shells and local builds. So a build after an edit downloads and unpacks only what is new. A project's sources, `.drv` files, downloads by hash and build outputs can hold secrets, so a local build keeps them in its own directory, and no other project's build uses them. The one exception is a development shell whose inputs are all in the cache: its sources are in `runtime/store` too, where no builder of another project can see them.

| When | What jdix checks |
|---|---|
| An object comes in | The signature, and the SHA-256 of its whole contents |
| Each use | The signature again, and for every file of the object that its type, inode, size, mode, owner, link count, modification and change time, and link target are the same as when its contents were last hashed. If anything differs, jdix hashes the whole contents again |

A normal user can't set a file's change time, so an edit shows even if it restores everything else. These checks do **not** notice:

- corruption on the disk itself (bit rot), where no file is written
- a change by root, or by writing to the disk directly, that keeps or restores the change time

A builder can't reach the store or the record of these checks. On Linux it sees only its own inputs, mounted read-only. On macOS it gets copies of them, and its profile allows no access to the store.

For `--offline`, jdix also keeps the signed metadata (narinfo) of these objects, in `runtime/narinfos`. A file there is trusted no more than an answer from a cache: with `--offline`, jdix checks its signature against the keys that are trusted at that moment, and the object against it as above. Metadata that only other keys signed counts as missing. Without `--offline`, jdix always asks the cache. The files have only the fields that jdix needs, and not which cache they came from. The automatic collection removes them with their objects.

If the contents of an object are wrong, jdix says so, removes it and downloads it again before it builds anything. Offline, it stops with an error instead.

## Build sandboxing

### Linux (Bubblewrap)

Every local build runs under `/usr/bin/bwrap` with:

- `--unshare-all --unshare-user --uid 1000 --gid 100 --hostname localhost`
- `--die-with-parent --new-session --cap-drop ALL`
- Cleared environment (`env_clear`) and closed ambient file descriptors (`fdguard`)
- Only declared inputs mounted read-only at `/nix/store/<path>`, plus a private writable build directory and `/dev` + `/proc`
- Kernel settings in `/proc` mounted read-only where the user of `jdix` could change them, as root can. A build doesn't start if that fails
- The same modes for `/`, `/nix`, `/nix/store`, `/build`, `/tmp`, `/etc` and `/dev/shm`, and the same umask (022), as in Nix's sandbox, since a build can copy them into its output (Bubblewrap before 0.5.0 can only set some of the modes)
- The errors that Nix's sandbox gives for `chmod` with a setuid or setgid bit and for extended attributes, where the kernel can filter system calls. This is for outputs equal to Nix's and protects nothing: no output keeps such a bit on a file either way

### Fixed outputs with network access

jdix downloads most fixed outputs itself. For a fetcher it does not know, it runs the derivation's own builder in the same sandbox, with network access, as Nix does. Such a builder can contact any host on the internet or the local network, and send what it can read: its declared inputs, which can include the project's files.

- jdix lists these builds with `(with network access)` before they start, and refuses them with `--offline` or `--no-build`.
- `jdix env`, `jdix nix print-dev-env` that nobody typed on a terminal, and every command in an `.envrc` start them only for a [trusted](#one-answer-for-each-project) project, so entering a directory starts none for any other. Otherwise the command fails, and names the derivations and the `jdix trust` command. Typing `jdix env` on a terminal trusts the project as always, and CI trusts it for that run. With [strict trust](#strict-trust) neither counts, nor does an earlier yes to the project: `jdix trust` itself runs the builders, and `jdix env` then uses the result. A flake that is no local project can't be trusted. Run `jdix dev` with it first, and `jdix env` then uses the result.
- None of this applies to an environment that jdix has captured before, to outputs that a binary cache has, or to builds without network access. `jdix build`, `jdix x -- CMD` and other commands that somebody asks for start these builders without a yes, `jdix build` and `jdix x -- CMD` also for an ignored project.
- The output must match the pinned hash and may not refer to any store path.
- Of the host's environment, every such builder gets the proxy variables that are set (`http_proxy`, `https_proxy`, `ftp_proxy`, `all_proxy` and `no_proxy`, in lower or upper case), so that it doesn't go around your proxy. If the derivation sets one itself, it keeps that value, unless it lists the variable in `impureEnvVars`. `GOPROXY` is passed on only if it is listed there, and nothing else is. The builder could send away what they contain, so jdix refuses the build before anything starts if one has a user name or password, or if a URL in it has a path other than `/`, a query or a fragment, which can be a token. This includes proxies whose path is no secret, such as `https://host/goproxy/`. The Go modules that jdix [gets itself](#go-modules) are not affected.
- A proxy on this machine, such as `http://127.0.0.1:3128`, `localhost` or any other address of it, can't be reached from the builder. jdix refuses the build and names the variable. For an address or `localhost` that is before anything is downloaded for the builder. Any other host name is looked up right before the first build. If that fails, the build goes on.
- A builder that may have Go does not start if your Go settings keep any module private, see [Go modules](#go-modules).
- On Linux the builder gets its own network namespace, connected by `pasta`, and can't reach any address that this machine has when the build starts, whatever the socket. An address that is added during the build is not covered. Multicast and broadcast stay inside that namespace too. On macOS the profile allows only TCP over IPv4, and to no address that this machine has at that moment. IPv6 and UDP are closed. jdix sets `JAVA_TOOL_OPTIONS` and `DOTNET_SYSTEM_NET_DISABLEIPV6` so that Java and .NET use IPv4. Containers and virtual machines on this machine have addresses of their own and count as the local network.
- `pasta` runs outside the sandbox, so jdix only takes it from a binary cache if its contents match a hash in jdix's source, whatever key signed it. Otherwise it uses the host's `/usr/bin/pasta`.
- These builders need the sandbox. jdix refuses a plan that has one and turns the sandbox off.
- On macOS, a builder with pnpm among its inputs shares the lock files of the user's pnpm in `/tmp`. It can hold these locks while it runs, but not remove or replace them.

### macOS (Seatbelt)

Every local build runs under `/usr/bin/sandbox-exec` with:

- Default-deny profile blocking network access (except for the fixed outputs above), IPC, Mach services (except narrowly scoped derivations requesting `configd`), host files, and process-table sysctls (`kern.proc`)
- Signals allowed only to processes in the same sandbox, not to your other processes, the launcher or another build (a build can still find out whether a process ID is in use)
- All filesystem paths supplied strictly as `-D` parameters rather than interpolated into profile text
- `/usr/bin/env` trampoline to pass derivation variables safely across SIP
- Outputs moved into a write-protected `.done` staging directory immediately upon exit before auditing and publication

::: info Known macOS single-user boundary
Because macOS builds run as your user UID without a daemon, a malicious builder process that deliberately detaches from its process group and closes inherited descriptors cannot be distinguished from your own processes by the kernel. Moving outputs to `.done` protects output integrity; treat untrusted local builds with the same caution you would apply to `cargo build` or `npm install`.
:::

## Signed binary caches & catalog

- **Binary caches:** Every `.narinfo` is checked against pinned Ed25519 public keys, and both compressed transfer hashes and uncompressed NAR hashes are verified while streaming.
- **Hosted catalog (`nix.jdx.dev`):** Clients pin the publisher's Ed25519 key and a monotonic rollback floor (`sequence` + snapshot digest). Every level of the bucketed tree (`snapshot → root → bucket → shard`) is bounded in size and hash-verified before parsing. Signing happens only from green `main` in an isolated GitHub Actions environment.
- **FileVault `/nix/store` on macOS:** On FileVault-enabled Macs, setup refuses unencrypted volumes, generates a 256-bit passphrase stored in `/Library/Keychains/System.keychain` scoped to `diskutil` and `security`, and installs a `root:wheel` (`0644`) boot unlock LaunchDaemon whose permissions and targets are audited by `jdix store status`.
