# Real flake comparison

This local-only harness runs the native evaluator on 106 unchanged developer
projects and compares it with official Nix 2.36.0. Each flake uses the commit
recorded in [cohort.tsv](cohort.tsv), with its ecosystem, the flake styles
its lock shows and why it was picked. Rows 01 to 28 are the purposive sample
frozen on 2026-12-17: libraries, language servers, editors and developer
tools across Nix, Rust, Haskell, Go, Zig, C++ and Python. Rows 29 to 106
were frozen on 2026-12-18 from popular GitHub projects with a root
`flake.nix` and `flake.lock`, spread over Rust (crane, naersk,
rust-overlay, fenix), Go (gomod2nix, buildGoModule), Python (uv2nix,
poetry2nix), Node, Haskell (haskell-flake, haskell.nix), Zig, C/C++,
OCaml, Lean, Clojure, Scala, Android and Lua, in flake-parts, flake-utils,
devenv, numtide/devshell, blueprint and plain flakes. No NixOS system
configurations. HEAD is never refreshed. The harness needs the network, official Nix and Bubblewrap, so
CI never runs it. Like the parity probe in jdix-nix-runtime, it builds as
a scratch package and adds no edges to the workspace dependency graph. All
bulk data lives in a data directory outside Git.

## What it measures

For each project and each of `nix build`, `nix run` and `nix develop` with no
attribute, it compares the selection Nix 2.36 makes. That is the default
package, app or dev shell, with the CLI's fallbacks. When a category has no
default, it uses the category's first explicitly declared name.

- **Native**: `LocalFlake::resolve_installable` on a snapshot of the tracked
  files at that commit, with `with_git_revision` (a shallow clone has no
  `revCount`) and `ClosureProfile::Nixpkgs`. Its inputs are
  `FetchedSources` read from a verified NAR cache. A cache miss fails
  instead of downloading.
- **Official**: `nix derivation show --recursive` on
  `git+file:///project?shallow=1#<attribute>`. Every locked input is first
  unpacked from the same verified NARs and added to a private chroot store
  as `source`, so Nix finds each one by its `narHash` without fetching.
  Nix runs with `--offline`, no substituters, builders or registries, and
  `allow-import-from-derivation = false`. For an app, `nix eval` reads
  `program` and its context, and the derivation that context names is shown.

Both run in Bubblewrap with every namespace unshared (no network), a cleared
environment, an empty home on the work directory, and read-only project and
input mounts. A selection **matches** when both pick the same root `.drv`,
both closures have the same set of `.drv` paths, and every derivation's v4
JSON is equal. For apps, the program strings must also be equal. Time and
peak RSS come from GNU `time` inside each sandbox. Nix's figure is the sum
over its calls. The native figure covers the snapshot, input verification and
evaluation.

`run.py --realize` then takes one matching package per project through
`ClosurePlan`, using cache.nixos.org and local builds:

1. **Prime (online)**: fills a local mirror of cache.nixos.org narinfos and
   NARs, plus upstream fixed-output downloads, keyed by request. A 404 is
   recorded as a definite miss. Local builds run in the library's
   Bubblewrap sandbox.
2. **Cold (offline)**: empty private store and build directories. Only the
   mirror is consulted, and any key it lacks fails closed with no request.
3. **Warm (offline)**: a second build of the installed package. The same
   process restores the cold run's build receipt against the same store
   and build directories, which checks every input offline and builds
   nothing, and reuses the cold run's prefix, as a host keeps its install.
   Nothing is relocated again. A shell's warm run restores its inputs the
   same way and runs the command again.

Relocation needs a private prefix shorter than every store path in the
closure, so this step works under `~/.cache/rf` (override with
`REAL_FLAKES_WORK`). Mirror downloads retry transport and server errors.
A download counts only if curl exits successfully.

If the package has a main program (the app's `program`, `meta.mainProgram`
or, when it declares none, a single executable in `bin`), the harness runs
it once with `--version`. A declared program no output has is a smoke
failure, as `nix run` fails on it.
That run uses Bubblewrap with no network, an empty home, a read-only prefix
and a 30-second limit. Each run also records the tool's peak RSS (including
the builders it waited for) and the disk use of its store and prefixes.

`run.py --develop` takes each matching dev shell, stages its inputs from
the same mirror (`LocalFlake::dev_shell_recorded`, no local builds) and runs
`uname -m` in it, as `nix develop --command` would. The shell hook never
runs and no project files are exposed. It writes `develop.json`.

