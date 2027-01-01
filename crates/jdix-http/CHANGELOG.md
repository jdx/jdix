# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Releases after 1.13.0 are in the [changelog of all crates](https://github.com/jdx/jdix/blob/main/CHANGELOG.md).

## [1.10.0](https://github.com/jdx/jdix/compare/jdix-http-v1.9.0...jdix-http-v1.10.0) - 2026-12-29

### Added

- *(flake)* make jdix-http optional with pluggable HTTP Transport ([#1235](https://github.com/jdx/jdix/pull/1235))

## [1.9.0](https://github.com/jdx/jdix/compare/jdix-http-v1.8.1...jdix-http-v1.9.0) - 2026-12-28

### Fixed

- *(flake)* use a finished build when the binary cache can't be reached ([#1201](https://github.com/jdx/jdix/pull/1201))

## [1.8.1](https://github.com/jdx/jdix/compare/jdix-http-v1.8.0...jdix-http-v1.8.1) - 2026-12-27

### Fixed

- *(shell)* open an earlier version's shell when it can't be made again ([#1188](https://github.com/jdx/jdix/pull/1188))

## [1.8.0](https://github.com/jdx/jdix/compare/jdix-http-v1.7.0...jdix-http-v1.8.0) - 2026-12-27

### Fixed

- keep only the metadata of what is installed ([#1127](https://github.com/jdx/jdix/pull/1127))

## [1.7.0](https://github.com/jdx/jdix/compare/jdix-http-v1.6.0...jdix-http-v1.7.0) - 2026-12-26

### Fixed

- use the source of a fixed output in more cases when a cache fails ([#1122](https://github.com/jdx/jdix/pull/1122))
- take a fixed output that is asked for itself from the binary cache ([#1116](https://github.com/jdx/jdix/pull/1116))

## [1.6.0](https://github.com/jdx/jdix/compare/jdix-http-v1.5.0...jdix-http-v1.6.0) - 2026-12-25

### Fixed

- *(http)* report a refused thread instead of a panic ([#1075](https://github.com/jdx/jdix/pull/1075))

## [1.4.0](https://github.com/jdx/jdix/compare/jdix-http-v1.3.0...jdix-http-v1.4.0) - 2026-12-24

### Added

- *(nix-build)* lock tarballs to the server's immutable link ([#964](https://github.com/jdx/jdix/pull/964))
- *(cli)* allow Go module fetches with go-proxy grants ([#958](https://github.com/jdx/jdix/pull/958))

### Fixed

- *(lock)* read and record pinned tarball and file inputs as Nix does ([#978](https://github.com/jdx/jdix/pull/978))
- hide credentials of URLs in messages ([#944](https://github.com/jdx/jdix/pull/944))

## [1.2.0](https://github.com/jdx/jdix/compare/jdix-http-v1.1.0...jdix-http-v1.2.0) - 2026-12-23

### Fixed

- *(http)* retry temporary download errors ([#868](https://github.com/jdx/jdix/pull/868))
- *(nix-build)* follow a redirected git repository for the POSTs ([#795](https://github.com/jdx/jdix/pull/795))

## [1.0.0](https://github.com/jdx/jdix/compare/jdix-http-v0.0.4...jdix-http-v1.0.0) - 2026-12-20

### Added

- *(flake)* scope access-tokens to exact matching hosts ([#630](https://github.com/jdx/jdix/pull/630))

## [0.0.4](https://github.com/jdx/jdix/compare/mise-pkg-http-v0.0.0...mise-pkg-http-v0.0.4) - 2026-12-20

### Added

- show progress for fetches, substitution, builds, evaluation and store work ([#571](https://github.com/jdx/jdix/pull/571))
- *(jdix)* native CLI and Nix 2.36 shim over a shared flake layer ([#523](https://github.com/jdx/jdix/pull/523))
