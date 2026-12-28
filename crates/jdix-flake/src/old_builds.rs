//! Collection of the directories in `<root>/local` that are of local builds nobody
//! needs any more. Only jdix uses them: to reopen a build without building it, and to
//! take its finished downloads for the next one. Without one, a program that was built
//! still runs, but going back to that build can need a rebuild or a download.
//!
//! A build stays as long as the prefix with its output does. Beyond that, [collect]
//! keeps the last build that each output of a project used, and each one that doesn't
//! say which project it is for, as it can be the last one. [auto_collect] keeps every
//! build that was used lately.
//!
//! The directory in which the inputs of a development shell were built counts as a
//! build of that shell. A shell that was set up doesn't need it, but noting its use
//! there says which one was used last.
//!
//! What an evaluation built to read it, see [crate::imports], is no build of a project:
//! only [auto_collect] deletes that, and nothing stays because of it.
//!
//! Every version of jdix holds the runtime lock while it uses such a directory, so
//! collection renames one away only under that lock, and deletes it later. A killed
//! collection leaves a renamed directory, which the next one of any version removes. If
//! `local` is on a file system of its own, only 1.7.0 and later find it there.
use crate::realise::{Local, MARKER, Marker, OPENED, RECEIPT, Runtime, remove_tree};
use crate::store::{self, AutoGcPolicy, Garbage, prefixes, store_lock};
use crate::waiting::Patience;
use crate::{Error, Reporter, Result, imports, projects};
use jdix_core::FileLock;
use jdix_nix_build::{BuildError, LocalBuildReceipt};
use rustix::fs::{AtFlags, FileType, FlockOperation, Mode, OFlags};
use rustix::io::Errno;
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// How long a build stays that doesn't say reliably when it was used, or that is of a
/// remote flake.
pub const UNKNOWN_STAYS: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// How many builds to delete at once. Each has a file descriptor until it is gone, and
/// a process can have as few as 256.
const GROUP: usize = 64;
/// The start of the name of the directory for a development shell. After it comes the
/// digest of the path of the shell's derivation.
pub(crate) const SHELL: &str = "shell-";
/// In the root: when [auto_collect] last looked. Not empty after [Due::Late].
const STAMP: &str = "gc.builds";

struct Build {
    /// The name of its directory.
    name: String,
    dir: PathBuf,
    finished: bool,
    /// Whether a prefix with its output stays.
    live: bool,
    /// Whether a link or a running program uses that prefix.
    in_use: bool,
    /// Whether it has no note of any use, as jdix 1.5 and earlier leave it.
    unrecorded: bool,
    /// Whether what it says can't be relied on: it has a receipt of a later version, or
    /// a time that is still to come.
    doubtful: bool,
    /// Whether it has a time that is still to come.
    ahead: bool,
    /// When each output of a project used it last, by the name of the note.
    notes: BTreeMap<String, SystemTime>,
    /// When anything did, as far as any file says.
    used: SystemTime,
    /// When its directory was changed.
    modified: SystemTime,
    /// When a collection last found it in use, or found it first.
    seen: Option<SystemTime>,
}

impl Build {
    fn unknown(&self) -> bool {
        self.unrecorded || self.doubtful
    }

    /// Whether nothing used it for `time`. One that is unknown counts from when a
    /// collection first found it.
    fn unused_for(&self, time: Duration, now: SystemTime) -> bool {
        let last = match self.seen {
            None if self.unknown() => return false,
            seen => seen.map_or(self.used, |seen| seen.max(self.used)),
        };
        now.duration_since(last).is_ok_and(|unused| unused >= time)
    }
}

/// "1 old local build" and so on, for a message.
pub fn count(builds: usize) -> String {
    let s = if builds == 1 { "" } else { "s" };
    format!("{builds} old local build{s}")
}

/// What [garbage] found.
#[derive(Debug, Default)]
pub struct Plan {
    old: BTreeSet<PathBuf>,
    unrecorded: BTreeSet<PathBuf>,
    unidentified: BTreeSet<PathBuf>,
}

impl Plan {
    /// The directories that look like those of builds, but that jdix didn't make, or
    /// can't look into. It never deletes them.
    pub fn unidentified(&self) -> impl Iterator<Item = &Path> {
        self.unidentified.iter().map(PathBuf::as_path)
    }

    /// The directories of builds that stay only because jdix 1.5 or earlier made them,
    /// which doesn't say for which project. Only the automatic collection deletes them.
    pub fn unrecorded(&self) -> impl Iterator<Item = &Path> {
        self.unrecorded.iter().map(PathBuf::as_path)
    }

    /// The directories of the old builds, in order.
    pub fn paths(&self) -> impl Iterator<Item = &Path> {
        self.old.iter().map(PathBuf::as_path)
    }
}

/// What [collect] deleted.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct Collected {
    pub deleted: usize,
    /// On disk, as [Freed] counts.
    pub freed_bytes: u64,
    pub triggered_by_low_space: bool,
    /// Why something could not be deleted. The next collection tries again.
    pub errors: Vec<Error>,
    /// Whether an automatic one should have been a day ago.
    pub(crate) late: bool,
}

/// The old local builds in `root`, once the prefixes in `dead` are gone. None if
/// a build or a collection is running. An error if a file that says what is needed
/// can't be read. Changes nothing.
pub fn garbage(root: &Path, dead: &[Garbage]) -> Result<Option<Plan>> {
    if !is_there(root)? {
        return Ok(Some(Plan::default()));
    }
    let Some(_locks) = lock(root, FlockOperation::NonBlockingLockShared, None)? else {
        return Ok(None);
    };
    plan(root, dead).map(Some)
}

/// A turn at the local builds: nobody else builds while this is there.
#[derive(Debug)]
pub struct Turn {
    _runtime: FileLock,
}

impl Turn {
    /// Wait up to `limit` for the builds and collections that are running, and tell
    /// `report` if that takes longer than a moment. None if it was too long, or without
    /// local builds. Take it before [store::garbage], which locks prefixes that a build
    /// can be waiting for.
    pub fn wait(root: &Path, limit: Duration, report: &dyn Reporter) -> Result<Option<Self>> {
        if !is_there(root)? || !root.join("runtime").is_dir() {
            return Ok(None);
        }
        let patience = Patience::new(limit, "", report);
        // Also the store lock, which [store::garbage] waits for next. Another collection
        // that has it should be done before builds have to wait for this one.
        let locks = lock(
            root,
            FlockOperation::NonBlockingLockExclusive,
            Some(&patience),
        )?;
        Ok(locks.map(|locks| Self {
            _runtime: locks._runtime,
        }))
    }

    /// [garbage], which finds nobody running now.
    pub fn garbage(&self, root: &Path, dead: &[Garbage]) -> Result<Plan> {
        if !is_there(root)? {
            return Ok(Plan::default());
        }
        let _store = store_lock(root, FlockOperation::LockShared)?;
        plan(root, dead)
    }
}

/// The caller has the locks.
fn plan(root: &Path, dead: &[Garbage]) -> Result<Plan> {
    let now = SystemTime::now();
    let dead = |dir: &Path| dead.iter().any(|garbage| garbage.dir == dir);
    let builds = list(root, now, |dir| {
        let stays = !dead(dir);
        (stays, stays)
    })?;
    let old = old(&builds, now).into_iter().map(|b| b.dir.clone());
    let unrecorded = builds.iter().filter(|b| b.unrecorded && !b.live);
    let mut unidentified = entries(root, is_build)?;
    unidentified.retain(|entry| !entry.made);
    Ok(Plan {
        old: old.collect(),
        unrecorded: unrecorded.map(|b| b.dir.clone()).collect(),
        unidentified: unidentified.into_iter().map(|entry| entry.dir).collect(),
    })
}

/// Delete the builds in `plan` that are still old, until `max` bytes are freed, and
/// note which others are in use. Call it after deleting prefixes. None if a build or a
/// collection is running. An error if a file that says what is needed can't be read:
/// then nothing is deleted.
///
/// Nothing else in this crate deletes local builds unless
/// [Session::collect_old_builds](crate::realise::Session::collect_old_builds) asks for it.
pub fn collect(root: &Path, plan: &Plan, max: Option<u64>) -> Result<Option<Collected>> {
    collect_with(root, plan, max, None)
}

/// [collect], waiting up to `limit` in all for builds and collections that are running, and
/// telling `report` if that takes longer than a moment. The caller must not have a
/// [Turn] or the [Garbage] of prefixes any more.
pub fn collect_within(
    root: &Path,
    plan: &Plan,
    max: Option<u64>,
    limit: Duration,
    report: &dyn Reporter,
) -> Result<Option<Collected>> {
    let patience = Patience::new(limit, "", report);
    collect_with(root, plan, max, Some(&patience))
}

fn collect_with(
    root: &Path,
    plan: &Plan,
    max: Option<u64>,
    patience: Option<&Patience<'_>>,
) -> Result<Option<Collected>> {
    if !is_there(root)? {
        return Ok(Some(Collected::default()));
    }
    let Some(locks) = lock(root, FlockOperation::NonBlockingLockExclusive, patience)? else {
        return Ok(None);
    };
    let mut collected = Collected::default();
    let find = || {
        let now = SystemTime::now();
        let builds = list(root, now, |_| (true, true))?;
        let mut old = names(&old(&builds, now));
        old.retain(|(_, dir)| plan.old.contains(dir));
        Ok((builds, old, now))
    };
    let left = |freed| max.map(|max| max.saturating_sub(freed));
    delete(
        root,
        (locks, patience),
        &left,
        usize::MAX,
        &mut collected,
        (&find, &|_| {}),
    )?;
    Ok(Some(collected))
}

/// Delete the builds that nothing used for the time that `policy` says, if it is time
/// to look again, or the oldest ones while there is little free space. Does nothing
/// while a build or a collection is running. `available` measures the free space, after
/// so many bytes were freed. It has `patience` only if it should have looked a day ago.
pub(crate) fn auto_collect(
    root: &Path,
    policy: &AutoGcPolicy,
    now: SystemTime,
    available: &dyn Fn(u64) -> Option<u64>,
    patience: Option<&Patience<'_>>,
) -> Result<Collected> {
    let mut collected = Collected::default();
    let start = Instant::now();
    if !policy.enabled {
        return Ok(collected);
    }
    let low = || store::missing_space(policy, available(0)?);
    if (low().is_none() && due(root, policy, now) == Due::NotYet) || !is_there(root)? {
        return Ok(collected);
    }
    collected.late = is_late(root, policy, now);
    let patience = patience.filter(|_| collected.late);
    let Some(locks) = lock(root, FlockOperation::NonBlockingLockExclusive, patience)? else {
        return Ok(collected);
    };
    // Another process can have done it while this one waited, or note a use meanwhile.
    let time = || now + start.elapsed();
    let (missing, due) = (low(), due(root, policy, time()));
    if missing.is_none() && due == Due::NotYet {
        return Ok(collected);
    }
    collected.triggered_by_low_space = missing.is_some();
    let grace = Duration::from_secs(policy.grace_secs);
    let closed = RefCell::new(BTreeMap::new());
    let find = || {
        let now = time();
        let rooted = store::rooted(root)?;
        // The prefixes went first. The build of any that is still there stays.
        let mut builds = list(root, now, |dir| {
            (true, rooted.iter().any(|rooted| rooted == dir))
        })?;
        builds.extend(evaluated(root, now, &mut closed.borrow_mut())?);
        let last = Last::of(&builds);
        let mut old: Vec<_> = (builds.iter().filter(|build| !build.live))
            .filter(|build| {
                let sane = matches!(due, Due::NotYet | Due::Now);
                // Deleting it elsewhere gives no space where it is measured.
                match missing.is_some() && store::is_beside(root, &build.dir) {
                    true if !build.doubtful => true,
                    false if !build.unknown() => due == Due::Now && build.unused_for(grace, now),
                    _ => sane && build.unused_for(grace.max(UNKNOWN_STAYS), now),
                }
            })
            .collect();
        // The last one of each output goes last, and with it each that can be one.
        old.sort_by_key(|build| (build.unrecorded || last.is(build), build.used, &build.dir));
        let old = names(&old);
        Ok((builds, old, now))
    };
    let most = match missing {
        Some(_) => usize::MAX,
        None => policy.max_deletions,
    };
    // What a build frees is only an estimate, so the free space decides.
    let left = |freed| {
        let missing = missing?;
        Some(match available(freed) {
            Some(available) => store::space_goal(policy).saturating_sub(available),
            None => missing.saturating_sub(freed),
        })
    };
    let locks = match missing {
        None => Some(locks),
        // What no build needs goes before any build. The search below looks at all again.
        Some(_) => {
            drop(locks);
            delete_inputs(root, patience, &mut collected);
            match lock(root, FlockOperation::NonBlockingLockExclusive, patience) {
                Ok(locks) => locks,
                // What was freed so far still counts.
                Err(err) => {
                    collected.errors.push(err);
                    None
                }
            }
        }
    };
    let Some(locks) = locks else {
        return Ok(collected);
    };
    let between = |collected: &mut Collected| {
        if missing.is_some() {
            delete_inputs(root, patience, collected);
        }
    };
    let deleted = delete(
        root,
        (locks, patience),
        &left,
        most,
        &mut collected,
        (&find, &between),
    );
    if deleted.is_ok() {
        delete_inputs(root, patience, &mut collected);
    }
    collected.errors.extend(closed.take().into_values());
    if due != Due::NotYet {
        // Without it, the next command looks again.
        let _ = stamp(root, time(), due);
    }
    match deleted {
        // With little space it looks more often, but says this only once in a while.
        Err(_) if due == Due::NotYet => {}
        deleted => deleted?,
    }
    Ok(collected)
}

