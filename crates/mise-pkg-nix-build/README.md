# mise-pkg-nix-build

Build trusted native derivations locally with one output per derivation. Evaluation and execution are separate. Planning never runs a builder.

There are two build modes:

- **Store paths** (`StorePlan::from_runtime` and `BuildGraph`). Bubblewrap mounts verified, unrelocated objects read-only at their original `/nix/store/<hash>-<name>` paths, like Nix's sandbox. Builders keep the real store paths in shebangs, rpaths and wrappers. The output is relocated afterwards, like a cached object.
- **Pre-relocated inputs** (`BuildPlan`). Inputs are relocated before the build and mounted at their private paths. The builder must be self-contained, and the output may not contain any `/nix/store/` reference. The native locked-flake builds and `BuildPlan::from_runtime` use this mode.

Only run code you trust. The caller remains responsible for time and resource limits, supervision, verification and publication. Neither local digest authenticates an upstream artifact. Both modes reject structured attributes (`__structuredAttrs`), dynamic inputs, fixed-output or content-addressed builds, multiple outputs, reference constraints such as `allowedReferences`, and custom sandbox policies. Store-path builds are Linux only. There is no macOS sandbox and no seccomp filter yet.

## Build with original store paths on Linux

Describe the inputs with `StoreInputs`:

- `objects`: every verified object a build may need, as `LocalObject { store_path, nar_hash, path, references }`. Use the objects installed by `mise_pkg_store::Client::install`, with the NAR hash and references from their signed metadata. `path` is the unrelocated object root. For a file object in mise-pkg-store, that is `<store>/<hash>-<name>/file`. Supply the complete reference closure of everything you bind. Extra objects are ignored, and their private trees are only checked when a build mounts them.
- `bindings`: the original store path of each direct input edge. The derivation does not contain this mapping, so the caller must authenticate it.
- `sandbox_paths`: extra read-only mounts outside the store, like Nix's `sandbox-paths`. A source is resolved as the builder would see it, following store links only inside the mounted closure. Stdenv builds need `/bin/sh`, for example `"/bin/sh" => "/nix/store/<hash>-busybox/bin/busybox"`. The object's closure is mounted as well. Paths under `/nix`, `/build`, `/proc`, `/dev` and `/etc` are reserved.

```rust
use mise_pkg_nix_build::{BuildCache, BuildGraph, StoreInputs, StorePlan};

let inputs = StoreInputs { objects, bindings, sandbox_paths };
let output = StorePlan::from_runtime(&plan, &builds, &inputs)?.execute_trusted()?;
// Or a local graph, dependencies first:
let output = BuildGraph::from_json(&json, root, &builds, &inputs)?
    .execute_trusted(&mut BuildCache::default())?;
let report = output.relocate(&prefix, &prefix)?;
```

`builds` is an existing canonical private directory. Each build reserves `<builds>/<recipe ID>` and never reuses or deletes an existing one. The recipe ID covers the derivation, its bindings, the sandbox paths and the NAR hash of every mounted object. It does not depend on private locations.

The builder runs in new namespaces with no network. It sees:

- the closure of its direct inputs and sandbox paths, read-only at `/nix/store/<hash>-<name>`;
- a writable `/nix/store`, backed by the build directory, in which it creates its output at the original path;
- `/build` as its writable working directory;
- private `/proc` and `/dev`, `/etc/passwd`, `/etc/group` and `/etc/hosts` with a `nixbld` user (uid 1000, gid 100), and the host name `localhost`;
- `HOME=/homeless-shelter`, `PATH=/path-not-set`, `NIX_STORE=/nix/store`, `NIX_BUILD_CORES=1`, `NIX_LOG_FD=2`, `TERM=xterm-256color`, the derivation's variables (including `out` at its `/nix/store` path), and `NIX_BUILD_TOP`, `TMPDIR`, `TEMPDIR`, `TMP`, `TEMP` and `PWD` set to `/build`.

