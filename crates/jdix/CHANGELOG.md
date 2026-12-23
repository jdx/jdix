# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.3.0](https://github.com/jdx/jdix/compare/jdix-v1.2.0...jdix-v1.3.0) - 2026-12-23

### Fixed

- *(nix-build)* refuse local inputs that a downloaded flake names ([#901](https://github.com/jdx/jdix/pull/901))

## [1.2.0](https://github.com/jdx/jdix/compare/jdix-v1.1.0...jdix-v1.2.0) - 2026-12-23

### Added

- *(nix)* substitute locked nixpkgs store paths from a binary cache ([#766](https://github.com/jdx/jdix/pull/766))

### Fixed

- *(deps)* update gix to 0.91 to pick up the .git protection fix ([#718](https://github.com/jdx/jdix/pull/718))

## [1.1.0](https://github.com/jdx/jdix/compare/jdix-v1.0.0...jdix-v1.1.0) - 2026-12-20

### Added

- *(gc)* add opportunistic automatic garbage collection ([#705](https://github.com/jdx/jdix/pull/705))

## [1.0.0](https://github.com/jdx/jdix/compare/jdix-v0.0.4...jdix-v1.0.0) - 2026-12-20

### Added

- *(jdix)* port jdx.dev CLI features, completions, effects, schema, self-update, and MCP ([#691](https://github.com/jdx/jdix/pull/691))
- *(flake)* support remote flake installables and built-in nixpkgs alias ([#663](https://github.com/jdx/jdix/pull/663))
- *(flake)* build locally on offline cache miss when sources are cached ([#671](https://github.com/jdx/jdix/pull/671))
- *(flake,cli)* add explicit store forget-receipt command ([#569](https://github.com/jdx/jdix/pull/569)) ([#657](https://github.com/jdx/jdix/pull/657))
- *(eval,flake,cli)* honor --impure (builtins.getEnv) in evaluating flake commands ([#659](https://github.com/jdx/jdix/pull/659))
- *(cli)* adopt usage-config settings and jdix config subcommands ([#634](https://github.com/jdx/jdix/pull/634))
- *(flake)* scope access-tokens to exact matching hosts ([#630](https://github.com/jdx/jdix/pull/630))
- *(nix-eval)* evaluate locked generic git and git+file inputs ([#629](https://github.com/jdx/jdix/pull/629))
- *(nix-eval)* resolve relative paths and imports lazily in eval --file ([#624](https://github.com/jdx/jdix/pull/624))
- *(jdix,nix-build,flake)* pass --cores / cores to builders as NIX_BUILD_CORES ([#618](https://github.com/jdx/jdix/pull/618))
- *(nix-build)* supply fetched flake input trees during closure planning ([#581](https://github.com/jdx/jdix/pull/581))

### Fixed

- *(deps)* update base64, sha1, and sha2 ([#678](https://github.com/jdx/jdix/pull/678))

## [0.0.4](https://github.com/jdx/jdix/compare/jdix-v0.0.0...jdix-v0.0.4) - 2026-12-20

### Added

- show progress for fetches, substitution, builds, evaluation and store work ([#571](https://github.com/jdx/jdix/pull/571))
- *(ui)* share prompts and progress across the CLIs with demand and clx ([#551](https://github.com/jdx/jdix/pull/551))
- *(jdix)* native CLI and Nix 2.36 shim over a shared flake layer ([#523](https://github.com/jdx/jdix/pull/523))
