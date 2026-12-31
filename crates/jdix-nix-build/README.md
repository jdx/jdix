# jdix-nix-build

Build trusted native derivations locally. Store-path builds handle input-addressed derivations with any number of outputs, such as `out`, `dev` and `lib`. Pre-relocated builds handle one output, `out`. Evaluation and execution are separate. Planning never runs a builder.

There are two build modes:

- **Store paths** (`StorePlan::from_runtime` and `BuildGraph`). On Linux, Bubblewrap mounts verified, unrelocated objects read-only at their original `/nix/store/<hash>-<name>` paths, like Nix's sandbox. On macOS, Seatbelt runs the build in a relocated copy of the closure that keeps every `<hash>-<name>` (see [below](#store-path-builds-on-macos)). Builders keep the real store paths in shebangs, rpaths and wrappers. The output is relocated afterwards, like a cached object.
- **Pre-relocated inputs** (`BuildPlan` and `RelocatedBuildGraph`). Inputs are relocated before the build and mounted at their private paths. The builder must be self-contained, and the output may not contain any `/nix/store/` reference. The native locked-flake builds and `BuildPlan::from_runtime` use this mode. It runs under Bubblewrap on Linux and Seatbelt on macOS.

Only run code you trust. The caller remains responsible for time and resource limits, supervision, verification and publication. Neither local digest authenticates an upstream artifact. `BuildGraph` realizes [fixed-output derivations](#fixed-output-derivations) natively, without running their builders. Otherwise both modes reject dynamic inputs, fixed-output or content-addressed builds, and custom sandbox policies. Store-path builds support several outputs, structured attributes (`__structuredAttrs`) with their `outputChecks`, and the [reference constraints](#reference-constraints) of ordinary derivations such as `allowedReferences`. Pre-relocated builds reject all of these. Nix's special attributes start with `__`, so an unknown one that does is rejected too. `__combine` and `__formatsOf` are accepted by name: only nixpkgs' TeX Live build script reads them, as ordinary attributes. On Linux, a store-path build gets the errors that Nix gives its builders for some [system calls](#system-calls-that-nix-refuses).

## Store-path builds on macOS

Without root there is no `/nix/store` on macOS, Seatbelt cannot mount anything, and nixpkgs' Darwin stdenv hard-codes store paths. Builds therefore use a store directory exactly as long as `/nix/store`: `/tmp/ujdix`, which nobody else can enter. Every build uses the same path unless it is one of those that [don't share](#shared-inputs), another user has it, or a process that may still run holds the build's own name, so tools that hash the paths they see, such as the linker computing a Mach-O image's UUID, still produce the same bytes on every machine.

### Shared inputs

Most builds of a user share that directory; [some have one of their own](#a-store-directory-of-its-own). An input is copied, relocated and signed once, as a clone that shares its unchanged blocks with the private store on APFS, and stays for later builds. While no build runs, the directory is in `/private/var/tmp/jdix-builds-<uid>`, mode 0700, with a record of each input and the locks. Set `JDIX_SHARE_BUILD_INPUTS=false` to give every build a [store directory of its own](#a-store-directory-of-its-own) instead, as jdix 1.8.1 and older do. Turning this on or off can change bytes that depend on the path, such as the linker's IDs in programs.

- **What a build sees:** Its profile names its own inputs and outputs. It can't list the store directory, or find out whether another object is in it: every name of 33 or more bytes is refused, whether it is there or not. So is all of `/private/var/tmp/jdix-builds-<uid>`. Both are refused to builds with a directory of their own, too. Shorter names, and names beside its own objects that start with the same 16 characters, look missing, as programs look for optional files there. A build can read the times of its inputs, which tell when they were copied, perhaps for another project. If such a build fails after a message that says so, jdix tells how to turn sharing off.
- **What it writes:** Only its own outputs. They leave the directory as soon as the builder ends, and never become an input by themselves: inputs are always copied from verified objects.
- **Checks:** Before a build, the inode, size, change time and other metadata of every file of its inputs are compared with the record. Inputs that differ are replaced first. After the builder has ended, all inputs are compared again, and inputs that are a single file are also hashed. If one changed, the build fails and its outputs are not kept. A process that an earlier build left running can cause this, as it may still write to the names of that build's outputs, see below.
- **Inputs that are a single file:** The rename to its place changes a file's change time, so a record can't show whether a process opened the file in that moment, to change it later through memory. That needs a process with permission for the name. So jdix notes the name of every output that a build may have made since the system started. A file with such a name is only added while no build runs and the whole directory is in `/private/var/tmp/jdix-builds-<uid>`, where no builder may write. For files in a directory this isn't needed: they don't move themselves, so any change of one shows.
- **Waiting:** A build waits while another one makes one of its inputs or outputs, or uses one of its outputs. It says so after 10 seconds. To add a single file as above, it waits until no other build runs. This is rare, as builds with a file that a derivation made don't share, see below: only a download that a builder made, or a graph that doesn't say how its inputs were made, can still need it. For the first 30 seconds of such a wait, other builds can still start. After that they wait, too.
- **Builds that hang:** `jdix` has no time limit for a build, so builds that wait for one that hangs wait until it ends or someone stops it, with Ctrl-C for example. That goes for builds that use its outputs, or make one of its inputs or outputs. Others go on, with two exceptions, in which all further builds of the user that share wait as well: another build has waited for 30 seconds until no build runs, as above, or the one that hangs runs alone, see below.
- **Builds that don't share:** Some programs open the store directory for listing and fail if they can't, such as rsync when it writes to `$out`. A build with `rsync` or `ormolu` among its inputs always gets a [store directory of its own](#a-store-directory-of-its-own), at once and with its own copies of its inputs. It waits for no other build, and none waits for it. The same goes for a build whose inputs are too many for Seatbelt rules with their whole names, for one with an input that is a single file and that a derivation made, other than a download with a known hash, and for every build before macOS 15. Such a file counts wherever it came from, as it can be built on one Mac and come from a cache on another. All this depends on the build alone, so its outputs are the same every time. A build also does so if macOS doesn't say when it started.
- **Builds that run alone:** If an input can't be added to the shared directory, a build waits until no other build runs, and gets a private directory at the same path that has nothing but its inputs and outputs. The wait is the same as for a single file.
- **Limits:** When the last build ends and inputs were added since the last time, those that no build used for 14 days are removed, and above 20 GB those not used for the longest time. What a killed build left goes then, too, unless its builder may still run. After a restart of the system, everything is copied again. `jdix store gc` does not touch these copies. You can delete `/private/var/tmp/jdix-builds-<uid>` while no build runs. A build that runs meanwhile fails, as later ones would not know of it. Restart the Mac before the next build then, as jdix no longer knows which outputs a process that is still running may write to.

Each build has its records (locks, process group, build directory) in a directory of its own in `/private/var/tmp/jdix-builds-<uid>/builds`, and also in the directory described next, without inputs. There jdix 1.8.1 and older find them, which build in that directory: builds of the same derivation wait for each other, and each version cleans up after the other.

### A store directory of its own

If another user's builds have `/tmp/ujdix`, or anything else is there that the executor did not make, or others could enter `/private/var/tmp/jdix-builds-<uid>`, or the build can't share as described above, it gets a store directory of its own: `/tmp/` and the first five characters of its first output's hash, such as `/tmp/y01my`, mode 0700. Outputs that record or hash the path then differ from those of `/tmp/ujdix`. A new directory gets an extended attribute marking it as the executor's and is locked before it is renamed into place without replacing anything. Another build of the same derivation waits until the directory is unlocked or gone, and says so after 10 seconds. If no other build of it runs, a process that one left running may hold the directory: `lsof` on it shows which, and the build goes on once that process ends. A build removes its directory before unlocking it, so a directory still there once the lock is free was left by a build that did not finish, and its processes may still be able to write to it. The builder's standard input is an empty file in that directory that the executor locks before starting it, so the lock stays held while any process keeps that descriptor, and the builder's process group is recorded next to it. Derivations whose first outputs share five hash characters share the store directory but not the build directory, so a new store directory records its build directory's name in a second extended attribute. Right after creating the build directory, the build also records that directory's inode and birth time, which unlike its device number survive a remount. The next build removes a left directory, and the build directory it records only if that still has the recorded identity, is on the same file system as `/private/tmp`, is this user's and is private, moving it to a new name and checking the identity again first. A directory at that name that the old build did not create stays, and then fails the build as one that already exists. A third extended attribute on the store directory says `pending` from the reservation on, and is replaced with `started` right before the builder is spawned. Removing the directory unlinks the records inside it first, but the attribute stays until the directory itself is gone, so an interrupted removal never looks like a builder that never started. The next build recovers and starts again only when no process can still run: the attribute still says `pending`, or it says `started`, both records are there, the lock is free and the process group is empty, and no process of the user mentions either directory in its arguments, through `/tmp` or canonically. A directory that records no valid build directory is left in place. When a left directory cannot be removed, the error says whether the lock is still held, in which case a process of that build still runs whatever `pgrep` finds. It gives `lsof` on the lock file, `pgrep` for the process group when known and for both directories in all four spellings, says that the `pgrep` searches alone are not enough, and gives a command that removes the store directory only. The build directory is never in that command, as the directory at its name may since be another one: the error names it with its recorded identity, as `stat -f '%i %.9FB'` prints it, to check before removing it while no build of the derivation runs. Anything inconclusive and a directory of an earlier version fail the build untouched, with a message naming both directories, how to check for the old build's processes, and the command that removes them. The build's closure is copied there with `jdix_relocate::relocate_store`, keeping every object's `<hash>-<name>`, so only those ten bytes differ in any file, link, argument or variable. nixpkgs' `remove-references-to` matches its argument against `/nix/store/` and a pattern for the hash part, so in a script for `sh`, `bash` or `dash` (UTF-8 text) the directory is also renamed where it is named without an object: as a whole word, quoted or not, as the whole default of `${name:-…}` or `${name:+…}`, and in a quoted pattern anchored to it, `s|^/nix/store/…` or `m|^/nix/store/…` with `|`, `,` or `#` as the delimiter, in a command that runs `sed`, `gsed` or `perl`, itself or right after `find -exec` or a wrapper such as `env` or `xargs`. After any other word, as in `grep -e sed -e …` or `env -i sed …`, and in an array, such a string is data. A mention anywhere else stays `/nix/store`, such as in `$out/nix/store`, in patterns that are not anchored, like those of `nuke-refs`, and in any script with a heredoc, backquotes, a `$(…)` inside double quotes or other quoting that the scan does not follow. A script over the 512 MiB limit for reading a file whole is refused if it has such a word, and so is a Python cache that names the directory and that CPython would still load if its source is also such a script. That is an unchecked hash-based cache, or one that records the size of such a source and the modification time that relocation gives it, 2 seconds after the epoch. Files in a Nix store have the time 1, so their timestamp caches become stale. The check follows links to the cache, its `__pycache__` directory and the source within the closure, and refuses such a cache if the links lead anywhere else. Hash parts, names and byte offsets are what Nix would show, so `stripHash`, unpacking by file extension and fixed-width Mach-O load commands work, and changed Mach-O images are signed again ad hoc. `NIX_STORE` names the private directory. The build directory (`NIX_BUILD_TOP`, `TMPDIR`) is `/private/tmp/mise-pkg-build-<digest>`, after a digest of the first output's name, outside the store directory and spelled without links, so that `getcwd` and `realpath` report the path the builder was given. Cargo, compilers and many other tools record their working directory, and inside the store directory they would see its canonical spelling, `/private/tmp/<5 chars>`, which cannot be restored. The store directory's lock covers the build directory too. It is created with `mkdirat`, mode 0700, never adopted: a private directory of this user already there was left by a build that did not finish, and fails the build untouched, like a leftover store directory. Through descriptors opened without following links, the executor first checks that `/private/tmp` belongs to root and is sticky, so nobody else can rename or remove what this user creates there, and then that the new directory is this user's with no access for others; a directory this call made that fails those checks is removed again. Both names are predictable, so another local user can make either first. Anything else at the store directory's path, such as another user's directory, a link, or a marked directory others can enter, is left untouched. The build then uses `/tmp/` and five random lowercase letters and digits from `/dev/urandom` instead. At least one of them is `e`, `o`, `t` or `u`, which Nix's base-32 hashes never contain, so a fallback is never another derivation's own name. Because that directory's lock no longer covers the derivation's own build directory, it also uses `mise-pkg-build-` and 32 random hex digits. Anything at the build directory's path other than a private directory of this user likewise moves only the build directory to a random name. A random name is recorded in the store directory before the build directory is created, so recovery finds it. It is only used fresh: when an entry is already there, the build picks another name, up to 64 times. Nobody else can predict these names, and in sticky `/private/tmp` nobody else can rename or remove what the build creates there. Occupying a name therefore no longer blocks a build; only filling `/tmp` with about 27 million directories could. Random names are as long as the derivation's own, so recorded paths keep their lengths. While a name is taken, though, outputs can differ from other builds wherever they record those paths or bytes derived from them, such as a hash or a compressed copy. Later builds start from the derivation's own names, so a random store directory left by a build that did not finish is never visited again and stays until it is removed. So does a random build directory whose executor was killed before recording its identity. Recovery then has only its name, which does not prove that the directory there is the one the build made, so it neither removes nor reports it. Like Nix and Linux builds, a store path outside the closure in an argument or variable, such as one whose string context was discarded, stays as it is: Seatbelt hides the host's store, so it names nothing in the build. So does `/nix/store` alone in an argument, a variable or the phases and scripts in them, which can compare one with another. A script of the closure that compares one with its own `/nix/store` sees them differ; `NIX_STORE` is what both can use.

Seatbelt denies the network, IPC and every host file except what a dynamically linked program needs to start (dyld and its shared cache), `/System/Library/CoreServices/SystemVersion.plist`, which tells it the macOS version, and the host `/bin/sh`, which Darwin's stdenv lists in `__impureHostDeps`. Of `/dev` it allows `null`, `zero`, `random`, `urandom`, the build's own descriptors in `/dev/fd`, and the links `stdin`, `stdout` and `stderr` to the first three of them. A derivation's `__sandboxProfile` never reaches the profile. The one non-empty value accepted is the rule nixpkgs' Python packages add on Darwin, `(allow mach-lookup (global-name "com.apple.SystemConfiguration.configd"))`, as Python looks up proxy settings through that service: such a store-path build may also look up that one service. Any other profile is unsupported. `__darwinAllowLocalNetworking = "1"`, which nixpkgs sets for packages whose tests use local sockets, is unsupported too. Seatbelt's network filters name a host only as `*` or `localhost`, and `localhost` covers every address of the machine. On macOS 27 a profile that allows only `localhost` still lets the builder bind to `0.0.0.0` or the machine's LAN address and accept connections from other machines on the network. It also lets the builder connect to services the host itself listens on. Without a network namespace there is no loopback that belongs to the build alone. The builder can read and execute its closure, write only the build directory and its own output paths, and see the metadata of their ancestors. Its output goes through a pipe to stderr, as under Nix: LLVM tools fail when they cannot inspect their output stream, as with a log file outside the sandbox. If the build fails after starting the builder, as when recording its process group fails, the executor kills that group and waits for the builder before removing anything. When the builder exits, its process group is killed and its outputs move out of the profile's reach, so nothing left running can change them. A builder process that leaves its group with `setsid` survives, as no other process of the user can be told apart from it without a separate build user. Through descriptors it opened during the build, it could still change those outputs' files while they are restored, and it could write to the same outputs of a later build of the same derivation, or to the copy of one of its outputs that a later build uses as an input. It can only change files at the paths of its own build's outputs. A build whose inputs changed fails, see [Shared inputs](#shared-inputs). A builder still running when its executor is killed keeps its directory, as macOS has no signal for a parent's death, and the next build at that path fails until it is stopped; then the next build recovers the directory. Recovery also refuses while any process of the user mentions either directory in its arguments, which catches the usual daemon a builder starts. Without root, a process that both leaves the group (`setsid`, `setpgid`) and replaces its standard input, as `nohup … </dev/null &` or a test suite starting a daemon does, and whose arguments do not name the directories, is not detected: it keeps Seatbelt's write access to those paths, as it does after a build that finished, and could write to the recovered build's outputs. A later build of another derivation uses other output and build directory names, which the old profile does not cover. The NAR hash and audit always describe the restored copy, which it cannot reach. This is why plans must be trusted and builders must wait for their children. Afterwards `jdix_relocate::restore_store` copies each output to its original path in the build directory, replacing the private directory with `/nix/store` in every file and link, as Nix rewrites hash parts, and signs changed Mach-O images again. It opens every entry through its parent directory without following links. The audit then runs as on Linux, and the private directory is removed. The derivations and their `.drv` paths stay exactly Nix's, and outputs carry the canonical store paths, so dependents, NAR hashes, receipts and relocation treat them like Linux builds. Anything a build records about its build directory stays as it is, as with Nix's own build directory, and is the same in every build of the derivation. A tool that resolves an input's path through `realpath`, as Zig finds its library directory and `python -m venv` its interpreter, sees the canonical spelling of the store directory too. Where an output records it followed by `/`, the hash part of an object of the closure or an output, and `-`, it is restored at the same length as eight slashes and `/nix/store`, such as `/////////nix/store/<hash>-zig/lib`, which resolves to the same place, and the audit and later relocation read the reference after the slashes. A program that compares such a path with another spelling as text sees them differ.

Since macOS 14, a daily job of the system, `tmp_cleaner(8)`, removes old content from `/tmp` around midnight. In tests it removed empty directories with an old modification time, also inside a running build and despite locks. Inputs, unpacked sources and outputs can have such directories, so a build could succeed without them. Each build therefore has another private directory beside those two, `/tmp/mise-pkg-marker-`, the number of its process, `-` and six random characters, with an empty directory in it that has a date of 1970, so that the job removes it, too. If the process is killed, or ended by a second signal, the directory stays until the next build of any derivation removes it. Before a build and after its outputs have left `/tmp`, the executor also asks launchd (`launchctl print`) whether the job runs and how often it has run, and waits up to a minute for its end. If it can't read the answer, it looks for the job among root's processes. If that empty directory is gone at the end, the job has run meanwhile, or the executor couldn't tell at either end that the job wasn't running, neither the outputs nor an error of the builder count, and the build runs once more. If that happens again, the build fails. This covers every build at store paths, also of fixed outputs. It doesn't cover what jdix keeps in `JDIX_ROOT` or `TMPDIR` if you put them under `/tmp`. A job that is stopped halfway can go unnoticed only if launchd's answer can't be read.

A builder has a process group of its own, so Ctrl-C in a terminal doesn't reach it, and unlike on Linux it goes on when the process that started it is gone. A host that is about to exit calls `stop_builds(limit)`, from a thread and not from a signal handler. That kills the process group of every running builder of the host's process and waits for the builds, for up to `limit`. Each one waits until its group is empty, removes its directories as after any failure, and returns an error. Of the directory with [shared inputs](#shared-inputs) it removes only its own outputs, so other builds go on. Builds that wait for another one end too, and no new one starts from then on. If the time is up first, `stop_builds` returns `false` and the next build recovers what is left, as described above. As after a finished build, a process that left the group isn't found. Builds in `/nix/store` itself and development shells aren't covered. The `jdix` command does this on SIGINT, SIGTERM and SIGHUP, waits for up to 10 seconds and then ends by the same signal. A second signal ends it at once.

Limits: an output that names the private directory by its canonical path (`/private/tmp/...`, from `realpath` or `pwd -P`) other than as the path of an object of the build fails, as such a reference cannot be restored without changing lengths. A build that hashes or compresses a store path it can see records the private directory. Such outputs are the same in every build while `/tmp/ujdix` is free for the user, but differ from Nix's own build, as do linked Mach-O images, whose UUIDs the linker derives from their contents. Inputs are byte-identical to the cache's objects except for the store directory and one line in the compiler wrappers of nixpkgs, so a build that checks an input's digest fails. That line is in `badPath` of `nix-support/utils.bash`, which would otherwise drop `-I`, `-L` and `-rpath` with the canonical path of an input. A build that copies this file from a wrapper keeps the line in its output. `sandbox_paths` other than `/bin/sh` are unsupported. Local sources (`ClosureOptions::with_sources`, `LocalFlake::plan`) and recorded receipts (`RecordedPlan`, `LocalBuildReceipt`) work as on Linux, for packages, generated sources, development shell inputs and approved shallow Git trees. Vendoring Go modules with `GoVendorPackage` and running a locally built app (`LocalPackage::sandboxed_app`) remain Linux only, as both run programs in the Linux program sandbox. The [native fetch](#fixed-output-derivations) of `buildGoModule`'s dependencies runs no program and works on macOS too.

## Stream an explicit development command on Linux

After staging verified inputs with `dev_shell_inputs` and creating a `DevShellPlan`, use `plan.status_trusted(&["cc", "--version"])` to inherit standard input, output and error. The command gets a private `/build` and no checkout. Setup runs first in a sandbox of its own, with null stdin and with its output copied to stderr. The command starts with the variables, functions, options, traps, umask and limits that setup left, and with the files that it left in `/build`. If those are more than 256 entries or 64 MiB, all of them are left out, with a warning. If its variables and functions take more than 64 MiB, that is an error. The same limit holds for what a capture of the environment reads. The existing `run_trusted` captures output with null stdin, however much it is.

To read a trusted project, pass its absolute root and a relative working directory to `plan.status_trusted_in(&["jq", ".version", "package.json"], checkout, Path::new("frontend"))`. This runs in `/workspace/frontend` after stdenv setup. Use `Path::new(".")` for the checkout root. The entire checkout is available read-only, including untracked files and Git metadata. Only expose a tree whose contents and sockets you trust the command and setup to access. Setup itself runs without the tree, but what it leaves, such as functions, traps and variables, runs with the hook and the command. Keep the tree stable throughout execution.

Checkout access requires Linux `openat2` and Bubblewrap `--ro-bind-fd`. Symlink traversal and parent components in the supplied paths are rejected. Neither streaming method allocates a terminal or automatically evaluates the flake's `shellHook`. Check the returned status for sandbox, setup and command failures.

To execute a reviewed `shellHook` for one Linux invocation, use `plan.run_trusted_with_hook(&["cc", "--version"])` for captured output, `status_trusted_with_hook` for inherited streams or `status_trusted_in_with_hook` for inherited streams and a read-only checkout. Inspect the original text with `plan.shell_hook()`. Planning, receipt replay and the ordinary command methods leave the hook inactive.

Trust the hook with everything the command can access. Hook execution requires Bubblewrap `--ro-bind-data`. The prepared text is mounted read-only inside the sandbox and exported as `shellHook` during evaluation. Keep secrets out of it. The prepared `shellHook=` entry including its trailing NUL must fit in 128 KiB. Larger hooks are rejected before setup when requested. The combined environment and arguments still have to fit the host’s exec limits. Bash evaluates it after setup in the requested directory. It can read stdin, change directories, export variables, write output or exit before the command, even with status zero. Like `nix develop`, a plain `false` in the hook does not stop the command unless the hook enables errexit. Each invocation gets a fresh session.

## Build with original store paths on Linux

Describe the inputs with `StoreInputs`:

- `objects`: every verified object a build may need, as `LocalObject { store_path, nar_hash, path, references }`. Use the objects installed by `jdix_store::Client::install_verbatim`, with the NAR hash and references from their signed metadata. It keeps every symlink exactly as signed, so links between objects resolve at `/nix/store` in the sandbox. `path` is the unrelocated object root, `<store>/<hash>-<name>` for a directory or file object alike. Supply the complete reference closure of everything you bind. Extra objects are ignored, and their private trees are only checked when a build mounts them.
- `bindings`: the original store path of each direct input edge. The derivation does not contain this mapping, so the caller must authenticate it.
- `sandbox_paths`: extra read-only mounts outside the store, like Nix's `sandbox-paths`. A source is resolved as the builder would see it, following store links only inside the mounted closure. Stdenv builds need `/bin/sh`, for example `"/bin/sh" => "/nix/store/<hash>-busybox/bin/busybox"`. The object's closure is mounted as well. Paths under `/nix`, `/build`, `/proc`, `/dev` and `/etc` are reserved.

```rust
use jdix_nix_build::{BuildCache, BuildGraph, StoreInputs, StorePlan};

let inputs = StoreInputs { objects, bindings, sandbox_paths };
// Every output of the derivation, by name.
let outputs = StorePlan::from_runtime(&plan, &builds, &inputs)?.execute_trusted()?;
// Or a local graph, dependencies first:
let outputs = BuildGraph::from_json(&json, root, &builds, &inputs)?
    .execute_trusted(&mut BuildCache::default())?;
let report = outputs["out"].relocate(&prefix, &prefix)?;
```

`builds` is an existing canonical private directory. Each build reserves a directory under `builds` and never reuses or deletes an existing one. The recipe ID covers the derivation, its bindings, the sandbox paths and the NAR hash of every mounted object. It does not depend on private locations. The directory is named from the recipe ID and the private locations of the mounted objects. Two copies of an object with the same NAR hash, such as a raw tree and the jdix-store layout with relative dependency links, can look different to a builder, so each set of mounts builds in its own directory.

The builder runs in new namespaces with no network, except for [some fixed outputs](#running-the-builder). It sees:

- the closure of its direct inputs and sandbox paths, read-only at `/nix/store/<hash>-<name>`;
- a writable `/nix/store`, backed by the build directory, in which it creates every output at its original path;
- `/build` as its writable working directory;
- private `/proc` and `/dev`, `/etc/passwd`, `/etc/group` and `/etc/hosts` with a `nixbld` user (uid 1000, gid 100), and the host name `localhost`;
- on x86_64-linux, the 32-bit personality for an `i686-linux` derivation, so `uname -m` prints `i686`. Nix builds that system there by default too (its `extra-platforms` setting). jdix refuses every other foreign system. This needs util-linux's `/usr/bin/setarch`, and also applies to unsandboxed builds. A development shell may have `i686-linux` inputs, but must itself be for the host's system;
- `HOME=/homeless-shelter`, `PATH=/path-not-set`, `NIX_STORE=/nix/store`, `NIX_BUILD_CORES` (see [Parallel builds](#parallel-builds)), `NIX_LOG_FD=2`, `TERM=xterm-256color`, the derivation's variables (including `outputs`, such as `out dev lib`, and each output's name set to its `/nix/store` path), and `NIX_BUILD_TOP`, `TMPDIR`, `TEMPDIR`, `TMP`, `TEMP` and `PWD` set to `/build`. A derivation that sets `HOME` replaces `/homeless-shelter` with its value, as in Nix, and the sandbox grants no access for it. One that sets `TMPDIR`, `TEMPDIR`, `TMP` or `TEMP` still gets `/build`, as in Nix: the value is ignored, also in development shells. With structured attributes, a build still finds the value in `.attrs.sh` and `.attrs.json`, and a development shell does not. stdenv's setup sets `NIX_ENFORCE_PURITY=1` for builds. A development shell unsets it after setup, as `nix develop` does, so that compilers accept the project's own paths; a value that the derivation or the hook sets stays. One that sets `PATH`, `NIX_STORE`, `NIX_BUILD_CORES`, `NIX_BUILD_TOP` or `PWD` is refused with `BuildError::Unsupported`. A derivation with structured attributes gets no variables of its own, as described below. The recipe ID still covers the derivation as written;
- for each variable `<name>` listed in `passAsFile`, the file `/build/.attr-<hash>` with its exact value, mode 0644, and `<name>Path` with the path of that file instead of `<name>`. Names are separated by spaces, tabs, newlines or carriage returns, and unknown ones are ignored. A `<name>Path` that the derivation sets itself, and does not list, keeps its own value;
- the store path of each output wherever the derivation has its `builtins.placeholder`: in arguments, in the names and values of variables, in `passAsFile` contents and in both files of structured attributes. The program to run is the exception, as in Nix. Placeholders of outputs the derivation lacks stay as they are. Two variables whose names become equal return `BuildError::Unsupported`, and so does any placeholder of an output in a variable name on macOS or in a development shell. `BuildGraph::from_json` and the closure planners return these errors, before any builder runs.

No host directories, host shell or system Nix are mounted. After a successful build the executor removes `/build`, discards any stray entries the builder wrote into `/nix/store` (as Nix's chroot sandbox does), and moves each output to `<build directory>/<hash>-<name>`. Every declared output must exist. As in Nix, a builder may leave an output its owner can't write to or read, as `cp -r` of a store path does: the executor first gives the owner access to its directories and files. Like Nix, it then makes directories read-only (mode 0555) and regular files too, executable exactly when the owner could execute them (modes 0444 and 0555). Remove a build directory with `jdix_relocate::remove_tree`, as you do for cached objects, because `std::fs::remove_dir_all` needs write permission. It then serializes each output as a NAR on its own and scans it for the hash parts of the mounted closure and of every output of the derivation, as Nix does. These are that output's references, so `dev` can refer to `out`. A complete `/nix/store/<hash>-<name>` reference must name a mounted object or an output exactly. Any other reference, a special file, a non-canonical file mode or a link outside the outputs and the closure fails the build. Links may point into the closure absolutely, or relatively with exactly enough `..` components to reach the store, as relocation accepts. A link whose target is exactly `/dev/null`, `/proc/mounts`, `/etc/fonts/fonts.conf`, `/var/lib/cups`, `/run/systemd/resolve/stub-resolv.conf`, `/run/systemd/resolve/resolv.conf`, `/run/opengl-driver/share/egl/egl_external_platform.d/` (with the slash), `/etc/environment`, `/etc/bluetooth/input.conf`, `/etc/bluetooth/main.conf` or `/etc/bluetooth/network.conf`, or a path below `/etc/zoneinfo/`, as NixOS writes for a disabled systemd unit, `mtab`, Fontconfig, printing, systemd-resolved, NVIDIA's driver, systemd's `environment.d`, BlueZ and the time zone, is also accepted unless it is the output itself; it is kept, never followed and not a reference. This list holds for every package, not only for the one that needs an entry. The same holds for a relative link to `/etc/environment`, as systemd has it, with exactly as many `../` as lead from its place in `/nix/store` to `/` and no other spelling. Relocation makes it absolute. The links that nixpkgs' `buildFHSEnv` makes are accepted in the same way for every package, but each only at its own place in the output: `bin`, `sbin`, `lib`, `lib32`, `lib64` and `libexec` to the same name in `/usr`, `usr/lib` to `/usr/lib64` or `/usr/lib32`, and `usr/lib64/ld-linux.so.2` to `/usr/lib32/ld-linux.so.2`. Like Nix, outputs that refer to each other in a cycle, such as `out` to `dev` and `dev` to `out`, fail with `BuildError::OutputCycle`. A self-reference is fine. The result maps each output name to a `StoreOutput`, which holds the output as a `LocalObject` with its NAR hash and references, and its runtime closure: the output first, then every object reachable from its references, including other outputs of the same build.

`StoreOutput::relocate(output, prefix)` passes that runtime closure to `jdix_relocate::relocate_trees`, with the same rules as cached installs. The first object in the report is the build output. Inputs and sibling outputs that the output does not reference, such as the builder script, are not copied.

### Parallel builds

`BuildGraph` and the closure planners build derivations that don't depend on each other at the same time, each on its own thread. `BuildGraph::with_max_jobs`, `ClosureOptions::with_max_jobs` and `PlanOptions::with_max_jobs` set how many, and `cores` sets `NIX_BUILD_CORES` for each builder. By default, half the available CPUs build at once, at least one and at most eight, never more than the graph has builds, and `NIX_BUILD_CORES` is the CPUs divided by that number. A caller that sets one of the two gets a value for the other that keeps their product within the CPUs, where it can. A single `StorePlan` without `cores` gets `NIX_BUILD_CORES=1`.

A builder sees only the closure of its own inputs, never the output of a build it doesn't depend on. Results and receipts are in graph order, whatever order the builds finish in. Neither setting is part of a recipe ID or a build directory, so changing one never causes a rebuild. As in Nix, a builder that writes `NIX_BUILD_CORES` into its output can still produce a different result when it is built again. After a failure no other build starts, those already running finish and stay available for a retry through the `BuildCache`, and the error is that of the first failed node in graph order. Fixed outputs are realized one at a time on the calling thread, where the `Fetcher` stays, beside the builds when more than one can run at once. Replaying a receipt runs no builder, and audits as many builds' outputs at once as may build at once, whatever `cores` is. Building without a sandbox runs one node at a time.

### Structured attributes

A derivation with `__structuredAttrs = true` is built as Nix 2.36 builds it. Its attributes are not passed as environment variables, not even `out` or the `env` attribute; nixpkgs' stdenv exports those itself. Instead the builder finds two files in `/build`, both mode 0644:

- `.attrs.json`, named by `NIX_ATTRS_JSON_FILE`: the attributes as compact JSON with sorted keys, and the `outputs` list replaced by a map from each output name to its store path, such as `{"dev":"/nix/store/<hash>-<name>-dev","out":"/nix/store/<hash>-<name>"}`. `.attrs.sh` declares that map as `declare -A outputs`.
- `.attrs.sh`, named by `NIX_ATTRS_SH_FILE`: a Bash `declare` for every attribute Bash can hold. That is a string, number, Boolean or `null`, or a list (`declare -a`) or set (`declare -A`) of those, under a valid Bash name. Other attributes, such as nested sets, are skipped without a warning, as in Nix.

The file contents follow the official binary byte for byte, including its quirks. Numbers in `.attrs.sh` are truncated to 32 bits. A float appears there only if it is integral in single precision. `true` becomes `1` and `false` an empty word. The one known difference is in `.attrs.json`: floats use the shortest digits that read back exactly, where Nix's JSON library occasionally prints a longer form, such as `9.999999999999999e+22` for `1e23`.

Non-empty `unsafeDiscardReferences`, `outputHash*` and `__`-prefixed attributes return `BuildError::Unsupported`. The `outputs` list must name each output of the derivation once. `passAsFile` is an ordinary attribute here and creates no files. A store path in an attribute that is not an input is plain text, as in Nix. `impureEnvVars` only has an effect on [fixed outputs](#running-the-builder). In any other derivation, with or without structured attributes, it is an ordinary attribute, and its builder gets no variable of the host.

`outputChecks` is enforced as in Nix 2.36. Each entry applies to the output it names and may hold `allowedReferences`, `allowedRequisites`, `disallowedReferences`, `disallowedRequisites` and `maxSize`:

- A list must be a JSON array of strings, each a store path or the name of an output of the derivation. The references lists look at direct references, and the requisites lists at the whole closure. Both count the output itself: directly if it refers to itself, and always in its closure. So `allowedRequisites` must name the output.
- `maxSize` limits the size of the output's NAR in bytes. A size equal to the limit passes. As in Nix, a fraction is dropped first, so `-0.5` counts as `0`. After that, a negative number is no limit, and a number of 2^64 or more counts as `0`.
- `maxClosureSize` returns `BuildError::Unsupported` during planning, because the NAR sizes of cached objects are not known. Only a number that is still negative without its fraction, which is no limit, is accepted.
- `ignoreSelfRefs` has no effect in Nix 2.36 and is ignored, as are unknown keys. An entry for an output that does not exist must be well formed but is never applied.

The same lists and limits outside `outputChecks` have no effect. Errors are as for [ordinary derivations](#reference-constraints), and an output over `maxSize` fails with `BuildError::TooLarge`.

### Reference graphs

`exportReferencesGraph` gives a builder the closures of some of its inputs. nixpkgs uses it in `closureInfo` and `writeClosure`. Store-path builds and Linux development commands support both forms as Nix 2.36 does. The references come only from the verified closure of the bound objects and the local builds, never from a scan or the network.

- As a variable, `name path name path …` writes a file `<name>`, mode 0644, to `/build`. For each object in the path's closure, sorted by path, it has the path, an empty line, the number of references, and one line for each reference. The variable itself stays as written.
- With structured attributes, `exportReferencesGraph.<name>` is a path or a nested list of paths. `.attrs.json` gets a top-level `<name>`, in place of any attribute of that name: a list of the closure's objects, sorted by path, each with `closureSize`, `narHash`, `narSize`, `path`, `references`, `valid` and, for a content-addressed object, `ca`. `.attrs.sh` declares only a graph without objects, as an empty array. A value that is not a set has no effect, as in Nix.

A path inside a store object exports the whole object. The structured form reads each exported object once more, when the build is about to start. Its NAR must still have the recorded hash, and the same pass gives `narSize`. `ca` is not taken from a cache's metadata. It is present exactly when the object's contents, name and references give its store path as text or as a fixed output. Nix can leave it out for an object that it substituted without that field.

The hashes and sizes always describe the store object, as its signed metadata or its local build recorded it. Where a builder or shell setup sees relocated inputs, in macOS store-path builds and in `DevShellPlan::capture_env_reused`, `capture_env_beside` and `capture_env_relocated`, `path` and `references` name the relocated copies, whose own hash can differ. A macOS build's output names the store paths again, so a graph saved there, as by `closureInfo`, matches the store objects.

These are refused, and the error names the attribute:

- in a variable, an odd number of words, or a file name other than a letter or underscore followed by letters, digits and `_.-`, up to 255 bytes. That rules out `.attrs.json`, `.attrs.sh` and the `passAsFile` files, whose names start with a dot;
- a path outside the store, or an object that is not in the build's input closure;
- a `.drv` file, or an object whose closure has one, for which Nix would also export the derivation's outputs;
- a structured graph named `outputChecks` on a derivation that has that attribute;
- a structured graph with an object that has another hash than recorded, or for which jdix cannot tell whether it is content-addressed. An object is known to be input-addressed only if the evaluated closure or the graph has the derivation that builds it. `BuildGraph::from_json` alone knows just its own derivations;
- more than 256 graphs, 10,000 objects in one graph, or 64 MiB for all graphs of a build;
- in a development shell, a structured graph named like something the shell sets or reads (`shellHook`, `HOME`, `env`, `stdenv`, `outputs`, `PATH` and the other reserved variables), or a graph file named like an output directory (`out`). On macOS, every graph given as a variable;
- any graph in a pre-relocated build, whose store paths are not the original ones.

### Inputs that several shells share

`DevShellPlan::capture_env_beside` captures the environment of a shell whose inputs are in two directories. Those that a binary cache signed are in one that other shells use too, so a second shell with the same compiler doesn't write it again. The others are in a directory for this shell alone. `NIX_STORE` is a directory above both, because nixpkgs' linker wrapper gives a program a run path only for libraries below it.

`DevShellPlan::shared_objects_by_closure` returns the first ones as `SharedObjects`. Their names and fingerprints cover everything an object depends on, so two shells whose caches signed different builds of a dependency don't share what uses it. The host adds the missing ones (`relocate`, a rename into place, `record`) and checks the rest (`check`) before each capture, and removes those that no shell uses. `capture_env_beside` checks only the directory for this shell. On Linux each input is a mount of its own, so setup sees no package of another shell. A shell with more inputs than Bubblewrap has room for, nearly 3,000, is `Unsupported` and needs `capture_env_reused`.

### Reference constraints

An ordinary derivation declares `allowedReferences`, `allowedRequisites`, `disallowedReferences` and `disallowedRequisites` as environment variables. Store-path builds apply each list to every output. A list holds store paths and output names, separated by whitespace. An empty `allowed` list allows nothing, unlike an absent one. The lists work as in `outputChecks`, with one difference: an output is never its own requisite, so `allowedRequisites` need not name it.

After the build, the first list that an output breaks fails it with `BuildError::Disallowed`, which holds the output's store path and every path that broke the rule. A path inside a store object, such as `/nix/store/<hash>-<name>/bin`, does not stand for that object. It is treated as an output name, and a name the derivation lacks returns `BuildError::Invalid`, as does any malformed check. Both fail during planning, while Nix reports an unknown name only after the build.

A development shell's root is never built, so its lists are ignored. Pre-relocated builds cannot enforce them and reject them, except for an empty `disallowed` list, which checks nothing.

### Required system features

A derivation may require the features official Nix 2.36 grants by default on every platform: `benchmark`, `big-parallel` and `nixos-test`. They only tell a scheduler which machine to pick, so they change nothing about the build. Any other name in `requiredSystemFeatures` fails planning with `BuildError::Unsupported`, naming the feature, before anything runs. That includes `kvm`, `uid-range`, `recursive-nix`, `apple-virt` and `gccarch-*`, which need a device, user IDs, a daemon or a processor that the sandbox does not provide or check. An ordinary derivation separates names with spaces, tabs or line breaks. With structured attributes the value must be a list, and each entry is one name. A cached output is used whatever its derivation requires, as in Nix.

### Local graphs

`BuildGraph::from_json` takes a trusted v4 JSON document containing the root and exactly the derivations to build locally. Use the bare `.drv` key for the root. Bind each external output and source once. Planning checks each derivation's literal store references. For a node with local inputs, references that those outputs could supply are checked once they are built. `graph.order()` lists each local derivation once, dependencies first. Every edge names an output, and a node mounts the closure of the outputs it uses: a node that uses only `dev` of a local dependency mounts `dev` and what it refers to, not `out`. For a local dependency, that closure follows the references found in its outputs. A change on one branch leaves independent siblings reusable. `execute_trusted` returns every output of the root.

A local derivation's output can also be bound, at its own store path, when it is already valid while another output of the derivation is missing, like a cached `dev` of a package whose `out` is not cached. As Nix does, the derivation is still built in full and must create that output too, but the result keeps the bound object, and dependents use it. The rebuilt copy is audited and then ignored. The output's checks apply to both the rebuilt copy and the kept object. The kept object is checked when the graph is planned, since a dependent may mount it, directly or in another object's closure, before its derivation is built. As in Nix, a valid object's references are valid too, so its whole closure must be among the bound objects; one that refers to an output not built yet fails planning. A kept output that its own build would mount, for example one in the sandbox shell's closure, fails planning as unsupported, since the builder could not create it there. So does one that a local dependency of that build can reach, through the dependency's inputs or its own dependencies, because the dependency's output might refer to it and that is known only after the dependency is built. Binding every output of a local derivation, or binding an output at another path, fails planning.

Keep the build directory exclusively held throughout execution and retain all dependencies while using the result. Share the in-memory `BuildCache` between builds in that directory. The executor audits each cached output again, including the NAR hash of every output, before reuse. Receipts are keyed by build directory, so mounting another copy of an input builds again in a new directory rather than reusing an output built against the first copy. A failed build stops the graph and preserves successful dependencies for retry. A directory without a matching in-memory receipt remains occupied, including after a restart. These receipts have no upstream signing or substitution authority.

### Fixed-output derivations

A graph node whose output has a `hash` (`outputHash` with `outputHashMode` flat or recursive) is a fixed-output derivation. Its builder does not run, unless the caller allows that for [fetchers jdix does not know](#running-the-builder). Planning computes the output path from the name and hash, as `jdix_store::identity::FixedOutput::from_hash` does, and requires it to match the derivation's `out`. None of the node's inputs are mounted, and none are built except a lockfile's `src`, as described below. Bound ones count as used. Execute such a graph with a `Fetcher`:

```rust
use jdix_nix_build::{BuildCache, BuildGraph, Fetcher};
use jdix_store::Client;

let client = Client::default();
let mut fetcher = Fetcher::new(|url| https_get(url))
    .with_binary_cache(&client, |key| cache_get(key));
let output = BuildGraph::from_json(&json, root, &builds, &inputs)?
    .execute_trusted_with_fetcher(&mut BuildCache::default(), &mut fetcher)?;
```

Fixed-output derivations with the same output path, such as one file fetched from different URLs, are realized once. The first by `.drv` path with a supported fetcher and an HTTPS URL to download is used, after expanding `mirror://` URLs with its bound mirrors list. A fetcher that reads a lockfile from a `src` comes after the usable ones that do not. A poetry2nix PyPI download, which tries only a predicted URL, comes after those, and the dependencies of `buildGoModule`, for which a module can turn out to have no approval, come last. A sibling that is unsupported, has no mirrors list bound, or whose list yields only plain HTTP URLs does not block the others. If none qualifies, one with all its inputs bound is used, which only a binary cache can then supply. A recipe can also refuse its input once it reads it, such as a lockfile with something it does not support. If it has sent no request by then, the next recipe that needs no other inputs and no staged mirrors list is tried. Every other failure is final: a failed signature or download, a hash mismatch, or anything refused after a request. In the same way, a `src` that is neither bound nor a node fails only the native download, after the binary cache was tried. Every derivation edge to them gets that output. Ordinary builds that share an output path are still rejected as ambiguous. Each fixed output is realized in its own directory under `builds`:

1. With a binary cache, look up the output path first. A signed object is installed with `Client::install` and must match the pinned hash. It must have no references: a root whose narinfo lists any fails before another narinfo or any archive is requested. The cache transport must return `io::ErrorKind::NotFound` for a missing `.narinfo`. That is a miss. Any other cache failure stops the build.
2. On a miss, realize a supported fetcher natively. The derivation's URLs go to the `Fetcher`'s transport in order. A transport error tries the next URL, as `fetchurl` does. Only `https://` URLs with a host, an optional decimal port (empty means the default) and no credentials are requested. Plain HTTP, FTP and URLs with credentials are skipped. Once a response is accepted, any failure is final.
3. Check the result against the pinned hash before it becomes a `LocalObject` with no references. A mismatch fails with `BuildError::Fixed` and removes the directory, so no consumer runs.

Supported fetchers are recognized from the structured attributes of nixpkgs' `fetchurl` (as of nixpkgs `dd3cfcafd3168dacca0c76edcb40f60247041ade`):

| Fetcher | Attributes | Output |
| --- | --- | --- |
| `fetchurl` | `urls`, empty `postFetch`, `downloadToTemp = false` | The download as a file. `flat` with SHA-256 or SHA-512, or `recursive` with `executable` or `recursiveHash` |
| `builtin:fetchurl`, as `<nix/fetchurl.nix>` uses it | In the environment: an HTTPS `url`, and `executable` and `unpack`, which are empty or `1`. The system is `builtin`. `urls` and other variables change nothing, as in Nix. Arguments, inputs, structured attributes, `impure` and `passAsFile` are refused | The download as a file: `flat`, or `recursive` with or without `executable`. With `unpack`, the directory in the NAR that was downloaded, which is unpacked with xz only if the URL ends in `.xz`: `recursive`. SHA-256 or SHA-512 |
| `fetchzip`, `fetchFromGitHub`, `fetchFromGitLab` | `downloadToTemp = true` and fetchzip's own `postFetch` with `stripRoot = true` | The unpacked gzip, bzip2, xz, plain tar or, on Linux and macOS, zstdball, or the ZIP archive, which must have exactly one top-level entry. A download is read as ZIP only if the name that `postFetch` gives the temporary file ends in `.zip`. That name is the end of the URL and keeps any query string, so `a.zip?x=1` is not read as ZIP and `a?file=b.zip` is. ZIP entries must be stored or deflated, and split archives are refused. A lone directory is stripped. The exact scripts of nixpkgs since NixOS 18.09 are recognized. Those before December 2022 list the archive with `ls`, so top-level names that start with `.` are neither counted nor kept. `recursive` with SHA-256 |
| `fetchNupkg` (NuGet) | `downloadToTemp = true` and exactly nixpkgs' own `postFetch`, which runs `zip -d` from zip 3.0 on `.signature.p7s` | The package (at most 256 MiB) without its signature entry, as `zip` writes it: the other entries in the order of the central directory, with the checksum and sizes in each local header instead of in a data descriptor, and the UTF-8 flag of its central header. Archive comments, and entries other than the signature with ZIP64 sizes, encryption, or a Unicode path field in the local header without the UTF-8 flag, are not supported. `flat` with SHA-256 or SHA-512 |
| `fetchpatch`, `fetchpatch2` | `urls`, `downloadToTemp = false`, and exactly the `postFetch` that nixpkgs generated at any time since July 2018 (18.09 and later). `stripLen`, `extraPrefix`, `relative`, and either `excludes` or `includes` are read from it. The two fetchers have the same script. They differ in their patchutils, 0.3.3 or 0.4.2, which is named in the script or, since July 2024, is among the `nativeBuildInputs`. No or another patchutils, `decode`, `hunks`, `revert` and a caller's own `postFetch` are refused | The normalized patch as a file: sections sorted by file name, without hunk comments, but with the timestamps after file names, at most 64 MiB. `fetchpatch` drops Git headers. `fetchpatch2` keeps the `diff` command and the Git headers after it, but not those of a new file with a mode, as patchutils 0.4.2 does. With `stripLen` or `extraPrefix` it changes the words of that command as patchutils does, and refuses an unusual one, such as with a lone `-` or a tab. As in nixpkgs, a file name with `[` or `\` is a pattern that can select other files. Refused are file names that end in a blank or slash, and in scripts from before May 2025, whose `xargs` removes quotes, those with quotes, backslashes or a blank at the start. The kept `index` lines have abbreviated hashes, which GitHub makes longer as a repository grows. The pinned hash then no longer matches, in Nix as well, unless the URL has `?full_index=1`. A download over 64 MiB or 4,194,304 lines is refused. patchutils is not run. `flat` with SHA-256 or SHA-512 |
| poetry2nix `fetchFromPypi` | bash running a bound `-fetch-from-pypi.sh` (directly or via `source-stdenv.sh`), an HTTPS `predictedURL` and/or `pname`/`version`/`file`, empty `curlOpts`/`curlOptsList`/hooks | `predictedURL` first, falling back to `https://pypi.org/pypi/<pname>/<version>/json` (`urls[].filename == file`, HTTPS-only) on absence or transport error, verified against the pinned `flat` hash |
| `fetchgit` | bash running a reviewed nixpkgs `fetchgit/builder.sh` with a bound `-nix-prefetch-git` `fetcher`, settings in structured attributes or, before nixpkgs 26.05, in the environment, an HTTPS `url`, a pinned `rev` (40-digit SHA-1 of a commit, tag or tree, `refs/...`, or tag name), and no `leaveDotGit`, `deepClone`, `fetchLFS`, `fetchTags`, `sparseCheckout`, `rootDir`, `branchName`, `netrcPhase`, `gitConfigFile`, or fetch hooks (`Fetcher::with_requests` required) | The tree of the commit, or the tree `rev` itself names (nixpkgs pins Julia packages by their registry's `git-tree-sha1`), fetched over Git smart HTTP v2 without `.git`, `recursive` with SHA-256. The one accepted hook is zon2nix's `preFetch`, without submodules, which turns off `.gitattributes`: every file is then as committed. The four oldest supported builders ignore that hook, so if attributes change a file there and the hash pins the changed file, the hash check fails. Any `160000` submodule entry fails closed when `fetchSubmodules = true` |
| nixpkgs `rustPlatform.fetchCargoVendor` staging (`*-vendor-staging`) | With or without structured attributes: `default-builder.sh`, `fetch-cargo-vendor-util` or `fetch-cargo-vendor-util-v2`, and one of the `buildPhase`s that nixpkgs has generated since November 2024. `src` is a store directory, a directory inside one, or a `.tar.gz`, `.tgz` or `.tar` file with one top-level directory, with an optional relative `sourceRoot` and `cargoRoot`. Dependencies from crates.io, and from Git over HTTPS (at most 256 revisions, `Fetcher::with_requests` required). No patches or custom hooks. Without structured attributes also no other nonempty variables or `nativeBuildInputs` than nixpkgs' own, and without `dontConfigure`, as before February 2025, no `configure` in the source | Staging directory: `Cargo.lock`, `tarballs/<name>-<version>.tar.gz`, verified against the SHA-256 checksums in `Cargo.lock`, and `git/<rev>` with submodules and without `.git`. At most 1 GiB in total. `recursive` |
| nixpkgs `buildGoModule`'s dependencies (`*-go-modules`) | With or without structured attributes: `default-builder.sh`, nixpkgs' own `configurePhase`, `buildPhase` and `installPhase` since 21.05, `proxyVendor` included, Go 1.16 or later, `dontFixup`, a directory `src` with a `go.mod` in `sourceRoot` and `modRoot`, `GOWORK` unset or `off`, no `goModVendorFlags` or workspace, and an approval of the host for each module | What `go mod vendor` writes to `vendor`: the packages that the module's own packages and tests import, directly or through others, with the licenses above them and the files they embed, and `modules.txt`. Go does not run. The `go.mod` files and ZIP archives of modules come from `proxy.golang.org`, an archive only if a needed package may be in it. Both need an approval of that version in the `PublicGoProxy` of the plan, from `PlanOptions::with_public_go_proxy` or `ClosureOptions::with_public_go_proxy`, and are verified against `go.sum`. A `BuildGraph` with a `Fetcher` of its own has no way to approve modules, so there this output has to be bound or in the binary cache. Replacements by a directory are read from `src`. With `proxyVendor`, it is what `go mod download` leaves in the module cache instead: the `go.mod` files of the module graph with a list of their versions, and for each module that `go.mod` lists its ZIP archive, hash, metadata (`.info`) and an empty lock file. Before Go 1.18, or if `go.mod` is for a Go before 1.17, that is every module of the graph, and `go.sum` must have a hash for each archive. The metadata has the time and the origin of a version. The proxy has them too, but `go.sum` has no hash for them, so only the output's hash verifies them. The error for a wrong hash names the modules. Patches and custom hooks do not run, and the error for the wrong hash names them. `recursive` |
| nixpkgs `beamPackages.fetchMixDeps` | With or without structured attributes: `default-builder.sh`, nixpkgs' own `configurePhase` and `installPhase` since February 2023, `dontBuild`, a directory `src` with a `mix.exs` and a `mix.lock` in its root, no patches, custom hooks or other `MIX_*`, `HEX_*` and `REBAR*` variables than nixpkgs' own, dependencies that each `mix.exs` lists literally, none that is from another source, or for fewer environments (`only`) or `targets`, than where a dependency below requires it (Mix refuses that too, unless it has `override`), and only packages from hex.pm, Git repositories over HTTPS without submodules (`Fetcher::with_requests` required) and paths within `src` | What `mix deps.get` leaves in `deps` for the environment `MIX_ENV`, or for all if it is empty. For a package: its unpacked archive, verified against the checksums in `mix.lock` (lockfiles of old versions of Hex only have the inner one), `hex_metadata.config`, and `.hex` as Hex 2 writes it. It has the form of Erlang/OTP 26 and later or that of older versions, and older versions of Elixir add an empty `.fetch`: whichever of the four outputs has the pinned hash. For a Git dependency: the tree of the commit in `mix.lock`, limited to the path in `sparse`, and `.git/HEAD`. No file is executable. `recursive` |
| nixpkgs `fetchSwiftPMDeps`, the `-vendor-staging` derivation | With or without structured attributes: `default-builder.sh`, nixpkgs' own `buildPhase` with the commands inline (until October 2026) or in `prefetch-swiftpm-deps`, `dontConfigure`, `dontInstall`, `dontFixup`, a directory `src` with a `Package.resolved` of version 1, 2 or 3 in its root or in `sourceRoot`, no `patches`, `srcs`, `unpackCmd`, `prePhases`, `postPhases`, `phases` or `passAsFile`, none of the phases and `pre` and `post` hooks for unpacking, patching, configuring, building (except `buildPhase`), installing and fixup (other hooks, such as `preHook` or `preBuildHooks`, are ignored: they never run, and the output must have the pinned hash all the same), no `GIT_*` or `NIX_PREFETCH_GIT*` variables, and only pins of Git repositories over HTTPS (`Fetcher::with_requests` required) with different names, also without case if the file system ignores it. Their submodules' URLs must also lead to HTTPS URLs without credentials, a query or a fragment | `Package.resolved`, converted to version 2 from version 1, and in `Packages` the tree of each pinned commit with its submodules, as `fetchgit` leaves it. `recursive` |
| nixpkgs `fetchYarnDeps` (Yarn 1) | With or without structured attributes: `default-builder.sh`, `prefetch-yarn-deps`, one of nixpkgs' own `buildPhase`s, no `mirrorUrl`, patches or custom hooks, and a lockfile that `yarnLock` names, as an input or a file below one, or that is `yarn.lock` in the root of a directory `src`. Every package in it must be local (`file:` or `link:`) or an HTTPS file with a SHA-1 or SHA-512 `integrity` or, without one, a SHA-1 after the `#` of `resolved` | Yarn's offline cache: `yarn.lock`, and each tarball, verified against its lockfile hash, under the name `prefetch-yarn-deps` makes from its URL. Two URLs with one name must have the same hash. URLs with a query string, an uppercase or IP address host, or a port that is empty, `443` or starts with `0` are refused. Limits are 16 MiB for the lockfile, 10,000 tarballs with different names (local packages do not count), 256 MiB per tarball and 1 GiB in total. `recursive` |

`fetchCargoVendor`, `fetchMixDeps` and `fetchSwiftPMDeps` read a lockfile from `src`, `fetchYarnDeps` reads one from `yarnLock` or `src`, and `buildGoModule`'s dependencies read all of the project's Go files. So these inputs must be available: bound, or the output of another node, which is then realized first. A closure plan leaves the choice to a sibling with the same output path if one of them is a source that is neither supplied nor cached, or the uncached output of a derivation that can be neither fetched nor built. The same rule holds for all that this derivation reads, however deep: the lockfile sources and mirrors list of a fixed output, and the sources and inputs of a build. None of it may need the output that the fetcher would supply. If no sibling can be fetched yet, the choice waits until the rest is planned, as a source planned for another fetcher can bring in a usable one.

`mirror://<site>/<path>` URLs are resolved with the derivation's `mirrorsListFile`, which must be bound as a source like any other input. Its `declare -a _mirror_<site>=(...)` lines are read, unknown sites are skipped as in `fetchurl`, and the `NIX_MIRRORS_*` and hashed-mirror fallbacks are not used. Downloads are limited to 1 GiB for files. Tar and ZIP archives are limited to `LargeSource::MAX_NAR` of unpacked NAR (1 GiB on 64-bit, 512 MiB on 32-bit) and 400,000 entries. `jdix_relocate` streams a file over 512 MiB, up to 4 GiB, without holding it in memory, but refuses one that has store references and is not an ELF image, a static archive or UTF-8 text. It also refuses CPython bytecode of that size with or without store references. An archive is held in memory, bounded by the unpacker's own budget: the NAR limit plus 4 KiB of tar overhead for each of up to 400,000 entries. Archives follow the unpacking rules of `FetchedSources`, and names are written as raw bytes. The native `buildGoModule` recipe allows Go's own limit of 500 MiB for a module's archive and for its files, and for all modules 4 GiB of downloads, `go.mod` files included, and 1,000,000 files. One `go.mod` file may have 16 MiB, one Go file that is read for its imports 64 MiB, and the files of one package 10,000 different `//go:embed` patterns of up to 4 KiB each. The search for the files that all patterns name has a limit too, which patterns only reach if they go through millions of files and directories. A path or version in a `go.mod` file and an import path may have 4 KiB. The names of directives, imports, packages and files that are kept in memory may take 256 MiB, with 128 bytes for each besides its text, the paths that one pattern goes through 128 MiB, and `modules.txt` 64 MiB. The lists of files in all archives may have 256 MiB, and those files 32 GiB. What is read or looked up for the choice of packages counts too, each time, up to 2^33 bytes, with 4 KiB more for each file that is opened and 512 bytes for each name in a path, also in the links that it leads through. A large project such as Teleport takes a seventh of that. More than any of these limits is refused as unsupported. The archives stay on the disk until the end. It writes up to 400,000 files and directories and 16 GiB, `modules.txt` included. `fetchMixDeps` also streams each package through the disk. hex.pm accepts archives of up to 16 MiB with 128 MiB of files, and those are the limits for one package. A Git dependency is held in memory and may have 1 GiB unpacked. All packages and Git dependencies together may have 4 GiB of downloads, 16 GiB unpacked and 400,000 files and directories. A package in `mix.lock` may have 1,000 dependencies, an `only` or `targets` option 1,000 names, and a list in `mix.exs` 100,000 terms, counted again for each call of a function. Each checkout of `fetchSwiftPMDeps` has the limits of `fetchgit`, and all of them together 4 GiB of downloads, 16 GiB unpacked and 400,000 files and directories.

`mix.lock` does not say which of its packages one environment needs. That is in the `mix.exs` files, which are programs. `fetchMixDeps` never runs them. It reads the list of dependencies in the project's `mix.exs`, in those of an umbrella's projects and path dependencies, and in those of Git dependencies: a literal list, or calls of functions of the same file without arguments and `++` between such lists. A computed list, name, environment or source is refused, as are private repositories and an alias of `deps.get`. So are Git dependencies without a `mix.exs` that use Rebar. The dependencies of a package are in `mix.lock`. All of these files together may take 128 MiB to read, counting their text and 64 bytes for each token and value. The declarations that are followed, also repeated ones, count towards another limit of 256 MiB. A project over either is refused.

Matching names and patterns is limited too, and fails with `BuildError::Unsupported` beyond that. The filters, the `extraPrefix` and the file names with `[` or `\` of one `fetchpatch` or `fetchpatch2` may take 1,073,741,824 steps, one for each comparison of a glob with a byte of a path and for each byte of a prefix that is added to a path. The `.gitattributes` files of one `fetchgit` checkout may take 8,589,934,592 steps with those of its submodules. A mirror whose base URL ends before its host does, which no mirror in nixpkgs has, may make 16 MiB of URLs. A lockfile for `fetchSwiftPMDeps` may have 262,144 opening brackets and braces.

Since November 2026 `fetchSwiftPMDeps` also downloads the binary targets of a dependency, which only Swift can list, by running the dependency's `Package.swift`. That never happens here, and neither the derivation nor the lockfile tells whether there are any. The output is made without them. If it does not have the pinned hash and `buildPhase` runs `prefetch-swiftpm-deps`, the error names the packages whose `Package.swift`, or one for a Swift version such as `Package@swift-6.swift`, mentions `binaryTarget` or is a link. The older inline `buildPhase` fetches no binary targets, so its error names none.

npm, pnpm, Yarn 2 and later, and Composer have no native fetcher. Their dependencies come from the binary cache or from [the builder of the derivation](#running-the-builder).

Anything else needs [its own builder](#running-the-builder). If the caller does not allow that, or the builder is one of Nix's own (`builtin:...`), which is no program, it fails with `BuildError::Unsupported` naming the derivation, unless the binary cache has its output. That includes a `fetchurl` with no `https://` or `mirror://` URL, other `postFetch` scripts, `curlOpts`, `curlOptsList`, `netrcPhase`, `fetchzip` with `stripRoot = false`, ZIP archives that are split, encrypted or compressed in another way than deflate, or that have names `unzip` would change (with an empty or `.` component, a control character, a `;` at the end with or without a version number, a `\` but no `/`, or non-ASCII bytes that `unzip` would not read as UTF-8), `fetchgit` checkouts with submodules, LFS, `.git`, deep clones, sparse checkouts, `rootDir`, or hooks (except the `preFetch` above), other uses of `builtin:fetchurl`, `fetchMixDeps` with a computed list of dependencies, `fetchSwiftPMDeps` with packages from a registry (binary targets instead end in the hash mismatch above), `fetchYarnDeps` with Git dependencies, which include most archives from GitHub, other derivations without structured attributes, SHA-1 hashes and the `text` and `git` methods. A `fetchYarnDeps` lockfile with a package that has no hash fails with `BuildError::Fixed` instead. So do ZIP names that are never valid in a source archive, as in a tar archive: absolute paths, `..` components, NUL bytes, components over 255 bytes and paths over 4,096 bytes. `execute_trusted` without a `Fetcher` reuses fixed outputs from the `BuildCache` but never downloads one.

### Unpacking a channel

Tools that pin dependencies, and flakes that take a new Go or Rust from upstream, often unpack an archive from `builtin:fetchurl` with `builtin:unpack-channel`. That is an ordinary derivation, not a fixed output, but its builder is a part of Nix. `ClosurePlan` and `BuildGraph` do the same in their own process, without a sandbox or network access. The output is a directory with the one top-level entry of the archive, renamed to `channelName`.

`src` must be a store path among the inputs and a gzip, bzip2, xz, plain tar or, on Linux and macOS, zstd archive. Names, links, file types and sizes are checked as for `fetchzip`, and the output like that of any build, so no link may lead out of it. That refuses some archives which Nix 2.36 unpacks: with absolute names, a repeated name, a hard link to a symlink or a link out of the tree, as well as ZIP archives and ones that are compressed twice. No or several top-level entries, arguments, a system other than `builtin`, structured attributes, `passAsFile`, `exportReferencesGraph`, more than the output `out`, and a fixed output are refused too.

### Running the builder

`ClosureOptions::with_fixed_builders` and `PlanOptions::with_fixed_builders` let a plan run the builder of an uncached fixed output that no native fetcher supports, as Nix does. Its inputs are then installed or built like those of any other derivation. `ClosurePlan::network_builds` lists these derivations, which are also in `builds`. A native fetcher is always preferred, also one of another derivation with the same output path. `BuildGraph::from_json` never runs such a builder.

The sandbox is that of other builds, with network access:

- The output must match its SHA-256 or SHA-512 hash and refer to no store path. A mismatch fails with `BuildError::Fixed` and names the hash the builder produced. MD5 and SHA-1 outputs only come from the binary cache.
- The builder gets `http_proxy`, `https_proxy`, `ftp_proxy`, `all_proxy` and `no_proxy`, in lower or upper case, from the environment of this process, also if `impureEnvVars` doesn't list them. A value that the derivation sets itself stays, unless the variable is listed. `GOPROXY` is passed on only if it is listed. Any other name in `impureEnvVars` is ignored, since a derivation could ask for a token and send it away. For the same reason a build is refused if one of these variables has a user name or password (an `@`) in its value here.
- A proxy on an address of this host, which the builder can't reach, fails with `BuildError::Unsupported` instead of a build that hangs. Planning checks addresses and `localhost`. Other host names are looked up when the plan is executed, before the first build.
- On Linux the builder has its own network namespace, which `pasta` from [passt](https://passt.top) connects to the outside. It can't reach the host's abstract sockets, or services on any address that the host has when the build starts, such as `127.0.0.1` or that of a container bridge, and so no proxy there either. Containers and virtual machines on such a bridge count as other hosts. Its packets to multicast groups and broadcast addresses stay inside as well. jdix sets this up with `ip` from iproute2 and the kernel's IPsec policies (`CONFIG_XFRM_USER`), and refuses the build without either. Name lookups go to the host's name server. jdix installs a pinned nixpkgs build of passt from the binary cache, or else uses `/usr/bin/pasta`.
- On macOS the Seatbelt profile allows only TCP over IPv4 to other hosts, besides the system's resolver and its certificate checks. No address of this host can be reached, whatever its form. There is no IPv6, no UDP and no multicast, so these builders fail on a network that only has IPv6, and so do programs that look up names themselves over UDP or use an IPv6 socket for IPv4. Java and .NET do that by default, so jdix tells both to use IPv4 sockets unless the derivation chose. If such a builder fails, the last line of its log mentions this limit. pnpm 12 keeps its locks in `/tmp/pnpm-store-operation-locks-<uid>` whatever `TMPDIR` says, so jdix makes that directory for a builder that has pnpm among its inputs, and the builder may write plain files there, but no directories or links. Mix locks with a socket on the loopback interface, so `MIX_OS_CONCURRENCY_LOCK=0` is set there unless the derivation sets it. A builder that needs Swift fails on macOS, because jdix can't relocate Swift's standard library.
- A builder can reach other machines on the local network.

A Go module from `fetchgo` that needs a `PublicGoProxy` approval is not left to its builder. Other builders may contact any host, the Go proxy included.

A builder that may have Go fails with `BuildError::Unsupported` if the user's Go settings (`GOPRIVATE`, `GONOPROXY`, `GONOSUMDB`, or `GOPROXY` with another proxy that the builder does not get) keep any name from the servers that Go would ask, or if they can't be read. They come from the environment of this process and the file of `go env -w`, as in `GoSettings::from_env`. The modules it asks for are unknown, so neither a `PublicGoProxy` nor other settings that the host chose for its own approval change that. A builder counts if its name is that of Go modules, it has Go or Bazel among its inputs, or its derivation mentions a command of either, Go's download addresses or a Go variable, all checked during planning, and also if a store object that it sees, other than one of its plain sources, has the program of either in a usual place, checked right before it starts. This finds the common cases only. Any other builder gets `GOPROXY=off`, `GONOPROXY=none` and `GOSUMDB=off` with such settings, so that a Go in it downloads nothing, unless its script sets them again. They are not part of the recipe ID. Restoring a finished build and outputs from the binary cache need no check, and neither does a builder whose finished output a `BuildCache` still has, unchanged.

`NIX_SSL_CERT_FILE` is not passed to these builders. A pnpm fetch behind a proxy that inspects TLS with a company's own certificate fails.

The program of `fetchYarnBerryDeps`, `yarn-berry-fetcher`, ignores proxies in version 1.2.3 (nixpkgs 25.05 and 25.11). From 1.3.0 on it uses `https_proxy` and `all_proxy`, but not `http_proxy`. So with a proxy set, in lower or upper case, such a builder fails with `BuildError::Unsupported` during planning if the program would connect past it. A version that jdix was not tested with counts as one that ignores proxies. jdix recognizes the program by the name of its package among the inputs, so it misses one that is renamed or wrapped in another package. `no_proxy=*` counts as no proxy; other values of `no_proxy` make no difference. A binary cache with the output helps, or to unset the variables for one run if a direct connection is fine.

A lockfile that a native fetcher refuses only when it reads it, after planning, does not fall back to the builder.

### Run the sandbox tests

To run the synthetic tests, point `MISE_PKG_TEST_STATIC_SH` at a trusted, statically linked BusyBox, such as `/usr/bin/busybox` on Debian and Ubuntu. The tests copy it into a disposable private directory and run it only inside Bubblewrap. The four-node graph checks scheduling and reuse. The store-path test builds a derivation whose builder script starts with a `#!/nix/store/...-busybox/bin/sh` shebang and records another input's store path. It checks the sandbox environment, the detected references and the relocated result, and that a reference outside the closure fails. Another test builds the same derivation with each of the four reference lists, passing and failing. The structured-attributes tests check the builder's exact environment, the contents and modes of `.attrs.json` and `.attrs.sh`, and failing `allowedReferences`, `disallowedRequisites` and `maxSize` checks. The multi-output test in `tests/store` builds a derivation with `out`, `dev` and `lib`, checks each output's references and placeholder, relocates `dev` with its sibling, and builds a dependent that uses only `dev` and sees only that closure in `/nix/store`. A missing output and outputs that refer to each other in a cycle fail.

```sh
MISE_PKG_TEST_STATIC_SH=/usr/bin/busybox cargo test --offline --locked -p jdix-nix-build --lib graph::tests::isolated_diamond -- --ignored
MISE_PKG_TEST_STATIC_SH=/usr/bin/busybox cargo test --offline --locked -p jdix-nix-build --test store -- --ignored
MISE_PKG_TEST_STATIC_SH=/usr/bin/busybox cargo test --offline --locked -p jdix-nix-build --test structured -- --ignored
MISE_PKG_TEST_STATIC_SH=/usr/bin/busybox cargo test --offline --locked -p jdix-nix-build --test fixed a_build_reads -- --ignored
```

The last one fetches a synthetic fixed output and builds a derivation that copies it from its store path. Another ignored test downloads `hello`'s source from the GNU mirrors with `curl`, checks it against the store path and NAR hash at the pinned nixpkgs, and then installs the same path from cache.nixos.org:

```sh
cargo test --locked -p jdix-nix-build --test fixed realizes_the_pinned_hello_source -- --ignored
```

Keep `TMPDIR` short. Relocation uses fixed-width paths, so the prefix must be shorter than the store paths it replaces.

## Substitute or build a flake package on Linux or macOS

`ClosurePlan` connects an evaluated closure to the binary cache, the [fixed-output fetcher](#fixed-output-derivations) and the store-path builder. For each derivation output the package needs, it installs the output from the cache when the cache has it, downloads an uncached fixed output, and builds the derivation otherwise, like Nix's substitution. It then relocates the package output and its runtime closure into a private prefix.

```rust
use jdix_nix_build::{BuildCache, BuildDirs, ClosureOptions, ClosurePlan};
use jdix_store::Client;

// The host's system, such as "x86_64-linux" or "aarch64-darwin".
let closure = fetched.closure(&root_nar, root_nar_hash, "aarch64-darwin", "default")?;
// `None` relocates the package's `outputName`, usually `out`.
let plan = ClosurePlan::new(
    &closure,
    None,
    &Client::default(),
    BuildDirs::new(&store, &builds),
    ClosureOptions::new(),
    |key| {
        cache_get(key) // NotFound only for a definite miss, such as HTTP 404
    },
)?;
plan.cached(); // derivation outputs installed from the cache
plan.fetches(); // uncached fixed-output .drv paths to download
plan.builds(); // .drv paths to build, dependencies first, the package last
let report = plan.execute_trusted(
    &mut BuildCache::default(),
    |url| https_get(url), // downloads plan.fetches(), as for Fetcher::new
    &prefix,
    &prefix,
)?;
report.origins[plan.store_path()]; // Origin::Built { recipe_id }, Origin::Fetched or Origin::Cache
```

Planning walks the closure from the package, parents first, so every consumer adds the outputs it needs before a derivation is decided. A derivation whose needed outputs all have narinfos is installed with `Client::install_verbatim`, which checks the signature, NAR hash and size of every object in each output's runtime closure. Its own inputs are never looked up. A consumer that uses only `dev` needs only `dev`. An uncached fixed-output derivation is fetched instead of built. Derivations sharing its output path are fetched once, by the first with a supported fetcher and an HTTPS URL to download, after expanding `mirror://` URLs with a cached mirrors list. Its builder never runs, so its inputs are never looked up, apart from the mirrors list of a `mirror://` URL, which must be in the cache. Every other derivation is built locally, with all of its outputs, and their inputs are looked up next. That includes the package itself unless it is cached or is itself a fixed output, which is fetched with nothing to build. If the cache has some of a built derivation's needed outputs, they are installed anyway, as Nix substitutes what it can. The graph binds them at the derivation's own output paths, so a cached path that disagrees with the derivation fails planning. After the build, the cached objects are kept and the rebuilt copies ignored. By default, the sources of built derivations must also be in the cache. Builds see `/bin/sh` as the `shell` of the derivation that provides the package's `stdenv`, as Nix's `sandbox-paths` would supply it. That shell must also come from the closure and the cache. Planning installs objects and validates the `BuildGraph`, but runs no builder and downloads no fixed output.

For a package with `src = self`, pass the same root NAR used during evaluation. Use its logical store identity as the key.

```rust
use jdix_store::source::LargeSource;
use std::collections::BTreeMap;

let root = LargeSource::verify(&root_nar, root_nar_hash)?;
let sources = BTreeMap::from([(root.source_path()?, root_nar.as_slice())]);
let plan = ClosurePlan::new(
    &closure,
    None,
    &Client::default(),
    BuildDirs::new(&store, &builds),
    ClosureOptions::new().with_sources(&sources),
    cache_get,
)?;
```

Only supply keys in `closure.sources`. A local NAR can satisfy a direct source edge of a local build. The planner checks its recursive SHA-256 store path, seals the file or directory in the private store and rehashes the tree even on reuse. It accepts reference-free sources up to 256 MiB each with links confined to the object. Mismatches fail without a cache fallback. A cached package skips its build inputs as usual. The shell, cached outputs and all their runtime dependencies still require signed cache entries. If a signed dependency is also supplied locally, the planner verifies both and retains `Origin::Cache`.

The transport receives cache keys, as for `Client::install`. Return `io::ErrorKind::NotFound` only when the cache definitely lacks a key. A missing narinfo for a needed output means "fetch it" for a fixed output and "build it" for anything else. Any other transport error, a missing reference of a cached object, a bad signature or a NAR mismatch stops planning. Each narinfo is requested at most once. `store` holds the verbatim objects, so dedicate it to them and never share it with `Client::install`. Both `store` and `builds` must be existing canonical private directories.

`execute_trusted` runs the graph with `BuildGraph::execute_trusted_with_fetcher` and relocates the requested package output with `StoreOutput::relocate`. The output defaults to the closure's `output_name`, the package's `outputName` as `nix build` would select it, and `plan.output()` names it. A package whose `outputName` is not a string, or fails as `builtins.tryEval` would catch, has none, so planning it needs an explicit output, as `nix build` would need `^out`. Its transport downloads the fixed outputs, as for `Fetcher::new`. Planning already found them missing from the binary cache, so it is not asked again. Each download is checked against its pinned hash before any consumer is built, and a mismatch fails with `BuildError::Fixed`. If the requested output is cached, nothing is fetched or built, and the cached output and its runtime closure are relocated. The `ClosureReport` holds the relocation report, the origin of every relocated object (`Origin::Cache`, `Origin::LocalSource`, `Origin::Fetched`, or `Origin::Built` with its recipe ID), every cached derivation output, every fetched fixed output with its `.drv` path and NAR hash, and every locally built output with its `.drv` path, output name, store path, recipe ID and local NAR hash. An output kept from the cache is reported as cached, not built. Fixed outputs are reported by where their bytes came from. If a shared `BuildCache` already holds one realized from a binary cache by `BuildGraph`, it is listed with the cached outputs and has `Origin::Cache`.

An uncached fixed output whose fetcher is not one of the [supported fetchers](#fixed-output-derivations) needs `ClosureOptions::with_fixed_builders`. Without it, it fails with `BuildError::Unsupported` naming the derivation, before anything runs. So do uncached sources, content-addressed outputs, dynamic outputs and the other limits listed above. A package like the parity fixture's `default`, a `stdenv.mkDerivation` with a `fetchurl` source, works with its stdenv from cache.nixos.org, whether or not the cache has its source. So does its `script`, a `writeShellScriptBin` with structured attributes. For a structured derivation, `stdenv` and `shell` are read from its attributes.

### Test against a cache

The synthetic tests in `tests/closure.rs` use an in-memory signed cache and a fake upstream. They cover a cached package (relocated without a sandbox, and none of its inputs looked up), complete and partial misses that fail clearly before anything runs, a mixed plan that builds only what the cache lacks, an uncached fixed output that is fetched instead (including `mirror://` URLs and a hash mismatch that stops before any build), unsupported fetchers, and transport, reference and signature failures. Multi-output cases cover a dependent that needs only a cached `dev`, the requested output and its default, a partially cached derivation whose cached `out` is kept, must match the derivation's path, and whose content-addressed output stays unsupported, and a cached output reached only through the sandbox shell, which fails planning clearly. With BusyBox, more tests build the mixed plan, check every origin and recipe ID, and run the relocated binary; fetch the uncached source, build with it and relocate it as part of the package's runtime closure; and build the partially cached derivation and relocate either output of the package:

```sh
MISE_PKG_TEST_STATIC_SH=/usr/bin/busybox cargo test --offline --locked -p jdix-nix-build --test closure -- --ignored
```

The local tests in `tests/flake.rs` build two packages of the parity fixture in `crates/jdix-nix-runtime/tests/differential/parity/fixture/flake.nix` on Linux x86-64, and a third flake with the same lock: a `stdenv.mkDerivation` with `outputs = [ "out" "dev" ]`. Each evaluates the flake with the native evaluator, checks that only the package itself would be built, then builds it in Bubblewrap with everything else from a cache.nixos.org mirror (about 100 MB in all). For `default`, the test checks the relocated `share/hello-parity` files, including the README from the cached `fetchurl` source. A second `default` test hides the source tarball's narinfo, so the source is downloaded from the GNU mirrors through the fixed-output fetcher instead, and checks that it matches the NAR hash on cache.nixos.org before the same build. `script` uses structured attributes. Its test runs the relocated `bin/hello-parity-script` and checks its output and that its shebang names the relocated bash. The two-output package builds both outputs. Its test relocates `out` alone, then `dev` with `out`, and checks that stdenv moved the header to `dev` and that the header and `nix-support/propagated-build-inputs` name the relocated `out`. Set `MISE_PKG_TEST_NIXPKGS_TARBALL` to the GitHub archive of nixpkgs at `dd3cfcafd3168dacca0c76edcb40f60247041ade`, and `MISE_PKG_TEST_CACHE` to the mirror directory with keys as relative paths (`<hash>.narinfo`, `nar/<hash>.nar.zst`). A missing key is a cache miss. To fill the mirror, set `MISE_PKG_TEST_CACHE_FILL=https://cache.nixos.org` for one run, and the test downloads missing keys with `curl`. The fetched source is kept under `upstream/` in the mirror. Later runs need no network.

```sh
MISE_PKG_TEST_NIXPKGS_TARBALL=$HOME/parity/nixpkgs.tar.gz MISE_PKG_TEST_CACHE=$HOME/parity/cache \
  MISE_PKG_TEST_CACHE_FILL=https://cache.nixos.org \
  cargo test --locked --release -p jdix-nix-build --test flake -- --ignored --nocapture
```

On Apple Silicon the same command runs the tests in `tests/flake/darwin.rs` instead, for a flake with the same lock and three `aarch64-darwin` packages: a C program built with `stdenv.mkDerivation` with `out` and `dev`, a structured-attributes script, and a package like the parity fixture's `default`, whose source tarball the test hides from the mirror, so it is fetched from the GNU mirrors and checked against cache.nixos.org's NAR hash before the build. Each package is built twice from the same store into fresh private store directories, and the test checks that both builds produce the same NAR hashes. It then runs the relocated program or script. Set `TMPDIR=/tmp`, as macOS's per-user temporary directory is too long for the relocated prefix to fit the store paths.

```sh
TMPDIR=/tmp MISE_PKG_TEST_NIXPKGS_TARBALL=$HOME/parity/nixpkgs.tar.gz MISE_PKG_TEST_CACHE=$HOME/parity/cache \
  cargo test --locked --release -p jdix-nix-build --test flake -- --ignored --nocapture --test-threads 1
```

## Build with pre-relocated inputs on Linux or macOS

On Linux or macOS, call `BuildPlan::from_runtime(&plan, &store, &staged)` with a `jdix_nix_runtime::DerivationPlan`. Bind each source or derivation output with `StagedInput::from_relocation(edge, original_store_path, &report)`. The caller must authenticate the graph, including the mapping from a derivation and output name to the original store path. Nix's top-level JSON alone cannot establish that mapping. Use a trusted `jdix_relocate::Report` containing only verified dependencies of this build. Keep those private trees immutable and available for the lifetime of the result. The plan rewrites every complete `/nix/store/<hash>-<name>` path in the arguments and environment to its private location, and `out` to the private output. `builtins.placeholder "out"` in an argument, or in the name or value of a variable, becomes the private output path too. One followed directly by a character that a store name may contain is rejected, because the result would name another object. These builds stage no files, so a non-empty `passAsFile` returns `BuildError::Unsupported`. The recipe ID still covers the derivation as written. Plans from earlier versions used a different recipe identity, so their directories never block a new build.

`execute_trusted()` on a runtime plan requires the host sandbox: `/usr/bin/bwrap` on Linux ([on NixOS](#bubblewrap-on-nixos), the one of the system), `/usr/bin/sandbox-exec` on macOS. On Linux it runs the staged builder in new namespaces, including a user namespace in which it runs as uid 1000 and gid 100, with no external network, read-only input trees, a writable private build directory, and private proc and dev mounts. No host shell or system Nix is mounted. The current implementation requires a self-contained builder. Missing isolation fails the build.

On macOS a Seatbelt profile denies everything by default, including network access, IPC, Mach services and every host file. It allows only reading and executing the staged inputs, reading, writing and executing the private build directory, `/dev/null`, `/dev/zero`, `/dev/random`, `/dev/urandom` and the process's own `/dev/fd` entries. macOS has no supported static executables, so the profile also allows reading dyld and its shared cache, reading the macOS version from `/System/Library/CoreServices/SystemVersion.plist`, listing `/`, reading the metadata (never the entries) of the ancestors of the build directory and staged inputs, so the builder can call `getcwd`, and reading most sysctls. A build gets information about its own processes, but not about others, apart from the few facts that the [security page](https://github.com/jdx/jdix/blob/main/docs/architecture/security.md#macos-seatbelt) lists. Nothing else from the host is readable, including `/bin/sh` and the libraries that Darwin derivations list in `__impureHostDeps`, so a builder must still be self-contained apart from the dyld shared cache. dyld strips `DYLD_*` variables from SIP-protected programs such as `sandbox-exec`, so the derivation environment travels as arguments to `/usr/bin/env -i` inside the sandbox and reaches only the builder. The launcher itself starts with an empty environment. The sandbox applies to every child of the builder and cannot be lifted. The older `from_json` entry point still requires caller-provided isolation and uses a distinct recipe identity.

A build may signal any process in its own sandbox, including orphans and processes in other groups or sessions. It cannot signal any other process, such as the one that launched it or another build, but the error still shows whether a process ID is in use.

## Run a trusted development command on macOS

Select a flake with `Installable::DevShell(None)` and authenticate its inputs with the signed binary cache. For a shell with no local sources, use an empty source map.

```rust
let objects = dev_shell_inputs(&closure, &client, &store, &sources, fetch)?;
let plan = DevShellPlan::new(&closure, &objects)?;
let output = plan.run_relocated_trusted(&scratch, &["tool", "--version"])?;
```

Keep the verified objects immutable and live. Each call relocates the selected input closure into a new private directory below `scratch`. Use a short canonical directory outside the inputs. The generated prefix needs ten bytes beyond the scratch path plus room for a slash and an alias in the shortest store path. The writable work tree is separate. Seatbelt denies network and checkout access to setup, the command and their children.

To run in a writable copy of the project, pass the same in-memory selection used to evaluate the flake. For example, a Git host can select tracked files and parent directories during capture, excluding untracked files and Git metadata.

```rust
let source = local.source()?;
let output = plan.run_relocated_trusted_in_snapshot(
    &scratch, &["tool", "check"], &source, Path::new("src"),
)?;
```

Use `.` for the selected tree root. The directory must exist in the archive without following links. Every link must resolve within the selection. The snapshot can contain up to `DevShellPlan::MAX_SNAPSHOT_ENTRIES` non-root entries and must round-trip on the scratch volume without changes. Both setup and the command can access all selected entries. Setup starts in the separate build directory. The command starts in the requested directory after setup. Changes affect only this invocation's private copy. Allow disk space for the copy and remove abandoned scratch after an interruption once all children have exited. The default call still exposes no project files.

The shell must provide Bash and a self-contained `stdenv/setup`. The shell derivation's builder and `shellHook` never run. Pass a command name on the setup PATH and literal arguments. The directory of the shell's own Bash ends that PATH if it holds an `sh`, as in nixpkgs, so `sh` is found even in a shell that adds no stdenv or an empty PATH. A PATH that setup made readonly is left alone. The call captures stdout and stderr with null stdin. Check the returned status, which includes setup. macOS has no PID namespace to end what the command leaves running, so cleanup retries for about two seconds while such a process still adds files, as the telemetry process of `go` does. If final cleanup fails, inspect the command result and remaining directory in `BuildError::DevShellCleanup` before retrying. Structured shell roots, host interpreters such as `/bin/sh` by path, and inputs the relocator cannot rewrite are unsupported. There is no fallback to host Nix or an unsandboxed shell.

## System calls that Nix refuses

Nix's Linux sandbox answers a few system calls with an error (its `filter-syscalls` setting), and what a builder leaves can depend on that: after a refused `chmod 4755` a file isn't executable. Store-path builds get the same answers from a seccomp filter that Bubblewrap loads:

- `chmod`, `fchmod`, `fchmodat` and `fchmodat2` with a setuid or setgid bit fail with `EPERM`, for files and directories, and change nothing. The sticky bit is allowed, and so is creating a file with such a mode;
- `setxattr`, `getxattr`, `listxattr` and their variants fail with `EOPNOTSUPP`, so extended attributes and ACLs look unsupported.

This holds for x86_64 and aarch64, and for 32-bit x86 calls. It makes results equal and is not a security boundary: outputs never keep a setuid or setgid file with or without it. The check before a build (see [Check the sandbox](#check-the-sandbox)) tries the filter. If the sandbox only starts without it, as on a kernel without seccomp filters, builds run without it and these calls reach the file system. The first check with a clear answer decides for the rest of the process. A single build also runs without the filter if its arguments only fit Bubblewrap's limit of 9,000 without it, or if the filter can't be prepared, for example because no file descriptor is free. No build is repeated without the filter after it failed. Without the filter, the same derivation can give another output than with it or in Nix, and mise-pkg gives no notice of that. Development shells, sandboxed apps, Go vendoring, pre-relocated builds and builds without a sandbox have no such filter, though Nix also filters calls with `sandbox = false`.

## Build without a sandbox on Linux

Where no sandbox can start, as in Docker with its default seccomp profile, which refuses user namespaces, a plan in the system store at `/nix/store` can build without one. The container or machine is then the only isolation. Call `ClosurePlan::without_sandbox` explicitly; nothing turns it on by itself:

```rust,ignore
let plan = ClosurePlan::new(
    &closure,
    Some("out"),
    &client,
    BuildDirs::new(Path::new("/nix/store"), &builds),
    ClosureOptions::new(),
    fetch,
)?
.without_sandbox()?;
let report = plan.execute_in_system_store_trusted(&mut BuildCache::default(), upstream)?;
```

A plan with a private store refuses with `BuildError::Unsupported`. A build must see its inputs at `/nix/store`, and for a private store only the sandbox can mount them there. The fix is a system store (`mise-pkg store system setup`) or a host where the sandbox starts. macOS refuses too, since Seatbelt needs no privileges.

Each builder then runs on the host as the current user, with the host's files, network, users and `/bin/sh` (not the stdenv shell the sandbox would mount there), and can change anything that user can, the whole system store included. Its environment is the derivation's alone, with `/build` in the derivation's build variables replaced by a fresh private build directory, which is also its working directory. When it exits, its process group and every process still holding one of its claims' descriptors (such as one that left the group with `setsid`) are killed, and the build waits until none is left. Every build prints a warning naming its outputs to stderr.

Outputs go straight into `/nix/store`, so each output is claimed first through `SystemStore::claim`. Its store path must be empty, or the build is refused and the path left alone. Until the claim is released, every installation and import into the store refuses that path. A lock on `.<name>.lock` beside the build directory, a file that is never removed, decides which build owns the plan's build directory: another build holding it is refused. Holding it, a build directory with a `.lock` marker inside was left by an interrupted build and is removed, and one without the marker holds a finished build's outputs and is refused. The builder receives duplicates of the plan's lock and its output claims' locks from descriptor 3 on. Input claims stay with mise, so a large closure costs the builder no descriptors; if mise dies, a later sweep may remove an input while a surviving builder still reads it, but that build's outputs are never imported. If mise is killed, they stay locked only while some process keeps one of those descriptors open, whether or not it is still in the builder's process group. While they do, no other build or sweep touches what it is still writing. Once none does, the next build of the same plan removes the build directory and the next claim's sweep removes what was written in the store. A process the builder starts that closes those descriptors is not tracked once mise is gone, and nothing protects what it writes; with no sandbox, nothing contains it.

When the builder exits, mise kills its process group and every process whose descriptor shares one of those locks, as `/proc/<pid>/fdinfo` shows, before releasing any claim. A store operation in another process that only opens a claim's marker shares no lock, and is left alone. If `/proc` doesn't show locks, the build is refused before the builder runs. If something outlives SIGKILL for ten seconds and every such process shares every one of those locks, mise closes its own descriptors without unlocking them, so the locks last exactly as long as those processes, even in a long-running program that embeds mise-pkg. If one shares fewer, or `/proc` can't be listed afterwards, the claims and the build directory stay locked until mise exits. So do they, and the build fails, if a process that may be the builder's started during the build and mise can't read its descriptors for ten seconds, such as a non-dumpable one. A process may be the builder's if it is in the builder's process group, or below the builder or mise with nothing older than the builder in between. No other process can have inherited a lock, so `sudo` in the same terminal, another login or a system service does not fail the build. While the build runs, mise is a child subreaper, so what the builder leaves behind is reparented to mise rather than to init and is still found; mise reaps those it kills. A process whose main thread has exited counts for as long as another of its threads runs, and then the descriptors of all its threads are searched. So are those of every process that may be the builder's. For any other process mise reads only the main thread's descriptors, so it does not see a lock that only another thread's separate set holds. A process that is exiting is waited for rather than failing the build: its descriptors can't be read once its memory is released, but close a moment later. In a program that embeds mise-pkg, a process the builder leaves that closed those descriptors and left the group becomes that program's child, and is not reaped.

Claims only protect a path from writers that check them. Before building without a sandbox, stop or upgrade every program that writes to the system store, such as an older mise, and don't run older ones while a claim is held.

After the builder succeeds, each output moves to the private build directory, and its claim is released at once. If that directory is on another file system, `Claim::move_out` copies the output instead, under the exclusive store lock and the same checks that the claim still covers its path, staged beside the target and renamed into place, and then removes it from the store. Outputs are taken from the store directory the claims were taken in, held open since then, and a build whose store was replaced at `/nix/store` in the meantime fails. The audit then runs as for a sandboxed build, and realization imports the output into the store by its NAR hash. So the store path never holds an output that was not audited and imported. A failed build removes what it wrote to the store.

An input already in the store is checked by its NAR hash and used in place. Any other, such as a local output, is copied to its store path under a claim for that build alone, checked by its NAR hash, and removed when the build ends, or by the next claim if this process is killed, so a build leaves no input in the store that reclaim cannot account for. An input another build holds fails the build; retry once that build finishes. A derivation with an output that is already valid is unsupported, as the builder would overwrite it. An unsandboxed build has its own recipe ID and build directory, so neither a `BuildCache` entry nor a receipt from one is reused by a sandboxed plan. Development shells, sandboxed apps and Go vendoring still need the sandbox.

## Check the sandbox

Seatbelt and Bubblewrap launches close inherited descriptors above stdin, stdout and stderr. Failure to mark the descriptors stops the launch. On macOS, avoid raising the process file descriptor limit concurrently with a launch. The guard computes its upper bound before spawning the child.

mise-pkg always runs the host's `/usr/bin/bwrap`, never a `bwrap` on `PATH`. Distribution policy such as Ubuntu's AppArmor profile for Bubblewrap attaches to that path. NixOS has no such file, and [there](#bubblewrap-on-nixos) mise-pkg runs the one of the system. Builds need nothing newer than Bubblewrap 0.4.0. Other sandboxes need newer options: sandboxed apps need `--clearenv` (0.5.0) and `--size` (0.7.0), Go vendoring needs `--disable-userns` (0.8.0), and development shells need `--perms` (0.5.0) to snapshot a checkout of up to 512 entries, `--ro-bind-fd` (0.10.0, backported to 0.6.3) to mount a checkout, and `--overlay-src` and `--tmp-overlay` (0.11.0) to snapshot a larger one. Before launching, mise-pkg checks every such option against `bwrap --help`, including those it passes through `--args`, which also lists backported options. If one is missing, it returns `SandboxError::Outdated`, naming the option and the release that added it, instead of letting Bubblewrap fail with "Unknown option". A large checkout is checked before it is staged, so a refusal leaves nothing behind. The help text is read again whenever that file changes, so an upgrade needs no restart. For example, Ubuntu 24.04 ships 0.9.0 and Debian 12 ships 0.8.0, so a development shell over a large checkout needs a newer Bubblewrap there.

The modes of the sandbox's directories need `--chmod` (0.5.0). An older Bubblewrap leaves them out. If it didn't answer `--help` in time, mise-pkg passes `--chmod` anyway, and an older one then fails with `bwrap: Unknown option --chmod`. Try again, or install Bubblewrap 0.5.0 or later.

Between mise-pkg and Bubblewrap runs a shell of the host: the first of `/bin/sh`, `/usr/bin/sh`, `/bin/bash` and `/usr/bin/bash` that is executable. It sets a build's umask to 022, as Nix does, and ends the sandbox when mise-pkg is killed. On a host with none of them, a build is started from a thread with a umask of its own, so the rest of the process keeps its umask. This uses `unshare(CLONE_FS)`, which needs no privileges. If a seccomp filter refuses it, the build keeps the caller's umask, which can change the modes of its outputs. As root, jdix refuses a build on a host without these shells, because one of them reports from inside the sandbox whether the kernel's settings are read-only. Pre-relocated builds and Go vendoring don't use such a thread, so without a shell they keep the caller's umask. A sandbox that was still being set up when mise-pkg was killed then also runs to its end, closures too large for Bubblewrap's arguments can't be used, and fixed-output builders with network access are refused.

On Linux, an enabled checkout mount gets one explicitly mapped descriptor for setup. This requires Linux 5.11 or later with `close_range` permitted by the host or container policy.

Every isolated build first runs the host's `true` in the host sandbox. On macOS that is the Seatbelt profile every build starts from, plus permission to run `/usr/bin/true`. A failure that `sandbox-exec` reports itself (other than a failed `execvp` of the probe) refuses the build with `sandbox-exec`'s own message and no hint. On Linux it is a Bubblewrap sandbox with the isolation every build uses (namespaces including a new user namespace, uid 1000, gid 100, the host name `localhost`, `/dev`, `/proc` and a read-only root), plus read-only `/usr`, `/bin`, `/lib` and `/lib64` (and on NixOS `/nix/store`, where its `true` is), and the filter for [system calls that Nix refuses](#system-calls-that-nix-refuses). A failure is only one of the sandbox if the same run also fails without the filter. A success on either platform is remembered for the rest of the process. The check happens before the build directory is reserved. If that run fails, a second run requests only the isolation every build uses. Only a Bubblewrap setup failure in that second run refuses the build, so a host that blocks just the system directory binds can still build. If the check fails, the build returns `BuildError::Sandbox` with Bubblewrap's own message and a hint for the likely cause (see [Linux sandbox requirements](#linux-sandbox-requirements)). A builder that fails is still reported as `BuildError::Failed`.

Call `check_sandbox()` ahead of time to skip builds on a host that can't run them. An error means no build can run here, so go straight to a binary cache. It returns `SandboxCheck::Verified` when the probe ran inside the sandbox. As a user who could change kernel settings or the device files, such as root, it also checks the read-only mounts that prevent this, and an error there refuses builds too. It returns `SandboxCheck::Unverified` when the check was inconclusive: it found no Bubblewrap setup failure but never saw the probe run. That happens when the host has no `true` in `/usr/bin`, `/bin` or NixOS's system, it couldn't execute with only the system directories mounted, those binds were refused, the probe was killed, or it couldn't be started because of a temporary resource limit (for example, running out of file descriptors or memory). Any other failure to launch Bubblewrap, such as a missing, non-executable or corrupt binary, is an error. An unverified result is not evidence that the sandbox works.

Both success results describe the host, not a particular build. The check never mounts a build's staged inputs or private build directory, so a build can still fail with `BuildError::Failed` if the host denies one of those binds. Treat a failed build as a possible reason to use the cache too. `BuildError::Disallowed` and `BuildError::TooLarge` are different: the build ran, and its output broke the derivation's own `outputChecks` or [reference constraints](#reference-constraints). As in Nix, a cached substitute is not checked against those rules, so falling back accepts it on the cache's signature alone. Stop instead if the rules must hold whatever the output's origin:

```rust
use jdix_nix_build::check_sandbox;

if let Err(error) = check_sandbox() {
    eprintln!("{error}");
    // Install a cached output instead of building it.
} else {
    // Build, and fall back to the cache if the build fails or the
    // sandbox refuses it.
}
```

To check a host by hand (an unverified check fails this test):

```sh
cargo test -p jdix-nix-build --lib host_sandbox -- --ignored --nocapture
```

## Linux sandbox requirements

Installing from a binary cache never starts a sandbox: substituted packages and tools, cached flake outputs, and cached flake apps run without `--sandbox` need no user namespaces and no Bubblewrap. Local builds, development shells and sandboxed apps (`LocalPackage::sandboxed_app`) run in Bubblewrap, which needs an unprivileged user namespace. mise-pkg always runs `/usr/bin/bwrap`, or [on NixOS](#bubblewrap-on-nixos) the one of the system, never a `bwrap` found on `PATH`. A setuid Bubblewrap does not help, since every sandbox asks for a user namespace explicitly.

The sandbox of a build at store paths has a process group of its own, so Ctrl-C in a terminal reaches only the process that started the build, while a `BuildPlan`'s own sandbox stays in the caller's group, so that Ctrl-C ends it. Both end with the process that started them. A host that handles the signal and goes on must end the sandbox of a build at store paths itself, for example by killing Bubblewrap's process.

### Bubblewrap on NixOS

NixOS has no programs in `/usr/bin` and `/bin` but `env` and `sh`. Add Bubblewrap to the system and run `nixos-rebuild switch`:

```nix
environment.systemPackages = [ pkgs.bubblewrap ];
```

If nothing is at `/usr/bin/bwrap`, mise-pkg runs `/run/current-system/sw/bin/bwrap`. A link to a file that doesn't exist counts as something, so remove one that is left over. It runs that program only if root alone can change what that path leads to: every directory, link and file on the way must belong to root, and nobody else may write to it. `/nix/store` itself may be writable for the group of Nix's builders, because its sticky bit keeps them from replacing what belongs to root. Otherwise the error names the file or directory that fails this check. There is no setting for another path. A `bwrap` from `nix shell` or a user's profile is not used. Neither is a program that gets more rights when it starts: one with a setuid or setgid bit or file capabilities, or anything in `/run/wrappers`.

The check runs for each command, but the program is then started by its name in `/run/current-system`. If root switches to another system in between, the program of the new one starts.

The other programs of the host that the sandbox needs come from the same place under the same conditions: `true`, `nsenter`, `mount`, `setsid`, `setarch`, `prlimit`, `bash`, `ip`, `head`, `readlink` and `pasta`. NixOS has all of them but `pasta` by default. If one is refused, `jdix doctor` or the build that needs it says why. Only `setsid`, `head`, `readlink` and `bash` are left out silently, because a sandbox also works without them.

When the sandbox can't start, `SandboxError::Setup` carries Bubblewrap's own message and a `SandboxHint`. The hint comes from Bubblewrap's message where that names the cause (a namespace limit), and otherwise from this process's AppArmor label, sysctls and container markers. Those say where the process runs, not which control denied the setup.

| Hint | Where | Bubblewrap says | What lets the sandbox start |
|---|---|---|---|
| `AppArmor` | `kernel.apparmor_restrict_unprivileged_userns = 1`. Without root, mise-pkg can't tell whether `/usr/bin/bwrap` has a profile, so the hint covers both cases. Ubuntu 24.04 and 24.10 ship none. | `loopback: Failed RTM_NEWADDR: Operation not permitted` | An AppArmor profile for `/usr/bin/bwrap` that allows `userns`. Ubuntu 25.04 and later ship one (`bwrap-userns-restrict` in the `apparmor` package), and the sandbox works there with no change. |
| `Nested` | Inside another Bubblewrap sandbox on Ubuntu (AppArmor label `bwrap//&unpriv_bwrap` or `unprivileged_userns`) | `No permissions to create a new namespace` | Run outside that sandbox. |
| `UserNamespacesDisabled` | A namespace limit is reached: `user.max_user_namespaces = 0`, `kernel.unprivileged_userns_clone = 0` (Debian before 11), another `user.max_*_namespaces` limit at zero or used up (such as `max_net_namespaces`), the nesting depth, or a parent sandbox's limit (`bwrap --disable-userns`) | `Creating new namespace failed: nesting depth or /proc/sys/user/max_*_namespaces exceeded (ENOSPC)` | For a sysctl, an administrator raises it. For a parent sandbox, run outside it, or start it without `--disable-userns`. No container option changes either. |
| `Docker` | A Docker container with the default profiles, as root or not | `No permissions to create a new namespace` (the default seccomp profile refuses it; Bubblewrap 0.9 says `create new namespace`) | Relaxing the container: see below. |
| `Container` | Another container runtime, such as Podman | Depends on the runtime. Rootless Podman 5.7 with its default profile: `Can't set hostname to localhost: Operation not permitted` | The runtime's options for user namespaces, mounts and `/proc`. |

Docker's default seccomp and AppArmor profiles, along with its masked `/proc` paths, block the sandbox. If you accept weaker isolation between the container and its host, and user namespaces aren't disabled on the host, a container needs all three of these options:

```sh
docker run --security-opt seccomp=unconfined --security-opt apparmor=unconfined --security-opt systempaths=unconfined …
```

`--privileged` also works. Each option weakens the container's isolation from its host.

The builder of a fixed output with network access also needs the device `/dev/net/tun` and `ip` from iproute2. Add `--device /dev/net/tun`, which works in Docker and Podman, and install the package `iproute2` (on Fedora `iproute`). If one is missing, jdix refuses such a plan before it builds anything.

If the user that runs jdix owns the device files in `/dev`, as root does, jdix mounts them read-only in a private copy of the host's mounts and starts every sandbox inside it. Programs can still use the devices, but not change the files. This needs `/usr/bin/nsenter`, `/bin/mount` and `/bin/sh`, for which those of BusyBox suffice, and one more level of user namespaces. On a host without `nsenter` or `mount`, such as a small container image, jdix instead makes its own copies of the device files in `/dev/jdix-devices` if it may, which belong to another user. It refuses to build if neither works. The private copy of the mounts lasts as long as the process, so a file system that is mounted on the host later may not show up in sandboxes, and one that is unmounted may stay in use until then.

Bubblewrap takes at most 9,000 arguments, and each store path needs three. For a closure that doesn't fit (more than about 2,900 store paths), jdix first mounts the paths read-only in a private copy of the host's mounts and starts the sandbox inside it. The sandbox shows the same paths, modes and mounts as for a small closure. This needs `/usr/bin/nsenter`, `/bin/mount` (both from util-linux) and `/bin/sh`, and one more level of user namespaces. `fs.mount-max` still limits a closure, to just under 50,000 store paths by default; a larger one is refused before the build starts.

`tools/linux-sandbox-matrix.sh` records which operations work in each of these environments, with the error each failure prints, by running a mise build with mise-pkg on a fixture flake.

## Inspect external flake sources offline

`FlakeSources::verify` takes the exact v7 lock text, its independently trusted SHA-256 digest and a `BTreeMap<String, &[u8]>` of uncompressed NARs keyed by non-root **node label**. A `follows` alias uses the same node. Different labels require separate entries even if both borrow the same bytes.

```rust
use jdix_nix_build::FlakeSources;

let sources = FlakeSources::verify(lock, lock_sha256, &archives)?;
let graph = sources.graph();
let helpers = graph.nodes[&graph.root].inputs.get("helpers")
    .and_then(|label| sources.source(label))
    .ok_or("missing helpers input")?;
let module = helpers.file("module.nix")?;
```

Each full archive must match its node's `narHash`, including files outside the selected `dir`. Reads stay inside that directory and reject symlinks. `flake_nix()` returns the selected UTF-8 entrypoint for flakes and `None` for source-only inputs. Limit downloads separately. The graph accepts at most 64 MiB of NARs, 100,000 entries and 8 MiB of indexed paths in total.

### Fetch locked inputs

`FetchedSources::fetch` produces those archives from the lock and a transport you supply. The transport is a closure that receives an HTTPS URL and returns a reader. The library never opens a network connection itself.

```rust
use jdix_nix_build::{FetchedSources, FlakeSources};
use std::collections::BTreeMap;

let fetched = FetchedSources::fetch(lock, lock_sha256, |url| http_get(url))?;
// Reading an archive from a reopenable cache can fail, so export them
// first and keep the map alive while the sources borrow from it.
let archives = fetched.archives()?;
let borrowed: BTreeMap<_, _> = archives.iter().map(|(label, nar)| (label.clone(), &nar[..])).collect();
let sources = FlakeSources::verify(lock, lock_sha256, &borrowed)?;
```

| Locked `type` | Download |
| --- | --- |
| `github` | `https://github.com/<owner>/<repo>/archive/<rev>.tar.gz`, or `https://<host>/api/v3/repos/<owner>/<repo>/tarball/<rev>` when `host` is set |
| `gitlab` | `https://<host or gitlab.com>/api/v4/projects/<owner>%2F<repo>/repository/archive.tar.gz?sha=<rev>` |
| `tarball` | The locked `url`, which must use HTTPS and contain no credentials |
| `git` | Git smart HTTP (protocol version 2) at the locked `url`, which must use HTTPS and contain no credentials, query or fragment. The one exception is a `?dir=SUBDIR` that repeats the locked `dir`, which is not sent to the server. `check_declarations` also requires the original and locked records to name the same directory. `FlakeSources::verify` alone reads only the locked record and does not compare them. Needs `FetchedSources::fetch_with`. An absolute `file://` URL is read from a local repository instead, with the limits described below |
| `file` | The locked `url` of a non-flake input, with an identical original URL and a locked SHA-256 NAR hash. See below for the URLs. |
| `path` | None: read from the source cache, which `substitute_paths` fills from a signed binary cache. A bare indirect `nixpkgs`, `nixpkgs-unstable`, `nixos-unstable` or `nixos-unstable-small` input must lock the exact `/nix/store/<hash>-source` identity derived from its SHA-256 NAR hash. |

A lock that names such a path has no other origin, so Nix takes it from a substituter when its store lacks it. `FetchedSources::substitute_paths` (or the `LocalFlake` method) does the same for each one the source cache lacks. It takes a `jdix_store::Client` and a transport for binary cache keys, and stores a tree only if a trusted key signed the narinfo for exactly that path with the locked NAR hash and no references, and the NAR has that hash. A path the binary cache lacks is an error, and so is any difference. It also refuses a path the source cache lacks if a `git` node of the same lock has that `narHash` and a `lastModified` or `revCount`, because the stored tree would skip the [checks of that metadata](#fetch-locked-inputs). Nix also accepts a path that differs from the one its `narHash` gives, or an unsigned content-addressed path. Both are refused here.

Then call `fetch_cached` or `fetch_with`. They never substitute: a missing or corrupt entry fails before any download. They check the canonical store identity and re-verify the entire cached NAR against the trusted lock. For `path` inputs, nothing opens the host's `/nix/store` or contacts a registry. [Relative inputs](#relative-path-inputs) are inside another source and are handled separately. No host path is supported.

A file URL is `https://HOST/PATH`, optionally with a query, and without a port, credentials or fragment. `PATH` may contain ASCII letters, digits and `-._~:@`, with no empty, `.` or `..` segment. Nix locks other characters percent-encoded, such as `+` as `%2B`, and jdix does not accept percent-encoding. A query such as `?file=list.txt` goes to the server unchanged. It must have the form that Nix locks: `NAME=VALUE` options with unique names in byte order, where values can also contain `/`. The options that Nix reads itself, such as `narHash` and `dir`, are refused, as are names that suggest a secret, such as `token`.

The transport supplies the response body without unpacking. The URL, with any commit or branch in it, only locates the data. When the file behind a branch has changed since it was locked, the fetch fails, as it does in Nix. The authenticated lock pins the recursive NAR hash of one non-executable regular file. A directory containing that file has a different identity. Cache reads enforce the same root type and a 64 MiB NAR limit. Access the root file with `BoundSource::file("")`. The flake URL may use an explicit `file+` prefix. It must do so if the path ends in an archive extension such as `.tar.gz`, since Nix would otherwise unpack it. Instead, a file or tarball input can declare its type as an attribute, as in `{ type = "file"; url = "URL"; flake = false; }`. Then the type and the unprefixed URL must both equal the lock's original.

A `file:///dev/null` or `file:/dev/null` input with `flake = false`, as `devenv` templates and `flake-parts` projects declare, is an empty regular file. Its `narHash` must be the one of an empty file, and so must a pin in the declaration. A URL alone may have a `file+` prefix and carry the pin as its only parameter, `narHash`. With `type = "file"`, the URL must be exactly one of the two and the pin is a separate `narHash` attribute, as Nix takes a typed URL as it is. jdix builds that NAR itself: it opens no path and makes no request. No other `file:` input on the local machine is accepted.

Every other type, including `indirect` and `mercurial`, fails with `BuildError::Unsupported` before any request is made. So do fetcher attributes that could change the tree, such as `lfs`.

Each archive is decompressed (gzip, bzip2, xz, plain tar or, on Linux and macOS, zstd) and unpacked without creating any of its files. Data after the last bzip2 stream is refused, although Nix ignores it. ZIP archives are refused here: Nix accepts them as inputs but turns their symlinks into regular files, unlike `fetchzip`. As in current Nix, a lone top-level directory is stripped (otherwise the archive root is kept) and the tree is serialized as a NAR, with sorted entries, only the executable bit and symlinks kept as links. The NAR's SHA-256 must match the node's `narHash` before anything is returned. Absolute paths, `..`, device files, FIFOs and hard links to anything but an earlier regular file in the same archive are rejected. Xz dictionaries are limited to 96 MiB of decoder memory, zstd windows to 64 MiB and each GNU long-name or PAX record to 64 KiB. File contents, names and link targets are charged to the NAR budget as they are read.

On Linux and macOS, `SourceCache::spool` can name a private directory for temporary files, and `FlakeLocker::with_spool` does the same for locking. An archive is unpacked while it downloads: up to 64 MiB wait in memory to be unpacked, and then the download waits. The contents of an archive over 8 MiB and a NAR over about 8 MiB go to that directory and not into memory, and the cache gets the NAR as a file through `SourceCache::store_file`. Override that method too: its default reads the whole file into memory and passes it to `store`, and refuses an input over `LargeSource::MAX_NAR`, which is then left out as on a full disk. The files have no name, so nobody can replace them and the system frees them if the process is killed. The NAR's hash is computed from the file that is read later, and each block that is read later is checked against that pass. Unpacking needs free disk space for about twice the unpacked size, and also for a download over 64 MiB if the system allows no second thread. In the worst case, a project needs up to 12 GiB of temporary disk space, if the cache copies the files, besides the inputs that stay in it. `Spool::keep_free` sets a space to leave free on the disk: unpacking then stops before that, as if the disk were full. This is a best effort: other programs can use up that space in between, and nothing is kept free if the free space cannot be read. A full disk is a `BuildError::Io` that names the directory, and the space is freed. If it is already clear by then that an input has more than 1 GiB unpacked, `fetch_available` counts it as one that cannot be had. That is after 1 GiB was unpacked, or if the download has more than 1.25 GiB. Otherwise the fetch stops. Without a spool directory, the NAR stays in memory, and contents over 8 MiB go to the system's directory for temporary files.

Labels with identical pins share one download, and `archives()` still returns one entry per non-root label. Each archive may hold `LargeSource::MAX_NAR` of NAR bytes (1 GiB on 64-bit targets, 512 MiB on 32-bit) and 1,000,000 entries, which fits nixpkgs. With `SourceCache::spool` and `SourceCache::open_file`, a downloaded archive may hold `LargeSource::MAX_FILE_NAR` (3 GiB on 64-bit Linux and macOS), because it stays in a file. If the cache has no `open_file`, it is downloaded again each time. `FlakeLocker::with_spool` allows the same for locking. Evaluating such an input, and building with it as a source under any name, does not load it either; only `nar()` and `archives()` do. A copy of a part of it, or one that a filter made, is in memory and may have 1 GiB, and evaluation fails with an error that names this limit. Git, local and substituted inputs keep the 1 GiB, and so do `prefetch_flake` and `fetch_flake`. An input over 1 GiB is counted after all others: with `fetch_available`, it is left out if it does not fit beside them, and takes from them no more than a refused input does. Across all labels the limits are 4 GiB (1 GiB on 32-bit) and 2,000,000 entries. With `SourceCache::spool` or `FlakeLocker::with_spool` it is 6 GiB on 64-bit, of which at most 4 GiB in memory. Each transfer is bounded by its NAR limit plus a quarter and 1 MiB for archive overhead. `FlakeSources::verify` still accepts only 64 MiB in total, so pass nixpkgs-sized inputs to `FetchedSources::closure` instead. Any transport, unpacking or hash failure stops the whole set. Set timeouts, send no credentials and restrict redirects in the transport.

#### Inputs that cannot be had

Nix fetches an input when evaluation first reads it, so a lock can hold inputs that no longer exist or that jdix does not support and still evaluate. `FetchedSources::fetch_available` and `LocalFlake::fetch_available` allow for that. They try every input as `fetch_with` does, but leave out those they cannot have and report each label with its reason in `unavailable()`:

- a locked type, URL or attribute that is not supported, by the fetch or by evaluation
- a failed transfer, or a Git server that refuses the request
- a source over the size or entry limits, whether downloaded, read from the cache or read from a local Git repository. A cached source within the size limit must match its `narHash` even when it has too many entries
- a nixpkgs store path that the source cache lacks. Call `substitute_available` before `fetch_available`: it fills the cache as `substitute_paths` does, but returns the reason for each path that the binary cache lacks, that fails to download or whose signed size or contents are over a limit. Pass those reasons to `explain` to see them in `unavailable()`. A bad signature, a narinfo over its own size limit, wrong contents and a conflict with a `git` node are still errors
- a node that locks a `rev` but no `narHash`. Nothing could verify its source, so it is never requested, never read from the cache, and cannot be supplied.

A local path in the lock of a downloaded flake is not one of these: call `LocalFlake::refuse_local_inputs()` before `substitute_available` and `fetch_available`, which cannot tell that the flake was downloaded. See [Local inputs of downloaded flakes](#local-inputs-of-downloaded-flakes).

Evaluation goes on without these inputs. If it needs one, it fails with an error that names the input and gives the reason, and `builtins.tryEval` does not catch that error. Everything else still stops the whole set: bytes that do not match their `narHash`, a malformed archive, a malformed lock or a failing cache. A response that is no known archive, or that is over a limit, is set aside before its hash is computed. None of its bytes are used or stored.

`warnings()` returns a warning for each input that got such a response, by label. It has none for the other reasons, such as a failed download. A warning says that the input was not needed, so print it only once an evaluation has succeeded: one that needs the input fails, and its error gives the reason. The text has no credentials or control characters and is limited in length. The `jdix` command prints these warnings on stderr, once per input.

The lock's `narHash` stays in force for an input without a source. If evaluated code requests the same GitHub archive or Git commit with `fetchTree`, `fetchGit` or `getFlake`, the result must have that hash, and a request that gives another one is refused.

The declarations in every available `flake.nix` are compared with the lock as usual. An unavailable flake's `flake.nix` cannot be read, so the inputs locked below it are unavailable too, even when they were fetched or something else follows them. So is a relative `path` input inside it, and every input below that one. Nix still evaluates an input below a flake it cannot fetch if another flake follows it. Their archives are not indexed, and evaluation cannot read them by store path either. An unavailable input is tried again on each call. An unavailable input still counts toward the size and entry limits that all inputs share: one that is over a limit spends all that it was allowed, and any other one spends the bytes received before it failed, or what they unpacked to if that is more. An input that was fetched counts by the size of its unpacked tree, not by its transfer, so these limits do not cap all traffic. Once a shared limit is used up, the other inputs are unavailable too and their hosts are not contacted. Cached inputs are read before the first download, so failed downloads never take their room.

An entry of the `SourceCache` that does not have the pinned contents is never used and counts as a miss: the input is fetched after all others, under the same limits and checks as any download, and `store` replaces the entry only after that. `SourceCache::damaged` is called first, with a line for the user, and `SourceCache::entry_path` lets messages name the file. An entry over a size limit is not read to the end, and it may be intact, so it is an input that cannot be had and not a damaged entry. If the input cannot be fetched, the fetch fails with both reasons, also with `fetch_available`: a damaged entry is not just an input that cannot be had. An input that is locked as a store path comes only from a binary cache. For one, the fetch fails and `DamagedEntry::substituted` is set. Let the cache report a miss for that hash, then call `substitute_paths` or `substitute_available` and fetch again. `LockedFetches` does the same for what evaluation fetches. The declaration check fetches nothing and only names the entry.

On Linux and macOS a `SourceCache` may implement `open_file` to return an entry as a file. A directory input is then read once to check its `narHash`, index it and take a SHA-256 digest of every 16 KiB block. The index, link targets and block digests stay in memory, and so does each file body once evaluation has read it. Bodies are read on demand and each block is checked against its digest, so a body first read after its entry changed fails instead of returning other bytes. A body already read keeps serving the bytes it was checked against and is not read again. A plan that uses a whole input as a source unpacks it into the store from the file too, with the same check of each block, and never loads it. Keep entries unchanged until the `FetchedSources` is dropped. At most 64 files stay open, and no more than a quarter of the soft `RLIMIT_NOFILE`: further inputs are read into memory and their files closed. A failing `open_file` falls back to `open`. If a cache open or store still runs out of descriptors, a retained input is read into memory, checked again and its file closed, and the operation is retried. An entry streamed this way is read from its start, whatever the file's cursor. Without `open_file`, every input is read into memory.

A FlakeHub release input such as `https://flakehub.com/f/ORG/PROJECT/0.1.*` must have the same organization, project and version range in `flake.nix` and in the lock. As in Nix, `*`, `+`, `=` and `~` in the range equal their percent-encoded forms.

For official nixexprs archives, `jdix_nix_build::nixos_release_path(url)` returns the validated key relative to `https://releases.nixos.org/`. For example, a `nixos-25.05` channel declaration can lock a `nixos/25.05/nixos-25.05.BUILD.REVISION/nixexprs.tar.xz` archive. A `nixos-25.05-small` declaration locks the same archive name under `nixos/25.05-small/`. A `nixpkgs-25.05-darwin` declaration locks `nixpkgs/25.05-darwin/nixpkgs-darwin-25.05preBUILD.REVISION/nixexprs.tar.xz`. Only use the locked release URL and disable redirects. The recognizer checks the URL shape. The evaluator checks the channel, the archive name and the twelve-digit revision prefix against the authenticated lock. A locked URL can end in `?lastModified=TIME&rev=FULL_REV`, which some Nix versions write, only if both equal the lock's own `lastModified` and `rev`. `nixos_release_path` returns `None` for such a URL. To find the key of any accepted release before fetching it, call `jdix_nix_eval::locked_inputs::resolve(lock)` and read the node's `source`: if its `forge` is `Forge::NixosReleases`, `repo` is the key without the query. Still fetch the URL as the lock records it. The archive's `narHash` is checked as usual.

A `github:` input can also name a dated snapshot such as `2026-09-23`, a branch or tag with slashes such as `user/topic`, or a qualified `refs/tags/NAME`, `refs/heads/NAME` or `refs/pull/NUMBER/head`, in either the `/REF` or the `?ref=REF` form. The declaration must match the lock's `original.ref` exactly: `refs/tags/v1` does not match `v1`. A ref can also spell a full revision, as in `?ref=FULL_REV`, only if it equals the locked revision, with or without a `dir` in either order. It can abbreviate a commit to its first 7 or more digits, only if the locked revision starts with them, so a branch with such a name is refused when it points elsewhere. An input whose URL a parent flake overrides can use the same forms. As in Nix, that differs from `/FULL_REV` and `?rev=FULL_REV`, which lock an `original.rev`. The locked full revision and `narHash` alone decide what is fetched, and no branch or tag is resolved.

The `dir` of an input can start or end with slashes, repeat them or contain `.` components, as in `github:OWNER/REPO?dir=/flakes/tool`. It is always read below the source. `flake.nix` and the original record must spell it in the same way. A locked record that spells it in another way counts as [another source](#inputs-locked-to-another-source). The input's `outPath` keeps that spelling, as in Nix 2.36, except where Nix normalizes it: for an input whose own `flake.nix` has a `follows` that nothing replaces, if the same holds for every flake between it and the root, and for an input replaced by `--override-input`. Below such a replaced input, Nix's spelling depends on which lock file an entry came from, so evaluation refuses an input there whose directory is not in its normal form, and a replaced source-only input that has a directory. A `..` component is always refused, although Nix allows one that stays inside the source.

`FlakeSources::verify` currently accepts `github` nodes on the default host, `gitlab` nodes on any host, pinned official stable and unstable nixexprs release archives and pinned `git+https://github.com/OWNER/REPO[.git]` inputs. Git declarations can include a single matching `?shallow=1`, `?rev=FULL_REV` or simple `?ref=NAME`. A Git input can also select a flake below the repository root with `?dir=SUBDIR`, which must equal the `dir` of both the original and the locked record. Older Nix releases repeat the directory in the recorded URL (`"dir": "sub"` with `"url": "https://example.org/r?dir=sub"`). As in Nix 2.36, that option is not part of the request to the server. A recorded URL that names another directory, names one without a `dir` attribute or has any other query is refused. `FlakeLocker` keeps such an entry, with its pin and its spelling, until the input is updated or its declaration changes. Evaluation compares the options of a declared Git URL with the lock as written, so `FlakeLocker` refuses an input declared with a percent-encoded option (`?dir=a%2Fb`), an empty option, `shallow` spelled other than `shallow=1`, or a `narHash`, even if the lock already has a matching entry. A reference given to `override_input` can be percent-encoded. The evaluator keeps Git trees distinct from forge archives. The path input described above and four additional tarball forms can be evaluated: the two that follow, and the immutable links and static archives described below. A literal `https://github.com/OWNER/REPO/archive/FULL_REV.tar.gz` input must have the same URL in its original and locked fields. An input can also be declared by a registry name that equals the channel of its locked release archive: `nixpkgs-unstable`, `nixos-unstable` or `nixos-unstable-small`, without a ref. Those names come from a user's own registry, so any other name, or another channel's archive, is refused. A bare indirect `nixpkgs` input can pin a `DeterminateSystems/nixpkgs-weekly` archive at `api.flakehub.com` whose version, revision and revision count agree with the lock. The caller still authenticates the lock and decides which hosts its transport permits.

A locked input's `flake.nix` can have top-level attributes that flakes no longer allow, such as `edition = 201909`. Like Nix with a complete lock, jdix ignores them: they are not attributes of the input, and they are evaluated only if the file is a `rec` set whose outputs refer to them. The root flake cannot have them.

Legacy Haskell flakes can use a quoted input such as `"ghc-8.6.5-iohk"` with a literal `release/8.6.5-iohk` branch. A bare indirect `hydra` must lock to `NixOS/hydra`, and a bare indirect `flake-parts` to `hercules-ci/flake-parts`. An indirect `nixpkgs/FULL_REV` must lock that exact revision of `NixOS/nixpkgs`. The other supported names, `flake-parts`, `flake-utils`, `hydra` and `systems`, can have a ref or a full revision in the same way, but not both. None of these consults a registry. An indirect input can also be written with its scheme, as in `flake:nixpkgs`, or as literal `type = "indirect"`, `id`, `ref` and `rev` attributes equal to the original.

A `github:`, `gitlab:` or `sourcehut:` URL can combine one `dir` option with one `ref` or `rev` option, in either order, as in `github:OWNER/REPO?dir=SUB&ref=REF`. The lock's original must have the same directory and the same ref or revision. Repeated options, and a ref or revision in both the path and the query, are refused. As in Nix, extra slashes in the path are ignored, so `github:/OWNER/REPO`, `github:OWNER//REPO` and `github:OWNER/REPO/` match a lock entry for `github:OWNER/REPO`, and `jdix lock` writes that entry for them. Exactly two slashes after the scheme are different: they come before a host, so `github://OWNER/REPO` is refused. The same holds for the URL of a replaced input.

A GitLab input on another host needs the same host in `flake.nix` and in the original source, for example `gitlab:OWNER/REPO?host=gitlab.example.org`. The option can be combined with one `dir` and one `ref` or `rev`. As in Nix, naming `gitlab.com` differs from omitting the host. An input whose URL a parent flake overrides can use the same forms.

An `https:` tarball input can name a movable archive, such as a branch archive on a Forgejo or Gitea server, when the lock records another URL for it. That is the immutable link of Nix's [Lockable HTTP Tarball Protocol](https://nix.dev/manual/nix/2.34/protocols/tarball-fetcher.html). The server chooses the link, so it can have any HTTPS host and path. The declaration must still equal the lock's `original`, whose `narHash`, `rev`, `revCount`, `lastModified` and `dir`, if it has them, must equal those of the locked record. The locked record needs a `narHash`, which alone pins the contents and is checked as usual. `lastModified`, `rev` and `revCount` are optional: `rev` and `revCount` are the server's claims, and Nix passes them to the flake without checking them against the archive. Nix writes the link without its query, but some locks in use keep it, as in `?rev=FULL_REV`. The query can only repeat the attributes of the same record. Nix 2.36 evaluates such a lock if its store already has the tree, but if it has to download the archive and the server sends the link again, it reports a mismatch in `url`. jdix does not compare the server's link with a lock that it evaluates, so it accepts the lock in both cases, with the same verified contents. Both URLs must be plain: no credentials, port, fragment or `..`, and no query in the original. The only encoded characters a path can have are the ones in a Base64 hash, spelled `%2B`, `%2F` and `%3D` as Nix writes them, and an encoded `/` is checked like a plain one. An all-zero revision is refused, although Nix can accept it. `github.com`, `nixos.org`, `channels.nixos.org`, `releases.nixos.org` and FlakeHub keep their own stricter rules above, on either side.

`FlakeLocker`, and with it `jdix lock`, `jdix update` and `jdix prefetch`, records the link of a tarball's server as Nix 2.36.1 does. The NixOS channels send one, so `https://channels.nixos.org/nixos-26.11/nixexprs.tar.xz` is locked to its release at `releases.nixos.org`, and so do Forgejo, Gitea and FlakeHub. The header must have the published form `Link: <URL>; rel="immutable"`. The last one counts if the request was redirected. `rev`, `revCount`, `lastModified` and `narHash` in the link's query become attributes of the entry and are left out of its URL. A `narHash` that differs from the archive's stops the update, where Nix 2.36.1 ignores it. So does a `rev` that differs from one that the flake declares, as in Nix. If the flake declares another `revCount` or `lastModified`, Nix records the link's, but evaluation could not use such an entry. A link is recorded only if jdix can evaluate the resulting entry, by the rules above. Otherwise `LockOutcome::warnings` names it and the entry has the declared URL. The transport passes the headers on: when a request has `link`, store the `Link` headers there, one per line, from every redirect as well as from the answer, since a channel sends its link with a redirect. After `jdix_http::Http::send_retrying_with_links`, `Body::link` has them. If a transport leaves `link` empty, the lock has the declared URL, and evaluation refuses that for a NixOS channel or FlakeHub.

If the server sends no such link, Nix locks the declared URL itself, and jdix evaluates that lock too, for example `https://github.com/OWNER/REPO/archive/v1.0.0.tar.gz`. `FlakeLocker` writes this form too. The declared, original and locked URLs must be equal and plain, as above, and a `github.com` path cannot have encoded characters. The record needs a `narHash`, which alone pins the contents: if the archive changes on the server, evaluation stops with a hash mismatch until the input is updated. On `github.com` such a record cannot have a `rev` or `revCount`, because GitHub does not name them, and an archive of a full commit keeps its own rule. FlakeHub and the NixOS release and channel hosts keep theirs as well. If the server does send a different link when Nix downloads the archive, Nix 2.36 reports a mismatch in `url`, but jdix accepts the lock with the same verified contents.

Other fetched tarballs, other Git hosts and GitHub or SourceHut nodes on a custom host are verified against their `narHash`, but they cannot yet be bound to a `FlakeSources` or evaluated by `closure`.

As in Nix, the owner and repository of a `github` node's original and locked fields can differ in ASCII case, because GitHub ignores it. `flake.nix` must still spell them exactly like the original.

A `gitlab:` input can name a branch or tag as `gitlab:OWNER/REPO/REF` or `gitlab:OWNER/REPO?ref=REF`. It must match the lock's `original.ref` exactly. A ref can also abbreviate a commit to its first 8 or more digits, only if the locked revision starts with them. The locked full revision and `narHash` select the source. An input whose URL a parent flake overrides can use the same forms, including `?rev=FULL_REV`. A URL with a ref or revision in both its path and its query is refused.

A `github:`, `gitlab:` or `sourcehut:` URL can also name the forge's own host, as in `sourcehut://git.sr.ht/~OWNER/REPO`. Nix ignores a host in that position, whatever it is, and locks the same source as without it. jdix and `jdix lock` accept only `github.com`, `gitlab.com` and `git.sr.ht`, so a URL that seems to name another server is refused.

#### Git inputs

A `git` node needs more than a GET, so `FetchedSources::fetch_with` takes a transport that receives a `Request`: a URL, extra headers, and a body for a POST. Archive downloads go through the same transport as plain GETs.

```rust
use jdix_nix_build::{FetchedSources, Request};

let fetched = FetchedSources::fetch_with(lock, lock_sha256, &cache, |request: &Request<'_>| {
    match request.body {
        None => http_get(request.url, request.headers),
        Some(body) => http_post(request.url, request.headers, body),
    }
})?;
let info = fetched.git_source_info("my-input"); // rev, lastModified, revCount
```

The transport sends the requests of Git's smart HTTP protocol version 2: a GET of `<url>/info/refs?service=git-upload-pack` and POSTs to `<url>/git-upload-pack`. Send each request's headers and body unchanged, decode any `Content-Encoding`, and fail on a non-success status. A server may redirect the GET to another path, as GitLab does from `/group/name` to `/group/name.git`. When the transport follows redirects and stores the URL that answered in the request's `final_url`, the POSTs go to that repository, as `git` sends them. That holds only for an HTTPS URL on the same host and port that still ends in `/info/refs?service=git-upload-pack` and has no credentials. After any other redirect the POSTs go to the locked URL. The checks on the commit and the `narHash` are the same either way. These requests use no `git` binary, SSH or local repository. A `git` node with an absolute `file://` URL is not sent to the transport: unless it is cached, its commit is read from the local repository at that path and checked against `narHash` in the same way. This works on Linux and macOS, and not with `submodules = true`: both other cases fail with `BuildError::Unsupported`. `ssh://`, `http://`, scp-style and credential-bearing URLs fail with `BuildError::Unsupported` before any request.

The locked `rev` must be a full 40-hex commit. The fetcher asks for exactly that commit (`want <rev>`), which protocol version 2 servers allow. When the server supports shallow fetches it asks for that one commit only (`deepen 1`), whatever the lock's `shallow` says. A shallow fetch gives the same tree, and the tree is all the `narHash` covers. The pack is checked against its SHA-1 trailer and decoded in memory, including offset and reference deltas. Thin packs are never requested. The commit's tree is then serialized as Nix 2.36's git fetcher does: no `.git` directory, entries sorted by name bytes, file modes read as libgit2 normalizes them (any execute bit gives an executable file), symlinks kept as links, and submodule entries as empty directories. With `submodules = true`, each submodule entry instead holds the tree of the commit it names, fetched the same way from the URL in `.gitmodules` and expanded recursively. An entry that the `.gitmodules` file at the root of its repository does not list stays an empty directory, as in Nix. One that it lists without a URL fails. Relative URLs resolve against the parent repository. Every submodule URL must use HTTPS without credentials, and all fetches share one budget for bytes transferred, capability advertisements included, and for pack entries and inflated bytes, repeated objects included. `builtins.fetchGit` of a full `rev` accepts `submodules = true` too, through `LockedFetches`. As with other types, `dir` only selects an entrypoint and the `narHash` covers the whole repository. The NAR's SHA-256 must match `narHash` before anything is returned.

A locked `lastModified` must equal the commit's committer time. A locked `revCount` (only non-shallow locks have one) is checked against the number of commits reachable from `rev`. For that, a second request fetches the history, commits only (`filter tree:0`) when the server supports filters. If the server refuses the filter, or does not offer it, the request is repeated without one and gets the whole history. Without shallow support the tree fetch already holds the whole history, and no second request is made. The history fetch may transfer 128 MiB and 2,000,000 objects. `git_source_info` returns the lock's `rev`, `shallow`, `lastModified` and `revCount`. They have been checked against the commit on a download, and are taken from the lock on a cache hit, as Nix does for a store path it already has. For a label with its own `lastModified` or `revCount`, a hit counts only if the cache held that NAR hash when it was checked before the fetch's first request. A hash first stored after that, such as another label's download, never counts. Presence is tracked by hash, not by entry: the cache is trusted like a store, and a writer that can publish a matching NAR could always do so before the fetch.

These are rejected:

- `lfs = true` and `exportIgnore = true`, with `BuildError::Unsupported`.
- Commit signature checks (`verifyCommit`, `keytype`, `publicKey`, `publicKeys`), with `BuildError::Unsupported`. They cannot be checked here.
- `shallow = true` together with a locked `revCount`, as invalid. Nix rejects that lock too.
- Servers that speak only protocol version 0 or 1, and SHA-256 repositories, with `BuildError::Unsupported`.

`ref` and `allRefs` are kept in the lock but do not affect the fetch. Each tree fetch may transfer the NAR budget plus a quarter and 1 MiB, inflate twice the NAR budget plus 16 MiB, and hold one object per tree entry plus the commit. A server without shallow support sends the whole history in that budget, which only fits small repositories.

An ignored test downloads two small inputs from github.com with `curl` and checks them against the `narHash` values of a real lock. Another fetches two `git` inputs from github.com over smart HTTP, a shallow one and one with a `revCount`, and checks them against their entries in real locks:

```sh
cargo test --locked -p jdix-nix-build --test fetch -- --ignored
```

### Inputs locked to another source

A `flake.lock` that Nix or `FlakeLocker` wrote with an override can have an input whose `original` is what `flake.nix` declares, while `locked` names another repository, host, directory, revision or kind of source. Nix 2.36.1 evaluates what is locked and says nothing. Here, evaluation refuses such an input with an error that names both sources, until you accept it:

```rust
let replaced = flake.accept_replaced_inputs();
for line in jdix_nix_build::replaced_input_warnings(&reference, &replaced) {
    eprintln!("warning: {line}");
}
```

Nothing else tells the user where such an input comes from, so **show the list on each use of the flake**: before you evaluate it, and also when you use a saved evaluation. The list comes from the lock alone, so the code of the flake cannot change it, and an evaluation that fails later does not hide it. `replaced_inputs(lock)` gives the same list without a `LocalFlake` and accepts nothing. `replaced_input_warnings` gives one line for each input, and their number in a last line if there are several. The lines have no credentials or control characters. Long paths are shortened, but never a host:

```text
input 'dep/lib' of 'path:/work' is locked to 'github:other/lib/<rev>', but declared as 'github:owner/lib'
```

The declaration must still match `original`, and the locked entry needs a full revision and a `narHash` as always. A `narHash` in the declaration must match the locked one. An input that you name in `set_lock_override` needs no such call and is not in the list, because the user has just chosen its source.

The lock does not show every replacement. Not listed are another branch or commit of the same repository if the declaration has no revision, and an `https://` archive replaced by another one, because a server can also redirect the declared URL. These are refused, although Nix accepts some of them: a locked `file` with another original, a store path with an original other than `nixpkgs`, a replaced input with a relative path, and any such entry in the lock of a flake that `builtins.getFlake` loads, where no warning could be shown.

### Check declarations before evaluation

Call `sources.check_declarations(&root, root_sha256)?` to authenticate the separate root bundle and check every flake's declarations against the original lock edges, including unused children and exact follows paths. Like Nix, it ignores empty components in a follows path, so `"/"` names the declaring flake just as `""` does. An input with `follows` can also set `flake` to `true` or `false`, which has no effect, as in Nix. When a parent flake's `follows` replaces an input, the lock has no record of the source the child declared. That declaration is checked for syntax only and never fetched. It can be a supported URL, any `https://` URL without credentials or a port (also as `file+https://` or `tarball+https://`), the null device `file:///dev/null`, literal attributes with `type` set to `github`, `gitlab`, `sourcehut`, `indirect`, `git`, `file` or `tarball`, or no source at all. Obtain `root_sha256` independently using `LockedFlakeBundle::digest` on trusted sources. This step parses the entrypoints without evaluating outputs or resolving imports. As in Nix, an override such as `inputs.dep.inputs.utils.follows = "flake-utils"` has no effect when `dep` has no `utils` input. It is ignored only if it follows another input of the same flake and `dep` itself does not declare `utils`. The followed input can be a `follows` too. A `true` or `false` `flake` in it has no effect either. An override of an input named `self` is refused, as in Nix, unless the flake's parent replaces `dep`.

If a parent replaces a child's input with `follows`, only the spelling of the URL in the child is checked. That URL can be a registry name: `ID`, `ID/REF`, `ID/FULL_REV` or `ID/REF/FULL_REV`, such as `nixpkgs/some-branch`, optionally after `flake:`. The name is never looked up. Nix reads a misspelled name such as `nixpkgs//some-branch` as a relative path and accepts it here, but this check refuses it. It also refuses a query, a fragment, a percent-escape or an authority in a registry name. An input that is not replaced must still match its lock entry.

The root and all selected directories together must fit 128 files and 1 MiB of UTF-8 text. Paths use the evaluator's relative path syntax and a 512-byte limit. Checks reject symlinks in the selected trees. Unlike Nix, a selected `dir` bounds the entire input view, even if a parent file has the same archive pin. The executable `BuildPlan` constructors for locked flakes still require self-contained sources.

For a local snapshot on Linux or macOS, use `flake.check_cached_declarations(&cache)?` for an offline check of the entrypoints alone. Authenticate the snapshot first and provide a trusted read-only `SourceCache`. The check streams and verifies each locked directory NAR, retaining just the requested regular `flake.nix` and dropping the index before opening the next input. Identical selections share a read. Each label counts against the full fetch budgets and each manifest counts against the 128-file and 1 MiB text budgets, even with `ClosureProfile::Nixpkgs`. Raw file inputs retain their existing 64 MiB verification path. Missing cache entries and linked input manifests fail the check. This file-map check requires an independent pin for each input and rejects [relative inputs](#relative-path-inputs), expanded Git snapshots and requests for submodules or Git LFS files.

This checks input declarations without evaluating outputs, validating imports, or certifying every file as a bundle member. Fetch and verify again for evaluation. Skip this separate pass when already planning the full closure.

As in Nix, a child's own URL or `follows` path for an input that its parent replaces is never resolved: only its syntax is checked, while the parent's replacement must match the lock edge. Empty components in such a `follows` path, as in `"a//b"` or `"nixpkgs/"`, are ignored.

### Evaluate a package's derivation closure

```rust
let closure = fetched.closure(&root_nar, root_nar_hash, "x86_64-linux", "default")?;
let json = closure.to_json(); // the whole closure, in Nix's v4 format
```

`closure` evaluates `packages.<system>.<name>` of the root flake, falling back to `legacyPackages.<system>.<name>` like `nix build`. `root_nar` is the root flake directory as an uncompressed NAR and `root_nar_hash` an independently trusted SHA-256 SRI of it. The root's `flake.lock` must equal the fetched lock; only a lock without inputs may be absent, so check this before fetching. As in Nix, an input's `dir` only selects its entrypoint: evaluated code can read any file of a verified archive through its `outPath`, though never the host or an archive outside the lock. The evaluator reads each input from its verified NAR (up to 256 MiB, enough for nixpkgs, and at most 8 MiB of symlink targets across the whole archive, which `fetch` doesn't check) and calls each flake the way Nix does, with `self`, `inputs`, `follows` edges and source metadata from the lock (`outPath`, `narHash`, `rev`, `shortRev`, `lastModified`, `lastModifiedDate`). Both `nixpkgs.legacyPackages.${system}` and `import nixpkgs { inherit system; }` work.

The result lists every derivation in the closure with its `.drv` path, output paths and version 4 JSON, plus every source store path. It matches `nix derivation show --recursive` from Nix 2.36. It is not a build graph as is: `BuildGraph::from_json` takes only the derivations to realize locally, with every other output bound as an external input. Fixed-output derivations of the [supported fetchers](#fixed-output-derivations) can stay in the graph, and `execute_trusted_with_fetcher` realizes them. Bind any other fixed output from a binary cache. `ClosurePlan` substitutes cached outputs this way. Unsupported built-ins and features fail closed. Errors name the file, line and column of the binding being evaluated. `builtins.trace` and `builtins.warn` evaluate their message as Nix does, but the library prints nothing, so the message Nix would write to stderr is dropped. The closure is an untrusted description: it grants no permission to run its builders. Evaluation makes no network requests and runs no builders.

An input locked with `flake = false` supplies files without evaluating its `flake.nix`. As in Nix, the lock decides this: changing only the `flake` flag in `flake.nix` leaves the locked input as it was. The exception is a plain URL whose path names no archive: there the declared flag chooses between a tarball and a single file, so the lock must have the matching type. For example, `builtins.readFile "${inputs.data}/version"` reads the exact text and `import (inputs.data + "/module.nix")` evaluates a module inside that verified tree. Only strings derived from the evaluator's own `outPath` grant access; a matching plain string does not.

For a trusted snapshot with pinned nixpkgs inputs, use `let flake = flake.with_closure_profile(jdix_nix_build::ClosureProfile::Nixpkgs);` before resolution to allow larger evaluations. The choice applies to this snapshot, including each retry after a Git input is supplied. Each attempt gets a fresh work budget and can use over 4 GiB of memory. Evaluation continues in the same attempt after a generated input is built, so it keeps that memory during the build, and the dependency graphs of all generated inputs count towards one budget. Bound concurrency and total time separately. The default remains `ClosureProfile::Standard`. The choice grants no source or build permissions.

### Relative path inputs

An input can be a flake, directory or file inside the source tree of the flake that declares it:

```nix
inputs.tools.url = "path:./tools"; # or "./tools", or the path literal ./tools
inputs.data = { url = "path:../data"; flake = false; };
```

As in Nix, the lock node has no hash. Its original and locked records must both contain exactly `type = "path"` and the declared `path`, and its `parent` must be the input path of the declaring flake, with `[]` for the root. A string must match the lock byte for byte, except that Nix locks a run of slashes in `url` as one slash. A path literal is locked in normal form without a leading `./`. Paths are relative to the directory of the declaring flake and can use ASCII letters, digits and `+-._/`, up to 512 bytes.

The evaluator resolves the path only inside the already verified NAR of the declaring flake, whether that is the root or a pinned input. It never opens a host path. Absolute paths and paths leaving the tree fail, as does a flake directory reached through a symlink. The input has no separate pin, download or cache entry. It shares the NAR hash, store path and source metadata of the containing tree, and its `outPath` keeps the literal spelling below that store path. As in Nix, that includes a component that a later `..` drops, even if it is a link or does not exist, so a builder may not be able to open such a path. `FlakeSources::verify` and the APIs taking independent file maps reject these inputs. So does an `--override-input` that names one. `FetchedSources` still fetches the other inputs of such a lock, for verified evaluation. Check `Graph::has_relative_inputs` first if you only want `FlakeSources`.

An input whose URL a parent flake overrides can use the same forms. Its path is only checked for syntax: it is never read and need not exist. A path literal that leaves the source tree of its file, such as `../../sub`, is still refused: jdix never accepts a literal outside that tree. The string `"path:../../sub"` is accepted.

### Local inputs of downloaded flakes

`FlakeLocker` resolves an absolute `path:` or `git+file:` input only if the user names it: in the root flake, in a flake that this one names by a local path, or with `override_input`. An input with a local path that a downloaded flake or its `flake.lock` names is refused before the path is opened, although Nix 2.36.0 accepts it. An entry that the lock of the user's own root already has is kept until that input, or an input above it, is updated: updating `mid` resolves `mid/x` again, and can refuse it.

As in Nix 2.36.1, `override_input` replaces only what an entry has as `locked`. Its `original` stays what the flake that has the input declares, so a lock without the override keeps the replaced source until the input, or a flake above it, is updated. Only an input with `follows` gets the override as its `original`, unless the flake that declares the input is read in the same call. The next lock without the override restores that `follows`, and a relative path. A lock from an earlier release, with the override in `original`, goes back to the declaration.

Call `downloaded_root()` if the root flake itself was downloaded, for example with `fetch_flake`: `FlakeLocker` only gets its text and cannot tell. Its lock then cannot have a local path either, not even in a complete and pinned entry, unless `override_input` replaces that input. Without a locker, call `LocalFlake::refuse_local_inputs()` before you fetch the inputs of a downloaded flake. If you call neither, the root counts as the user's own, and a pinned `git+file:` entry of its lock is read. The one absolute path that a downloaded lock can have is nixpkgs as the exact `/nix/store/<hash>-source` path that its `narHash` gives, since nothing opens that path.

A flake at a relative path belongs to the flake that names it. If your root has one that names a local path for an input of a downloaded flake, updating that single input needs the root's source: use `resolve_with_source` with the root's `LocalFlake`. `resolve` refuses that update, and otherwise gives the same result.

### Bind a nested flake or a Git root with submodules

`inputs.self` can set `submodules` and `lfs`, each to a literal `true` or `false`. As in Nix 2.36, they apply only to a flake whose own source is a Git tree:

- A Git root with `submodules = true` needs the files of its submodules, bound as described below. Without them evaluation fails and names the option. `lfs = true` always fails.
- An archive (`github:`, a tarball) or a plain directory ignores both options, and its `self` has no `submodules` attribute. `fetch_flake` handles this. For a snapshot that you take yourself, call `with_archive_source()`, and never for a Git tree. The default treats every snapshot as a Git tree.
- For an input, the lock decides. A `git` input whose lock has `submodules = true` must ask for them in its URL or in its own flake. Without `submodules` in the lock, the input's options have no effect. Nor do the options of an input with a relative path, which is part of its parent's tree. `FlakeLocker` does not fetch submodules, so it refuses to lock a Git input whose flake sets either option to `true`.

`LocalFlake::snapshot_at(root, "benches/pg18_io", include)` captures the complete selected source tree. A direct root input named `nucleus` can declare `inputs.nucleus.url = "path:../.."`, a [relative input](#relative-path-inputs) that leads back to the top of the snapshot. Other spellings of that directory, such as `path:../../.` or `path:../../benches/..`, work the same way. The evaluator reads that tree's `flake.nix` and shares its Git metadata. No parent directory on the host is opened.

These functions keep the whole tree in memory. `LocalFlake::snapshot_spooled` takes the same tree and also a `Spool`, a private directory on a disk. A tree of more than 8 MiB then goes to a temporary file there that has no name. Taking the tree, planning and installing it read a limited amount at a time and check each 16 KiB block. A file that evaluation reads, or that you read through `source()`, is kept in memory. The tree is copied once, so later edits have no effect on either kind. The hashes are taken from memory while the file is written, and whatever is read from it has to match them. With one CPU, or if no thread can be started, the file is read once more for the hashes of its blocks. Otherwise, a long read in the order of the archive uses two more threads. If the file cannot be written, for example on a full disk, or if `ulimit -f` allows less than 1 GiB, the tree stays in memory and `kept_in_memory()` says why. `Spool::made_on_use` makes the directory only when a tree needs it. `try_nar()` still loads all of it, so prefer `source()`. The size limit is the same for both.

Call `snapshot.requests_submodules()?` on the initial selection before deciding whether to collect submodules. It reads only the selected snapshot's `flake.nix` using the selected closure profile’s parser limits. Missing or literal false returns false. So does every snapshot after `with_archive_source()`, because an archive ignores the options. For a Git tree, malformed and unsupported self options, including `lfs = true`, fail. This query never evaluates outputs or authorizes fetching. Recheck the selected declaration after collecting the expanded tree.

For a clean Git snapshot with `inputs.self.submodules = true`, the host collector must authenticate the complete selection before calling `with_git_submodules(revision, last_modified, rev_count, expected_hash)` on the snapshot.

1. Authenticate the root commit and metadata. Check each gitlink recursively against its pinned commit and tracked contents, including executable bits and symlinks. Resolve repositories only under the host's own trust and transport policy.
2. Select the tracked root and submodule files with `snapshot` or `snapshot_at`, including their parents. Exclude untracked files and Git administration files at every level. A tracked `.gitmodules` belongs in the snapshot. The snapshot and its collector must refer to the same stable checkout.
3. Supply an independently authenticated SHA-256 SRI of the expanded NAR. Computing this value from an unchecked worktree would defeat the check. The ordinary archive size, entry, link and evaluation limits still apply.

This API checks the hash and binds the metadata. It never runs Git, interprets submodule URLs, fetches submodules or discovers tracked files. This mode accepts clean metadata only. Suppressed gitlinks, a mismatched hash or a conflicting literal submodule setting cause an error. It covers the root only. The submodules of a locked `git+https` input are fetched and verified with that input.

## Install a cached flake output on macOS or Linux

Use `ClosurePlan::substitute` with an unmodified closure evaluated from a trusted flake. It requests only the named package output and its signed runtime references. It never plans or runs a build.

```rust
use jdix_nix_build::{ClosurePlan, LocalFlake};
use jdix_store::Client;

let flake = LocalFlake::snapshot(&project, include_file)?;
let inputs = flake.fetch(fetch_source)?;
let closure = flake.closure(&inputs, "aarch64-darwin", "default")?;
let result = ClosurePlan::substitute(
    &closure, "bin", &Client::default(), &store, &prefix, &prefix,
    |key| cache_get(key),
)?;
if let Some(report) = result {
    assert_eq!(report.objects[0].source.store_path, closure.outputs()["bin"]);
}
```

Use a dedicated private verbatim store and a separate empty, short private prefix. Pass an unpublished staging directory before the prefix to stage relocation elsewhere. Publish only on success. The report distinguishes original NAR hashes from local tree digests. Only a definite miss for the root narinfo returns `None`. Missing references and verification failures return errors. A fixed output must also have no references and match its pinned hash, including a SHA-1 or MD5 one.

### Reuse a verified store offline

The extracted objects alone lack their signed reference lists. To install the same output later without a binary cache connection, keep a private receipt alongside the unmodified objects. Use `substitute_recorded` for the initial installation.

```rust
let client = Client::default();
if let Some((first, mut receipt)) = ClosurePlan::substitute_recorded(
    &closure, "bin", &client, &store, &prefix, &prefix, cache_get,
)? {
    // The same evaluated selection and store, with a fresh empty prefix.
    let second = receipt.replay(&closure, "bin", &client, &store, &next, &next)?;
    assert_eq!(first.objects[0].source, second.objects[0].source);
}
```

`SubstitutionReceipt` supports Serde for storage between runs. Keep raw narinfos private, bound the serialized input size and supply the trusted selection and signing key independently. Replay verifies the signatures and rehashes the original trees before relocating again. Missing or damaged data stops the install. A receipt does not keep objects alive for garbage collection or cache the flake inputs needed to repeat evaluation.

### Reuse a trusted local build on Linux or macOS

Use this for a selected package output with a local build or native fixed-output download. A derivation can produce several outputs. Replay verifies all of them, including unused siblings and local copies that a signed cache entry superseded. The signed entry keeps its cache origin. Authenticate the snapshot and evaluated closure independently. Use the substitution receipt above for a fully cached package.

```rust,ignore
let dirs = BuildDirs::new(&store, &builds);
let recorded = root.plan_recorded(&closure, "dev", &client, dirs, PlanOptions::new(), cache_get)?;
// Inspect recorded.plan().builds(), the recipes and all their inputs.
// Continue only after the caller explicitly authorizes this build.
let (report, receipt) = recorded.execute_trusted(&stage, &prefix)?;
let pin = receipt.publish(&receipt_path)?;
// Save pin independently in trusted host state, bound to this selection.

// In another process, recover pin from that trusted state.
let saved = LocalBuildReceipt::open(&receipt_path, pin)?;
let replayed = saved.replay(
    &root, (&closure, "dev"), &client, dirs, PlanOptions::new(), (&next_stage, &next_prefix),
)?;
```

Check `recorded.plan().fetches()` before execution. If a fixed output needs a native download, `execute_trusted` refuses the entire plan before any builder runs. To explicitly authorize the downloads, use `recorded.execute_trusted_with_downloads(upstream, &stage, &prefix)` instead. The caller supplies the HTTPS transport and enforces its URL, credential and redirect policy. Retain the downloaded outputs in the same private build directory. Offline replay checks each download against its original derivation pin and recorded NAR hash. The report preserves `Origin::Fetched`.

Keep the receipt in a private directory outside the project, store and build trees. Publication creates a new file atomically, refuses replacement and caps the complete receipt at 16 MiB. A local digest beside the receipt provides no independent authentication. Ignore unpinned files left by an interrupted publication. Hold the original store and build directories exclusively and keep the inputs and outputs immutable and protected from collection. Publication does not make these trees durable.

Replay verifies the receipt against the independent SHA-256 before parsing. It checks the selected snapshot, rebuilds the plan from signed metadata and recorded misses, then checks each recipe and original output in dependency order before relocation. The report keeps the original cache, download, local source and local build origins. A missing or changed dependency fails replay without downloading or running any builder. Replay plans again with the running planner, so replay a receipt with the mise-pkg version that recorded it. Another version can support a different set of fixed-output recipes and pick another producer for the same output, or lack a recipe the receipt needs. Versions that evaluated again after each generated input gave every attempt its own work budget. Now all generated inputs share one, so a receipt from such a version can exceed it. Replay then fails closed, and the receipt has to be recorded again. Only publish the staged prefix after success.

Local build receipts use **version 9**. Git-backed receipts bind the exact approved trees. Only distinct paths staged by uncached builders count toward the Git copy budget. They distinguish package, generated source and development shell targets, carry a `go_vendors` list of reviewed `(drv, toolchain)` pairs for any target, and include a `fetched` list, empty for builds without downloads. `LocalBuildReceipt::open` rejects other versions before decoding the target.

### Run a locally built app in Bubblewrap on Linux

Resolve and independently authorize the current app and its arguments. Use the output selected by `AppProgram::new`, which might be a sibling such as `bin`. Only a definite signed-cache miss and explicit approval of every builder and download can authorize local execution. Keep original objects immutable and protected from collection until the sandbox exits.

```rust,ignore
let app = AppProgram::new(&resolved)?;
let dirs = BuildDirs::new(&store, &builds);
let recorded = root.plan_recorded(
    &resolved.closure, app.output(), &client, dirs, PlanOptions::new(), cache_get,
)?;
// Inspect recorded.plan() and authorize its builders before execution.
let (package, receipt) = recorded.realize_trusted()?;
let program = package.sandboxed_app(&resolved)?;
let pin = receipt.publish(&receipt_path)?;
// Bind pin independently to this project, selection and approvals.
let status = program.status_trusted(&args)?;
```

For offline reuse, open the receipt with the trusted pin and call `receipt.restore_package(&root, &resolved.closure, app.output(), &client, dirs, options)?` before `sandboxed_app`. Reapply any required Go or shallow Git approvals through `PlanOptions`. An invalid receipt, missing runtime object or sandbox failure must stop the run. Never retry on the host.

The runtime mounts only the verified reference closure read-only at its original logical paths, including any required interpreter, shared libraries and sibling outputs. No relocation occurs. A supervisor can use `spawn_trusted` for both local programs and signed programs converted with `CachedProgram::into_program`. Keep the launching thread alive until the Bubblewrap monitor is reaped. Retain collection blockers if shutdown cannot be confirmed.

### Build with approved shallow Git inputs on Linux or macOS

When a flake needs Git trees, retain the result of `resolve_with_sources_trusted` through planning. A package build requires exactly the pins demanded by the selected expression. A Git pin grants read access to that tree. Review the builders and inputs separately before allowing execution.

```rust,ignore
let trees = resolution.sources()?;
let dirs = BuildDirs::new(&store, &builds);
let options = PlanOptions::new().with_shallow_git(&trees);
let recorded = root.plan_recorded(&resolution.resolved.closure, "out", &client, dirs, options, cache_get)?;
// Review recorded.plan() and authorize any required builders.
let (report, receipt) = recorded.execute_trusted(&stage, &prefix)?;
let pin = receipt.publish(&receipt_path)?;
```

Include `trees.selection_key()?` in the host lookup key so distinct Git approvals can coexist even when they produce the same output path. Keep the independent pin in private host state. To replay offline, resolve the selection again with the current approvals, cached packs and all network transport disabled. Pass the authenticated receipt to `receipt.replay` with `PlanOptions::new().with_shallow_git(&trees)` on the new resolution. A changed root, graph or demanded pin fails verification. Never fall back to an ordinary plan after a Git policy error.

A generated input can be needed before evaluation has requested all the Git trees. In the approved producer callback, pass `PlanOptions::new().with_shallow_git(&trees)` to `RecordedPlan::for_source` and `LocalBuildReceipt::replay_source` for the trees demanded so far. If `trees.is_empty()`, use `PlanOptions::new()`. The final package still requires the full set of demanded pins.

### Record a package with a pinned Go vendor input on Linux

An ordinary plan with `PlanOptions::with_public_go_proxy` or `ClosureOptions::with_public_go_proxy` vendors the modules of `buildGoModule` natively, on Linux and macOS, and needs neither Go nor a sandbox for that. A module without an approval is refused before any request that names it. `proxy.golang.org` redirects large modules to `storage.googleapis.com`, which then learns their names too. `PublicGoProxy::HOSTS` has both, and `Request::hosts` tells a transport to refuse a redirect to any other host. To decide once the modules are known, plan with `PublicGoProxy::undecided()` and run the plan with `RecordedPlan::realize_trusted_asking` or `realize_dev_shell_trusted_asking`. These first realize only the sources with the `go.sum` files, then pass a `GoProxyRequest` for each Go fetch to the host in one call. Only `true` approves the listed modules, for that run. With `realize_trusted_choosing` or `realize_dev_shell_trusted_choosing` the host returns a `PublicGoProxy` instead: a module that it lacks is never requested, and without one that `GoProxyRequest::required` has, nothing is. Neither a `PublicGoProxy` nor these callbacks look at the user's `GOPRIVATE`, `GONOPROXY` and `GOPROXY`: `GoSettings::from_env()` reads them, and `GoSettings::approve` makes such a list, without the private modules that the build doesn't seem to need. It fails if one is needed, or if another proxy comes first. `GoVendorPackage` runs the pinned Go instead, which only Linux can do, as it needs Bubblewrap.

For a direct `goModules` input from the same root-module snapshot (or a filtered subset retaining regular root `go.mod` and `go.sum` files verbatim), independently approve the exact vendor derivation, signed Go store path and every public module/version pair. The package and vendor recipes must use ordinary environment attributes. A project’s `go.sum` supplies checksums and cannot grant permission to share module names.

For a large list, a user can review the complete root `go.sum` once and save its SHA-256 outside the project. Call `root.reviewed_go_modules(expected_sha256)` with that independent digest to get the exact module and version pairs from the snapshot. Every name, including a module with only a `go.mod` checksum, must be safe to send to the public proxy. Never derive approval from the checkout at launch. Changing one byte requires a new review.

```rust,ignore
let policy = PublicGoProxy::new(approved_versions)?;
let package = GoVendorPackage::new(
    &root, (&closure, "out"), vendor_drv, go_store_path, &policy,
)?;
// Authorize offline Go execution before this step.
let recorded = package.plan_trusted(
    &client, (&store, &builds), Default::default(), cache_get, approved_module_get,
)?;
// Review all package builders and inputs before executing.
let (report, receipt) = recorded.execute_trusted(&stage, &prefix)?;
let pin = receipt.publish(&receipt_path)?;
// Persist the pin independently, bound to the selection and approvals.

// In a fresh process reconstruct package with the current approvals first.
let saved = LocalBuildReceipt::open(&receipt_path, pin)?;
let replayed = package.replay(&saved, &client, (&store, &builds), (&next_stage, &next_prefix))?;
```

Only definite package and vendor cache misses enable vendoring. Restrict the separate module transport to the approved HTTPS `.mod` and `.zip` URLs on `proxy.golang.org`, enforce byte and time limits, and refuse redirects. A refused request or invalid response aborts preparation. The signed Go program uses a verified file proxy inside Bubblewrap. Keep the verified vendor tree with the other private inputs. Offline replay rechecks its recursive pin without calling Go or a network transport.

### Replay a generated file or directory on Linux or macOS

For an import such as a generated `doc` output containing `default.nix`, retain the producer's exact output name. The same trust and retention rules apply to these receipts. A producer served entirely by the signed cache can also use this path.

A path into an imported output is resolved as Nix 2.36 resolves it: empty, `.` and `..` components are removed from the text before any symlink is followed. `"${src}/${subdir}/file"` with an empty `subdir` and crane's `cargoToml + "/../."` both work. A `..` that leaves the output is refused.

```rust,ignore
let dirs = BuildDirs::new(&store, &builds);
let recorded = RecordedPlan::for_source(&root, &producer, &client, dirs, PlanOptions::new(), cache_get)?;
// Review the selected path, recipes, builds and downloads before authorizing execution.
let (snapshot, receipt) = recorded.execute_source_trusted()?;
let pin = receipt.publish(&receipt_path)?;
// Store the pin independently under the authenticated selection.

// In a fresh offline process, authenticate the root and producer again.
let saved = LocalBuildReceipt::open(&receipt_path, pin)?;
let original = saved.replay_source(&root, &producer, &client, dirs, PlanOptions::new())?;
let source = original.index()?;
```

Use `execute_source_trusted_with_downloads(upstream)` for explicitly approved native downloads. The snapshot contains the unrelocated bytes of `receipt.store_path()` under the evaluator's source limits, except that symlink targets count only as part of the archive. The snapshot holds the whole archive in memory and reads targets from there, so the 8 MiB limit for inputs doesn't apply. It also carries the output's verified references (`SourceSnapshot::references`). `builtins.readFile` adds those that the file mentions to the context of its text, so a derivation that uses the text gets them as input sources. A copy that evaluation makes of a path value from the output, as `"${./sub}/file"` does, has no references, so text read from it adds none. Only regular files and directories can be captured. A root symlink is rejected. Replay checks the selection and original trees without executing a builder, fetching missing content or creating an installation prefix.

### Replay a development shell on Linux or macOS

For a shell selected with `Installable::DevShell`, record its inputs once. Later, supply the same authenticated snapshot, evaluated closure and trusted cache client.

```rust,ignore
let (plan, receipt) = root.dev_shell_recorded(&closure, &client, &store, fetch)?;
let bytes = serde_json::to_vec(&receipt)?;
// In a later process, after limiting the size of the private receipt file
let saved: DevShellReceipt = serde_json::from_slice(&bytes)?;
let plan = saved.replay(&root, &closure, &client, &store)?;
```

Replay checks the selected `.drv`, verifies cache signatures and rehashes installed inputs offline. The snapshot and evaluator provide the local source archives, including filtered paths. Keep objects immutable and protected from collection while using the plan. Neither operation runs setup or evaluates `shellHook`. On macOS, call `plan.run_relocated_trusted(&scratch, &argv)` to run the verified shell in a fresh private prefix.

When the signed cache lacks some of the shell's inputs, build them once and keep a local build receipt, as for packages above. The shell derivation itself is never built.

```rust,ignore
let dirs = BuildDirs::new(&store, &builds);
let recorded = root.plan_dev_shell_recorded(&closure, &client, dirs, PlanOptions::new(), cache_get)?;
// Inspect recorded.plan().builds() and fetches(), then authorize them.
let (plan, receipt) = recorded.realize_dev_shell_trusted_with_downloads(&closure, upstream)?;
let pin = receipt.publish(&receipt_path)?;

// Later, offline: no builder or download runs.
let saved = LocalBuildReceipt::open(&receipt_path, pin)?;
let plan = saved.restore_dev_shell(&root, &closure, &client, dirs, PlanOptions::new())?;
```

A local build receipt is only for the snapshot that it was recorded with. After an edit that leaves the shell's derivation as it is, `PlanOptions::with_other_sources` restores it for the current snapshot. The rest of the selection has to be the same: attribute, derivation, target and Go vendors. A plan with `with_shallow_git` still needs a new receipt after any edit, because its selection key covers the hash of the flake. The plan is made again from that, and all recipes and outputs are checked as always.

Pass `PlanOptions::new().with_fetches(&fetches)` with the same `LockedFetches` trees when evaluation fetched sources itself. This works on Linux and macOS.

On Linux, an explicitly selected group of installed libraries can share the
shell's original store namespace. Pass independently pinned output paths and
their saved signed narinfos to `Client::replay_group` on the regular private
store. Give that result and the caller's open generation lease to
`DevShellLibraries::from_store`, then call `plan.status_trusted_in_with_libraries`.
Keep the private trees immutable through command completion.

The shell sees the verified closure read-only. Only selected outputs add
pkg-config and CMake search paths. Matching objects keep the shell's existing
mount. Conflicting names, NAR hashes or references fail before launch.
The shell must supply its own build tools. No compiler flags or hooks are added.

### Run a cached package at its original store paths on Linux

Use `CachedProgram` for an explicit Bubblewrap invocation with the runtime closure at its original `/nix/store` paths. This preserves ELF interpreters, loader paths and links when a package requires those paths. Stage the independently selected output and relative executable with the ordered signing clients and a transport that routes each request to the corresponding cache.

```rust
let executable = Some(Path::new("bin/hello"));
if let Some((program, receipt)) = CachedProgram::stage_recorded(
    root, executable, &store, &[&client], |_, key| cache_get(key),
)? {
    let status = program.status_trusted(&["world"])?;
    assert!(status.success());

    // A later call can reauthenticate and rehash the store offline.
    let replayed = receipt.replay(root, executable, &store, &[&client])?;
    assert!(replayed.status_trusted(&["world"])?.success());
}
```

Call `program.spawn_trusted(&["world"])` to supervise the Bubblewrap monitor in a separate process group. Keep the launching thread alive and the store protected until you reap the returned child. Passing the handle to another thread and exiting the launcher can kill the monitor because Bubblewrap uses `--die-with-parent`. The child handle identifies only the monitor. For graceful shutdown, supply your own way to detect when the program is ready and request shutdown in its separate session. For example, a cooperating app could accept a stop command on stdin. Sending an interrupt to the monitor can terminate the program before it handles the signal.

For an evaluated flake app, use `let app = AppProgram::new(&resolved)?` and
`app.stage_recorded(store, clients, fetch)?`. For offline use, call
`app.replay(&receipt, store, clients)?` with the current selection. Both
paths reject signed runtime references that overlap generated imports
with a different NAR digest than evaluation read. Passing just the store path and executable to
the standalone API loses that information. An app can name the output file itself.

The program gets inherited standard streams, a fresh 64 MiB scratch directory, and only its signed runtime objects mounted read-only. Bubblewrap clears the environment and isolates networking. Package and development commands close inherited descriptors above standard streams at launch. This requires Linux 5.11 or later with `close_range` permitted by the host or container policy. Keep the private verbatim store immutable through execution. Pass only trusted programs and safe streams, and impose execution limits in the caller. The receipt uses the same ordered signing clients for offline replay. Keep it private and bound its serialized size as for `SubstitutionReceipt`.

## Build a self-contained locked flake on Linux or macOS

`BuildPlan::from_locked_flake` evaluates one package with the native evaluator. It reads the supplied strings in memory and never invokes Nix. The v7 lock must contain just the empty root. Pin both files independently because the lock does not authenticate the root source. The supported package has `name`, the host `system`, an approved `builder` and an optional `args` list. Each outer item becomes one argument. Strings, integers, booleans, null and nested lists are supported. For example, `[ 42 true false null [ "a" "b" ] ]` becomes `["42", "1", "", "", "a b"]`. Additional derivation attributes, external flake inputs and literal `/nix/store/` references in arguments are unsupported.

Supply the original executable path and a trusted SHA-256 digest of the relocated executable. Use `StagedInput::from_relocation(Input::Source(store_name), original_store_path, &report)` with the bare object name, its full original store path and its verified closure. Only this source object and its closure are mounted as inputs. The caller authenticates that mapping and keeps the private store exclusively held and immutable throughout the build.

```rust
use jdix_nix_build::{BuildPlan, LockedFlake, StagedBuilder};

let flake = LockedFlake { source, source_sha256, lock, lock_sha256, package: "default" };
let builder = StagedBuilder { executable, executable_sha256, input: &staged };
let plan = BuildPlan::from_locked_flake(&flake, &store, &builder)?;
let output = plan.execute_trusted()?;
```

Planning checks the file pins, selects the package, and checks the builder's path and digest. Only the explicit execution call starts the builder. It rechecks the executable and requires the host sandbox (Bubblewrap or `sandbox-exec`). The builder receives `outputs=out` and `out` points to the final private output path. The private recipe ID includes both file pins, the package selection and evaluated attributes, the builder digest, staging receipt and store location.

### Include local imports

For a flake that uses `import ./package.nix`, supply a `BTreeMap<String, String>` containing both `flake.nix` and `package.nix`. Imports resolve inside that virtual tree. The evaluator never searches the host filesystem. The builder receives the same approved staged inputs as above. The source map is never mounted.

```rust
use jdix_nix_build::{BuildPlan, LockedFlakeBundle};

let bundle = LockedFlakeBundle {
    sources: &files,
    sources_sha256: trusted_bundle_pin,
    lock,
    lock_sha256,
    package: "default",
};
let plan = BuildPlan::from_locked_flake_bundle(&bundle, &store, &builder)?;
let output = plan.execute_trusted()?;
```

Produce `trusted_bundle_pin` with `LockedFlakeBundle::digest(&files)` when the complete source tree is trusted. Authenticate that pin and the SHA-256 of the separate lock before accepting files from another source. Every file contributes to the recipe identity, even if evaluation skips it. Supply at most 128 files with canonical relative names up to 512 bytes each, 1 MiB of source text in total and a separate lock of at most 16 KiB.

To reproduce the digest, hash the bytes `mise-pkg-nix-source-bundle-v1` followed by a zero byte and the file count. In ascending path order, append each path and then its exact contents, prefixing each field with its UTF-8 byte length. Encode the count and all lengths as unsigned 64-bit big-endian integers. Use SHA-256 throughout.

On Linux the offline tests use a trusted static shell supplied via `MISE_PKG_TEST_STATIC_SH`. On macOS they run by default with an ad hoc signed copy of the host's `/bin/dash`. The two-file test builds `42`, rejects an edited import under the original pin, then builds `43` after explicitly pinning the changed fixture.

```sh
cargo test --offline --locked -p jdix-nix-build --test native -- --include-ignored
```

## Build a pre-relocated local graph on Linux or macOS

`RelocatedBuildGraph` is the graph for pre-relocated inputs, and the only graph on macOS. Pass a trusted v4 JSON document containing the root and exactly the derivations to build locally. Use the bare `.drv` key for the root. Supply each external output and source once as a verified `StagedInput`. The graph executor needs no Nix executable. It requires the same host sandbox as a runtime plan.

```rust
use jdix_nix_build::{RelocatedBuildCache, RelocatedBuildGraph};

let graph = RelocatedBuildGraph::from_json(&json, root, &store, &staged)?;
let mut cache = RelocatedBuildCache::default();
let output = graph.execute_trusted(&mut cache)?;
```

`graph.order()` lists each local derivation once, dependencies first. A node sees its declared inputs and their closures. Its private recipe ID covers its own derivation, store location and staged bindings. For locally built inputs the binding includes both the child's recipe ID and its actual output digest. A change on one branch leaves independent siblings reusable.

Keep the store exclusively held throughout execution and retain all dependencies while using the result. Share the in-memory `RelocatedBuildCache` between builds in that store. The executor audits each cached tree again before reuse. A failed build stops the graph and preserves successful dependencies for retry. A directory without a matching in-memory receipt remains occupied, including after a restart. These receipts have no upstream signing or substitution authority.

To run the synthetic graph tests offline on Linux, point `MISE_PKG_TEST_STATIC_SH` at a trusted statically linked shell that works when installed as `bin/sh`. The tests copy it into a disposable private store and run it only inside Bubblewrap. On macOS they run by default with an ad hoc signed copy of `/bin/dash` inside `sandbox-exec`. The four-node graph checks scheduling and reuse. The placeholder test checks that a builder given `builtins.placeholder "out"` in its arguments and environment writes to the private output.

```sh
MISE_PKG_TEST_STATIC_SH=/usr/bin/busybox cargo test --offline --locked -p jdix-nix-build --lib relocated::tests::isolated -- --ignored
```

## Reproduce the offline integration test

The ignored x86_64 Linux test evaluates a local flake, checks its pinned derivation and output, verifies cached dependencies, relocates them and builds a JSON result. It checks that staged Bash invokes staged jq, that 40 + 2 gives 42, and that the output embeds the actual private paths.

Prepare the following inputs outside the checkout. Set `TMPDIR` to a short, private directory so the test's temporary store fits the fixed-width relocation aliases. The test uses the cache client in offline file mode.

- Set `MISE_PKG_TEST_NIX` and `MISE_PKG_TEST_NIX_STORE` to the absolute Nix executable and unpacked store from a verified official x86_64 Linux distribution. The test was exercised with 2.35.2.
- Copy `tests/fixtures/answer` to a disposable directory. Expand a verified nixpkgs snapshot at commit `dd3cfcafd3168dacca0c76edcb40f60247041ade` as its `nixpkgs/` subdirectory. Set `MISE_PKG_TEST_FLAKE` to the directory containing the copied flake. Keep it free of secrets.
- Set `MISE_PKG_TEST_CACHE` to a local mirror of the two roots pinned in `tests/official.rs` and their references. Preserve cache.nixos.org's `<hash>.narinfo` and `nar/...` layout. The client verifies the original signatures and archive digests before relocation.

```sh
(
  export TMPDIR
  TMPDIR=$(mktemp -d /tmp/p.XXXXXX) || exit 1
  trap 'rmdir "$TMPDIR"' EXIT
  TEST_SECRET=sentinel cargo test --offline --locked -p jdix-nix-build --test official -- --ignored --nocapture
)
```
