# mise-pkg-nix-build

Build a trusted, native, single-output derivation locally with pre-relocated inputs. Evaluation and execution are separate. Planning never runs a builder.

On Linux, call `BuildPlan::from_runtime(&plan, &store, &staged)` with a `mise_pkg_nix_runtime::DerivationPlan`. Bind each source or derivation output with `StagedInput::from_relocation(edge, original_store_path, &report)`. The caller must authenticate the graph, including the mapping from a derivation and output name to the original store path. Nix's top-level JSON alone cannot establish that mapping. Use a trusted `mise_pkg_relocate::Report` containing only verified dependencies of this build. Keep those private trees immutable and available for the lifetime of the result.

`execute_trusted()` on a runtime plan requires `/usr/bin/bwrap`. It runs the staged builder in new namespaces with no external network, read-only input trees, a writable private build directory, and private proc and dev mounts. No host shell or system Nix is mounted. The current implementation requires a self-contained builder. Missing isolation fails the build. The older `from_json` entry point still requires caller-provided isolation and uses a distinct recipe identity.

Only run code you trust. The caller remains responsible for time and resource limits, supervision, verification and publication. Neither local digest authenticates an upstream artifact. The executor rejects structured attributes, dynamic inputs, fixed-output or content-addressed builds, multiple outputs and custom sandbox policies.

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
