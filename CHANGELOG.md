# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.0.2](https://github.com/jdx/mise-pkg/compare/v0.0.1...v0.0.2) - 2026-12-16

### Added

- *(nix)* build trusted runtime plans with relocated inputs on Linux ([#20](https://github.com/jdx/mise-pkg/pull/20))
- *(catalog)* stage and verify signed package catalogs offline ([#17](https://github.com/jdx/mise-pkg/pull/17))
- *(nix-eval)* inspect locked packages with lists and string interpolation ([#19](https://github.com/jdx/mise-pkg/pull/19))
- *(nix)* provision a verified private runtime on Linux ([#22](https://github.com/jdx/mise-pkg/pull/22))
- *(conda)* materialize verified groups in private prefixes ([#18](https://github.com/jdx/mise-pkg/pull/18))
- *(env)* discover native libraries from installed output roots ([#16](https://github.com/jdx/mise-pkg/pull/16))
- *(nix)* install verified closures into private prefixes atomically ([#13](https://github.com/jdx/mise-pkg/pull/13))
- *(nix)* plan locked local flakes with an isolated Nix runtime ([#9](https://github.com/jdx/mise-pkg/pull/9))
- *(store)* verify and install signed Nix binary cache closures ([#11](https://github.com/jdx/mise-pkg/pull/11))
- *(cli)* inspect signed indexes and generate release notes with Communiqué ([#12](https://github.com/jdx/mise-pkg/pull/12))
- *(relocate)* relocate verified Nix closures into private prefixes ([#10](https://github.com/jdx/mise-pkg/pull/10))
- *(nix-eval)* evaluate lazy Nix expressions and select pure flake outputs ([#8](https://github.com/jdx/mise-pkg/pull/8))
- *(conda)* solve and lock package groups offline with Rattler ([#4](https://github.com/jdx/mise-pkg/pull/4))
- *(nix)* execute trusted single-output derivations with staged inputs ([#7](https://github.com/jdx/mise-pkg/pull/7))
- *(env)* scope native dependency discovery to projects and tasks ([#3](https://github.com/jdx/mise-pkg/pull/3))
- *(brew)* plan private Homebrew bottles for package groups ([#5](https://github.com/jdx/mise-pkg/pull/5))
- *(index)* generate and verify immutable package resolution shards ([#2](https://github.com/jdx/mise-pkg/pull/2))
- add native package workspace and provider selection for groups

### Other

- check the full workspace with cargo-deny and report advisory failures ([#28](https://github.com/jdx/mise-pkg/pull/28))
- *(compat)* add isolated Linux probes for staged package trees ([#6](https://github.com/jdx/mise-pkg/pull/6))
