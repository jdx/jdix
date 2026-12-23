# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.3.0](https://github.com/jdx/jdix/compare/jdix-flake-v1.2.0...jdix-flake-v1.3.0) - 2026-12-23

### Fixed

- *(nix-build)* refuse local inputs that a downloaded flake names ([#901](https://github.com/jdx/jdix/pull/901))

## [1.2.0](https://github.com/jdx/jdix/compare/jdix-flake-v1.1.0...jdix-flake-v1.2.0) - 2026-12-23

### Added

- *(nix-build)* realize fetchPnpmDeps natively ([#755](https://github.com/jdx/jdix/pull/755))
- *(nix)* apply inputs.self options only to Git trees ([#806](https://github.com/jdx/jdix/pull/806))
- *(nix)* substitute locked nixpkgs store paths from a binary cache ([#766](https://github.com/jdx/jdix/pull/766))
- *(store)* opportunistic automatic GC for unreferenced jdix-store objects ([#710](https://github.com/jdx/jdix/pull/710))

### Fixed

- *(http)* retry temporary download errors ([#868](https://github.com/jdx/jdix/pull/868))
- *(nix-build)* follow a redirected git repository for the POSTs ([#795](https://github.com/jdx/jdix/pull/795))
- *(store)* accept lowercase hex NarHash in narinfo files ([#735](https://github.com/jdx/jdix/pull/735))
- *(deps)* update gix to 0.91 to pick up the .git protection fix ([#718](https://github.com/jdx/jdix/pull/718))

## [1.1.0](https://github.com/jdx/jdix/compare/jdix-flake-v1.0.0...jdix-flake-v1.1.0) - 2026-12-20

### Added

- *(gc)* add opportunistic automatic garbage collection ([#705](https://github.com/jdx/jdix/pull/705))

## [1.0.0](https://github.com/jdx/jdix/compare/jdix-flake-v0.0.4...jdix-flake-v1.0.0) - 2026-12-20

### Added

- *(jdix)* port jdx.dev CLI features, completions, effects, schema, self-update, and MCP ([#691](https://github.com/jdx/jdix/pull/691))
- *(flake)* support remote flake installables and built-in nixpkgs alias ([#663](https://github.com/jdx/jdix/pull/663))
- *(flake)* build locally on offline cache miss when sources are cached ([#671](https://github.com/jdx/jdix/pull/671))
- *(flake,cli)* add explicit store forget-receipt command ([#569](https://github.com/jdx/jdix/pull/569)) ([#657](https://github.com/jdx/jdix/pull/657))
- *(eval,flake,cli)* honor --impure (builtins.getEnv) in evaluating flake commands ([#659](https://github.com/jdx/jdix/pull/659))
- *(flake)* scope access-tokens to exact matching hosts ([#630](https://github.com/jdx/jdix/pull/630))
- *(jdix,nix-build,flake)* pass --cores / cores to builders as NIX_BUILD_CORES ([#618](https://github.com/jdx/jdix/pull/618))
- *(nix-build)* supply fetched flake input trees during closure planning ([#581](https://github.com/jdx/jdix/pull/581))
- *(nix-build)* realize nixpkgs fetchgit fixed outputs natively ([#585](https://github.com/jdx/jdix/pull/585))
- *(nix-build)* support development shells with structured attributes ([#582](https://github.com/jdx/jdix/pull/582))

### Fixed

- *(deps)* update base64, sha1, and sha2 ([#678](https://github.com/jdx/jdix/pull/678))
- *(flake)* skip sandbox check for fixed-output roots with no builds ([#658](https://github.com/jdx/jdix/pull/658))

### Other

- *(nix-build,flake)* wire concurrent narinfo resolution into plan and devenv callers ([#638](https://github.com/jdx/jdix/pull/638))
- *(nix-build,flake)* wire concurrent narinfo resolution into substitution callers ([#636](https://github.com/jdx/jdix/pull/636))

## [0.0.4](https://github.com/jdx/jdix/compare/mise-pkg-flake-v0.0.0...mise-pkg-flake-v0.0.4) - 2026-12-20

### Added

- show progress for fetches, substitution, builds, evaluation and store work ([#571](https://github.com/jdx/jdix/pull/571))
- *(jdix)* native CLI and Nix 2.36 shim over a shared flake layer ([#523](https://github.com/jdx/jdix/pull/523))
