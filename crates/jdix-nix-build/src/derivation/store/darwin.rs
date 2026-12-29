//! macOS store-path builds. Without root there is no `/nix/store`, and
//! Seatbelt cannot mount objects anywhere. Instead, copy the closure into a
//! private directory with a name exactly as long as `/nix/store`,
//! keeping each object's `<hash>-<name>`, run the builder there and copy its
//! outputs back with only the store directory changed in their bytes.

use super::{Built, STORE, StorePlan, bound_name, references, relocation_trees, remove_tree};
use crate::BuildError::{self, Invalid, Unsupported};
use crate::{SandboxError, output, sandbox};
use jdix_core::FileLock;
use jdix_core::progress::{self, Task};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, waitid};
use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use tmp_cleaner::Marker;

/// The build directory is this and a digest of the first output's name,
/// the same in every build of a derivation, in the canonical temporary
/// directory: `/private/tmp`, not `/tmp`. When something this user's
/// executor did not make holds that name, it is this and 32 random hex
/// digits instead, see [fallback_build_name]. Programs that call `getcwd` or
/// `realpath` there, as cargo and compilers do, see the path the builder
/// was given, so what they record matches `NIX_BUILD_TOP`. Inside the
/// private store directory they would see its canonical spelling, which
/// cannot be restored and fails the build. Like Nix's own build directory,
/// what a build records about it stays as it is. A process that outlived a
/// build of another derivation whose store directory has the same name
/// cannot reach it.
const BUILD: &str = "mise-pkg-build-";

/// How many unpredictable names a build tries, once the derivation's own
/// name for its store or build directory is taken, before it gives up.
/// Another user cannot guess them, so only someone filling `/tmp` with
/// directories can take them all.
const FALLBACKS: usize = 64;

/// How often a build that waits for another one's store directory tries its
/// lock again, see [wait_for].
const RETRY: Duration = Duration::from_millis(100);

/// How long such a build waits before it says so, and before it says so again
/// about another directory.
const NOTICE: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 10 });

/// The characters of a fallback private store directory's five, see
/// [StorePlan::reserve]. Only lowercase, as the file system usually ignores
/// case. At least one is a letter Nix's base-32 hashes never use, see
/// [fallback_store_name].
const STORE_CHARS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";

mod share;
pub(super) mod stop;
#[cfg(test)]
mod tests;
mod tmp_cleaner;

/// Where the outputs move inside the private store directory once the
/// builder exits. The sandbox cannot write there, so a process the builder
/// left running can no longer change them, even through an open directory:
/// Seatbelt checks each path when it is used.
const DONE: &str = ".done";

/// The extended attribute that marks a private store directory as this
/// executor's. Only a directory carrying it is ever emptied and reused.
const MARKER: &str = "dev.mise-pkg.store";

/// [MARKER]'s value. From version 2 on, the executor creates [ALIVE] right
/// before it starts the builder, and [BUILDER] right after, so a stale
/// directory shows whether its builder can still run. A directory of an
/// earlier version is never recovered.
const VERSION: &[u8] = b"2";

/// The builder's standard input: an empty file the executor locks before
/// starting it. The builder and every process that keeps the descriptor
/// share that lock, so it stays held while any of them runs. It replaces
/// `/dev/null`, as the sandbox closes every other inherited descriptor.
const ALIVE: &str = ".alive";

/// The builder's process group, written once it started.
const BUILDER: &str = ".builder";

/// The extended attribute naming the build directory, see [BUILD], of the
/// derivation a private store directory was made for. Derivations whose
/// first outputs share five hash characters share the store directory but
/// not the build directory, so recovery removes and checks the recorded one,
/// never the one the next build would use.
const BUILD_MARKER: &str = "dev.mise-pkg.build";

/// The extended attribute holding whether the builder may have started:
/// [PENDING] from the reservation on, replaced by [STARTED] right before
/// the builder is spawned. An attribute of the directory itself, it stays
/// while removing the directory unlinks the records inside it, so an
/// interrupted removal never looks like a builder that never started.
const STATE: &str = "dev.mise-pkg.state";
const PENDING: &[u8] = b"pending";
const STARTED: &[u8] = b"started";

/// The extended attribute holding the [Identity] of the build directory
/// this build created, set right after creating it. Recovery removes a
/// build directory only when it still has that identity: before it is set,
/// a directory at the recorded name may be one this build never made.
const BUILD_ID: &str = "dev.mise-pkg.build-id";

/// The extended attribute holding the `.removing-*` name chosen by recovery
/// before renaming the build directory, so a retry after an interrupted or
/// partial removal finishes removing it.
const REMOVING_MARKER: &str = "dev.mise-pkg.build-removing";

/// A directory's inode and birth time, written as `stat -f '%i %.9FB'`
/// prints them. Unlike the device number, both survive a remount; the
/// directory must also be on its parent's file system.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Identity {
    ino: u64,
    born: i64,
    nanos: i64,
}

impl Identity {
    fn of(stat: &rustix::fs::Stat) -> Self {
        Identity {
            ino: stat.st_ino,
            born: stat.st_birthtime,
            nanos: stat.st_birthtime_nsec,
        }
    }

    fn parse(text: &str) -> Option<Self> {
        let (ino, born) = text.split_once(' ')?;
        let (born, nanos) = born.split_once('.')?;
        (nanos.len() == 9).then_some(())?;
        Some(Identity {
            ino: ino.parse().ok()?,
            born: born.parse().ok()?,
            nanos: nanos.parse().ok()?,
        })
    }
}

impl std::fmt::Display for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}.{:09}", self.ino, self.born, self.nanos)
    }
}

/// Tests make recording the builder's process group fail once the builder
/// has created this file.
#[cfg(test)]
pub(super) static FAIL_RECORD: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

/// Tests make `remove_created` fail once right after recording and renaming
/// the build directory to `.removing-*`, leaving the tree to be recovered on
/// the next attempt.
#[cfg(test)]
pub(super) static FAIL_REMOVE: std::sync::Mutex<bool> = std::sync::Mutex::new(false);

/// Where a build runs.
struct Site<'a> {
    /// The store directory as builders see it, through `/tmp`.
    store: &'a Path,
    /// The same, canonically.
    physical: &'a Path,
    /// Holds [ALIVE], [BUILDER], [DONE] and the attributes of the build. In a private
    /// store directory of this build alone, that is the store directory itself.
    records: &'a Path,
    /// None in such a directory. Otherwise that is there too, without inputs, and has the
    /// same records, so that jdix 1.8.1 and older wait for this build and can clean up
    /// after it, see [StorePlan::reserve].
    place: Option<(&'a share::Place<'a>, &'a Path)>,
}