No host directories, host shell or system Nix are mounted. After a successful build the executor removes `/build`, checks that the builder wrote nothing else into `/nix/store`, and moves the output to `<builds>/<recipe ID>/<hash>-<name>`. Like Nix, it makes regular files read-only, executable exactly when the owner could execute them (modes 0444 and 0555). It then serializes the output as a NAR and scans it for the hash parts of the mounted closure and the output itself, as Nix does. These are the output's references. A complete `/nix/store/<hash>-<name>` reference must name a mounted object or the output exactly. Any other reference, a special file, a non-canonical file mode or a link outside the output and its closure fails the build. Links may point into the closure absolutely, or relatively with exactly enough `..` components to reach the store, as relocation accepts. The returned `StoreOutput` holds the output as a `LocalObject` with its NAR hash and references, and its runtime closure: the output first, then every object reachable from its references.

`StoreOutput::relocate(output, prefix)` passes that runtime closure to `mise_pkg_relocate::relocate_trees`, with the same rules as cached installs. The first object in the report is the build output. Inputs that the output does not reference, such as the builder script, are not copied.

### Local graphs

`BuildGraph::from_json` takes a trusted v4 JSON document containing the root and exactly the derivations to build locally. Use the bare `.drv` key for the root. Bind each external output and source once. Planning checks each derivation's literal store references. For a node with local inputs, references that those outputs could supply are checked once they are built. `graph.order()` lists each local derivation once, dependencies first. A node mounts the closure of its direct inputs. For a local dependency, that closure follows the references found in its output. A change on one branch leaves independent siblings reusable.

Keep the build directory exclusively held throughout execution and retain all dependencies while using the result. Share the in-memory `BuildCache` between builds in that directory. The executor audits each cached output again, including its NAR hash, before reuse. A receipt also records the private trees that were mounted. Mounting another copy of an object with the same NAR hash, such as a raw tree instead of the mise-pkg-store layout, makes the directory occupied rather than reusing an output built against the other copy. A failed build stops the graph and preserves successful dependencies for retry. A directory without a matching in-memory receipt remains occupied, including after a restart. These receipts have no upstream signing or substitution authority.

### Run the sandbox tests

To run the synthetic tests, point `MISE_PKG_TEST_STATIC_SH` at a trusted, statically linked BusyBox, such as `/usr/bin/busybox` on Debian and Ubuntu. The tests copy it into a disposable private directory and run it only inside Bubblewrap. The four-node graph checks scheduling and reuse. The store-path test builds a derivation whose builder script starts with a `#!/nix/store/...-busybox/bin/sh` shebang and records another input's store path. It checks the sandbox environment, the detected references and the relocated result, and that a reference outside the closure fails.

```sh
MISE_PKG_TEST_STATIC_SH=/usr/bin/busybox cargo test --offline --locked -p mise-pkg-nix-build --lib isolated_diamond -- --ignored
MISE_PKG_TEST_STATIC_SH=/usr/bin/busybox cargo test --offline --locked -p mise-pkg-nix-build --test store -- --ignored
```

Keep `TMPDIR` short. Relocation uses fixed-width paths, so the prefix must be shorter than the store paths it replaces.

## Build with pre-relocated inputs on Linux

On Linux, call `BuildPlan::from_runtime(&plan, &store, &staged)` with a `mise_pkg_nix_runtime::DerivationPlan`. Bind each source or derivation output with `StagedInput::from_relocation(edge, original_store_path, &report)`. The caller must authenticate the graph, including the mapping from a derivation and output name to the original store path. Nix's top-level JSON alone cannot establish that mapping. Use a trusted `mise_pkg_relocate::Report` containing only verified dependencies of this build. Keep those private trees immutable and available for the lifetime of the result.

`execute_trusted()` on a runtime plan requires `/usr/bin/bwrap`. It runs the staged builder in new namespaces with no external network, read-only input trees, a writable private build directory, and private proc and dev mounts. No host shell or system Nix is mounted. This mode requires a self-contained builder. Missing isolation fails the build. The older `from_json` entry point still requires caller-provided isolation and uses a distinct recipe identity.

## Check the sandbox

