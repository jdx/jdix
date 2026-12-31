# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.14.0](https://github.com/jdx/jdix/compare/jdix-relocate-v1.13.0...jdix-relocate-v1.14.0) - 2026-12-31

### Added

- *(relocate)* install programs that wrap-buddy patched ([#1315](https://github.com/jdx/jdix/pull/1315))

### Other

- delete the temporary folders of the tests ([#1323](https://github.com/jdx/jdix/pull/1323))

## [1.13.0](https://github.com/jdx/jdix/compare/jdix-relocate-v1.12.0...jdix-relocate-v1.13.0) - 2026-12-31

### Added

- *(nix)* correct an installed package in place if this version relocates it differently ([#1306](https://github.com/jdx/jdix/pull/1306))

## [1.12.0](https://github.com/jdx/jdix/compare/jdix-relocate-v1.11.0...jdix-relocate-v1.12.0) - 2026-12-30

### Added

- *(nix-build)* capture a shell whose signed inputs are shared ([#1297](https://github.com/jdx/jdix/pull/1297))
- *(relocate)* install Bazel 7 on Linux ([#1295](https://github.com/jdx/jdix/pull/1295))
- *(relocate)* rewrite store paths in boot disks and boot programs ([#1287](https://github.com/jdx/jdix/pull/1287))
- *(relocate)* install mono, ldc and clang-tools on macOS ([#1289](https://github.com/jdx/jdix/pull/1289))
- *(relocate)* install Bazel on Linux ([#1286](https://github.com/jdx/jdix/pull/1286))
- *(relocate)* install Janet and Emscripten, whose static libraries were refused ([#1285](https://github.com/jdx/jdix/pull/1285))
- *(build)* share relocated inputs between macOS builds ([#1266](https://github.com/jdx/jdix/pull/1266))

### Fixed

- *(build)* keep include paths that macOS builds spell through /private/tmp ([#1296](https://github.com/jdx/jdix/pull/1296))
- *(relocate)* don't read a shared long symbol name again for every symbol in macOS OCaml libraries ([#1294](https://github.com/jdx/jdix/pull/1294))
- *(relocate)* rewrite store paths that end in an instruction ([#1293](https://github.com/jdx/jdix/pull/1293))
- *(nix)* install packages with renamed ConTeXt and Fontconfig caches ([#1276](https://github.com/jdx/jdix/pull/1276))

### Other

- *(relocate)* give the deepest tree a larger stack ([#1290](https://github.com/jdx/jdix/pull/1290))

## [1.11.0](https://github.com/jdx/jdix/compare/jdix-relocate-v1.10.0...jdix-relocate-v1.11.0) - 2026-12-29

### Added

- *(relocate)* install Flutter by keeping source addresses in Dart snapshots ([#1265](https://github.com/jdx/jdix/pull/1265))
- *(relocate)* relocate the OpenSSL path in .NET's static library on AArch64 ([#1255](https://github.com/jdx/jdix/pull/1255))
- *(cli)* say before a build which dependency can't be relocated ([#1245](https://github.com/jdx/jdix/pull/1245))

### Fixed

- *(nix)* install Racket through the library again ([#1268](https://github.com/jdx/jdix/pull/1268))
- *(relocate)* let Racket find its compiled files ([#1263](https://github.com/jdx/jdix/pull/1263))

## [1.10.0](https://github.com/jdx/jdix/compare/jdix-relocate-v1.9.0...jdix-relocate-v1.10.0) - 2026-12-29

### Added

- polish library APIs and docs for mise integration ([#1237](https://github.com/jdx/jdix/pull/1237))
- *(relocate)* relocate OCaml and Racket on macOS ([#1215](https://github.com/jdx/jdix/pull/1215))

### Fixed

- *(shell)* keep an older version's shell if its files are only refused ([#1220](https://github.com/jdx/jdix/pull/1220))

## [1.9.0](https://github.com/jdx/jdix/compare/jdix-relocate-v1.8.1...jdix-relocate-v1.9.0) - 2026-12-28

### Added

- support asking for failed checks and for missing offline inputs ([#1198](https://github.com/jdx/jdix/pull/1198))

### Fixed

- *(store)* follow a link to the folder that it is in ([#1213](https://github.com/jdx/jdix/pull/1213))
- *(relocate)* start buildFHSEnv programs without a store in /nix ([#1202](https://github.com/jdx/jdix/pull/1202))

## [1.8.1](https://github.com/jdx/jdix/compare/jdix-relocate-v1.8.0...jdix-relocate-v1.8.1) - 2026-12-27

### Fixed

- *(relocate)* rewrite store paths in R's databases ([#1189](https://github.com/jdx/jdix/pull/1189))
- *(shell)* open an earlier version's shell when it can't be made again ([#1188](https://github.com/jdx/jdix/pull/1188))

## [1.8.0](https://github.com/jdx/jdix/compare/jdix-relocate-v1.7.0...jdix-relocate-v1.8.0) - 2026-12-27

### Added

- *(relocate)* relocate unsigned NuGet packages with stored texts ([#1168](https://github.com/jdx/jdix/pull/1168))
- *(relocate)* relocate the OpenSSL path in the static library of .NET's SDK ([#1167](https://github.com/jdx/jdix/pull/1167))
- *(relocate)* relocate LLVM bitcode in macOS archives ([#1156](https://github.com/jdx/jdix/pull/1156))
- *(relocate)* relocate loose LLVM bitcode files, such as PostGIS's for the JIT ([#1151](https://github.com/jdx/jdix/pull/1151))
- *(relocate)* relocate LLVM bitcode in static archives on Linux ([#1146](https://github.com/jdx/jdix/pull/1146))
- *(relocate)* relocate the compiled packages of Go 1.16 to 1.19 ([#1142](https://github.com/jdx/jdix/pull/1142))

### Fixed

- *(store)* install packages with the links to /usr of buildFHSEnv ([#1186](https://github.com/jdx/jdix/pull/1186))
- *(relocate)* accept a JAR with data descriptors after a script ([#1185](https://github.com/jdx/jdix/pull/1185))
- *(relocate)* follow folder links to the Python caches of another object ([#1184](https://github.com/jdx/jdix/pull/1184))
- *(store)* accept links that name their own package ([#1179](https://github.com/jdx/jdix/pull/1179))
- *(store,relocate)* install gnat, which links to a whole other package ([#1177](https://github.com/jdx/jdix/pull/1177))
- *(relocate)* search bitcode for the store paths of the whole archive ([#1160](https://github.com/jdx/jdix/pull/1160))
- *(relocate)* relocate OCaml 5.5 ([#1126](https://github.com/jdx/jdix/pull/1126))

### Other

- *(relocate)* prepare the inputs of macOS builds on several threads ([#1155](https://github.com/jdx/jdix/pull/1155))

## [1.7.0](https://github.com/jdx/jdix/compare/jdix-relocate-v1.6.0...jdix-relocate-v1.7.0) - 2026-12-26

### Added

- use finished results without waiting for another build ([#1107](https://github.com/jdx/jdix/pull/1107))

### Fixed

- *(relocate)* relocate foreign Mach-O files on Linux ([#1124](https://github.com/jdx/jdix/pull/1124))
- *(relocate)* relocate lists of paths in static libraries ([#1123](https://github.com/jdx/jdix/pull/1123))
- *(relocate)* relocate timestamp-based CPython bytecode ([#1121](https://github.com/jdx/jdix/pull/1121))

## [1.6.0](https://github.com/jdx/jdix/compare/jdix-relocate-v1.5.0...jdix-relocate-v1.6.0) - 2026-12-25

### Fixed

- *(relocate)* accept universal Mach-O files with one slice ([#1054](https://github.com/jdx/jdix/pull/1054))

### Other

- share the signed inputs of development shells instead of copying them ([#1079](https://github.com/jdx/jdix/pull/1079))
- remove store objects through directory handles ([#1076](https://github.com/jdx/jdix/pull/1076))
- *(relocate)* compare several shared objects at once ([#1073](https://github.com/jdx/jdix/pull/1073))
- share the signed dependencies of local builds instead of copying them ([#1071](https://github.com/jdx/jdix/pull/1071))
- *(store)* sync the files of a store object on a few threads where one sync is not enough ([#1067](https://github.com/jdx/jdix/pull/1067))
- *(relocate)* copy files on a few threads ([#1065](https://github.com/jdx/jdix/pull/1065))
- *(relocate)* sync files on a few threads where one sync is not enough ([#1057](https://github.com/jdx/jdix/pull/1057))

## [1.5.0](https://github.com/jdx/jdix/compare/jdix-relocate-v1.4.0...jdix-relocate-v1.5.0) - 2026-12-25

### Fixed

- *(store)* install packages with systemd's link to /etc/environment ([#1046](https://github.com/jdx/jdix/pull/1046))
- *(relocate)* keep the names of store paths, whose ends programs can share ([#1035](https://github.com/jdx/jdix/pull/1035))

### Other

- *(relocate)* shorten a changelog entry of 1.4.0 ([#1019](https://github.com/jdx/jdix/pull/1019))

## [1.4.0](https://github.com/jdx/jdix/compare/jdix-relocate-v1.3.0...jdix-relocate-v1.4.0) - 2026-12-24

### Added

- *(relocate)* relocate big-endian 64-bit ELF files ([#1012](https://github.com/jdx/jdix/pull/1012))
- *(relocate)* relocate 32-bit ARM programs and libraries ([#1014](https://github.com/jdx/jdix/pull/1014))
- *(relocate)* relocate ConTeXt's file databases in TeX Live ([#953](https://github.com/jdx/jdix/pull/953))
- *(relocate)* relocate the OxCaml compiler's own package ([#921](https://github.com/jdx/jdix/pull/921))

### Fixed

- *(relocate)* limit the work for shared jimage locations ([#1016](https://github.com/jdx/jdix/pull/1016))
- *(relocate)* limit the work for tables that several headers share ([#1015](https://github.com/jdx/jdix/pull/1015))
- *(relocate)* relocate the resource directory in Clang's static libraries ([#1013](https://github.com/jdx/jdix/pull/1013))
- *(relocate)* recognize every LZMA file inside an embedded ZIP ([#1007](https://github.com/jdx/jdix/pull/1007))
- *(relocate)* accept an ELF image around a ZIP archive without store paths ([#1003](https://github.com/jdx/jdix/pull/1003))
- *(cli)* refuse programs behind a package's system links in jdix x ([#999](https://github.com/jdx/jdix/pull/999))
- *(nix-build)* accept the links of printing, resolved and NVIDIA in NixOS ([#996](https://github.com/jdx/jdix/pull/996))
- *(relocate)* rewrite Fontconfig's caches ([#985](https://github.com/jdx/jdix/pull/985))
- *(relocate)* refuse ConTeXt databases of a path in another case ([#977](https://github.com/jdx/jdix/pull/977))
- *(nix-build)* accept the links of NixOS systems in build outputs ([#969](https://github.com/jdx/jdix/pull/969))
- *(relocate)* rewrite the dumps of TeX and Metafont ([#954](https://github.com/jdx/jdix/pull/954))
- *(relocate)* rewrite GNU Info files with images and indices ([#950](https://github.com/jdx/jdix/pull/950))
- *(relocate)* keep the startup snapshot of Node.js 18 to 20 valid ([#934](https://github.com/jdx/jdix/pull/934))

## [1.3.0](https://github.com/jdx/jdix/compare/jdix-relocate-v1.2.0...jdix-relocate-v1.3.0) - 2026-12-23

### Added

- *(relocate)* relocate files compiled by OxCaml ([#907](https://github.com/jdx/jdix/pull/907))

## [1.2.0](https://github.com/jdx/jdix/compare/jdix-relocate-v1.1.0...jdix-relocate-v1.2.0) - 2026-12-23

### Added

- *(relocate)* relocate source names in OCaml frame tables ([#896](https://github.com/jdx/jdix/pull/896))
- *(relocate)* read compiled files of OCaml with flambda ([#891](https://github.com/jdx/jdix/pull/891))
- *(relocate)* relocate ELF object files outside archives ([#879](https://github.com/jdx/jdix/pull/879))
- *(relocate)* relocate named character arrays in static archives ([#870](https://github.com/jdx/jdix/pull/870))
- *(relocate)* accept i386 objects and DMD's strings in static archives ([#869](https://github.com/jdx/jdix/pull/869))
- *(relocate)* relocate lists of NUL-ended strings ([#867](https://github.com/jdx/jdix/pull/867))
- *(relocate)* support escripts and Python zipapps ([#863](https://github.com/jdx/jdix/pull/863))
- *(relocate)* relocate strings in native OCaml archives ([#832](https://github.com/jdx/jdix/pull/832))
- *(relocate)* support PHP phar archives ([#786](https://github.com/jdx/jdix/pull/786))
- *(relocate)* relocate OCaml programs that name their runtime in a section ([#862](https://github.com/jdx/jdix/pull/862))
- *(relocate)* relocate store paths in compiled Erlang modules ([#854](https://github.com/jdx/jdix/pull/854))
- *(relocate)* support 32-bit x86 ELF files ([#839](https://github.com/jdx/jdix/pull/839))
- *(relocate)* support compiled OCaml files ([#822](https://github.com/jdx/jdix/pull/822))
- *(relocate)* stream files over 512 MiB into a prefix ([#743](https://github.com/jdx/jdix/pull/743))
- *(relocate)* support Python 3.10 bytecode ([#785](https://github.com/jdx/jdix/pull/785))
- *(relocate)* raise per-file input limit to 512 MiB ([#730](https://github.com/jdx/jdix/pull/730))
- *(relocate)* support GHC extended interface (.hie) files ([#729](https://github.com/jdx/jdix/pull/729))
- *(relocate)* support GHC binary package databases (package.cache) ([#723](https://github.com/jdx/jdix/pull/723))

### Fixed

- *(relocate)* read an ELF string table that spans two segments ([#864](https://github.com/jdx/jdix/pull/864))
- *(relocate)* rewrite store paths split into 16-byte constants ([#858](https://github.com/jdx/jdix/pull/858))
- *(relocate)* follow CPython caches linked one by one ([#758](https://github.com/jdx/jdix/pull/758))
- *(relocate)* rename the store directory where scripts name it alone ([#779](https://github.com/jdx/jdix/pull/779))
- *(relocate)* accept archives of Mach-O objects merged with ld -r ([#759](https://github.com/jdx/jdix/pull/759))

### Other

- *(nix-build)* expect a reference from an input's hash under another name ([#856](https://github.com/jdx/jdix/pull/856))

## [1.0.0](https://github.com/jdx/jdix/compare/jdix-relocate-v0.0.4...jdix-relocate-v1.0.0) - 2026-12-20

### Added

- *(relocate)* support OpenJDK jimage module archives ([#683](https://github.com/jdx/jdix/pull/683))
- *(relocate)* support GHC binary interface files (.hi / .dyn_hi) ([#680](https://github.com/jdx/jdix/pull/680))
- *(relocate)* expose and enforce early prefix length checks ([#615](https://github.com/jdx/jdix/pull/615))
- *(relocate)* support GObject introspection typelib files ([#605](https://github.com/jdx/jdix/pull/605))
- *(relocate)* accept verified dependency-linked __pycache__ directories ([#580](https://github.com/jdx/jdix/pull/580))
- *(relocate)* relocate ASCII-bounded references in NUL-free non-UTF-8 files ([#579](https://github.com/jdx/jdix/pull/579))
- *(relocate)* rewrite allowlisted climbing and external symlinks as absolute ([#578](https://github.com/jdx/jdix/pull/578))
- *(store,nix-build)* support store objects whose root is a symlink ([#586](https://github.com/jdx/jdix/pull/586))

### Fixed

- *(relocate,nix-build)* treat same-hash mismatched-name references as dangling ([#656](https://github.com/jdx/jdix/pull/656))
- *(relocate)* keep stale checked CPython bytecode stale in private stores ([#651](https://github.com/jdx/jdix/pull/651))
- *(relocate)* require name byte after Dash token in streamed zsh scan ([#612](https://github.com/jdx/jdix/pull/612))
- *(main)* BTreeMap in install_many test and cfg-gate Paths::store ([#610](https://github.com/jdx/jdix/pull/610))

### Other

- *(relocate)* use 64 KiB buffer when hashing relocated trees ([#652](https://github.com/jdx/jdix/pull/652))
- harden clone, concurrent link and Linux sync tests ([#626](https://github.com/jdx/jdix/pull/626))

## [0.0.4](https://github.com/jdx/jdix/compare/mise-pkg-relocate-v0.0.3...mise-pkg-relocate-v0.0.4) - 2026-12-20

### Added

- show progress for fetches, substitution, builds, evaluation and store work ([#571](https://github.com/jdx/jdix/pull/571))
- *(nix-build)* capture a Linux dev shell over host-visible relocated inputs ([#482](https://github.com/jdx/jdix/pull/482))
- *(relocate)* rewrite store paths in zsh wordcode ([#433](https://github.com/jdx/jdix/pull/433))
- *(nix-build)* reuse relocated dev shell inputs on macOS ([#432](https://github.com/jdx/jdix/pull/432))
- *(relocate)* verify relocated prefixes on macOS ([#429](https://github.com/jdx/jdix/pull/429))
- *(store)* hard-link unchanged files from opted-in stores into prefixes ([#421](https://github.com/jdx/jdix/pull/421))
- *(relocate)* clone unchanged files from the store where the filesystem allows ([#418](https://github.com/jdx/jdix/pull/418))

### Fixed

- *(relocate)* name a symlink that leaves the Nix store ([#570](https://github.com/jdx/jdix/pull/570))
- *(nix-build)* follow up review findings on #482 and #484 ([#549](https://github.com/jdx/jdix/pull/549))
- *(relocate)* gate fuzzing-only helpers behind cfg ([#514](https://github.com/jdx/jdix/pull/514))
- *(relocate)* compare every byte before a host label stops reuse ([#459](https://github.com/jdx/jdix/pull/459))
- *(relocate)* restore the canonical /private spelling of store objects ([#462](https://github.com/jdx/jdix/pull/462))
- *(relocate)* check archive checksums after every rewrite ([#439](https://github.com/jdx/jdix/pull/439))
- *(relocate)* flush the device cache for copies without files ([#437](https://github.com/jdx/jdix/pull/437))
- *(relocate,nix-build)* follow-ups to macOS reuse and signing ([#435](https://github.com/jdx/jdix/pull/435))
- *(relocate,store,nix-build)* bound descriptors in deep tree walks ([#436](https://github.com/jdx/jdix/pull/436))
- *(relocate)* sync macOS images again after signing them ([#434](https://github.com/jdx/jdix/pull/434))
- *(relocate)* sign macOS bundle executables without sealing the bundle ([#424](https://github.com/jdx/jdix/pull/424))
- *(nix-build)* treat store paths with long names as text, like Nix ([#420](https://github.com/jdx/jdix/pull/420))
- *(relocate)* map suffixed store references and links into sibling objects ([#403](https://github.com/jdx/jdix/pull/403))

### Other

- *(relocate)* check a prefix fingerprint by its recorded paths ([#497](https://github.com/jdx/jdix/pull/497))
- *(ci)* optimize dev crypto/decompression deps, slow tests, and Buildkite caching ([#518](https://github.com/jdx/jdix/pull/518))
- *(store)* reuse an unchanged verbatim object by its fingerprint ([#491](https://github.com/jdx/jdix/pull/491))
- *(relocate)* reuse a sealed prefix by its fingerprint ([#488](https://github.com/jdx/jdix/pull/488))
- *(relocate)* compare existing files on several threads ([#487](https://github.com/jdx/jdix/pull/487))
- *(relocate)* sign ad hoc Mach-O images in place on macOS ([#466](https://github.com/jdx/jdix/pull/466))
- *(relocate)* clone unchanged store directories whole on macOS ([#458](https://github.com/jdx/jdix/pull/458))
- *(relocate)* sync a restored tree once on Linux ([#455](https://github.com/jdx/jdix/pull/455))
- *(relocate)* sync each relocated copy once on Linux ([#446](https://github.com/jdx/jdix/pull/446))
- *(store,relocate)* flush the macOS device cache once per tree ([#423](https://github.com/jdx/jdix/pull/423))

## [0.0.3](https://github.com/jdx/mise-pkg/compare/mise-pkg-relocate-v0.0.2...mise-pkg-relocate-v0.0.3) - 2026-12-19

### Added

- *(nix-build)* treat store paths without string context as text, like Nix ([#394](https://github.com/jdx/mise-pkg/pull/394))
- *(relocate)* publish relocated trees read-only ([#381](https://github.com/jdx/mise-pkg/pull/381))
- *(relocate)* rewrite store paths in GNU static archives of ELF objects ([#376](https://github.com/jdx/mise-pkg/pull/376))
- *(nix-build)* build store-path derivations on macOS under Seatbelt ([#370](https://github.com/jdx/mise-pkg/pull/370))
- *(relocate)* rewrite store paths in CPython bytecode ([#369](https://github.com/jdx/mise-pkg/pull/369))
- *(relocate)* rewrite Darwin store paths in arm64 static libraries ([#260](https://github.com/jdx/mise-pkg/pull/260))
- *(nix-build)* verify signed substitutions in an existing Linux prefix ([#234](https://github.com/jdx/mise-pkg/pull/234))
- *(nix-build)* resolve flake app programs in verified relocations ([#173](https://github.com/jdx/mise-pkg/pull/173))
- *(nix-build)* build with inputs at their original store paths ([#107](https://github.com/jdx/mise-pkg/pull/107))
- *(relocate)* support universal arm64 and x86_64 Mach-O binaries ([#10](https://github.com/jdx/mise-pkg/pull/10))

### Fixed

- *(relocate)* stream files above the input limit when renaming the store directory ([#388](https://github.com/jdx/mise-pkg/pull/388))
- *(relocate)* treat macOS private store copies as a plain directory rename ([#380](https://github.com/jdx/mise-pkg/pull/380))
- *(nix)* allow Unicode names in private relocation prefixes ([#352](https://github.com/jdx/mise-pkg/pull/352))
- *(nix)* preserve safe directory and library links into verified dependencies ([#75](https://github.com/jdx/mise-pkg/pull/75))
- *(nix)* relocate tabset paths in compiled ncurses terminal descriptions ([#67](https://github.com/jdx/mise-pkg/pull/67))
- *(nix)* resolve library symlinks within verified cache dependencies ([#63](https://github.com/jdx/mise-pkg/pull/63))

### Other

- *(nix)* speed up verified shell startup on Apple Silicon ([#351](https://github.com/jdx/mise-pkg/pull/351))
- *(relocate)* batch ad hoc signing for macOS development shells ([#305](https://github.com/jdx/mise-pkg/pull/305))
- *(nix-build)* speed up temporary macOS development shell relocation ([#281](https://github.com/jdx/mise-pkg/pull/281))
- *(relocate)* speed up Linux closure relocation by overlapping file syncs ([#213](https://github.com/jdx/mise-pkg/pull/213))
- *(relocate)* batch strict Mach-O signature checks on macOS ([#132](https://github.com/jdx/mise-pkg/pull/132))
- fuzz untrusted input parsers with proptest and cargo-fuzz ([#73](https://github.com/jdx/mise-pkg/pull/73))
- forbid unsafe code through shared workspace lints ([#69](https://github.com/jdx/mise-pkg/pull/69))
