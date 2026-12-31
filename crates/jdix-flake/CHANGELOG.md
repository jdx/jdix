# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.14.0](https://github.com/jdx/jdix/compare/jdix-flake-v1.13.0...jdix-flake-v1.14.0) - 2026-12-31

### Other

- delete the temporary folders of the tests ([#1323](https://github.com/jdx/jdix/pull/1323))

## [1.13.0](https://github.com/jdx/jdix/compare/jdix-flake-v1.12.0...jdix-flake-v1.13.0) - 2026-12-31

### Fixed

- *(flake)* say that an offline conversion needs a download that is gone ([#1303](https://github.com/jdx/jdix/pull/1303))

## [1.11.0](https://github.com/jdx/jdix/compare/jdix-flake-v1.10.0...jdix-flake-v1.11.0) - 2026-12-29

### Added

- *(cli)* suggest a similar name for a missing attribute ([#1262](https://github.com/jdx/jdix/pull/1262))
- *(cli)* say before a build which dependency can't be relocated ([#1245](https://github.com/jdx/jdix/pull/1245))

### Fixed

- *(store)* accept a cache that doesn't state FileHash and FileSize ([#1253](https://github.com/jdx/jdix/pull/1253))

## [1.10.0](https://github.com/jdx/jdix/compare/jdix-flake-v1.9.0...jdix-flake-v1.10.0) - 2026-12-29

### Added

- *(flake)* make jdix-http optional with pluggable HTTP Transport ([#1235](https://github.com/jdx/jdix/pull/1235))

### Fixed

- *(flake)* refuse a cut-off response of a custom transport ([#1239](https://github.com/jdx/jdix/pull/1239))
- *(env)* leave out a project's own NIX_STORE until it is trusted ([#1228](https://github.com/jdx/jdix/pull/1228))
- *(eval)* allow projects 17% more evaluation work ([#1225](https://github.com/jdx/jdix/pull/1225))
- *(lock)* use a separate pin where an input declares follows ([#1224](https://github.com/jdx/jdix/pull/1224))
- *(gc)* delete only the local build that was checked ([#1222](https://github.com/jdx/jdix/pull/1222))
- *(shell)* keep an older version's shell if its files are only refused ([#1220](https://github.com/jdx/jdix/pull/1220))

### Other

- say that parallel evaluations can need more than 2 GiB each ([#1230](https://github.com/jdx/jdix/pull/1230))

## [1.9.0](https://github.com/jdx/jdix/compare/jdix-flake-v1.8.1...jdix-flake-v1.9.0) - 2026-12-28

### Fixed

- *(nix-build)* use NixOS's Bubblewrap where /usr/bin/bwrap is missing ([#1212](https://github.com/jdx/jdix/pull/1212))
- *(flake)* open development shells where macOS labels every new file ([#1209](https://github.com/jdx/jdix/pull/1209))
- *(relocate)* start buildFHSEnv programs without a store in /nix ([#1202](https://github.com/jdx/jdix/pull/1202))
- *(flake)* use a finished build when the binary cache can't be reached ([#1201](https://github.com/jdx/jdix/pull/1201))
- *(nix-build)* let compilers link in captured development shells ([#1197](https://github.com/jdx/jdix/pull/1197))

### Other

- *(flake)* keep a large project's source in a file, not in memory ([#1211](https://github.com/jdx/jdix/pull/1211))

## [1.8.1](https://github.com/jdx/jdix/compare/jdix-flake-v1.8.0...jdix-flake-v1.8.1) - 2026-12-27

### Fixed

- *(shell)* open an earlier version's shell when it can't be made again ([#1188](https://github.com/jdx/jdix/pull/1188))

## [1.8.0](https://github.com/jdx/jdix/compare/jdix-flake-v1.7.0...jdix-flake-v1.8.0) - 2026-12-27

### Fixed

- *(lock)* lock a Git checkout whose files Git converted ([#1180](https://github.com/jdx/jdix/pull/1180))
- *(flake)* name the file and line when a Git file is damaged ([#1178](https://github.com/jdx/jdix/pull/1178))
- *(flake)* call a checkout clean when Git converted its files ([#1169](https://github.com/jdx/jdix/pull/1169))
- *(jdix)* name a missing HOME in the error ([#1165](https://github.com/jdx/jdix/pull/1165))
- *(jdix-flake)* use fewer open files for many packages ([#1144](https://github.com/jdx/jdix/pull/1144))
- *(jdix-flake)* keep the downloads of a package that is built again ([#1140](https://github.com/jdx/jdix/pull/1140))
- *(jdix-flake)* keep the downloads of a dev shell that is set up again ([#1135](https://github.com/jdx/jdix/pull/1135))
- *(jdix-flake)* keep the cleanup report if a lock fails halfway ([#1132](https://github.com/jdx/jdix/pull/1132))
- keep only the metadata of what is installed ([#1127](https://github.com/jdx/jdix/pull/1127))

### Other

- *(jdix-flake)* share the signed inputs of macOS development shells ([#1149](https://github.com/jdx/jdix/pull/1149))
- *(jdix-flake)* check shared inputs once in an evaluation ([#1134](https://github.com/jdx/jdix/pull/1134))

## [1.7.0](https://github.com/jdx/jdix/compare/jdix-flake-v1.6.0...jdix-flake-v1.7.0) - 2026-12-26

### Added

- *(jdix-flake)* share large inputs between builds during evaluation ([#1114](https://github.com/jdx/jdix/pull/1114))
- use finished results without waiting for another build ([#1107](https://github.com/jdx/jdix/pull/1107))
- *(jdix)* build what evaluation reads ([#1105](https://github.com/jdx/jdix/pull/1105))
- delete old builds of development shells ([#1102](https://github.com/jdx/jdix/pull/1102))
- *(flake)* open development shells on macOS ([#1099](https://github.com/jdx/jdix/pull/1099))
- say when a command waits for another jdix ([#1101](https://github.com/jdx/jdix/pull/1101))
- delete old local builds ([#1087](https://github.com/jdx/jdix/pull/1087))

### Fixed

- check what a cache has for a fixed output before it is installed ([#1125](https://github.com/jdx/jdix/pull/1125))
- use the source of a fixed output in more cases when a cache fails ([#1122](https://github.com/jdx/jdix/pull/1122))
- *(jdix-flake)* clean up inputs first and across file systems ([#1118](https://github.com/jdx/jdix/pull/1118))
- take a fixed output that is asked for itself from the binary cache ([#1116](https://github.com/jdx/jdix/pull/1116))
- *(flake)* don't take a free directory for one in use ([#1115](https://github.com/jdx/jdix/pull/1115))
- hide more parameters in flake references and return an error for an unreadable source ([#1113](https://github.com/jdx/jdix/pull/1113))
- tidy up what commands do beside a build ([#1112](https://github.com/jdx/jdix/pull/1112))
- go on when a record in the root is damaged ([#1111](https://github.com/jdx/jdix/pull/1111))
- use the whole package by its store path after jdix run ([#1110](https://github.com/jdx/jdix/pull/1110))
- keep finished outputs when evaluation may not build again ([#1108](https://github.com/jdx/jdix/pull/1108))
- *(nix-eval)* allow as many nested calls as Nix ([#1104](https://github.com/jdx/jdix/pull/1104))

### Other

- release locks and new programs from other tests' processes ([#1119](https://github.com/jdx/jdix/pull/1119))

## [1.6.0](https://github.com/jdx/jdix/compare/jdix-flake-v1.5.0...jdix-flake-v1.6.0) - 2026-12-25

### Added

- use a remote flake offline, and download it only when it changed ([#1086](https://github.com/jdx/jdix/pull/1086))
- note when a local build was last used ([#1069](https://github.com/jdx/jdix/pull/1069))
- take finished downloads from earlier builds of a project ([#1063](https://github.com/jdx/jdix/pull/1063))
- build offline after an edit when every object is here ([#1058](https://github.com/jdx/jdix/pull/1058))
- share signed cache objects between local builds ([#1052](https://github.com/jdx/jdix/pull/1052))

### Fixed

- *(flake)* keep working in the checked folder of remote sources ([#1088](https://github.com/jdx/jdix/pull/1088))
- *(flake)* let programs linked in a development shell find its libraries ([#1083](https://github.com/jdx/jdix/pull/1083))
- *(nix-build)* fetch an input again if its cached copy is damaged ([#1068](https://github.com/jdx/jdix/pull/1068))
- escape control characters in derivation errors and flake output ([#1062](https://github.com/jdx/jdix/pull/1062))
- *(store)* keep a damaged object until its replacement is in place ([#1064](https://github.com/jdx/jdix/pull/1064))
- *(nix-build)* keep what flake.nix declares in the lock of an overridden input ([#1059](https://github.com/jdx/jdix/pull/1059))
- keep flake.lock key order and name the lock file in errors ([#1047](https://github.com/jdx/jdix/pull/1047))

### Other

- *(flake)* make repeated runs of remote flakes faster ([#1096](https://github.com/jdx/jdix/pull/1096))
- share the signed inputs of development shells instead of copying them ([#1079](https://github.com/jdx/jdix/pull/1079))
- remove store objects through directory handles ([#1076](https://github.com/jdx/jdix/pull/1076))
- share the signed dependencies of local builds instead of copying them ([#1071](https://github.com/jdx/jdix/pull/1071))

## [1.5.0](https://github.com/jdx/jdix/compare/jdix-flake-v1.4.0...jdix-flake-v1.5.0) - 2026-12-25

### Added

- *(build)* run the builder of fixed outputs that jdix cannot fetch ([#1002](https://github.com/jdx/jdix/pull/1002))

### Fixed

- *(relocate)* keep the names of store paths, whose ends programs can share ([#1035](https://github.com/jdx/jdix/pull/1035))
- *(cli)* start builders with network access only for trusted projects in jdix env ([#1028](https://github.com/jdx/jdix/pull/1028))

### Other

- *(flake)* reuse saved evaluations that fetched pinned sources ([#1039](https://github.com/jdx/jdix/pull/1039))
- *(jdix)* reuse the relocated copy of a local build ([#1038](https://github.com/jdx/jdix/pull/1038))
- *(nix-build)* unpack large flake inputs in temporary files ([#1030](https://github.com/jdx/jdix/pull/1030))
- *(flake)* share the dev shell record between Linux and macOS ([#1027](https://github.com/jdx/jdix/pull/1027))

## [1.4.0](https://github.com/jdx/jdix/compare/jdix-flake-v1.3.0...jdix-flake-v1.4.0) - 2026-12-24

### Added

- say how to repair a lock that disagrees with flake.nix ([#1001](https://github.com/jdx/jdix/pull/1001))
- *(nix-build)* lock tarballs to the server's immutable link ([#964](https://github.com/jdx/jdix/pull/964))
- *(cli)* add jdix check and jdix build --all ([#965](https://github.com/jdx/jdix/pull/965))
- *(cli)* get public Go modules without a question ([#983](https://github.com/jdx/jdix/pull/983))
- *(cli)* run a trusted project without a question about its hook ([#981](https://github.com/jdx/jdix/pull/981))
- *(cli)* respect GOPRIVATE, GONOPROXY and GOPROXY for Go modules ([#972](https://github.com/jdx/jdix/pull/972))
- *(cli)* lock the flake above the current directory ([#970](https://github.com/jdx/jdix/pull/970))
- *(cli)* allow Go module fetches with go-proxy grants ([#958](https://github.com/jdx/jdix/pull/958))
- *(nix-build)* lock inputs at relative paths ([#951](https://github.com/jdx/jdix/pull/951))
- *(flake)* skip evaluation when a local flake is unchanged ([#915](https://github.com/jdx/jdix/pull/915))
- *(jdix)* evaluate NixOS systems, and several installables at once ([#904](https://github.com/jdx/jdix/pull/904))
- *(nix-build)* evaluate flakes whose unused inputs cannot be fetched ([#803](https://github.com/jdx/jdix/pull/803))
- *(nix-build)* build independent derivations concurrently ([#906](https://github.com/jdx/jdix/pull/906))

### Fixed

- *(cli)* leave out shell functions from jdix env ([#973](https://github.com/jdx/jdix/pull/973))
- *(lock)* accept encoded URLs and extra slashes as Nix does ([#990](https://github.com/jdx/jdix/pull/990))
- *(flake)* name the files and lock that Git does not track ([#967](https://github.com/jdx/jdix/pull/967))
- *(lock)* read and record pinned tarball and file inputs as Nix does ([#978](https://github.com/jdx/jdix/pull/978))
- *(cli)* leave out the variables of CI services in data-only shells ([#974](https://github.com/jdx/jdix/pull/974))
- *(cli)* leave out variables that steer jdix, mise, Nix or Go ([#968](https://github.com/jdx/jdix/pull/968))
- *(flake)* check every parameter of a flake reference ([#959](https://github.com/jdx/jdix/pull/959))
- close races between garbage collection and running commands ([#957](https://github.com/jdx/jdix/pull/957))
- *(jdix)* do not trust free memory when a container hides its parent cgroup ([#956](https://github.com/jdx/jdix/pull/956))
- *(flake)* use the flake that `dir` selects ([#946](https://github.com/jdx/jdix/pull/946))
- hide credentials of URLs in messages ([#944](https://github.com/jdx/jdix/pull/944))
- *(jdix)* ignore hidden mounts when reading cgroup limits ([#923](https://github.com/jdx/jdix/pull/923))
- *(jdix)* leave code-bearing variables out of data-only shells ([#911](https://github.com/jdx/jdix/pull/911))

## [1.3.0](https://github.com/jdx/jdix/compare/jdix-flake-v1.2.0...jdix-flake-v1.3.0) - 2026-12-23

### Fixed

- *(nix-build)* refuse local inputs that a downloaded flake names ([#901](https://github.com/jdx/jdix/pull/901))

## [1.2.0](https://github.com/jdx/jdix/compare/jdix-flake-v1.1.0...jdix-flake-v1.2.0) - 2026-12-23

### Added

- *(nix-build)* realize fetchPnpmDeps natively ([#755](https://github.com/jdx/jdix/pull/755))
- *(nix)* apply inputs.self options only to Git trees ([#806](https://github.com/jdx/jdix/pull/806))
- *(nix)* substitute locked nixpkgs store paths from a binary cache ([#766](https://github.com/jdx/jdix/pull/766))
- *(store)* opportunistic automatic GC for unreferenced jdix-store objects ([#710](https://github.com/jdx/jdix/pull/710))

### Fixed

- *(http)* retry temporary download errors ([#868](https://github.com/jdx/jdix/pull/868))
- *(nix-build)* follow a redirected git repository for the POSTs ([#795](https://github.com/jdx/jdix/pull/795))
- *(store)* accept lowercase hex NarHash in narinfo files ([#735](https://github.com/jdx/jdix/pull/735))
- *(deps)* update gix to 0.91 to pick up the .git protection fix ([#718](https://github.com/jdx/jdix/pull/718))

## [1.1.0](https://github.com/jdx/jdix/compare/jdix-flake-v1.0.0...jdix-flake-v1.1.0) - 2026-12-20

### Added

- *(gc)* add opportunistic automatic garbage collection ([#705](https://github.com/jdx/jdix/pull/705))

## [1.0.0](https://github.com/jdx/jdix/compare/jdix-flake-v0.0.4...jdix-flake-v1.0.0) - 2026-12-20

### Added

- *(jdix)* port jdx.dev CLI features, completions, effects, schema, self-update, and MCP ([#691](https://github.com/jdx/jdix/pull/691))
- *(flake)* support remote flake installables and built-in nixpkgs alias ([#663](https://github.com/jdx/jdix/pull/663))
- *(flake)* build locally on offline cache miss when sources are cached ([#671](https://github.com/jdx/jdix/pull/671))
- *(flake,cli)* add explicit store forget-receipt command ([#569](https://github.com/jdx/jdix/pull/569)) ([#657](https://github.com/jdx/jdix/pull/657))
- *(eval,flake,cli)* honor --impure (builtins.getEnv) in evaluating flake commands ([#659](https://github.com/jdx/jdix/pull/659))
- *(flake)* scope access-tokens to exact matching hosts ([#630](https://github.com/jdx/jdix/pull/630))
- *(jdix,nix-build,flake)* pass --cores / cores to builders as NIX_BUILD_CORES ([#618](https://github.com/jdx/jdix/pull/618))
- *(nix-build)* supply fetched flake input trees during closure planning ([#581](https://github.com/jdx/jdix/pull/581))
- *(nix-build)* realize nixpkgs fetchgit fixed outputs natively ([#585](https://github.com/jdx/jdix/pull/585))
- *(nix-build)* support development shells with structured attributes ([#582](https://github.com/jdx/jdix/pull/582))

### Fixed

- *(deps)* update base64, sha1, and sha2 ([#678](https://github.com/jdx/jdix/pull/678))
- *(flake)* skip sandbox check for fixed-output roots with no builds ([#658](https://github.com/jdx/jdix/pull/658))

### Other

- *(nix-build,flake)* wire concurrent narinfo resolution into plan and devenv callers ([#638](https://github.com/jdx/jdix/pull/638))
- *(nix-build,flake)* wire concurrent narinfo resolution into substitution callers ([#636](https://github.com/jdx/jdix/pull/636))

## [0.0.4](https://github.com/jdx/jdix/compare/mise-pkg-flake-v0.0.0...mise-pkg-flake-v0.0.4) - 2026-12-20

### Added

- show progress for fetches, substitution, builds, evaluation and store work ([#571](https://github.com/jdx/jdix/pull/571))
- *(jdix)* native CLI and Nix 2.36 shim over a shared flake layer ([#523](https://github.com/jdx/jdix/pull/523))
