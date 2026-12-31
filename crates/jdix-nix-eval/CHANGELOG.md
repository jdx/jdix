# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.14.0](https://github.com/jdx/jdix/compare/jdix-nix-eval-v1.13.0...jdix-nix-eval-v1.14.0) - 2026-12-31

### Fixed

- *(nix-eval)* accept a null outputHashAlgo ([#1319](https://github.com/jdx/jdix/pull/1319))

## [1.13.0](https://github.com/jdx/jdix/compare/jdix-nix-eval-v1.12.0...jdix-nix-eval-v1.13.0) - 2026-12-31

### Added

- *(nixpkgs)* report a null attribute as a package that nixpkgs doesn't have ([#1305](https://github.com/jdx/jdix/pull/1305))

### Fixed

- *(nix-eval)* record when a flake sees that its tree has no Git revision ([#1311](https://github.com/jdx/jdix/pull/1311))

## [1.12.0](https://github.com/jdx/jdix/compare/jdix-nix-eval-v1.11.0...jdix-nix-eval-v1.12.0) - 2026-12-30

### Added

- *(nixpkgs)* allow package selections to copy 768 MiB ([#1274](https://github.com/jdx/jdix/pull/1274))

### Fixed

- *(nix-eval)* hash patch files named by strings when evaluating nixpkgs directly ([#1269](https://github.com/jdx/jdix/pull/1269))

## [1.11.0](https://github.com/jdx/jdix/compare/jdix-nix-eval-v1.10.0...jdix-nix-eval-v1.11.0) - 2026-12-29

### Added

- *(cli)* suggest a similar name for a missing attribute ([#1262](https://github.com/jdx/jdix/pull/1262))

### Fixed

- *(eval)* name the user's own flake line for a missing attribute ([#1248](https://github.com/jdx/jdix/pull/1248))

## [1.10.0](https://github.com/jdx/jdix/compare/jdix-nix-eval-v1.9.0...jdix-nix-eval-v1.10.0) - 2026-12-29

### Added

- polish library APIs and docs for mise integration ([#1237](https://github.com/jdx/jdix/pull/1237))

### Fixed

- *(eval)* allow projects 17% more evaluation work ([#1225](https://github.com/jdx/jdix/pull/1225))
- *(lock)* use a separate pin where an input declares follows ([#1224](https://github.com/jdx/jdix/pull/1224))

### Other

- *(store)* hash and index a large source while it is written ([#1216](https://github.com/jdx/jdix/pull/1216))

## [1.8.1](https://github.com/jdx/jdix/compare/jdix-nix-eval-v1.8.0...jdix-nix-eval-v1.8.1) - 2026-12-27

### Fixed

- *(nix-eval)* evaluate Haskell packages of current nixpkgs ([#1190](https://github.com/jdx/jdix/pull/1190))

## [1.8.0](https://github.com/jdx/jdix/compare/jdix-nix-eval-v1.7.0...jdix-nix-eval-v1.8.0) - 2026-12-27

### Fixed

- *(flake)* name jdix lock when flake.lock lacks an input ([#1129](https://github.com/jdx/jdix/pull/1129))

## [1.7.0](https://github.com/jdx/jdix/compare/jdix-nix-eval-v1.6.0...jdix-nix-eval-v1.7.0) - 2026-12-26

### Added

- *(jdix)* build what evaluation reads ([#1105](https://github.com/jdx/jdix/pull/1105))

### Fixed

- *(nix-build)* allow a flake input with 1,000,000 files and directories ([#1103](https://github.com/jdx/jdix/pull/1103))
- *(nix-eval)* allow as many nested calls as Nix ([#1104](https://github.com/jdx/jdix/pull/1104))

## [1.6.0](https://github.com/jdx/jdix/compare/jdix-nix-eval-v1.5.0...jdix-nix-eval-v1.6.0) - 2026-12-25

### Added

- *(nix-build)* let one downloaded flake input unpack to 3 GiB ([#1082](https://github.com/jdx/jdix/pull/1082))

### Fixed

- escape control characters in derivation errors and flake output ([#1062](https://github.com/jdx/jdix/pull/1062))
- *(nix-build)* keep what flake.nix declares in the lock of an overridden input ([#1059](https://github.com/jdx/jdix/pull/1059))
- keep flake.lock key order and name the lock file in errors ([#1047](https://github.com/jdx/jdix/pull/1047))

## [1.5.0](https://github.com/jdx/jdix/compare/jdix-nix-eval-v1.4.0...jdix-nix-eval-v1.5.0) - 2026-12-25

### Fixed

- *(nixpkgs)* select common tools such as nodejs, ruby and neovim ([#1037](https://github.com/jdx/jdix/pull/1037))

### Other

- *(flake)* reuse saved evaluations that fetched pinned sources ([#1039](https://github.com/jdx/jdix/pull/1039))

## [1.4.0](https://github.com/jdx/jdix/compare/jdix-nix-eval-v1.3.0...jdix-nix-eval-v1.4.0) - 2026-12-24

### Added

- say how to repair a lock that disagrees with flake.nix ([#1001](https://github.com/jdx/jdix/pull/1001))
- *(nix-eval)* support counted groups in match and split ([#945](https://github.com/jdx/jdix/pull/945))
- *(nix-build)* evaluate flakes whose unused inputs cannot be fetched ([#803](https://github.com/jdx/jdix/pull/803))

### Fixed

- *(nix-eval)* accept a locked input for an outputs argument with a default ([#1009](https://github.com/jdx/jdix/pull/1009))
- *(lock)* keep the entries of inputs that only outputs names ([#1005](https://github.com/jdx/jdix/pull/1005))
- *(nix-eval)* ignore the nixConfig of locked inputs ([#1004](https://github.com/jdx/jdix/pull/1004))
- *(lock)* accept encoded URLs and extra slashes as Nix does ([#990](https://github.com/jdx/jdix/pull/990))
- *(flake)* name the files and lock that Git does not track ([#967](https://github.com/jdx/jdix/pull/967))
- *(lock)* read and record pinned tarball and file inputs as Nix does ([#978](https://github.com/jdx/jdix/pull/978))
- *(flake)* check every parameter of a flake reference ([#959](https://github.com/jdx/jdix/pull/959))
- hide credentials of URLs in messages ([#944](https://github.com/jdx/jdix/pull/944))

## [1.3.0](https://github.com/jdx/jdix/compare/jdix-nix-eval-v1.2.0...jdix-nix-eval-v1.3.0) - 2026-12-23

### Fixed

- *(nix-build)* refuse local inputs that a downloaded flake names ([#901](https://github.com/jdx/jdix/pull/901))
- *(nix-eval)* ignore extra slashes in a forge URL's path ([#910](https://github.com/jdx/jdix/pull/910))
- *(nix-build)* lock flakes whose outputs contain path literals ([#902](https://github.com/jdx/jdix/pull/902))

## [1.2.0](https://github.com/jdx/jdix/compare/jdix-nix-eval-v1.1.0...jdix-nix-eval-v1.2.0) - 2026-12-23

### Added

- *(nix-eval)* accept lock refs that start with a capital letter ([#895](https://github.com/jdx/jdix/pull/895))
- *(nix-eval)* accept store-path locks under nixpkgs channel names ([#892](https://github.com/jdx/jdix/pull/892))
- *(nix-eval)* support getFlake on the flake's own store path ([#894](https://github.com/jdx/jdix/pull/894))
- *(nix-eval)* support builtins.getFlake of pinned HTTPS tarballs ([#851](https://github.com/jdx/jdix/pull/851))
- *(nix-eval)* support getFlake of a pinned GitHub commit ([#817](https://github.com/jdx/jdix/pull/817))
- *(nix-eval)* accept escaped hash characters in tarball URLs ([#825](https://github.com/jdx/jdix/pull/825))
- *(nix-eval)* accept file inputs from any HTTPS host ([#796](https://github.com/jdx/jdix/pull/796))
- *(nix-eval)* accept a channel name locked to its own release archive ([#888](https://github.com/jdx/jdix/pull/888))
- *(nix-eval)* accept tarball locks that repeat the declared URL ([#883](https://github.com/jdx/jdix/pull/883))
- *(nix-eval)* accept tarball inputs locked to an immutable link ([#878](https://github.com/jdx/jdix/pull/878))
- *(nix-eval)* let scopedImport sets replace operators ([#860](https://github.com/jdx/jdix/pull/860))
- *(nix)* apply inputs.self options only to Git trees ([#806](https://github.com/jdx/jdix/pull/806))
- *(nix-eval)* share a large module between files with equal bytes ([#789](https://github.com/jdx/jdix/pull/789))
- *(eval)* select directories in locked git inputs ([#826](https://github.com/jdx/jdix/pull/826))
- *(nix-eval)* bind relative path inputs to their flake's verified tree ([#763](https://github.com/jdx/jdix/pull/763))
- *(nix-eval)* read files in the closure of a built output ([#844](https://github.com/jdx/jdix/pull/844))
- *(nix-eval)* support builtins.scopedImport ([#845](https://github.com/jdx/jdix/pull/845))
- *(nix-eval)* order paths by their absolute text ([#835](https://github.com/jdx/jdix/pull/835))
- *(nix-eval)* accept the small and Darwin channels of a stable release ([#818](https://github.com/jdx/jdix/pull/818))
- *(nix-eval)* read large let-bound sets of a generated module lazily ([#773](https://github.com/jdx/jdix/pull/773))
- *(nix-eval)* define every prefixed builtin as a global ([#809](https://github.com/jdx/jdix/pull/809))
- *(nix-eval)* support builtins.trace ([#788](https://github.com/jdx/jdix/pull/788))
- *(nix-eval)* support builtins.fetchGit with submodules ([#741](https://github.com/jdx/jdix/pull/741))
- *(nix-eval)* accept stacked regex quantifiers in match and split ([#744](https://github.com/jdx/jdix/pull/744))
- *(nix)* support submodules and multi-option queries on locked git inputs ([#738](https://github.com/jdx/jdix/pull/738))
- *(nix-eval)* support locked release tarballs, github archives without lastModified, and raw.githubusercontent.com JSON files ([#733](https://github.com/jdx/jdix/pull/733))
- *(nix)* support `type = "sourcehut"` locked flake inputs ([#732](https://github.com/jdx/jdix/pull/732))
- *(nix-eval)* support builtins.toPath and __toPath ([#731](https://github.com/jdx/jdix/pull/731))
- *(nix-eval,nix-build)* preserve and stage builtins.toFile generated texts ([#725](https://github.com/jdx/jdix/pull/725))
- *(store,eval)* support sha1 and md5 fixed-output hashes ([#722](https://github.com/jdx/jdix/pull/722))

### Fixed

- *(nix-eval)* accept FlakeHub locks without lastModified ([#900](https://github.com/jdx/jdix/pull/900))
- *(nix-eval)* let locked flakes follow each other ([#802](https://github.com/jdx/jdix/pull/802))
- *(nix-eval)* read a Base64 outputHash as loosely as Nix does ([#887](https://github.com/jdx/jdix/pull/887))
- *(nix-eval)* read or after a simple expression as an argument ([#885](https://github.com/jdx/jdix/pull/885))
- *(nix-eval)* do not blame the Git host for an invalid narHash ([#881](https://github.com/jdx/jdix/pull/881))
- *(nix-eval)* say when builtins.fetchGit refuses a host ([#876](https://github.com/jdx/jdix/pull/876))
- *(nix-eval)* report a renamed store copy as missing in pathExists ([#871](https://github.com/jdx/jdix/pull/871))
- *(nix-eval)* accept flake directories with extra slashes ([#872](https://github.com/jdx/jdix/pull/872))
- *(nix-eval)* accept an empty output hash with an explicit algorithm ([#865](https://github.com/jdx/jdix/pull/865))
- *(nix-eval)* ignore slashes after a github URL's path ([#765](https://github.com/jdx/jdix/pull/765))
- *(nix-eval)* honor redefined operator names ([#847](https://github.com/jdx/jdix/pull/847))
- *(nix-eval)* ignore other top-level attributes of a locked input ([#793](https://github.com/jdx/jdix/pull/793))
- *(nix-eval)* accept a child's follows path that its parent replaces ([#750](https://github.com/jdx/jdix/pull/750))
- *(nix-eval)* accept channel archive URLs that repeat the locked revision ([#800](https://github.com/jdx/jdix/pull/800))
- *(nix-eval)* read files next to an attribute's position ([#815](https://github.com/jdx/jdix/pull/815))
- *(nix-eval)* copy paths rebuilt from text without context ([#827](https://github.com/jdx/jdix/pull/827))
- *(nix-eval)* accept the null device as an empty file input ([#782](https://github.com/jdx/jdix/pull/782))
- *(nix-eval)* ignore stale follows overrides that rename an input ([#756](https://github.com/jdx/jdix/pull/756))
- *(nix-eval)* accept dated, qualified and slashed GitHub refs in locked inputs ([#764](https://github.com/jdx/jdix/pull/764))
- *(nix-eval)* accept nested overrides in a replaced input ([#842](https://github.com/jdx/jdix/pull/842))
- *(nix-eval)* accept every source form in a replaced input ([#798](https://github.com/jdx/jdix/pull/798))
- *(nix-eval)* accept the full spellings of an indirect input ([#792](https://github.com/jdx/jdix/pull/792))
- *(nix-eval)* decode nixpkgs' Typst package catalog ([#771](https://github.com/jdx/jdix/pull/771))
- *(nix-eval)* accept a directory and a ref in one forge URL query ([#769](https://github.com/jdx/jdix/pull/769))
- *(nix-eval)* accept GitHub names that differ in case within a lock node ([#749](https://github.com/jdx/jdix/pull/749))
- *(nix-eval)* copy directories inside filtered copies ([#823](https://github.com/jdx/jdix/pull/823))
- *(nix-eval)* accept recursive sets in flake input declarations ([#819](https://github.com/jdx/jdix/pull/819))
- *(nix-eval)* answer pathExists beside a toFile result ([#816](https://github.com/jdx/jdix/pull/816))
- *(nix-eval)* accept a trailing slash in a fetchGit URL ([#808](https://github.com/jdx/jdix/pull/808))
- *(nix)* accept a forge URL that names the forge's own host ([#801](https://github.com/jdx/jdix/pull/801))
- *(nix-eval)* let a path join walk above its source root ([#799](https://github.com/jdx/jdix/pull/799))
- *(nix-eval)* resolve empty and dot components in paths into a built output ([#794](https://github.com/jdx/jdix/pull/794))
- *(nix-eval)* accept file and tarball inputs that declare their type ([#776](https://github.com/jdx/jdix/pull/776))
- *(nix-eval)* allow a second large generated module in one evaluation ([#772](https://github.com/jdx/jdix/pull/772))
- *(nix-eval)* fit three nixpkgs revisions in the source budgets ([#770](https://github.com/jdx/jdix/pull/770))
- *(nix-eval)* ignore empty components in follows paths ([#757](https://github.com/jdx/jdix/pull/757))
- *(nix-eval)* accept indirect flake-parts pinned to its official repository ([#753](https://github.com/jdx/jdix/pull/753))
- *(nix-eval)* accept percent-encoded FlakeHub version ranges ([#752](https://github.com/jdx/jdix/pull/752))
- *(nix-eval)* evaluate an input under its locked flake flag ([#751](https://github.com/jdx/jdix/pull/751))
- *(nix-eval)* accept GitLab inputs on another host ([#747](https://github.com/jdx/jdix/pull/747))
- *(nix-eval)* accept registry names in replaced input declarations ([#748](https://github.com/jdx/jdix/pull/748))
- *(nix-eval)* reimplement source filtering from documented behavior ([#805](https://github.com/jdx/jdix/pull/805))
- *(nix-eval)* reimplement readFile references from documented behavior ([#804](https://github.com/jdx/jdix/pull/804))
- *(nix-eval)* accept a flake flag next to follows ([#777](https://github.com/jdx/jdix/pull/777))
- *(nix-eval)* accept GitLab refs written in a flake URL ([#754](https://github.com/jdx/jdix/pull/754))
- *(nix-eval)* keep source links that leave their root after an import ([#745](https://github.com/jdx/jdix/pull/745))
- *(nix-eval)* attach verified store references as Opaque context in IFD readFile ([#734](https://github.com/jdx/jdix/pull/734))
- *(nix-eval)* raise nixpkgs profile JSON and depth limits ([#726](https://github.com/jdx/jdix/pull/726))
- *(nix-eval)* restore archive origins and directory pathExists checks ([#721](https://github.com/jdx/jdix/pull/721))
- *(nix-eval)* support beta and historical NixOS channel release tarballs ([#720](https://github.com/jdx/jdix/pull/720))
- *(nix-eval)* support nested and direct URL flake input overrides ([#719](https://github.com/jdx/jdix/pull/719))

### Other

- *(nix-eval)* search only the states a match can reach ([#828](https://github.com/jdx/jdix/pull/828))
- *(nix-eval)* describe credentials for evaluated fetches ([#889](https://github.com/jdx/jdix/pull/889))
- *(nix-eval)* continue evaluation after an import from a derivation ([#880](https://github.com/jdx/jdix/pull/880))
- *(nix-eval)* look up genericClosure string keys by hash ([#850](https://github.com/jdx/jdix/pull/850))
- *(nix-eval)* charge a shared update only for what it allocates ([#829](https://github.com/jdx/jdix/pull/829))

## [1.0.0](https://github.com/jdx/jdix/compare/jdix-nix-eval-v0.0.4...jdix-nix-eval-v1.0.0) - 2026-12-20

### Added

- *(nix-eval)* support pure builtins.fetchurl with pinned sha256 ([#698](https://github.com/jdx/jdix/pull/698))
- *(jdix)* port jdx.dev CLI features, completions, effects, schema, self-update, and MCP ([#691](https://github.com/jdx/jdix/pull/691))
- *(flake)* support remote flake installables and built-in nixpkgs alias ([#663](https://github.com/jdx/jdix/pull/663))
- *(eval,flake,cli)* honor --impure (builtins.getEnv) in evaluating flake commands ([#659](https://github.com/jdx/jdix/pull/659))
- *(nix-eval)* evaluate locked generic git and git+file inputs ([#629](https://github.com/jdx/jdix/pull/629))
- *(nix-eval)* resolve relative paths and imports lazily in eval --file ([#624](https://github.com/jdx/jdix/pull/624))
- *(nix-eval,nix-build)* materialize .drv recipes referenced as derivation sources ([#589](https://github.com/jdx/jdix/pull/589))
- *(nix-eval,nix-build)* bind reused IFD outputs to evaluated NAR digests ([#588](https://github.com/jdx/jdix/pull/588))
- *(nix-eval)* write JSON floats with Nix 2.36 Grisu2 layout ([#576](https://github.com/jdx/jdix/pull/576))
- *(nix-eval)* lex deprecated unquoted URI tokens as strings ([#601](https://github.com/jdx/jdix/pull/601))
- *(nix-eval)* support byte-offset substrings across UTF-8 characters ([#577](https://github.com/jdx/jdix/pull/577))

### Fixed

- *(deps)* update base64, sha1, and sha2 ([#678](https://github.com/jdx/jdix/pull/678))
- *(nix-eval)* export local root subpath copies from builtins.path ([#645](https://github.com/jdx/jdix/pull/645))
- *(nix-eval)* accept trailing ASCII whitespace in SRI outputHash ([#631](https://github.com/jdx/jdix/pull/631))
- *(nix-eval)* export subpath and filtered copies of fetched trees and grants ([#627](https://github.com/jdx/jdix/pull/627))
- *(nix-eval)* print failing members inline as «error: ...» in display mode ([#621](https://github.com/jdx/jdix/pull/621))
- *(nix-eval)* canonicalize long path joins before checking MAX_PATH ([#617](https://github.com/jdx/jdix/pull/617))
- *(nix-eval)* preserve verified origin for set outPath concatenation ([#592](https://github.com/jdx/jdix/pull/592)) ([#616](https://github.com/jdx/jdix/pull/616))
- *(nix-eval)* split archive capacity from work-budget Error::Limit ([#613](https://github.com/jdx/jdix/pull/613))

## [0.0.4](https://github.com/jdx/jdix/compare/mise-pkg-nix-eval-v0.0.3...mise-pkg-nix-eval-v0.0.4) - 2026-12-20

### Added

- show progress for fetches, substitution, builds, evaluation and store work ([#571](https://github.com/jdx/jdix/pull/571))
- *(nix-eval)* builtins.bitAnd, bitOr and bitXor ([#555](https://github.com/jdx/jdix/pull/555))
- *(jdix)* native CLI and Nix 2.36 shim over a shared flake layer ([#523](https://github.com/jdx/jdix/pull/523))
- *(nix-build)* reuse local flake evaluations when nothing they read changed ([#464](https://github.com/jdx/jdix/pull/464))
- *(nix-eval)* fetch pinned Git commits with builtins.fetchGit ([#448](https://github.com/jdx/jdix/pull/448))

### Fixed

- *(nix-eval)* accept FlakeHub releases, small channels and maintenance refs ([#453](https://github.com/jdx/jdix/pull/453))
- *(nix-eval)* split with any expression builtins.match accepts ([#449](https://github.com/jdx/jdix/pull/449))
- *(nix-eval)* fit real projects in the Nixpkgs closure limits ([#457](https://github.com/jdx/jdix/pull/457))
- *(nix-eval)* accept ?rev= on a GitHub input replaced by follows ([#454](https://github.com/jdx/jdix/pull/454))
- *(nix-eval)* keep source access through lexical and interpolated paths like Nix ([#452](https://github.com/jdx/jdix/pull/452))
- *(nix-eval)* name the source when evaluation needs a fetch but has no fetcher ([#428](https://github.com/jdx/jdix/pull/428))
- *(nix-eval)* match anchors anywhere in a branch, like Nix ([#426](https://github.com/jdx/jdix/pull/426))
- *(nix-eval)* treat absolute path literals as inert paths ([#408](https://github.com/jdx/jdix/pull/408))
- *(nix-eval)* split on a repeated single literal as Nix does ([#414](https://github.com/jdx/jdix/pull/414))
- *(nix-eval)* allow depth 2048 for nixpkgs evaluations ([#412](https://github.com/jdx/jdix/pull/412))
- *(nix-eval)* accept a disabled __noChroot as Nix does ([#411](https://github.com/jdx/jdix/pull/411))

## [0.0.3](https://github.com/jdx/mise-pkg/compare/mise-pkg-nix-eval-v0.0.2...mise-pkg-nix-eval-v0.0.3) - 2026-12-19

### Added

- *(nix-eval)* fetch files and named tarballs, and refuse unlocked fetches as Nix does ([#402](https://github.com/jdx/mise-pkg/pull/402))
- *(nix-build)* realize derivation outputs that evaluation reads ([#395](https://github.com/jdx/mise-pkg/pull/395))
- *(store)* read verified input NARs on demand from reopenable caches ([#387](https://github.com/jdx/mise-pkg/pull/387))
- *(nix-eval)* fetch sources the evaluated code locks itself ([#379](https://github.com/jdx/mise-pkg/pull/379))
- *(nix)* evaluate recipe references and transitive build dependencies ([#349](https://github.com/jdx/mise-pkg/pull/349))
- *(nix)* evaluate NixOS bootloader configurations with builtins.toXML ([#348](https://github.com/jdx/mise-pkg/pull/348))
- *(nix)* filter project sources with nix-gitignore and hash local files ([#346](https://github.com/jdx/mise-pkg/pull/346))
- *(nix-build)* allow larger evaluations for pinned nixpkgs flakes ([#332](https://github.com/jdx/mise-pkg/pull/332))
- *(nix-build)* resume flake evaluation with approved Git and generated inputs ([#327](https://github.com/jdx/mise-pkg/pull/327))
- *(nix-eval)* plan and import generated Nix expressions ([#290](https://github.com/jdx/mise-pkg/pull/290))
- *(nix-build)* resolve authorized shallow Git trees on demand ([#318](https://github.com/jdx/mise-pkg/pull/318))
- *(nix-eval)* resolve pinned shallow Git trees from verified inputs ([#300](https://github.com/jdx/mise-pkg/pull/300))
- *(nix-eval)* resolve bare nixpkgs from an exact indirect pin ([#293](https://github.com/jdx/mise-pkg/pull/293))
- *(nix-eval)* resolve pinned GitHub trees outside flake locks ([#274](https://github.com/jdx/mise-pkg/pull/274))
- *(nix-eval)* bind implicit flake-utils from exact indirect pins ([#264](https://github.com/jdx/mise-pkg/pull/264))
- *(nix-eval)* match structured GitHub and GitLab flake inputs ([#262](https://github.com/jdx/mise-pkg/pull/262))
- *(nix-build)* build input-addressed derivations with several outputs ([#198](https://github.com/jdx/mise-pkg/pull/198))
- *(nix-eval)* accept read-only flake settings used by nixvim and devenv ([#263](https://github.com/jdx/mise-pkg/pull/263))
- *(nix-eval)* resolve locked GitHub Git inputs ([#247](https://github.com/jdx/mise-pkg/pull/247))
- *(nix-eval)* reuse verified GitHub inputs in fetchTree ([#261](https://github.com/jdx/mise-pkg/pull/261))
- *(nix-eval)* match end-of-input branches inside captures ([#253](https://github.com/jdx/mise-pkg/pull/253))
- *(nix-eval)* encode fixed-point decimals in JSON and structured attributes ([#255](https://github.com/jdx/mise-pkg/pull/255))
- *(nix-eval)* split on anchored runs and literal alternatives ([#238](https://github.com/jdx/mise-pkg/pull/238))
- *(nix-eval)* accept pinned unstable channel release archives ([#243](https://github.com/jdx/mise-pkg/pull/243))
- *(nix-eval)* import verified lexical module paths ([#241](https://github.com/jdx/mise-pkg/pull/241))
- *(nix-eval)* parse bounded decimal literals ([#245](https://github.com/jdx/mise-pkg/pull/245))
- *(nix-eval)* read verified files through lexical path strings ([#239](https://github.com/jdx/mise-pkg/pull/239))
- *(nix-eval)* confine imports of copied subdirectories to their own roots ([#231](https://github.com/jdx/mise-pkg/pull/231))
- *(nix-eval)* expose lazy builtin fields in verified closures ([#225](https://github.com/jdx/mise-pkg/pull/225))
- *(nix-eval)* match nested version captures and split padded separators ([#217](https://github.com/jdx/mise-pkg/pull/217))
- *(nix-build)* fetch locked git inputs over smart HTTP ([#196](https://github.com/jdx/mise-pkg/pull/196))
- *(nix-eval)* support nixpkgs store path checks ([#203](https://github.com/jdx/mise-pkg/pull/203))
- *(nix-eval)* resolve exact revision queries and pinned child overrides ([#207](https://github.com/jdx/mise-pkg/pull/207))
- *(nix-eval)* compare reconstructed archive roots without granting file access ([#205](https://github.com/jdx/mise-pkg/pull/205))
- *(nix-eval)* inspect verified archive entries with readFileType ([#201](https://github.com/jdx/mise-pkg/pull/201))
- *(nix-eval)* ignore untrusted cache hints in locked flakes ([#199](https://github.com/jdx/mise-pkg/pull/199))
- *(nix-eval)* import large generated sets in verified flake closures ([#172](https://github.com/jdx/mise-pkg/pull/172))
- *(nix-eval)* report the target language version for Nix 2.36 ([#181](https://github.com/jdx/mise-pkg/pull/181))
- *(nix-eval)* support builtins.filterSource on verified archives ([#183](https://github.com/jdx/mise-pkg/pull/183))
- *(nix-eval)* support source positions and verified path interpolation ([#182](https://github.com/jdx/mise-pkg/pull/182))
- *(nix-build)* expose local Git flake revision metadata ([#174](https://github.com/jdx/mise-pkg/pull/174))
- *(nix-eval)* allow repeated captures before suffix patterns ([#176](https://github.com/jdx/mise-pkg/pull/176))
- *(nix-eval)* handle version patterns in match and split ([#168](https://github.com/jdx/mise-pkg/pull/168))
- *(nix-eval)* support stable sorting with builtins.sort ([#163](https://github.com/jdx/mise-pkg/pull/163))
- *(nix-build)* evaluate nested local flake roots ([#159](https://github.com/jdx/mise-pkg/pull/159))
- *(nix-eval)* budget separately for verified flake closures ([#160](https://github.com/jdx/mise-pkg/pull/160))
- *(nix-eval)* match optional capture groups in nixpkgs path checks ([#152](https://github.com/jdx/mise-pkg/pull/152))
- *(nix-eval)* resolve flake app programs and their build closures ([#143](https://github.com/jdx/mise-pkg/pull/143))
- *(nix-eval)* support leading anchors in builtins.match ([#150](https://github.com/jdx/mise-pkg/pull/150))
- *(nix-eval)* filter paths from verified source archives ([#145](https://github.com/jdx/mise-pkg/pull/145))
- *(nix-eval)* support JSON encoding and repeated captures in nixpkgs expressions ([#129](https://github.com/jdx/mise-pkg/pull/129))
- *(nix-eval)* select development shells from verified flakes ([#134](https://github.com/jdx/mise-pkg/pull/134))
- *(nix-build)* substitute or build a flake closure into a private prefix ([#122](https://github.com/jdx/mise-pkg/pull/122))
- *(nix-eval)* import flake inputs from the verified archive root ([#117](https://github.com/jdx/mise-pkg/pull/117))
- *(nix-eval)* support builtins.div and builtins.parseDrvName ([#114](https://github.com/jdx/mise-pkg/pull/114))
- *(nix-build)* fetch locked flake inputs through a caller transport ([#106](https://github.com/jdx/mise-pkg/pull/106))
- *(nix-eval)* evaluate impure overlay discovery under pure evaluation ([#110](https://github.com/jdx/mise-pkg/pull/110))
- *(nix-eval)* support SHA-512 fixed-output derivations ([#102](https://github.com/jdx/mise-pkg/pull/102))
- *(nix-eval)* support bare SHA-256 base64 and split on bracket runs ([#100](https://github.com/jdx/mise-pkg/pull/100))
- *(nix-eval)* resolve larger nixpkgs graphs with named paths and suffix matches ([#99](https://github.com/jdx/mise-pkg/pull/99))
- *(nix-eval)* resolve pinned nixpkgs outputs without system Nix ([#96](https://github.com/jdx/mise-pkg/pull/96))
- *(nix-eval)* compute logical paths from verified derivation inputs ([#95](https://github.com/jdx/mise-pkg/pull/95))
- *(nix-eval)* preserve string dependencies in verified archives ([#93](https://github.com/jdx/mise-pkg/pull/93))
- *(nix-eval)* interpolate string-coercible sets in verified archives ([#91](https://github.com/jdx/mise-pkg/pull/91))
- *(nix-eval)* enumerate pinned nixpkgs and evaluate package overrides ([#90](https://github.com/jdx/mise-pkg/pull/90))
- *(nix-eval)* inspect derivation metadata in verified archives ([#89](https://github.com/jdx/mise-pkg/pull/89))
- *(nix-eval)* evaluate nixpkgs attribute graphs and archive paths ([#88](https://github.com/jdx/mise-pkg/pull/88))
- *(nix-eval)* evaluate lazy list membership and Nix string operations ([#87](https://github.com/jdx/mise-pkg/pull/87))
- *(nix-eval)* evaluate nixpkgs version and platform expressions ([#86](https://github.com/jdx/mise-pkg/pull/86))
- *(nix-eval)* import files on demand from verified Nix archives ([#84](https://github.com/jdx/mise-pkg/pull/84))
- *(nix-eval)* compare Nix versions and evaluate explicit version gates ([#82](https://github.com/jdx/mise-pkg/pull/82))
- *(nix-eval)* read Cargo metadata and match pinned GitHub inputs ([#80](https://github.com/jdx/mise-pkg/pull/80))
- *(nix-eval)* resolve sibling outputs and verified input hashes ([#79](https://github.com/jdx/mise-pkg/pull/79))
- *(nix-eval)* read package versions from bundled JSON manifests ([#78](https://github.com/jdx/mise-pkg/pull/78))
- *(nix-eval)* group platform capabilities and filter package lists ([#77](https://github.com/jdx/mise-pkg/pull/77))
- *(nix-eval)* support callable attribute sets with __functor ([#76](https://github.com/jdx/mise-pkg/pull/76))
- *(nix-eval)* collect and merge per-system flake outputs ([#74](https://github.com/jdx/mise-pkg/pull/74))
- *(nix-eval)* support builtins.foldl' in flake expressions ([#72](https://github.com/jdx/mise-pkg/pull/72))
- *(nix-eval)* read verified source-only inputs in offline flake plans ([#68](https://github.com/jdx/mise-pkg/pull/68))
- *(nix-eval)* honor locked follows overrides for child flake inputs ([#65](https://github.com/jdx/mise-pkg/pull/65))
- *(nix-eval)* plan packages from locked flake input graphs ([#60](https://github.com/jdx/mise-pkg/pull/60))
- *(nix-eval)* check declarations across locked flake trees ([#59](https://github.com/jdx/mise-pkg/pull/59))
- *(nix-eval)* check root flake declarations against pinned inputs ([#54](https://github.com/jdx/mise-pkg/pull/54))
- *(nix-eval)* resolve pinned flake inputs and follows offline ([#48](https://github.com/jdx/mise-pkg/pull/48))
- *(nix-eval)* resolve package aliases through self.outputs ([#49](https://github.com/jdx/mise-pkg/pull/49))
- *(nix-eval)* generate package arguments with genList and concatMap ([#46](https://github.com/jdx/mise-pkg/pull/46))
- *(nix-eval)* resolve default package aliases through self.packages ([#45](https://github.com/jdx/mise-pkg/pull/45))
- *(nix-eval)* build lazy package sets with mapAttrs and removeAttrs ([#44](https://github.com/jdx/mise-pkg/pull/44))
- *(nix-eval)* select package inputs with functionArgs and intersectAttrs ([#42](https://github.com/jdx/mise-pkg/pull/42))
- *(nix-eval)* inspect value types without forcing their contents ([#40](https://github.com/jdx/mise-pkg/pull/40))
- *(nix-eval)* combine lazy lists with builtins.concatLists ([#39](https://github.com/jdx/mise-pkg/pull/39))
- *(nix-eval)* pass relative path values to bundle imports ([#38](https://github.com/jdx/mise-pkg/pull/38))
- *(nix-eval)* resolve directory aliases within source bundles ([#37](https://github.com/jdx/mise-pkg/pull/37))
- *(nix-eval)* plan multi-file flakes from in-memory sources ([#30](https://github.com/jdx/mise-pkg/pull/30))
- *(nix-eval)* evaluate lazy boolean guards and assertions ([#29](https://github.com/jdx/mise-pkg/pull/29))
- *(nix-eval)* capture raw function arguments and test attribute paths ([#27](https://github.com/jdx/mise-pkg/pull/27))
- *(nix-eval)* compare values and resolve lazy with scopes ([#26](https://github.com/jdx/mise-pkg/pull/26))
- *(nix-eval)* parse indented strings and their interpolations ([#22](https://github.com/jdx/mise-pkg/pull/22))
- *(nix-eval)* filter lists and assemble package attributes and flags ([#23](https://github.com/jdx/mise-pkg/pull/23))
- *(nix-eval)* coerce ordinary derivation arguments to strings ([#20](https://github.com/jdx/mise-pkg/pull/20))
- *(nix-eval)* add lazy map and explicit string conversion ([#19](https://github.com/jdx/mise-pkg/pull/19))
- *(nix-eval)* support set updates, selection fallbacks and argument defaults ([#16](https://github.com/jdx/mise-pkg/pull/16))
- *(nix-eval)* support computed package paths and inherit ([#13](https://github.com/jdx/mise-pkg/pull/13))

### Fixed

- *(nix-eval)* export copies of locked flake inputs with the closure ([#385](https://github.com/jdx/mise-pkg/pull/385))
- *(nix-eval)* split on a single ASCII bracket expression ([#375](https://github.com/jdx/mise-pkg/pull/375))
- *(nix-eval)* let the Nixpkgs closure profile read rust-overlay's manifests ([#378](https://github.com/jdx/mise-pkg/pull/378))
- *(nix-eval)* read files inside filtered source copies ([#358](https://github.com/jdx/mise-pkg/pull/358))
- *(nix-eval)* ignore dot components in copied source paths ([#359](https://github.com/jdx/mise-pkg/pull/359))
- *(nix-eval)* accept follows overrides on replaced child inputs ([#357](https://github.com/jdx/mise-pkg/pull/357))
- *(nix-eval)* bind ancestor flakes and Git submodules to verified local snapshots ([#341](https://github.com/jdx/mise-pkg/pull/341))
- *(nix-eval)* resolve raw file inputs and legacy Haskell locks ([#339](https://github.com/jdx/mise-pkg/pull/339))
- *(nix-eval)* resolve pinned tarballs and cached nixpkgs store inputs ([#336](https://github.com/jdx/mise-pkg/pull/336))
- *(nix-eval)* resolve locked GitHub inputs and evaluate Sapling and Silo recipes ([#331](https://github.com/jdx/mise-pkg/pull/331))
- *(nix-eval)* support numeric settings and path validation in nixpkgs modules ([#326](https://github.com/jdx/mise-pkg/pull/326))
- *(nix-eval)* plan R packages, RStudio, Sage and KiCad from nixpkgs ([#324](https://github.com/jdx/mise-pkg/pull/324))
- *(nix-eval)* accept pinned stable NixOS channel archives ([#323](https://github.com/jdx/mise-pkg/pull/323))
- *(nix-eval)* resolve large package sets wrapped in Nix function calls ([#321](https://github.com/jdx/mise-pkg/pull/321))
- *(nix-eval)* accept dotted numeric Git refs in pinned flakes ([#301](https://github.com/jdx/mise-pkg/pull/301))
- *(nix-eval)* ignore unused follows for same-name sibling pins ([#297](https://github.com/jdx/mise-pkg/pull/297))
- *(nix-eval)* use the replacement input's flake flag for follows ([#267](https://github.com/jdx/mise-pkg/pull/267))
- *(nix-eval)* plan shells that import both Hackage and TeX Live ([#279](https://github.com/jdx/mise-pkg/pull/279))
- *(nix-eval)* identify the derivation output required by an import ([#272](https://github.com/jdx/mise-pkg/pull/272))
- *(nix-eval)* preserve the archive root when lib.fileset reconstructs a path ([#271](https://github.com/jdx/mise-pkg/pull/271))
- *(nix-eval)* resolve nested follows back to parent flakes ([#270](https://github.com/jdx/mise-pkg/pull/270))
- *(nix-eval)* allow larger verified development shells ([#268](https://github.com/jdx/mise-pkg/pull/268))
- *(nix-eval)* follow flake package search order and quoted paths ([#251](https://github.com/jdx/mise-pkg/pull/251))
- *(nix-build)* stage copied local flake subpaths ([#230](https://github.com/jdx/mise-pkg/pull/230))
- *(nix-eval)* accept recursive flake roots with literal inputs ([#227](https://github.com/jdx/mise-pkg/pull/227))
- *(nix-eval)* accept named GitHub ref queries in locked flakes ([#222](https://github.com/jdx/mise-pkg/pull/222))
- *(nix-eval)* decode escaped punctuation in double-quoted strings ([#214](https://github.com/jdx/mise-pkg/pull/214))
- *(nix-eval)* accept one extra padding byte in SHA-256 output hashes ([#194](https://github.com/jdx/mise-pkg/pull/194))
- *(nix-eval)* hash verified patch files named by lexical strings ([#184](https://github.com/jdx/mise-pkg/pull/184))
- *(nix-eval)* preserve user metadata in structured derivations ([#192](https://github.com/jdx/mise-pkg/pull/192))
- *(nix-eval)* allow filename suffixes on verified paths ([#189](https://github.com/jdx/mise-pkg/pull/189))
- *(nix-eval)* honor follows overrides of HTTPS archive inputs ([#175](https://github.com/jdx/mise-pkg/pull/175))
- *(nix-eval)* honor empty follows references to the flake root ([#186](https://github.com/jdx/mise-pkg/pull/186))
- *(nix-eval)* match Nix archive parents and copied flake roots ([#166](https://github.com/jdx/mise-pkg/pull/166))
- *(nix-eval)* honor follows overrides of qualified forge URLs ([#170](https://github.com/jdx/mise-pkg/pull/170))
- *(nix-eval)* accept locked nixpkgs shorthand with an exact named ref ([#180](https://github.com/jdx/mise-pkg/pull/180))
- *(nix)* accept unpadded SRI in fixed output hashes ([#158](https://github.com/jdx/mise-pkg/pull/158))
- *(nix-eval)* preserve Darwin derivation sandbox metadata ([#156](https://github.com/jdx/mise-pkg/pull/156))
- *(nix-eval)* address review of the flake closure API ([#121](https://github.com/jdx/mise-pkg/pull/121))
- *(nix-eval)* parse larger Cargo.lock files in the nixpkgs profile ([#141](https://github.com/jdx/mise-pkg/pull/141))
- *(nix-eval)* defer source fetch errors until a fetcher is called ([#137](https://github.com/jdx/mise-pkg/pull/137))
- *(nix-eval)* fit larger nixpkgs closures in the parser token budget ([#136](https://github.com/jdx/mise-pkg/pull/136))
- *(nix-eval)* defer blocked input paths until evaluation ([#70](https://github.com/jdx/mise-pkg/pull/70))

### Other

- *(nix-eval)* pin standalone links from filtered input views ([#374](https://github.com/jdx/mise-pkg/pull/374))
- *(nix-eval)* rebuild filtered copy NARs only for the final closure ([#367](https://github.com/jdx/mise-pkg/pull/367))
- *(nix-eval)* pass lexically bound variables without new thunks ([#362](https://github.com/jdx/mise-pkg/pull/362))
- *(nix-eval)* freeze parsed set bindings into sorted slices ([#364](https://github.com/jdx/mise-pkg/pull/364))
- *(nix-build)* stream cached NARs for offline flake declaration checks ([#343](https://github.com/jdx/mise-pkg/pull/343))
- *(nix-eval)* reuse string literals and repeated identifiers ([#344](https://github.com/jdx/mise-pkg/pull/344))
- *(nix-eval)* reduce repeated work when evaluating flake closures ([#320](https://github.com/jdx/mise-pkg/pull/320))
- *(nix-eval)* reduce peak memory for large flake closures ([#317](https://github.com/jdx/mise-pkg/pull/317))
- *(nix-eval)* avoid serializing the closure twice when exporting JSON ([#292](https://github.com/jdx/mise-pkg/pull/292))
- *(nix-eval)* share empty lists and compact immutable list storage ([#303](https://github.com/jdx/mise-pkg/pull/303))
- *(nix-eval)* reduce peak memory when planning large development shells ([#288](https://github.com/jdx/mise-pkg/pull/288))
- *(nix-eval)* reuse parsed names across repeated function calls ([#275](https://github.com/jdx/mise-pkg/pull/275))
- *(nix-eval)* reduce allocation for single function arguments ([#265](https://github.com/jdx/mise-pkg/pull/265))
- *(nix-eval)* defer genList index allocation until first use ([#257](https://github.com/jdx/mise-pkg/pull/257))
- *(nix-eval)* reduce memory use when evaluating verified flakes ([#252](https://github.com/jdx/mise-pkg/pull/252))
- *(nix-eval)* share parsed names across attribute sets ([#228](https://github.com/jdx/mise-pkg/pull/228))
- *(nix-eval)* reuse branch frames during verified closure evaluation ([#223](https://github.com/jdx/mise-pkg/pull/223))
- *(nix-eval)* skip sorting shared sets with evaluated fields ([#216](https://github.com/jdx/mise-pkg/pull/216))
- *(nix-eval)* speed up small updates to large attribute sets ([#220](https://github.com/jdx/mise-pkg/pull/220))
- *(nix-eval)* reduce memory used by deferred flake values ([#188](https://github.com/jdx/mise-pkg/pull/188))
- *(nix-eval)* share attribute names across set updates ([#157](https://github.com/jdx/mise-pkg/pull/157))
- *(nix-eval)* reuse lexical addresses in verified archives ([#148](https://github.com/jdx/mise-pkg/pull/148))
- *(nix-eval)* merge sorted attribute sets in balanced halves ([#103](https://github.com/jdx/mise-pkg/pull/103))
- fuzz untrusted input parsers with proptest and cargo-fuzz ([#73](https://github.com/jdx/mise-pkg/pull/73))
- forbid unsafe code through shared workspace lints ([#69](https://github.com/jdx/mise-pkg/pull/69))
- *(nix-eval)* isolate relative imports by source tree ([#58](https://github.com/jdx/mise-pkg/pull/58))
- *(nix-eval)* separate tokenization from expression parsing ([#28](https://github.com/jdx/mise-pkg/pull/28))
- *(nix-eval)* separate built-ins, scope validation and value conversion ([#25](https://github.com/jdx/mise-pkg/pull/25))

## 0.0.2 - 2026-12-16

### Added

- *(nix-eval)* inspect locked packages with lists and string interpolation ([579e446](https://github.com/jdx/mise-pkg/commit/579e4463c0298f5cba14dafe1d883b7b669b5f4f))
