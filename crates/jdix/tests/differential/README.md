# Differential tests against upstream Nix

`run.sh` runs every case in `cases.sh` twice, in two `run-untrusted`
containers over identical `/work` fixtures: once with upstream Nix (an image
built from `nixos/nix:2.36.1` that adds `/work`), once with jdix invoked as
`nix` in the standard run-untrusted image, which has no Nix. It compares
stdout, stderr and exit status. Only jdix's private store paths
(`/root/.jdix/...`) are rewritten before comparing.

The upstream side first builds the `sx` fixture and publishes it to a signed
`file://` cache, which the jdix side trusts. The `np` cases fetch nixpkgs and
cache.nixos.org through run-untrusted's proxy, which both sides honor.

Upstream Nix and nixpkgs are third-party code. Run this suite only as `e2e`
on `elm-e2e`: a rented host off the home network with no credentials, where
`run-untrusted` gives each side a fresh rootless container with an
allowlisted network. The fixtures and the direnv download are
x86_64-linux only, so the scripts refuse other hosts, `dogwood-e2e`
(aarch64) included. Never on cedar, bamboo, a Mac
host or in CI. Bring back only the report. jdx/ci-fleet's README, "Running
third-party code", has the full policy.

```bash
cargo build --release -p jdix
scp target/release/jdix elm-e2e:jdix-diff/bin/jdix
tar -C crates/jdix/tests -cf - differential | ssh elm-e2e 'tar -x -C jdix-diff'
ssh elm-e2e 'cd jdix-diff && differential/run.sh bin/jdix'
```

`direnv.sh <jdix binary>` is the direnv demo: direnv's own `use flake` on the
`np` fixture with jdix linked as `nix`, in the same kind of container, and it
prints the transcript.

A second argument filters cases by a regular expression. `OUT=<dir>` keeps the
results there. Every difference must either be fixed, become a regression test
in `tests/cli.rs`, or be listed in `expected.txt` with the result files that may
differ (`stdout`, `stderr`, `exit`) and its reason. A missing result file is a
difference. `run.sh` exits 1 on any other difference, and 2 if no case ran.

The fixtures are this project's own synthetic flakes. The cases come from
black-box observation of upstream's commands.