impl Site<'_> {
    /// Whether objects of other builds are in the store directory.
    fn shared(&self) -> bool {
        self.place.is_some_and(|(place, _)| place.shared())
    }

    /// Set an attribute in all directories that have records of the build.
    fn mark(&self, name: &str, value: &[u8], flags: rustix::fs::XattrFlags) -> io::Result<()> {
        for records in self.all_records() {
            rustix::fs::setxattr(records, name, value, flags)?;
        }
        Ok(())
    }

    fn all_records(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(self.records).chain(self.place.map(|(_, private)| private))
    }
}

impl StorePlan {
    pub(super) fn run(&self) -> Result<Built, BuildError> {
        let host_shell = self.host_shell()?;
        let why = match self.attempt(host_shell)? {
            Ok(built) => return Ok(built),
            Err(why) => why,
        };
        // Not a reason to build again, and nothing to tell the user.
        stop::check()?;
        let text = format!(
            "building {} again, because its result can be incomplete: {why}",
            super::log::display_name(self.outputs.values().map(String::as_str))
        );
        // Plain output shows a line of a log at once, but a task only after a while, and a
        // terminal shows a task only while it runs.
        let task = Task::start("repeating a build");
        if progress::enabled() {
            task.logger().log(text);
        } else if !progress::quiet() {
            tell(&format!("jdix: {text}"));
        }
        let built = self.attempt(host_shell)?.map_err(|why| {
            Invalid(format!(
                "the build ran twice, and each time its result can be incomplete: {why}"
            ))
        })?;
        task.finish();
        Ok(built)
    }

