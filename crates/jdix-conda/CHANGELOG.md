# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Releases after 1.13.0 are in the [changelog of all crates](https://github.com/jdx/jdix/blob/main/CHANGELOG.md).

## [0.0.3](https://github.com/jdx/mise-pkg/compare/mise-pkg-conda-v0.0.2...mise-pkg-conda-v0.0.3) - 2026-12-19

### Added

- lock and install whole package groups across providers ([#71](https://github.com/jdx/mise-pkg/pull/71))

### Fixed

- *(conda)* materialize verified sibling symlinks in native packages ([#34](https://github.com/jdx/mise-pkg/pull/34))

### Other

- fuzz untrusted input parsers with proptest and cargo-fuzz ([#73](https://github.com/jdx/mise-pkg/pull/73))
- forbid unsafe code through shared workspace lints ([#69](https://github.com/jdx/mise-pkg/pull/69))
