# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Releases after 1.13.0 are in the [changelog of all crates](https://github.com/jdx/jdix/blob/main/CHANGELOG.md).

## [1.0.0](https://github.com/jdx/jdix/compare/jdix-brew-v0.0.4...jdix-brew-v1.0.0) - 2026-12-20

### Fixed

- *(deps)* update base64, sha1, and sha2 ([#678](https://github.com/jdx/jdix/pull/678))

## [0.0.4](https://github.com/jdx/jdix/compare/mise-pkg-brew-v0.0.3...mise-pkg-brew-v0.0.4) - 2026-12-20

### Fixed

- share one explicitly unlocked file lock across crates ([#540](https://github.com/jdx/jdix/pull/540))

## [0.0.3](https://github.com/jdx/mise-pkg/compare/mise-pkg-brew-v0.0.2...mise-pkg-brew-v0.0.3) - 2026-12-19

### Added

- *(brew)* lock and install independent development libraries together ([#153](https://github.com/jdx/mise-pkg/pull/153))
- *(brew)* [**breaking**] lock and install Apple silicon bottles on macOS ([#113](https://github.com/jdx/mise-pkg/pull/113))
- lock and install whole package groups across providers ([#71](https://github.com/jdx/mise-pkg/pull/71))
- *(brew)* verify locked Linux library installs offline with local receipts ([#62](https://github.com/jdx/mise-pkg/pull/62))
- *(brew)* lock and verify Linux bottle groups before downloading archives ([#55](https://github.com/jdx/mise-pkg/pull/55))
- *(brew)* install a verified Linux library and its dependency together ([#35](https://github.com/jdx/mise-pkg/pull/35))
- *(brew)* install verified Linux library bottles in a private prefix ([#3](https://github.com/jdx/mise-pkg/pull/3))

### Other

- forbid unsafe code through shared workspace lints ([#69](https://github.com/jdx/mise-pkg/pull/69))