    /// Build once. The inner error says why neither the outputs nor an error of the build
    /// mean anything, see [tmp_cleaner]. Nothing is left of such a build.
    fn attempt(&self, host_shell: bool) -> Result<Result<Built, &'static str>, BuildError> {
        let (store, lock, build) = self.reserve()?;
        let physical = store.canonicalize()?;
        let shared = share::Place::take(self).and_then(|place| {
            let Some(place) = place else {
                return Ok(None);
            };
            let site = Site {
                store: place.store(),
                physical: place.physical(),
                records: &place.records,
                place: Some((&place, &physical)),
            };
            self.attempt_at(&site, place.build.clone(), host_shell)
                .map(Some)
        });
        if let Some(result) = shared.transpose() {
            // As for the other one, see [share::Place::close].
            let _ = remove_tree(&physical);
            drop(lock);
            return result;
        }
        let site = Site {
            store: &store,
            physical: &physical,
            records: &physical,
            place: None,
        };
        // Builders can leave read-only directories behind. Remove both
        // directories before unlocking, so that a waiting build of the same
        // derivation starts again in new ones.
        let result = self.attempt_at(&site, build, host_shell);
        let cleanup = remove_tree(&physical);
        drop(lock);
        let built = result?;
        cleanup?;
        Ok(built)
    }

    fn attempt_at(
        &self,
        site: &Site<'_>,
        build: String,
        host_shell: bool,
    ) -> Result<Result<Built, &'static str>, BuildError> {
        let marker = Marker::place(site.physical)?;
        stop::check()?;
        let build = self.build_directory(site, build)?;
        let result = self.run_in(site, &build, host_shell);
        // Before any error counts: what the job removed can be its reason.
        let touched = marker.touched();
        let cleanup = remove_tree(&build);
        if let Some(why) = touched {
            cleanup?;
            for name in self.outputs.values() {
                remove_tree(&self.directory.join(name))?;
            }
            return Ok(Err(why));
        }
        let built = result?;
        cleanup?;
        Ok(Ok(built))
    }

    /// Lock this derivation's private store directory. A build has its inputs there if its
    /// user can't have [share::Place], since another user has it. jdix 1.8.1 and older
    /// always do, so the other builds take it too, for its lock and records alone. It is
    /// `/tmp/` and the first five characters of its first output's hash: exactly as long as
    /// `/nix/store`. Every build of a derivation sees the same directory, so
    /// tools that hash the paths they see, such as linkers computing Mach-O
    /// UUIDs, still produce the same bytes, even through `realpath`. A new
    /// directory is marked as this executor's and locked before it is moved
    /// into place. Another build that finds it waits until it is unlocked or
    /// gone, see [wait_for]. A build removes its directory before unlocking
    /// it, so one still there once the lock is free was left by a build that
    /// did not finish, whose processes may still be able to write to it. When it proves that none
    /// of them can still run, see [stale], remove it and its build directory
    /// and start again. Otherwise fail the build without touching them.
    ///
    /// Anything else at the path, such as a directory another user made to
    /// block this derivation's builds, is never touched either. The build
    /// then uses `/tmp/` and five random characters instead, which no other
    /// user can predict, and a random build directory name, as the lock no
    /// longer covers the derivation's own: see [fallback_build_name]. Its
    /// paths keep their lengths, but outputs can differ from other builds
    /// wherever they record those paths or bytes derived from them, such as
    /// a hash. A fallback name is only ever used
    /// fresh. Returns the store directory, its lock and the name of the
    /// build directory to create, which it records.
    fn reserve(&self) -> Result<(PathBuf, FileLock, String), BuildError> {
        let first = self.outputs.values().next();
        let name = first
            .and_then(|name| name.get(..5))
            .ok_or_else(|| Invalid("no outputs".into()))?;
        let own = Path::new("/tmp").join(name);
        let mut store = own.clone();
        let mut build = self.build_name()?;
        let mut fallbacks = 0;
        // The plan created the build's directory, so it shows this user.
        let uid = fs::metadata(&self.directory)?.uid();
        let mut last_said = None;
        loop {
            stop::check()?;
            let fresh = tempfile::Builder::new()
                .prefix("mise-pkg-store-")
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir_in("/tmp")?;
            rustix::fs::setxattr(
                fresh.path(),
                MARKER,
                VERSION,
                rustix::fs::XattrFlags::empty(),
            )
            .map_err(io::Error::from)?;
            rustix::fs::setxattr(
                fresh.path(),
                BUILD_MARKER,
                build.as_bytes(),
                rustix::fs::XattrFlags::empty(),
            )
            .map_err(io::Error::from)?;
            rustix::fs::setxattr(
                fresh.path(),
                STATE,
                PENDING,
                rustix::fs::XattrFlags::empty(),
            )
            .map_err(io::Error::from)?;
            let lock = fs::File::open(fresh.path())?;
            lock.lock()?;
            let lock = FileLock::held(lock);
            let cwd = rustix::fs::CWD;
            match rustix::fs::renameat_with(
                cwd,
                fresh.path(),
                cwd,
                &store,
                rustix::fs::RenameFlags::NOREPLACE,
            ) {
                Ok(()) => {
                    // Now at `store`: keep the guard from removing it.
                    let _ = fresh.keep();
                    return Ok((store, lock, build));
                }
                Err(rustix::io::Errno::EXIST) => {
                    drop(lock);
                    // Not left behind if this process is stopped as it waits.
                    drop(fresh);
                }
                Err(e) => return Err(io::Error::from(e).into()),
            }
            let found = match store.symlink_metadata() {
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                found => found?,
            };
            // The build holding the directory may remove it at any point.
            let marked = match rustix::fs::lgetxattr_query(&store, MARKER) {
                Ok(_) => true,
                Err(rustix::io::Errno::NOENT) => continue,
                Err(_) => false,
            };
            let foreign =
                !found.is_dir() || found.uid() != uid || found.mode() & 0o7777 != 0o700 || !marked;
            if foreign || fallbacks > 0 {
                fallbacks += 1;
                if fallbacks > FALLBACKS {
                    return Err(Invalid(format!(
                        "{} is not a private store directory of this user, and {FALLBACKS} \
                         random names in /tmp were taken too",
                        own.display()
                    )));
                }
                store = Path::new("/tmp").join(fallback_store_name()?);
                build = fallback_build_name()?;
                continue;
            }
            let Some(_other) = wait_for(&store, &found, &mut last_said)? else {
                continue;
            };
            match store.symlink_metadata() {
                Ok(now) if same(&now, &found) => {
                    let left = Left::read(&store)?;
                    if left.build.is_some() && stale(&left, uid)? {
                        if let (Some(build), Some(id)) = (&left.build, left.identity) {
                            remove_created(
                                &left.physical,
                                build,
                                left.removing.as_deref(),
                                id,
                                uid,
                            )?;
                        }
                        remove_tree(&left.physical)?;
                        continue;
                    }
                    return Err(Invalid(left.refusal()));
                }
                Ok(_) => continue,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Seatbelt cannot place a store object at a sandbox path. Darwin's
    /// stdenv lists the host's `/bin/sh` among its impure host dependencies,
    /// and Nix's own Darwin sandbox allows it, so serve that one from the host.
    fn host_shell(&self) -> Result<bool, BuildError> {
        let mut host_shell = false;
        for (target, _) in &self.sandbox_paths {
            if target != "/bin/sh" {
                return Err(Unsupported(format!(
                    "sandbox path {target} on macOS: only the host /bin/sh is available"
                )));
            }
            host_shell = true;
        }
        Ok(host_shell)
    }

    /// Create the build directory `name`, see [BUILD], next to the
    /// canonical store directory. The build's records have the name. Their
    /// lock covers it, as every build of the derivation takes
    /// that lock, so a private directory of this user already there was left
    /// by a build that did not finish: fail without touching it. Like the
    /// store directory, the derivation's own name is the same for every
    /// user, so that outputs recording it are the same everywhere, and so
    /// another user can occupy it. Anything there that this user's executor
    /// did not make, such as another user's directory, is never touched:
    /// record and use a name nobody can predict instead.
    fn build_directory(&self, site: &Site<'_>, mut name: String) -> Result<PathBuf, BuildError> {
        let tmp = site
            .physical
            .parent()
            .ok_or_else(|| Invalid("private store directory at the root".into()))?;
        let uid = rustix::process::getuid().as_raw();
        let mut fallbacks = 0;
        let id = loop {
            if let Some(id) = create_private(tmp, &name, uid)? {
                break id;
            }
            fallbacks += 1;
            if fallbacks > FALLBACKS {
                return Err(Invalid(format!(
                    "{} is not a build directory of this user, and {FALLBACKS} random names \
                     were taken too",
                    tmp.join(&name).display()
                )));
            }
            // Recorded before it exists, so that recovery never misses it.
            name = fallback_build_name()?;
            site.mark(
                BUILD_MARKER,
                name.as_bytes(),
                rustix::fs::XattrFlags::REPLACE,
            )?;
        };
        let build = tmp.join(&name);
        let id = id.to_string();
        if let Err(e) = site.mark(BUILD_ID, id.as_bytes(), rustix::fs::XattrFlags::empty()) {
            remove_tree(&build)?;
            return Err(e.into());
        }
        Ok(build)
    }

    /// See [BUILD].
    fn build_name(&self) -> Result<String, BuildError> {
        use sha2::{Digest, Sha256};

        let first = self
            .outputs
            .values()
            .next()
            .ok_or_else(|| Invalid("no outputs".into()))?;
        let digest = Sha256::digest(format!("mise-pkg build directory\0{first}"));
        Ok(format!("{BUILD}{}", hex::encode(&digest[..16])))
    }

    fn run_in(&self, site: &Site<'_>, build: &Path, host_shell: bool) -> Result<Built, BuildError> {
        let Site {
            store, physical, ..
        } = *site;
        let store_text = store
            .to_str()
            .ok_or_else(|| Invalid("non-UTF-8 store directory".into()))?;
        if site.place.is_none() {
            let trees = relocation_trees(self.closure.values());
            jdix_relocate::relocate_store(&trees, store)?;
        }
        stop::check()?;

        for (file, text) in &self.build_files {
            let path = build.join(file);
            fs::write(&path, self.local(text, store_text)?)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        }
        let top = build
            .to_str()
            .ok_or_else(|| Invalid("non-UTF-8 build directory".into()))?;
        let mut command = Command::new(self.local(&self.builder, store_text)?);
        command.env_clear();
        for arg in &self.args {
            command.arg(self.local(arg, store_text)?);
        }
        for (key, value) in &self.env {
            let value = match value.strip_prefix("/build") {
                Some(rest) if self.build_paths.contains(key) => format!("{top}{rest}"),
                _ => self.local(value, store_text)?,
            };
            command.env(key, value);
        }
        command.env("NIX_STORE", store);

        let read: Vec<PathBuf> = self
            .closure
            .keys()
            .map(|name| physical.join(name))
            .collect();
        let write: Vec<PathBuf> = self
            .outputs
            .values()
            .map(|name| physical.join(name))
            .chain([build.to_owned()])
            .collect();
        let grants = sandbox::StoreGrants {
            host_shell,
            configd: self.configd,
            network: self.pin.is_some(),
            shared: site.shared(),
        };
        let mut sandboxed = sandbox::isolate_store_command(
            &read, &write, store, physical, build, grants, &command,
        )?;
        // With progress shown, the builder's lines are reported, not
        // copied to stderr: the host shows them.
        let task = progress::enabled().then(|| {
            Task::start(format!(
                "building {}",
                super::log::display_name(self.outputs.values().map(String::as_str))
            ))
        });
        let logger = task.as_ref().map(Task::logger);
        // Like Nix, give the builder a pipe for its output, never this
        // process's stderr: LLVM tools fail when they cannot inspect their
        // output stream, and a log file outside the sandbox hides it.
        let (log, writer) = io::pipe()?;
        let alive = alive(site.all_records())?;
        site.mark(STATE, STARTED, rustix::fs::XattrFlags::REPLACE)?;
        sandboxed
            .stdin(alive.try_clone()?)
            .stdout(writer.try_clone()?)
            .stderr(writer)
            .process_group(0);
        let mut child = Reap(Some(stop::Builder::spawn(&mut sandboxed)?));
        let group = child.id();
        record_group(site.all_records(), group)?;
        // Close the parent's write ends so the log ends with the build.
        drop(sandboxed);
        let (finished, logged) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        // Stop the reader on every return, also an early error while a
        // process that left the group holds the log open.
        let _stop = StopOnDrop(stop.clone());
        let refused = Arc::new(AtomicBool::new(false));
        let reader = thread::spawn({
            let stop = stop.clone();
            let refused = refused.clone();
            let mut listing = share::Refused::new(store);
            move || {
                let mut watch = |bytes: &[u8]| {
                    listing.read(bytes);
                    refused.store(listing.seen, Ordering::Relaxed);
                };
                match logger {
                    Some(logger) => report(log, &stop, &logger, &mut watch),
                    None => forward(log, &stop, &mut watch),
                }
                // Its last line may have no end.
                watch(b"\n");
                let _ = finished.send(());
            }
        });
        let (status, stopped) = child.wait()?;
        if stopped {
            // Nothing of the group is left. After a later stop, the build just ends.
            stop::check()?;
        }
        // Stop what the builder left running in its process group, then
        // move the outputs out of reach of anything that left the group
        // before waiting for the rest of the log, which such a process may
        // hold open: stop waiting for it after a moment.
        let _ = Pid::from_raw(group as i32)
            .map(|group| rustix::process::kill_process_group(group, Signal::KILL));
        if let Some((place, _)) = site.place {
            // Says why the records are gone, too.
            place.is_known()?;
        }
        let outputs: BTreeSet<&str> = self.outputs.values().map(String::as_str).collect();
        let done = site.records.join(DONE);
        fs::DirBuilder::new().mode(0o700).create(&done)?;
        for name in &outputs {
            let built = physical.join(name);
            // Moving a directory needs write access to it, which `cp -r` of
            // a store path does not leave. Such a process may still replace
            // the output with a link, so never follow one.
            if let Ok(meta) = built.symlink_metadata()
                && meta.is_dir()
                && meta.permissions().mode() & 0o700 != 0o700
            {
                rustix::fs::chmodat(
                    rustix::fs::CWD,
                    &built,
                    rustix::fs::Mode::from_raw_mode((meta.mode() | 0o700) as u16 & 0o777),
                    rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
                )
                .map_err(io::Error::from)?;
            }
            match fs::rename(built, done.join(name)) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                result => result?,
            }
        }
        // A reader still blocked in a write to the caller's full stderr
        // cannot be interrupted without changing stderr for the whole
        // process: leave it to finish when the caller reads again.
        if logged.recv_timeout(Duration::from_secs(1)).is_err() {
            stop.store(true, Ordering::Relaxed);
            if logged.recv_timeout(Duration::from_secs(1)).is_ok() {
                let _ = reader.join();
            }
        } else {
            let _ = reader.join();
        }
        // Now that the outputs are out of reach. A failure can come from a changed input, too.
        if let Some((place, _)) = site.place {
            place.check()?;
        }
        if !status.success() {
            let listing = site.shared() && refused.load(Ordering::Relaxed);
            let hints = [
                self.pin.is_some().then(|| NETWORK_HINT.to_owned()),
                listing.then(|| listing_hint(store)),
            ];
            for hint in hints.into_iter().flatten() {
                // The last line of the log, unless its reader is stuck.
                match &task {
                    _ if stop.load(Ordering::Relaxed) => (),
                    Some(task) => task.logger().log(hint),
                    // The log may lack a line break at its end.
                    None => tell(&format!("\n{hint}")),
                }
            }
            return Err(BuildError::Failed(status));
        }
        if let Some(task) = task {
            task.finish();
        }

        // The sandbox lets the builder create only its outputs, but check
        // the directory as Linux does. Other builds use a shared one meanwhile.
        for entry in (!site.shared())
            .then(|| fs::read_dir(physical))
            .transpose()?
            .into_iter()
            .flatten()
        {
            let name = entry?.file_name();
            let known = name.to_str().is_some_and(|name| {
                [DONE, ALIVE, BUILDER].contains(&name)
                    || outputs.contains(name)
                    || self.closure.contains_key(name)
            });
            if !known {
                return Err(BuildError::Output(physical.join(name)));
            }
        }
        // What a canonical spelling of the store directory may name.
        let objects: Vec<&str> = self
            .closure
            .keys()
            .map(String::as_str)
            .chain(outputs.iter().copied())
            .collect();
        for name in &outputs {
            let built = done.join(name);
            let target = self.directory.join(name);
            let meta = built
                .symlink_metadata()
                .map_err(|_| BuildError::Output(target.clone()))?;
            if !(meta.is_dir() || meta.is_file() || meta.is_symlink()) {
                return Err(BuildError::Output(target));
            }
            output::open_up(&built)?;
            jdix_relocate::restore_store(&built, &target, store, &objects).map_err(|error| {
                BuildError::Invalid(format!("restoring {STORE}{name}: {error}"))
            })?;
            output::canonicalize(&target)?;
        }
        self.audit()
    }

    /// Point complete store references to an object in the closure or an
    /// output at the private store directory, also one continued by name
    /// bytes, as in `<path>.` ending a sentence. Only the directory changes,
    /// so that text stays as it is. Like Nix and Linux builds, leave any
    /// other store path as it is: without string context it is text, and
    /// the sandbox hides the host's store, so it names nothing in the build.
    fn local(&self, value: &str, store: &str) -> Result<String, BuildError> {
        let known = |name: &str| {
            self.closure.contains_key(name) || self.outputs.values().any(|o| o == name)
        };
        let mut result = String::with_capacity(value.len());
        let mut copied = 0;
        for (start, name) in references(value)? {
            if bound_name(name, known).is_none() {
                continue;
            }
            result.push_str(&value[copied..start]);
            result.push_str(store);
            result.push('/');
            result.push_str(name);
            copied = start + STORE.len() + name.len();
        }
        result.push_str(&value[copied..]);
        Ok(result)
    }
}

/// The builder, owned from its start: if the build returns before waiting
/// for it, as on an error, kill its process group and wait for it, so that
/// it no longer runs when the directories are removed. Until then,
/// [stop::stop_builds] can kill it.
struct Reap(Option<(stop::Builder, std::process::Child)>);

impl Reap {
    fn id(&self) -> u32 {
        self.0.as_ref().map_or(0, |(_, child)| child.id())
    }

    /// Wait for the builder. If the builds were stopped by then, also wait until
    /// every process of its group is gone. Returns whether they were.
    fn wait(&mut self) -> Result<(std::process::ExitStatus, bool), BuildError> {
        let pid = match &self.0 {
            Some((_, child)) => Pid::from_child(child),
            None => return Err(Invalid("builder already waited for".into())),
        };
        // Leaves the builder's number and group its own.
        let ended = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
        rustix::io::retry_on_intr(|| waitid(WaitId::Pid(pid), ended))
            .map_err(|e| SandboxError::Launch(e.into()))?;
        let stopped = stop::requested();
        if stopped {
            stop::end_group(pid);
        }
        let Some((builder, mut child)) = self.0.take() else {
            return Err(Invalid("builder already waited for".into()));
        };
        drop(builder);
        let status = child.wait().map_err(SandboxError::Launch)?;
        if stopped {
            stop::wait_for_group(pid);
        }
        Ok((status, stopped))
    }
}

impl Drop for Reap {
    fn drop(&mut self) {
        if let Some((builder, mut child)) = self.0.take() {
            let _ = rustix::process::kill_process_group(Pid::from_child(&child), Signal::KILL);
            // It can have moved itself to another group.
            let _ = child.kill();
            drop(builder);
            let _ = child.wait();
        }
    }
}

/// Write the builder's process group to [BUILDER].
fn record_group<'a>(records: impl Iterator<Item = &'a Path>, group: u32) -> io::Result<()> {
    #[cfg(test)]
    if let Some(started) = FAIL_RECORD.lock().unwrap_or_else(|e| e.into_inner()).take() {
        for _ in 0..300 {
            if started.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        return Err(io::Error::from_raw_os_error(
            rustix::io::Errno::NOSPC.raw_os_error(),
        ));
    }
    for records in records {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(records.join(BUILDER))?
            .write_all(format!("{group}\n").as_bytes())?;
    }
    Ok(())
}

/// What a private store directory left by a build that did not finish
/// records about that build.
struct Left {
    /// The store directory through `/tmp`, as builders see it.
    store: PathBuf,
    physical: PathBuf,
    /// The build directory named in [BUILD_MARKER], when valid.
    build: Option<PathBuf>,
    /// The `.removing-*` directory named in [REMOVING_MARKER], when valid
    /// for [Self::build].
    removing: Option<PathBuf>,
    /// The identity in [BUILD_ID], when valid.
    identity: Option<Identity>,
    /// The directory that the last two are in, as builders may name it.
    tmp: PathBuf,
    /// What the builder knew instead of [Self::store], if that was shared.
    others: Vec<PathBuf>,
}

impl Left {
    fn read(store: &Path) -> io::Result<Self> {
        let physical = store.canonicalize()?;
        let parent = |path: &Path| path.parent().map(Path::to_owned).unwrap_or_default();
        let (tmp, seen) = (parent(&physical), parent(store));
        Ok(Self::recorded(store.to_owned(), physical, &tmp, seen))
    }

    /// Read what the directory `physical` records about a build, whose build directory
    /// is in `parent`, which builders may call `tmp`.
    fn recorded(store: PathBuf, physical: PathBuf, parent: &Path, tmp: PathBuf) -> Self {
        let attr = |name: &str| {
            let mut value = [0; 128];
            let len = rustix::fs::lgetxattr(&physical, name, &mut value).ok()?;
            String::from_utf8(value[..len].to_vec()).ok()
        };
        let build_name = attr(BUILD_MARKER).filter(|name| {
            name.strip_prefix(BUILD).is_some_and(|digest| {
                digest.len() == 32 && digest.bytes().all(|b| b.is_ascii_hexdigit())
            })
        });
        let build = build_name.as_ref().map(|name| parent.join(name));
        let removing = build_name.as_deref().and_then(|build_name| {
            let name = attr(REMOVING_MARKER)?;
            is_valid_removing_name(build_name, &name).then(|| parent.join(&name))
        });
        let identity = attr(BUILD_ID).and_then(|id| Identity::parse(&id));
        Left {
            store,
            physical,
            build,
            removing,
            identity,
            tmp,
            others: Vec::new(),
        }
    }

    /// Both directories as a process may name them, through `/tmp` and
    /// canonically: what recovery looks for and the error tells to check.
    fn paths(&self) -> Vec<PathBuf> {
        let mut paths = match self.others.is_empty() {
            true => vec![self.store.clone(), self.physical.clone()],
            false => self.others.clone(),
        };
        for dir in [self.build.as_ref(), self.removing.as_ref()]
            .into_iter()
            .flatten()
        {
            paths.push(dir.clone());
            if let Some(name) = dir.file_name() {
                paths.push(self.tmp.join(name));
            }
        }
        paths
    }

    /// The error when [stale] could not prove the directories safe to
    /// remove. It names the build directory only when this build recorded
    /// creating it.
    fn refusal(&self) -> String {
        let paths: Vec<String> = self
            .paths()
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        let alive = self.physical.join(ALIVE);
        let lock = fs::OpenOptions::new()
            .read(true)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(&alive);
        // A probe only: unlock it at once, as the next check may take it.
        let locked = lock.as_ref().is_ok_and(|file| match file.try_lock() {
            Ok(()) => {
                let _ = file.unlock();
                false
            }
            Err(_) => true,
        });
        let mut checks = Vec::new();
        if lock.is_ok() {
            checks.push(format!("`lsof {}`", alive.display()));
        }
        if let Some(group) = fs::read_to_string(self.physical.join(BUILDER))
            .ok()
            .and_then(|text| text.trim_end().parse::<u32>().ok())
        {
            checks.push(format!("`pgrep -lg {group}`"));
        }
        let pattern = paths
            .iter()
            .map(|p| p.replace('.', "\\."))
            .collect::<Vec<_>>()
            .join("|");
        checks.push(format!("`pgrep -lf '{pattern}'`"));
        let mut text = format!(
            "{} was left by a build that did not finish, and its builder may still run.",
            self.store.display()
        );
        if locked {
            text.push_str(&format!(
                " Its builder's standard input {alive} is still locked, so a process of that \
                 build still runs: `lsof {alive}` lists it. While that lock is held, `pgrep` \
                 finding nothing does not make the directory safe to remove.",
                alive = alive.display(),
            ));
        }
        text.push_str(&format!(
            " Make sure none of its processes still run: {} must all list none. The `pgrep` \
             searches alone are not enough, as they miss a process that left its group and \
             names neither directory. Then remove it: `chmod -R u+w {physical}; rm -rf \
             {physical}`.",
            checks.join(", "),
            physical = self.physical.display(),
        ));
        // Never in the command: the directory at that name may since be
        // another one, or a later build's.
        if let (Some(build), Some(id)) = (&self.build, self.identity) {
            text.push_str(&format!(
                " Its build directory {build} is the one it created only if `stat -f '%i \
                 %.9FB' {build}` prints `{id}`: remove it only then, and only while no build \
                 of this derivation runs.",
                build = build.display(),
            ));
        }
        if let (Some(removing), Some(id)) = (&self.removing, self.identity) {
            text.push_str(&format!(
                " A previous removal also recorded {removing}; it is the directory this build \
                 created only if `stat -f '%i %.9FB' {removing}` prints `{id}`: remove it only \
                 then, and only while no build of this derivation runs.",
                removing = removing.display(),
            ));
        }
        text
    }
}

fn is_valid_removing_name(build_name: &str, name: &str) -> bool {
    let Some(rest) = name
        .strip_prefix(build_name)
        .and_then(|rest| rest.strip_prefix(".removing-"))
    else {
        return false;
    };
    let Some((pid, nanos)) = rest.split_once('-') else {
        return false;
    };
    !pid.is_empty()
        && pid.bytes().all(|b| b.is_ascii_digit())
        && !nanos.is_empty()
        && nanos.bytes().all(|b| b.is_ascii_digit())
}

/// Remove `name` in `parent` if it still has identity `id`, is on `device`,
/// belongs to `uid`, and is private.
fn remove_if_same(
    parent: &rustix::fd::OwnedFd,
    tmp: &Path,
    name: &str,
    device: i32,
    id: Identity,
    uid: u32,
) -> Result<(), BuildError> {
    use rustix::fs::{Mode, fstat, openat};
    use rustix::io::Errno;
    let stat = match openat(parent, name, DIRECTORY, Mode::empty()) {
        Ok(dir) => fstat(&dir).map_err(io::Error::from)?,
        Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => return Ok(()),
        Err(e) => return Err(io::Error::from(e).into()),
    };
    if stat.st_dev != device || Identity::of(&stat) != id {
        return Ok(());
    }
    if stat.st_uid != uid || stat.st_mode as u32 & 0o077 != 0 {
        return Err(Invalid(format!(
            "{} has the recorded identity but is not private to uid {uid}",
            tmp.join(name).display()
        )));
    }
    remove_tree(&tmp.join(name))?;
    Ok(())
}

/// Remove the build directory `build` that a build left, only if it is
/// still the directory that build created, with identity `id`, this user's
/// and private. Anything else there stays, and so then blocks the next
/// build as one that already exists. The directory is first moved to a new
/// name recorded in [REMOVING_MARKER] on `physical`, and removed only once
/// what moved proves to be it; a retry finishes removing a recorded
/// `removing` directory first.
fn remove_created(
    physical: &Path,
    build: &Path,
    removing: Option<&Path>,
    id: Identity,
    uid: u32,
) -> Result<(), BuildError> {
    use rustix::fs::{AtFlags, Mode, RenameFlags, fstat, openat, renameat_with, statat};
    use rustix::io::Errno;
    let (Some(tmp), Some(name)) = (build.parent(), build.file_name().and_then(|n| n.to_str()))
    else {
        return Err(Invalid(format!("build directory {}", build.display())));
    };
    let parent = trusted_parent(tmp)?;
    // A device number can change across a remount, but the directory must
    // be on its parent's file system now.
    let device = fstat(&parent).map_err(io::Error::from)?.st_dev;
    if let Some(removing_name) = removing
        .and_then(|path| path.file_name())
        .and_then(|n| n.to_str())
    {
        remove_if_same(&parent, tmp, removing_name, device, id, uid)?;
    }
    let same = |stat: &rustix::fs::Stat| stat.st_dev == device && Identity::of(stat) == id;
    let stat = match openat(&parent, name, DIRECTORY, Mode::empty()) {
        Ok(dir) => fstat(&dir).map_err(io::Error::from)?,
        Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => return Ok(()),
        Err(e) => return Err(io::Error::from(e).into()),
    };
    if !same(&stat) || stat.st_uid != uid || stat.st_mode as u32 & 0o077 != 0 {
        return Ok(());
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let moved = format!("{name}.removing-{}-{nanos}", std::process::id());
    rustix::fs::setxattr(
        physical,
        REMOVING_MARKER,
        moved.as_bytes(),
        rustix::fs::XattrFlags::empty(),
    )
    .map_err(io::Error::from)?;
    // The builder may have taken away the write access to its directory.
    match jdix_core::sealed::rename_noreplace(&parent, Path::new(name), &parent, Path::new(&moved))
    {
        // Another jdix found the same build in [share::Place]'s records or in these, and
        // has just moved the directory to remove it.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        moved => moved?,
    }
    let now =
        statat(&parent, moved.as_str(), AtFlags::SYMLINK_NOFOLLOW).map_err(io::Error::from)?;
    if !same(&now) {
        let _ = renameat_with(
            &parent,
            moved.as_str(),
            &parent,
            name,
            RenameFlags::NOREPLACE,
        );
        return Err(Invalid(format!(
            "{} changed while it was being removed",
            build.display()
        )));
    }
    #[cfg(test)]
    if std::mem::take(&mut *FAIL_REMOVE.lock().unwrap_or_else(|e| e.into_inner())) {
        return Err(io::Error::other("injected removal failure").into());
    }
    remove_tree(&tmp.join(moved))?;
    Ok(())
}

/// Open a directory without following a link at its path.
const DIRECTORY: rustix::fs::OFlags = rustix::fs::OFlags::RDONLY
    .union(rustix::fs::OFlags::DIRECTORY)
    .union(rustix::fs::OFlags::NOFOLLOW)
    .union(rustix::fs::OFlags::CLOEXEC);

/// Open `parent`, which must belong to root and be sticky or writable only
/// by root, so that only the owner and root can rename or remove an entry
/// there, as in `/private/tmp`.
fn trusted_parent(parent: &Path) -> Result<rustix::fd::OwnedFd, BuildError> {
    use rustix::fs::{Mode, fstat};
    let dir = rustix::fs::open(parent, DIRECTORY, Mode::empty()).map_err(io::Error::from)?;
    let stat = fstat(&dir).map_err(io::Error::from)?;
    let mode = stat.st_mode as u32;
    if stat.st_uid != 0 || (mode & 0o022 != 0 && mode & 0o1000 == 0) {
        return Err(Invalid(format!(
            "{} must belong to root and be sticky or writable only by root",
            parent.display()
        )));
    }
    Ok(dir)
}

/// Whether both are the same file or directory.
fn same(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}

/// Lock the private store directory `found` at `store`, which another build
/// may hold. Returns `None` once something else or nothing is at `store`.
/// The other build is done then, but a process it left running can hold the
/// lock on the removed directory for as long as it likes. So never wait for
/// the lock alone. `last_said` is when this build first waited or last said
/// that it does.
fn wait_for(
    store: &Path,
    found: &fs::Metadata,
    last_said: &mut Option<Instant>,
) -> io::Result<Option<FileLock>> {
    let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::DIRECTORY;
    let opened = fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits() as i32)
        .open(store);
    let current = || match store.symlink_metadata() {
        Ok(now) => Ok(same(&now, found)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    };
    let directory = match opened {
        Ok(directory) => directory,
        Err(_) if !current()? => return Ok(None),
        Err(e) => return Err(e),
    };
    // Open, so no other directory can get its inode while this waits.
    if !same(&directory.metadata()?, found) {
        return Ok(None);
    }
    // Shown until the wait is over, when progress is.
    let mut task = None;
    let mut told = false;
    let lock = loop {
        stop::check()?;
        match directory.try_lock() {
            Ok(()) => break Some(FileLock::held(directory)),
            Err(fs::TryLockError::WouldBlock) => (),
            Err(fs::TryLockError::Error(e)) if e.kind() == io::ErrorKind::Interrupted => (),
            Err(fs::TryLockError::Error(e)) => return Err(e),
        }
        if !current()? {
            break None;
        }
        let since = last_said.get_or_insert_with(Instant::now);
        if !told && since.elapsed() >= NOTICE {
            told = true;
            *since = Instant::now();
            task = say(&format!(
                "waiting for another build, or a process it left running, to release {0} \
                 (`lsof {0}` lists them and any other jdix that waits)",
                store.display()
            ));
        }
        thread::sleep(RETRY);
    };
    if let Some(task) = task {
        task.finish();
    }
    Ok(lock)
}

/// Show what a build waits for, with progress until the task is finished.
fn say(text: &str) -> Option<Task> {
    if progress::enabled() {
        return Some(Task::start(text));
    }
    if !progress::quiet() {
        tell(&format!("jdix: {text}"));
    }
    None
}

/// Write a line to stderr, but don't wait for long on a full one.
fn tell(line: &str) {
    let second = Timespec {
        tv_sec: 1,
        tv_nsec: 0,
    };
    let stderr = io::stderr();
    let mut fds = [PollFd::new(&stderr, PollFlags::OUT)];
    if poll(&mut fds, Some(&second)) == Ok(1) {
        let _ = writeln!(&stderr, "{line}");
    }
}

/// Create [ALIVE] in the first directory and lock it, to become the builder's standard
/// input. The others get the same file.
fn alive<'a>(records: impl IntoIterator<Item = &'a Path>) -> io::Result<fs::File> {
    let mut records = records.into_iter();
    let first = records.next().ok_or(io::ErrorKind::NotFound)?;
    let path = first.join(ALIVE);
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(&path)?;
    // Nothing else has it open yet.
    file.try_lock().map_err(io::Error::from)?;
    for other in records {
        fs::hard_link(&path, other.join(ALIVE))?;
    }
    Ok(file)
}

/// Whether the private store directory `left`, which the caller has locked
/// and found left by a build that did not finish, can be removed with the
/// build directory it created: no process of that build can still run. The
/// executor that held the lock is gone, but nothing stopped its builder,
/// which could still write to the same paths in a new build. It cannot run
/// if [STATE] is still [PENDING], as the build never got to start it.
/// Otherwise [STATE] must be [STARTED] and both records there, and both
/// must hold: [ALIVE] is no longer locked, so no process keeps the
/// builder's standard input, and the process group in [BUILDER] is empty.
/// Missing records, as an interrupted removal leaves, are inconclusive. A
/// process that left the group and closed its standard input survives both
/// checks, as it survives a build that finished; see the crate's README. To
/// catch the common case of such a daemon, no process of this user may
/// mention either directory in its arguments. Anything inconclusive leaves
/// both in place.
fn stale(left: &Left, uid: u32) -> Result<bool, BuildError> {
    let physical = &left.physical;
    let mut version = [0; 8];
    match rustix::fs::lgetxattr(physical, MARKER, &mut version) {
        Ok(len) if version[..len] == *VERSION => (),
        _ => return Ok(false),
    }
    let entry = |name: &str| match physical.join(name).symlink_metadata() {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    };
    let mut state = [0; 16];
    let state = match rustix::fs::lgetxattr(physical, STATE, &mut state) {
        Ok(len) => &state[..len],
        Err(_) => return Ok(false),
    };
    match (state, entry(ALIVE)?, entry(BUILDER)?) {
        // The builder was never spawned.
        (PENDING, ..) => (),
        (STARTED, Some(alive), Some(builder)) => {
            let file = |meta: &fs::Metadata| meta.is_file() && meta.uid() == uid;
            if !file(&alive) || !file(&builder) || builder.len() > 32 {
                return Ok(false);
            }
            // Released by every process that kept the descriptor.
            let lock = fs::File::open(physical.join(ALIVE))?;
            if lock.try_lock().is_err() {
                return Ok(false);
            }
            // This process's own description, not the builder's: released
            // explicitly, so a concurrent fork can't keep it.
            let _probe = FileLock::held(lock);
            let text = fs::read_to_string(physical.join(BUILDER))?;
            let Some(group) = text
                .trim_end()
                .parse::<i32>()
                .ok()
                .filter(|&pid| pid > 1)
                .and_then(Pid::from_raw)
            else {
                return Ok(false);
            };
            if !group_gone(rustix::process::test_kill_process_group(group)) {
                return Ok(false);
            }
        }
        _ => return Ok(false),
    }
    Ok(!mentioned(&left.paths(), uid)?)
}

/// Whether signal 0 to a process group showed it empty. Only `ESRCH` does:
/// success, `EPERM` for a group another user's processes reuse, or any
/// other error counts as running.
fn group_gone(signalled: rustix::io::Result<()>) -> bool {
    signalled == Err(rustix::io::Errno::SRCH)
}

/// Whether a process of `uid` mentions one of `paths` in its arguments,
/// as a daemon a builder started usually does. `pgrep` failing counts as
/// a match.
fn mentioned(paths: &[PathBuf], uid: u32) -> io::Result<bool> {
    let mut pattern = String::new();
    for path in paths {
        let text = path
            .to_str()
            .filter(|text| {
                text.bytes()
                    .all(|b| b"/_-.".contains(&b) || b.is_ascii_alphanumeric())
            })
            .ok_or_else(|| io::Error::other(format!("unexpected path {}", path.display())))?;
        if !pattern.is_empty() {
            pattern.push('|');
        }
        pattern.push_str(&text.replace('.', "\\."));
    }
    let status = Command::new("/usr/bin/pgrep")
        .env_clear()
        .args(["-U", &uid.to_string(), "-f", &pattern])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    // 1: no process matched.
    Ok(status.code() != Some(1))
}

/// Create `name` in `parent` as a new directory of `uid`, mode 0700, and
/// never adopt one that is already there. The builder and the cleanup use
/// its path, so check through descriptors that nobody else can replace it:
/// `parent` must be a root-owned directory that only its owner can write or
/// that is sticky, as `/private/tmp` is, so only `uid` and root can rename
/// or remove entries `uid` owns there, and the new directory must be `uid`'s
/// with no access for anyone else. Nothing below it can then be swapped
/// either. Returns its identity, or `None` when something this user's
/// executor did not make holds the name: anything but a private directory
/// of `uid`, such as another user's directory, a link or a directory others
/// can enter. That is left untouched, for the caller to use another name.
fn create_private(parent: &Path, name: &str, uid: u32) -> Result<Option<Identity>, BuildError> {
    use rustix::fs::{AtFlags, FileType, Mode, fstat, mkdirat, openat, statat};
    let path = parent.join(name);
    let dir = trusted_parent(parent)?;
    match mkdirat(&dir, name, Mode::from_raw_mode(0o700)) {
        Ok(()) => (),
        Err(rustix::io::Errno::EXIST) => {
            // Name what is there, without following or touching it.
            let found = match statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(found) => found,
                // Gone again: try another name all the same.
                Err(rustix::io::Errno::NOENT) => return Ok(None),
                Err(e) => return Err(io::Error::from(e).into()),
            };
            let kind = FileType::from_raw_mode(found.st_mode as _);
            if kind != FileType::Directory
                || found.st_uid != uid
                || found.st_mode as u32 & 0o077 != 0
            {
                return Ok(None);
            }
            return Err(Invalid(format!(
                "{} already exists. A build that did not finish may have left it: make \
                 sure none of its processes still run, then remove it.",
                path.display()
            )));
        }
        Err(e) => return Err(io::Error::from(e).into()),
    }
    let checked = openat(&dir, name, DIRECTORY, Mode::empty())
        .and_then(|created| fstat(&created))
        .map_err(|e| BuildError::from(io::Error::from(e)))
        .and_then(|stat| {
            if stat.st_uid != uid || stat.st_mode as u32 & 0o077 != 0 {
                return Err(Invalid(format!(
                    "{} is not a private directory of this user",
                    path.display()
                )));
            }
            Ok(Identity::of(&stat))
        });
    if checked.is_err() {
        // Remove what this call made, so that it does not block the next
        // build. Only an empty directory goes, and in a sticky parent only
        // this user's.
        let _ = rustix::fs::unlinkat(&dir, name, AtFlags::REMOVEDIR);
    }
    checked.map(Some)
}

