# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.14.0](https://github.com/jdx/jdix/compare/jdix-index-v1.13.0...jdix-index-v1.14.0) - 2026-12-31

### Fixed

- *(index)* fetch a damaged saved index file again ([#1318](https://github.com/jdx/jdix/pull/1318))

## [1.0.0](https://github.com/jdx/jdix/compare/jdix-index-v0.0.4...jdix-index-v1.0.0) - 2026-12-20

### Fixed

- *(deps)* update base64, sha1, and sha2 ([#678](https://github.com/jdx/jdix/pull/678))

## [0.0.4](https://github.com/jdx/jdix/compare/mise-pkg-index-v0.0.3...mise-pkg-index-v0.0.4) - 2026-12-20

### Added

- show progress for fetches, substitution, builds, evaluation and store work ([#571](https://github.com/jdx/jdix/pull/571))
- *(index)* [**breaking**] sign one snapshot over a bucketed, content-addressed index tree ([#460](https://github.com/jdx/jdix/pull/460))

### Fixed

- share one explicitly unlocked file lock across crates ([#540](https://github.com/jdx/jdix/pull/540))

## [0.0.3](https://github.com/jdx/mise-pkg/compare/mise-pkg-index-v0.0.2...mise-pkg-index-v0.0.3) - 2026-12-19

### Added

- *(index)* authenticate a preferred installer record ([#115](https://github.com/jdx/mise-pkg/pull/115))
- *(index)* recheck cached Nix snapshots at install time ([#97](https://github.com/jdx/mise-pkg/pull/97))
- *(index)* refresh a single verified installer shard and persist its checkpoint ([#56](https://github.com/jdx/mise-pkg/pull/56))
- *(index)* share signed feed verification with portable clients ([#51](https://github.com/jdx/mise-pkg/pull/51))
- *(index)* authenticate Nix installer inputs from verified closure metadata ([#8](https://github.com/jdx/mise-pkg/pull/8))

### Fixed

- *(index)* persist signed absences and distinguish unfetched shards offline ([#333](https://github.com/jdx/mise-pkg/pull/333))

### Other

- *(catalog)* pin the error contract hosts use to fall back to native resolution ([#398](https://github.com/jdx/mise-pkg/pull/398))
- *(index)* borrow manifest strings during feed lookups ([#154](https://github.com/jdx/mise-pkg/pull/154))
- fuzz untrusted input parsers with proptest and cargo-fuzz ([#73](https://github.com/jdx/mise-pkg/pull/73))
- forbid unsafe code through shared workspace lints ([#69](https://github.com/jdx/mise-pkg/pull/69))