`run.py --develop-local` takes each matching dev shell through
the same online and offline mirror runs with local builds. `before` stages its inputs from the cache alone with
`LocalFlake::dev_shell_recorded`, as `mise flake develop` did. `cold` plans
them with `LocalFlake::plan_dev_shell_recorded`, which builds what the cache
lacks in the sandbox, into empty directories. Trees that evaluation fetched
itself are supplied as sources, for planning and for the restore. It then
runs `/bin/sh -c 'echo dev-shell-ok'` in the shell (stdenv setup, no hook or
project files). Setup runs in the same process as the command, so a passing
check shows that the sandboxed invocation succeeded and printed the marker,
not on its own that setup handed over to the command. `warm` restores the inputs offline from the receipt with
`LocalBuildReceipt::restore_dev_shell` and runs the command again. Results go
to `results/develop-local.json`. On macOS the builds run under Seatbelt and
the command is `sh -c 'echo dev-shell-ok'` from the shell's PATH, in a
relocated copy of its inputs, as `--develop` runs its command there.

## Run it

These runs build and execute the projects' own code, and the sandbox
under test is not the security boundary. Run them only on a disposable
test box with no credentials, off any private network: for this project
the `e2e` accounts on `elm` (x86_64) and `dogwood` (aarch64), or for
macOS a throwaway VM cloned for the run. Never run them on a developer
machine or a host that runs trusted CI. Bring back only results (JSON
and text), and never execute anything a run produced elsewhere. Give each
build of the tool its own data directory: every stage installs its
binary into `bin/` there.

When running the scoreboard behind a default-deny egress allowlist on a
disposable host, include these upstream artifact hosts so online fetchers
and fixed-output derivations do not fail solely on egress blocks (without
weakening container isolation or offline audits):

- `static.rust-lang.org`
- `ziglang.org`
- `pkg.alexrp.com`
- `deps.files.ghostty.org`
- `proxy.golang.org`

Use Linux x86-64 with working Bubblewrap user namespaces, Rust and Cargo,
Git, curl, Python 3, GNU time, `prlimit` and `ps`. The tool builds offline, so
run `cargo fetch --locked` in the repository first. Get the official
`nix-2.36.0-x86_64-linux.tar.xz`. Its digest is checked before anything runs.

```sh
set -e
data=~/.cache/mise-pkg-real-flakes
tool=crates/jdix-nix-build/tests/real-flakes
export MISE_PKG_TEST_NIX_ARCHIVE=~/Downloads/nix-2.36.0-x86_64-linux.tar.xz
bin=$(bash $tool/prepare.sh "$data")             # network: Git + locked inputs
python3 -I $tool/run.py "$data" "$bin"           # compare, about 4 minutes
python3 -I $tool/run.py "$data" "$bin" --fetch   # compare, fetching during evaluation
python3 -I $tool/run.py "$data" "$bin" --ifd     # compare with IFD, into results-ifd/
python3 -I $tool/run.py "$data" "$bin" --realize # build and run packages
python3 -I $tool/run.py "$data" "$bin" --develop # stage dev shells, run a command
python3 -I $tool/run.py "$data" "$bin" --develop-local # also build what the cache lacks
python3 -I $tool/report.py "$data/results"       # Markdown tables
python3 -I $tool/report.py "$data/results-ifd"   # the same for --ifd
```

Files:

- `tool.rs`, `realize.rs`, `develop.rs`, `develop_local.rs` and
  `go_approvals.rs`: the native side, built by `build.sh` as the `real-flakes`
  scratch binary. The entry point is not named `main.rs`, so Cargo does not
  pick it up as an integration test of this crate.
- `run.py`: the driver for both evaluators and for `--realize`.
- `report.py`: renders the tables.
- `prepare.sh`: fetches the projects and inputs.
- `cohort.tsv`: the frozen project list and commits: id, repository,
  commit, ecosystem, flake styles and why it was picked.
- `go-sums.tsv`: reviewed root `go.sum` SHA-256 digests for the frozen Go
  projects and for discovery projects outside `cohort.tsv`. `realize` and
  `develop-local` pass the matching digest to `LocalFlake::reviewed_go_modules`
  to grant `PlanOptions::with_public_go_proxy` (and on Linux use
  `GoVendorPackage` for qualifying direct `goModules` packages), measuring what
  a consenting user gets.