/// `len` characters of `chars`, from the kernel's random number generator,
/// so that another user cannot guess them.
fn random_name(chars: &[u8], len: usize) -> io::Result<String> {
    // Drop bytes past the last whole multiple of the alphabet, so that
    // every character is equally likely.
    let limit = 256 - 256 % chars.len();
    let mut random = fs::File::open("/dev/urandom")?;
    let mut name = String::with_capacity(len);
    let mut byte = [0];
    while name.len() < len {
        random.read_exact(&mut byte)?;
        let byte = usize::from(byte[0]);
        if byte < limit {
            name.push(char::from(chars[byte % chars.len()]));
        }
    }
    Ok(name)
}

/// Five characters of [STORE_CHARS] no other user can predict, with at
/// least one of `e`, `o`, `t` and `u`, which Nix's base-32 hashes never
/// contain. A fallback name is then never another derivation's own, so one
/// that a build that did not finish leaves cannot block a derivation whose
/// own name is free: 36^5 - 32^5, about 27 million names.
fn fallback_store_name() -> io::Result<String> {
    loop {
        let name = random_name(STORE_CHARS, 5)?;
        if name.bytes().any(|b| !super::NIX32.contains(&b)) {
            return Ok(name);
        }
    }
}

/// A build directory name no other user can predict, as long as the
/// derivation's own one, see [BUILD].
fn fallback_build_name() -> io::Result<String> {
    Ok(format!("{BUILD}{}", random_name(b"0123456789abcdef", 32)?))
}

