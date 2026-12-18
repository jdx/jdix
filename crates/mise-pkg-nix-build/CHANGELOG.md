# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.0.3](https://github.com/jdx/mise-pkg/compare/mise-pkg-nix-build-v0.0.2...mise-pkg-nix-build-v0.0.3) - 2026-12-18

### Added

- *(nix-build)* replay approved public Go inputs offline ([#278](https://github.com/jdx/mise-pkg/pull/278))
- *(nix-build)* realize pinned Go vendor outputs offline ([#280](https://github.com/jdx/mise-pkg/pull/280))
- *(nix-build)* capture a verified directory output before relocation ([#283](https://github.com/jdx/mise-pkg/pull/283))
- *(nix-build)* let callers supervise sandboxed cached programs ([#277](https://github.com/jdx/mise-pkg/pull/277))
- *(nix-build)* replay local builds with multiple outputs ([#282](https://github.com/jdx/mise-pkg/pull/282))
- *(nix-build)* prepare verified offline Go proxy inputs ([#273](https://github.com/jdx/mise-pkg/pull/273))
- *(nix-build)* replay verified fixed-output downloads offline ([#256](https://github.com/jdx/mise-pkg/pull/256))
- *(nix-build)* run development commands in disposable project snapshots ([#269](https://github.com/jdx/mise-pkg/pull/269))
- *(store)* verify zstd-compressed flake input archives ([#258](https://github.com/jdx/mise-pkg/pull/258))
- *(nix-build)* build input-addressed derivations with several outputs ([#198](https://github.com/jdx/mise-pkg/pull/198))
- *(nix-eval)* resolve locked GitHub Git inputs ([#247](https://github.com/jdx/mise-pkg/pull/247))
- *(nix-build)* fetch approved Go modules from the public proxy ([#259](https://github.com/jdx/mise-pkg/pull/259))
- *(nix-build)* accept verified recursive fixed-output NARs ([#246](https://github.com/jdx/mise-pkg/pull/246))
- *(nix-build)* verify signed substitutions in an existing Linux prefix ([#234](https://github.com/jdx/mise-pkg/pull/234))
- *(nix-build)* share signed output receipts between app launch modes ([#254](https://github.com/jdx/mise-pkg/pull/254))
- *(nix-eval)* accept pinned unstable channel release archives ([#243](https://github.com/jdx/mise-pkg/pull/243))
- *(nix-build)* replay authenticated local builds offline on Linux ([#232](https://github.com/jdx/mise-pkg/pull/232))
- *(nix-build)* stage passAsFile values for Linux development shells ([#244](https://github.com/jdx/mise-pkg/pull/244))
- *(nix)* opt into a trusted development shell hook per command ([#218](https://github.com/jdx/mise-pkg/pull/218))
- *(nix-build)* run cached flake apps at their original Linux store paths ([#221](https://github.com/jdx/mise-pkg/pull/221))
- *(nix-build)* run trusted development commands under macOS Seatbelt ([#206](https://github.com/jdx/mise-pkg/pull/206))
- *(nix-build)* fetch locked git inputs over smart HTTP ([#196](https://github.com/jdx/mise-pkg/pull/196))
- *(nix-build)* fetch uncached fixed outputs in ClosurePlan ([#140](https://github.com/jdx/mise-pkg/pull/140))
- *(nix-build)* support passAsFile for Linux runCommand builds ([#179](https://github.com/jdx/mise-pkg/pull/179))
- *(nix-build)* substitute across explicitly trusted caches ([#193](https://github.com/jdx/mise-pkg/pull/193))
- *(nix)* replay verified development shell inputs offline ([#202](https://github.com/jdx/mise-pkg/pull/202))
- *(nix)* stream trusted development commands with optional read-only checkout access ([#191](https://github.com/jdx/mise-pkg/pull/191))
- *(nix-build)* preserve gitlinks as empty directories in local flake snapshots ([#195](https://github.com/jdx/mise-pkg/pull/195))
- *(nix-build)* resolve flake app programs in verified relocations ([#173](https://github.com/jdx/mise-pkg/pull/173))
- *(nix-build)* replay signed flake substitutions offline ([#167](https://github.com/jdx/mise-pkg/pull/167))
- *(nix-build)* expose local Git flake revision metadata ([#174](https://github.com/jdx/mise-pkg/pull/174))
- *(nix)* run trusted development commands with staged stdenv inputs ([#139](https://github.com/jdx/mise-pkg/pull/139))
- *(nix)* stage verified development shell inputs from a binary cache ([#155](https://github.com/jdx/mise-pkg/pull/155))
- *(nix-build)* evaluate nested local flake roots ([#159](https://github.com/jdx/mise-pkg/pull/159))
- *(nix-build)* plan local flakes with their generated sources ([#162](https://github.com/jdx/mise-pkg/pull/162))
- *(nix-build)* build derivations with structured attributes ([#123](https://github.com/jdx/mise-pkg/pull/123))
- *(nix-eval)* resolve flake app programs and their build closures ([#143](https://github.com/jdx/mise-pkg/pull/143))
- *(nix-build)* install cached flake outputs without planning a build ([#149](https://github.com/jdx/mise-pkg/pull/149))
- *(nix-build)* reuse verified flake inputs across projects offline ([#144](https://github.com/jdx/mise-pkg/pull/144))
- *(nix-eval)* filter paths from verified source archives ([#145](https://github.com/jdx/mise-pkg/pull/145))
- *(nix-build)* bind verified local sources for Linux flake builds ([#135](https://github.com/jdx/mise-pkg/pull/135))
- *(nix-build)* plan sandboxed flake builds from relocated inputs ([#130](https://github.com/jdx/mise-pkg/pull/130))
- *(nix-eval)* select development shells from verified flakes ([#134](https://github.com/jdx/mise-pkg/pull/134))
- *(nix)* evaluate local flakes from a single directory snapshot ([#128](https://github.com/jdx/mise-pkg/pull/128))
- *(nix-build)* realize fixed-output derivations without sandbox network ([#120](https://github.com/jdx/mise-pkg/pull/120))
- *(nix-build)* substitute or build a flake closure into a private prefix ([#122](https://github.com/jdx/mise-pkg/pull/122))
- *(nix-build)* build with inputs at their original store paths ([#107](https://github.com/jdx/mise-pkg/pull/107))
- *(nix-build)* fetch locked flake inputs through a caller transport ([#106](https://github.com/jdx/mise-pkg/pull/106))
- *(nix-build)* plan and run isolated builds on macOS with Seatbelt ([#112](https://github.com/jdx/mise-pkg/pull/112))
- *(nix-build)* diagnose Bubblewrap sandbox failures before building ([#105](https://github.com/jdx/mise-pkg/pull/105))
- *(nix-eval)* read Cargo metadata and match pinned GitHub inputs ([#80](https://github.com/jdx/mise-pkg/pull/80))
- *(nix-eval)* resolve sibling outputs and verified input hashes ([#79](https://github.com/jdx/mise-pkg/pull/79))
- *(nix-eval)* read verified source-only inputs in offline flake plans ([#68](https://github.com/jdx/mise-pkg/pull/68))
- *(nix-build)* plan packages from verified flake archives offline ([#64](https://github.com/jdx/mise-pkg/pull/64))
- *(nix-build)* check flake declarations against verified input trees ([#61](https://github.com/jdx/mise-pkg/pull/61))
- *(nix-build)* bind pinned flake inputs to verified source archives ([#57](https://github.com/jdx/mise-pkg/pull/57))
- *(nix)* build trusted flakes with pinned local imports ([#36](https://github.com/jdx/mise-pkg/pull/36))
- *(nix)* build pinned self-contained flakes with the native evaluator ([#15](https://github.com/jdx/mise-pkg/pull/15))
- *(nix)* build trusted derivation graphs with verified local reuse ([#12](https://github.com/jdx/mise-pkg/pull/12))

### Fixed

- *(nix-build)* enforce legacy Nix output denylists ([#284](https://github.com/jdx/mise-pkg/pull/284))
- *(nix-build)* send Linux store builder logs to stderr ([#276](https://github.com/jdx/mise-pkg/pull/276))
- *(nix-build)* accept empty legacy reference denylists ([#248](https://github.com/jdx/mise-pkg/pull/248))
- *(nix-build)* stage copied local flake subpaths ([#230](https://github.com/jdx/mise-pkg/pull/230))
- *(nix-build)* use the local snapshot for copied flake roots ([#219](https://github.com/jdx/mise-pkg/pull/219))
- *(nix-eval)* honor follows overrides of HTTPS archive inputs ([#175](https://github.com/jdx/mise-pkg/pull/175))
- *(nix-build)* resolve output placeholders in pre-relocated builds ([#124](https://github.com/jdx/mise-pkg/pull/124))
- *(nix-eval)* address review of the flake closure API ([#121](https://github.com/jdx/mise-pkg/pull/121))

### Other

- *(nix-build)* speed up temporary macOS development shell relocation ([#281](https://github.com/jdx/mise-pkg/pull/281))
- *(store)* validate pinned archives without building a temporary index ([#250](https://github.com/jdx/mise-pkg/pull/250))
- *(nix-build)* reuse verified flake input digests during evaluation ([#240](https://github.com/jdx/mise-pkg/pull/240))
- *(nix-build)* hash each immutable local flake snapshot once ([#236](https://github.com/jdx/mise-pkg/pull/236))
- *(nix)* verify shared development shell inputs once per staging call ([#187](https://github.com/jdx/mise-pkg/pull/187))
- *(nix-build)* sign the copied shell fixture on macOS ([#111](https://github.com/jdx/mise-pkg/pull/111))
- forbid unsafe code through shared workspace lints ([#69](https://github.com/jdx/mise-pkg/pull/69))

### Security

- *(nix-build)* close ambient descriptors before launching Bubblewrap ([#210](https://github.com/jdx/mise-pkg/pull/210))

## 0.0.2 - 2026-12-16

### Added

- *(nix)* build trusted runtime plans with relocated inputs on Linux ([4bdfdac](https://github.com/jdx/mise-pkg/commit/4bdfdac93a9e93997d978b07315d0231bf5e9d36))
