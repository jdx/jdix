# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.14.0](https://github.com/jdx/jdix/compare/jdix-nix-build-v1.13.0...jdix-nix-build-v1.14.0) - 2026-12-31

### Added

- *(nix-build)* allow 6 GiB of flake inputs in files and keep disk space free ([#1314](https://github.com/jdx/jdix/pull/1314))

### Other

- delete the temporary folders of the tests ([#1323](https://github.com/jdx/jdix/pull/1323))
- *(scoreboard)* correct Nix's results and measure jdix 1.12.0 ([#1317](https://github.com/jdx/jdix/pull/1317))
- *(nix-build)* signal only a process group that is entirely root's ([#1313](https://github.com/jdx/jdix/pull/1313))

## [1.13.0](https://github.com/jdx/jdix/compare/jdix-nix-build-v1.12.0...jdix-nix-build-v1.13.0) - 2026-12-31

### Added

- *(nix-build)* restore a local build receipt after an edit that no derivation depends on ([#1308](https://github.com/jdx/jdix/pull/1308))

### Fixed

- *(nix-eval)* record when a flake sees that its tree has no Git revision ([#1311](https://github.com/jdx/jdix/pull/1311))
- *(nix-build)* remove the markers that killed macOS builds left in /tmp ([#1304](https://github.com/jdx/jdix/pull/1304))
- *(nix-build)* give Linux builds a process group of their own ([#1302](https://github.com/jdx/jdix/pull/1302))

## [1.12.0](https://github.com/jdx/jdix/compare/jdix-nix-build-v1.11.0...jdix-nix-build-v1.12.0) - 2026-12-30

### Added

- *(nix-build)* tell a failed shell setup from errors before it ([#1298](https://github.com/jdx/jdix/pull/1298))
- *(nix-build)* capture a shell whose signed inputs are shared ([#1297](https://github.com/jdx/jdix/pull/1297))
- *(progress)* report the rest of long build output lines ([#1275](https://github.com/jdx/jdix/pull/1275))
- *(build)* share relocated inputs between macOS builds ([#1266](https://github.com/jdx/jdix/pull/1266))

### Fixed

- *(build)* keep include paths that macOS builds spell through /private/tmp ([#1296](https://github.com/jdx/jdix/pull/1296))
- *(build)* stop waiting on macOS for an input that is already replaced ([#1288](https://github.com/jdx/jdix/pull/1288))
- *(develop)* name the relocated inputs in a captured shell's hook ([#1267](https://github.com/jdx/jdix/pull/1267))

### Other

- *(deps)* update lzma-rust2 to 0.27 ([#1281](https://github.com/jdx/jdix/pull/1281))

## [1.11.0](https://github.com/jdx/jdix/compare/jdix-nix-build-v1.10.0...jdix-nix-build-v1.11.0) - 2026-12-29

### Added

- *(nixpkgs)* download Go modules as a package's patches list them ([#1259](https://github.com/jdx/jdix/pull/1259))
- *(nix-build)* end builds on macOS when jdix is interrupted ([#1258](https://github.com/jdx/jdix/pull/1258))
- *(cli)* suggest a similar name for a missing attribute ([#1262](https://github.com/jdx/jdix/pull/1262))
- *(cli)* say before a build which dependency can't be relocated ([#1245](https://github.com/jdx/jdix/pull/1245))

### Fixed

- *(eval)* name the user's own flake line for a missing attribute ([#1248](https://github.com/jdx/jdix/pull/1248))

### Other

- *(nix-build)* measure the memory for long input names in a separate process ([#1240](https://github.com/jdx/jdix/pull/1240))

## [1.10.0](https://github.com/jdx/jdix/compare/jdix-nix-build-v1.9.0...jdix-nix-build-v1.10.0) - 2026-12-29

### Added

- polish library APIs and docs for mise integration ([#1237](https://github.com/jdx/jdix/pull/1237))
- *(deps)* feature-gate brew, conda, and nix-runtime for slimmer embedding ([#1236](https://github.com/jdx/jdix/pull/1236))

### Fixed

- *(dev)* notice too much setup output after the shell has ended ([#1231](https://github.com/jdx/jdix/pull/1231))
- *(eval)* allow projects 17% more evaluation work ([#1225](https://github.com/jdx/jdix/pull/1225))
- *(lock)* use a separate pin where an input declares follows ([#1224](https://github.com/jdx/jdix/pull/1224))
- *(dev)* limit what the setup of a shell can leave ([#1221](https://github.com/jdx/jdix/pull/1221))

### Other

- *(nix-build)* read the whole device list on macOS ([#1219](https://github.com/jdx/jdix/pull/1219))
- *(store)* say that direct reads of a NAR file are not checked ([#1218](https://github.com/jdx/jdix/pull/1218))
- *(store)* hash and index a large source while it is written ([#1216](https://github.com/jdx/jdix/pull/1216))

## [1.9.0](https://github.com/jdx/jdix/compare/jdix-nix-build-v1.8.1...jdix-nix-build-v1.9.0) - 2026-12-28

### Added

- *(nix-build)* capture a shell from inputs that can't be reused later ([#1210](https://github.com/jdx/jdix/pull/1210))
- *(build)* support builtin:fetchurl and builtin:unpack-channel ([#1207](https://github.com/jdx/jdix/pull/1207))
- support asking for failed checks and for missing offline inputs ([#1198](https://github.com/jdx/jdix/pull/1198))

### Fixed

- *(nix-build)* use NixOS's Bubblewrap where /usr/bin/bwrap is missing ([#1212](https://github.com/jdx/jdix/pull/1212))
- *(flake)* open development shells where macOS labels every new file ([#1209](https://github.com/jdx/jdix/pull/1209))
- *(run)* say that a package has no program to run ([#1208](https://github.com/jdx/jdix/pull/1208))
- *(relocate)* start buildFHSEnv programs without a store in /nix ([#1202](https://github.com/jdx/jdix/pull/1202))
- *(nix-build)* leave empty rpath entries in captured flags alone ([#1200](https://github.com/jdx/jdix/pull/1200))
- *(nix-build)* let compilers link in captured development shells ([#1197](https://github.com/jdx/jdix/pull/1197))

### Other

- *(nix-build)* move a read-only store directory on macOS 15 too ([#1214](https://github.com/jdx/jdix/pull/1214))
- *(flake)* keep a large project's source in a file, not in memory ([#1211](https://github.com/jdx/jdix/pull/1211))

## [1.8.1](https://github.com/jdx/jdix/compare/jdix-nix-build-v1.8.0...jdix-nix-build-v1.8.1) - 2026-12-27

### Fixed

- *(shell)* open an earlier version's shell when it can't be made again ([#1188](https://github.com/jdx/jdix/pull/1188))

## [1.8.0](https://github.com/jdx/jdix/compare/jdix-nix-build-v1.7.0...jdix-nix-build-v1.8.0) - 2026-12-27

### Fixed

- *(store)* install packages with the links to /usr of buildFHSEnv ([#1186](https://github.com/jdx/jdix/pull/1186))
- *(build)* ignore a derivation's TMP, TMPDIR, TEMP and TEMPDIR ([#1187](https://github.com/jdx/jdix/pull/1187))
- *(store)* install packages with BlueZ's links to /etc/bluetooth ([#1181](https://github.com/jdx/jdix/pull/1181))
- *(lock)* lock a Git checkout whose files Git converted ([#1180](https://github.com/jdx/jdix/pull/1180))
- *(flake)* name the file and line when a Git file is damaged ([#1178](https://github.com/jdx/jdix/pull/1178))
- *(nix-build)* hide home directories and other volumes from macOS builds ([#1174](https://github.com/jdx/jdix/pull/1174))
- *(nix-build)* refuse two system calls that tell macOS builds file paths ([#1161](https://github.com/jdx/jdix/pull/1161))
- *(nix-build)* let macOS builds see that a file in /etc is missing ([#1152](https://github.com/jdx/jdix/pull/1152))
- *(nix-build)* let macOS builds use /dev/stdin, /dev/stdout and /dev/stderr ([#1141](https://github.com/jdx/jdix/pull/1141))
- *(flake)* name jdix lock when flake.lock lacks an input ([#1129](https://github.com/jdx/jdix/pull/1129))
- keep only the metadata of what is installed ([#1127](https://github.com/jdx/jdix/pull/1127))

### Other

- *(nix-build)* run the build sandbox tests on macOS 15 ([#1173](https://github.com/jdx/jdix/pull/1173))
- update the Linux scoreboard to jdix 1.7.0 ([#1158](https://github.com/jdx/jdix/pull/1158))
- *(jdix-flake)* share the signed inputs of macOS development shells ([#1149](https://github.com/jdx/jdix/pull/1149))
- *(jdix-flake)* check shared inputs once in an evaluation ([#1134](https://github.com/jdx/jdix/pull/1134))

## [1.7.0](https://github.com/jdx/jdix/compare/jdix-nix-build-v1.6.0...jdix-nix-build-v1.7.0) - 2026-12-26

### Added

- *(jdix-flake)* share large inputs between builds during evaluation ([#1114](https://github.com/jdx/jdix/pull/1114))
- use finished results without waiting for another build ([#1107](https://github.com/jdx/jdix/pull/1107))
- *(jdix)* build what evaluation reads ([#1105](https://github.com/jdx/jdix/pull/1105))
- *(flake)* open development shells on macOS ([#1099](https://github.com/jdx/jdix/pull/1099))

### Fixed

- check what a cache has for a fixed output before it is installed ([#1125](https://github.com/jdx/jdix/pull/1125))
- use the source of a fixed output in more cases when a cache fails ([#1122](https://github.com/jdx/jdix/pull/1122))
- take a fixed output that is asked for itself from the binary cache ([#1116](https://github.com/jdx/jdix/pull/1116))
- *(nix-build)* build with thousands of inputs on macOS ([#1106](https://github.com/jdx/jdix/pull/1106))
- hide more parameters in flake references and return an error for an unreadable source ([#1113](https://github.com/jdx/jdix/pull/1113))
- *(nix-build)* build again if macOS cleaned /tmp meanwhile ([#1109](https://github.com/jdx/jdix/pull/1109))
- *(nix-build)* allow a flake input with 1,000,000 files and directories ([#1103](https://github.com/jdx/jdix/pull/1103))
- *(nix-eval)* allow as many nested calls as Nix ([#1104](https://github.com/jdx/jdix/pull/1104))
- *(nix-build)* name the missing directory for large project copies ([#1093](https://github.com/jdx/jdix/pull/1093))

### Other

- *(real-flakes)* update the macOS scoreboard ([#1120](https://github.com/jdx/jdix/pull/1120))
- run the tests that need a build sandbox on GitHub's runner ([#1097](https://github.com/jdx/jdix/pull/1097))

## [1.6.0](https://github.com/jdx/jdix/compare/jdix-nix-build-v1.5.0...jdix-nix-build-v1.6.0) - 2026-12-25

### Added

- use a remote flake offline, and download it only when it changed ([#1086](https://github.com/jdx/jdix/pull/1086))
- *(nix-build)* let one downloaded flake input unpack to 3 GiB ([#1082](https://github.com/jdx/jdix/pull/1082))
- take finished downloads from earlier builds of a project ([#1063](https://github.com/jdx/jdix/pull/1063))
- build offline after an edit when every object is here ([#1058](https://github.com/jdx/jdix/pull/1058))
- share signed cache objects between local builds ([#1052](https://github.com/jdx/jdix/pull/1052))

### Fixed

- *(nix-build)* show macOS builds only their own processes ([#1090](https://github.com/jdx/jdix/pull/1090))
- *(nix-build)* let macOS builds without network list their own store directory ([#1085](https://github.com/jdx/jdix/pull/1085))
- *(nix-build)* run the setup of a development shell in its own sandbox ([#1077](https://github.com/jdx/jdix/pull/1077))
- *(nix-build)* don't wait for a macOS store directory that is gone ([#1072](https://github.com/jdx/jdix/pull/1072))
- *(nix-build)* fetch an input again if its cached copy is damaged ([#1068](https://github.com/jdx/jdix/pull/1068))
- limit the memory for the input names of a flake ([#1070](https://github.com/jdx/jdix/pull/1070))
- *(nix-build)* let macOS builds without network list /private and /tmp ([#1066](https://github.com/jdx/jdix/pull/1066))
- escape control characters in derivation errors and flake output ([#1062](https://github.com/jdx/jdix/pull/1062))
- *(nix-build)* keep what flake.nix declares in the lock of an overridden input ([#1059](https://github.com/jdx/jdix/pull/1059))
- *(nix-build)* mount device files read-only in the sandbox ([#1053](https://github.com/jdx/jdix/pull/1053))
- keep flake.lock key order and name the lock file in errors ([#1047](https://github.com/jdx/jdix/pull/1047))

### Other

- *(flake)* make repeated runs of remote flakes faster ([#1096](https://github.com/jdx/jdix/pull/1096))
- *(sources)* unpack an input archive while it downloads ([#1089](https://github.com/jdx/jdix/pull/1089))
- *(nix-build)* keep two tests independent of what runs beside them ([#1081](https://github.com/jdx/jdix/pull/1081))
- share the signed inputs of development shells instead of copying them ([#1079](https://github.com/jdx/jdix/pull/1079))
- share the signed dependencies of local builds instead of copying them ([#1071](https://github.com/jdx/jdix/pull/1071))
- *(nix-build)* plan flake inputs from their files ([#1051](https://github.com/jdx/jdix/pull/1051))

## [1.5.0](https://github.com/jdx/jdix/compare/jdix-nix-build-v1.4.0...jdix-nix-build-v1.5.0) - 2026-12-25

### Added

- *(build)* run the builder of fixed outputs that jdix cannot fetch ([#1002](https://github.com/jdx/jdix/pull/1002))

### Fixed

- *(nix-build)* let builders write to pipes ([#1055](https://github.com/jdx/jdix/pull/1055))
- *(store)* install packages with systemd's link to /etc/environment ([#1046](https://github.com/jdx/jdix/pull/1046))
- *(nix-build)* run the measured Yarn 3 fetchers behind a proxy ([#1044](https://github.com/jdx/jdix/pull/1044))
- *(nix-build)* keep local builds that 1.4.0 made with its own fetchers ([#1042](https://github.com/jdx/jdix/pull/1042))
- *(nix-build)* build ordinary derivations that list impureEnvVars ([#1043](https://github.com/jdx/jdix/pull/1043))
- *(nix-build)* keep private Go modules and the user's proxy in network builders ([#1040](https://github.com/jdx/jdix/pull/1040))
- *(nix-build)* keep network builders on Linux away from this machine ([#1036](https://github.com/jdx/jdix/pull/1036))
- *(nix-build)* say early what a builder with network access needs ([#1034](https://github.com/jdx/jdix/pull/1034))
- *(relocate)* keep the names of store paths, whose ends programs can share ([#1035](https://github.com/jdx/jdix/pull/1035))
- *(nix-build)* give fixed-output builders on macOS only TCP over IPv4 ([#1032](https://github.com/jdx/jdix/pull/1032))
- *(store)* install packages on macOS 15 ([#1033](https://github.com/jdx/jdix/pull/1033))
- *(cli)* start builders with network access only for trusted projects in jdix env ([#1028](https://github.com/jdx/jdix/pull/1028))
- *(nix-runtime)* start Bubblewrap with only the descriptors it needs ([#1022](https://github.com/jdx/jdix/pull/1022))
- *(nix-build)* set a build's umask on hosts without /bin/sh ([#1018](https://github.com/jdx/jdix/pull/1018))
- *(nix-build)* refuse the system calls that Nix refuses to builders ([#1017](https://github.com/jdx/jdix/pull/1017))

### Other

- *(flake)* reuse saved evaluations that fetched pinned sources ([#1039](https://github.com/jdx/jdix/pull/1039))
- *(nix-build)* build the child process helper of the unit tests only on Linux ([#1045](https://github.com/jdx/jdix/pull/1045))
- *(jdix)* reuse the relocated copy of a local build ([#1038](https://github.com/jdx/jdix/pull/1038))
- *(nix-build)* unpack large flake inputs in temporary files ([#1030](https://github.com/jdx/jdix/pull/1030))
- *(real-flakes)* refresh the Linux scoreboard for jdix 1.4.0 ([#1029](https://github.com/jdx/jdix/pull/1029))
- *(flake)* share the dev shell record between Linux and macOS ([#1027](https://github.com/jdx/jdix/pull/1027))
- *(nix-build)* compile the sandbox tests again ([#1026](https://github.com/jdx/jdix/pull/1026))
- *(build)* fetch npm, pnpm, Yarn Berry and Composer dependencies with their own builders ([#1006](https://github.com/jdx/jdix/pull/1006))

## [1.4.0](https://github.com/jdx/jdix/compare/jdix-nix-build-v1.3.0...jdix-nix-build-v1.4.0) - 2026-12-24

### Added

- say how to repair a lock that disagrees with flake.nix ([#1001](https://github.com/jdx/jdix/pull/1001))
- *(nix-build)* lock tarballs to the server's immutable link ([#964](https://github.com/jdx/jdix/pull/964))
- *(cli)* add jdix check and jdix build --all ([#965](https://github.com/jdx/jdix/pull/965))
- *(cli)* get public Go modules without a question ([#983](https://github.com/jdx/jdix/pull/983))
- *(cli)* respect GOPRIVATE, GONOPROXY and GOPROXY for Go modules ([#972](https://github.com/jdx/jdix/pull/972))
- *(cli)* allow Go module fetches with go-proxy grants ([#958](https://github.com/jdx/jdix/pull/958))
- *(nix-build)* lock inputs at relative paths ([#951](https://github.com/jdx/jdix/pull/951))
- *(nix-build)* repack GitHub archives in fetchPnpmDeps ([#949](https://github.com/jdx/jdix/pull/949))
- *(flake)* skip evaluation when a local flake is unchanged ([#915](https://github.com/jdx/jdix/pull/915))
- *(nix-build)* realize fetchPnpmDeps with pnpm 12 natively ([#939](https://github.com/jdx/jdix/pull/939))
- *(nix-build)* fetch Go modules for proxyVendor ([#935](https://github.com/jdx/jdix/pull/935))
- *(nix-build)* fetch the dependencies of SwiftPM projects natively ([#846](https://github.com/jdx/jdix/pull/846))
- *(nix-build)* vendor Go modules for older nixpkgs ([#933](https://github.com/jdx/jdix/pull/933))
- *(nix-build)* vendor Composer packages at branch versions ([#849](https://github.com/jdx/jdix/pull/849))
- *(nix-build)* realize fetchPnpmDeps with pnpm 11 natively ([#848](https://github.com/jdx/jdix/pull/848))
- *(nix-build)* support every form of fetchCargoVendor's staging derivation ([#927](https://github.com/jdx/jdix/pull/927))
- *(nix-build)* fetch the dependencies of Mix projects natively ([#833](https://github.com/jdx/jdix/pull/833))
- *(nix-build)* vendor Go modules natively ([#831](https://github.com/jdx/jdix/pull/831))
- *(nix-build)* read pnpm lockfiles that follow pnpm's own document ([#922](https://github.com/jdx/jdix/pull/922))
- *(nix-build)* evaluate flakes whose unused inputs cannot be fetched ([#803](https://github.com/jdx/jdix/pull/803))
- *(nix-build)* build independent derivations concurrently ([#906](https://github.com/jdx/jdix/pull/906))

### Fixed

- *(nix-build)* make the directories of built outputs read-only like Nix ([#1011](https://github.com/jdx/jdix/pull/1011))
- *(lock)* keep the entries of inputs that only outputs names ([#1005](https://github.com/jdx/jdix/pull/1005))
- *(nix-build)* give the sandbox's directories the modes Nix gives them ([#997](https://github.com/jdx/jdix/pull/997))
- *(lock)* accept encoded URLs and extra slashes as Nix does ([#990](https://github.com/jdx/jdix/pull/990))
- *(nix-build)* accept the links of printing, resolved and NVIDIA in NixOS ([#996](https://github.com/jdx/jdix/pull/996))
- *(flake)* name the files and lock that Git does not track ([#967](https://github.com/jdx/jdix/pull/967))
- *(lock)* read and record pinned tarball and file inputs as Nix does ([#978](https://github.com/jdx/jdix/pull/978))
- *(nix-build)* accept the links of NixOS systems in build outputs ([#969](https://github.com/jdx/jdix/pull/969))
- *(flake)* check every parameter of a flake reference ([#959](https://github.com/jdx/jdix/pull/959))
- *(nix-build)* end a sandbox whose jdix died during its setup on Linux ([#955](https://github.com/jdx/jdix/pull/955))
- *(nix-build)* accept links to /dev/null in build outputs ([#960](https://github.com/jdx/jdix/pull/960))
- *(nix-build)* count a process whose main thread has exited ([#948](https://github.com/jdx/jdix/pull/948))
- *(nix-build)* run sandboxes with thousands of store paths on Linux ([#947](https://github.com/jdx/jdix/pull/947))
- hide credentials of URLs in messages ([#944](https://github.com/jdx/jdix/pull/944))
- *(nix-build)* try another recipe when one refuses its input ([#942](https://github.com/jdx/jdix/pull/942))
- *(nix-build)* let sudo run next to an unsandboxed build ([#940](https://github.com/jdx/jdix/pull/940))
- *(nix-build)* keep overrides and relative parents when locking ([#936](https://github.com/jdx/jdix/pull/936))
- *(nix-build)* normalize fetchpatch2 patches as patchutils 0.4.2 does ([#928](https://github.com/jdx/jdix/pull/928))
- *(nix-build)* rename a pnpm function so that main compiles again ([#931](https://github.com/jdx/jdix/pull/931))
- *(nix-build)* accept plain attributes that start with two underscores ([#930](https://github.com/jdx/jdix/pull/930))
- *(nix-build)* read a fetcher's src that ends in a slash ([#929](https://github.com/jdx/jdix/pull/929))
- *(nix-build)* bound the work of native fetchers ([#917](https://github.com/jdx/jdix/pull/917))

### Other

- *(nix-build)* hold a sandbox still while the watcher tests kill jdix ([#998](https://github.com/jdx/jdix/pull/998))
- *(nix-build)* start builds with hundreds of store paths faster on Linux ([#988](https://github.com/jdx/jdix/pull/988))
- *(nix-build)* repeat the kernel's lookup of a chain of 40 links ([#986](https://github.com/jdx/jdix/pull/986))
- *(nix-build)* list a sandbox's processes without starting one ([#982](https://github.com/jdx/jdix/pull/982))
- *(nix-build)* start the shared lock test's child without a PATH search ([#979](https://github.com/jdx/jdix/pull/979))
- *(nix-build)* ignore other programs' mounts in the view test ([#952](https://github.com/jdx/jdix/pull/952))
- *(nix-build)* audit outputs with many files faster ([#924](https://github.com/jdx/jdix/pull/924))
- *(real-flakes)* use smoke commands that the programs accept ([#941](https://github.com/jdx/jdix/pull/941))
- *(nix-build)* delete the build directory beside the output audit ([#926](https://github.com/jdx/jdix/pull/926))
- *(store)* install registry closures concurrently and in batches ([#914](https://github.com/jdx/jdix/pull/914))
- *(real-flakes)* refresh the aarch64-darwin scoreboard ([#932](https://github.com/jdx/jdix/pull/932))

## [1.3.0](https://github.com/jdx/jdix/compare/jdix-nix-build-v1.2.0...jdix-nix-build-v1.3.0) - 2026-12-23

### Added

- *(nix-build)* fetch Composer vendor directories natively ([#830](https://github.com/jdx/jdix/pull/830))

### Fixed

- *(nix-build)* refuse local inputs that a downloaded flake names ([#901](https://github.com/jdx/jdix/pull/901))
- *(nix-eval)* ignore extra slashes in a forge URL's path ([#910](https://github.com/jdx/jdix/pull/910))
- *(nix-build)* lock flakes whose outputs contain path literals ([#902](https://github.com/jdx/jdix/pull/902))

## [1.2.0](https://github.com/jdx/jdix/compare/jdix-nix-build-v1.1.0...jdix-nix-build-v1.2.0) - 2026-12-23

### Added

- *(nix-eval)* accept store-path locks under nixpkgs channel names ([#892](https://github.com/jdx/jdix/pull/892))
- *(nix-build)* realize fetchNupkg without its signature natively ([#775](https://github.com/jdx/jdix/pull/775))
- *(nix-build)* realize mkComposerRepository natively ([#774](https://github.com/jdx/jdix/pull/774))
- *(nix-eval)* accept escaped hash characters in tarball URLs ([#825](https://github.com/jdx/jdix/pull/825))
- *(nix-eval)* accept file inputs from any HTTPS host ([#796](https://github.com/jdx/jdix/pull/796))
- *(nix-build)* realize fetchYarnBerryDeps natively ([#762](https://github.com/jdx/jdix/pull/762))
- *(nix-eval)* accept a channel name locked to its own release archive ([#888](https://github.com/jdx/jdix/pull/888))
- *(nix-build)* realize fetchPnpmDeps natively ([#755](https://github.com/jdx/jdix/pull/755))
- *(nix-build)* fetch Yarn 1 dependencies of fetchYarnDeps ([#866](https://github.com/jdx/jdix/pull/866))
- *(nix-eval)* accept tarball locks that repeat the declared URL ([#883](https://github.com/jdx/jdix/pull/883))
- *(nix-build)* recognize the fetchpatch scripts of older nixpkgs ([#877](https://github.com/jdx/jdix/pull/877))
- *(nix-eval)* accept tarball inputs locked to an immutable link ([#878](https://github.com/jdx/jdix/pull/878))
- *(nix-build)* recognize fetchzip scripts of older nixpkgs ([#873](https://github.com/jdx/jdix/pull/873))
- *(nix)* apply inputs.self options only to Git trees ([#806](https://github.com/jdx/jdix/pull/806))
- *(eval)* select directories in locked git inputs ([#826](https://github.com/jdx/jdix/pull/826))
- *(nix-eval)* bind relative path inputs to their flake's verified tree ([#763](https://github.com/jdx/jdix/pull/763))
- *(nix-build)* support .zip files in fetchzip ([#836](https://github.com/jdx/jdix/pull/836))
- *(nix-eval)* read files in the closure of a built output ([#844](https://github.com/jdx/jdix/pull/844))
- *(nix-build)* accept the system features Nix grants by default ([#768](https://github.com/jdx/jdix/pull/768))
- *(nix)* substitute locked nixpkgs store paths from a binary cache ([#766](https://github.com/jdx/jdix/pull/766))
- *(nix-build)* support exportReferencesGraph ([#821](https://github.com/jdx/jdix/pull/821))
- *(nix-build)* accept the fetchgit preFetch of zon2nix ([#852](https://github.com/jdx/jdix/pull/852))
- *(build)* build i686-linux derivations on x86_64 Linux ([#838](https://github.com/jdx/jdix/pull/838))
- *(nix-build)* support fetchgit without structured attributes ([#812](https://github.com/jdx/jdix/pull/812))
- *(build)* accept nixpkgs' TeX Live attributes ([#843](https://github.com/jdx/jdix/pull/843))
- *(store)* unpack bzip2-compressed source tarballs ([#834](https://github.com/jdx/jdix/pull/834))
- *(nix-eval)* accept the small and Darwin channels of a stable release ([#818](https://github.com/jdx/jdix/pull/818))
- *(nix-build)* realize fetchNpmDeps natively ([#746](https://github.com/jdx/jdix/pull/746))
- *(nix-eval)* support builtins.trace ([#788](https://github.com/jdx/jdix/pull/788))
- *(relocate)* stream files over 512 MiB into a prefix ([#743](https://github.com/jdx/jdix/pull/743))
- *(nix-eval)* support builtins.fetchGit with submodules ([#741](https://github.com/jdx/jdix/pull/741))
- *(nix-build)* enforce allowedReferences and allowedRequisites on ordinary derivations ([#742](https://github.com/jdx/jdix/pull/742))
- *(nix)* support submodules and multi-option queries on locked git inputs ([#738](https://github.com/jdx/jdix/pull/738))
- *(nix-eval)* support locked release tarballs, github archives without lastModified, and raw.githubusercontent.com JSON files ([#733](https://github.com/jdx/jdix/pull/733))
- *(nix)* support `type = "sourcehut"` locked flake inputs ([#732](https://github.com/jdx/jdix/pull/732))
- *(nix-build)* support .gitattributes eol=crlf in fetchgit checkouts ([#727](https://github.com/jdx/jdix/pull/727))
- *(nix-eval,nix-build)* preserve and stage builtins.toFile generated texts ([#725](https://github.com/jdx/jdix/pull/725))
- *(relocate)* raise per-file input limit to 512 MiB ([#730](https://github.com/jdx/jdix/pull/730))
- *(store,eval)* support sha1 and md5 fixed-output hashes ([#722](https://github.com/jdx/jdix/pull/722))
- *(nix-build)* support fetch-from-pypi.sh fixed outputs ([#717](https://github.com/jdx/jdix/pull/717))
- *(nix-build)* support __structuredAttrs in fetchCargoVendor staging ([#715](https://github.com/jdx/jdix/pull/715))

### Fixed

- *(nix-build)* do not follow links to a mirrors list or out of a worktree ([#899](https://github.com/jdx/jdix/pull/899))
- *(nix-build)* read mirror lists from NixOS 24.05 to 25.11 writeText ([#882](https://github.com/jdx/jdix/pull/882))
- *(nix-build)* keep timestamps in fetchpatch file headers ([#884](https://github.com/jdx/jdix/pull/884))
- *(nix-build)* accept the older zig2nix fetch script ([#875](https://github.com/jdx/jdix/pull/875))
- *(store)* let captured outputs hold more link text ([#874](https://github.com/jdx/jdix/pull/874))
- *(nix-eval)* accept flake directories with extra slashes ([#872](https://github.com/jdx/jdix/pull/872))
- *(http)* retry temporary download errors ([#868](https://github.com/jdx/jdix/pull/868))
- *(nix-eval)* accept an empty output hash with an explicit algorithm ([#865](https://github.com/jdx/jdix/pull/865))
- *(nix-build)* accept a cargo-vendor src inside a store object ([#859](https://github.com/jdx/jdix/pull/859))
- *(nix-eval)* ignore slashes after a github URL's path ([#765](https://github.com/jdx/jdix/pull/765))
- *(relocate)* rename the store directory where scripts name it alone ([#779](https://github.com/jdx/jdix/pull/779))
- *(nix-build)* key saved activations by modification time and lock override ([#857](https://github.com/jdx/jdix/pull/857))
- *(nix-eval)* ignore other top-level attributes of a locked input ([#793](https://github.com/jdx/jdix/pull/793))
- *(nix-eval)* accept a child's follows path that its parent replaces ([#750](https://github.com/jdx/jdix/pull/750))
- *(nix-eval)* accept channel archive URLs that repeat the locked revision ([#800](https://github.com/jdx/jdix/pull/800))
- *(nix-build)* satisfy Clippy's drop_non_drop lint on macOS ([#855](https://github.com/jdx/jdix/pull/855))
- *(develop)* find sh in macOS dev shells ([#784](https://github.com/jdx/jdix/pull/784))
- *(nix-eval)* accept the null device as an empty file input ([#782](https://github.com/jdx/jdix/pull/782))
- *(nix-build)* follow a redirected git repository for the POSTs ([#795](https://github.com/jdx/jdix/pull/795))
- *(nix-eval)* ignore stale follows overrides that rename an input ([#756](https://github.com/jdx/jdix/pull/756))
- *(nix-eval)* accept dated, qualified and slashed GitHub refs in locked inputs ([#764](https://github.com/jdx/jdix/pull/764))
- *(build)* accept outputs their owner cannot write to ([#841](https://github.com/jdx/jdix/pull/841))
- *(real-flakes)* leave quoted source out of stored errors ([#811](https://github.com/jdx/jdix/pull/811))
- *(nix-eval)* accept every source form in a replaced input ([#798](https://github.com/jdx/jdix/pull/798))
- *(nix-eval)* accept the full spellings of an indirect input ([#792](https://github.com/jdx/jdix/pull/792))
- *(nix-build)* pass a derivation's HOME to its store build ([#781](https://github.com/jdx/jdix/pull/781))
- *(nix-eval)* accept a directory and a ref in one forge URL query ([#769](https://github.com/jdx/jdix/pull/769))
- *(nix-build)* wait for processes a macOS shell left writing ([#760](https://github.com/jdx/jdix/pull/760))
- *(nix-eval)* accept GitHub names that differ in case within a lock node ([#749](https://github.com/jdx/jdix/pull/749))
- *(nix-build)* derive the macOS signal rule from observed behavior ([#810](https://github.com/jdx/jdix/pull/810))
- *(nix-build)* reimplement derivation fields from documented behavior ([#813](https://github.com/jdx/jdix/pull/813))
- *(nix-eval)* accept recursive sets in flake input declarations ([#819](https://github.com/jdx/jdix/pull/819))
- *(nix-build)* unpack fetchFromGitLab archives ([#814](https://github.com/jdx/jdix/pull/814))
- *(nix)* accept a forge URL that names the forge's own host ([#801](https://github.com/jdx/jdix/pull/801))
- *(nix-eval)* resolve empty and dot components in paths into a built output ([#794](https://github.com/jdx/jdix/pull/794))
- *(nix-eval)* accept file and tarball inputs that declare their type ([#776](https://github.com/jdx/jdix/pull/776))
- *(nix-build)* accept a git tree ID as a fetchgit rev ([#767](https://github.com/jdx/jdix/pull/767))
- *(nix-eval)* ignore empty components in follows paths ([#757](https://github.com/jdx/jdix/pull/757))
- *(nix-eval)* accept indirect flake-parts pinned to its official repository ([#753](https://github.com/jdx/jdix/pull/753))
- *(nix-eval)* accept percent-encoded FlakeHub version ranges ([#752](https://github.com/jdx/jdix/pull/752))
- *(nix-eval)* evaluate an input under its locked flake flag ([#751](https://github.com/jdx/jdix/pull/751))
- *(nix-eval)* accept GitLab inputs on another host ([#747](https://github.com/jdx/jdix/pull/747))
- *(nix-eval)* accept registry names in replaced input declarations ([#748](https://github.com/jdx/jdix/pull/748))
- *(nix-build)* reimplement output checks from documented behavior ([#797](https://github.com/jdx/jdix/pull/797))
- *(nix-build)* derive the macOS version file rule from observed behavior ([#807](https://github.com/jdx/jdix/pull/807))
- *(nix-eval)* reimplement readFile references from documented behavior ([#804](https://github.com/jdx/jdix/pull/804))
- *(nix-eval)* accept a flake flag next to follows ([#777](https://github.com/jdx/jdix/pull/777))
- *(nix-eval)* accept GitLab refs written in a flake URL ([#754](https://github.com/jdx/jdix/pull/754))
- *(nix-build)* support 2-arg stdenv_script and mirror forwarding in unstructured fetchurl ([#737](https://github.com/jdx/jdix/pull/737))
- *(nix-build)* ignore HOME in devShell root derivations ([#736](https://github.com/jdx/jdix/pull/736))
- *(nix-eval)* attach verified store references as Opaque context in IFD readFile ([#734](https://github.com/jdx/jdix/pull/734))
- *(nix-build)* support nixpkgs fetchpatch decode quoting and unquoted args ([#728](https://github.com/jdx/jdix/pull/728))
- *(deps)* update gix to 0.91 to pick up the .git protection fix ([#718](https://github.com/jdx/jdix/pull/718))
- *(nix-build)* normalize local and fixed output mtime to store epoch ([#713](https://github.com/jdx/jdix/pull/713))

### Other

- *(nix-eval)* continue evaluation after an import from a derivation ([#880](https://github.com/jdx/jdix/pull/880))
- *(nix-build)* correct what a locked Git fetch reads locally ([#861](https://github.com/jdx/jdix/pull/861))
- *(nix-build)* expect a reference from an input's hash under another name ([#856](https://github.com/jdx/jdix/pull/856))
- *(nix-build)* review Go modules outside a cohort project's go.sum ([#824](https://github.com/jdx/jdix/pull/824))
- *(real-flakes)* refresh the aarch64-darwin scoreboard ([#761](https://github.com/jdx/jdix/pull/761))
- *(real-flakes)* read workspace version dynamically and allow COHORT override ([#739](https://github.com/jdx/jdix/pull/739))

## [1.1.0](https://github.com/jdx/jdix/compare/jdix-nix-build-v1.0.0...jdix-nix-build-v1.1.0) - 2026-12-20

### Other

- *(real-flakes)* forward HTTP proxy env vars to curl in sandboxed runs ([#707](https://github.com/jdx/jdix/pull/707))

## [1.0.0](https://github.com/jdx/jdix/compare/jdix-nix-build-v0.0.4...jdix-nix-build-v1.0.0) - 2026-12-20

### Added

- *(nix-build)* support nixpkgs fetchpatch fixed outputs ([#694](https://github.com/jdx/jdix/pull/694)) ([#701](https://github.com/jdx/jdix/pull/701))
- *(nix-eval)* support pure builtins.fetchurl with pinned sha256 ([#698](https://github.com/jdx/jdix/pull/698))
- *(jdix)* port jdx.dev CLI features, completions, effects, schema, self-update, and MCP ([#691](https://github.com/jdx/jdix/pull/691))
- *(nix-build)* support fetchgit submodules ([#692](https://github.com/jdx/jdix/pull/692))
- *(nix-build)* realize cargo-deps-vendor-staging fixed outputs natively ([#684](https://github.com/jdx/jdix/pull/684))
- *(nix-build)* support excluding PATH dirs in dev shell command lookup ([#665](https://github.com/jdx/jdix/pull/665))
- *(flake)* support remote flake installables and built-in nixpkgs alias ([#663](https://github.com/jdx/jdix/pull/663))
- *(nix-build)* bind cached dev-shell captures to slot fill generation ([#506](https://github.com/jdx/jdix/pull/506)) ([#660](https://github.com/jdx/jdix/pull/660))
- *(nix-build)* generalize Go vendor outputs across targets and receipts ([#675](https://github.com/jdx/jdix/pull/675))
- *(nix-build)* allowlist poetry2nix fetch-from-pypi.sh revision ([#662](https://github.com/jdx/jdix/pull/662))
- *(eval,flake,cli)* honor --impure (builtins.getEnv) in evaluating flake commands ([#659](https://github.com/jdx/jdix/pull/659))
- *(nix-eval)* evaluate locked generic git and git+file inputs ([#629](https://github.com/jdx/jdix/pull/629))
- *(store)* raise source archive and NAR limits ([#591](https://github.com/jdx/jdix/pull/591)) ([#614](https://github.com/jdx/jdix/pull/614))
- *(relocate)* expose and enforce early prefix length checks ([#615](https://github.com/jdx/jdix/pull/615))
- *(jdix,nix-build,flake)* pass --cores / cores to builders as NIX_BUILD_CORES ([#618](https://github.com/jdx/jdix/pull/618))
- *(nix-build)* support multi-output and non-out dev shell roots ([#604](https://github.com/jdx/jdix/pull/604))
- *(nix-eval,nix-build)* materialize .drv recipes referenced as derivation sources ([#589](https://github.com/jdx/jdix/pull/589))
- *(nix-build)* allow filtered root GoVendorPackage sources and reviewed scoreboard go.sum approvals ([#584](https://github.com/jdx/jdix/pull/584))
- *(nix-build)* supply fetched flake input trees during closure planning ([#581](https://github.com/jdx/jdix/pull/581))
- *(nix-eval,nix-build)* bind reused IFD outputs to evaluated NAR digests ([#588](https://github.com/jdx/jdix/pull/588))
- *(store,nix-build)* support store objects whose root is a symlink ([#586](https://github.com/jdx/jdix/pull/586))
- *(nix-build)* realize nixpkgs fetchgit fixed outputs natively ([#585](https://github.com/jdx/jdix/pull/585))
- *(nix-build)* recognize two-arg and earlier gomod2nix fetch.sh recipes ([#583](https://github.com/jdx/jdix/pull/583))
- *(nix-build)* support development shells with structured attributes ([#582](https://github.com/jdx/jdix/pull/582))
- *(nix-build)* accept derivation-output and absent mirrorsListFile ([#575](https://github.com/jdx/jdix/pull/575))

### Fixed

- *(nix-build)* support Cloudef/zig2nix fetch_builder.sh fixed outputs ([#681](https://github.com/jdx/jdix/pull/681)) ([#697](https://github.com/jdx/jdix/pull/697))
- *(store)* raise LargeSource::MAX_NAR to 1 GiB on 64-bit ([#693](https://github.com/jdx/jdix/pull/693)) ([#696](https://github.com/jdx/jdix/pull/696))
- *(store,nix-build)* install local and fixed sources verbatim in build stores ([#689](https://github.com/jdx/jdix/pull/689)) ([#690](https://github.com/jdx/jdix/pull/690))
- *(nix-build)* support legacy mirrorsFile in structured fetchurl ([#682](https://github.com/jdx/jdix/pull/682)) ([#685](https://github.com/jdx/jdix/pull/685))
- *(deps)* update base64, sha1, and sha2 ([#678](https://github.com/jdx/jdix/pull/678))
- *(nix-build)* discard stray builder entries in Linux sandbox /nix/store ([#676](https://github.com/jdx/jdix/pull/676))
- *(nix-build)* realize pure inline shell fixed-output derivations natively ([#664](https://github.com/jdx/jdix/pull/664))
- *(nix-build)* raise aggregate flake-input entry and NAR budget ([#666](https://github.com/jdx/jdix/pull/666)) ([#670](https://github.com/jdx/jdix/pull/670))
- *(nix-build)* raise IFD output retry limit from 8 to 64 ([#674](https://github.com/jdx/jdix/pull/674))
- *(relocate,nix-build)* treat same-hash mismatched-name references as dangling ([#656](https://github.com/jdx/jdix/pull/656))
- *(nix-eval)* export local root subpath copies from builtins.path ([#645](https://github.com/jdx/jdix/pull/645))
- *(real-flakes)* address deferred scoreboard harness follow-ups ([#442](https://github.com/jdx/jdix/pull/442)) ([#644](https://github.com/jdx/jdix/pull/644))
- *(nix-build)* mount private tmpfs at /tmp in Linux store builds ([#637](https://github.com/jdx/jdix/pull/637))
- *(nix-build)* allow /bin/sh builder when sandbox provides it ([#635](https://github.com/jdx/jdix/pull/635))
- *(nix-eval)* export subpath and filtered copies of fetched trees and grants ([#627](https://github.com/jdx/jdix/pull/627))
- *(nix-build)* record .removing-* build dir for macOS stale recovery retry ([#625](https://github.com/jdx/jdix/pull/625))
- *(nix-build)* skip sandbox shell resolution for unsandboxed plans ([#619](https://github.com/jdx/jdix/pull/619))
- *(nix-build)* take captured function names from Bash declare -F ([#623](https://github.com/jdx/jdix/pull/623))
- *(nix-build)* release retained cache files before low-headroom downloads ([#620](https://github.com/jdx/jdix/pull/620))
- *(main)* BTreeMap in install_many test and cfg-gate Paths::store ([#610](https://github.com/jdx/jdix/pull/610))

### Other

- *(real-flakes)* record failing drv_context and document egress allowlist ([#655](https://github.com/jdx/jdix/pull/655))
- *(nix-build)* stream Go module ZIPs to a tempfile instead of buffering ([#646](https://github.com/jdx/jdix/pull/646))
- *(nix-build,flake)* wire concurrent narinfo resolution into plan and devenv callers ([#638](https://github.com/jdx/jdix/pull/638))
- *(nix-build,flake)* wire concurrent narinfo resolution into substitution callers ([#636](https://github.com/jdx/jdix/pull/636))
- *(real-flakes)* persist bounded sanitized stderr log_tail in native.json ([#611](https://github.com/jdx/jdix/pull/611))
- *(nix-build)* batch closure output and source installs via install_many ([#607](https://github.com/jdx/jdix/pull/607))
- *(real-flakes)* substitute cached packages with SubstitutionReceipt ([#603](https://github.com/jdx/jdix/pull/603))
- *(real-flakes)* quote non-identifier fragments for native eval and realize ([#602](https://github.com/jdx/jdix/pull/602))

## [0.0.4](https://github.com/jdx/jdix/compare/mise-pkg-nix-build-v0.0.3...mise-pkg-nix-build-v0.0.4) - 2026-12-20

### Added

- show progress for fetches, substitution, builds, evaluation and store work ([#571](https://github.com/jdx/jdix/pull/571))
- *(gc)* record local outputs at import and collect them once unused ([#532](https://github.com/jdx/jdix/pull/532))
- *(nix-build)* build without a sandbox in the system store, on request ([#496](https://github.com/jdx/jdix/pull/496))
- *(nix-build)* tell a development command that never started from one that may have ([#553](https://github.com/jdx/jdix/pull/553))
- *(nix-build)* launch a dev shell session on the host and record its hook's exports ([#484](https://github.com/jdx/jdix/pull/484))
- *(nix-build)* capture a Linux dev shell over host-visible relocated inputs ([#482](https://github.com/jdx/jdix/pull/482))
- *(jdix)* native CLI and Nix 2.36 shim over a shared flake layer ([#523](https://github.com/jdx/jdix/pull/523))
- *(nix-build)* fetch poetry2nix PyPI downloads from their predicted URL ([#468](https://github.com/jdx/jdix/pull/468))
- *(nix-build)* reuse local flake evaluations when nothing they read changed ([#464](https://github.com/jdx/jdix/pull/464))
- *(nix-build)* capture a dev shell's environment in the sandbox ([#480](https://github.com/jdx/jdix/pull/480))
- *(nix-build)* add an AppArmor profile for Bubblewrap on Ubuntu 24.04 ([#493](https://github.com/jdx/jdix/pull/493))
- *(store)* opt-in system store at /nix/store with no relocation ([#463](https://github.com/jdx/jdix/pull/463))
- *(nix-build)* plan development shells with public Go module approvals ([#444](https://github.com/jdx/jdix/pull/444))
- *(nix-build)* grant the configd lookup nixpkgs' Python packages ask for on macOS ([#450](https://github.com/jdx/jdix/pull/450))
- *(nix-build)* recover macOS store directories once their builder is gone ([#438](https://github.com/jdx/jdix/pull/438))
- *(nix-build)* record and replay local builds on macOS ([#427](https://github.com/jdx/jdix/pull/427))
- *(nix-build)* reuse relocated dev shell inputs on macOS ([#432](https://github.com/jdx/jdix/pull/432))
- *(relocate)* verify relocated prefixes on macOS ([#429](https://github.com/jdx/jdix/pull/429))
- *(nix-build)* plan packages and resolve imports with evaluation-time fetches ([#417](https://github.com/jdx/jdix/pull/417))
- *(nix-build)* build uncached development shell inputs locally ([#404](https://github.com/jdx/jdix/pull/404))

### Fixed

- *(nix-build)* lease signed and unrecorded inputs an unsandboxed build uses in place ([#574](https://github.com/jdx/jdix/pull/574))
- *(nix-build)* follow up review findings on #482 and #484 ([#549](https://github.com/jdx/jdix/pull/549))
- share one explicitly unlocked file lock across crates ([#540](https://github.com/jdx/jdix/pull/540))
- *(nix-build)* unlock flocks explicitly instead of by closing ([#531](https://github.com/jdx/jdix/pull/531))
- *(nix-build)* say which Bubblewrap release a sandbox needs ([#494](https://github.com/jdx/jdix/pull/494))
- *(nix-build)* name the real cause when the Linux sandbox can't start ([#490](https://github.com/jdx/jdix/pull/490))
- *(nix-build)* replay a retained build relocated by another transform version ([#492](https://github.com/jdx/jdix/pull/492))
- *(nix-build)* pass the inputs source to the macOS dev shell launcher ([#525](https://github.com/jdx/jdix/pull/525))
- *(nix-build)* let shell roots restrict the outputs they never build ([#470](https://github.com/jdx/jdix/pull/470))
- *(nix-build)* build elsewhere when another user holds a Darwin build path ([#481](https://github.com/jdx/jdix/pull/481))
- *(relocate)* restore the canonical /private spelling of store objects ([#462](https://github.com/jdx/jdix/pull/462))
- *(nix-eval)* keep source access through lexical and interpolated paths like Nix ([#452](https://github.com/jdx/jdix/pull/452))
- *(nix-build)* accept single-element Go module paths ([#447](https://github.com/jdx/jdix/pull/447))
- *(relocate,nix-build)* follow-ups to macOS reuse and signing ([#435](https://github.com/jdx/jdix/pull/435))
- *(relocate,store,nix-build)* bound descriptors in deep tree walks ([#436](https://github.com/jdx/jdix/pull/436))
- *(nix-build)* treat store paths with long names as text, like Nix ([#420](https://github.com/jdx/jdix/pull/420))
- *(relocate)* map suffixed store references and links into sibling objects ([#403](https://github.com/jdx/jdix/pull/403))
- *(nix-eval)* accept a disabled __noChroot as Nix does ([#411](https://github.com/jdx/jdix/pull/411))

### Other

- *(activation)* unlock the cache explicitly instead of by closing ([#550](https://github.com/jdx/jdix/pull/550))
- *(store)* fingerprint verbatim objects when published and check each once per plan ([#544](https://github.com/jdx/jdix/pull/544))
- *(nix-build)* fairer cold and warm runs in the real-project scoreboard ([#505](https://github.com/jdx/jdix/pull/505))
- *(store)* reuse an unchanged verbatim object by its fingerprint ([#491](https://github.com/jdx/jdix/pull/491))
- *(nix-build)* [**breaking**] unify planning and replay options ([#516](https://github.com/jdx/jdix/pull/516))
- *(relocate)* reuse a sealed prefix by its fingerprint ([#488](https://github.com/jdx/jdix/pull/488))
- *(nix-build)* rerun the real-project scoreboard at 83d5e465 ([#500](https://github.com/jdx/jdix/pull/500))
- *(nix-build)* explain why Darwin builds refuse __darwinAllowLocalNetworking ([#465](https://github.com/jdx/jdix/pull/465))
- *(nix-build)* build uncached dev shell inputs in the Darwin scoreboard ([#451](https://github.com/jdx/jdix/pull/451))
- *(nix-build)* real-project scoreboard against official Nix ([#441](https://github.com/jdx/jdix/pull/441))
- *(nix-build)* sweep a fixed sample of nixpkgs against Nix 2.36 ([#409](https://github.com/jdx/jdix/pull/409))
- *(nix-build)* compare import from derivation in the real-flake harness ([#400](https://github.com/jdx/jdix/pull/400))

## [0.0.3](https://github.com/jdx/mise-pkg/compare/mise-pkg-nix-build-v0.0.2...mise-pkg-nix-build-v0.0.3) - 2026-12-19

### Added

- *(nix-eval)* fetch files and named tarballs, and refuse unlocked fetches as Nix does ([#402](https://github.com/jdx/mise-pkg/pull/402))
- *(nix-build)* realize derivation outputs that evaluation reads ([#395](https://github.com/jdx/mise-pkg/pull/395))
- *(nix-build)* treat store paths without string context as text, like Nix ([#394](https://github.com/jdx/mise-pkg/pull/394))
- *(store)* read verified input NARs on demand from reopenable caches ([#387](https://github.com/jdx/mise-pkg/pull/387))
- *(nix-build)* realize unstructured fetchurl and zig-flake downloads ([#383](https://github.com/jdx/mise-pkg/pull/383))
- *(nix-eval)* fetch sources the evaluated code locks itself ([#379](https://github.com/jdx/mise-pkg/pull/379))
- *(relocate)* publish relocated trees read-only ([#381](https://github.com/jdx/mise-pkg/pull/381))
- *(nix-build)* build store-path derivations on macOS under Seatbelt ([#370](https://github.com/jdx/mise-pkg/pull/370))
- *(nix-build)* mount verified library groups at their original store paths ([#347](https://github.com/jdx/mise-pkg/pull/347))
- *(nix-build)* run locally built flake apps at original store paths in Bubblewrap ([#338](https://github.com/jdx/mise-pkg/pull/338))
- *(nix-build)* mount a verified library group in a Linux development shell ([#335](https://github.com/jdx/mise-pkg/pull/335))
- *(nix-build)* allow larger evaluations for pinned nixpkgs flakes ([#332](https://github.com/jdx/mise-pkg/pull/332))
- *(nix-build)* bind local builds to reviewed Git trees and Go module lists ([#330](https://github.com/jdx/mise-pkg/pull/330))
- *(nix-build)* resume flake evaluation with approved Git and generated inputs ([#327](https://github.com/jdx/mise-pkg/pull/327))
- *(nix-eval)* plan and import generated Nix expressions ([#290](https://github.com/jdx/mise-pkg/pull/290))
- *(nix-build)* record and replay packages with pinned Go vendor inputs ([#322](https://github.com/jdx/mise-pkg/pull/322))
- *(nix-build)* run macOS development commands in disposable project snapshots ([#325](https://github.com/jdx/mise-pkg/pull/325))
- *(nix-build)* resolve authorized shallow Git trees on demand ([#318](https://github.com/jdx/mise-pkg/pull/318))
- *(nix-build)* stage verified shallow Git sources for local flakes ([#314](https://github.com/jdx/mise-pkg/pull/314))
- *(nix-build)* replay named package outputs and generated directories offline ([#302](https://github.com/jdx/mise-pkg/pull/302))
- *(nix-build)* support larger disposable Linux development snapshots ([#285](https://github.com/jdx/mise-pkg/pull/285))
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

- *(nix-build)* let macOS builds read the system version ([#386](https://github.com/jdx/mise-pkg/pull/386))
- *(nix-build)* bind macOS builder references as planning does ([#390](https://github.com/jdx/mise-pkg/pull/390))
- *(nix-build)* apply legacy output denylists to every output ([#384](https://github.com/jdx/mise-pkg/pull/384))
- *(nix-build)* plan local flake sources on macOS ([#377](https://github.com/jdx/mise-pkg/pull/377))
- *(nix-build)* end store references where the bound name ends ([#368](https://github.com/jdx/mise-pkg/pull/368))
- *(nix-build)* stage whole root copies under any name ([#365](https://github.com/jdx/mise-pkg/pull/365))
- *(nix-build)* accept passAsFile with structured attributes ([#366](https://github.com/jdx/mise-pkg/pull/366))
- *(nix-build)* find the sandbox shell through a file stdenv ([#360](https://github.com/jdx/mise-pkg/pull/360))
- *(nix-eval)* bind ancestor flakes and Git submodules to verified local snapshots ([#341](https://github.com/jdx/mise-pkg/pull/341))
- *(nix-eval)* resolve raw file inputs and legacy Haskell locks ([#339](https://github.com/jdx/mise-pkg/pull/339))
- *(nix-eval)* resolve pinned tarballs and cached nixpkgs store inputs ([#336](https://github.com/jdx/mise-pkg/pull/336))
- *(nix-eval)* resolve locked GitHub inputs and evaluate Sapling and Silo recipes ([#331](https://github.com/jdx/mise-pkg/pull/331))
- *(nix-eval)* accept pinned stable NixOS channel archives ([#323](https://github.com/jdx/mise-pkg/pull/323))
- *(nix-build)* bound Go vendor output inside the sandbox ([#298](https://github.com/jdx/mise-pkg/pull/298))
- *(nix-build)* enforce legacy Nix output denylists ([#284](https://github.com/jdx/mise-pkg/pull/284))
- *(nix-build)* send Linux store builder logs to stderr ([#276](https://github.com/jdx/mise-pkg/pull/276))
- *(nix-build)* accept empty legacy reference denylists ([#248](https://github.com/jdx/mise-pkg/pull/248))
- *(nix-build)* stage copied local flake subpaths ([#230](https://github.com/jdx/mise-pkg/pull/230))
- *(nix-build)* use the local snapshot for copied flake roots ([#219](https://github.com/jdx/mise-pkg/pull/219))
- *(nix-eval)* honor follows overrides of HTTPS archive inputs ([#175](https://github.com/jdx/mise-pkg/pull/175))
- *(nix-build)* resolve output placeholders in pre-relocated builds ([#124](https://github.com/jdx/mise-pkg/pull/124))
- *(nix-eval)* address review of the flake closure API ([#121](https://github.com/jdx/mise-pkg/pull/121))

### Other

- *(nix-build)* run the real-flake harness for aarch64-darwin ([#382](https://github.com/jdx/mise-pkg/pull/382))
- *(nix-build)* compare and realize real flakes against Nix 2.36 ([#373](https://github.com/jdx/mise-pkg/pull/373))
- *(nix-eval)* pin standalone links from filtered input views ([#374](https://github.com/jdx/mise-pkg/pull/374))
- *(nix-build)* stream cached NARs for offline flake declaration checks ([#343](https://github.com/jdx/mise-pkg/pull/343))
- *(nix-build)* separate sandbox mount resolution and store output audits ([#337](https://github.com/jdx/mise-pkg/pull/337))
- *(nix-build)* overlap cached flake input reads with SHA-256 verification ([#329](https://github.com/jdx/mise-pkg/pull/329))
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
