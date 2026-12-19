# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.0.4](https://github.com/jdx/mise-pkg/compare/mise-pkg-store-v0.0.3...mise-pkg-store-v0.0.4) - 2026-12-19

### Added

- *(store)* opt-in system store at /nix/store with no relocation ([#463](https://github.com/jdx/mise-pkg/pull/463))
- *(store)* hard-link unchanged files from opted-in stores into prefixes ([#421](https://github.com/jdx/mise-pkg/pull/421))

### Fixed

- *(relocate,store,nix-build)* bound descriptors in deep tree walks ([#436](https://github.com/jdx/mise-pkg/pull/436))
- *(store)* leave leased trees untouched and count unlistable directories as unverifiable ([#430](https://github.com/jdx/mise-pkg/pull/430))
- *(store)* keep and report objects another user owns ([#425](https://github.com/jdx/mise-pkg/pull/425))
- *(relocate)* map suffixed store references and links into sibling objects ([#403](https://github.com/jdx/mise-pkg/pull/403))

### Other

- *(store)* cover each published rename with the next object's sync ([#456](https://github.com/jdx/mise-pkg/pull/456))
- *(store)* sync each installed object once on Linux ([#445](https://github.com/jdx/mise-pkg/pull/445))
- *(store,relocate)* flush the macOS device cache once per tree ([#423](https://github.com/jdx/mise-pkg/pull/423))
- *(store)* hash only the objects GC may remove ([#419](https://github.com/jdx/mise-pkg/pull/419))

## [0.0.3](https://github.com/jdx/mise-pkg/compare/mise-pkg-store-v0.0.2...mise-pkg-store-v0.0.3) - 2026-12-19

### Added

- *(nix-eval)* fetch files and named tarballs, and refuse unlocked fetches as Nix does ([#402](https://github.com/jdx/mise-pkg/pull/402))
- *(store)* read verified input NARs on demand from reopenable caches ([#387](https://github.com/jdx/mise-pkg/pull/387))
- *(nix-eval)* fetch sources the evaluated code locks itself ([#379](https://github.com/jdx/mise-pkg/pull/379))
- *(nix-build)* mount verified library groups at their original store paths ([#347](https://github.com/jdx/mise-pkg/pull/347))
- *(nix)* filter project sources with nix-gitignore and hash local files ([#346](https://github.com/jdx/mise-pkg/pull/346))
- *(store)* reclaim unused signed objects with crash recovery ([#319](https://github.com/jdx/mise-pkg/pull/319))
- *(nix-build)* resume flake evaluation with approved Git and generated inputs ([#327](https://github.com/jdx/mise-pkg/pull/327))
- *(nix-eval)* plan and import generated Nix expressions ([#290](https://github.com/jdx/mise-pkg/pull/290))
- *(store)* verify GC candidates under one exclusive store lock ([#312](https://github.com/jdx/mise-pkg/pull/312))
- *(store)* preview a dependency-safe order for GC candidates ([#294](https://github.com/jdx/mise-pkg/pull/294))
- *(store)* retain signed inventory after the last installation retires ([#249](https://github.com/jdx/mise-pkg/pull/249))
- *(nix-build)* capture a verified directory output before relocation ([#283](https://github.com/jdx/mise-pkg/pull/283))
- *(store)* verify zstd-compressed flake input archives ([#258](https://github.com/jdx/mise-pkg/pull/258))
- *(store)* journal installation IDs before activating receipts ([#266](https://github.com/jdx/mise-pkg/pull/266))
- *(nix-build)* fetch approved Go modules from the public proxy ([#259](https://github.com/jdx/mise-pkg/pull/259))
- *(nix-build)* accept verified recursive fixed-output NARs ([#246](https://github.com/jdx/mise-pkg/pull/246))
- *(store)* restart GC grace periods after short-lived leases ([#235](https://github.com/jdx/mise-pkg/pull/235))
- *(nix-eval)* confine imports of copied subdirectories to their own roots ([#231](https://github.com/jdx/mise-pkg/pull/231))
- *(store)* retire individual install receipts and application leases ([#209](https://github.com/jdx/mise-pkg/pull/209))
- *(store)* keep cache installs leased through prefix publication ([#204](https://github.com/jdx/mise-pkg/pull/204))
- *(nix-store)* accept typed output hashes such as sha256:hex ([#215](https://github.com/jdx/mise-pkg/pull/215))
- *(nix-build)* substitute across explicitly trusted caches ([#193](https://github.com/jdx/mise-pkg/pull/193))
- *(nix-store)* verify and install bounded XZ cache archives ([#197](https://github.com/jdx/mise-pkg/pull/197))
- *(store)* persist GC roots and reconcile dry-run inventories ([#131](https://github.com/jdx/mise-pkg/pull/131))
- *(nix-build)* preserve gitlinks as empty directories in local flake snapshots ([#195](https://github.com/jdx/mise-pkg/pull/195))
- *(nix-build)* reuse verified flake inputs across projects offline ([#144](https://github.com/jdx/mise-pkg/pull/144))
- *(nix-eval)* filter paths from verified source archives ([#145](https://github.com/jdx/mise-pkg/pull/145))
- *(nix-build)* bind verified local sources for Linux flake builds ([#135](https://github.com/jdx/mise-pkg/pull/135))
- *(nix)* evaluate local flakes from a single directory snapshot ([#128](https://github.com/jdx/mise-pkg/pull/128))
- *(nix-build)* realize fixed-output derivations without sandbox network ([#120](https://github.com/jdx/mise-pkg/pull/120))
- *(nix-build)* substitute or build a flake closure into a private prefix ([#122](https://github.com/jdx/mise-pkg/pull/122))
- *(nix-build)* fetch locked flake inputs through a caller transport ([#106](https://github.com/jdx/mise-pkg/pull/106))
- *(nix-eval)* support SHA-512 fixed-output derivations ([#102](https://github.com/jdx/mise-pkg/pull/102))
- *(nix-eval)* support bare SHA-256 base64 and split on bracket runs ([#100](https://github.com/jdx/mise-pkg/pull/100))
- *(nix-eval)* resolve larger nixpkgs graphs with named paths and suffix matches ([#99](https://github.com/jdx/mise-pkg/pull/99))
- *(nix-eval)* compute logical paths from verified derivation inputs ([#95](https://github.com/jdx/mise-pkg/pull/95))
- *(store)* calculate copied paths from verified source archives ([#94](https://github.com/jdx/mise-pkg/pull/94))
- *(store)* serialize SHA-256 fixed-output derivations ([#92](https://github.com/jdx/mise-pkg/pull/92))
- *(nix-eval)* inspect derivation metadata in verified archives ([#89](https://github.com/jdx/mise-pkg/pull/89))
- *(nix-eval)* evaluate nixpkgs attribute graphs and archive paths ([#88](https://github.com/jdx/mise-pkg/pull/88))
- *(store)* compute Nix derivation files and output paths ([#85](https://github.com/jdx/mise-pkg/pull/85))
- *(store)* compute logical Nix store paths from SHA-256 identities ([#83](https://github.com/jdx/mise-pkg/pull/83))
- *(store)* read verified nixpkgs archives without extracting them ([#81](https://github.com/jdx/mise-pkg/pull/81))
- *(nix-eval)* resolve sibling outputs and verified input hashes ([#79](https://github.com/jdx/mise-pkg/pull/79))
- *(store)* verify and inspect pinned source NARs in memory ([#50](https://github.com/jdx/mise-pkg/pull/50))
- *(store)* plan private garbage collection without deleting objects ([#33](https://github.com/jdx/mise-pkg/pull/33))

### Fixed

- *(store)* authenticate cached NARs by the signed hash, not FileHash ([#363](https://github.com/jdx/mise-pkg/pull/363))
- *(nix-eval)* read files inside filtered source copies ([#358](https://github.com/jdx/mise-pkg/pull/358))
- *(store)* release stage locks during concurrent process launches ([#345](https://github.com/jdx/mise-pkg/pull/345))
- *(nix-eval)* resolve raw file inputs and legacy Haskell locks ([#339](https://github.com/jdx/mise-pkg/pull/339))
- *(store)* accept signed NARs up to 4 GiB ([#286](https://github.com/jdx/mise-pkg/pull/286))
- *(nix-build)* stage copied local flake subpaths ([#230](https://github.com/jdx/mise-pkg/pull/230))
- *(nix-store)* normalize modification times on restored objects ([#226](https://github.com/jdx/mise-pkg/pull/226))
- *(nix-store)* accept signed Cachix archives ([#190](https://github.com/jdx/mise-pkg/pull/190))
- *(nix)* accept unpadded SRI in fixed output hashes ([#158](https://github.com/jdx/mise-pkg/pull/158))
- *(nix-eval)* address review of the flake closure API ([#121](https://github.com/jdx/mise-pkg/pull/121))
- *(nix)* preserve safe directory and library links into verified dependencies ([#75](https://github.com/jdx/mise-pkg/pull/75))
- *(nix)* resolve library symlinks within verified cache dependencies ([#63](https://github.com/jdx/mise-pkg/pull/63))

### Other

- *(nix-eval)* rebuild filtered copy NARs only for the final closure ([#367](https://github.com/jdx/mise-pkg/pull/367))
- *(nix)* speed up verified shell startup on Apple Silicon ([#351](https://github.com/jdx/mise-pkg/pull/351))
- *(nix-build)* stream cached NARs for offline flake declaration checks ([#343](https://github.com/jdx/mise-pkg/pull/343))
- *(nix-build)* overlap cached flake input reads with SHA-256 verification ([#329](https://github.com/jdx/mise-pkg/pull/329))
- *(nix-eval)* reduce repeated work when evaluating flake closures ([#320](https://github.com/jdx/mise-pkg/pull/320))
- *(store)* reuse encoded outputs and environment for Nix derivations ([#299](https://github.com/jdx/mise-pkg/pull/299))
- *(store)* reduce work indexing verified Nix sources ([#296](https://github.com/jdx/mise-pkg/pull/296))
- *(store)* copy unescaped derivation text in chunks ([#295](https://github.com/jdx/mise-pkg/pull/295))
- *(store)* validate pinned archives without building a temporary index ([#250](https://github.com/jdx/mise-pkg/pull/250))
- *(nix-build)* reuse verified flake input digests during evaluation ([#240](https://github.com/jdx/mise-pkg/pull/240))
- *(nix-build)* hash each immutable local flake snapshot once ([#236](https://github.com/jdx/mise-pkg/pull/236))
- *(nix-store)* reduce memory retained after unpacking flake inputs ([#211](https://github.com/jdx/mise-pkg/pull/211))
- *(nix)* verify shared development shell inputs once per staging call ([#187](https://github.com/jdx/mise-pkg/pull/187))
- *(nix)* remove draft store format compatibility ([#109](https://github.com/jdx/mise-pkg/pull/109))
- fuzz untrusted input parsers with proptest and cargo-fuzz ([#73](https://github.com/jdx/mise-pkg/pull/73))
- forbid unsafe code through shared workspace lints ([#69](https://github.com/jdx/mise-pkg/pull/69))

## 0.0.2 - 2026-12-16

### Added

- *(store)* verify and install signed Nix binary cache closures ([97ee2bd](https://github.com/jdx/mise-pkg/commit/97ee2bd5b4300f317e4d430a59456f7774fc6015))

### Other

- check the full workspace with cargo-deny and report advisory failures ([e10f95b](https://github.com/jdx/mise-pkg/commit/e10f95b8e451f4f2e84f039b8bb1f7135a489e75))
