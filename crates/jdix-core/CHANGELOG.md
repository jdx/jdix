# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Releases after 1.13.0 are in the [changelog of all crates](https://github.com/jdx/jdix/blob/main/CHANGELOG.md).

## [1.13.0](https://github.com/jdx/jdix/compare/jdix-core-v1.12.0...jdix-core-v1.13.0) - 2026-12-31

### Added

- *(nix)* correct an installed package in place if this version relocates it differently ([#1306](https://github.com/jdx/jdix/pull/1306))

## [1.12.0](https://github.com/jdx/jdix/compare/jdix-core-v1.11.0...jdix-core-v1.12.0) - 2026-12-30

### Added

- *(progress)* report the rest of long build output lines ([#1275](https://github.com/jdx/jdix/pull/1275))

## [1.10.0](https://github.com/jdx/jdix/compare/jdix-core-v1.9.0...jdix-core-v1.10.0) - 2026-12-29

### Fixed

- *(env)* leave out a project's own NIX_STORE until it is trusted ([#1228](https://github.com/jdx/jdix/pull/1228))

## [1.9.0](https://github.com/jdx/jdix/compare/jdix-core-v1.8.1...jdix-core-v1.9.0) - 2026-12-28

### Added

- support asking for failed checks and for missing offline inputs ([#1198](https://github.com/jdx/jdix/pull/1198))

### Fixed

- *(nix-build)* use NixOS's Bubblewrap where /usr/bin/bwrap is missing ([#1212](https://github.com/jdx/jdix/pull/1212))

## [1.8.1](https://github.com/jdx/jdix/compare/jdix-core-v1.8.0...jdix-core-v1.8.1) - 2026-12-27

### Fixed

- *(shell)* open an earlier version's shell when it can't be made again ([#1188](https://github.com/jdx/jdix/pull/1188))

## [1.8.0](https://github.com/jdx/jdix/compare/jdix-core-v1.7.0...jdix-core-v1.8.0) - 2026-12-27

### Fixed

- *(store)* install packages with the links to /usr of buildFHSEnv ([#1186](https://github.com/jdx/jdix/pull/1186))
- *(store)* install packages with BlueZ's links to /etc/bluetooth ([#1181](https://github.com/jdx/jdix/pull/1181))
- *(lock)* lock a Git checkout whose files Git converted ([#1180](https://github.com/jdx/jdix/pull/1180))
- *(flake)* name the file and line when a Git file is damaged ([#1178](https://github.com/jdx/jdix/pull/1178))

## [1.7.0](https://github.com/jdx/jdix/compare/jdix-core-v1.6.0...jdix-core-v1.7.0) - 2026-12-26

### Added

- *(flake)* open development shells on macOS ([#1099](https://github.com/jdx/jdix/pull/1099))

### Fixed

- hide more parameters in flake references and return an error for an unreadable source ([#1113](https://github.com/jdx/jdix/pull/1113))

## [1.6.0](https://github.com/jdx/jdix/compare/jdix-core-v1.5.0...jdix-core-v1.6.0) - 2026-12-25

### Fixed

- *(nix-build)* don't wait for a macOS store directory that is gone ([#1072](https://github.com/jdx/jdix/pull/1072))
- escape control characters in derivation errors and flake output ([#1062](https://github.com/jdx/jdix/pull/1062))
- *(store)* keep a damaged object until its replacement is in place ([#1064](https://github.com/jdx/jdix/pull/1064))
- keep flake.lock key order and name the lock file in errors ([#1047](https://github.com/jdx/jdix/pull/1047))

### Other

- remove store objects through directory handles ([#1076](https://github.com/jdx/jdix/pull/1076))
- *(store)* sync the files of a store object on a few threads where one sync is not enough ([#1067](https://github.com/jdx/jdix/pull/1067))

## [1.5.0](https://github.com/jdx/jdix/compare/jdix-core-v1.4.0...jdix-core-v1.5.0) - 2026-12-25

### Fixed

- *(store)* install packages with systemd's link to /etc/environment ([#1046](https://github.com/jdx/jdix/pull/1046))
- *(store)* install packages on macOS 15 ([#1033](https://github.com/jdx/jdix/pull/1033))

## [1.4.0](https://github.com/jdx/jdix/compare/jdix-core-v1.3.0...jdix-core-v1.4.0) - 2026-12-24

### Added

- *(cli)* let CI allow caches, and never trust past a damaged record ([#984](https://github.com/jdx/jdix/pull/984))
- *(cli)* supply Mesa to nixpkgs programs with --gpu ([#966](https://github.com/jdx/jdix/pull/966))
- *(cli)* run a trusted project without a question about its hook ([#981](https://github.com/jdx/jdix/pull/981))

### Fixed

- *(cli)* leave out shell functions from jdix env ([#973](https://github.com/jdx/jdix/pull/973))
- *(lock)* accept encoded URLs and extra slashes as Nix does ([#990](https://github.com/jdx/jdix/pull/990))
- *(nix-build)* accept the links of printing, resolved and NVIDIA in NixOS ([#996](https://github.com/jdx/jdix/pull/996))
- *(cli)* leave out the variables of CI services in data-only shells ([#974](https://github.com/jdx/jdix/pull/974))
- *(nix-build)* accept the links of NixOS systems in build outputs ([#969](https://github.com/jdx/jdix/pull/969))
- *(cli)* leave out variables that steer jdix, mise, Nix or Go ([#968](https://github.com/jdx/jdix/pull/968))
- *(nix-build)* accept links to /dev/null in build outputs ([#960](https://github.com/jdx/jdix/pull/960))
- hide credentials of URLs in messages ([#944](https://github.com/jdx/jdix/pull/944))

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