/// Sets its flag when dropped.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Copy a build log to stderr until every writer has exited, or until
/// `stop` once the builder has, when a process that left its group holds
/// the pipe open or the caller's stderr is full. `stop` is checked between
/// writes, not during one. A failed write drops the rest rather than stall
/// the builder. `watch` sees all that is read.
fn forward(log: io::PipeReader, stop: &AtomicBool, watch: &mut impl FnMut(&[u8])) {
    let mut buffer = [0; 8192];
    while wait(&log, PollFlags::IN, stop) {
        let read = match (&log).read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        watch(&buffer[..read]);
        for chunk in buffer[..read].chunks(512) {
            if !wait(io::stderr(), PollFlags::OUT, stop) || io::stderr().write_all(chunk).is_err() {
                return;
            }
        }
    }
}

/// Why the builder of a fixed output may have failed, see the network rules of
/// the sandbox. A download it can't make rarely says so itself.
const NETWORK_HINT: &str = "jdix: on macOS, this builder only gets IPv4 TCP connections to other \
     machines: a download over IPv6 or UDP, or from this machine, fails";

/// For a build that failed after it could not list the store directory it shares.
fn listing_hint(store: &Path) -> String {
    format!(
        "jdix: this build shares {} with others and may not list it. If that is why it failed, \
         build it with {}=false",
        store.display(),
        share::SETTING
    )
}

/// Report the builder's output as log lines until it ends or `stop` is set. `watch` sees
/// all that is read.
fn report(
    log: io::PipeReader,
    stop: &AtomicBool,
    logger: &progress::Logger,
    watch: &mut impl FnMut(&[u8]),
) {
    let mut buffer = [0; 8192];
    let mut line = super::log::LineBuffer::default();
    while wait(&log, PollFlags::IN, stop) {
        let read = match (&log).read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        watch(&buffer[..read]);
        line.push(&buffer[..read], |text| logger.log(text));
    }
    line.finish(|text| logger.log(text));
}

/// Wait until `fd` is ready for `events`, checking `stop` every 100 ms.
/// Returns false once `stop` is set or polling fails.
fn wait(fd: impl AsFd, events: PollFlags, stop: &AtomicBool) -> bool {
    let wait = Timespec {
        tv_sec: 0,
        tv_nsec: 100_000_000,
    };
    while !stop.load(Ordering::Relaxed) {
        match poll(&mut [PollFd::new(&fd, events)], Some(&wait)) {
            Ok(0) | Err(rustix::io::Errno::INTR) => continue,
            Ok(_) => return true,
            Err(_) => return false,
        }
    }
    false
}