Every isolated build first runs the host's `true` in a Bubblewrap sandbox with the isolation every build uses (namespaces, `/dev`, `/proc` and a read-only root), plus read-only `/usr`, `/bin`, `/lib` and `/lib64`, and remembers a success for the rest of the process. This happens before the build directory is reserved. If that run fails, a second run requests only the isolation every build uses. Only a Bubblewrap setup failure in that second run refuses the build, so a host that blocks just the system directory binds can still build. If the check fails, the build returns `BuildError::Sandbox` with Bubblewrap's own message and a hint for the likely cause: user namespaces disabled by a sysctl, Docker, another container runtime, or AppArmor's restriction on unprivileged user namespaces. Hints come from marker files and sysctls, not from the control that actually denied the setup, so every hint recommends the binary cache first. The Docker hint names the options that relax its profiles only as a trade-off. A builder that fails is still reported as `BuildError::Failed`.

Call `check_sandbox()` ahead of time to skip builds on a host that can't run them. An error means no build can run here, so go straight to a binary cache. It returns `SandboxCheck::Verified` when the probe ran inside the sandbox. It returns `SandboxCheck::Unverified` when the check was inconclusive: it found no Bubblewrap setup failure but never saw the probe run. That happens when the host has no `/usr/bin/true` or `/bin/true`, it couldn't execute with only the system directories mounted, those binds were refused, the probe was killed, or it couldn't be started because of a temporary resource limit (for example, running out of file descriptors or memory). Any other failure to launch Bubblewrap, such as a missing, non-executable or corrupt binary, is an error. An unverified result is not evidence that the sandbox works.

Both success results describe the host, not a particular build. The check never mounts a build's staged inputs or private build directory, so a build can still fail with `BuildError::Failed` if the host denies one of those binds. Treat a failed build as a possible reason to use the cache too:

```rust
use mise_pkg_nix_build::check_sandbox;

if let Err(error) = check_sandbox() {
    eprintln!("{error}");
    // Install a cached output instead of building it.
} else {
    // Build, and fall back to the cache if the build fails.
}
```

Docker's default seccomp and AppArmor profiles, along with its masked `/proc` paths, block the sandbox. If you accept weaker isolation between the container and its host, and user namespaces aren't disabled on the host, a container needs all three of these options:

```sh
docker run --security-opt seccomp=unconfined --security-opt apparmor=unconfined --security-opt systempaths=unconfined …
```

`--privileged` also works. Each option weakens the container's isolation from its host. To check a host by hand (an unverified check fails this test):

```sh
cargo test -p mise-pkg-nix-build --lib host_sandbox -- --ignored --nocapture
```

## Check the sandbox

Every isolated build first runs the host's `true` in a Bubblewrap sandbox with the isolation every build uses (namespaces, `/dev`, `/proc` and a read-only root), plus read-only `/usr`, `/bin`, `/lib` and `/lib64`, and remembers a success for the rest of the process. This happens before the build directory is reserved. If that run fails, a second run requests only the isolation every build uses. Only a Bubblewrap setup failure in that second run refuses the build, so a host that blocks just the system directory binds can still build. If the check fails, the build returns `BuildError::Sandbox` with Bubblewrap's own message and a hint for the likely cause: user namespaces disabled by a sysctl, Docker, another container runtime, or AppArmor's restriction on unprivileged user namespaces. Hints come from marker files and sysctls, not from the control that actually denied the setup, so every hint recommends the binary cache first. The Docker hint names the options that relax its profiles only as a trade-off. A builder that fails is still reported as `BuildError::Failed`.

Call `check_sandbox()` ahead of time to skip builds on a host that can't run them. An error means no build can run here, so go straight to a binary cache. It returns `SandboxCheck::Verified` when the probe ran inside the sandbox. It returns `SandboxCheck::Unverified` when the check was inconclusive: it found no Bubblewrap setup failure but never saw the probe run. That happens when the host has no `/usr/bin/true` or `/bin/true`, it couldn't execute with only the system directories mounted, those binds were refused, the probe was killed, or it couldn't be started because of a temporary resource limit (for example, running out of file descriptors or memory). Any other failure to launch Bubblewrap, such as a missing, non-executable or corrupt binary, is an error. An unverified result is not evidence that the sandbox works.

Both success results describe the host, not a particular build. The check never mounts a build's staged inputs or private build directory, so a build can still fail with `BuildError::Failed` if the host denies one of those binds. Treat a failed build as a possible reason to use the cache too:

