# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Releases after 1.13.0 are in the [changelog of all crates](https://github.com/jdx/jdix/blob/main/CHANGELOG.md).

## [1.6.0](https://github.com/jdx/jdix/compare/jdix-ui-v1.5.0...jdix-ui-v1.6.0) - 2026-12-25

### Fixed

- *(nix-build)* don't wait for a macOS store directory that is gone ([#1072](https://github.com/jdx/jdix/pull/1072))

## [1.4.0](https://github.com/jdx/jdix/compare/jdix-ui-v1.3.0...jdix-ui-v1.4.0) - 2026-12-24

### Added

- *(cli)* add jdix check and jdix build --all ([#965](https://github.com/jdx/jdix/pull/965))
- *(cli)* run a trusted project without a question about its hook ([#981](https://github.com/jdx/jdix/pull/981))
- *(nix-build)* build independent derivations concurrently ([#906](https://github.com/jdx/jdix/pull/906))

## [1.0.0](https://github.com/jdx/jdix/compare/jdix-ui-v0.0.4...jdix-ui-v1.0.0) - 2026-12-20

### Added

- *(jdix)* port jdx.dev CLI features, completions, effects, schema, self-update, and MCP ([#691](https://github.com/jdx/jdix/pull/691))

## [0.0.4](https://github.com/jdx/jdix/compare/jdix-ui-v0.0.0...jdix-ui-v0.0.4) - 2026-12-20

### Added

- show progress for fetches, substitution, builds, evaluation and store work ([#571](https://github.com/jdx/jdix/pull/571))
- *(ui)* share prompts and progress across the CLIs with demand and clx ([#551](https://github.com/jdx/jdix/pull/551))