/// Delete the shared inputs that no build uses any more, unless another command has the
/// lock by now. Then the next collection does it.
fn delete_inputs(root: &Path, patience: Option<&Patience<'_>>, collected: &mut Collected) {
    let mut errors = Vec::new();
    let detached = match lock(root, FlockOperation::NonBlockingLockExclusive, patience) {
        Ok(Some(_locks)) => crate::shared_inputs::detach_unused(root, &mut errors),
        Ok(None) => return,
        Err(err) => Err(err),
    };
    let detached = detached.unwrap_or_else(|err| {
        errors.push(err);
        Vec::new()
    });
    for (dir, _lock) in detached {
        let mut freed = Freed::default();
        freed.add(&dir);
        match remove_tree(&dir) {
            Ok(()) => collected.freed_bytes += freed.bytes(),
            Err(err) => errors.push(Error::msg(format!(
                "cannot delete {}: {err}",
                dir.display()
            ))),
        }
    }
    // With little space this runs more than once, and can fail for the same reason.
    for err in errors {
        let said = |old: &Error| old.to_string() == err.to_string();
        if !collected.errors.iter().any(said) {
            collected.errors.push(err);
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Due {
    NotYet,
    /// Only look, because this is the first time.
    First,
    /// Only look. The last time is so long ago that the clock can have been changed.
    /// If the next time is as late, nobody runs jdix more often.
    Late,
    Now,
}

fn due(root: &Path, policy: &AutoGcPolicy, now: SystemTime) -> Due {
    let Ok(meta) = root.join(STAMP).symlink_metadata() else {
        return Due::First;
    };
    let passed = meta.modified().ok().map(|last| now.duration_since(last));
    let Some(Ok(passed)) = passed else {
        return Due::First;
    };
    if passed.as_secs() < policy.interval_secs {
        Due::NotYet
    } else if passed >= UNKNOWN_STAYS && meta.len() == 0 {
        Due::Late
    } else {
        Due::Now
    }
}

/// Whether the last look was a day longer ago than it should be.
fn is_late(root: &Path, policy: &AutoGcPolicy, now: SystemTime) -> bool {
    let last = || root.join(STAMP).symlink_metadata().ok()?.modified().ok();
    let passed = last().and_then(|last| now.duration_since(last).ok());
    passed.is_some_and(|passed| passed.as_secs() >= policy.interval_secs.saturating_add(86_400))
}

fn stamp(root: &Path, now: SystemTime, due: Due) -> io::Result<()> {
    let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
    let file = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(flags.bits() as i32)
        .open(root.join(STAMP))?;
    file.set_len(u64::from(due == Due::Late))?;
    file.set_modified(now)
}

fn is_there(root: &Path) -> Result<bool> {
    is_dir(&root.join("local"))
}

/// In the order that builds take them, and given up the other way round.
struct Locks {
    _store: FileLock,
    _runtime: FileLock,
}

/// Both locks, `store` being one that does not wait. With `patience`, wait for them, but
/// never for the second one with the first one taken: builds would wait, too.
fn lock(
    root: &Path,
    store: FlockOperation,
    patience: Option<&Patience<'_>>,
) -> Result<Option<Locks>> {
    loop {
        let Some(runtime) = Runtime::lock_within(root, patience)? else {
            return Ok(None);
        };
        match store_lock(root, store) {
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => drop(runtime),
            store => {
                return Ok(Some(Locks {
                    _store: store?,
                    _runtime: runtime,
                }));
            }
        }
        let Some(patience) = patience else {
            return Ok(None);
        };
        // Only until it is free. Builds take the other one first.
        if (patience.exclusive(store::store_lock_file(root)?)?).is_none() {
            return Ok(None);
        }
    }
}

/// The names and directories of `builds`.
fn names(builds: &[&Build]) -> Vec<(String, PathBuf)> {
    let names = builds.iter().map(|b| (b.name.clone(), b.dir.clone()));
    names.collect()
}

/// The builds there are, the old ones among them, and when that was so.
type Found = (Vec<Build>, Vec<(String, PathBuf)>, SystemTime);
type Find<'a> = &'a dyn Fn() -> Result<Found>;

/// Delete the old builds that `find` finds, `most` at most, and note which others are in
/// use. `left` says how many bytes are still to be freed after so many were, or None
/// without a limit. An error if the first look fails.
///
/// It gives up `locks` while it deletes a group of builds, and then looks again. `between`
/// can delete more meanwhile.
fn delete(
    root: &Path,
    (mut locks, patience): (Locks, Option<&Patience<'_>>),
    left: &dyn Fn(u64) -> Option<u64>,
    mut most: usize,
    collected: &mut Collected,
    (find, between): (Find<'_>, &dyn Fn(&mut Collected)),
) -> Result<()> {
    let mut tried = BTreeSet::new();
    loop {
        let (builds, mut old, now) = match find() {
            Err(err) if !tried.is_empty() => {
                collected.errors.push(err);
                return Ok(());
            }
            found => found?,
        };
        if tried.is_empty() {
            for build in &builds {
                if !old.iter().any(|(_, dir)| *dir == build.dir) {
                    // Without a note it only stays longer.
                    let _ = keep(build, now);
                }
            }
        }
        old.retain(|(_, dir)| !tried.contains(dir));
        let group = &old[..old.len().min(GROUP).min(most)];
        let done = delete_group(root, locks, group, left(collected.freed_bytes), collected);
        most -= done;
        tried.extend(group[..done].iter().map(|(_, dir)| dir.clone()));
        if done == old.len() || most == 0 || left(collected.freed_bytes) == Some(0) {
            return Ok(());
        }
        between(collected);
        locks = match lock(root, FlockOperation::NonBlockingLockExclusive, patience) {
            Ok(Some(locks)) => locks,
            Ok(None) => {
                let left = old.len() - done;
                collected.errors.push(Error::msg(format!(
                    "{} left, because another jdix uses local builds now",
                    count(left)
                )));
                return Ok(());
            }
            Err(err) => {
                collected.errors.push(err);
                return Ok(());
            }
        };
    }
}

/// Delete `group` until about `max` bytes are freed. How many of it that took.
fn delete_group(
    root: &Path,
    locks: Locks,
    group: &[(String, PathBuf)],
    max: Option<u64>,
    collected: &mut Collected,
) -> usize {
    let failed = |dir: &Path, err: &dyn std::fmt::Display| {
        Error::msg(format!("cannot delete {}: {err}", dir.display()))
    };
    let mut freed = Freed::default();
    let mut detached = Vec::new();
    let mut done = 0;
    for (name, dir) in group {
        if max.is_some_and(|max| freed.bytes() >= max) {
            break;
        }
        done += 1;
        match detach(root, name, dir) {
            Ok(there) => {
                // Counting can take long, and builds wait for the lock. So this counts now
                // only if it has to.
                if let (Some((dir, _)), Some(_)) = (&there, max) {
                    freed.add(dir);
                }
                detached.extend(there);
            }
            Err(err) => collected.errors.push(failed(dir, &err)),
        }
    }
    drop(locks);
    let mut left = Freed::default();
    for (dir, _lock) in &detached {
        if max.is_none() {
            freed.add(dir);
        }
        match remove_tree(dir) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => {
                left.add(dir);
                collected.errors.push(failed(dir, &err));
            }
            _ => collected.deleted += 1,
        }
        crate::share::step("deleted a build");
    }
    collected.freed_bytes += freed.bytes().saturating_sub(left.bytes());
    done
}

/// Move the build `name` in `dir` out of the way, so that no other command finds it, and
/// forget it. The lock is held until it is deleted.
fn detach(root: &Path, name: &str, dir: &Path) -> Result<Option<(PathBuf, FileLock)>> {
    let Some(opened) = open(dir)? else {
        return Ok(None);
    };
    rustix::fs::flock(&opened, FlockOperation::NonBlockingLockExclusive)
        .map_err(io::Error::from)?;
    let lock = FileLock::held(opened);
    // Another program can have put its own directory there since the builds were listed.
    if !has_sign(lock.file())? {
        return Ok(None);
    }
    let Some(detached) = store::detach_prefix(root, dir, lock.file())? else {
        return Ok(None);
    };
    crate::share::step("detached a build");
    // Without its directory, the record only takes space.
    let _ = match imports::is_import(name) {
        true => imports::forget(root, name, &detached),
        false => forget(root, name).map(drop),
    };
    crate::share::step("forgot a build");
    Ok(Some((detached, lock)))
}

/// Open a directory once, so that what is checked is also what is changed. None if there is
/// no directory, also if there is a link to one.
fn open(dir: &Path) -> io::Result<Option<File>> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    match rustix::fs::open(dir, flags, Mode::empty()) {
        Ok(dir) => Ok(Some(dir.into())),
        Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// Whether jdix made the opened directory `dir`, see [entries].
fn has_sign(dir: &File) -> io::Result<bool> {
    let state = jdix_store::state_directory(Path::new("store"))?;
    match rustix::fs::statat(dir, &state, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(FileType::from_raw_mode(stat.st_mode).is_dir()),
        Err(Errno::NOENT) => Ok(false),
        Err(err) => Err(err.into()),
    }
}

/// Whether a new build can take the path `dir`: there is nothing, or a directory of
/// jdix that no command needs. The caller holds the runtime lock, without which none
/// starts to need it.
pub(crate) fn is_replaceable(dir: &Path) -> bool {
    let opened = match open(dir) {
        Ok(Some(opened)) => opened,
        // Also false for a file or a link, and for what can't be read.
        _ => {
            return matches!(dir.symlink_metadata(), Err(err) if err.kind() == io::ErrorKind::NotFound);
        }
    };
    // One that was killed at the start has no sign yet, but nothing else either.
    let is_empty = || {
        dir.read_dir()
            .is_ok_and(|mut entries| entries.next().is_none())
    };
    // Where locks don't work, no command has one.
    let lock = rustix::fs::flock(&opened, FlockOperation::NonBlockingLockExclusive);
    let free = lock != Err(Errno::WOULDBLOCK);
    let replaceable = free && (has_sign(&opened).unwrap_or(false) || is_empty());
    if lock.is_ok() {
        // Closing it is not enough: a process that another thread is just starting can
        // still have it, and the next check would take the directory for one in use.
        drop(FileLock::held(opened));
    }
    replaceable
}

/// Delete `dir`, which [is_replaceable], or do nothing if it is not there. It is renamed
/// first: what is left after a kill is neither in the way nor taken for another program's,
/// and the next collection deletes it, see [store::detach_prefix]. The caller holds the
/// runtime lock.
pub(crate) fn remove(root: &Path, dir: &Path) -> Result<()> {
    let Some(opened) = open(dir)? else {
        return Ok(());
    };
    // Held until it is deleted, so that no collection does that at the same time. Where
    // locks don't work, none is needed, as in [is_replaceable].
    let lock = match rustix::fs::flock(&opened, FlockOperation::NonBlockingLockExclusive) {
        Err(Errno::WOULDBLOCK) => {
            return Err(Error::msg(format!("{} is in use", dir.display())));
        }
        // Given up explicitly, whichever program another thread starts now.
        lock => lock.is_ok().then(|| opened.try_clone()).transpose()?,
    };
    let _lock = lock.map(FileLock::held);
    if let Some(detached) = store::detach_prefix(root, dir, &opened)? {
        crate::share::step("detached an import");
        remove_tree(&detached)?;
    } else if crate::fs::is_there(dir)? {
        return Err(Error::msg(format!(
            "another directory took the place of {}",
            dir.display()
        )));
    }
    Ok(())
}

/// The opened directory `dir`, if jdix made it and so may write there.
pub(crate) fn build(dir: &Path) -> Option<File> {
    let opened = open(dir).ok().flatten()?;
    has_sign(&opened).unwrap_or(false).then_some(opened)
}

/// Remove the record of the build `name`. The caller holds the runtime lock.
fn forget(root: &Path, name: &str) -> Result<bool> {
    Runtime::remove_in(root, &format!("local:{name}"))
}

/// Do what a collection that was killed had left to do for the renamed directory
/// at `path`, before that is deleted. False if this has to wait for another command.
/// [detach] checked it before it got that name, which only jdix uses.
pub(crate) fn finish(root: &Path, path: &Path) -> bool {
    let file_name = path.file_name().unwrap_or_default().to_string_lossy();
    let Some(renamed) = file_name.strip_prefix(store::DETACHED_PREFIX) else {
        return true;
    };
    // Without the process and the number that [store::detach_prefix] added.
    let import = (renamed.rsplitn(3, '-').nth(2)).filter(|name| imports::is_import(name));
    let build = renamed.split('-').next();
    let build = build.filter(|name| projects::is_digest(name));
    let Some(name) = import.or(build) else {
        return true;
    };
    let _runtime = match Runtime::try_lock(root) {
        Ok(Some(lock)) => lock,
        Ok(None) => return false,
        // Then there is no record either.
        Err(_) => return true,
    };
    if import.is_some() {
        // Records of a directory that was made again are still good.
        let gone = root.join("local").join(name).symlink_metadata();
        if gone.is_err_and(|err| err.kind() == io::ErrorKind::NotFound) {
            let _ = imports::forget(root, name, path);
        }
        return true;
    }
    // It can have been built again.
    let gone = root.join("local").join(name).symlink_metadata();
    if gone.is_err_and(|err| err.kind() == io::ErrorKind::NotFound) {
        let _ = forget(root, name);
    }
    true
}

/// Note what later collections can't see any more: that `build` is in use now, or was
/// found now, and when an earlier version used it.
fn keep(build: &Build, now: SystemTime) -> io::Result<()> {
    // Then the clock can be wrong now, and every date from it.
    if build.ahead {
        return Ok(());
    }
    let first = build.unknown() && build.seen.is_none();
    let note = build.in_use || first;
    if !note && build.used <= build.modified {
        return Ok(());
    }
    // As in [detach], it can be another one by now.
    let Some(dir) = open(&build.dir)? else {
        return Ok(());
    };
    if !has_sign(&dir)? {
        return Ok(());
    }
    if note {
        projects::see(&dir, now)?;
    }
    // A new note changes this time.
    dir.set_modified(build.used)
}

/// A prefix, and what its marker says.
struct Kept {
    id: String,
    /// None while another command is still making it.
    marker: Option<(String, SystemTime)>,
    stays: bool,
    in_use: bool,
}

fn unreadable(path: &Path, err: impl std::fmt::Display) -> Error {
    Error::msg(format!("cannot read {}: {err}", path.display()))
}

/// The local builds in `root`. `state` says of the directory of each prefix whether it
/// stays and whether it is in use.
fn list(root: &Path, now: SystemTime, state: impl Fn(&Path) -> (bool, bool)) -> Result<Vec<Build>> {
    let mut kept = Vec::new();
    for (dir, _) in prefixes(root)? {
        let path = dir.join(MARKER);
        let marker = match fs::read(&path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            marker => {
                let marker = marker.map_err(|err| unreadable(&path, err))?;
                let marker: Marker =
                    serde_json::from_slice(&marker).map_err(|err| unreadable(&path, err))?;
                let used = modified(&path)?.unwrap_or(SystemTime::UNIX_EPOCH);
                Some((marker.logical, used))
            }
        };
        let (stays, in_use) = state(&dir);
        let id = dir.file_name().and_then(|id| id.to_str());
        kept.push(Kept {
            id: id.unwrap_or_default().to_owned(),
            marker,
            stays,
            in_use,
        });
    }
    let entries = entries(root, is_build)?
        .into_iter()
        .filter(|entry| entry.made);
    entries
        .map(|Entry { name, dir, .. }| read(root, &name, dir, &kept, now))
        .collect()
}

/// What evaluations built in `root`. The last use is all that counts for it.
///
/// One that can't be read stays, and says nothing about the others. It is added to
/// `closed` with the reason.
fn evaluated(
    root: &Path,
    now: SystemTime,
    closed: &mut BTreeMap<PathBuf, Error>,
) -> Result<Vec<Build>> {
    let mut found = Vec::new();
    let entries = entries(root, imports::is_import)?.into_iter();
    for Entry { name, dir, .. } in entries.filter(|entry| entry.made) {
        let build = evaluation(name, &dir, now)
            .and_then(|build| imports::check_records(root, &dir).map(|()| build));
        match build {
            Ok(build) => found.push(build),
            Err(err) => {
                closed.insert(dir, err);
            }
        }
    }
    Ok(found)
}

fn evaluation(name: String, dir: &Path, now: SystemTime) -> Result<Build> {
    let modified = modified(dir)?;
    let notes = projects::notes(dir).map_err(|err| unreadable(dir, err))?;
    let mut times: Vec<_> = notes.used.iter().map(|(_, time)| *time).collect();
    // One that was killed before it had a note.
    let unrecorded = times.is_empty();
    times.extend(modified);
    let ahead = times.iter().any(|time| *time > now);
    times.retain(|time| *time <= now);
    // A command that has read it can still build with it.
    let lock = File::open(dir).map_err(|err| unreadable(dir, err))?;
    let read = rustix::fs::flock(&lock, FlockOperation::NonBlockingLockExclusive).is_err();
    if !read {
        // Given up explicitly, whichever program another thread starts now.
        drop(FileLock::held(lock));
    }
    Ok(Build {
        name,
        dir: dir.to_owned(),
        finished: false,
        live: read,
        in_use: read,
        unrecorded,
        doubtful: ahead,
        ahead,
        notes: BTreeMap::new(),
        used: times.into_iter().max().unwrap_or(SystemTime::UNIX_EPOCH),
        modified: modified.unwrap_or(SystemTime::UNIX_EPOCH),
        seen: notes.seen.filter(|seen| *seen <= now),
    })
}

/// A directory in `local` that looks like that of a build.
struct Entry {
    name: String,
    dir: PathBuf,
    /// Whether jdix certainly made it. A root can be a directory that other programs use,
    /// too, so nothing may change or delete any other.
    made: bool,
}

/// The directories of what evaluations built, only those that jdix made. An error if one
/// can't be read, as jdix may have made it.
pub(crate) fn evaluation_builds(root: &Path) -> Result<Vec<PathBuf>> {
    let mut builds = Vec::new();
    for Entry { dir, made, .. } in entries(root, imports::is_import)? {
        let state = jdix_store::state_directory(&dir.join("store"))?;
        if made || is_dir(&state).map_err(|err| unreadable(&dir, err))? {
            builds.push(dir);
        }
    }
    Ok(builds)
}

/// The sign is the state directory that the store of every build has beside it. All
/// versions since 1.0 make it with the first object, so also most builds that failed or
/// were killed have it. Later ones make it before the store and anything else.
/// `is_name` says which names count.
fn entries(root: &Path, is_name: fn(&str) -> bool) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(root.join("local"))? {
        let entry = entry?;
        let (name, dir) = (entry.file_name(), entry.path());
        let Some(name) = name.to_str().filter(|name| is_name(name)) else {
            continue;
        };
        let store = dir.join("store");
        let state = jdix_store::state_directory(&store)?;
        // One that is closed to this user stays, and says nothing about the others.
        let made = match is_dir(&dir) {
            Ok(false) => continue,
            Ok(true) => is_dir(&state).unwrap_or(false),
            Err(_) => false,
        };
        if !made && matches!(is_dir(&store), Ok(false)) {
            continue;
        }
        entries.push(Entry {
            name: name.to_owned(),
            dir,
            made,
        });
    }
    Ok(entries)
}

fn is_dir(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(meta) => Ok(meta.is_dir()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(unreadable(path, err)),
    }
}

fn read(root: &Path, name: &str, dir: PathBuf, kept: &[Kept], now: SystemTime) -> Result<Build> {
    let modified_at = modified(&dir)?;
    let mut times = Vec::from_iter(modified_at);
    let Recorded {
        id,
        receipt_at,
        finished,
        output,
        newer,
    } = recorded(root, name, &dir)?;
    times.extend(receipt_at);
    // Neither a link to a prefix nor a program in it leaves a note here, and jdix 1.4
    // and earlier don't record which one a build has. A later prefix can have the
    // same id: then this build only stays longer.
    let (mut live, mut in_use) = (false, false);
    for prefix in kept {
        let marker = prefix.marker.as_ref();
        let same = marker.is_some_and(|(logical, _)| made(name, output.as_ref(), logical));
        if same || Some(&prefix.id) == id.as_ref() {
            live |= prefix.stays;
            in_use |= prefix.in_use;
            times.extend(marker.map(|(_, used)| *used));
        }
    }
    let found = projects::notes(&dir).map_err(|err| unreadable(&dir, err))?;
    times.extend(found.used.iter().map(|(_, time)| *time));
    // A time that is still to come says nothing.
    let all = times.len();
    times.retain(|time| *time <= now);
    Ok(Build {
        name: name.to_owned(),
        dir,
        finished,
        live,
        in_use,
        unrecorded: found.used.is_empty(),
        doubtful: newer || times.len() < all,
        ahead: times.len() < all,
        used: times.into_iter().max().unwrap_or(SystemTime::UNIX_EPOCH),
        modified: modified_at.unwrap_or(SystemTime::UNIX_EPOCH),
        seen: found.seen.filter(|seen| *seen <= now),
        notes: (found.used.into_iter())
            .filter_map(|(note, time)| Some((note?, time)))
            .collect(),
    })
}

/// Whether `name` is that of the directory of a package or development shell.
fn is_build(name: &str) -> bool {
    projects::is_digest(name.strip_prefix(SHELL).unwrap_or(name))
}

/// Whether the prefix of `logical` is from the build `name` with the output `output`. That
/// of a shell is named after the shell's derivation.
fn made(name: &str, output: Option<&String>, logical: &str) -> bool {
    match name.strip_prefix(SHELL) {
        Some(shell) => hex::encode(Sha256::digest(logical)) == shell,
        None => output.is_some_and(|output| output == logical),
    }
}

/// What the record and the receipt of a build say.
struct Recorded {
    /// The prefix with its output.
    id: Option<String>,
    receipt_at: Option<SystemTime>,
    finished: bool,
    output: Option<String>,
    /// Whether the receipt is of a later version.
    newer: bool,
}

fn recorded(root: &Path, name: &str, dir: &Path) -> Result<Recorded> {
    let receipt = dir.join(RECEIPT);
    let receipt_at = modified(&receipt)?;
    let record = Runtime::read_in::<Local>(root, &format!("local:{name}"))?;
    let finished = match name.starts_with(SHELL) {
        true => modified(&dir.join(OPENED))?.is_some(),
        false => record.is_some() && receipt_at.is_some(),
    };
    let (mut output, mut newer) = (None, false);
    if let Some(record) = &record
        && finished
        && let Some(pin) = record.pin()
    {
        match LocalBuildReceipt::open(&receipt, pin) {
            Ok(receipt) => output = Some(receipt.store_path().to_owned()),
            Err(BuildError::Io(err)) => return Err(unreadable(&receipt, err)),
            // Of a later version.
            Err(BuildError::Unsupported(_)) => newer = true,
            // No version can reopen this build.
            Err(_) => {}
        }
    }
    Ok(Recorded {
        id: record.and_then(|record| record.prefix),
        receipt_at,
        finished,
        output,
        newer,
    })
}

/// Which builds have their output in which prefix. The marker of a prefix can be the
/// only one to say when a build was used last, so whoever deletes the prefix notes that
/// with the build first.
#[derive(Debug)]
pub(crate) struct Uses {
    outputs: Vec<Output>,
    /// The builds that [Self::note] failed for.
    failed: BTreeSet<PathBuf>,
    errors: Vec<Error>,
}

#[derive(Debug)]
struct Output {
    name: String,
    dir: PathBuf,
    id: Option<String>,
    output: Option<String>,
    /// Whether nobody can tell. Then it can be that of any prefix.
    unclear: bool,
}

impl Uses {
    pub(crate) fn of(root: &Path) -> Self {
        // If `local` can't be read, no build goes either.
        let entries = entries(root, is_build).unwrap_or_default();
        let entries = entries.into_iter().filter(|entry| entry.made);
        let outputs = entries.map(|Entry { name, dir, .. }| {
            let found = recorded(root, &name, &dir).ok();
            let unclear = found.as_ref().is_none_or(|found| found.newer);
            let (id, output) = match found {
                Some(found) => (found.id, found.output),
                // The record can name it even if the receipt can't be read.
                None => {
                    let record = Runtime::read_in::<Local>(root, &format!("local:{name}"));
                    (record.ok().flatten().and_then(|record| record.prefix), None)
                }
            };
            Output {
                name,
                dir,
                id,
                output,
                unclear,
            }
        });
        Self {
            outputs: outputs.collect(),
            failed: BTreeSet::new(),
            errors: Vec::new(),
        }
    }

    /// Note with its builds when `prefix` was used last. The caller holds the lock of
    /// the prefix, so nothing uses it any more. This needs no other lock: a build that
    /// is made again meanwhile has notes of its own.
    ///
    /// False if the prefix has to stay, because a build that is known to be its own can't
    /// have the note. [Self::errors] says why.
    pub(crate) fn note(&mut self, prefix: &Path) -> bool {
        let path = prefix.join(MARKER);
        let used = match modified(&path) {
            Ok(Some(used)) => used,
            // Without one, no command has used it yet.
            Ok(None) => return true,
            Err(err) => {
                self.errors.push(err);
                return false;
            }
        };
        let marker = fs::read(&path).ok();
        let marker = marker.and_then(|text| serde_json::from_slice::<Marker>(&text).ok());
        let id = prefix.file_name().and_then(|id| id.to_str());
        let mut noted = true;
        for build in &self.outputs {
            let known = build.id.is_some() && build.id.as_deref() == id
                || (marker.as_ref())
                    .is_some_and(|m| made(&build.name, build.output.as_ref(), &m.logical));
            // Without a marker it can be that of any build with an output.
            let any = build.output.is_some() || build.name.starts_with(SHELL);
            if !(known || build.unclear || marker.is_none() && any) {
                continue;
            }
            // As in [detach], it can be another one by now.
            let note = || match open(&build.dir)? {
                Some(dir) if has_sign(&dir)? && dir.metadata()?.modified()? < used => {
                    dir.set_modified(used)
                }
                _ => Ok(()),
            };
            let state = jdix_store::state_directory(&build.dir.join("store"));
            let has_sign = || state.is_ok_and(|state| is_dir(&state).unwrap_or(false));
            if let Err(err) = note()
                && known
                && has_sign()
            {
                noted = false;
                if self.failed.insert(build.dir.clone()) {
                    let (prefix, build) = (prefix.display(), build.dir.display());
                    self.errors.push(Error::msg(format!(
                        "not deleting {prefix}: cannot note its last use in {build}: {err}"
                    )));
                }
            }
        }
        noted
    }

    /// Why prefixes had to stay, once for each build.
    pub(crate) fn errors(&mut self) -> Vec<Error> {
        std::mem::take(&mut self.errors)
    }
}

fn modified(path: &Path) -> Result<Option<SystemTime>> {
    match path.symlink_metadata() {
        Ok(meta) => Ok(Some(meta.modified()?)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(unreadable(path, err)),
    }
}

/// The last use of each output of a project, separately for finished builds and others.
/// An unfinished one can have downloads that the next build takes.
///
/// jdix 1.5 and earlier leave no note when they use a build, but one used for
/// another project says nothing about this one. So there are two times, that of
/// the note and that of any use, and the last build by either is a last one.
struct Last<'a>(BTreeMap<(&'a str, bool), (SystemTime, SystemTime)>);

impl<'a> Last<'a> {
    fn of(builds: &'a [Build]) -> Self {
        let mut last = BTreeMap::new();
        // No other build goes because of an unknown one.
        for build in builds.iter().filter(|build| !build.unknown()) {
            for (note, time) in &build.notes {
                let last =
                    (last.entry((note.as_str(), build.finished))).or_insert((*time, build.used));
                *last = (last.0.max(*time), last.1.max(build.used));
            }
        }
        Self(last)
    }

    /// Whether `build` is a last one, or can be, as it is doubtful and no later one is
    /// known.
    fn is(&self, build: &Build) -> bool {
        build.notes.iter().any(|(note, time)| {
            let last = self.0.get(&(note.as_str(), build.finished));
            last.is_none_or(|last| *time == last.0 || build.used >= last.1)
        })
    }
}

/// What [collect] deletes.
fn old(builds: &[Build], now: SystemTime) -> Vec<&Build> {
    let last = Last::of(builds);
    let mut old: Vec<_> = (builds.iter())
        .filter(|build| {
            // One of a remote flake has no other to compare it with.
            let waits = build.doubtful || build.notes.is_empty();
            !build.live
                && !build.unrecorded
                // It can have been used after all others.
                && !build.ahead
                && !last.is(build)
                && (!waits || build.unused_for(UNKNOWN_STAYS, now))
        })
        .collect();
    old.sort_by_key(|build| (build.used, &build.dir));
    old
}

/// The space that deleting some trees frees.
#[derive(Default)]
pub struct Freed {
    bytes: u64,
    /// Files with more than one link, by device and inode: the links that were not
    /// seen yet, and the size.
    linked: HashMap<(u64, u64), (u64, u64)>,
}

impl Freed {
    /// Count what is in `path`, and `path` itself. Leaves out what can't be read.
    pub fn add(&mut self, path: &Path) {
        let Ok(meta) = path.symlink_metadata() else {
            return;
        };
        // Always in units of 512 bytes, whatever the file system's blocks are.
        let size = meta.blocks() * 512;
        if meta.is_dir() {
            self.bytes += size;
            for entry in fs::read_dir(path).into_iter().flatten().flatten() {
                self.add(&entry.path());
            }
        } else if meta.nlink() == 1 {
            self.bytes += size;
        } else {
            let links = meta.nlink();
            let file = self.linked.entry((meta.dev(), meta.ino()));
            let left = &mut file.or_insert((links, size)).0;
            *left = left.saturating_sub(1);
        }
    }

    /// The bytes on disk. A file that also has a link elsewhere frees nothing.
    pub fn bytes(&self) -> u64 {
        let gone = self.linked.values().filter(|(links, _)| *links == 0);
        self.bytes + gone.map(|(_, size)| size).sum::<u64>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store;
    use std::cell::{Cell, RefCell};
    use std::fs::File;
    use std::os::unix::fs::{PermissionsExt, symlink};

    const DAY: u64 = 24 * 60 * 60;
    /// As jdix 1.0 to 1.5 already named it, so this can't change.
    const STATE: &str = ".mise-pkg-state-store";

    struct Root {
        _dir: tempfile::TempDir,
        path: PathBuf,
        now: SystemTime,
    }

    fn digest(text: &str) -> String {
        hex::encode(Sha256::digest(text))
    }

    impl Root {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().canonicalize().unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            for name in ["runtime", "local"] {
                crate::fs::private_dir(&path.join(name)).unwrap();
            }
            Self {
                _dir: dir,
                path,
                now: SystemTime::now(),
            }
        }

        fn date(&self, path: &Path, days: u64) {
            let time = self.now - Duration::from_secs(days * DAY);
            File::open(path).unwrap().set_modified(time).unwrap();
        }

        fn write(&self, path: &Path, text: &str, days: u64) {
            fs::write(path, text).unwrap();
            self.date(path, days);
        }

        /// A finished build, made `days` ago, that each of `notes` used so many days ago.
        fn build(&self, name: &str, days: u64, notes: &[(&str, u64)]) -> PathBuf {
            let key = digest(name);
            let dir = self.unfinished(&key, days, notes);
            self.write(&dir.join(RECEIPT), "", days);
            self.date(&dir, days);
            self.record(name, "{\"pin\":\"\"}");
            dir
        }

        /// The directory of the finished shell of the derivation `drv`.
        fn shell(&self, drv: &str, days: u64, notes: &[(&str, u64)]) -> PathBuf {
            let dir = self.unfinished(&format!("{SHELL}{}", digest(drv)), days, notes);
            self.write(&dir.join(OPENED), "", days);
            self.date(&dir, days);
            dir
        }

        /// One of a remote flake, which has no project.
        fn remote(&self, name: &str, days: u64) -> PathBuf {
            let dir = self.build(name, days, &[]);
            self.write(&dir.join("used"), "", days);
            self.date(&dir, days);
            dir
        }

        fn unfinished(&self, name: &str, days: u64, notes: &[(&str, u64)]) -> PathBuf {
            let dir = self.path.join("local").join(name);
            fs::create_dir_all(dir.join("store")).unwrap();
            fs::create_dir_all(dir.join(STATE)).unwrap();
            for (note, days) in notes {
                let note = format!("used-{}", digest(note));
                self.write(&dir.join(note), "", *days);
            }
            self.date(&dir, days);
            dir
        }

        fn record(&self, name: &str, text: &str) {
            let file = digest(&format!("local:{}", digest(name)));
            let file = self.path.join("runtime").join(format!("{file}.json"));
            fs::write(file, text).unwrap();
        }

        fn prefix(&self, id: &str, logical: &str, days: u64) -> PathBuf {
            let dir = self.path.join(id);
            fs::create_dir_all(dir.join("r/out")).unwrap();
            let marker = serde_json::json!({ "logical": logical, "path": dir.join("r/out") });
            self.write(&dir.join(MARKER), &marker.to_string(), days);
            dir
        }

        fn link(&self, prefix: &Path) {
            let result = self.path.join("result");
            store::link_root(&self.path, &result, &prefix.join("r/out")).unwrap();
        }

        fn result(&self) -> Result<Option<Vec<PathBuf>>> {
            let plan = garbage(&self.path, &store::garbage(&self.path).unwrap())?;
            Ok(plan.map(|plan| plan.paths().map(Path::to_owned).collect()))
        }

        /// As `store gc` does it. The names of what is left in `local`.
        fn collect(&self) -> Collected {
            let dead = store::garbage(&self.path).unwrap();
            let plan = garbage(&self.path, &dead).unwrap().unwrap();
            for dead in dead {
                store::delete(&dead).unwrap();
            }
            let collected = collect(&self.path, &plan, None).unwrap().unwrap();
            assert!(collected.errors.is_empty(), "{:?}", collected.errors);
            collected
        }

        /// The automatic collection in `days`, with `available` bytes free of 1000.
        fn auto(&self, days: u64, available: Option<u64>) -> usize {
            let policy = AutoGcPolicy {
                min_free: available.map_or(0, |_| 1000),
                ..AutoGcPolicy::default()
            };
            self.auto_with(&policy, days, available)
        }

        fn auto_with(&self, policy: &AutoGcPolicy, days: u64, available: Option<u64>) -> usize {
            // A little later than the times in files that were written just now, and a
            // bit more each day, as time passes in the collection, too.
            let now = self.now + Duration::from_secs(days * (DAY + 1) + 60);
            let available = |freed| Some(available? + freed);
            let collected = auto_collect(&self.path, policy, now, &available, None).unwrap();
            assert!(collected.errors.is_empty(), "{:?}", collected.errors);
            collected.deleted
        }

        /// Look for the first time, one day ago.
        fn looked(&self) {
            stamp(&self.path, self.now - Duration::from_secs(DAY), Due::First).unwrap();
        }

        fn see(&self, dir: &Path, days: u64) {
            let modified = modified(dir).unwrap().unwrap();
            self.write(&dir.join("seen"), "", days);
            File::open(dir).unwrap().set_modified(modified).unwrap();
        }

        fn has_record(&self, name: &str) -> bool {
            let file = digest(&format!("local:{}", digest(name)));
            self.path
                .join("runtime")
                .join(format!("{file}.json"))
                .exists()
        }

        fn left_over(&self) -> usize {
            let entries = fs::read_dir(&self.path).unwrap();
            let names = entries.map(|entry| entry.unwrap().file_name());
            names
                .filter(|name| name.to_str().unwrap().starts_with(store::DETACHED_PREFIX))
                .count()
        }

        #[track_caller]
        fn check(&self, old: &[&PathBuf]) {
            let mut old: Vec<_> = old.iter().map(|dir| dir.to_path_buf()).collect();
            old.sort();
            assert_eq!(self.result().unwrap().unwrap(), old);
        }
    }

    #[test]
    fn the_last_build_of_each_output_stays() {
        let root = Root::new();
        let one = root.build("one", 90, &[("a", 90)]);
        let two = root.build("two", 80, &[("a", 80)]);
        // An old one that was used again, one for two outputs, and another output's.
        let three = root.build("three", 95, &[("a", 70)]);
        root.check(&[&one, &two]);
        root.build("four", 85, &[("a", 85), ("b", 85)]);
        root.build("five", 99, &[("c", 99)]);
        root.check(&[&one, &two]);
        root.build("six", 20, &[("a", 20), ("b", 20)]);
        root.check(&[
            &one,
            &two,
            &three,
            &root.path.join("local").join(digest("four")),
        ]);
    }

    /// One build was used last, but only its prefix says so.
    fn used_by_prefix(root: &Root) -> (PathBuf, PathBuf) {
        let used = root.build("used", 50, &[("a", 50)]);
        root.build("new", 40, &[("a", 40)]);
        root.record("used", "{\"pin\":\"\",\"prefix\":\"abc\"}");
        (used, root.prefix("abc", "/nix/store/x", 10))
    }

    #[test]
    fn the_use_of_a_prefix_outlives_it() {
        let root = Root::new();
        let (used, prefix) = used_by_prefix(&root);
        // Then `store gc` can stop, because of its limit, another command or a signal.
        for dead in store::garbage(&root.path).unwrap() {
            store::delete(&dead).unwrap();
        }
        assert!(!prefix.exists());
        root.check(&[]);
        assert_eq!(root.collect().deleted, 0);
        assert!(used.exists());

        let root = Root::new();
        let (used, prefix) = used_by_prefix(&root);
        let policy = AutoGcPolicy {
            grace_secs: 5 * DAY,
            ..AutoGcPolicy::default()
        };
        assert_eq!(store::auto_gc(&root.path, &policy).unwrap().deleted, 1);
        assert!(!prefix.exists());
        root.check(&[]);
        // It isn't unused for as long as its note says.
        root.looked();
        assert_eq!(
            root.auto_with(
                &AutoGcPolicy {
                    grace_secs: 15 * DAY,
                    ..policy
                },
                1,
                None
            ),
            1
        );
        assert!(used.exists());
    }

    #[test]
    fn a_prefix_stays_if_its_use_cannot_be_noted() {
        let root = Root::new();
        let (used, prefix) = used_by_prefix(&root);
        let other = root.prefix("def", "/nix/store/y", 10);
        let mode = |mode| fs::set_permissions(&used, fs::Permissions::from_mode(mode)).unwrap();
        // It can be entered, but not opened.
        mode(0o300);
        if File::open(&used).is_ok() {
            // Nothing is closed to root.
            return mode(0o700);
        }
        let dead = store::garbage(&root.path).unwrap();
        let deleted: Vec<_> = dead
            .iter()
            .map(|dead| store::delete(dead).unwrap())
            .collect();
        let errors = dead[0].errors();
        assert!(dead[1].errors().is_empty());
        drop(dead);
        let gone = !other.exists();
        let other = root.prefix("def", "/nix/store/y", 10);
        let warned = std::cell::RefCell::new(Vec::new());
        let warn = |err: &Error| warned.borrow_mut().push(err.to_string());
        let auto = |min_free| {
            let policy = AutoGcPolicy {
                min_free,
                ..AutoGcPolicy::default()
            };
            store::auto_gc_warning(&root.path, &policy, &warn).unwrap()
        };
        let auto = [auto(0), auto(u64::MAX), auto(u64::MAX)].map(|report| report.deleted);
        mode(0o700);
        // Only the prefix of that build has to stay.
        assert!(prefix.exists() && gone && !other.exists());
        assert!(deleted[0].is_none() && deleted[1].is_some());
        assert_eq!(auto, [1, 0, 0]);
        let said = format!("cannot note its last use in {}: ", used.display());
        assert!(errors.len() == 1 && errors[0].to_string().contains(&said));
        let warned = warned.into_inner();
        assert!(warned.len() == 1 && warned[0].contains(&said), "{warned:?}");
    }

    #[test]
    fn a_closed_directory_stops_nothing() {
        let root = Root::new();
        let old = root.build("old", 50, &[("a", 50)]);
        root.build("new", 40, &[("a", 40)]);
        let closed = root.unfinished(&digest("closed"), 50, &[]);
        let prefix = root.prefix("abc", "/nix/store/x", 10);
        let mode = |mode| fs::set_permissions(&closed, fs::Permissions::from_mode(mode)).unwrap();
        mode(0);
        if File::open(&closed).is_ok() {
            // Nothing is closed to root.
            return mode(0o700);
        }
        let plan = garbage(&root.path, &[]).unwrap().unwrap();
        let unidentified: Vec<_> = plan.unidentified().map(Path::to_owned).collect();
        let deleted = root.collect().deleted;
        mode(0o700);
        assert_eq!(unidentified, [&*closed]);
        assert_eq!(deleted, 1);
        assert!(!old.exists() && !prefix.exists() && closed.exists());
    }

    #[test]
    fn a_build_that_was_killed_before_its_store_goes() {
        let root = Root::new();
        let killed = root.path.join("local").join(digest("killed"));
        fs::create_dir_all(killed.join(STATE)).unwrap();
        root.date(&killed, 50);
        root.check(&[]);
        root.looked();
        assert_eq!([1, 7, 8].map(|days| root.auto(days, None)), [0, 0, 1]);
        assert!(!killed.exists());
    }

    /// Another program puts its own directory where a build was.
    fn replace(dir: &Path) -> impl Fn() -> (SystemTime, usize) {
        fs::remove_dir_all(dir).unwrap();
        fs::create_dir_all(dir.join("store")).unwrap();
        fs::write(dir.join("file"), "text").unwrap();
        let state = {
            let dir = dir.to_owned();
            move || {
                let time = modified(&dir).unwrap().unwrap();
                (time, fs::read_dir(&dir).unwrap().count())
            }
        };
        let long_ago = SystemTime::UNIX_EPOCH;
        File::open(dir).unwrap().set_modified(long_ago).unwrap();
        state
    }

    #[test]
    fn a_directory_that_took_the_place_of_a_build_is_not_deleted() {
        let root = Root::new();
        let old = root.build("old", 50, &[("a", 50)]);
        let state = replace(&old);
        let before = state();
        assert!(detach(&root.path, &digest("old"), &old).unwrap().is_none());
        assert_eq!(state(), before);
        assert_eq!(root.left_over(), 0);

        // A link to a build is none either.
        let build = root.build("build", 50, &[("a", 50)]);
        let link = root.path.join("local").join(digest("link"));
        symlink(&build, &link).unwrap();
        assert!(open(&link).unwrap().is_none());
        assert!(
            detach(&root.path, &digest("link"), &link)
                .unwrap()
                .is_none()
        );
        assert!(link.is_symlink() && build.exists());

        // Nor one that takes the place after the last check.
        let content = |dir: &Path| fs::read_to_string(dir.join("file")).unwrap();
        let swap = |dir: &Path, moved: &str| {
            let (dir, moved) = (dir.to_owned(), root.path.join(moved));
            store::CHECKED.set(Some(Box::new(move || {
                fs::rename(&dir, moved).unwrap();
                fs::create_dir(&dir).unwrap();
                fs::write(dir.join("file"), "text").unwrap();
            })));
        };
        root.record("build", "{}");
        swap(&build, "moved");
        assert!(
            detach(&root.path, &digest("build"), &build)
                .unwrap()
                .is_none()
        );
        assert_eq!(content(&build), "text");
        assert!(root.has_record("build") && root.path.join("moved/store").exists());
        assert_eq!(root.left_over(), 0);

        // The same where a new build needs the place, which then can't go there.
        let import = root.build("import", 50, &[]);
        swap(&import, "moved-import");
        let err = remove(&root.path, &import).unwrap_err().to_string();
        assert!(err.contains("another directory took the place"), "{err}");
        assert_eq!(content(&import), "text");
        assert_eq!(root.left_over(), 0);
        remove(&root.path, &root.path.join("local/none")).unwrap();
    }

    #[test]
    fn a_directory_that_took_the_place_of_a_build_gets_no_note() {
        let root = Root::new();
        let (used, prefix) = used_by_prefix(&root);
        let builds = list(&root.path, root.now, |_| (true, true)).unwrap();
        let mut uses = Uses::of(&root.path);
        let state = replace(&used);
        let before = state();
        assert!(uses.note(&prefix));
        assert_eq!(state(), before);
        let build = builds.iter().find(|build| build.dir == used).unwrap();
        assert!(build.in_use);
        keep(build, root.now).unwrap();
        assert_eq!(state(), before);
        // Nor does it keep the prefix if it is closed.
        let mode = |mode| fs::set_permissions(&used, fs::Permissions::from_mode(mode)).unwrap();
        mode(0o300);
        assert!(uses.note(&prefix) && uses.errors().is_empty());
        mode(0o700);
        assert_eq!(state(), before);
    }

    #[test]
    fn a_new_build_only_takes_the_place_of_an_unused_one() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("import");
        assert!(is_replaceable(&dir));
        fs::create_dir(&dir).unwrap();
        assert!(is_replaceable(&dir));
        fs::write(dir.join("notes"), "").unwrap();
        assert!(!is_replaceable(&dir));
        fs::create_dir(jdix_store::state_directory(&dir.join("store")).unwrap()).unwrap();
        assert!(is_replaceable(&dir));
        let lock = FileLock::shared(File::open(&dir).unwrap()).unwrap();
        assert!(!is_replaceable(&dir));
        drop(lock);
        assert!(is_replaceable(&dir));

        let link = root.path().join("link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert!(!is_replaceable(&link));
        let file = root.path().join("file");
        fs::write(&file, "").unwrap();
        assert!(!is_replaceable(&file));
    }

    #[test]
    fn a_process_that_just_starts_does_not_make_a_directory_look_used() {
        let dir = tempfile::tempdir().unwrap();
        std::thread::scope(|scope| {
            let starts = scope.spawn(|| {
                for _ in 0..300 {
                    let status = std::process::Command::new("true").status();
                    assert!(status.unwrap().success());
                }
            });
            let mut checks = 0;
            while !starts.is_finished() {
                assert!(is_replaceable(dir.path()));
                checks += 1;
            }
            assert_ne!(checks, 0);
        });
    }

    /// Also if its files have the names of those that jdix writes.
    #[test]
    fn a_directory_that_jdix_did_not_make_stays_as_it_is() {
        let root = Root::new();
        let foreign = ["plain", "used", "project", "opened"].map(|name| {
            let start = if name == "opened" { SHELL } else { "" };
            let dir = root
                .path
                .join("local")
                .join(format!("{start}{}", digest(name)));
            fs::create_dir_all(dir.join("store")).unwrap();
            root.write(&dir.join("store/file"), "text", 90);
            root.write(&dir.join(name), "text", 90);
            root.date(&dir.join("store"), 90);
            root.date(&dir, 90);
            dir
        });
        let state = || {
            foreign.each_ref().map(|dir| {
                let paths = ["", "store", "store/file"].map(|path| dir.join(path));
                let times = paths.map(|path| modified(&path).unwrap().unwrap());
                (times, fs::read_dir(dir).unwrap().count())
            })
        };
        let before = state();
        // Not even if a record names one of them.
        let named = root.prefix("def", "/nix/store/y", 10);
        root.record("plain", "{\"pin\":\"\",\"prefix\":\"def\"}");
        // One that can be of any build.
        let unclear = root.prefix("abc", "/nix/store/x", 10);
        fs::write(unclear.join(MARKER), "{").unwrap();
        for dead in store::garbage(&root.path).unwrap() {
            store::delete(&dead).unwrap();
        }
        assert!(!named.exists());
        assert_eq!(state(), before);
        let last = root.build("last", 1, &[("a", 1)]);
        assert_eq!(root.collect().deleted, 0);
        for days in [0, 1, 9, 10, 17, 18] {
            root.auto(days, None);
        }
        assert!(!last.exists());
        assert_eq!(root.auto(19, Some(0)), 0);
        assert_eq!(state(), before);
        let plan = garbage(&root.path, &[]).unwrap().unwrap();
        assert_eq!(
            (plan.unidentified().count(), plan.unrecorded().count()),
            (4, 0)
        );
    }

    #[test]
    fn the_free_space_decides_how_many_builds_go() {
        // Deleting frees nothing, for example because a snapshot has the files, or much
        // more than it seems.
        for (frees, deleted) in [(0, 3), (1000, 1)] {
            let root = Root::new();
            for days in [3, 2, 1] {
                let build = root.build(&days.to_string(), days, &[("a", days)]);
                fs::write(build.join("store/file"), [1; 5000]).unwrap();
            }
            let policy = AutoGcPolicy {
                min_free: 1000,
                max_free: 1000,
                ..AutoGcPolicy::default()
            };
            let available = |freed| Some(if freed == 0 { 999 } else { 999 + frees });
            let now = root.now + Duration::from_secs(60);
            let collected = auto_collect(&root.path, &policy, now, &available, None).unwrap();
            assert_eq!(collected.deleted, deleted);
        }
    }

    #[test]
    fn a_prefix_goes_beside_a_record_that_cannot_be_read() {
        let root = Root::new();
        let (used, prefix) = used_by_prefix(&root);
        root.record("used", "{");
        store::delete(&store::garbage(&root.path).unwrap()[0]).unwrap();
        assert!(!prefix.exists());
        // It can be the one of this prefix.
        let ten = root.now - Duration::from_secs(10 * DAY);
        assert_eq!(modified(&used).unwrap().unwrap(), ten);
        // But if it can't be noted, nobody knows that it is.
        let prefix = root.prefix("def", "/nix/store/y", 5);
        let mode = |mode| fs::set_permissions(&used, fs::Permissions::from_mode(mode)).unwrap();
        mode(0o300);
        store::delete(&store::garbage(&root.path).unwrap()[0]).unwrap();
        mode(0o700);
        assert!(!prefix.exists());
    }

    #[test]
    fn a_build_that_stays_frees_nothing() {
        let root = Root::new();
        let builds = [60, 50].map(|days| {
            let build = root.build(&days.to_string(), days, &[("a", days)]);
            fs::write(build.join("store/file"), [1; 10_000]).unwrap();
            root.date(&build, days);
            build
        });
        root.build("new", 40, &[("a", 40)]);
        let plan = garbage(&root.path, &[]).unwrap().unwrap();
        let held = File::open(&builds[0]).unwrap();
        rustix::fs::flock(&held, FlockOperation::LockShared).unwrap();
        let collected = collect(&root.path, &plan, Some(1)).unwrap().unwrap();
        assert_eq!((collected.deleted, collected.errors.len()), (1, 1));
        assert!(builds[0].exists() && !builds[1].exists());
        let mut size = Freed::default();
        size.add(&builds[0]);
        assert_eq!(collected.freed_bytes, size.bytes());
    }

    #[test]
    fn the_last_unfinished_build_stays_beside_the_last_finished_one() {
        let root = Root::new();
        root.build("done", 30, &[("a", 30)]);
        let old = root.unfinished(&digest("old"), 50, &[("a", 50)]);
        root.unfinished(&digest("new"), 40, &[("a", 40)]);
        root.check(&[&old]);
    }

    #[test]
    fn a_build_with_its_output_stays() {
        let root = Root::new();
        let old = root.build("old", 50, &[("a", 50)]);
        root.build("new", 40, &[("a", 40)]);
        let prefix = root.prefix("abc", "/nix/store/x", 50);
        root.record("old", "{\"pin\":\"\",\"prefix\":\"abc\"}");
        root.check(&[&old]);
        root.link(&prefix);
        root.check(&[]);
        fs::remove_file(root.path.join("result")).unwrap();
        root.check(&[&old]);
        // A program that holds it.
        let held = File::open(&prefix).unwrap();
        rustix::fs::flock(&held, FlockOperation::LockShared).unwrap();
        root.check(&[]);
        held.unlock().unwrap();
        fs::remove_dir_all(&prefix).unwrap();
        root.check(&[&old]);
    }

    #[test]
    fn a_build_that_an_earlier_version_used_last_stays() {
        let root = Root::new();
        root.build("old", 50, &[("a", 50)]);
        root.build("new", 40, &[("a", 40)]);
        root.prefix("abc", "/nix/store/x", 10);
        root.record("old", "{\"pin\":\"\",\"prefix\":\"abc\"}");
        root.check(&[]);
    }

    #[test]
    fn the_use_of_another_project_says_nothing_about_this_one() {
        let root = Root::new();
        root.build("both", 50, &[("a", 50), ("b", 1)]);
        root.build("new", 40, &[("a", 40)]);
        root.check(&[]);
    }

    #[test]
    fn a_shell_goes_as_a_build_does() {
        let root = Root::new();
        let old = root.shell("old", 50, &[("s", 50)]);
        let new = root.shell("new", 40, &[("s", 40)]);
        // Another shell of the project, and one that failed.
        let other = root.shell("other", 60, &[("t", 60)]);
        let failed = root.unfinished(&format!("{SHELL}{}", digest("failed")), 45, &[("s", 45)]);
        // A package is no later version of a shell.
        root.build("package", 30, &[("p", 30)]);
        root.check(&[&old]);

        assert_eq!(root.collect().deleted, 1);
        assert!(!old.exists() && new.exists() && other.exists() && failed.exists());
        assert_eq!(root.left_over(), 0);
        // As jdix does that opens a shell.
        root.write(&failed.join(OPENED), "", 45);
        root.date(&failed, 45);
        root.check(&[&failed]);
    }

    #[test]
    fn a_shell_stays_while_its_prefix_does() {
        let root = Root::new();
        let old = root.shell("/nix/store/old.drv", 50, &[("s", 50)]);
        root.shell("/nix/store/new.drv", 40, &[("s", 40)]);
        root.prefix("abc", "/nix/store/other.drv", 50);
        root.check(&[&old]);
        let prefix = root.prefix("def", "/nix/store/old.drv", 50);
        root.link(&prefix);
        root.check(&[]);
        root.looked();
        assert_eq!(root.auto(1, None), 1);
        assert!(old.exists());
        assert_eq!(root.auto(2, Some(0)), 0);
        // Now it is the last one, and goes without its prefix.
        fs::remove_file(root.path.join("result")).unwrap();
        fs::remove_dir_all(prefix).unwrap();
        root.check(&[]);
        assert_eq!(root.auto(2, Some(0)), 1);
        assert!(!old.exists());
    }

    #[test]
    fn the_use_of_a_shell_is_noted_with_it() {
        let root = Root::new();
        let mine = root.shell("/nix/store/mine.drv", 50, &[("s", 50)]);
        let other = root.shell("/nix/store/other.drv", 40, &[("s", 40)]);
        let package = root.build("/nix/store/mine.drv", 45, &[("p", 45)]);
        let prefix = root.prefix("abc", "/nix/store/mine.drv", 5);
        let used = modified(&prefix.join(MARKER)).unwrap().unwrap();
        let before = [&other, &package].map(|dir| modified(dir).unwrap());
        assert!(Uses::of(&root.path).note(&prefix));
        assert_eq!(modified(&mine).unwrap(), Some(used));
        assert_eq!([&other, &package].map(|dir| modified(dir).unwrap()), before);
        fs::remove_dir_all(&prefix).unwrap();
        // Used 5 days ago, so it is a last one, though its note is older.
        root.check(&[]);
        // A failed one that is newer replaces neither.
        root.unfinished(&format!("{SHELL}{}", digest("failed")), 1, &[("s", 1)]);
        root.check(&[]);
    }

    /// As jdix 1.5 and earlier leave them.
    #[test]
    fn a_shell_without_a_note_goes_only_by_itself() {
        let root = Root::new();
        let old = root.shell("old", 90, &[]);
        root.shell("new", 1, &[("s", 1)]);
        let plan = garbage(&root.path, &[]).unwrap().unwrap();
        assert_eq!(plan.paths().count(), 0);
        assert_eq!(plan.unrecorded().collect::<Vec<_>>(), [&*old]);
        root.looked();
        assert_eq!(root.auto(1, None), 0);
        assert!(old.join("seen").exists());
        // The other one has a note, and goes a week after its use.
        assert_eq!(root.auto(7, None), 1);
        assert!(old.exists());
        assert_eq!(root.auto(8, None), 1);
        assert!(!old.exists());
        let off = AutoGcPolicy {
            enabled: false,
            min_free: 1000,
            ..AutoGcPolicy::default()
        };
        let shell = root.shell("old", 90, &[]);
        assert_eq!(root.auto_with(&off, 60, Some(0)), 0);
        assert!(shell.exists());
        assert_eq!(root.auto(60, Some(0)), 1);
        assert!(!shell.exists());
    }

    #[test]
    fn a_build_of_a_remote_flake_stays_for_a_week() {
        let root = Root::new();
        let old = root.build("old", 30, &[]);
        let new = root.build("new", 30, &[]);
        for (dir, days) in [(&old, 7), (&new, 6)] {
            root.write(&dir.join("used"), "", days);
            root.date(dir, 30);
        }
        root.check(&[&old]);
        assert_eq!(root.collect().deleted, 1);
        assert!(new.exists() && !new.join("seen").exists());
    }

    /// Nobody can tell whether it is the last one of its project.
    #[test]
    fn only_the_automatic_collection_deletes_a_build_without_a_note() {
        let root = Root::new();
        let old = root.build("old", 80, &[]);
        root.build("new", 1, &[("a", 1)]);
        let unrecorded = || {
            let plan = garbage(&root.path, &[]).unwrap().unwrap();
            assert_eq!(plan.paths().count(), 0);
            let unrecorded = plan.unrecorded().map(Path::to_owned);
            unrecorded.collect::<Vec<_>>()
        };
        assert_eq!(unrecorded(), [&*old]);
        assert!(!old.join("seen").exists());
        assert_eq!(root.collect().deleted, 0);
        // What a collection writes is no use.
        assert!(old.join("seen").exists());
        assert_eq!(
            modified(&old).unwrap().unwrap(),
            root.now - Duration::from_secs(80 * DAY)
        );
        root.see(&old, 80);
        assert_eq!(unrecorded(), [&*old]);
        assert_eq!(root.collect().deleted, 0);
        root.see(&old, 6);
        root.looked();
        assert_eq!(root.auto(0, None), 0);
        root.see(&old, 7);
        assert_eq!(root.auto(1, None), 1);
        assert!(!old.exists());
        // One with a link is no question.
        let linked = root.build("linked", 80, &[]);
        root.prefix("abc", "/nix/store/x", 1);
        root.record("linked", "{\"pin\":\"\",\"prefix\":\"abc\"}");
        assert!(unrecorded().is_empty() && linked.exists());
    }

    #[test]
    fn a_doubtful_build_stays_unless_a_later_one_is_known() {
        // It has a note that is still to come, or a receipt that this version can't read.
        for ahead in [true, false] {
            let root = Root::new();
            let doubtful = root.build("doubtful", 50, &[("a", 50), ("b", 50)]);
            if ahead {
                let note = doubtful.join(format!("used-{}", digest("a")));
                let time = root.now + Duration::from_secs(DAY);
                File::open(note).unwrap().set_modified(time).unwrap();
            } else {
                let receipt = "{\"version\":999}";
                root.write(&doubtful.join(RECEIPT), receipt, 50);
                root.date(&doubtful, 50);
                let pin = digest(receipt);
                root.record("doubtful", &format!("{{\"pin\":\"{pin}\"}}"));
            }
            root.see(&doubtful, 8);
            root.check(&[]);
            // An earlier one, and a later one of only one of its two outputs.
            let earlier = root.build("earlier", 60, &[("a", 60), ("b", 60)]);
            root.check(&[]);
            root.build("a", 40, &[("a", 40)]);
            root.check(&[]);
            root.build("b", 40, &[("b", 40)]);
            if ahead {
                root.check(&[&earlier]);
                continue;
            }
            root.check(&[&doubtful, &earlier]);
            root.see(&doubtful, 6);
            root.check(&[&earlier]);
        }
    }

    #[test]
    fn a_clock_in_the_past_leaves_no_wrong_dates() {
        let root = Root::new();
        let old = root.build("old", 1, &[]);
        let before = modified(&old).unwrap();
        let policy = AutoGcPolicy {
            min_free: 1000,
            ..AutoGcPolicy::default()
        };
        let past = SystemTime::UNIX_EPOCH + Duration::from_secs(DAY);
        for available in [1000, 0] {
            let collected =
                auto_collect(&root.path, &policy, past, &|_| Some(available), None).unwrap();
            assert_eq!(collected.deleted, 0);
        }
        assert!(!old.join("seen").exists());
        assert_eq!(modified(&old).unwrap(), before);
    }

    #[test]
    fn more_builds_than_open_files_are_deleted_in_groups() {
        let root = Root::new();
        let count = 2 * GROUP + 5;
        for n in 0..count {
            let build = root.build(&n.to_string(), 50, &[("a", 50 + n as u64)]);
            fs::write(build.join("store/file"), [1; 5000]).unwrap();
            root.date(&build, 50 + n as u64);
        }
        root.build("new", 40, &[("a", 40)]);
        let plan = garbage(&root.path, &[]).unwrap().unwrap();
        assert_eq!(plan.paths().count(), count);
        let mut freed = Freed::default();
        plan.paths().for_each(|path| freed.add(path));
        let locks = || lock(&root.path, FlockOperation::NonBlockingLockExclusive, None);
        // A limit in a later group.
        let first = collect(&root.path, &plan, Some(freed.bytes() * 2 / 3)).unwrap();
        let first = first.unwrap();
        assert!(first.deleted > GROUP && first.deleted < count);
        let rest = collect(&root.path, &plan, None).unwrap().unwrap();
        assert!(first.errors.is_empty() && rest.errors.is_empty());
        assert_eq!(first.deleted + rest.deleted, count);
        assert_eq!(first.freed_bytes + rest.freed_bytes, freed.bytes());
        assert_eq!(root.left_over(), 0);

        // Another process takes the lock between two groups.
        for n in 0..count {
            root.build(&n.to_string(), 50, &[("a", 50 + n as u64)]);
        }
        let busy = std::cell::RefCell::new(None);
        let mut collected = Collected::default();
        let find = || {
            let now = SystemTime::now();
            let builds = list(&root.path, now, |_| (true, true))?;
            let old = names(&old(&builds, now));
            // It waits, and gets the lock as soon as this group is out of the way.
            let runtime = File::open(root.path.join("runtime")).unwrap();
            *busy.borrow_mut() = Some(std::thread::spawn(move || {
                rustix::fs::flock(&runtime, FlockOperation::LockExclusive).unwrap();
                runtime
            }));
            std::thread::sleep(Duration::from_millis(200));
            Ok((builds, old, now))
        };
        delete(
            &root.path,
            (locks().unwrap().unwrap(), None),
            &|_| None,
            usize::MAX,
            &mut collected,
            (&find, &|_| {}),
        )
        .unwrap();
        assert_eq!(collected.deleted, GROUP);
        let left = format!("{} old local builds left, ", count - GROUP);
        assert!(collected.errors[0].to_string().starts_with(&left));
        drop(busy.into_inner().unwrap().join().unwrap());
    }

    #[test]
    fn collection_deletes_what_the_plan_says() {
        let root = Root::new();
        let old = root.build("old", 50, &[("a", 50)]);
        let run = root.build("prefix goes", 45, &[("a", 45)]);
        let new = root.build("new", 40, &[("a", 40)]);
        // Read-only directories in it, as in a store.
        fs::create_dir(old.join("store/x")).unwrap();
        fs::write(old.join("store/x/file"), [1; 5000]).unwrap();
        fs::set_permissions(old.join("store/x"), fs::Permissions::from_mode(0o555)).unwrap();
        root.date(&old, 50);
        root.prefix("abc", "/nix/store/x", 45);
        root.record("prefix goes", "{\"pin\":\"\",\"prefix\":\"abc\"}");
        root.check(&[&old, &run]);
        let mut freed = Freed::default();
        [&old, &run].iter().for_each(|dir| freed.add(dir));
        let collected = root.collect();
        assert_eq!(collected.deleted, 2);
        assert!(freed.bytes() >= 5000);
        assert_eq!(collected.freed_bytes, freed.bytes());
        assert!(!old.exists() && !run.exists() && new.exists());
        assert!(!root.has_record("old") && root.has_record("new"));
        assert_eq!(root.left_over(), 0);
        root.check(&[]);
    }

    #[test]
    fn collection_looks_again_before_it_deletes() {
        let root = Root::new();
        let names = ["used", "linked", "gone", "old"];
        let builds = names.map(|name| root.build(name, 50, &[("a", 50)]));
        root.build("new", 40, &[("a", 40)]);
        let dead = store::garbage(&root.path).unwrap();
        let plan = garbage(&root.path, &dead).unwrap().unwrap();
        assert_eq!(plan.paths().count(), 4);
        // Meanwhile other commands use one, link one and delete one.
        let note = builds[0].join(format!("used-{}", digest("a")));
        root.write(&note, "", 0);
        root.prefix("abc", "/nix/store/x", 50);
        root.record("linked", "{\"pin\":\"\",\"prefix\":\"abc\"}");
        fs::remove_dir_all(&builds[2]).unwrap();
        let busy = Runtime::open(&root.path, "x").unwrap();
        assert!(collect(&root.path, &plan, None).unwrap().is_none());
        drop(busy);
        assert!(builds[3].exists());
        let collected = collect(&root.path, &plan, None).unwrap().unwrap();
        assert_eq!(collected.deleted, 1);
        assert!(builds[0].exists() && builds[1].exists() && !builds[3].exists());
        // It was not in the plan.
        assert!(root.path.join("local").join(digest("new")).exists());
    }

    #[test]
    fn collection_stops_at_the_limit() {
        let root = Root::new();
        let old = [3, 2, 1].map(|n| {
            let old = root.build(&format!("old{n}"), 50 + n, &[("a", 50 + n)]);
            fs::write(old.join("store/file"), [1; 5000]).unwrap();
            root.date(&old.join("store/file"), 50);
            root.date(&old, 50 + n);
            old
        });
        root.build("new", 40, &[("a", 40)]);
        let plan = garbage(&root.path, &[]).unwrap().unwrap();
        let none = collect(&root.path, &plan, Some(0)).unwrap().unwrap();
        assert_eq!((none.deleted, none.freed_bytes), (0, 0));
        let one = collect(&root.path, &plan, Some(1)).unwrap().unwrap();
        assert!(one.deleted == 1 && one.freed_bytes >= 5000);
        // The oldest.
        assert!(!old[0].exists() && old[1].exists() && old[2].exists());
    }

    #[test]
    fn a_use_that_only_a_deleted_prefix_showed_is_not_forgotten() {
        let root = Root::new();
        // jdix 1.5 used the old one again.
        let old = root.build("old", 50, &[("a", 50)]);
        let new = root.build("new", 40, &[("a", 40)]);
        root.prefix("abc", "/nix/store/x", 10);
        root.record("old", "{\"pin\":\"\",\"prefix\":\"abc\"}");
        for _ in 0..2 {
            assert_eq!(root.collect().deleted, 0);
            assert!(old.exists() && new.exists());
        }
        assert!(!root.path.join("abc").exists());
    }

    #[test]
    fn a_killed_collection_is_finished_by_the_next_one() {
        let root = Root::new();
        let local = root.path.join("local");
        let left = |name: &str, n: u32| {
            let detached = format!("{}{}-1-{n}", store::DETACHED_PREFIX, digest(name));
            fs::rename(local.join(digest(name)), root.path.join(detached)).unwrap();
        };
        root.build("one", 1, &[("a", 1)]);
        left("one", 0);
        // This one was built again since.
        root.build("two", 1, &[("a", 1)]);
        left("two", 1);
        root.build("two", 0, &[("a", 0)]);
        let busy = Runtime::open(&root.path, "x").unwrap();
        store::forget_stale_roots(&root.path).unwrap();
        assert_eq!(root.left_over(), 2);
        drop(busy);
        store::forget_stale_roots(&root.path).unwrap();
        assert_eq!(root.left_over(), 0);
        assert!(!root.has_record("one") && root.has_record("two"));
        assert!(local.join(digest("two")).exists());
    }

    impl Root {
        /// What an evaluation built, and read last so many days ago, with a record.
        fn import(&self, key: &str, days: u64) -> PathBuf {
            let key = digest(key);
            let name = format!("import-{key}");
            let dir = self.unfinished(&name, days, &[("a", days)]);
            self.write(&dir.join(format!("receipt-{key}.json")), "", days);
            self.date(&dir, days);
            self.import_record(&key, &name);
            dir
        }

        fn import_path(&self, key: &str) -> PathBuf {
            Runtime::path_in(&self.path, &format!("import:{key}"))
        }

        /// As [Local::imported] writes it.
        fn import_record(&self, key: &str, name: &str) {
            let shared = serde_json::json!({ "build": name, "objects": ["/nix/store/x"] });
            let text = serde_json::json!({ "pin": "00".repeat(32), "shared": shared });
            fs::write(self.import_path(key), text.to_string()).unwrap();
        }

        fn has_import_record(&self, key: &str) -> bool {
            self.import_path(&digest(key)).exists()
        }
    }

    #[test]
    fn what_evaluation_read_goes_after_a_week() {
        let root = Root::new();
        let old = root.import("old", 7);
        let new = root.import("new", 5);
        // It doesn't count as a build of the project, whichever is later.
        let last = root.build("last", 6, &[("a", 6)]);
        // `store gc` leaves all of it alone, and doesn't count it.
        let plan = garbage(&root.path, &[]).unwrap().unwrap();
        assert_eq!((plan.paths().count(), plan.unrecorded().count()), (0, 0));
        let done = collect(&root.path, &plan, None).unwrap().unwrap();
        assert_eq!(done.deleted, 0);

        root.looked();
        let off = AutoGcPolicy {
            enabled: false,
            ..AutoGcPolicy::default()
        };
        assert_eq!(root.auto_with(&off, 0, None), 0);
        assert_eq!(root.auto(0, None), 1);
        assert!(!old.exists() && new.exists() && last.exists());
        assert!(!root.has_import_record("old") && root.has_import_record("new"));
        assert_eq!(root.left_over(), 0);
    }

    #[test]
    fn with_little_space_the_oldest_that_nobody_reads_goes() {
        let root = Root::new();
        let read = root.import("read", 3);
        let old = root.import("old", 2);
        let last = root.build("last", 4, &[("a", 4)]);
        fs::write(old.join("store/file"), "x".repeat(100_000)).unwrap();
        root.date(&old, 2);
        root.looked();
        // As a session has it that evaluated and builds next.
        let session = File::open(&read).unwrap();
        rustix::fs::flock(&session, FlockOperation::NonBlockingLockShared).unwrap();
        let session = FileLock::held(session);
        assert_eq!(root.auto(0, Some(0)), 1);
        assert!(read.exists() && !old.exists() && last.exists());
        // An evaluation holds the runtime lock while it reads.
        drop(session);
        let evaluation = Runtime::open(&root.path, "import").unwrap();
        assert_eq!(root.auto(0, Some(0)), 0);
        drop(evaluation);
        assert!(root.auto(0, Some(0)) > 0);
        assert!(!read.exists());
    }

    /// A record can be of another directory by now, which stays. One that lost its
    /// directory stops no collection.
    #[test]
    fn a_killed_collection_of_what_evaluation_read_is_finished() {
        let root = Root::new();
        let (one, two) = (digest("one"), digest("two"));
        let dir = root.import("one", 9);
        root.write(&dir.join(format!("receipt-{two}.json")), "", 9);
        let other = root.import("two", 0);
        let second = format!("import-{one}-2");
        let left = |dir: &Path, name: &str| {
            let to = format!("{}{name}-99999-0", store::DETACHED_PREFIX);
            fs::rename(dir, root.path.join(to)).unwrap();
        };
        left(&dir, &format!("import-{one}"));
        store::forget_stale_roots(&root.path).unwrap();
        assert_eq!(root.left_over(), 0);
        assert!(!root.has_import_record("one") && root.has_import_record("two"));
        assert!(other.exists());

        // The second directory of one name.
        let dir = root.unfinished(&second, 9, &[]);
        root.write(&dir.join(format!("receipt-{one}.json")), "", 9);
        root.import_record(&one, &second);
        left(&dir, &second);
        store::forget_stale_roots(&root.path).unwrap();
        assert!(!root.has_import_record("one"));
    }

    /// Another program can use the root, too, and any name in it.
    #[test]
    fn only_what_jdix_certainly_made_for_an_evaluation_goes() {
        let root = Root::new();
        let made = root.import("made", 50);
        let other = root.import("other", 50);
        let sign = jdix_store::state_directory(&other.join("store")).unwrap();
        remove_tree(&sign).unwrap();
        root.date(&other, 50);
        root.looked();
        assert_eq!(root.auto(0, None), 1);
        assert_eq!(root.auto(1, Some(0)), 0);
        assert!(!made.exists() && other.exists());
        // Not even a note is left there.
        assert!(!other.join("seen").exists());
        assert!(root.has_import_record("other"));
    }

    /// Another program can also do that after the collection looked.
    #[test]
    fn a_directory_that_took_the_place_of_an_evaluation_stays_as_it_is() {
        let root = Root::new();
        let old = root.import("old", 50);
        let mut closed = BTreeMap::new();
        let mut builds = evaluated(&root.path, root.now, &mut closed).unwrap();
        let mut build = builds.pop().unwrap();
        assert!(build.dir == old && builds.is_empty() && closed.is_empty());
        let state = replace(&old);
        let before = state();
        let file = old.join("file");

        // Neither a time nor a note.
        for in_use in [false, true] {
            build.in_use = in_use;
            build.used = root.now;
            keep(&build, root.now).unwrap();
            assert_eq!(state(), before);
        }

        // Neither renamed nor deleted, and the record stays.
        let Some(locks) = lock(&root.path, FlockOperation::NonBlockingLockExclusive, None).unwrap()
        else {
            panic!("the root is in use");
        };
        let group = [(build.name.clone(), old.clone())];
        let mut collected = Collected::default();
        delete_group(&root.path, locks, &group, None, &mut collected);
        assert_eq!((collected.deleted, collected.errors.len()), (0, 0));
        assert_eq!(state(), before);
        assert_eq!(fs::read_to_string(file).unwrap(), "text");
        assert_eq!(root.left_over(), 0);
        assert!(root.has_import_record("old"));

        // The same steps do delete the one that jdix made.
        let made = root.import("made", 50);
        let name = made.file_name().unwrap().to_str().unwrap().to_owned();
        assert!(detach(&root.path, &name, &made).unwrap().is_some());
        assert!(!made.exists() && !root.has_import_record("made"));
    }

    #[test]
    fn an_evaluation_that_can_not_be_read_is_named_and_keeps_no_other() {
        let root = Root::new();
        let closed = root.import("closed", 50);
        let old = root.import("old", 50);
        let build = root.build("build", 50, &[("a", 50)]);
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o300)).unwrap();
        // Nothing is closed to root.
        if fs::read_dir(&closed).is_ok() {
            return;
        }
        root.looked();
        let policy = AutoGcPolicy::default();
        let now = root.now + Duration::from_secs(60);
        let collected = auto_collect(&root.path, &policy, now, &|_| None, None).unwrap();
        assert_eq!((collected.deleted, collected.errors.len()), (2, 1));
        let said = format!("cannot read {}: ", closed.display());
        assert!(collected.errors[0].to_string().starts_with(&said));
        assert!(closed.exists() && !old.exists() && !build.exists());
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn an_evaluation_that_was_killed_before_it_had_a_store_goes() {
        let root = Root::new();
        let dir = root.import("killed", 50);
        fs::remove_dir_all(dir.join("store")).unwrap();
        root.date(&dir, 50);
        root.looked();
        assert_eq!(root.auto(0, None), 1);
        assert!(!dir.exists());
    }

    #[test]
    fn only_directories_of_evaluations_count_as_such() {
        let key = digest("x");
        for name in [format!("import-{key}"), format!("import-{key}-2")] {
            assert!(imports::is_import(&name), "{name}");
        }
        let short = format!("import-{}", &key[1..]);
        for name in [&key, "import-", "import-x", &short, &format!("shell-{key}")] {
            assert!(!imports::is_import(name), "{name}");
        }
    }

    #[test]
    fn the_automatic_collection_waits_for_a_week() {
        let root = Root::new();
        let old = root.build("old", 7, &[("a", 7)]);
        let new = root.build("new", 5, &[("a", 5)]);
        let live = root.build("live", 50, &[("a", 50)]);
        let link = root.prefix("abc", "/nix/store/x", 50);
        root.link(&link);
        root.record("live", "{\"pin\":\"\",\"prefix\":\"abc\"}");
        let unknown = root.build("unknown", 90, &[]);
        // The first time it only looks, and then not again on the same day.
        assert_eq!(root.auto(0, None), 0);
        assert_eq!(root.auto(0, None), 0);
        assert!(old.exists() && unknown.join("seen").exists());
        assert_eq!(root.auto(1, None), 1);
        assert!(!old.exists() && new.exists());
        // The last one of a project goes, too.
        assert_eq!(root.auto(2, None), 1);
        assert!(!new.exists());
        assert_eq!(root.auto(6, None), 0);
        assert_eq!(root.auto(7, None), 1);
        assert!(!unknown.exists());
        // This one counts from when its link was there last.
        fs::remove_file(root.path.join("result")).unwrap();
        fs::remove_dir_all(&link).unwrap();
        assert_eq!(root.auto(13, None), 0);
        assert_eq!(root.auto(14, None), 1);
        assert!(!live.exists());
    }

    #[test]
    fn the_automatic_collection_repeats_an_error_only_after_the_interval() {
        let root = Root::new();
        let old = root.build("old", 50, &[("a", 50)]);
        root.build("other", 1, &[]);
        root.record("other", "{");
        let policy = AutoGcPolicy {
            min_free: 1000,
            ..AutoGcPolicy::default()
        };
        let fails = |seconds| {
            let now = root.now + Duration::from_secs(seconds);
            match auto_collect(&root.path, &policy, now, &|_| Some(0), None) {
                Ok(collected) => {
                    assert_eq!(collected.deleted, 0);
                    false
                }
                Err(err) => err.to_string().starts_with("cannot read "),
            }
        };
        assert!(fails(60));
        assert!(!fails(120) && !fails(DAY));
        // The interval starts when the collection ends, a moment after the time it got.
        assert!(fails(DAY + 70) && !fails(DAY + 120));
        assert!(old.exists());
    }

    #[test]
    fn the_automatic_collection_can_be_turned_off() {
        let root = Root::new();
        let old = root.build("old", 50, &[("a", 50)]);
        root.looked();
        let off = AutoGcPolicy {
            enabled: false,
            min_free: 1000,
            ..AutoGcPolicy::default()
        };
        assert_eq!(root.auto_with(&off, 1, Some(0)), 0);
        assert!(old.exists() && !old.join("seen").exists());
    }

    #[test]
    fn a_changed_clock_deletes_nothing() {
        let root = Root::new();
        let old = root.build("old", 0, &[("a", 0)]);
        assert_eq!(root.auto(0, None), 0);
        // Forward for one command, and back.
        assert_eq!(root.auto(400, None), 0);
        assert_eq!(root.auto(1, None), 0);
        assert_eq!(root.auto(2, None), 0);
        assert!(old.exists());
        // Somebody who runs jdix every ten days gets the space back all the same.
        assert_eq!(root.auto(12, None), 0);
        assert_eq!(root.auto(22, None), 1);
    }

    #[test]
    fn little_space_takes_the_oldest_first_and_the_last_of_a_project_last() {
        let root = Root::new();
        let last = root.build("last", 50, &[("b", 50)]);
        let old = root.build("old", 3, &[("a", 3)]);
        let new = root.build("new", 1, &[("a", 1)]);
        let live = root.build("live", 60, &[("a", 60)]);
        root.prefix("abc", "/nix/store/x", 60);
        root.record("live", "{\"pin\":\"\",\"prefix\":\"abc\"}");
        let unknown = root.build("unknown", 90, &[]);
        assert_eq!(root.auto(0, Some(1000)), 0);
        for next in [&old, &unknown, &last, &new] {
            assert!(next.exists());
            // One is enough for the single byte that is missing. An empty one takes no
            // space on APFS.
            let time = modified(next).unwrap().unwrap();
            fs::write(next.join("store/file"), [1; 5000]).unwrap();
            File::open(next).unwrap().set_modified(time).unwrap();
            assert_eq!(root.auto(0, Some(999)), 1);
            assert!(!next.exists());
        }
        assert_eq!(root.auto(0, Some(0)), 0);
        assert!(live.exists());
    }

    #[test]
    fn existing_calls_delete_no_local_build() {
        let root = Root::new();
        let old = root.build("old", 50, &[("a", 50)]);
        root.build("new", 40, &[("a", 40)]);
        root.looked();
        let policy = AutoGcPolicy {
            interval_secs: 0,
            grace_secs: 0,
            min_free: u64::MAX,
            ..AutoGcPolicy::default()
        };
        store::auto_gc(&root.path, &policy).unwrap();
        store::auto_gc_store(&root.path, &policy, true).unwrap();
        assert!(old.exists() && !old.join("seen").exists());
    }

    #[test]
    fn a_note_with_another_link_does_not_count() {
        let root = Root::new();
        let one = root.build("one", 50, &[("a", 1)]);
        let two = root.build("two", 40, &[("a", 40)]);
        let note = one.join(format!("used-{}", digest("a")));
        fs::hard_link(&note, root.path.join("other")).unwrap();
        root.date(&one, 50);
        // Then nobody can tell which project it is for.
        root.see(&one, 7);
        root.check(&[]);
        let unrecorded = || garbage(&root.path, &[]).unwrap().unwrap().unrecorded.len();
        assert_eq!(unrecorded(), 1);
        fs::remove_file(&note).unwrap();
        symlink(root.path.join("other"), &note).unwrap();
        root.date(&one, 50);
        assert_eq!(unrecorded(), 1);
        root.looked();
        assert_eq!(root.auto(0, None), 2);
        assert!(!one.exists() && !two.exists());
    }

    #[test]
    fn a_time_in_the_future_is_no_order() {
        let root = Root::new();
        let future = root.build("future", 50, &[("a", 50)]);
        root.build("new", 40, &[("a", 40)]);
        let old = root.build("old", 60, &[("a", 60)]);
        let note = File::open(future.join(format!("used-{}", digest("a")))).unwrap();
        let time = root.now + Duration::from_secs(100 * DAY);
        note.set_modified(time).unwrap();
        root.check(&[&old]);
        // It can be the last one all the same. The automatic collection doesn't ask that.
        root.see(&future, 30);
        root.check(&[&old]);
        root.looked();
        let policy = AutoGcPolicy {
            grace_secs: 45 * DAY,
            ..AutoGcPolicy::default()
        };
        assert_eq!(root.auto_with(&policy, 0, None), 1);
        assert_eq!(root.auto(1, None), 2);
        assert!(!old.exists() && !future.exists());
    }

    #[test]
    fn only_directories_that_jdix_made_count() {
        let root = Root::new();
        let old = root.remote("old", 50);
        let local = root.path.join("local");
        let inside = root.unfinished("inside", 50, &[]);
        root.unfinished(&digest("x").to_uppercase(), 50, &[]);
        root.unfinished(&format!("other-{}", digest("x")), 50, &[]);
        root.unfinished(&digest("x")[1..], 50, &[]);
        symlink(&inside, local.join(digest("link"))).unwrap();
        fs::write(local.join(digest("file")), "").unwrap();
        fs::create_dir(local.join(digest("foreign"))).unwrap();
        root.date(&local.join(digest("foreign")), 50);
        root.check(&[&old]);

        let moved = root.path.join("moved");
        fs::rename(&local, &moved).unwrap();
        symlink(&moved, &local).unwrap();
        root.check(&[]);
        fs::remove_file(&local).unwrap();
        root.check(&[]);
    }

    #[test]
    fn nothing_is_old_if_something_cannot_be_read() {
        let root = Root::new();
        root.remote("old", 50);
        root.build("other", 1, &[]);
        root.record("other", "{");
        let error = root.result().unwrap_err().to_string();
        let record = Runtime::path_in(&root.path, &format!("local:{}", digest("other")));
        let start = format!("cannot read {}: ", record.display());
        assert!(error.starts_with(&start), "{error}");
        root.record("other", "{\"version\":9}");
        assert!(root.result().is_err());
        root.record("other", "{\"pin\":\"\"}");
        assert!(root.result().is_ok());

        let prefix = root.prefix("abc", "/nix/store/x", 1);
        root.link(&prefix);
        fs::write(prefix.join(MARKER), "{").unwrap();
        assert!(root.result().is_err());
        // One that is still being made.
        fs::remove_file(prefix.join(MARKER)).unwrap();
        assert!(root.result().is_ok());
    }

    #[test]
    fn a_running_build_or_collection_is_not_waited_for() {
        let root = Root::new();
        let old = root.remote("old", 50);
        let runtime = Runtime::open(&root.path, "x").unwrap();
        assert!(root.result().unwrap().is_none());
        drop(runtime);
        let lock = store_lock(&root.path, FlockOperation::LockExclusive).unwrap();
        assert!(garbage(&root.path, &[]).unwrap().is_none());
        drop(lock);
        root.check(&[&old]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn low_space_takes_inputs_that_nothing_uses_before_more_builds() {
        let root = Root::new();
        let store = root.path.join("inputs/store");
        crate::fs::private_dir(&root.path.join("inputs")).unwrap();
        crate::fs::private_dir(&store).unwrap();
        let input = |letter: &str| {
            let name = format!("{}-source", letter.repeat(32));
            fs::create_dir(store.join(&name)).unwrap();
            fs::write(store.join(&name).join("file"), [1; 5000]).unwrap();
            name
        };
        let import = |name: &str, days| {
            root.unfinished(&format!("import-{}", digest(name)), days, &[("a", days)])
        };
        let user = import("user", 90);
        for n in 0..5 {
            import(&n.to_string(), 80);
        }
        root.looked();
        let policy = AutoGcPolicy {
            min_free: 1000,
            max_free: 2000,
            ..AutoGcPolicy::default()
        };
        // Only the inputs count.
        let collect = |input: &str| {
            let gone = || !store.join(input).exists();
            let available = |_| Some(if gone() { 5000 } else { 0 });
            let now = root.now + Duration::from_secs(60);
            let collected = auto_collect(&root.path, &policy, now, &available, None).unwrap();
            assert!(collected.errors.is_empty(), "{:?}", collected.errors);
            assert!(gone() && collected.freed_bytes >= 5000);
            collected.deleted
        };
        let (used, unused) = (input("a"), input("b"));
        root.write(&user.join("inputs"), &format!("/nix/store/{used}\n"), 90);
        root.date(&user, 90);
        assert_eq!(collect(&unused), 0);
        assert!(user.exists() && store.join(&used).exists());
        // It goes with its user, and before the other builds.
        assert_eq!(collect(&used), 1);
        assert!(!user.exists());
    }

    #[test]
    fn a_lock_that_fails_after_the_inputs_went_is_reported_with_the_rest() {
        let root = Root::new();
        let build = root.unfinished(&format!("import-{}", digest("a")), 90, &[("a", 90)]);
        root.looked();
        let policy = AutoGcPolicy {
            min_free: 1000,
            max_free: 2000,
            ..AutoGcPolicy::default()
        };
        // The second look at the free space comes with the locks taken. Each one after that
        // finds a directory in place of the file.
        let looks = Cell::new(0);
        let available = |_| {
            looks.set(looks.get() + 1);
            if looks.get() == 2 {
                let file = root.path.join("gc.lock");
                fs::remove_file(&file).unwrap();
                fs::create_dir(&file).unwrap();
            }
            Some(0)
        };
        let now = root.now + Duration::from_secs(60);
        let collected = auto_collect(&root.path, &policy, now, &available, None).unwrap();
        assert!(collected.triggered_by_low_space);
        assert_eq!((collected.deleted, collected.errors.len()), (0, 2));
        assert!(build.exists());
    }

    /// Whether builds could run each time that a wait was reported.
    struct Free(PathBuf, RefCell<Vec<bool>>);

    impl Reporter for Free {
        fn progress(&self, _: &str) {
            let free = Runtime::try_lock(&self.0).unwrap().is_some();
            self.1.borrow_mut().push(free);
        }
    }

    #[test]
    fn builds_do_not_wait_while_a_collection_waits_for_another() {
        let root = Root::new();
        let free = Free(root.path.clone(), RefCell::default());
        let busy = store_lock(&root.path, FlockOperation::LockExclusive).unwrap();
        // A lock that has no limit would get it then.
        let other = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(4));
            drop(busy);
        });
        let patience = Patience::new(Duration::from_secs(2), "", &free);
        let wanted = FlockOperation::NonBlockingLockExclusive;
        assert!(lock(&root.path, wanted, Some(&patience)).unwrap().is_none());
        assert_eq!(*free.1.borrow(), [true]);
        other.join().unwrap();
        let patience = Patience::new(Duration::from_secs(20), "", &free);
        assert!(lock(&root.path, wanted, Some(&patience)).unwrap().is_some());
    }

    #[test]
    fn a_collection_that_waited_for_another_does_not_look_again() {
        let root = Root::new();
        // All times count from this one. The collection adds how long it waited, which is
        // far more than the moment after which the other one looked.
        let start = root.now;
        let time = start + Duration::from_millis(1);
        let looked = |at: SystemTime| stamp(&root.path, at, Due::Now).unwrap();
        looked(start - Duration::from_secs(5 * DAY));
        let busy = Runtime::open(&root.path, "x").unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_secs(1));
                looked(time);
                drop(busy);
            });
            let patience = Patience::new(Duration::from_secs(20), "", &crate::Quiet);
            let policy = AutoGcPolicy {
                min_free: 0,
                ..AutoGcPolicy::default()
            };
            auto_collect(&root.path, &policy, start, &|_| None, Some(&patience)).unwrap();
        });
        let last = modified(&root.path.join(STAMP)).unwrap().unwrap();
        assert_eq!(last, time);
    }

    #[test]
    fn space_is_counted_in_blocks_and_once() {
        let dir = tempfile::tempdir().unwrap();
        let (one, two) = (dir.path().join("one"), dir.path().join("two"));
        let freed = |paths: &[&Path]| {
            let mut freed = Freed::default();
            paths.iter().for_each(|path| freed.add(path));
            freed.bytes()
        };
        let blocks = |path: &Path| fs::symlink_metadata(path).unwrap().blocks() * 512;
        for path in [&one, &two] {
            fs::create_dir(path).unwrap();
        }
        let empty = blocks(&one) + blocks(&two);
        assert_eq!(freed(&[&one, &two]), empty);
        fs::write(one.join("file"), [1; 5000]).unwrap();
        File::open(one.join("file")).unwrap().sync_all().unwrap();
        let file = blocks(&one.join("file"));
        assert!(file >= 5000);
        let empty = blocks(&one) + blocks(&two);
        assert_eq!(freed(&[&one, &two]), empty + file);
        // A hole takes no space.
        let sparse = File::create(two.join("sparse")).unwrap();
        sparse.set_len(1 << 30).unwrap();
        assert!(freed(&[&two]) < 1 << 20);
        fs::remove_file(two.join("sparse")).unwrap();

        fs::hard_link(one.join("file"), two.join("file")).unwrap();
        assert_eq!(freed(&[&one]), blocks(&one));
        assert_eq!(freed(&[&one, &two]), blocks(&one) + blocks(&two) + file);
        fs::hard_link(one.join("file"), dir.path().join("kept")).unwrap();
        assert_eq!(freed(&[&one, &two]), blocks(&one) + blocks(&two));
        symlink(dir.path(), two.join("link")).unwrap();
        let link = blocks(&two.join("link"));
        assert_eq!(freed(&[&two]), blocks(&two) + link);
        assert_eq!(freed(&[&dir.path().join("none")]), 0);
    }
}
