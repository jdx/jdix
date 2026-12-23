Project files as released `jdix` binaries wrote them, in isolated homes with the
project at `/home/u/src/app`. One directory per release.

- `grants.json`: `jdix trust`, then `--allow` for `env`, `go-proxy` and
  `nix-config`.
- `yes-allow-env.json`: a shared yes from this crate, then `jdix trust` and
  `--allow env:X`.
- `yes-revoke-project.json`: a shared yes, then `--revoke project`.
- `yes-revoke-project-trust.json`: the same, then `jdix trust`.
- `no-trust.json`: a shared refusal, then `jdix trust`. The refusal file is not
  here, since the release did not write it.