```rust
use mise_pkg_nix_build::check_sandbox;

if let Err(error) = check_sandbox() {
    eprintln!("{error}");
    // Install a cached output instead of building it.
} else {
    // Build, and fall back to the cache if the build fails.
}
```

Docker's default seccomp and AppArmor profiles, along with its masked `/proc` paths, block the sandbox. If you accept weaker isolation between the container and its host, and user namespaces aren't disabled on the host, a container needs all three of these options:

```sh
docker run --security-opt seccomp=unconfined --security-opt apparmor=unconfined --security-opt systempaths=unconfined …
```

`--privileged` also works. Each option weakens the container's isolation from its host. To check a host by hand (an unverified check fails this test):

```sh
cargo test -p mise-pkg-nix-build --lib host_sandbox -- --ignored --nocapture
```

## Inspect external flake sources offline

`FlakeSources::verify` takes the exact v7 lock text, its independently trusted SHA-256 digest and a `BTreeMap<String, &[u8]>` of uncompressed NARs keyed by non-root **node label**. A `follows` alias uses the same node. Different labels require separate entries even if both borrow the same bytes.

```rust
use mise_pkg_nix_build::FlakeSources;

let sources = FlakeSources::verify(lock, lock_sha256, &archives)?;
let graph = sources.graph();
let helpers = graph.nodes[&graph.root].inputs.get("helpers")
    .and_then(|label| sources.source(label))
    .ok_or("missing helpers input")?;
let module = helpers.file("module.nix")?;
```

Each full archive must match its node's `narHash`, including files outside the selected `dir`. Reads stay inside that directory and reject symlinks. `flake_nix()` returns the selected UTF-8 entrypoint for flakes and `None` for source-only inputs. Limit downloads separately. The graph accepts at most 64 MiB of NARs, 100,000 entries and 8 MiB of indexed paths in total.

### Check declarations before evaluation

Call `sources.check_declarations(&root, root_sha256)?` to authenticate the separate root bundle and check every flake's declarations against the original lock edges, including unused children and exact follows paths. Obtain `root_sha256` independently using `LockedFlakeBundle::digest` on trusted sources. This step parses the entrypoints without evaluating outputs or resolving imports.

The root and all selected directories together must fit 128 files and 1 MiB of UTF-8 text. Paths use the evaluator's relative path syntax and a 512-byte limit. Checks reject symlinks in the selected trees. Unlike Nix, a selected `dir` bounds the entire input view, even if a parent file has the same archive pin. The executable `BuildPlan` constructors for locked flakes still require self-contained sources.

### Plan a package from verified inputs

```rust
let plan = sources.plan_package(&root, root_sha256, "x86_64-linux", "default")?;
```

An input declared with `flake = false` supplies files without evaluating its `flake.nix`. For example, `builtins.readFile (inputs.data.outPath + "/version")` reads the exact text and `import (inputs.data + "/module.nix")` evaluates a module inside that verified tree. Append a single canonical suffix starting with `/`. The path cannot be passed to a builder or converted to plain text. Other source metadata is unavailable.

Planning includes the declaration check. No separate call is needed. If the root and library each provide a `name.nix`, a function imported from the library reads its own file even when called by the root. A missing file cannot fall back to the root or the host.

The returned `mise_pkg_nix_eval::PackagePlan` contains untrusted name, system, builder and argument values. It authorizes no execution. The planner makes no network requests and runs no builders.

## Build a self-contained locked flake on Linux

`BuildPlan::from_locked_flake` evaluates one package with the native evaluator. It reads the supplied strings in memory and never invokes Nix. The v7 lock must contain just the empty root. Pin both files independently because the lock does not authenticate the root source. The supported package has `name`, the host `system`, an approved `builder` and an optional `args` list. Each outer item becomes one argument. Strings, integers, booleans, null and nested lists are supported. For example, `[ 42 true false null [ "a" "b" ] ]` becomes `["42", "1", "", "", "a b"]`. Additional derivation attributes, external flake inputs and literal `/nix/store/` references in arguments are unsupported.

Supply the original executable path and a trusted SHA-256 digest of the relocated executable. Use `StagedInput::from_relocation(Input::Source(store_name), original_store_path, &report)` with the bare object name, its full original store path and its verified closure. Only this source object and its closure are mounted as inputs. The caller authenticates that mapping and keeps the private store exclusively held and immutable throughout the build.

