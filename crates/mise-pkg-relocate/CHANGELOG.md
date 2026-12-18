# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.0.3](https://github.com/jdx/mise-pkg/compare/mise-pkg-relocate-v0.0.2...mise-pkg-relocate-v0.0.3) - 2026-12-18

### Added

- *(relocate)* rewrite Darwin store paths in arm64 static libraries ([#260](https://github.com/jdx/mise-pkg/pull/260))
- *(nix-build)* verify signed substitutions in an existing Linux prefix ([#234](https://github.com/jdx/mise-pkg/pull/234))
- *(nix-build)* resolve flake app programs in verified relocations ([#173](https://github.com/jdx/mise-pkg/pull/173))
- *(nix-build)* build with inputs at their original store paths ([#107](https://github.com/jdx/mise-pkg/pull/107))
- *(relocate)* support universal arm64 and x86_64 Mach-O binaries ([#10](https://github.com/jdx/mise-pkg/pull/10))

### Fixed

- *(nix)* preserve safe directory and library links into verified dependencies ([#75](https://github.com/jdx/mise-pkg/pull/75))
- *(nix)* relocate tabset paths in compiled ncurses terminal descriptions ([#67](https://github.com/jdx/mise-pkg/pull/67))
- *(nix)* resolve library symlinks within verified cache dependencies ([#63](https://github.com/jdx/mise-pkg/pull/63))

### Other

- *(nix-build)* speed up temporary macOS development shell relocation ([#281](https://github.com/jdx/mise-pkg/pull/281))
- *(relocate)* speed up Linux closure relocation by overlapping file syncs ([#213](https://github.com/jdx/mise-pkg/pull/213))
- *(relocate)* batch strict Mach-O signature checks on macOS ([#132](https://github.com/jdx/mise-pkg/pull/132))
- fuzz untrusted input parsers with proptest and cargo-fuzz ([#73](https://github.com/jdx/mise-pkg/pull/73))
- forbid unsafe code through shared workspace lints ([#69](https://github.com/jdx/mise-pkg/pull/69))
