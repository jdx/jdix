# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.14.0](https://github.com/jdx/jdix/compare/jdix-v1.13.0...jdix-v1.14.0) - 2026-12-31

### Added

- *(nix-build)* allow 6 GiB of flake inputs in files and keep disk space free ([#1314](https://github.com/jdx/jdix/pull/1314))

### Other

- delete the temporary folders of the tests ([#1323](https://github.com/jdx/jdix/pull/1323))

## [1.13.0](https://github.com/jdx/jdix/compare/jdix-v1.12.0...jdix-v1.13.0) - 2026-12-31

### Fixed

- *(nix-eval)* record when a flake sees that its tree has no Git revision ([#1311](https://github.com/jdx/jdix/pull/1311))
- *(flake)* say that an offline conversion needs a download that is gone ([#1303](https://github.com/jdx/jdix/pull/1303))
- *(nix-build)* remove the markers that killed macOS builds left in /tmp ([#1304](https://github.com/jdx/jdix/pull/1304))

### Other

- *(cli)* start typed commands on macOS without a race for the process group ([#1300](https://github.com/jdx/jdix/pull/1300))
- *(cli)* keep the shared store directory while the second-signal test looks at it ([#1299](https://github.com/jdx/jdix/pull/1299))

## [1.12.0](https://github.com/jdx/jdix/compare/jdix-v1.11.0...jdix-v1.12.0) - 2026-12-30

### Added

- *(build)* share relocated inputs between macOS builds ([#1266](https://github.com/jdx/jdix/pull/1266))

### Other

- *(deps)* update usage to v8 ([#1291](https://github.com/jdx/jdix/pull/1291))
- *(deps)* update jiff to 1 ([#1280](https://github.com/jdx/jdix/pull/1280))
- *(cli)* let the interrupt test's leftover process leave its group first ([#1270](https://github.com/jdx/jdix/pull/1270))

## [1.11.0](https://github.com/jdx/jdix/compare/jdix-v1.10.0...jdix-v1.11.0) - 2026-12-29

### Added

- *(nix-build)* end builds on macOS when jdix is interrupted ([#1258](https://github.com/jdx/jdix/pull/1258))
- *(cli)* suggest a similar name for a missing attribute ([#1262](https://github.com/jdx/jdix/pull/1262))
- *(cli)* say before a build which dependency can't be relocated ([#1245](https://github.com/jdx/jdix/pull/1245))

### Fixed

- *(gpu)* say what to do when no input is named nixpkgs ([#1264](https://github.com/jdx/jdix/pull/1264))
- *(mcp)* limit how many tool calls can wait ([#1260](https://github.com/jdx/jdix/pull/1260))
- *(run)* end the helper process when the program has ended ([#1251](https://github.com/jdx/jdix/pull/1251))
- *(mcp)* end a tool call that the client cancels ([#1247](https://github.com/jdx/jdix/pull/1247))
- *(gpu)* say what to do when Mesa can't be had ([#1242](https://github.com/jdx/jdix/pull/1242))

### Other

- let the overdue collection get its turn on every run ([#1261](https://github.com/jdx/jdix/pull/1261))
- make the daily Linux tests pass and go on after a failure ([#1241](https://github.com/jdx/jdix/pull/1241))

## [1.10.0](https://github.com/jdx/jdix/compare/jdix-v1.9.0...jdix-v1.10.0) - 2026-12-29

### Added

- polish library APIs and docs for mise integration ([#1237](https://github.com/jdx/jdix/pull/1237))

### Fixed

- *(env)* leave out a project's own NIX_STORE until it is trusted ([#1228](https://github.com/jdx/jdix/pull/1228))
- *(gpu)* tell Mesa's own files from the host's ([#1229](https://github.com/jdx/jdix/pull/1229))
- *(cli)* show an empty description of an app in ls --json ([#1227](https://github.com/jdx/jdix/pull/1227))
- *(gpu)* keep follows between the inputs of nixpkgs ([#1226](https://github.com/jdx/jdix/pull/1226))
- *(lock)* use a separate pin where an input declares follows ([#1224](https://github.com/jdx/jdix/pull/1224))
- *(cli)* let nixpkgs programs find the certificates of macOS ([#1223](https://github.com/jdx/jdix/pull/1223))
- *(shell)* keep an older version's shell if its files are only refused ([#1220](https://github.com/jdx/jdix/pull/1220))

### Other

- *(trust)* check variable names instead of substrings in agent env test ([#1238](https://github.com/jdx/jdix/pull/1238))

## [1.9.0](https://github.com/jdx/jdix/compare/jdix-v1.8.1...jdix-v1.9.0) - 2026-12-28

### Fixed

- *(nix-build)* use NixOS's Bubblewrap where /usr/bin/bwrap is missing ([#1212](https://github.com/jdx/jdix/pull/1212))
- *(flake)* open development shells where macOS labels every new file ([#1209](https://github.com/jdx/jdix/pull/1209))
- *(run)* say that a package has no program to run ([#1208](https://github.com/jdx/jdix/pull/1208))
- *(relocate)* start buildFHSEnv programs without a store in /nix ([#1202](https://github.com/jdx/jdix/pull/1202))
- *(flake)* use a finished build when the binary cache can't be reached ([#1201](https://github.com/jdx/jdix/pull/1201))

### Other

- *(flake)* keep a large project's source in a file, not in memory ([#1211](https://github.com/jdx/jdix/pull/1211))
- teach flake workflows with a tested Hello project and command chooser ([#1195](https://github.com/jdx/jdix/pull/1195))
- organize the jdix site around common developer tasks ([#1193](https://github.com/jdx/jdix/pull/1193))

## [1.8.1](https://github.com/jdx/jdix/compare/jdix-v1.8.0...jdix-v1.8.1) - 2026-12-27

### Fixed

- *(shell)* open an earlier version's shell when it can't be made again ([#1188](https://github.com/jdx/jdix/pull/1188))

## [1.8.0](https://github.com/jdx/jdix/compare/jdix-v1.7.0...jdix-v1.8.0) - 2026-12-27

### Fixed

- *(store)* install packages with the links to /usr of buildFHSEnv ([#1186](https://github.com/jdx/jdix/pull/1186))
- *(build)* ignore a derivation's TMP, TMPDIR, TEMP and TEMPDIR ([#1187](https://github.com/jdx/jdix/pull/1187))
- *(lock)* lock a Git checkout whose files Git converted ([#1180](https://github.com/jdx/jdix/pull/1180))
- *(flake)* name the file and line when a Git file is damaged ([#1178](https://github.com/jdx/jdix/pull/1178))
- *(flake)* call a checkout clean when Git converted its files ([#1169](https://github.com/jdx/jdix/pull/1169))
- *(jdix)* name a missing HOME in the error ([#1165](https://github.com/jdx/jdix/pull/1165))
- *(jdix)* suggest to raise only the soft limit for open files ([#1147](https://github.com/jdx/jdix/pull/1147))
- *(jdix-flake)* use fewer open files for many packages ([#1144](https://github.com/jdx/jdix/pull/1144))
- *(jdix-flake)* keep the downloads of a package that is built again ([#1140](https://github.com/jdx/jdix/pull/1140))
- *(trust)* check the directory behind a link, too ([#1137](https://github.com/jdx/jdix/pull/1137))
- *(jdix-flake)* keep the downloads of a dev shell that is set up again ([#1135](https://github.com/jdx/jdix/pull/1135))
- *(trust)* accept links to missing files inside the project ([#1133](https://github.com/jdx/jdix/pull/1133))
- *(flake)* name jdix lock when flake.lock lacks an input ([#1129](https://github.com/jdx/jdix/pull/1129))
- keep only the metadata of what is installed ([#1127](https://github.com/jdx/jdix/pull/1127))

### Other

- *(jdix)* run the command-line tests on macOS 15 ([#1175](https://github.com/jdx/jdix/pull/1175))
- *(jdix-flake)* share the signed inputs of macOS development shells ([#1149](https://github.com/jdx/jdix/pull/1149))
- *(jdix-flake)* check shared inputs once in an evaluation ([#1134](https://github.com/jdx/jdix/pull/1134))

## [1.7.0](https://github.com/jdx/jdix/compare/jdix-v1.6.0...jdix-v1.7.0) - 2026-12-26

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
- *(nix-build)* allow a flake input with 1,000,000 files and directories ([#1103](https://github.com/jdx/jdix/pull/1103))
- *(nix-eval)* allow as many nested calls as Nix ([#1104](https://github.com/jdx/jdix/pull/1104))

### Other

- release locks and new programs from other tests' processes ([#1119](https://github.com/jdx/jdix/pull/1119))
- run the tests that need a build sandbox on GitHub's runner ([#1097](https://github.com/jdx/jdix/pull/1097))
- test on ARM Linux once a day ([#1094](https://github.com/jdx/jdix/pull/1094))

## [1.6.0](https://github.com/jdx/jdix/compare/jdix-v1.5.0...jdix-v1.6.0) - 2026-12-25

### Added

- use a remote flake offline, and download it only when it changed ([#1086](https://github.com/jdx/jdix/pull/1086))
- *(nix-build)* let one downloaded flake input unpack to 3 GiB ([#1082](https://github.com/jdx/jdix/pull/1082))
- note when a local build was last used ([#1069](https://github.com/jdx/jdix/pull/1069))
- take finished downloads from earlier builds of a project ([#1063](https://github.com/jdx/jdix/pull/1063))
- build offline after an edit when every object is here ([#1058](https://github.com/jdx/jdix/pull/1058))
- share signed cache objects between local builds ([#1052](https://github.com/jdx/jdix/pull/1052))

### Fixed

- *(jdix)* keep the musl or glibc build in self-update ([#1092](https://github.com/jdx/jdix/pull/1092))
- *(nix-build)* let macOS builds without network list their own store directory ([#1085](https://github.com/jdx/jdix/pull/1085))
- *(flake)* let programs linked in a development shell find its libraries ([#1083](https://github.com/jdx/jdix/pull/1083))
- *(nix-build)* fetch an input again if its cached copy is damaged ([#1068](https://github.com/jdx/jdix/pull/1068))
- *(http)* report a refused thread instead of a panic ([#1075](https://github.com/jdx/jdix/pull/1075))
- escape control characters in derivation errors and flake output ([#1062](https://github.com/jdx/jdix/pull/1062))
- *(store)* keep a damaged object until its replacement is in place ([#1064](https://github.com/jdx/jdix/pull/1064))
- *(nix-build)* keep what flake.nix declares in the lock of an overridden input ([#1059](https://github.com/jdx/jdix/pull/1059))
- keep flake.lock key order and name the lock file in errors ([#1047](https://github.com/jdx/jdix/pull/1047))

### Other

- *(flake)* make repeated runs of remote flakes faster ([#1096](https://github.com/jdx/jdix/pull/1096))
- share the signed inputs of development shells instead of copying them ([#1079](https://github.com/jdx/jdix/pull/1079))
- share the signed dependencies of local builds instead of copying them ([#1071](https://github.com/jdx/jdix/pull/1071))

## [1.5.0](https://github.com/jdx/jdix/compare/jdix-v1.4.0...jdix-v1.5.0) - 2026-12-25

### Fixed

- *(nix-build)* keep private Go modules and the user's proxy in network builders ([#1040](https://github.com/jdx/jdix/pull/1040))
- *(nix-build)* say early what a builder with network access needs ([#1034](https://github.com/jdx/jdix/pull/1034))
- *(relocate)* keep the names of store paths, whose ends programs can share ([#1035](https://github.com/jdx/jdix/pull/1035))
- *(cli)* start builders with network access only for trusted projects in jdix env ([#1028](https://github.com/jdx/jdix/pull/1028))

### Other

- *(flake)* reuse saved evaluations that fetched pinned sources ([#1039](https://github.com/jdx/jdix/pull/1039))
- *(jdix)* reuse the relocated copy of a local build ([#1038](https://github.com/jdx/jdix/pull/1038))
- *(nix-build)* unpack large flake inputs in temporary files ([#1030](https://github.com/jdx/jdix/pull/1030))

## [1.4.0](https://github.com/jdx/jdix/compare/jdix-v1.3.0...jdix-v1.4.0) - 2026-12-24

### Added

- say how to repair a lock that disagrees with flake.nix ([#1001](https://github.com/jdx/jdix/pull/1001))
- *(cli)* accept --impure in the native commands that evaluate flakes ([#962](https://github.com/jdx/jdix/pull/962))
- *(cli)* let CI allow caches, and never trust past a damaged record ([#984](https://github.com/jdx/jdix/pull/984))
- *(cli)* add jdix check and jdix build --all ([#965](https://github.com/jdx/jdix/pull/965))
- *(cli)* supply Mesa to nixpkgs programs with --gpu ([#966](https://github.com/jdx/jdix/pull/966))
- *(cli)* get public Go modules without a question ([#983](https://github.com/jdx/jdix/pull/983))
- *(cli)* run a trusted project without a question about its hook ([#981](https://github.com/jdx/jdix/pull/981))
- *(cli)* add strict-trust and name the owner of another account's project ([#976](https://github.com/jdx/jdix/pull/976))
- *(cli)* record trusted, revoked and declined with jdix trust ([#975](https://github.com/jdx/jdix/pull/975))
- *(cli)* respect GOPRIVATE, GONOPROXY and GOPROXY for Go modules ([#972](https://github.com/jdx/jdix/pull/972))
- *(cli)* lock the flake above the current directory ([#970](https://github.com/jdx/jdix/pull/970))
- *(cli)* allow Go module fetches with go-proxy grants ([#958](https://github.com/jdx/jdix/pull/958))
- *(flake)* skip evaluation when a local flake is unchanged ([#915](https://github.com/jdx/jdix/pull/915))
- *(cli)* accept --override-input in dev, env, eval and ls ([#937](https://github.com/jdx/jdix/pull/937))
- *(jdix)* evaluate NixOS systems, and several installables at once ([#904](https://github.com/jdx/jdix/pull/904))
- *(nix-build)* evaluate flakes whose unused inputs cannot be fetched ([#803](https://github.com/jdx/jdix/pull/803))
- *(nix-build)* build independent derivations concurrently ([#906](https://github.com/jdx/jdix/pull/906))

### Fixed

- *(lock)* keep the entries of inputs that only outputs names ([#1005](https://github.com/jdx/jdix/pull/1005))
- *(nix-eval)* ignore the nixConfig of locked inputs ([#1004](https://github.com/jdx/jdix/pull/1004))
- *(cli)* refuse programs behind a package's system links in jdix x ([#999](https://github.com/jdx/jdix/pull/999))
- *(cli)* leave out shell functions from jdix env ([#973](https://github.com/jdx/jdix/pull/973))
- *(lock)* accept encoded URLs and extra slashes as Nix does ([#990](https://github.com/jdx/jdix/pull/990))
- *(cli)* never ask from a background process ([#989](https://github.com/jdx/jdix/pull/989))
- *(flake)* name the files and lock that Git does not track ([#967](https://github.com/jdx/jdix/pull/967))
- *(lock)* read and record pinned tarball and file inputs as Nix does ([#978](https://github.com/jdx/jdix/pull/978))
- *(cli)* leave out the variables of CI services in data-only shells ([#974](https://github.com/jdx/jdix/pull/974))
- *(cli)* leave out variables that steer jdix, mise, Nix or Go ([#968](https://github.com/jdx/jdix/pull/968))
- *(flake)* check every parameter of a flake reference ([#959](https://github.com/jdx/jdix/pull/959))
- *(flake)* use the flake that `dir` selects ([#946](https://github.com/jdx/jdix/pull/946))
- hide credentials of URLs in messages ([#944](https://github.com/jdx/jdix/pull/944))
- *(jdix)* leave code-bearing variables out of data-only shells ([#911](https://github.com/jdx/jdix/pull/911))

### Other

- *(cli)* keep the files of every CLI test in memory ([#1000](https://github.com/jdx/jdix/pull/1000))
- *(cli)* do not count requests of another test at the proxy ([#991](https://github.com/jdx/jdix/pull/991))
- *(cli)* stop the trust tests from waiting for the disk ([#993](https://github.com/jdx/jdix/pull/993))
- *(cli)* match the new warning about a flake's caches ([#987](https://github.com/jdx/jdix/pull/987))
- *(jdix)* use mimalloc and optimize release binaries with LTO and PGO ([#925](https://github.com/jdx/jdix/pull/925))

## [1.3.0](https://github.com/jdx/jdix/compare/jdix-v1.2.0...jdix-v1.3.0) - 2026-12-23

### Fixed

- *(nix-build)* refuse local inputs that a downloaded flake names ([#901](https://github.com/jdx/jdix/pull/901))

## [1.2.0](https://github.com/jdx/jdix/compare/jdix-v1.1.0...jdix-v1.2.0) - 2026-12-23

### Added

- *(nix)* substitute locked nixpkgs store paths from a binary cache ([#766](https://github.com/jdx/jdix/pull/766))

### Fixed

- *(deps)* update gix to 0.91 to pick up the .git protection fix ([#718](https://github.com/jdx/jdix/pull/718))

## [1.1.0](https://github.com/jdx/jdix/compare/jdix-v1.0.0...jdix-v1.1.0) - 2026-12-20

### Added

- *(gc)* add opportunistic automatic garbage collection ([#705](https://github.com/jdx/jdix/pull/705))

## [1.0.0](https://github.com/jdx/jdix/compare/jdix-v0.0.4...jdix-v1.0.0) - 2026-12-20

### Added

- *(jdix)* port jdx.dev CLI features, completions, effects, schema, self-update, and MCP ([#691](https://github.com/jdx/jdix/pull/691))
- *(flake)* support remote flake installables and built-in nixpkgs alias ([#663](https://github.com/jdx/jdix/pull/663))
- *(flake)* build locally on offline cache miss when sources are cached ([#671](https://github.com/jdx/jdix/pull/671))
- *(flake,cli)* add explicit store forget-receipt command ([#569](https://github.com/jdx/jdix/pull/569)) ([#657](https://github.com/jdx/jdix/pull/657))
- *(eval,flake,cli)* honor --impure (builtins.getEnv) in evaluating flake commands ([#659](https://github.com/jdx/jdix/pull/659))
- *(cli)* adopt usage-config settings and jdix config subcommands ([#634](https://github.com/jdx/jdix/pull/634))
- *(flake)* scope access-tokens to exact matching hosts ([#630](https://github.com/jdx/jdix/pull/630))
- *(nix-eval)* evaluate locked generic git and git+file inputs ([#629](https://github.com/jdx/jdix/pull/629))
- *(nix-eval)* resolve relative paths and imports lazily in eval --file ([#624](https://github.com/jdx/jdix/pull/624))
- *(jdix,nix-build,flake)* pass --cores / cores to builders as NIX_BUILD_CORES ([#618](https://github.com/jdx/jdix/pull/618))
- *(nix-build)* supply fetched flake input trees during closure planning ([#581](https://github.com/jdx/jdix/pull/581))

### Fixed

- *(deps)* update base64, sha1, and sha2 ([#678](https://github.com/jdx/jdix/pull/678))

## [0.0.4](https://github.com/jdx/jdix/compare/jdix-v0.0.0...jdix-v0.0.4) - 2026-12-20

### Added

- show progress for fetches, substitution, builds, evaluation and store work ([#571](https://github.com/jdx/jdix/pull/571))
- *(ui)* share prompts and progress across the CLIs with demand and clx ([#551](https://github.com/jdx/jdix/pull/551))
- *(jdix)* native CLI and Nix 2.36 shim over a shared flake layer ([#523](https://github.com/jdx/jdix/pull/523))