- `go-modules.tsv`: reviewed Go modules that a project in `go-sums.tsv`
  builds without listing them in its root `go.sum`, such as the modules of a
  flake input. Each row extends the approval of its own project and commit
  only. A malformed or duplicate row in either table, or a module row without
  a matching `go-sums.tsv` row, is an error for every project. Merging a row
  is the approval. Write and review rows by hand, and never fill a table from a
  checkout. A project in neither table runs without approval.
- `scoreboard.py`, `selections.tsv`, [SCOREBOARD.md](SCOREBOARD.md) (Linux),
  [SCOREBOARD-darwin.md](SCOREBOARD-darwin.md) (a 20-project
  aarch64-darwin subset) and `regressions.tsv`: the per-selection
  scoreboard; see below.
- `released/`: the same selections with a released `jdix` command; see
  [below](#a-released-command).

`prepare.sh` writes `git/<id>` (a shallow clone of exactly the recorded
commit, checked against it), `git/<id>.tracked` (`git ls-files -s -z --recurse-submodules`),
`git/<id>.meta` (commit and committer time) and `nars/` (every locked
input it could have, verified against its `narHash`). It names each project
that lacks an input. `run.py` does not compare such a project: its rows say
`not-ready` and which input is missing, and why. It installs no Git hooks, sends no
credentials and makes HTTPS requests only. It checks out submodules only for
a flake that sets `inputs.self.submodules = true`. Those come over HTTPS from any
host that the project's `.gitmodules` files name, so run it only where such
requests cannot reach a private service. In such a checkout it turns
off the conversions that `.gitattributes` asks for (`eol`, `ident`, `filter` and
`working-tree-encoding`), because Nix then reads every file as Git stores it.
`run.py --only 05 20` limits a run to some projects. `report.py RESULTS BASELINE` marks the rows whose verdict
changed.

## Scoreboard

`scoreboard.py` extends the comparison from one default selection per kind
to the selections a developer would use, listed in
[selections.tsv](selections.tsv): the default `nix build`, `nix run` and
`nix develop` of each project, then its named dev shells, packages and apps,
each with a smoke command. A package's or app's smoke command is the
arguments for its program (`-` builds only); a shell's is a `bash -c`
script run inside it. `select` drafts the file from the enumerated outputs,
choosing each shell's smoke command from the tools its compared derivation
lists; it was then reviewed by hand. `PROJECT_SMOKE` in `scoreboard.py` has
the commands of programs that do not accept `--version`. The defaults are realized, and the
first named shell or package of a kind with no default; the rest are
compared only. A selection with the same derivation and smoke command as
one already realized (a `nix run` of the default package, say) is not
realized again. It writes
`scoreboard/` in the data directory (`scoreboard-<system>/` for another
system) and renders a `SCOREBOARD.md` there. The committed Linux page comes from
a [released command](#a-released-command) instead. Its stages:

1. **enumerate**: official Nix lists each project's outputs. It may
   substitute from cache.nixos.org for import from derivation, with the
   network, and starts with `max-jobs = 0`. On Linux x86-64, if a category
   imports from a derivation that cache.nixos.org lacks, it falls back to
   `resolve_imports`, which builds prerequisites and imports offline in the
   outer Bubblewrap sandbox (with hash-pinned fixed-output fetches allowed
   network access).
2. **compare**: both evaluators on every selection, as `run.py --ifd`
   does, with one difference on the official side: Nix first evaluates
   with the network, fetching what evaluation locks itself and
   substituting imports from cache.nixos.org, but building nothing. Only
   if an import needs a local build does it evaluate again offline,
   building in the outer sandbox (`imports_built`). So a source the native
   side cannot fetch no longer fails both sides. Inputs the native side
   could not verify while preparing (`fetch/<id>.json`) are left for Nix to
   fetch, and that preparation error is the native row's error. Inputs it
   could not have are listed there as `unavailable`, and matter only to a
   row whose evaluation needs one. A row
   records `.drv` identity (the verdict) and output path identity
   (`outputs_match`).
3. **native**: each matching selection that is realized, with
   `realize` (packages and apps) or `develop-local` (shells), online then
   offline as `run.py --realize` does. `REAL_FLAKES_SMOKE` passes the
   shell's smoke command. A selection compared with import from
   derivation (Linux) is realized the same way (`REAL_FLAKES_IFD`), so it
   is realized from the closure that matched. The offline invocation, a
   cold run into empty directories and a warm run that reuses the same
   directories and prefix, runs under `strace -f`, which records every `connect` and
   `execve`; on Linux the stage refuses to start without `strace`. A
   non-loopback internet connection that was not refused for lack of a
   route counts as network use: the builds' own sandbox has no route, so
   only a process outside it could get further. Any host Nix binary, or a
   `curl`, `wget`, `git` or `ssh` outside a store, counts too.
4. **nix**: each realized selection that official Nix evaluates, with
   Nix's store mounted at `/nix` and `sandbox = false`, as in `--ifd`.
   Nix's own sandbox cannot nest inside Bubblewrap; the outer sandbox has
   no network and provides `/bin/sh` from Nix's busybox, as Nix's sandbox
   would. A **prime** store first substitutes everything cache.nixos.org
   has (network, `max-jobs = 0`), then builds the fixed-output derivations
   that would otherwise be built, which get the network as hash-pinned
   fetches; anything else they need is built before, offline, and if that
   fails the prime stops there, so the fetch step never builds project
   code with the network. The prime store is then copied into a `file://`
   binary cache of zstd-compressed NARs, the compression cache.nixos.org
   serves most paths in. Its paths keep cache.nixos.org's signatures and
   fixed outputs their content address; the few builds those fetchers
   needed are signed with a key made for this prime. Each selection then
   gets an empty **cold** store that substitutes only from that cache,
   untrusted, with `require-sigs` and only cache.nixos.org's key and the
   prime's: Nix decompresses and checks signatures as the native side does
   with its mirror. `nix --nix-cold local-store` substitutes from the
   unpacked prime store instead (`local?root=/prime`, trusted), as runs
   before 2026-12-20 did; each row records which (`cold_from`) and the
   report counts only rows of the mode asked for. Builds run unsandboxed
   in the outer Bubblewrap, so offline phases remount its root read-only
   after every mount and give builds an empty writable `/tmp`: as in
   Nix's sandbox, a build cannot create directories at the root, such as
   its home, `/homeless-shelter`, which Nix refuses to build with once an
   earlier build left it. An untimed setup evaluation with
   the network, no substituters and no builds fills Nix's fetcher cache
   first. The cold run is `nix build` (or `nix develop --command` with the
   smoke script, which runs the shell hook as Nix does), then a **warm**
   repeat in the same store, both without network. A package's program
   (the first output with `bin/<mainProgram>`, else, with none declared,
   a single executable) runs from the store, read-only, in Bubblewrap with
   no network and an empty home; links in it are followed inside that
   store. One `nix` stage runs at a time on a results directory.
5. **check**: each checkout is still the recorded commit with no changed,
   extra or ignored files and the same index, with no Git hooks, and the
   host has no Nix binary: none on `PATH` or in a Nix profile. `/nix` alone is not one, as mise-pkg's opt-in system store lives there; the report notes it. A Git command that fails is
   a check error, not an unchanged checkout. This is one check at the end.
6. **report**: totals, bucket counts, per-project rows and the ranked
   failure buckets in Markdown, plus `selections.tsv` and `buckets.json`
   (every failure with its exact error) beside the results.

Both sides build with the same parallelism, not with their defaults: one
derivation at a time with `NIX_BUILD_CORES=1`. The tool asks the library for
that, and Nix gets `cores = 1` and `max-jobs = 1`. Native cold and warm times add the
selection's evaluation time to the realization runs, which the tool times
after evaluating; Nix's include its evaluation. A shell's times include
its smoke command on both sides, as `nix develop --command` times it;
shell rows realized before the native smoke was timed have no comparable
times and are left out. Medians are `statistics.median` throughout.
The report says how many selections the paired medians cover, of those
realized and listed, gives each side's medians over its own timed
selections too, and lists every phase that timed out, which has no time
and is in no median. Both cold runs substitute compressed, signed NARs:
native from the mirror of cache.nixos.org, Nix from the prime's binary
cache. Cache hits and local
builds come from each side's plan for the cold run (`nix build --dry-run`
for Nix). A phase stops after `SCOREBOARD_PHASE_TIMEOUT` seconds (30
minutes by default), which counts as a timeout, not a verdict.

Each selection stops at its first failure, in this order: setup, the
comparison (native evaluation error, derivation mismatch, or an error from
Nix alone), the native online and offline runs, the smoke command, then the
network audit. A match whose offline replay of the imports fails is an
import replay failure. Official Nix's own realization failures, where the
native side had none, are kept in the failure data and listed apart.
Failures this harness causes on the Nix side (a prime or cache that could
not be prepared, or a known effect of building unsandboxed, such as
`/homeless-shelter` left by an earlier build) are `nix harness` buckets:
they count neither as Nix failing nor among the selections Nix tried. The
bucket is the stage and the normalized first line of the
error (store paths, hashes and numbers replaced), with a few named buckets
for common shapes of one cause. Every derivation mismatch is listed in
[regressions.tsv](regressions.tsv), which `report` checks: a case stays
`open` until it matches, then `fixed` for good, and a fixed case that
mismatches again fails the report. `report --record` merges what it
observed into the file and keeps every case it did not observe, such as
those outside `--only`.

```sh
set -e
data=~/.cache/mise-pkg-real-flakes
tool=crates/jdix-nix-build/tests/real-flakes
export MISE_PKG_TEST_NIX_ARCHIVE=~/Downloads/nix-2.36.0-x86_64-linux.tar.xz
bin=$(bash $tool/prepare.sh "$data")
python3 -I $tool/scoreboard.py "$data" "$bin" enumerate --jobs 8
python3 -I $tool/scoreboard.py "$data" "$bin" compare --jobs 8
python3 -I $tool/scoreboard.py "$data" "$bin" native --redo --jobs 8 &
native_pid=$!
python3 -I $tool/scoreboard.py "$data" "$bin" nix --jobs 8
wait "$native_pid"
python3 -I $tool/scoreboard.py "$data" "$bin" check
python3 -I $tool/scoreboard.py "$data" "$bin" report --record \
  --revision $(git rev-parse --short HEAD)
```

`--only 05 20` limits a stage to some projects. Each realization row
records the identity of the comparison it was realized from (the
selection with its smoke command and the compared derivations). `native`
and `nix` keep the rows recorded for the current comparison and realize
only the rest, so a stopped run resumes; `--redo` realizes everything
again. The report ignores a row whose comparison has since changed. To measure a new mise-pkg
build without running official Nix again, rebuild the tool and run
`compare --recorded-nix`, which evaluates only the native side against the
recorded official rows, then `native --redo`.

The warm offline proof on Linux observes rather than enforces: the native
runs are not wrapped in a namespace of the harness (an unprivileged nested
user namespace is refused on hosts with Ubuntu's
`apparmor_restrict_unprivileged_userns`, and mise-pkg's own Bubblewrap is
already one), so they run under `strace` and fail on any non-loopback
`connect` or any `nix` program executed, and the harness mirror refuses
every fetch offline. Official Nix runs in one Bubblewrap without a
network and with its own sandbox off. For aarch64-darwin, run
`enumerate` and `compare` with `--system aarch64-darwin` on Linux (Nix
evaluates the Darwin outputs there and builds nothing, so compare fetches
as `--fetch` does instead of importing from derivations). Then copy
`cohort.tsv`, `git/` (keeping its symbolic links), `nars/`, `fetch/` and
`scoreboard-aarch64-darwin/` to the Mac, build the tool there with
`build.sh`, and run `compare --recorded-nix`, `native --redo`, `check` and
`report --title
"Real-project scoreboard: aarch64-darwin subset" --output
SCOREBOARD-darwin.md` there with `--system aarch64-darwin` and the same
`--only` ids. Shells use `develop-local` there too, building what the
cache lacks in the Seatbelt sandbox, and there is no Nix side or strace
audit. The Nix
evaluation times in a Darwin report were measured on the Linux host.

### A released command

`released/` measures the `jdix` command of a release instead of the library,
beside official Nix, on the same selections. The Linux page has been made this
way since 1.7.0.

- `run.sh VERSION WORK_DIR [ID...]` downloads the release, checks its digest and
  runs everything. Each project gets one container for Nix (`nix.sh`: the
  stages `enumerate`, `compare` and `nix` above), one for `jdix eval` of every
  selection and one or more for building and running with `jdix`. In a stopped run
  only the unfinished tasks start again. To repeat a task, remove its file in
  `WORK_DIR/done`. A repeated Nix task repeats the project's jdix tasks, too.
- `released.py` measures inside the containers and makes the tables.
- `hosts.txt` lists the hosts that the projects download from. The containers
  reach no others.
- `test_released.py` makes the tables from invented results.

```sh
export MISE_PKG_TEST_NIX_ARCHIVE=~/Downloads/nix-2.36.0-x86_64-linux.tar.xz
tool=crates/jdix-nix-build/tests/real-flakes
bash $tool/released/run.sh 1.7.0 ~/jdix-1.7.0
python3 -I $tool/released/released.py report ~/jdix-1.7.0 --page $tool/SCOREBOARD.md
```

The report replaces the two tables of the page. The text around them is
written by hand, so check it against the new numbers.

The projects are third-party code: run this only where `run-untrusted` gives
each task a fresh container without credentials, as for the
[differential tests](../../../jdix/tests/differential/README.md). A complete run
takes hours and up to 150 GB for each container. `JOBS`, `LARGE_JOBS`, `LIMIT` (seconds for one build)
and `MIN_FREE_GB` change the defaults. `NIX_RESULTS` names the `nix.json` of an
earlier run; successes of the same derivation and smoke command are kept.

Differences from the stages above:

- "Works" for jdix means that the released command builds the selection and its
  smoke command succeeds. A shell's runs in `jdix dev` and an app's in
  `jdix run`, both without a further sandbox. `jdix trust` is not run.
- Both sides build one derivation at a time with 4 cores. `scoreboard.py` takes
  Nix's number from `SCOREBOARD_NIX_CORES`.
- There is no `strace` audit and no time in the report.
- `nix.sh` runs Nix with `sandbox = false` inside Bubblewrap, as described above.
  **Some projects fail that way and work with Nix's own sandbox**, so don't
  count a failure here as one of Nix. For 1.12.0, every selection without a
  success was repeated with plain Nix, as root of a fresh container, with
  `sandbox = true` and `sandbox-fallback = false`. 27 of 48 worked. That step
  isn't part of these scripts yet.
- `REAL_FLAKES_KEEP_PROXY=1` lets the networked steps use the container's HTTP
  proxy.

The container protects the host, not the results: the shells and apps of a
project run beside the files that record its results. The cohort is pinned and
picked by hand, so this is accepted.

The logs and `compare.json` in the work directory hold error messages of both
tools. The report uses only Nix's verdicts.

## Other systems and macOS

`--system aarch64-darwin` selects and evaluates that system's outputs, and
`--results results-aarch64-darwin` keeps its rows apart. Official Nix needs
`/nix` on macOS, which a rootless account cannot create, so the comparison
runs on Linux: Nix evaluates the Darwin attributes there (with
`--option system aarch64-darwin`), building nothing.

On a Mac, copy `cohort.tsv`, `git/` (keeping its symbolic links), `nars/`
and that results directory, then use `--recorded-nix`. It reruns only the
native evaluator, under Seatbelt with no network, and compares it with the
recorded official derivations. `--realize` and `--develop` then run there:
builds use the library's Seatbelt sandbox, and the smoke test uses a
deny-by-default Seatbelt profile with only dyld, the read-only prefix and
an empty home under `/tmp`. macOS needs Python 3.9 or later, curl and Rust,
plus its own `/usr/bin/time`, `/usr/bin/sandbox-exec` and `ps`. The driver
enforces time limits itself. It stops each command's whole process group and
the groups its builders start, which it finds with `ps`.
The runs here used macOS 27.2.1.

```sh
# Linux
python3 -I $tool/run.py "$data" "$bin" --system aarch64-darwin --results results-aarch64-darwin
# macOS, with a private REAL_FLAKES_WORK such as ~/rf
bin=$(bash $tool/build.sh)
python3 -I $tool/run.py "$data" "$bin" --system aarch64-darwin --results results-aarch64-darwin --recorded-nix
python3 -I $tool/run.py "$data" "$bin" --system aarch64-darwin --results results-aarch64-darwin --realize
python3 -I $tool/run.py "$data" "$bin" --system aarch64-darwin --results results-aarch64-darwin --develop
python3 -I $tool/run.py "$data" "$bin" --system aarch64-darwin --results results-aarch64-darwin --develop-local
python3 -I $tool/report.py "$data/results-aarch64-darwin"
```

## Interpreting results

`absent` means Nix has no such output, so the native error is expected. `both
fail` usually means the selection needs something neither side may do here:
fetch a source outside the root lock during evaluation, import from a
derivation, or read the working directory. The official side would fetch or
build these with the network and its default settings.

Some flakes fetch during evaluation sources that the root lock does not
list: `fetchTree` of a GitHub commit or of a tarball or file with a
`narHash`, or `fetchTarball` with a `sha256`. Pure Nix allows these, and
refuses the same calls without a commit or hash. `--fetch` runs the
comparison with the network shared into both sandboxes. The native side
uses `LockedFetches`, which downloads each forced request over HTTPS and
writes the verified NAR and a small record (its hash and `lastModified`)
to `nars/` and `nars/records/`. Official Nix fills its own fetcher cache
in `work/<id>/home`. Later runs without `--fetch` are offline again and
reuse both caches, so a source missing from either fails as before.
With `--fetch`, the evaluated flakes choose HTTPS URLs that both sides
request from this machine's network, as `nix` itself would. A hash check
rejects a wrong response only after the request. Use `--fetch` only on a
network where that is acceptable, with no private HTTPS services
reachable that a flake should not reach. The native side also offers explicit `FetchTree` grants and shallow
Git demands. This harness does not enable them.

## Import from derivation

Without `--ifd`, both sides refuse to read a derivation output during
evaluation. `--ifd` allows it on both sides, as Nix does by default, and
compares the result:

- **Native**: `DerivationImports::realize` through
  `LocalFlake::resolve_with_derivation_imports`. Each demanded output
  comes from the cache.nixos.org mirror (filled online, as in
  `--realize`), and any miss is built in the library's Bubblewrap sandbox
  in fresh private directories under `ifd-state/<id>/own/`. Evaluation
  may also fetch the sources it locks itself, as with `--fetch`, so the
  same network caveat applies (see above). Then the
  same process resolves again with `DerivationImports::replay`, offline
  from the receipts, and reports in `timing.imports` whether that replay
  selected the same closure. A match whose replay fails is reported as
  `replay-error`.
- **Official**: Nix with `allow-import-from-derivation = true` and
  substitution from a `file://` binary cache that `ifd-cache/` rebuilds
  from the signed narinfos and NARs in the mirror. Nix's sandbox still has
  no network. The trees the native side fetched during evaluation are
  added to Nix's store as `source`, like the locked inputs, after Nix
  enumerates the outputs. Nix's own fetcher cache from `--fetch` does not
  carry over, since each `--ifd` run starts with a fresh home. So an
  enumeration that needs a source outside the root lock, or forces an
  import on a cold mirror, reports the row as an enumeration error, never
  a verdict. Only the second case recovers by running again with the warm
  mirror. One invocation at a time compares a project with `--ifd`.

Unprivileged user namespaces cannot nest inside Bubblewrap on hosts that
restrict them with AppArmor, as Ubuntu does. So in this mode the native tool
runs outside the outer sandbox, while its builds still run in the
library's own sandbox. Nix uses the private store mounted at `/nix` with
`sandbox = false`, so its builds run directly in the outer, network-less
sandbox.

These Nix builds can write whatever that sandbox mounts writable, so in
this mode each project's state lives in `ifd-state/<id>/`, which starts
afresh on every run and is never mounted itself. Its `work/`, `nix/` (the
private store and its database), `seed/` and `trace/` are each mounted on
their own, so a build cannot redirect one. `trace/` is the project's own
`build-trace-v2` inside `ifd-cache/`, the only part of the shared cache
that is writable. The rest is mounted read-only, since its NARs are hard
links into the mirror. `own/` holds the runner's seeding markers and logs
and the native side's directories, and is never mounted. Before reusing a
seeded path, the harness verifies it with `nix-store --verify-path` and
checks that the database's narHash still matches the one its marker
expects. If not, the state starts afresh. A tree that cannot be seeded makes
the row a setup error, and so does a seeded path that a build changed
during the comparison, which the harness checks after enumerating the
outputs and after each kind's official side. Narinfo misses are not cached, since the mirror can
fill between kinds. `--ifd` writes `results-ifd/` unless `--results` names
another directory, so `--realize`, which evaluates without import from
derivation, never selects its rows. It runs on Linux only and refuses
`--fetch`, so an unsandboxed build never shares the host network, and
`--realize`, `--develop` and `--recorded-nix`. Its rows are marked `ifd`,
and `--realize`, `--develop` and `--recorded-nix` never select one,
whatever `--results` says. Their logs and graphs go in `<id>-ifd/`.
Each invocation merges its rows into the results file as it stands when
it finishes, keeping a row from a comparison that started later, and a
`--recorded-nix` row replaces only the row it reran.

The results from 2026-12-18 are in the pull request that added this harness.

## nixpkgs sweep

`nixpkgs.py` measures how much of nixpkgs itself the native evaluator
handles. It reuses this harness's sandboxes, private Nix store and native
`eval` subcommand. Both sides evaluate `legacyPackages.<system>.<attr>` of a
wrapper flake whose only input is nixpkgs at `REV` in `nixpkgs.py`
(nixpkgs-unstable of 2026-12-15, as cohort project 26 locks it). That is
the selection `nix build nixpkgs#<attr>` makes. Each attribute runs in its
own process on each side. Nix runs `nix eval --apply` for `drvPath`,
`outPath` and `outputName`. An attribute **matches** when the native root
`.drv`, the selected output's name and its path all equal Nix's. The root
`.drv` path covers every input-addressed derivation below it. For a
fixed-output input it covers only the declared hash and output path, not
the fetcher's recipe. For a mismatch the driver also records `nix derivation show --recursive` and
compares it with the native closure, as `run.py` does.

The fixed sample (`sample.tsv`, written by `sample`) has 4,800 attributes:

- **top**: `nixpkgs-top.txt`, the 1,000 most installed Homebrew formulae
  (install-on-request, 365 days, fetched 2026-12-18) whose name is also a
  top-level nixpkgs attribute, in rank order. It stands in for the
  command-line tools people use. `top BREW_JSON` regenerates it from
  `https://formulae.brew.sh/api/analytics/install-on-request/365d.json`.
- **random**: 3,000 other top-level attributes and **python**: 500 of
  `python3Packages`, both drawn with a fixed seed.
- **darwin**: the first 300 top names for `aarch64-darwin`, which Nix
  evaluates on Linux as in `--system aarch64-darwin` above.

`sample --wide` writes `sample-wide.tsv` instead: every top-level attribute
for `x86_64-linux`, 3,000 random ones for `aarch64-darwin` and up to 200
from each package set in `NESTED` (about 35,000 rows).

```sh
python3 -I $tool/nixpkgs.py "$data" "$bin" prepare      # wrapper flake, nixpkgs NAR
python3 -I $tool/nixpkgs.py "$data" "$bin" sample       # or: sample --wide
python3 -I $tool/nixpkgs.py "$data" "$bin" run --jobs 32 --results baseline
python3 -I $tool/nixpkgs.py "$data" "$bin" run --sample sample-wide.tsv --results wide
python3 -I $tool/nixpkgs.py "$data" "$bin" report --results wide --baseline baseline
```

`prepare` needs the network once, to download nixpkgs unless its NAR is
already in `nars/`. It fails if the NAR is not there afterwards. Everything after it is offline. Rows are appended to
`nixpkgs/<results>/rows.jsonl` as attributes finish, so an interrupted run
resumes. A results directory belongs to the binary and sample that started
it and to one run at a time: `run` refuses another binary or sample, so
after a rebuild pass a new `--results` name and compare with `--baseline`.
It evaluates a copy of the binary staged in the results directory, so a
rebuild during a run does not mix binaries.
On resume, rows from an older verdict rule and mismatches without a
closure diff are evaluated again. Only failures keep their logs, under
`nixpkgs/<results>/<system>/<attr>/`. With 32 jobs on a 32-core machine the
fixed sample takes about five minutes and the wide one one to two hours.

The report counts verdicts per set. **Native coverage** is matches over the
attributes Nix evaluates. It then groups native-only failures, attributes
where only Nix fails, and pairs of different error messages by a
normalized first error line. It lists every mismatch, and the matches
whose native time or peak RSS is far above Nix's. Nix's figures come from
a shared private store, after `sample` has evaluated nothing: the first
run writes its `.drv` files and is slower than later ones.

A "both fail" row usually means nixpkgs refuses the package (unfree,
broken, insecure, another platform, a removed alias) or the attribute is not
a derivation. Nix reports the latter from the `--apply` probe as a missing
`drvPath`, so those messages differ by construction.

## Warm activation

`activate` measures the activation cache (`jdix_nix_build::activation`).
It takes the arguments of `eval` without `<out.json>` and with an
activation directory right after `<nars>`: `activate <nars> <dir> <system>
<kind> <name> <project> <tracked> <rev> <lastModified>`. It looks up the
selection in `<dir>`. On a miss, or when a hit's saved result is damaged,
it snapshots, verifies the inputs offline from `<nars>`, evaluates with a
read trace and without import from derivation and stores the result. It
prints whether it hit, which source reads the evaluation made and the time
of each step. On a hit, `check_us` covers comparing the traced files with
the checkout and `decode_us` reading the saved derivation graph. Start
with an empty `<dir>` and run it twice to compare a warm evaluation with a
cache hit, then touch or edit tracked files to see what invalidates the
entry. The second run hits only if the first printed `"stored": "Ok(Ok(()))"`;
a skip such as `Ok(Err(Fetches))` leaves `<dir>` without an entry.
