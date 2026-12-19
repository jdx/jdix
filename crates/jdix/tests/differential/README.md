# Differential tests against upstream Nix

`run.sh` runs every case in `cases.sh` twice, in two containers over identical
`/work` fixtures: once with upstream Nix (`nixos/nix:2.36.1`), once with jdix
invoked as `nix` in a plain Ubuntu image with no Nix. It compares stdout, stderr
and exit status. Only jdix's private store paths (`/root/.jdix/...`) are
rewritten before comparing.

The upstream side first builds the `sx` fixture and publishes it to a signed
`file://` cache, which the jdix side trusts. The `np` cases fetch nixpkgs and
cache.nixos.org.

Upstream Nix and nixpkgs are third-party code. Run this suite only on `elm-e2e`
(x86_64) or `dogwood-e2e` (aarch64): rented hosts off the home network with no
credentials. Never on cedar, bamboo, a Mac host or in CI. Bring back only the
report. jdx/ci-fleet's README, "Running third-party code", has the full policy.

```bash
cargo build --release -p mise-pkg-nix-cli
crates/mise-pkg-nix-cli/tests/differential/run.sh target/release/jdix
```

A second argument filters cases by a regular expression. `OUT=<dir>` keeps the
results there. Every difference must either be fixed, become a regression test
in `tests/cli.rs`, or be listed in `expected.txt` with its reason; `run.sh` exits
1 on any other difference.

The fixtures are this project's own synthetic flakes. The cases come from
black-box observation of upstream's commands.
