# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.14.0](https://github.com/jdx/jdix/compare/jdix-store-v1.13.0...jdix-store-v1.14.0) - 2026-12-31

### Added

- *(nix-build)* allow 6 GiB of flake inputs in files and keep disk space free ([#1314](https://github.com/jdx/jdix/pull/1314))

### Other

- delete the temporary folders of the tests ([#1323](https://github.com/jdx/jdix/pull/1323))

## [1.13.0](https://github.com/jdx/jdix/compare/jdix-store-v1.12.0...jdix-store-v1.13.0) - 2026-12-31

### Fixed

- *(nix-eval)* record when a flake sees that its tree has no Git revision ([#1311](https://github.com/jdx/jdix/pull/1311))

## [1.12.0](https://github.com/jdx/jdix/compare/jdix-store-v1.11.0...jdix-store-v1.12.0) - 2026-12-30

### Other

- *(deps)* update lzma-rust2 to 0.27 ([#1281](https://github.com/jdx/jdix/pull/1281))

## [1.11.0](https://github.com/jdx/jdix/compare/jdix-store-v1.10.0...jdix-store-v1.11.0) - 2026-12-29

### Fixed

- *(store)* keep the times of links after a power cut on ZFS ([#1257](https://github.com/jdx/jdix/pull/1257))
- *(store)* drop the record of a deleted local build before a new install ([#1256](https://github.com/jdx/jdix/pull/1256))
- *(store)* accept a cache that doesn't state FileHash and FileSize ([#1253](https://github.com/jdx/jdix/pull/1253))

### Other

- make the daily Linux tests pass and go on after a failure ([#1241](https://github.com/jdx/jdix/pull/1241))

## [1.10.0](https://github.com/jdx/jdix/compare/jdix-store-v1.9.0...jdix-store-v1.10.0) - 2026-12-29

### Added

- *(store)* support verbatim Registry installs on SystemStore and add GC filesystem probe ([#1234](https://github.com/jdx/jdix/pull/1234))

### Other

- *(store)* say that direct reads of a NAR file are not checked ([#1218](https://github.com/jdx/jdix/pull/1218))
- *(store)* hash and index a large source while it is written ([#1216](https://github.com/jdx/jdix/pull/1216))

## [1.9.0](https://github.com/jdx/jdix/compare/jdix-store-v1.8.1...jdix-store-v1.9.0) - 2026-12-28

### Added

- *(build)* support builtin:fetchurl and builtin:unpack-channel ([#1207](https://github.com/jdx/jdix/pull/1207))
- support asking for failed checks and for missing offline inputs ([#1198](https://github.com/jdx/jdix/pull/1198))

### Fixed

- *(store)* follow a link to the folder that it is in ([#1213](https://github.com/jdx/jdix/pull/1213))
- *(flake)* use a finished build when the binary cache can't be reached ([#1201](https://github.com/jdx/jdix/pull/1201))

### Other

- *(flake)* keep a large project's source in a file, not in memory ([#1211](https://github.com/jdx/jdix/pull/1211))

## [1.8.1](https://github.com/jdx/jdix/compare/jdix-store-v1.8.0...jdix-store-v1.8.1) - 2026-12-27

### Fixed

- *(shell)* open an earlier version's shell when it can't be made again ([#1188](https://github.com/jdx/jdix/pull/1188))

## [1.8.0](https://github.com/jdx/jdix/compare/jdix-store-v1.7.0...jdix-store-v1.8.0) - 2026-12-27

### Fixed

- *(store)* install packages with the links to /usr of buildFHSEnv ([#1186](https://github.com/jdx/jdix/pull/1186))
- *(store)* follow a folder on the way that is a link in the dependency ([#1183](https://github.com/jdx/jdix/pull/1183))
- *(store)* install packages with BlueZ's links to /etc/bluetooth ([#1181](https://github.com/jdx/jdix/pull/1181))
- *(store)* accept links that name their own package ([#1179](https://github.com/jdx/jdix/pull/1179))
- *(store,relocate)* install gnat, which links to a whole other package ([#1177](https://github.com/jdx/jdix/pull/1177))
- *(store)* don't fail with "unexpected store node type, link count or permissions" in parallel installs ([#1176](https://github.com/jdx/jdix/pull/1176))
- *(store)* let a cleanup keep a damaged object and remove the rest ([#1171](https://github.com/jdx/jdix/pull/1171))
- *(store)* keep what a local build needs at the path of a removed object ([#1166](https://github.com/jdx/jdix/pull/1166))
- *(store)* install gcc and other packages whose links lead on ([#1162](https://github.com/jdx/jdix/pull/1162))
- keep only the metadata of what is installed ([#1127](https://github.com/jdx/jdix/pull/1127))

### Other

- *(jdix-flake)* check shared inputs once in an evaluation ([#1134](https://github.com/jdx/jdix/pull/1134))

## [1.7.0](https://github.com/jdx/jdix/compare/jdix-store-v1.6.0...jdix-store-v1.7.0) - 2026-12-26

### Added

- *(jdix-flake)* share large inputs between builds during evaluation ([#1114](https://github.com/jdx/jdix/pull/1114))
- use finished results without waiting for another build ([#1107](https://github.com/jdx/jdix/pull/1107))

### Fixed

- check what a cache has for a fixed output before it is installed ([#1125](https://github.com/jdx/jdix/pull/1125))
- *(nix-build)* allow a flake input with 1,000,000 files and directories ([#1103](https://github.com/jdx/jdix/pull/1103))

## [1.6.0](https://github.com/jdx/jdix/compare/jdix-store-v1.5.0...jdix-store-v1.6.0) - 2026-12-25

### Added

- *(nix-build)* let one downloaded flake input unpack to 3 GiB ([#1082](https://github.com/jdx/jdix/pull/1082))
- build offline after an edit when every object is here ([#1058](https://github.com/jdx/jdix/pull/1058))
- share signed cache objects between local builds ([#1052](https://github.com/jdx/jdix/pull/1052))

### Fixed

- *(store)* collect a store after an interrupted download on macOS ([#1080](https://github.com/jdx/jdix/pull/1080))
- *(sources)* unpack sparse files in PAX archives with their holes ([#1074](https://github.com/jdx/jdix/pull/1074))
- *(store)* keep a damaged object until its replacement is in place ([#1064](https://github.com/jdx/jdix/pull/1064))
- *(store)* remove damaged objects on macOS 15 ([#1061](https://github.com/jdx/jdix/pull/1061))

### Other

- *(sources)* unpack an input archive while it downloads ([#1089](https://github.com/jdx/jdix/pull/1089))
- *(store)* expect removed files in the test of failed syncs ([#1078](https://github.com/jdx/jdix/pull/1078))
- remove store objects through directory handles ([#1076](https://github.com/jdx/jdix/pull/1076))
- *(store)* sync the files of a store object on a few threads where one sync is not enough ([#1067](https://github.com/jdx/jdix/pull/1067))
- *(nix-build)* plan flake inputs from their files ([#1051](https://github.com/jdx/jdix/pull/1051))

## [1.5.0](https://github.com/jdx/jdix/compare/jdix-store-v1.4.0...jdix-store-v1.5.0) - 2026-12-25

### Fixed

- *(store)* install packages with systemd's link to /etc/environment ([#1046](https://github.com/jdx/jdix/pull/1046))
- *(store)* install packages on macOS 15 ([#1033](https://github.com/jdx/jdix/pull/1033))

### Other

- *(nix-build)* unpack large flake inputs in temporary files ([#1030](https://github.com/jdx/jdix/pull/1030))

## [1.4.0](https://github.com/jdx/jdix/compare/jdix-store-v1.3.0...jdix-store-v1.4.0) - 2026-12-24

### Added

- *(cli)* add jdix check and jdix build --all ([#965](https://github.com/jdx/jdix/pull/965))
- *(nix-build)* evaluate flakes whose unused inputs cannot be fetched ([#803](https://github.com/jdx/jdix/pull/803))

### Fixed

- *(nix-build)* accept the links of printing, resolved and NVIDIA in NixOS ([#996](https://github.com/jdx/jdix/pull/996))
- *(flake)* name the files and lock that Git does not track ([#967](https://github.com/jdx/jdix/pull/967))
- *(nix-build)* accept the links of NixOS systems in build outputs ([#969](https://github.com/jdx/jdix/pull/969))
- *(flake)* check every parameter of a flake reference ([#959](https://github.com/jdx/jdix/pull/959))
- *(nix-build)* accept links to /dev/null in build outputs ([#960](https://github.com/jdx/jdix/pull/960))
- *(store)* install cached archives that transfer over 1 GiB ([#938](https://github.com/jdx/jdix/pull/938))

### Other

- *(store)* install registry closures concurrently and in batches ([#914](https://github.com/jdx/jdix/pull/914))

## [1.3.0](https://github.com/jdx/jdix/compare/jdix-store-v1.2.0...jdix-store-v1.3.0) - 2026-12-23

### Other

- *(store)* verify staged objects on the workers and keep staging during a flush ([#905](https://github.com/jdx/jdix/pull/905))

## [1.2.0](https://github.com/jdx/jdix/compare/jdix-store-v1.1.0...jdix-store-v1.2.0) - 2026-12-23

### Added

- *(nix-build)* recognize fetchzip scripts of older nixpkgs ([#873](https://github.com/jdx/jdix/pull/873))
- *(nix-build)* support .zip files in fetchzip ([#836](https://github.com/jdx/jdix/pull/836))
- *(nix-eval)* read files in the closure of a built output ([#844](https://github.com/jdx/jdix/pull/844))
- *(nix)* substitute locked nixpkgs store paths from a binary cache ([#766](https://github.com/jdx/jdix/pull/766))
- *(nix-build)* support exportReferencesGraph ([#821](https://github.com/jdx/jdix/pull/821))
- *(store)* support bzip2-compressed binary caches ([#837](https://github.com/jdx/jdix/pull/837))
- *(store)* unpack bzip2-compressed source tarballs ([#834](https://github.com/jdx/jdix/pull/834))
- *(store,eval)* support sha1 and md5 fixed-output hashes ([#722](https://github.com/jdx/jdix/pull/722))
- *(store)* opportunistic automatic GC for unreferenced jdix-store objects ([#710](https://github.com/jdx/jdix/pull/710))

### Fixed

- *(store)* refuse overlapping ZIP entries before unpacking ([#898](https://github.com/jdx/jdix/pull/898))
- *(nix)* publish sealed store directories on macOS 15 ([#893](https://github.com/jdx/jdix/pull/893))
- *(nix-eval)* read a Base64 outputHash as loosely as Nix does ([#887](https://github.com/jdx/jdix/pull/887))
- *(store)* let captured outputs hold more link text ([#874](https://github.com/jdx/jdix/pull/874))
- *(nix-build)* reimplement derivation fields from documented behavior ([#813](https://github.com/jdx/jdix/pull/813))
- *(nix-eval)* reimplement source filtering from documented behavior ([#805](https://github.com/jdx/jdix/pull/805))
- *(nix-eval)* reimplement readFile references from documented behavior ([#804](https://github.com/jdx/jdix/pull/804))
- *(nix-eval)* attach verified store references as Opaque context in IFD readFile ([#734](https://github.com/jdx/jdix/pull/734))
- *(store)* accept lowercase hex NarHash in narinfo files ([#735](https://github.com/jdx/jdix/pull/735))
- *(store)* allow relative symlink targets with trailing or repeated slashes ([#724](https://github.com/jdx/jdix/pull/724))

## [1.0.0](https://github.com/jdx/jdix/compare/jdix-store-v0.0.4...jdix-store-v1.0.0) - 2026-12-20

### Added

- *(nix-eval)* support pure builtins.fetchurl with pinned sha256 ([#698](https://github.com/jdx/jdix/pull/698))
- *(flake)* support remote flake installables and built-in nixpkgs alias ([#663](https://github.com/jdx/jdix/pull/663))
- *(store)* raise source archive and NAR limits ([#591](https://github.com/jdx/jdix/pull/591)) ([#614](https://github.com/jdx/jdix/pull/614))
- *(nix-eval,nix-build)* materialize .drv recipes referenced as derivation sources ([#589](https://github.com/jdx/jdix/pull/589))
- *(nix-eval,nix-build)* bind reused IFD outputs to evaluated NAR digests ([#588](https://github.com/jdx/jdix/pull/588))
- *(store,nix-build)* support store objects whose root is a symlink ([#586](https://github.com/jdx/jdix/pull/586))

### Fixed

- *(store)* raise LargeSource::MAX_NAR to 1 GiB on 64-bit ([#693](https://github.com/jdx/jdix/pull/693)) ([#696](https://github.com/jdx/jdix/pull/696))
- *(store,nix-build)* install local and fixed sources verbatim in build stores ([#689](https://github.com/jdx/jdix/pull/689)) ([#690](https://github.com/jdx/jdix/pull/690))
- *(store)* recognize staged dependencies during verbatim batch staging ([#628](https://github.com/jdx/jdix/pull/628))
- *(store)* handle refused restore and root DAC probes in ownership walk ([#622](https://github.com/jdx/jdix/pull/622))
- *(store)* set check_root_reference in #608 store tests ([#609](https://github.com/jdx/jdix/pull/609))
- *(store)* preserve batch postorder and restore sealed stage dirs before drop ([#608](https://github.com/jdx/jdix/pull/608))

### Other

- *(store)* parallelize NAR archive downloads and staging ([#672](https://github.com/jdx/jdix/pull/672))
- *(store)* spool large tarball staging bytes to tempfile ([#649](https://github.com/jdx/jdix/pull/649))
- *(store)* use 64 KiB buffering for NAR extraction and verification ([#647](https://github.com/jdx/jdix/pull/647))
- *(nix-build,flake)* wire concurrent narinfo resolution into substitution callers ([#636](https://github.com/jdx/jdix/pull/636))
- *(store)* add bounded concurrent narinfo resolution ([#633](https://github.com/jdx/jdix/pull/633))
- *(store)* use 64 KiB stack buffer when spooling and verifying archives ([#632](https://github.com/jdx/jdix/pull/632))
- harden clone, concurrent link and Linux sync tests ([#626](https://github.com/jdx/jdix/pull/626))
- *(store)* batch verbatim staging behind one syncfs per chunk ([#606](https://github.com/jdx/jdix/pull/606))

## [0.0.4](https://github.com/jdx/jdix/compare/mise-pkg-store-v0.0.3...mise-pkg-store-v0.0.4) - 2026-12-20

### Added

- show progress for fetches, substitution, builds, evaluation and store work ([#571](https://github.com/jdx/jdix/pull/571))
- *(gc)* record local outputs at import and collect them once unused ([#532](https://github.com/jdx/jdix/pull/532))
- *(store)* copy a claimed output out across file systems ([#541](https://github.com/jdx/jdix/pull/541))
- *(jdix)* native CLI and Nix 2.36 shim over a shared flake layer ([#523](https://github.com/jdx/jdix/pull/523))
- *(store)* claim a store name for a build that writes it in place ([#501](https://github.com/jdx/jdix/pull/501))
- *(nix-build)* reuse local flake evaluations when nothing they read changed ([#464](https://github.com/jdx/jdix/pull/464))
- *(store)* give the system store its state directory ([#498](https://github.com/jdx/jdix/pull/498))
- *(store)* encrypt the system store volume when FileVault is on ([#489](https://github.com/jdx/jdix/pull/489))
- *(store)* opt-in system store at /nix/store with no relocation ([#463](https://github.com/jdx/jdix/pull/463))
- *(store)* hard-link unchanged files from opted-in stores into prefixes ([#421](https://github.com/jdx/jdix/pull/421))

### Fixed

- *(nix-build)* lease signed and unrecorded inputs an unsandboxed build uses in place ([#574](https://github.com/jdx/jdix/pull/574))
- *(gc)* keep local outputs and what they name instead of stopping reclaim ([#526](https://github.com/jdx/jdix/pull/526))
- share one explicitly unlocked file lock across crates ([#540](https://github.com/jdx/jdix/pull/540))
- *(relocate,store,nix-build)* bound descriptors in deep tree walks ([#436](https://github.com/jdx/jdix/pull/436))
- *(store)* leave leased trees untouched and count unlistable directories as unverifiable ([#430](https://github.com/jdx/jdix/pull/430))
- *(store)* keep and report objects another user owns ([#425](https://github.com/jdx/jdix/pull/425))
- *(relocate)* map suffixed store references and links into sibling objects ([#403](https://github.com/jdx/jdix/pull/403))

### Other

- *(store)* fingerprint verbatim objects when published and check each once per plan ([#544](https://github.com/jdx/jdix/pull/544))
- *(store)* sweep at each point of a live claim instead of racing 400 times ([#546](https://github.com/jdx/jdix/pull/546))
- *(store)* match every verbatim fingerprint at once on shared threads ([#508](https://github.com/jdx/jdix/pull/508))
- *(store)* reuse an unchanged verbatim object by its fingerprint ([#491](https://github.com/jdx/jdix/pull/491))
- *(store)* cover each published rename with the next object's sync ([#456](https://github.com/jdx/jdix/pull/456))
- *(store)* sync each installed object once on Linux ([#445](https://github.com/jdx/jdix/pull/445))
- *(store,relocate)* flush the macOS device cache once per tree ([#423](https://github.com/jdx/jdix/pull/423))
- *(store)* hash only the objects GC may remove ([#419](https://github.com/jdx/jdix/pull/419))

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
