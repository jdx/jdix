# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.3.0](https://github.com/jdx/jdix/compare/jdix-core-v1.2.0...jdix-core-v1.3.0) - 2026-12-23

### Fixed

- *(core)* build on FreeBSD again ([#912](https://github.com/jdx/jdix/pull/912))

## [1.2.0](https://github.com/jdx/jdix/compare/jdix-core-v1.1.0...jdix-core-v1.2.0) - 2026-12-23

### Fixed

- *(nix)* publish sealed store directories on macOS 15 ([#893](https://github.com/jdx/jdix/pull/893))

## [0.0.4](https://github.com/jdx/jdix/compare/mise-pkg-core-v0.0.3...mise-pkg-core-v0.0.4) - 2026-12-20

### Added

- show progress for fetches, substitution, builds, evaluation and store work ([#571](https://github.com/jdx/jdix/pull/571))
- *(core)* tell runtime search paths from injected code ([#513](https://github.com/jdx/jdix/pull/513))
- *(core)* classify environment variables that carry code ([#495](https://github.com/jdx/jdix/pull/495))

### Fixed

- share one explicitly unlocked file lock across crates ([#540](https://github.com/jdx/jdix/pull/540))

## [0.0.3](https://github.com/jdx/mise-pkg/compare/mise-pkg-core-v0.0.2...mise-pkg-core-v0.0.3) - 2026-12-19

### Added

- *(core)* select one provider per package group and replay compatible locks ([#32](https://github.com/jdx/mise-pkg/pull/32))

### Other

- forbid unsafe code through shared workspace lints ([#69](https://github.com/jdx/mise-pkg/pull/69))