```rust
use mise_pkg_nix_build::{BuildPlan, LockedFlake, StagedBuilder};

let flake = LockedFlake { source, source_sha256, lock, lock_sha256, package: "default" };
let builder = StagedBuilder { executable, executable_sha256, input: &staged };
let plan = BuildPlan::from_locked_flake(&flake, &store, &builder)?;
let output = plan.execute_trusted()?;
```

Planning checks the file pins, selects the package, and checks the builder's path and digest. Only the explicit execution call starts the builder. It rechecks the executable and requires Bubblewrap. The builder receives `outputs=out` and `out` points to the final private output path. The private recipe ID includes both file pins, the package selection and evaluated attributes, the builder digest, staging receipt and store location.

### Include local imports

For a flake that uses `import ./package.nix`, supply a `BTreeMap<String, String>` containing both `flake.nix` and `package.nix`. Imports resolve inside that virtual tree. The evaluator never searches the host filesystem. The builder receives the same approved staged inputs as above. The source map is never mounted.

```rust
use mise_pkg_nix_build::{BuildPlan, LockedFlakeBundle};

let bundle = LockedFlakeBundle {
    sources: &files,
    sources_sha256: trusted_bundle_pin,
    lock,
    lock_sha256,
    package: "default",
};
let plan = BuildPlan::from_locked_flake_bundle(&bundle, &store, &builder)?;
let output = plan.execute_trusted()?;
```

Produce `trusted_bundle_pin` with `LockedFlakeBundle::digest(&files)` when the complete source tree is trusted. Authenticate that pin and the SHA-256 of the separate lock before accepting files from another source. Every file contributes to the recipe identity, even if evaluation skips it. Supply at most 128 files with canonical relative names up to 512 bytes each, 1 MiB of source text in total and a separate lock of at most 16 KiB.

To reproduce the digest, hash the bytes `mise-pkg-nix-source-bundle-v1` followed by a zero byte and the file count. In ascending path order, append each path and then its exact contents, prefixing each field with its UTF-8 byte length. Encode the count and all lengths as unsigned 64-bit big-endian integers. Use SHA-256 throughout.

The offline tests use a trusted static shell supplied via `MISE_PKG_TEST_STATIC_SH`. The two-file test builds `42`, rejects an edited import under the original pin, then builds `43` after explicitly pinning the changed fixture.

```sh
cargo test --offline --locked -p mise-pkg-nix-build --test native -- --include-ignored
```

## Reproduce the offline integration test

The ignored x86_64 Linux test evaluates a local flake, checks its pinned derivation and output, verifies cached dependencies, relocates them and builds a JSON result. It checks that staged Bash invokes staged jq, that 40 + 2 gives 42, and that the output embeds the actual private paths.

Prepare the following inputs outside the checkout. Set `TMPDIR` to a short, private directory so the test's temporary store fits the fixed-width relocation aliases. The test uses the cache client in offline file mode.

- Set `MISE_PKG_TEST_NIX` and `MISE_PKG_TEST_NIX_STORE` to the absolute Nix executable and unpacked store from a verified official x86_64 Linux distribution. The test was exercised with 2.35.2.
- Copy `tests/fixtures/answer` to a disposable directory. Expand a verified nixpkgs snapshot at commit `dd3cfcafd3168dacca0c76edcb40f60247041ade` as its `nixpkgs/` subdirectory. Set `MISE_PKG_TEST_FLAKE` to the directory containing the copied flake. Keep it free of secrets.
- Set `MISE_PKG_TEST_CACHE` to a local mirror of the two roots pinned in `tests/official.rs` and their references. Preserve cache.nixos.org's `<hash>.narinfo` and `nar/...` layout. The client verifies the original signatures and archive digests before relocation.

```sh
(
  export TMPDIR
  TMPDIR=$(mktemp -d /tmp/p.XXXXXX) || exit 1
  trap 'rmdir "$TMPDIR"' EXIT
  TEST_SECRET=sentinel cargo test --offline --locked -p mise-pkg-nix-build --test official -- --ignored --nocapture
)
```
