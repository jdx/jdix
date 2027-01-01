# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.14.0](https://github.com/jdx/jdix/compare/v1.13.0...v1.14.0) - 2027-01-01

### Added

- Allow 6 GiB of flake inputs in files and keep disk space free ([#1314](https://github.com/jdx/jdix/pull/1314))
- Install programs that wrap-buddy patched ([#1315](https://github.com/jdx/jdix/pull/1315))

### Fixed

- Fetch a damaged saved index file again ([#1318](https://github.com/jdx/jdix/pull/1318))
- Accept a null outputHashAlgo ([#1319](https://github.com/jdx/jdix/pull/1319))

## [1.13.0](https://github.com/jdx/jdix/compare/v1.12.0...v1.13.0) - 2026-12-31

### Added

- *(nix)* correct an installed package in place if this version relocates it differently ([#1306](https://github.com/jdx/jdix/pull/1306))
- *(nixpkgs)* report a null attribute as a package that nixpkgs doesn't have ([#1305](https://github.com/jdx/jdix/pull/1305))

## [1.12.0](https://github.com/jdx/jdix/compare/v1.11.0...v1.12.0) - 2026-12-30

### Added

- *(nixpkgs)* offer the output that a tool's attribute names ([#1272](https://github.com/jdx/jdix/pull/1272))

### Fixed

- *(nix)* install packages with renamed ConTeXt and Fontconfig caches ([#1276](https://github.com/jdx/jdix/pull/1276))

### Other

- *(deps)* update usage to v8 ([#1291](https://github.com/jdx/jdix/pull/1291))
- *(deps)* update jiff to 1 ([#1280](https://github.com/jdx/jdix/pull/1280))
- *(deps)* update cargo dependencies ([#1279](https://github.com/jdx/jdix/pull/1279))
- *(deps)* update lzma-rust2 to 0.27 ([#1281](https://github.com/jdx/jdix/pull/1281))

## [1.11.0](https://github.com/jdx/jdix/compare/v1.10.0...v1.11.0) - 2026-12-29

### Added

- *(nix-build)* end builds on macOS when jdix is interrupted ([#1258](https://github.com/jdx/jdix/pull/1258))
- *(cli)* suggest a similar name for a missing attribute ([#1262](https://github.com/jdx/jdix/pull/1262))
- *(nixpkgs)* let callers allow unfree packages by name ([#1254](https://github.com/jdx/jdix/pull/1254))
- *(nixpkgs)* offer the man pages of a tool that are in an output of their own ([#1252](https://github.com/jdx/jdix/pull/1252))
- *(nixpkgs)* report a tool's named output that is not the installed one ([#1250](https://github.com/jdx/jdix/pull/1250))

### Fixed

- *(nix)* install Racket through the library again ([#1268](https://github.com/jdx/jdix/pull/1268))
- *(run)* end the helper process when the program has ended ([#1251](https://github.com/jdx/jdix/pull/1251))

## [1.10.0](https://github.com/jdx/jdix/compare/v1.9.0...v1.10.0) - 2026-12-29

### Added

- polish library APIs and docs for mise integration ([#1237](https://github.com/jdx/jdix/pull/1237))
- *(deps)* feature-gate brew, conda, and nix-runtime for slimmer embedding ([#1236](https://github.com/jdx/jdix/pull/1236))

## [1.9.0](https://github.com/jdx/jdix/compare/v1.8.1...v1.9.0) - 2026-12-28

### Added

- *(build)* support builtin:fetchurl and builtin:unpack-channel ([#1207](https://github.com/jdx/jdix/pull/1207))

### Fixed

- *(nix-build)* use NixOS's Bubblewrap where /usr/bin/bwrap is missing ([#1212](https://github.com/jdx/jdix/pull/1212))
- *(nixpkgs)* install tools without a version attribute, name packages without a program ([#1196](https://github.com/jdx/jdix/pull/1196))

### Other

- *(deps)* update cargo-jdx dependencies ([#1199](https://github.com/jdx/jdix/pull/1199))
- teach flake workflows with a tested Hello project and command chooser ([#1195](https://github.com/jdx/jdix/pull/1195))
- organize the jdix site around common developer tasks ([#1193](https://github.com/jdx/jdix/pull/1193))

## [1.8.1](https://github.com/jdx/jdix/compare/v1.8.0...v1.8.1) - 2026-12-27

### Fixed

- *(relocate)* rewrite store paths in R's databases ([#1189](https://github.com/jdx/jdix/pull/1189))

## [1.8.0](https://github.com/jdx/jdix/compare/v1.7.0...v1.8.0) - 2026-12-27

### Fixed

- *(store)* install packages with the links to /usr of buildFHSEnv ([#1186](https://github.com/jdx/jdix/pull/1186))
- *(nixpkgs)* don't fail an install because a guessed main program is missing ([#1182](https://github.com/jdx/jdix/pull/1182))
- *(flake)* call a checkout clean when Git converted its files ([#1169](https://github.com/jdx/jdix/pull/1169))

### Other

- say what happens when a project's environment is loaded ([#1131](https://github.com/jdx/jdix/pull/1131))

## [1.7.0](https://github.com/jdx/jdix/compare/v1.6.0...v1.7.0) - 2026-12-26

### Other

- describe flakes in mise as mise 2026.12.18 has them ([#1091](https://github.com/jdx/jdix/pull/1091))

## [1.6.0](https://github.com/jdx/jdix/compare/v1.5.0...v1.6.0) - 2026-12-25

### Added

- build offline after an edit when every object is here ([#1058](https://github.com/jdx/jdix/pull/1058))

### Fixed

- escape control characters in derivation errors and flake output ([#1062](https://github.com/jdx/jdix/pull/1062))

### Other

- *(deps)* update cargo-jdx dependencies ([#1095](https://github.com/jdx/jdix/pull/1095))

## [1.5.0](https://github.com/jdx/jdix/compare/v1.4.0...v1.5.0) - 2026-12-25

### Added

- *(build)* run the builder of fixed outputs that jdix cannot fetch ([#1002](https://github.com/jdx/jdix/pull/1002))

### Fixed

- *(nix-build)* keep network builders on Linux away from this machine ([#1036](https://github.com/jdx/jdix/pull/1036))
- *(nixpkgs)* select common tools such as nodejs, ruby and neovim ([#1037](https://github.com/jdx/jdix/pull/1037))
- *(nix-runtime)* start Bubblewrap with only the descriptors it needs ([#1022](https://github.com/jdx/jdix/pull/1022))
- *(nix-build)* set a build's umask on hosts without /bin/sh ([#1018](https://github.com/jdx/jdix/pull/1018))

### Other

- *(deps)* update cargo-jdx dependencies ([#1041](https://github.com/jdx/jdix/pull/1041))

## [1.4.0](https://github.com/jdx/jdix/compare/v1.3.0...v1.4.0) - 2026-12-24

### Added

- *(jdix-trust)* record one shared answer per project ([#971](https://github.com/jdx/jdix/pull/971))
- *(cli)* allow Go module fetches with go-proxy grants ([#958](https://github.com/jdx/jdix/pull/958))
- *(relocate)* relocate ConTeXt's file databases in TeX Live ([#953](https://github.com/jdx/jdix/pull/953))
- *(flake)* skip evaluation when a local flake is unchanged ([#915](https://github.com/jdx/jdix/pull/915))
- *(nix-build)* evaluate flakes whose unused inputs cannot be fetched ([#803](https://github.com/jdx/jdix/pull/803))

### Fixed

- *(flake)* name the files and lock that Git does not track ([#967](https://github.com/jdx/jdix/pull/967))
- hide credentials of URLs in messages ([#944](https://github.com/jdx/jdix/pull/944))

### Other

- *(jdix)* use mimalloc and optimize release binaries with LTO and PGO ([#925](https://github.com/jdx/jdix/pull/925))

## [1.3.0](https://github.com/jdx/jdix/compare/v1.2.0...v1.3.0) - 2026-12-23

### Other

- check the public API for breaking changes and plan v2 ([#903](https://github.com/jdx/jdix/pull/903))

## [1.2.0](https://github.com/jdx/jdix/compare/v1.1.0...v1.2.0) - 2026-12-23

### Added

- *(nix-build)* realize fetchPnpmDeps natively ([#755](https://github.com/jdx/jdix/pull/755))
- *(relocate)* support PHP phar archives ([#786](https://github.com/jdx/jdix/pull/786))
- *(nix-eval)* read files in the closure of a built output ([#844](https://github.com/jdx/jdix/pull/844))
- *(nix-build)* support exportReferencesGraph ([#821](https://github.com/jdx/jdix/pull/821))
- *(store)* unpack bzip2-compressed source tarballs ([#834](https://github.com/jdx/jdix/pull/834))

### Fixed

- *(nix)* publish sealed store directories on macOS 15 ([#893](https://github.com/jdx/jdix/pull/893))
- *(deps)* update gix to 0.91 to pick up the .git protection fix ([#718](https://github.com/jdx/jdix/pull/718))

### Other

- simplify implementation and licensing wording ([#783](https://github.com/jdx/jdix/pull/783))
- drop pre-1.0 wording and fix install instructions

## [1.0.0](https://github.com/jdx/jdix/compare/v0.0.4...v1.0.0) - 2026-12-20

### Added

- *(jdix)* port jdx.dev CLI features, completions, effects, schema, self-update, and MCP ([#691](https://github.com/jdx/jdix/pull/691))
- *(jdix-trust)* support Windows trust store ([#661](https://github.com/jdx/jdix/pull/661))
- *(cli)* adopt usage-config settings and jdix config subcommands ([#634](https://github.com/jdx/jdix/pull/634))

### Fixed

- *(nix-build)* avoid read_dir order assumption in go_proxy receipt replay test ([#703](https://github.com/jdx/jdix/pull/703))
- *(deps)* update base64, sha1, and sha2 ([#678](https://github.com/jdx/jdix/pull/678))

### Other

- *(workspace)* fill missing crate descriptions and sync crate tables ([#700](https://github.com/jdx/jdix/pull/700))
- *(deps)* update rust crate usage-rs to v7.7.0 ([#639](https://github.com/jdx/jdix/pull/639))

## [0.0.4](https://github.com/jdx/jdix/compare/v0.0.3...v0.0.4) - 2026-12-20

### Added

- show progress for fetches, substitution, builds, evaluation and store work ([#571](https://github.com/jdx/jdix/pull/571))
- *(gc)* record local outputs at import and collect them once unused ([#532](https://github.com/jdx/jdix/pull/532))
- *(nix-build)* build without a sandbox in the system store, on request ([#496](https://github.com/jdx/jdix/pull/496))
- *(store)* copy a claimed output out across file systems ([#541](https://github.com/jdx/jdix/pull/541))
- *(ui)* share prompts and progress across the CLIs with demand and clx ([#551](https://github.com/jdx/jdix/pull/551))
- *(jdix)* native CLI and Nix 2.36 shim over a shared flake layer ([#523](https://github.com/jdx/jdix/pull/523))
- *(store)* claim a store name for a build that writes it in place ([#501](https://github.com/jdx/jdix/pull/501))
- *(nix-build)* capture a dev shell's environment in the sandbox ([#480](https://github.com/jdx/jdix/pull/480))
- *(store)* give the system store its state directory ([#498](https://github.com/jdx/jdix/pull/498))
- *(store)* encrypt the system store volume when FileVault is on ([#489](https://github.com/jdx/jdix/pull/489))
- *(catalog)* [**breaking**] review approved rows as a per-tool content-addressed tree ([#461](https://github.com/jdx/jdix/pull/461))
- *(index)* [**breaking**] sign one snapshot over a bucketed, content-addressed index tree ([#460](https://github.com/jdx/jdix/pull/460))
- *(store)* opt-in system store at /nix/store with no relocation ([#463](https://github.com/jdx/jdix/pull/463))
- *(nix-build)* reuse relocated dev shell inputs on macOS ([#432](https://github.com/jdx/jdix/pull/432))
- *(store)* hard-link unchanged files from opted-in stores into prefixes ([#421](https://github.com/jdx/jdix/pull/421))
- *(env)* give package pkg-config files runtime paths and hide host .pc files ([#406](https://github.com/jdx/jdix/pull/406))
- *(catalog)* make scheduled discovery and native verification sturdier ([#396](https://github.com/jdx/jdix/pull/396))

### Fixed

- share one explicitly unlocked file lock across crates ([#540](https://github.com/jdx/jdix/pull/540))
- *(nix-build)* name the real cause when the Linux sandbox can't start ([#490](https://github.com/jdx/jdix/pull/490))
- follow the repository's rename to jdx/jdix ([#509](https://github.com/jdx/jdix/pull/509))
- *(store)* keep and report objects another user owns ([#425](https://github.com/jdx/jdix/pull/425))

### Other

- [**breaking**] rename the crates from mise-pkg-* to jdix-* ([#554](https://github.com/jdx/jdix/pull/554))
- *(ci)* optimize dev crypto/decompression deps, slow tests, and Buildkite caching ([#518](https://github.com/jdx/jdix/pull/518))
- *(store)* reuse an unchanged verbatim object by its fingerprint ([#491](https://github.com/jdx/jdix/pull/491))
- add VitePress documentation website for jdix.jdx.dev ([#507](https://github.com/jdx/jdix/pull/507))
- replace README for jdix ([#504](https://github.com/jdx/jdix/pull/504))
- run the catalog check in parallel steps and cap the saved build cache ([#410](https://github.com/jdx/jdix/pull/410))

## [0.0.3](https://github.com/jdx/mise-pkg/compare/v0.0.2...v0.0.3) - 2026-12-19

### Added

- *(catalog)* stage new-tool proposals from paired native passes ([#399](https://github.com/jdx/mise-pkg/pull/399))
- *(catalog)* rotate the catalog signing key ([#401](https://github.com/jdx/mise-pkg/pull/401))
- *(relocate)* publish relocated trees read-only ([#381](https://github.com/jdx/mise-pkg/pull/381))
- *(catalog)* add 32 tools on Linux and Apple Silicon and retain previous pins ([#340](https://github.com/jdx/mise-pkg/pull/340))
- *(catalog)* keep discovery moving across approvals and review paired installs ([#342](https://github.com/jdx/mise-pkg/pull/342))
- *(catalog)* verify signed discovery candidates on isolated native workers ([#328](https://github.com/jdx/mise-pkg/pull/328))
- *(catalog)* resume scheduled discovery from verified Actions artifacts ([#311](https://github.com/jdx/mise-pkg/pull/311))
- *(catalog)* pin the current nixpkgs release until discovery finishes ([#291](https://github.com/jdx/mise-pkg/pull/291))
- *(catalog)* resume bounded package discovery batches ([#242](https://github.com/jdx/mise-pkg/pull/242))
- *(nix-build)* fetch approved Go modules from the public proxy ([#259](https://github.com/jdx/mise-pkg/pull/259))
- *(catalog)* locate official releases for pinned nixpkgs revisions ([#229](https://github.com/jdx/mise-pkg/pull/229))
- *(catalog)* acquire missing release update evidence ([#200](https://github.com/jdx/mise-pkg/pull/200))
- *(nix-build)* fetch locked git inputs over smart HTTP ([#196](https://github.com/jdx/mise-pkg/pull/196))
- *(catalog)* plan bounded collection across candidate shards ([#208](https://github.com/jdx/mise-pkg/pull/208))
- *(nix-build)* substitute across explicitly trusted caches ([#193](https://github.com/jdx/mise-pkg/pull/193))
- *(nix)* stream trusted development commands with optional read-only checkout access ([#191](https://github.com/jdx/mise-pkg/pull/191))
- *(catalog)* compare pinned releases for approved tool updates ([#185](https://github.com/jdx/mise-pkg/pull/185))
- *(catalog)* collect bounded candidate metadata ([#161](https://github.com/jdx/mise-pkg/pull/161))
- *(nix)* select split and out-only libraries in one evaluation ([#178](https://github.com/jdx/mise-pkg/pull/178))
- *(catalog)* retain reviewed preferences alongside historical pins ([#171](https://github.com/jdx/mise-pkg/pull/171))
- *(nix)* resolve tools from a pinned nixpkgs snapshot ([#164](https://github.com/jdx/mise-pkg/pull/164))
- *(catalog)* discover new candidates from pinned Nix release captures ([#138](https://github.com/jdx/mise-pkg/pull/138))
- *(nix)* discover native libraries from verified nixpkgs outputs ([#146](https://github.com/jdx/mise-pkg/pull/146))
- *(nix-build)* substitute or build a flake closure into a private prefix ([#122](https://github.com/jdx/mise-pkg/pull/122))
- *(catalog)* store approved Nix rows in R2 and review their digest ([#118](https://github.com/jdx/mise-pkg/pull/118))
- *(brew)* [**breaking**] lock and install Apple silicon bottles on macOS ([#113](https://github.com/jdx/mise-pkg/pull/113))
- *(nix-build)* fetch locked flake inputs through a caller transport ([#106](https://github.com/jdx/mise-pkg/pull/106))
- *(nix)* install evaluated outputs from pinned nixpkgs archives ([#98](https://github.com/jdx/mise-pkg/pull/98))
- *(index)* recheck cached Nix snapshots at install time ([#97](https://github.com/jdx/mise-pkg/pull/97))
- *(nix-eval)* read Cargo metadata and match pinned GitHub inputs ([#80](https://github.com/jdx/mise-pkg/pull/80))
- *(nix-eval)* resolve sibling outputs and verified input hashes ([#79](https://github.com/jdx/mise-pkg/pull/79))
- lock and install whole package groups across providers ([#71](https://github.com/jdx/mise-pkg/pull/71))
- *(catalog)* verify and publish the signed Nix index with usage-rs subcommands ([#52](https://github.com/jdx/mise-pkg/pull/52))
- *(nix)* match retained catalog outputs against exact installer locks ([#53](https://github.com/jdx/mise-pkg/pull/53))
- *(index)* share signed feed verification with portable clients ([#51](https://github.com/jdx/mise-pkg/pull/51))
- *(nix)* verify catalog closures from local metadata ([#43](https://github.com/jdx/mise-pkg/pull/43))
- *(nix)* expose verified catalog selection on all targets ([#41](https://github.com/jdx/mise-pkg/pull/41))
- *(nix)* install exact outputs from verified catalog shards ([#31](https://github.com/jdx/mise-pkg/pull/31))

### Fixed

- *(nix)* allow Unicode names in private relocation prefixes ([#352](https://github.com/jdx/mise-pkg/pull/352))
- *(catalog)* check read-only store publication before verifying Apple candidates ([#334](https://github.com/jdx/mise-pkg/pull/334))
- *(nix-eval)* resolve locked GitHub inputs and evaluate Sapling and Silo recipes ([#331](https://github.com/jdx/mise-pkg/pull/331))
- *(catalog)* verify updates after a package homepage moves ([#237](https://github.com/jdx/mise-pkg/pull/237))
- *(catalog)* keep daily discovery working with larger approvals ([#125](https://github.com/jdx/mise-pkg/pull/125))
- *(nix)* resolve library symlinks within verified cache dependencies ([#63](https://github.com/jdx/mise-pkg/pull/63))

### Other

- *(deps)* update rust crate usage-rs to v7.6.1 ([#371](https://github.com/jdx/mise-pkg/pull/371))
- prioritize registry matches in scheduled Nix discovery ([#350](https://github.com/jdx/mise-pkg/pull/350))
- *(nix)* speed up verified shell startup on Apple Silicon ([#351](https://github.com/jdx/mise-pkg/pull/351))
- *(catalog)* scale signed refreshes beyond 1,024 metadata objects ([#169](https://github.com/jdx/mise-pkg/pull/169))
- *(nix)* remove draft store format compatibility ([#109](https://github.com/jdx/mise-pkg/pull/109))
- fuzz untrusted input parsers with proptest and cargo-fuzz ([#73](https://github.com/jdx/mise-pkg/pull/73))
- forbid unsafe code through shared workspace lints ([#69](https://github.com/jdx/mise-pkg/pull/69))
- *(nix)* separate installer staging and path checks ([#24](https://github.com/jdx/mise-pkg/pull/24))

### Security

- *(nix-build)* close ambient descriptors before launching Bubblewrap ([#210](https://github.com/jdx/mise-pkg/pull/210))

## 0.0.2 - 2026-12-16

### Added

- *(nix)* build trusted runtime plans with relocated inputs on Linux ([4bdfdac](https://github.com/jdx/mise-pkg/commit/4bdfdac93a9e93997d978b07315d0231bf5e9d36))
- *(catalog)* stage and verify signed package catalogs offline ([e23c2a6](https://github.com/jdx/mise-pkg/commit/e23c2a629585b8badc71681f54fd3ed2ab37dc5b))
- *(nix-eval)* inspect locked packages with lists and string interpolation ([579e446](https://github.com/jdx/mise-pkg/commit/579e4463c0298f5cba14dafe1d883b7b669b5f4f))
- *(nix)* provision a verified private runtime on Linux ([c73d2a7](https://github.com/jdx/mise-pkg/commit/c73d2a7663769c68f4ae6213e3546786b09c7a0e))
- *(conda)* materialize verified groups in private prefixes ([9be4ee8](https://github.com/jdx/mise-pkg/commit/9be4ee837d267bcaf0b1ed428e1cb8685db570ef))
- *(env)* discover native libraries from installed output roots ([464f9ff](https://github.com/jdx/mise-pkg/commit/464f9ffd925eeef1ae9b0ab7f42b8df67da85239))
- *(nix)* install verified closures into private prefixes atomically ([05a861e](https://github.com/jdx/mise-pkg/commit/05a861ec825966984d66c5f1906647ace3265508))
- *(nix)* plan locked local flakes with an isolated Nix runtime ([1e78c55](https://github.com/jdx/mise-pkg/commit/1e78c554b61d3d02ea0c346a63a817f1de247011))
- *(store)* verify and install signed Nix binary cache closures ([97ee2bd](https://github.com/jdx/mise-pkg/commit/97ee2bd5b4300f317e4d430a59456f7774fc6015))
- *(cli)* inspect signed indexes and generate release notes with Communiqué ([1db3f3b](https://github.com/jdx/mise-pkg/commit/1db3f3b0580e28c0871940176f6a1e120ac44b42))
- *(relocate)* relocate verified Nix closures into private prefixes ([9eb3467](https://github.com/jdx/mise-pkg/commit/9eb3467442ebac1266d2451b48ac07a44808f344))
- *(nix-eval)* evaluate lazy Nix expressions and select pure flake outputs ([f738701](https://github.com/jdx/mise-pkg/commit/f73870182d494c1d14cd50e318fa4ead2d89b981))
- *(conda)* solve and lock package groups offline with Rattler ([a05387d](https://github.com/jdx/mise-pkg/commit/a05387d6ee41c352d1f22d9d7ac69657791b9348))
- *(nix)* execute trusted single-output derivations with staged inputs ([f28dd0a](https://github.com/jdx/mise-pkg/commit/f28dd0a6bc0e3b2a22e128cd69db5140ee7e4cf2))
- *(env)* scope native dependency discovery to projects and tasks ([d0e4ef2](https://github.com/jdx/mise-pkg/commit/d0e4ef26b1b6c0db518d79ffd963c7f19e3bc546))
- *(brew)* plan private Homebrew bottles for package groups ([50599dc](https://github.com/jdx/mise-pkg/commit/50599dcac34ebc8adf55835fd1105daee901fd8b))
- *(index)* generate and verify immutable package resolution shards ([2059615](https://github.com/jdx/mise-pkg/commit/205961507f06235cffd506c208be911a5989be1f))
- add native package workspace and provider selection for groups

### Other

- check the full workspace with cargo-deny and report advisory failures ([e10f95b](https://github.com/jdx/mise-pkg/commit/e10f95b8e451f4f2e84f039b8bb1f7135a489e75))
- *(compat)* add isolated Linux probes for staged package trees ([d945ef0](https://github.com/jdx/mise-pkg/commit/d945ef0cadb753f49f6b9750b5c9b339638f1d69))
