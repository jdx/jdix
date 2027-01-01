# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Releases after 1.13.0 are in the [changelog of all crates](https://github.com/jdx/jdix/blob/main/CHANGELOG.md).

## [1.11.0](https://github.com/jdx/jdix/compare/jdix-trust-v1.10.0...jdix-trust-v1.11.0) - 2026-12-29

### Other

- *(trust)* don't wait for the disk in the exhaustive tests ([#1244](https://github.com/jdx/jdix/pull/1244))

## [1.8.0](https://github.com/jdx/jdix/compare/jdix-trust-v1.7.0...jdix-trust-v1.8.0) - 2026-12-27

### Fixed

- *(trust)* check the directory behind a link, too ([#1137](https://github.com/jdx/jdix/pull/1137))
- *(trust)* accept links to missing files inside the project ([#1133](https://github.com/jdx/jdix/pull/1133))

## [1.6.0](https://github.com/jdx/jdix/compare/jdix-trust-v1.5.0...jdix-trust-v1.6.0) - 2026-12-25

### Fixed

- keep flake.lock key order and name the lock file in errors ([#1047](https://github.com/jdx/jdix/pull/1047))

## [1.4.0](https://github.com/jdx/jdix/compare/jdix-trust-v1.3.0...jdix-trust-v1.4.0) - 2026-12-24

### Added

- *(cli)* let CI allow caches, and never trust past a damaged record ([#984](https://github.com/jdx/jdix/pull/984))
- *(cli)* run a trusted project without a question about its hook ([#981](https://github.com/jdx/jdix/pull/981))
- *(cli)* add strict-trust and name the owner of another account's project ([#976](https://github.com/jdx/jdix/pull/976))
- *(cli)* record trusted, revoked and declined with jdix trust ([#975](https://github.com/jdx/jdix/pull/975))
- *(jdix-trust)* record one shared answer per project ([#971](https://github.com/jdx/jdix/pull/971))
- *(cli)* allow Go module fetches with go-proxy grants ([#958](https://github.com/jdx/jdix/pull/958))

### Fixed

- *(trust)* look again before a reader finds no answer ([#1008](https://github.com/jdx/jdix/pull/1008))
- *(cli)* leave out shell functions from jdix env ([#973](https://github.com/jdx/jdix/pull/973))

## [1.0.0](https://github.com/jdx/jdix/compare/jdix-trust-v0.0.4...jdix-trust-v1.0.0) - 2026-12-20

### Added

- *(jdix-trust)* support Windows trust store ([#661](https://github.com/jdx/jdix/pull/661))

### Fixed

- *(deps)* update base64, sha1, and sha2 ([#678](https://github.com/jdx/jdix/pull/678))

## [0.0.4](https://github.com/jdx/jdix/compare/mise-pkg-trust-v0.0.0...mise-pkg-trust-v0.0.4) - 2026-12-20

### Added

- *(jdix)* native CLI and Nix 2.36 shim over a shared flake layer ([#523](https://github.com/jdx/jdix/pull/523))
