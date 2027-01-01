# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Releases after 1.13.0 are in the [changelog of all crates](https://github.com/jdx/jdix/blob/main/CHANGELOG.md).

## [1.12.0](https://github.com/jdx/jdix/compare/jdix-nix-runtime-v1.11.0...jdix-nix-runtime-v1.12.0) - 2026-12-30

### Other

- *(deps)* update lzma-rust2 to 0.27 ([#1281](https://github.com/jdx/jdix/pull/1281))

## [1.11.0](https://github.com/jdx/jdix/compare/jdix-nix-runtime-v1.10.0...jdix-nix-runtime-v1.11.0) - 2026-12-29

### Other

- *(nix-runtime)* depend on jdix-core only on Linux ([#1243](https://github.com/jdx/jdix/pull/1243))

## [1.9.0](https://github.com/jdx/jdix/compare/jdix-nix-runtime-v1.8.1...jdix-nix-runtime-v1.9.0) - 2026-12-28

### Fixed

- *(nix-build)* use NixOS's Bubblewrap where /usr/bin/bwrap is missing ([#1212](https://github.com/jdx/jdix/pull/1212))

## [1.7.0](https://github.com/jdx/jdix/compare/jdix-nix-runtime-v1.6.0...jdix-nix-runtime-v1.7.0) - 2026-12-26

### Fixed

- *(nix-runtime)* limit what macOS evaluations can learn about other processes ([#1117](https://github.com/jdx/jdix/pull/1117))

## [1.5.0](https://github.com/jdx/jdix/compare/jdix-nix-runtime-v1.4.0...jdix-nix-runtime-v1.5.0) - 2026-12-25

### Fixed

- *(nix-runtime)* start Bubblewrap with only the descriptors it needs ([#1022](https://github.com/jdx/jdix/pull/1022))

## [1.0.0](https://github.com/jdx/jdix/compare/jdix-nix-runtime-v0.0.4...jdix-nix-runtime-v1.0.0) - 2026-12-20

### Fixed

- *(deps)* update base64, sha1, and sha2 ([#678](https://github.com/jdx/jdix/pull/678))

## [0.0.3](https://github.com/jdx/mise-pkg/compare/mise-pkg-nix-runtime-v0.0.2...mise-pkg-nix-runtime-v0.0.3) - 2026-12-19

### Added

- *(store)* read verified input NARs on demand from reopenable caches ([#387](https://github.com/jdx/mise-pkg/pull/387))
- *(nix-build)* substitute or build a flake closure into a private prefix ([#122](https://github.com/jdx/mise-pkg/pull/122))
- *(nix-eval)* import flake inputs from the verified archive root ([#117](https://github.com/jdx/mise-pkg/pull/117))

### Fixed

- *(nix-eval)* match Nix archive parents and copied flake roots ([#166](https://github.com/jdx/mise-pkg/pull/166))
- *(nix-eval)* fit larger nixpkgs closures in the parser token budget ([#136](https://github.com/jdx/mise-pkg/pull/136))

### Other

- *(nix-runtime)* add a large evaluation benchmark against official Nix ([#361](https://github.com/jdx/mise-pkg/pull/361))
- *(nix-runtime)* compare flake development shells with offline Nix ([#147](https://github.com/jdx/mise-pkg/pull/147))
- *(nix-runtime)* compare a selectable nixpkgs matrix with official Nix ([#126](https://github.com/jdx/mise-pkg/pull/126))
- *(nix-runtime)* compare native and official flake evaluation on pinned nixpkgs ([#108](https://github.com/jdx/mise-pkg/pull/108))
- forbid unsafe code through shared workspace lints ([#69](https://github.com/jdx/mise-pkg/pull/69))
- *(nix)* compare 32 package composition cases with isolated Nix ([#21](https://github.com/jdx/mise-pkg/pull/21))
- *(nix)* compare native evaluation with isolated official Nix ([#11](https://github.com/jdx/mise-pkg/pull/11))

## 0.0.2 - 2026-12-16

### Added

- *(nix)* provision a verified private runtime on Linux ([c73d2a7](https://github.com/jdx/mise-pkg/commit/c73d2a7663769c68f4ae6213e3546786b09c7a0e))
