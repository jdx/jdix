//! Result links as GC roots, store-path lookups and `jdix store gc`.
//!
//! Each kept prefix `<root>/<id>` holds a marker naming its logical output and
//! realised path. A root record in `<root>/roots` names a link the user owns,
//! such as `result` or a `--profile` generation. Collection keeps every prefix a
//! live link points into and removes the rest.
use crate::old_builds::Uses;
use crate::realise::{self, KeptMarker, MARKER, Marker, Realised};
use crate::{Error, Result};
use jdix_core::{FileLock, sealed};
use rustix::fs::{AtFlags, FlockOperation, Mode, OFlags, fstat, renameat, statat, unlinkat};
use rustix::io::Errno;
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const AUTO_GC_STAMP: &str = "gc.last";
pub(crate) const DETACHED_PREFIX: &str = ".gc-removing-";
static DETACH_SEQ: AtomicU64 = AtomicU64::new(0);

/// Default minimum seconds between routine automatic GC checks (24 hours).
pub const DEFAULT_AUTO_GC_INTERVAL_SECS: u64 = 24 * 60 * 60;
/// Default minimum seconds an unrooted prefix is kept since last use before
/// routine automatic GC removes it (7 days).
pub const DEFAULT_AUTO_GC_GRACE_SECS: u64 = 7 * 24 * 60 * 60;
/// Default maximum prefixes removed in one routine automatic GC pass.
pub const DEFAULT_AUTO_GC_MAX_DELETIONS: usize = 64;

/// Policy for opportunistic automatic garbage collection of unrooted prefixes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoGcPolicy {
    /// Enable automatic GC. When `false`, [auto_gc] is a no-op.
    pub enabled: bool,
    /// Minimum seconds between routine scheduled checks.
    pub interval_secs: u64,
    /// Minimum seconds an unrooted prefix is kept since last use before routine
    /// collection removes it.
    pub grace_secs: u64,
    /// When free bytes on the store filesystem drop below this threshold,
    /// collect oldest unrooted prefixes immediately (even inside the grace
    /// window) until free space reaches `max_free` or no garbage remains.
    /// Mirrors Nix's `min-free` setting (`0` disables the threshold).
    pub min_free: u64,
    /// Target free bytes for a low-space collection triggered by `min_free`.
    /// Mirrors Nix's `max-free` setting. When `0` or `<= min_free`, frees
    /// until available space reaches `min_free`.
    pub max_free: u64,
    /// Maximum prefixes to remove in a single routine pass so opportunistic
    /// collection stays bounded (ignored during `min_free` pressure).
    pub max_deletions: usize,
}

impl Default for AutoGcPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_secs: DEFAULT_AUTO_GC_INTERVAL_SECS,
            grace_secs: DEFAULT_AUTO_GC_GRACE_SECS,
            min_free: 0,
            max_free: 0,
            max_deletions: DEFAULT_AUTO_GC_MAX_DELETIONS,
        }
    }
}

/// Summary of one [auto_gc] pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AutoGcReport {
    pub deleted: usize,
    pub freed_bytes: u64,
    pub triggered_by_low_space: bool,
}

/// Shared locks on the prefixes this process uses, held until it exits.
/// `store gc` deletes only a prefix it can lock exclusively.
static HELD: Mutex<Vec<(PathBuf, File)>> = Mutex::new(Vec::new());

/// Hold a shared lock on prefix `dir` for the rest of this process. This
/// waits while `store gc` deletes it, so check the prefix again after.
/// Prefix ids are short, so another command may have made a new prefix of
/// the same name meanwhile. The lock doesn't cover that one: it is NotFound.
pub(crate) fn hold(dir: &Path) -> io::Result<()> {
    hold_opened(dir, File::open(dir)?)
}

/// [hold] if the prefix is `usable` once it is locked. Otherwise it is NotFound and not
/// held. With `try_only`, it is an error if `store gc` has it now.
pub(crate) fn hold_if(dir: &Path, try_only: bool, usable: impl Fn() -> bool) -> io::Result<()> {
    let operation = match try_only {
        true => FlockOperation::NonBlockingLockShared,
        false => FlockOperation::LockShared,
    };
    hold_with(dir, File::open(dir)?, operation, usable)
}

fn hold_opened(dir: &Path, file: File) -> io::Result<()> {
    hold_with(dir, file, FlockOperation::LockShared, || true)
}

fn hold_with(
    dir: &Path,
    file: File,
    operation: FlockOperation,
    usable: impl Fn() -> bool,
) -> io::Result<()> {
    rustix::fs::flock(&file, operation)?;
    let same = || -> io::Result<bool> {
        let (held, now) = (file.metadata()?, dir.symlink_metadata()?);
        Ok((held.dev(), held.ino()) == (now.dev(), now.ino()))
    };
    let checked = match same() {
        Ok(true) if usable() => Ok(()),
        Ok(_) => Err(io::ErrorKind::NotFound.into()),
        Err(err) => Err(err),
    };
    if checked.is_err() {
        // Closing it is not enough, see [store_lock].
        let _ = rustix::fs::flock(&file, FlockOperation::Unlock);
        return checked;
    }
    let mut held = HELD.lock().unwrap_or_else(PoisonError::into_inner);
    // One lock is enough, and each needs an open file.
    if (held.iter()).any(|(other, held)| other == dir && is_same(held, &file.metadata())) {
        let _ = rustix::fs::flock(&file, FlockOperation::Unlock);
    } else {
        held.push((dir.to_owned(), file));
    }
    Ok(())
}

/// Whether `file` is the one with this metadata.
fn is_same(file: &File, other: &io::Result<fs::Metadata>) -> bool {
    let id = |meta: &fs::Metadata| (meta.dev(), meta.ino());
    matches!((file.metadata(), other), (Ok(file), Ok(other)) if id(&file) == id(other))
}

/// Close the lock on `dir`, a prefix in `root` that this process has deleted unused. A new
/// prefix that has got the same name since stays held.
///
/// Not while a collection lists the prefixes: it can have opened this one, and with the
/// lock it would later delete whatever has the name then. The lock stays in that case.
pub(crate) fn forget_deleted(root: &Path, dir: &Path) {
    let Ok(_store) = store_lock(root, FlockOperation::NonBlockingLockShared) else {
        return;
    };
    let mut held = HELD.lock().unwrap_or_else(PoisonError::into_inner);
    let now = dir.symlink_metadata();
    let gone = matches!(&now, Err(err) if err.kind() == io::ErrorKind::NotFound);
    held.retain(|(held, file)| held != dir || !(gone || now.is_ok() && !is_same(file, &now)));
}

/// Stop holding `dir`, as if this process had ended.
#[cfg(test)]
pub(crate) fn forget_held(dir: &Path) {
    let mut held = HELD.lock().unwrap_or_else(PoisonError::into_inner);
    held.retain(|(held, file)| {
        let other = held != dir;
        if !other {
            rustix::fs::flock(file, FlockOperation::Unlock).unwrap();
        }
        other
    });
}

/// The prefixes this process holds. Before it execs a program, a CLI can
/// pass them to a helper process that calls [hold_prefixes], so they stay
/// held while the program runs. The locks are never handed to the program
/// itself, which could close them.
pub fn held_prefixes() -> Vec<PathBuf> {
    HELD.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .map(|(dir, _)| dir.clone())
        .collect()
}

/// Hold shared locks on `dirs` for the rest of this process, as a helper
/// does for a program its parent execs. A prefix that is gone is skipped.
pub fn hold_prefixes(dirs: &[PathBuf]) -> io::Result<()> {
    for dir in dirs {
        match hold(dir) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// The store-wide lock: shared while a prefix is created or a root is
/// registered, exclusive while `store gc` picks what to delete and while it
/// deletes each prefix.
///
/// Dropping it unlocks it explicitly, as with every lock here but those in
/// [HELD]. A child that another thread is just starting shares this
/// process's descriptors until it execs. If the lock were only closed, that
/// child would keep it for a moment, and the next collection step, which
/// never waits, would take the store or the prefix for busy.
pub(crate) fn store_lock(root: &Path, operation: FlockOperation) -> io::Result<FileLock> {
    let file = store_lock_file(root)?;
    rustix::fs::flock(&file, operation)?;
    Ok(FileLock::held(file))
}

/// The file of [store_lock], not locked yet.
pub(crate) fn store_lock_file(root: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(root.join("gc.lock"))
}

fn roots_dir(root: &Path) -> Result<PathBuf> {
    let dir = root.join("roots");
    crate::fs::private_dir(&dir)?;
    Ok(dir)
}

/// Point `link` at `target`, replacing an existing symlink, and record it as
/// a root. Anything other than a symlink at `link` is left alone.
pub fn link_root(root: &Path, link: &Path, target: &Path) -> Result<()> {
    // `store gc` deletes only under the exclusive store lock, so a target
    // that is here now stays until its root is recorded.
    let _store = store_lock(root, FlockOperation::LockShared)?;
    if let Err(err) = target.symlink_metadata() {
        return Err(Error::msg(format!("{}: {err}", target.display())));
    }
    match link.symlink_metadata() {
        Ok(meta) if !meta.file_type().is_symlink() => {
            return Err(Error::msg(format!(
                "cannot create symlink '{}': a file is in the way",
                link.display()
            )));
        }
        _ => {}
    }
    let parent = match link.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_owned(),
        _ => PathBuf::from("."),
    };
    // Create beside the link, then rename over it, so the link is never missing.
    let temp = parent.join(format!(
        ".{}.jdix-tmp-{}",
        link.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        std::process::id()
    ));
    let _ = fs::remove_file(&temp);
    symlink(target, &temp)?;
    fs::rename(&temp, link).inspect_err(|_| {
        let _ = fs::remove_file(&temp);
    })?;
    record(root, link)
}

/// Record `link` as a root. The record is a symlink to the absolute link
/// path. What `link` points to must still exist, as for [link_root].
pub fn register(root: &Path, link: &Path) -> Result<()> {
    let _store = store_lock(root, FlockOperation::LockShared)?;
    if let Err(err) = fs::metadata(link) {
        return Err(Error::msg(format!("{}: {err}", link.display())));
    }
    record(root, link)
}

// Under the shared store lock.
fn record(root: &Path, link: &Path) -> Result<()> {
    let absolute = std::path::absolute(link)?;
    let dir = roots_dir(root)?;
    let name = hex::encode(Sha256::digest(absolute.as_os_str().as_bytes()));
    let record = dir.join(&name);
    if fs::read_link(&record).is_ok_and(|t| t == absolute) {
        return Ok(());
    }
    let temp = dir.join(format!("{name}.tmp-{}", std::process::id()));
    let _ = fs::remove_file(&temp);
    symlink(&absolute, &temp)?;
    fs::rename(&temp, &record)?;
    Ok(())
}

fn read_marker(dir: &Path) -> Option<Marker> {
    let mut marker: Marker = serde_json::from_slice(&fs::read(dir.join(MARKER)).ok()?).ok()?;
    // jdix 1.6.0 and earlier wrote the program that `run` started.
    marker.path = output_of(dir, marker.path);
    Some(marker)
}

/// The output in the prefix `dir` that `path` is or is in. A development shell is the
/// whole prefix.
pub(crate) fn output_of(dir: &Path, path: PathBuf) -> PathBuf {
    let outputs = dir.join("r");
    let name = path.strip_prefix(&outputs).ok();
    match name.and_then(|path| path.iter().next()) {
        Some(name) => outputs.join(name),
        None => path,
    }
}

/// Whether this version relocated what is in the kept prefix `dir`.
pub(crate) fn is_current(dir: &Path) -> bool {
    made_by(dir) == Some(jdix_relocate::TRANSFORM_VERSION)
}

/// The [KeptMarker::transform_version] of the kept prefix `dir`.
pub(crate) fn made_by(dir: &Path) -> Option<u32> {
    let kept = fs::read(dir.join(MARKER)).ok()?;
    let kept = serde_json::from_slice::<KeptMarker>(&kept).ok()?;
    Some(kept.transform_version)
}

/// Whether an earlier version of jdix relocated a realised path of the store
/// at `root`, which can have changed text in programs. Building the path from
/// its flake relocates it again.
pub fn is_outdated(root: &Path, realised: &Realised) -> bool {
    let id = realised.path.strip_prefix(root).ok();
    let id = id.and_then(|path| path.iter().next());
    id.is_some_and(|id| !is_current(&root.join(id)))
}

/// Kept prefixes and their markers.
pub(crate) fn prefixes(root: &Path) -> Result<Vec<(PathBuf, Option<Marker>)>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // Prefix ids are short; everything else under the root has a longer name.
        if name.len() > 4 || !entry.file_type()?.is_dir() {
            continue;
        }
        let marker = read_marker(&entry.path());
        found.push((entry.path(), marker));
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(found)
}

/// The logical path of a realised output that `text` names, so jdix's own
/// printed paths work as installables. A symlink such as `result` counts.
pub fn logical_for(root: &Path, text: &str) -> Option<String> {
    let path = Path::new(text);
    if !path.is_absolute() && !text.starts_with('.') {
        return None;
    }
    let path = fs::canonicalize(path).ok()?;
    let root = fs::canonicalize(root).ok()?;
    if !path.starts_with(&root) {
        return None;
    }
    prefixes(&root).ok()?.into_iter().find_map(|(_, marker)| {
        let marker = marker?;
        let realised = fs::canonicalize(&marker.path).ok()?;
        (realised == path).then_some(marker.logical)
    })
}

/// Update the last-used timestamp on a prefix's marker so routine automatic GC
/// keeps recently reused unrooted prefixes warm. Errors are ignored so a
/// read-only or missing marker never disrupts reuse.
pub fn touch_prefix(dir: &Path) {
    touch_prefix_at(dir, unix_now());
}

/// Update the last-used timestamp on each prefix's marker, e.g. when a
/// long-running process holding those prefixes exits.
pub fn touch_prefixes(dirs: &[PathBuf]) {
    let now = unix_now();
    for dir in dirs {
        touch_prefix_at(dir, now);
    }
}

fn touch_prefix_at(dir: &Path, now: u64) {
    let path = dir.join(MARKER);
    if let Ok(file) = File::options().write(true).open(&path) {
        let _ = file.set_modified(UNIX_EPOCH + Duration::from_secs(now));
    }
}

/// Find a realised output by its logical path.
pub fn find_realised(root: &Path, logical: &str) -> Result<Option<Realised>> {
    find_realised_in(root, logical, |_| true)
}

/// Like [find_realised], but only in a prefix that has everything the output
/// uses, not in one that refers to shared files.
pub fn find_self_contained(root: &Path, logical: &str) -> Result<Option<Realised>> {
    find_realised_in(root, logical, |dir| !crate::share::uses(dir))
}

fn find_realised_in(
    root: &Path,
    logical: &str,
    wanted: impl Fn(&Path) -> bool,
) -> Result<Option<Realised>> {
    let mut prefixes = prefixes(root)?;
    // An earlier version may have changed text in programs.
    prefixes.sort_by_cached_key(|(dir, marker)| {
        let matches = marker.as_ref().is_some_and(|m| m.logical == logical);
        !(matches && is_current(dir))
    });
    for (dir, marker) in prefixes {
        if let Some(marker) = marker
            && marker.logical == logical
            && marker.path.starts_with(&dir)
            && wanted(&dir)
            && hold(&dir).is_ok()
            // The prefix held now may be a newer one than the marker's.
            && read_marker(&dir).is_some_and(|now| {
                now.logical == marker.logical && now.path == marker.path
            })
            && marker.path.symlink_metadata().is_ok()
        {
            touch_prefix(&dir);
            return Ok(Some(Realised { path: marker.path }));
        }
    }
    Ok(None)
}

/// The prefixes live roots point into, and the records of roots that are
/// gone. Reading them changes nothing.
struct Roots {
    live: Vec<PathBuf>,
    stale: Vec<PathBuf>,
}

/// The prefixes that live roots point into. The caller holds the store lock.
pub(crate) fn rooted(root: &Path) -> Result<Vec<PathBuf>> {
    Ok(roots(root)?.live)
}

/// A link that is missing, or no longer a symlink, is no longer a root.
/// One that cannot be read may still be: say so rather than guess.
fn roots(root: &Path) -> Result<Roots> {
    let dir = roots_dir(root)?;
    let mut roots = Roots {
        live: Vec::new(),
        stale: Vec::new(),
    };
    for entry in fs::read_dir(&dir)? {
        let record = entry?.path();
        let Ok(link) = fs::read_link(&record) else {
            continue;
        };
        let targets = match fs::read_link(&link) {
            Ok(target) => resolve_profile(&link, target),
            Err(err) if gone(&err) => Vec::new(),
            Err(err) => {
                return Err(Error::msg(format!(
                    "cannot read garbage collector root '{}': {err}",
                    link.display()
                )));
            }
        };
        // A link that now points elsewhere is no longer a root either.
        let mut stale = true;
        for rel in targets.iter().filter_map(|t| t.strip_prefix(root).ok()) {
            stale = false;
            if let Some(first) = rel.components().next() {
                roots.live.push(root.join(first));
            }
        }
        if stale {
            roots.stale.push(record);
        }
    }
    Ok(roots)
}

fn gone(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory | io::ErrorKind::InvalidInput
    )
}

/// Drop the records of roots that are gone. `store gc` does this only when
/// it collects, never for `--dry-run`.
pub fn forget_stale_roots(root: &Path) -> Result<()> {
    // No root is registered meanwhile, so a record rewritten for a link
    // that came back is never dropped.
    {
        let _store = store_lock(root, FlockOperation::LockExclusive)?;
        for record in roots(root)?.stale {
            match fs::remove_file(&record) {
                Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err.into()),
                _ => {}
            }
        }
        record_last_gc(root, unix_now());
    }
    sweep_detached(root);
    Ok(())
}

// A profile link points at a generation link beside it; follow that hop. An output
// can be a link too, which may lead out of its prefix, so both count.
fn resolve_profile(link: &Path, target: PathBuf) -> Vec<PathBuf> {
    let target = match (target.is_relative(), link.parent()) {
        (true, Some(parent)) => parent.join(target),
        _ => target,
    };
    match fs::read_link(&target) {
        Ok(next) if next.is_absolute() => vec![target, next],
        _ => vec![target],
    }
}

pub(crate) fn tree_size(path: &Path) -> u64 {
    let Ok(meta) = path.symlink_metadata() else {
        return 0;
    };
    if !meta.is_dir() {
        return meta.len();
    }
    fs::read_dir(path)
        .map(|entries| entries.flatten().map(|e| tree_size(&e.path())).sum::<u64>())
        .unwrap_or(0)
}

/// Sizes as upstream's `-h` format prints them: `273.0 KiB`.
pub fn human(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// A kept prefix no live root points into, locked so that nothing starts
/// using it until it is deleted or dropped.
#[derive(Debug)]
pub struct Garbage {
    pub dir: PathBuf,
    /// The logical store path it held, if its marker is readable.
    pub logical: Option<String>,
    root: PathBuf,
    /// For all that were found together, read only if one is deleted.
    uses: Arc<Mutex<Option<Uses>>>,
    lock: FileLock,
}

impl Garbage {
    /// Why [delete] had to keep any of those that were found together, besides a new
    /// root. Each reason only once.
    pub fn errors(&self) -> Vec<Error> {
        let mut uses = self.uses.lock().unwrap_or_else(PoisonError::into_inner);
        uses.as_mut().map(Uses::errors).unwrap_or_default()
    }
}

#[cfg(test)]
type Renamed = Box<dyn FnOnce() -> io::Result<()>>;

#[cfg(test)]
thread_local! {
    /// Called by [garbage] with each dead prefix that it listed.
    static LISTED: std::cell::Cell<fn(&Path)> = const { std::cell::Cell::new(|_| ()) };
    /// Then with each that it opened, before it tries to lock it.
    static OPENED: std::cell::Cell<fn(&Path)> = const { std::cell::Cell::new(|_| ()) };
    /// Called once by [detach_prefix], between its check and the rename.
    pub(crate) static CHECKED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    /// Called once by [rename_opened], between its first rename and its check, which fails
    /// if this does.
    static RENAMED: std::cell::RefCell<Option<Renamed>> =
        const { std::cell::RefCell::new(None) };
}

/// Every prefix no live root points into and no process uses, in order.
/// A prefix still being written, or that a running program uses, is
/// skipped. Nothing is changed, so `--dry-run` can use it.
pub fn garbage(root: &Path) -> Result<Vec<Garbage>> {
    // No prefix is created and no root registered while this one looks.
    let _store = store_lock(root, FlockOperation::LockExclusive)?;
    let live = roots(root)?.live;
    let mut garbage = Vec::new();
    let uses = Arc::default();
    for (dir, marker) in prefixes(root)? {
        if live.contains(&dir) {
            continue;
        }
        #[cfg(test)]
        LISTED.get()(&dir);
        let lock = match File::open(&dir) {
            Ok(file) => file,
            // A command removes its own unused prefix without the store lock.
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        };
        #[cfg(test)]
        OPENED.get()(&dir);
        match rustix::fs::flock(&lock, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {}
            Err(rustix::io::Errno::WOULDBLOCK) => continue,
            Err(err) => return Err(io::Error::from(err).into()),
        }
        garbage.push(Garbage {
            dir,
            logical: marker.map(|m| m.logical),
            root: root.to_owned(),
            uses: Arc::clone(&uses),
            lock: FileLock::held(lock),
        });
    }
    Ok(garbage)
}

/// A free name under `root` for what was called `name`. [sweep_detached] deletes what has
/// such a name, unless it is locked.
pub(crate) fn detached_name(root: &Path, name: &str) -> PathBuf {
    let pid = std::process::id();
    loop {
        let seq = DETACH_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = root.join(format!("{DETACHED_PREFIX}{name}-{pid}-{seq}"));
        let is_free = |path: &Path| path.symlink_metadata().is_err();
        if is_free(&candidate) && is_free(&unchecked_name(&candidate)) {
            return candidate;
        }
    }
}

/// What is to get the [detached_name] `to` is called this until it was checked. No
/// collection deletes what has such a name.
fn unchecked_name(to: &Path) -> PathBuf {
    let name = to.file_name().unwrap_or_default().to_string_lossy();
    to.with_file_name(format!("kept{name}"))
}

/// Detach `dir` to a unique hidden sibling name under `root`, then unlink its
/// marker. Must be called while holding the exclusive store lock and an
/// exclusive lock on `opened`, which is `dir` as the caller checked it. Because
/// the rename runs before unlinking the marker,
/// a failed rename leaves `dir` intact; once renamed, no concurrent reader or
/// `link_root` can observe or reuse the prefix, so recursive deletion can
/// proceed after releasing the store lock.
///
/// Only `opened` itself is detached. None if something else is at `dir`, which then stays
/// there, or nothing.
pub(crate) fn detach_prefix(root: &Path, dir: &Path, opened: &File) -> io::Result<Option<PathBuf>> {
    let (Some(beside), Some(name)) = (dir.parent(), dir.file_name()) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let from = match open_directory(beside) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        from => from?,
    };
    if !is_in(opened, &from, name)? {
        return Ok(None);
    }
    #[cfg(test)]
    if let Some(change) = CHECKED.take() {
        change();
    }
    let detached = detach_to(&[root, beside], &name.to_string_lossy(), |to| {
        rename_opened(opened, (&from, dir), to)
    });
    let detached = match detached {
        Ok((detached, true)) => detached,
        Ok((_, false)) => return Ok(None),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    match unlinkat(opened, MARKER, AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => Ok(Some(detached)),
        Err(err) => Err(err.into()),
    }
}

/// Rename `dir`, which is in `from`, to `to`, a free [detached_name], if it is the directory
/// `opened`. No system call renames an opened directory, so this looks at what it renamed,
/// and puts back anything else. False if it did that. Only what was checked ever has the
/// name `to`: another collection can delete that at once, and so can the next one if this
/// process is killed.
fn rename_opened(opened: &File, (from, dir): (&File, &Path), to: &Path) -> io::Result<bool> {
    let unchecked = unchecked_name(to);
    let (Some(name), Some(place), Some(new), Some(kept)) = (
        dir.file_name(),
        to.parent(),
        to.file_name(),
        unchecked.file_name(),
    ) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let place_dir = open_directory(place)?;
    let id = |parent: &File, name: &OsStr| {
        let stat = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW).ok()?;
        Some((stat.st_dev, stat.st_ino))
    };
    renameat(from, name, &place_dir, kept)?;
    let renamed = id(&place_dir, kept);
    let checked = is_in(opened, &place_dir, kept);
    #[cfg(test)]
    let checked = match RENAMED.take() {
        Some(change) => change().and_then(|()| is_in(opened, &place_dir, kept)),
        None => checked,
    };
    let checked = match checked {
        Ok(true) => match renameat(&place_dir, kept, &place_dir, new) {
            Ok(()) => return Ok(true),
            Err(err) => Err(err.into()),
        },
        checked => checked,
    };
    let back = sealed::rename_noreplace(&place_dir, Path::new(kept), from, Path::new(name));
    let Err(err) = back else {
        return checked;
    };
    // It can have moved in spite of the error.
    let is_back = renamed.is_some() && id(from, name) == renamed;
    let now = if is_back { dir } else { &unchecked };
    let why = match checked {
        Err(err) => format!("cannot rename {}: {err}", dir.display()),
        Ok(_) => format!("another directory took the place of {}", dir.display()),
    };
    Err(io::Error::other(format!(
        "{why}; what was there is now {}: {err}",
        now.display()
    )))
}

fn open_directory(dir: &Path) -> io::Result<File> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    Ok(rustix::fs::open(dir, flags, Mode::empty())?.into())
}

/// Whether `name` in the opened directory `parent` is the opened directory `dir`.
fn is_in(dir: &File, parent: &File, name: &OsStr) -> io::Result<bool> {
    let opened = fstat(dir)?;
    match statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(there) => Ok((there.st_dev, there.st_ino) == (opened.st_dev, opened.st_ino)),
        Err(Errno::NOENT) => Ok(false),
        Err(err) => Err(err.into()),
    }
}

/// Whether `dir` is on the file system of `root`, whose free space a collection measures.
pub(crate) fn is_beside(root: &Path, dir: &Path) -> bool {
    let device = |path: &Path| path.symlink_metadata().map(|meta| meta.dev()).ok();
    !test_crosses_devices() && device(root) == device(dir)
}

/// Whether a test wants the directories in a root to be on other file systems.
fn test_crosses_devices() -> bool {
    cfg!(debug_assertions) && std::env::var_os("JDIX_TEST_CROSS_DEVICES").is_some()
}

/// Rename something called `name` to a [detached_name] in the first of `places` that is on
/// its file system: somebody can have mounted another one in the root. [sweep_detached] has
/// to look in all of them.
pub(crate) fn detach_to<T>(
    places: &[&Path],
    name: &str,
    rename: impl Fn(&Path) -> io::Result<T>,
) -> io::Result<(PathBuf, T)> {
    let mut crossed = io::Error::from(io::ErrorKind::CrossesDevices);
    for (n, place) in places.iter().enumerate() {
        // As if only the last place were on the file system.
        if n + 1 < places.len() && test_crosses_devices() {
            continue;
        }
        let to = detached_name(place, name);
        match rename(&to) {
            Err(err) if err.kind() == io::ErrorKind::CrossesDevices => crossed = err,
            renamed => return renamed.map(|value| (to, value)),
        }
    }
    Err(crossed)
}

/// Remove any detached `.gc-removing-*` directories left behind by a previously
/// interrupted deletion, skipping any that another process currently locks.
fn sweep_detached(root: &Path) {
    // The others only have some if they are on a file system of their own. What is behind
    // a link belongs to somebody else.
    let local = Some(root.join("local")).filter(|local| !local.is_symlink());
    let inputs = crate::shared_inputs::directory(root);
    let inputs = inputs
        .iter()
        .flat_map(|store| crate::shared_inputs::places(root, store));
    let places: BTreeSet<_> = [root]
        .into_iter()
        .chain(local.as_deref())
        .chain(inputs)
        .collect();
    let entries = places
        .into_iter()
        .filter_map(|place| fs::read_dir(place).ok());
    for entry in entries.flatten().flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with(DETACHED_PREFIX) {
            continue;
        }
        let path = entry.path();
        let Ok(lock) = File::open(&path) else {
            continue;
        };
        if rustix::fs::flock(&lock, FlockOperation::NonBlockingLockExclusive).is_ok() {
            let _lock = FileLock::held(lock);
            if crate::old_builds::finish(root, &path) {
                let _ = realise::remove_tree(&path);
            }
        }
    }
}

/// Delete one prefix and return the bytes it held, or `None` if a root
/// registered since [garbage] now points into it. Already gone is 0. It also stays if
/// its last use can't be noted with the local build that it is from: then
/// [Garbage::errors] says so.
pub fn delete(garbage: &Garbage) -> Result<Option<u64>> {
    // No root is registered while this one looks again and detaches.
    let detached = {
        let mut uses = garbage.uses.lock().unwrap_or_else(PoisonError::into_inner);
        let uses = match &mut *uses {
            Some(uses) => uses,
            none => none.insert(Uses::of(&garbage.root)),
        };
        let _store = store_lock(&garbage.root, FlockOperation::LockExclusive)?;
        // Another prefix can have the name by now. The lock says nothing about that one.
        match garbage.dir.symlink_metadata() {
            Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err.into()),
            now if !is_same(garbage.lock.file(), &now) => return Ok(Some(0)),
            _ => {}
        }
        if roots(&garbage.root)?.live.contains(&garbage.dir) {
            return Ok(None);
        }
        if !uses.note(&garbage.dir) {
            return Ok(None);
        }
        detach_prefix(&garbage.root, &garbage.dir, garbage.lock.file())?
    };
    let Some(detached) = detached else {
        return Ok(Some(0));
    };
    let size = tree_size(&detached);
    match realise::remove_tree(&detached) {
        Ok(()) => Ok(Some(size)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Some(0)),
        Err(err) => Err(err.into()),
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn last_gc(root: &Path) -> Option<u64> {
    let meta = fs::metadata(root.join(AUTO_GC_STAMP)).ok()?;
    meta.modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}

fn record_last_gc(root: &Path, now: u64) {
    let path = root.join(AUTO_GC_STAMP);
    if let Ok(file) = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
    {
        let _ = file.set_modified(UNIX_EPOCH + Duration::from_secs(now));
    }
}

fn prefix_last_used(dir: &Path) -> u64 {
    fs::metadata(dir.join(MARKER))
        .or_else(|_| fs::metadata(dir))
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub(crate) fn available_bytes(root: &Path) -> Option<u64> {
    Some(available(&rustix::fs::statvfs(root).ok()?))
}

pub(crate) fn available(stat: &rustix::fs::StatVfs) -> u64 {
    let block = if stat.f_frsize > 0 {
        stat.f_frsize
    } else {
        stat.f_bsize
    };
    stat.f_bavail.saturating_mul(block)
}

fn low_space_goal(
    root: &Path,
    policy: &AutoGcPolicy,
    available_override: Option<u64>,
) -> Option<u64> {
    if policy.min_free == 0 {
        return None;
    }
    available_override
        .or_else(|| available_bytes(root))
        .filter(|&avail| avail < policy.min_free)
        .map(|_| space_goal(policy))
}

/// How much free space a collection makes once there is little.
pub(crate) fn space_goal(policy: &AutoGcPolicy) -> u64 {
    policy.max_free.max(policy.min_free)
}

/// How many bytes to free if there is little free space, as [low_space_goal].
pub(crate) fn missing_space(policy: &AutoGcPolicy, available: u64) -> Option<u64> {
    (available < policy.min_free).then(|| space_goal(policy) - available)
}

/// Opportunistically reclaim unrooted, unlocked prefixes according to `policy`.
///
/// The hot path checks only `<root>/gc.last` (and `statvfs` when `min_free > 0`).
/// If another process holds the store lock, this skips immediately without
/// blocking. Live roots and prefixes held by running processes are never
/// deleted.
pub fn auto_gc(root: &Path, policy: &AutoGcPolicy) -> Result<AutoGcReport> {
    auto_gc_at(root, policy, unix_now(), None)
}

/// As [auto_gc]. Tells `warn` which prefixes have to stay because of a local build, but
/// not each time while there is little free space.
pub(crate) fn auto_gc_warning(
    root: &Path,
    policy: &AutoGcPolicy,
    warn: &dyn Fn(&Error),
) -> Result<AutoGcReport> {
    auto_gc_and(root, policy, unix_now(), || None, warn)
}

fn auto_gc_at(
    root: &Path,
    policy: &AutoGcPolicy,
    now: u64,
    available_override: Option<u64>,
) -> Result<AutoGcReport> {
    auto_gc_with(root, policy, now, || available_override)
}

fn auto_gc_with(
    root: &Path,
    policy: &AutoGcPolicy,
    now: u64,
    available_override: impl FnMut() -> Option<u64>,
) -> Result<AutoGcReport> {
    auto_gc_and(root, policy, now, available_override, &|_| ())
}

fn auto_gc_and(
    root: &Path,
    policy: &AutoGcPolicy,
    now: u64,
    mut available_override: impl FnMut() -> Option<u64>,
    warn: &dyn Fn(&Error),
) -> Result<AutoGcReport> {
    if !policy.enabled {
        return Ok(AutoGcReport::default());
    }
    let initial_low_space = low_space_goal(root, policy, available_override());
    let due = last_gc(root).is_none_or(|last| now.saturating_sub(last) >= policy.interval_secs);
    if initial_low_space.is_none() && !due {
        return Ok(AutoGcReport::default());
    }

    // Snapshot candidate paths under a brief non-blocking exclusive store lock
    // without retaining per-prefix file descriptors, then release the store
    // lock before recursive removal.
    let (low_space_target, mut candidates) = {
        let _store = match store_lock(root, FlockOperation::NonBlockingLockExclusive) {
            Ok(lock) => lock,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                return Ok(AutoGcReport::default());
            }
            Err(err) => return Err(err.into()),
        };

        // Re-measure free space and re-check the throttle timestamp under the
        // exclusive lock in case a concurrent process just freed space or ran GC.
        let low_space_target = low_space_goal(root, policy, available_override());
        if low_space_target.is_none()
            && let Some(last) = last_gc(root)
            && now.saturating_sub(last) < policy.interval_secs
        {
            return Ok(AutoGcReport::default());
        }

        let roots = roots(root)?;
        let mut candidates: Vec<(u64, PathBuf)> = Vec::new();
        for (dir, _marker) in prefixes(root)? {
            if roots.live.contains(&dir) {
                continue;
            }
            candidates.push((prefix_last_used(&dir), dir));
        }
        for record in roots.stale {
            match fs::remove_file(&record) {
                Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err.into()),
                _ => {}
            }
        }
        (low_space_target, candidates)
    };

    sweep_detached(root);

    // Evict oldest-used prefixes first (LRU).
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let mut report = AutoGcReport {
        deleted: 0,
        freed_bytes: 0,
        triggered_by_low_space: low_space_target.is_some(),
    };
    let mut preempted = false;
    let mut uses = None;
    for (last_used, dir) in candidates {
        if let Some(target_free) = low_space_target {
            if report.deleted > 0
                && available_override()
                    .or_else(|| available_bytes(root))
                    .is_some_and(|avail| avail >= target_free)
            {
                break;
            }
        } else {
            if report.deleted >= policy.max_deletions {
                break;
            }
            if now.saturating_sub(last_used) < policy.grace_secs {
                break;
            }
        }

        let uses = match &mut uses {
            Some(uses) => uses,
            none => none.insert(Uses::of(root)),
        };

        // Reacquire the store lock briefly only to recheck roots, lock this
        // single prefix, detach it, and unlink its marker. Recursive sizing
        // and removal run outside the store lock.
        let detached = {
            let _store = match store_lock(root, FlockOperation::NonBlockingLockExclusive) {
                Ok(lock) => lock,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    preempted = true;
                    break;
                }
                Err(err) => return Err(err.into()),
            };
            if roots(root)?.live.contains(&dir) {
                continue;
            }
            let lock = match File::open(&dir) {
                Ok(file) => file,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err.into()),
            };
            let lock = match rustix::fs::flock(&lock, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => FileLock::held(lock),
                Err(rustix::io::Errno::WOULDBLOCK) => {
                    // Refresh last-used time while actively held so a long-running
                    // shell or command still gets a full grace window after exit.
                    touch_prefix_at(&dir, now);
                    continue;
                }
                Err(err) => return Err(io::Error::from(err).into()),
            };
            if low_space_target.is_none()
                && now.saturating_sub(prefix_last_used(&dir)) < policy.grace_secs
            {
                continue;
            }
            // Then it stays, and the others can still go.
            if !uses.note(&dir) {
                uses.errors().iter().filter(|_| due).for_each(warn);
                continue;
            }
            match detach_prefix(root, &dir, lock.file())? {
                Some(path) => (path, lock),
                None => continue,
            }
        };

        let (detached_path, _lock) = detached;
        let size = tree_size(&detached_path);
        match realise::remove_tree(&detached_path) {
            Ok(()) => {
                report.deleted += 1;
                report.freed_bytes = report.freed_bytes.saturating_add(size);
                // Most of its size can be what only this one shared, which counts
                // before another prefix has to go. Below, an error is reported.
                if low_space_target.is_some() {
                    report.freed_bytes += collect_shared(root).unwrap_or(0);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }

    if !preempted {
        record_last_gc(root, now);
        report.freed_bytes += collect_shared(root)?;
    }
    Ok(report)
}

/// Delete the shared objects no prefix uses any more, unless another process has
/// the store locked, and return the bytes freed.
fn collect_shared(root: &Path) -> Result<u64> {
    match store_lock(root, FlockOperation::NonBlockingLockExclusive) {
        Ok(store) => Ok(crate::share::collect_locked(root, None, store)?.freed_bytes),
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => Ok(0),
        Err(err) => Err(err.into()),
    }
}

fn read_runtime_json(path: &Path) -> io::Result<serde_json::Value> {
    let file = File::options()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > realise::MAX_RECEIPT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid runtime receipt",
        ));
    }
    serde_json::from_reader(file.take(realise::MAX_RECEIPT))
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

/// What a record needs from `<root>/runtime/store`, by full store path.
enum Needs {
    /// Captured devenv metadata, or a local build with a store of its own.
    Nothing,
    /// A substituted package.
    Package {
        root: String,
        prefix: Option<String>,
        objects: BTreeSet<String>,
    },
    /// The receipt of a development shell.
    Shell {
        drv_path: String,
        objects: BTreeSet<String>,
    },
    /// A local build that uses signed objects of the shared store.
    Local(realise::Shared),
}

fn unknown_form() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "unrecognized runtime receipt format",
    )
}

/// The text of a field that can be missing, but has no other form.
fn text(record: &serde_json::Value, field: &str) -> io::Result<Option<String>> {
    match record.get(field) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(value) => Ok(Some(value.as_str().ok_or_else(unknown_form)?.to_owned())),
    }
}

/// [Needs] of a record. [io::ErrorKind::InvalidData] if nobody can tell, because it is
/// damaged or of an unknown form.
fn read_needs(path: &Path) -> io::Result<Needs> {
    let record = read_runtime_json(path)?;
    let has = |field| record.get(field).is_some();
    if has("root") && has("narinfos") {
        return Ok(Needs::Package {
            root: text(&record, "root")?.ok_or_else(unknown_form)?,
            prefix: text(&record, "prefix")?,
            objects: narinfo_store_paths(&record["narinfos"])?,
        });
    }
    if let Some(receipt) = record.get("receipt") {
        return Ok(Needs::Shell {
            drv_path: text(receipt, "drv_path")?.ok_or_else(unknown_form)?,
            objects: narinfo_store_paths(receipt.get("narinfos").ok_or_else(unknown_form)?)?,
        });
    }
    if has("pin") {
        let record: realise::Local = serde_json::from_value(record)?;
        return Ok(record.shared.map_or(Needs::Nothing, Needs::Local));
    }
    match crate::devenv::is_capture(record) {
        true => Ok(Needs::Nothing),
        false => Err(unknown_form()),
    }
}

fn narinfo_store_paths(narinfos: &serde_json::Value) -> io::Result<BTreeSet<String>> {
    let mut paths = BTreeSet::new();
    for body in narinfos.as_object().ok_or_else(unknown_form)?.values() {
        let mut lines = body.as_str().ok_or_else(unknown_form)?.lines();
        if let Some(path) = lines.find_map(|line| line.strip_prefix("StorePath:")) {
            paths.insert(path.trim().to_owned());
        }
    }
    paths.remove("");
    Ok(paths)
}

/// The objects in `<root>/runtime/store` that the records of live prefixes name. Nobody
/// knows which ones a record names that is damaged or of an unknown form, so with one
/// these are all objects, and `unclear` says which record it is.
fn live_runtime_store_roots(
    root: &Path,
    runtime_dir: &Path,
    unclear: &mut Option<String>,
) -> io::Result<BTreeSet<String>> {
    // Acquire the prefix-store lock non-blockingly so holding `<root>/runtime`
    // exclusively never stalls behind a concurrent `store gc` or prefix lock.
    let _store = store_lock(root, FlockOperation::NonBlockingLockShared)?;
    let mut live_prefix_ids = HashSet::new();
    let mut live_logical_paths = HashSet::new();
    for (dir, marker) in prefixes(root).map_err(|err| io::Error::other(err.to_string()))? {
        if let Some(id) = dir.file_name().and_then(|n| n.to_str()) {
            live_prefix_ids.insert(id.to_owned());
        }
        if let Some(marker) = marker {
            live_logical_paths.insert(marker.logical);
        }
    }

    let mut records = Vec::new();
    for entry in fs::read_dir(runtime_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        match read_needs(&path) {
            Ok(needs) => records.push((path, needs)),
            Err(err) if err.kind() == io::ErrorKind::InvalidData => {
                *unclear = Some(format!("{}: {err}", path.display()));
            }
            Err(err) => return Err(err),
        }
    }

    if unclear.is_some() {
        let names = fs::read_dir(runtime_dir.join("store"))?;
        return names
            .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
            .collect();
    }

    let mut live_roots = BTreeSet::new();
    let mut stale_devshell_receipts: Vec<PathBuf> = Vec::new();
    for (path, needs) in records {
        match needs {
            Needs::Nothing => {}
            Needs::Package {
                root,
                prefix,
                objects,
            } => {
                let is_live = match prefix {
                    Some(id) => live_prefix_ids.contains(&id),
                    None => live_logical_paths.contains(&root),
                };
                if is_live {
                    live_roots.extend(objects);
                }
            }
            Needs::Shell { drv_path, objects } => {
                let capture_key = hex::encode(Sha256::digest(format!("devenv-v2:{drv_path}")));
                let capture_path = runtime_dir.join(format!("{capture_key}.json"));
                let is_live = match read_runtime_json(&capture_path) {
                    Ok(captured) => {
                        text(&captured, "prefix")?.is_some_and(|id| live_prefix_ids.contains(&id))
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => false,
                    Err(err) => return Err(err),
                };
                if is_live {
                    live_roots.extend(objects);
                } else {
                    // `dev_shell_plan` fails closed if a saved `DevShellReceipt`
                    // references objects missing from `runtime/store`, so retire
                    // the orphaned receipt (and its stale capture record) once its
                    // capture prefix is gone so the next shell entry substitutes
                    // cleanly instead of failing.
                    stale_devshell_receipts.push(path);
                    stale_devshell_receipts.push(capture_path);
                }
            }
            Needs::Local(shared) => {
                let live = shared.is_live(root);
                if live.map_err(|err| io::Error::other(err.to_string()))? {
                    live_roots.extend(shared.objects);
                } else if shared.build.starts_with(crate::old_builds::SHELL) {
                    // The name of this record isn't known when the directory is deleted. If
                    // it stays, it keeps no object, and the next collection tries again.
                    let _ = fs::remove_file(&path);
                }
            }
        }
    }

    // Every record in `runtime_dir` is known here.
    for stale in stale_devshell_receipts {
        match fs::remove_file(&stale) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(live_roots)
}

/// Opportunistically reclaim unreferenced objects in `<root>/runtime/store`
/// according to `policy`.
///
/// Acquires a non-blocking exclusive lock on `<root>/runtime` before invoking
/// [jdix_store::gc::auto_collect_garbage] on `<root>/runtime/store`. When
/// `force_interval` is `true` (e.g. immediately after prefix auto-GC evicted
/// one or more prefixes), the store-GC throttle interval is bypassed so newly
/// orphaned store objects are reclaimed in the same pass.
pub fn auto_gc_store(
    root: &Path,
    policy: &AutoGcPolicy,
    force_interval: bool,
) -> Result<jdix_store::gc::AutoGcReport> {
    auto_gc_store_with(root, policy, force_interval, |_| {}, None)
}

/// [auto_gc_store], which tells `warn` why it could not remove the metadata of
/// the objects that are gone, or why it keeps all objects.
pub(crate) fn auto_gc_store_with(
    root: &Path,
    policy: &AutoGcPolicy,
    force_interval: bool,
    warn: impl Fn(&str),
    patience: Option<&crate::waiting::Patience<'_>>,
) -> Result<jdix_store::gc::AutoGcReport> {
    if !policy.enabled {
        return Ok(jdix_store::gc::AutoGcReport {
            skipped_throttled: true,
            ..jdix_store::gc::AutoGcReport::default()
        });
    }
    let runtime_dir = root.join("runtime");
    let runtime_store = runtime_dir.join("store");
    if !runtime_store.is_dir() {
        return Ok(jdix_store::gc::AutoGcReport::default());
    }
    let runtime = match crate::realise::Runtime::lock_within(root, patience) {
        Err(_) if !runtime_dir.is_dir() => {
            return Ok(jdix_store::gc::AutoGcReport::default());
        }
        runtime => runtime?,
    };
    let Some(_runtime) = runtime else {
        return Ok(jdix_store::gc::AutoGcReport {
            skipped_busy: true,
            ..jdix_store::gc::AutoGcReport::default()
        });
    };

    let store_policy = jdix_store::gc::AutoGcPolicy {
        enabled: policy.enabled,
        interval_secs: if force_interval {
            0
        } else {
            policy.interval_secs
        },
        // Relocated prefixes already enforced `policy.grace_secs` before
        // eviction; objects still referenced by any live prefix are kept in
        // `live_runtime_store_roots`.
        grace_secs: 0,
        min_free: policy.min_free,
        max_free: policy.max_free,
        max_deletions: policy.max_deletions,
    };
    let mut unclear = None;
    let report = jdix_store::gc::auto_collect_garbage(&runtime_store, &store_policy, || {
        live_runtime_store_roots(root, &runtime_dir, &mut unclear)
    })?;
    if let Some(unclear) = unclear {
        warn(&format!(
            "not deleting unused store objects, as nobody can tell which ones a record needs that is damaged or from a newer jdix. It can be deleted, which only costs checking or building again: {unclear}"
        ));
    }
    if !report.skipped_throttled && !report.skipped_busy {
        // These files are small. One that can't be removed must not keep the
        // collection from freeing anything next time.
        if let Err(err) = crate::narinfos::Narinfos::new(root).prune() {
            warn(&format!(
                "could not remove the signed metadata of deleted store objects: {err}"
            ));
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_sizes() {
        assert_eq!(human(279_592), "273.0 KiB");
        assert_eq!(human(2 * 1024 * 1024), "2.0 MiB");
        assert_eq!(human(0), "0.0 KiB");
    }

    fn private_root() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::set_permissions(&root, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        (dir, root)
    }

    #[test]
    fn a_place_on_another_file_system_is_passed_over() {
        let (_dir, root) = private_root();
        let (from, near) = (root.join("a"), root.join("near"));
        fs::create_dir(&from).unwrap();
        fs::create_dir(&near).unwrap();
        // As the kernel says it: EXDEV.
        let other = root.join("other");
        let rename = |to: &Path| match to.starts_with(&other) {
            true => Err(rustix::io::Errno::XDEV.into()),
            false => fs::rename(&from, to),
        };
        let crossed = detach_to(&[&other], "a", rename).unwrap_err();
        assert_eq!(crossed.kind(), io::ErrorKind::CrossesDevices);
        assert!(from.exists());
        let (to, ()) = detach_to(&[&other, &near], "a", rename).unwrap();
        assert!(to.starts_with(&near) && to.exists() && !from.exists());
        // Any other error ends it.
        let tried = std::cell::Cell::new(0);
        let failed = detach_to(&[&other, &near], "a", |_| -> io::Result<()> {
            tried.set(tried.get() + 1);
            Err(io::ErrorKind::PermissionDenied.into())
        });
        assert_eq!(failed.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(tried.get(), 1);
    }

    /// A prefix `ab` in a root that was opened, and another directory in its place.
    fn replaced_prefix(root: &Path) -> (File, File, PathBuf) {
        let prefix = root.join("ab");
        fs::create_dir(&prefix).unwrap();
        let opened = File::open(&prefix).unwrap();
        fs::rename(&prefix, root.join("moved")).unwrap();
        fs::create_dir(&prefix).unwrap();
        fs::write(prefix.join("file"), "text").unwrap();
        (opened, File::open(root).unwrap(), prefix)
    }

    #[test]
    fn a_directory_that_took_the_place_of_a_prefix_is_put_back() {
        let (_dir, root) = private_root();
        let (opened, from, prefix) = replaced_prefix(&root);
        let to = detached_name(&root, "ab");
        let kept = unchecked_name(&to);
        let rename = |change: Renamed| {
            RENAMED.set(Some(change));
            rename_opened(&opened, (&from, &prefix), &to)
        };
        // Another collection at the worst time leaves it alone.
        let sweep = root.clone();
        let put_back = rename(Box::new(move || {
            sweep_detached(&sweep);
            Ok(())
        }));
        assert!(!put_back.unwrap());
        assert!(prefix.join("file").exists() && !to.exists() && !kept.exists());

        // The same if it can't be checked.
        let err = rename(Box::new(|| Err(Errno::IO.into()))).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(Errno::IO.raw_os_error()));
        assert!(prefix.join("file").exists() && !to.exists() && !kept.exists());

        // The error names the place where it is, even if putting it back both worked
        // and failed.
        let (now, back) = (kept.clone(), prefix.clone());
        let err = rename(Box::new(move || fs::rename(now, back))).unwrap_err();
        let place = format!("is now {}:", prefix.display());
        assert!(err.to_string().contains(&place), "{err}");
        assert!(prefix.join("file").exists());
    }

    /// While something else takes the place of that, or the process is killed.
    #[test]
    fn a_directory_that_cannot_be_put_back_is_kept() {
        let (_dir, root) = private_root();
        let (opened, from, prefix) = replaced_prefix(&root);
        let to = detached_name(&root, "ab");
        let kept = unchecked_name(&to);
        let taken = prefix.clone();
        RENAMED.set(Some(Box::new(move || fs::create_dir(taken))));
        let err = rename_opened(&opened, (&from, &prefix), &to).unwrap_err();
        assert!(err.to_string().contains(kept.to_str().unwrap()), "{err}");
        sweep_detached(&root);
        assert_eq!(fs::read_to_string(kept.join("file")).unwrap(), "text");

        fs::remove_dir(&prefix).unwrap();
        fs::rename(&kept, &prefix).unwrap();
        RENAMED.set(Some(Box::new(|| panic!("killed"))));
        let killed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            rename_opened(&opened, (&from, &prefix), &to)
        }));
        assert!(killed.is_err() && !prefix.exists());
        sweep_detached(&root);
        assert_eq!(fs::read_to_string(kept.join("file")).unwrap(), "text");
    }

    fn records(root: &Path) -> usize {
        fs::read_dir(root.join("roots")).unwrap().count()
    }

    #[test]
    fn links_are_roots_until_removed() {
        let (_dir, root) = private_root();
        let prefix = root.join("ab");
        fs::create_dir_all(prefix.join("r/x")).unwrap();
        let work = tempfile::tempdir().unwrap();
        let link = work.path().join("result");
        link_root(&root, &link, &prefix.join("r/x")).unwrap();
        assert_eq!(roots(&root).unwrap().live, vec![prefix.clone()]);
        // Replacing the link keeps one record.
        link_root(&root, &link, &prefix.join("r/x")).unwrap();
        assert_eq!(records(&root), 1);
        fs::remove_file(&link).unwrap();
        assert!(roots(&root).unwrap().live.is_empty());
        // Looking, as `store gc --dry-run` does, keeps the record.
        assert_eq!(garbage(&root).unwrap().len(), 1);
        assert_eq!(records(&root), 1);
        forget_stale_roots(&root).unwrap();
        assert_eq!(records(&root), 0);
    }

    #[test]
    fn a_root_registered_after_the_scan_keeps_its_prefix() {
        let (_dir, root) = private_root();
        let prefix = root.join("ab");
        fs::create_dir_all(prefix.join("r/x")).unwrap();
        let dead = garbage(&root).unwrap();
        assert_eq!(dead.len(), 1);
        let work = tempfile::tempdir().unwrap();
        link_root(&root, &work.path().join("result"), &prefix.join("r/x")).unwrap();
        assert_eq!(delete(&dead[0]).unwrap(), None);
        assert!(prefix.join("r/x").is_dir());
        drop(dead);

        // A collected target cannot become a root.
        let dead = garbage(&root).unwrap();
        assert!(dead.is_empty());
        let other = root.join("cd");
        fs::create_dir_all(other.join("r/y")).unwrap();
        let dead = garbage(&root).unwrap();
        assert!(delete(&dead[0]).unwrap().is_some());
        drop(dead);
        let link = work.path().join("late");
        assert!(link_root(&root, &link, &other.join("r/y")).is_err());
        assert!(link.symlink_metadata().is_err());
        symlink(other.join("r/y"), &link).unwrap();
        assert!(register(&root, &link).is_err());
        assert_eq!(records(&root), 1);
    }

    /// A command that did not need its prefix removes it without the store
    /// lock, so a listed prefix can be gone.
    #[test]
    fn a_prefix_removed_after_the_listing_does_not_stop_collection() {
        let (_dir, root) = private_root();
        for id in ["ab", "cd", "ef"] {
            fs::create_dir_all(root.join(id).join("r")).unwrap();
        }
        LISTED.set(|dir| {
            if dir.ends_with("cd") {
                fs::remove_dir_all(dir).unwrap();
            }
        });
        let found = garbage(&root);
        LISTED.set(|_| ());
        let found: Vec<_> = found.unwrap().into_iter().map(|g| g.dir.clone()).collect();
        assert_eq!(found, [root.join("ab"), root.join("ef")]);
    }

    thread_local! {
        static UNUSED: std::cell::RefCell<Option<realise::Prefix>> =
            const { std::cell::RefCell::new(None) };
    }

    /// A command drops its unused prefix just when a collection has opened it. Another
    /// command can get the name before the collection deletes what it has listed.
    #[test]
    fn a_prefix_dropped_during_the_listing_is_not_listed() {
        let (_dir, root) = private_root();
        let unused = realise::Prefix::new(&root).unwrap();
        let dir = unused.dir.clone();
        UNUSED.set(Some(unused));
        OPENED.set(|_| drop(UNUSED.take()));
        let found = garbage(&root);
        OPENED.set(|_| ());
        assert!(UNUSED.take().is_none() && !dir.exists());
        assert_eq!(found.unwrap().len(), 0);
        // Another time, nobody looks, and its lock goes with it.
        let held = |dir: &Path| held_prefixes().iter().any(|held| held == dir);
        assert!(held(&dir));
        let unused = realise::Prefix::new(&root).unwrap();
        let dir = unused.dir.clone();
        assert!(held(&dir));
        drop(unused);
        assert!(!held(&dir));
    }

    #[test]
    fn collection_deletes_only_what_it_has_locked() {
        let (_dir, root) = private_root();
        let (dir, program) = (root.join("ab"), root.join("ab/r/program"));
        fs::create_dir_all(dir.join("r")).unwrap();
        let dead = garbage(&root).unwrap();
        assert_eq!(dead.len(), 1);
        // The one that had it is gone, and the next command uses the name.
        fs::rename(&dir, root.join("gone")).unwrap();
        fs::create_dir_all(dir.join("r")).unwrap();
        fs::write(&program, "in use").unwrap();
        assert_eq!(delete(&dead[0]).unwrap(), Some(0));
        assert_eq!(fs::read_to_string(&program).unwrap(), "in use");
    }

    #[test]
    fn an_unreadable_root_stops_collection() {
        if rustix::process::geteuid().is_root() {
            return;
        }
        let (_dir, root) = private_root();
        fs::create_dir_all(root.join("ab/r/x")).unwrap();
        let work = tempfile::tempdir().unwrap();
        let project = work.path().join("project");
        fs::create_dir(&project).unwrap();
        let link = project.join("result");
        link_root(&root, &link, &root.join("ab/r/x")).unwrap();
        let mode = |m| {
            fs::set_permissions(&project, std::os::unix::fs::PermissionsExt::from_mode(m)).unwrap()
        };
        mode(0o000);
        let scanned = garbage(&root).map(|g| g.len());
        let forgot = forget_stale_roots(&root);
        mode(0o700);
        let err = scanned.unwrap_err().to_string();
        assert!(
            err.starts_with("cannot read garbage collector root"),
            "{err}"
        );
        assert!(forgot.is_err());
        assert_eq!(records(&root), 1);
        assert!(garbage(&root).unwrap().is_empty());
    }

    fn make_prefix(
        root: &Path,
        id: &str,
        logical: &str,
        payload: &[u8],
        mtime_secs: u64,
    ) -> PathBuf {
        let dir = root.join(id);
        let out = dir.join("r/out");
        fs::create_dir_all(&out).unwrap();
        fs::write(out.join("data"), payload).unwrap();
        let marker = dir.join(MARKER);
        let mut file = File::create(&marker).unwrap();
        serde_json::to_writer(
            &mut file,
            &Marker {
                logical: logical.to_owned(),
                path: out,
            },
        )
        .unwrap();
        file.set_modified(UNIX_EPOCH + Duration::from_secs(mtime_secs))
            .unwrap();
        dir
    }

    #[test]
    fn auto_gc_respects_grace_interval_roots_and_active_locks() {
        let (_dir, root) = private_root();
        let now = 1_700_000_000u64;
        let policy = AutoGcPolicy {
            enabled: true,
            interval_secs: 3600,
            grace_secs: 86_400,
            min_free: 0,
            max_free: 0,
            max_deletions: 64,
        };

        // Old unrooted prefix -> eligible.
        let old = make_prefix(&root, "aa", "/nix/store/old", b"1234", now - 90_000);
        // Fresh unrooted prefix -> kept inside grace window.
        let fresh = make_prefix(&root, "bb", "/nix/store/fresh", b"5678", now - 60);
        // Old rooted prefix -> kept by live root.
        let rooted = make_prefix(&root, "cc", "/nix/store/rooted", b"9012", now - 90_000);
        let work = tempfile::tempdir().unwrap();
        link_root(&root, &work.path().join("result"), &rooted.join("r/out")).unwrap();
        // Old actively locked prefix -> kept while held by a process.
        let active = make_prefix(&root, "dd", "/nix/store/active", b"3456", now - 90_000);
        let active_lock = File::open(&active).unwrap();
        rustix::fs::flock(&active_lock, FlockOperation::LockShared).unwrap();

        let report = auto_gc_at(&root, &policy, now, None).unwrap();
        assert_eq!(report.deleted, 1);
        assert!(!report.triggered_by_low_space);
        assert!(!old.exists());
        assert!(fresh.exists());
        assert!(rooted.exists());
        assert!(active.exists());

        // Within the interval, a second call is throttled even if another old
        // prefix appears.
        let another_old = make_prefix(&root, "ee", "/nix/store/old2", b"abcd", now - 90_000);
        let throttled = auto_gc_at(&root, &policy, now + 100, None).unwrap();
        assert_eq!(throttled.deleted, 0);
        assert!(another_old.exists());

        // Once the interval elapses, it collects the newly old prefix.
        let later = auto_gc_at(&root, &policy, now + 3601, None).unwrap();
        assert_eq!(later.deleted, 1);
        assert!(!another_old.exists());

        drop(active_lock);
    }

    #[test]
    fn auto_gc_disabled_is_a_noop() {
        let (_dir, root) = private_root();
        let now = 1_700_000_000u64;
        let old = make_prefix(&root, "aa", "/nix/store/old", b"1234", now - 999_999);
        let policy = AutoGcPolicy {
            enabled: false,
            ..AutoGcPolicy::default()
        };
        let report = auto_gc_at(&root, &policy, now, Some(0)).unwrap();
        assert_eq!(report, AutoGcReport::default());
        assert!(old.exists());
    }

    #[test]
    fn auto_gc_skips_when_store_lock_is_busy() {
        let (_dir, root) = private_root();
        let now = 1_700_000_000u64;
        let old = make_prefix(&root, "aa", "/nix/store/old", b"1234", now - 999_999);
        let busy = store_lock(&root, FlockOperation::LockShared).unwrap();
        let report = auto_gc_at(&root, &AutoGcPolicy::default(), now, None).unwrap();
        assert_eq!(report, AutoGcReport::default());
        assert!(old.exists());
        drop(busy);
    }

    /// A command opens a prefix to reuse it and waits while collection
    /// deletes it. Before it gets the lock, another command makes a new
    /// prefix with the same id.
    #[test]
    fn a_prefix_replaced_while_waiting_for_its_lock_is_not_held() {
        let (_dir, root) = private_root();
        let dir = make_prefix(&root, "aa", "/nix/store/a", b"old", 1);
        let opened = File::open(&dir).unwrap();
        let found = garbage(&root).unwrap();
        assert!(delete(&found[0]).unwrap().is_some());
        make_prefix(&root, "aa", "/nix/store/a", b"new", 1);
        drop(found);
        let err = hold_opened(&dir, opened).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(!held_prefixes().contains(&dir));
        // Nothing in use is unprotected: the new prefix can be held.
        hold(&dir).unwrap();
        assert!(garbage(&root).unwrap().is_empty());
    }

    /// Another thread may be starting a program when a lock is released: the
    /// child shares the locked descriptor until it execs.
    #[test]
    fn a_child_being_started_does_not_keep_a_released_lock() {
        let (_dir, root) = private_root();
        let now = 1_700_000_000u64;
        let old = make_prefix(&root, "aa", "/nix/store/old", b"1234", now - 999_999);
        let store = store_lock(&root, FlockOperation::LockExclusive).unwrap();
        let _child = store.file().try_clone().unwrap();
        drop(store);
        drop(store_lock(&root, FlockOperation::NonBlockingLockExclusive).unwrap());
        let found = garbage(&root).unwrap().pop().unwrap();
        let _child_too = found.lock.file().try_clone().unwrap();
        drop(found);
        let report = auto_gc_at(&root, &AutoGcPolicy::default(), now, Some(u64::MAX)).unwrap();
        assert_eq!(report.deleted, 1);
        assert!(!old.exists());
    }

    #[test]
    fn auto_gc_min_free_evicts_oldest_first_until_max_free() {
        let (_dir, root) = private_root();
        let now = 1_700_000_000u64;
        let payload = vec![b'x'; 2048];
        // All three are inside the 7-day grace period, but low free space
        // evicts oldest-first until max_free - avail is reclaimed.
        let oldest = make_prefix(&root, "aa", "/nix/store/1", &payload, now - 300);
        let middle = make_prefix(&root, "bb", "/nix/store/2", &payload, now - 200);
        let newest = make_prefix(&root, "cc", "/nix/store/3", &payload, now - 100);
        let policy = AutoGcPolicy {
            enabled: true,
            interval_secs: 86_400,
            grace_secs: 7 * 86_400,
            min_free: 10_000,
            max_free: 13_000,
            max_deletions: 1, // ignored under low-space pressure
        };
        // Simulate filesystem free space progressing as prefixes are deleted:
        // initial check (9_500) -> under-lock check (9_500) -> after deleting
        // `oldest` (11_500, still < 13_000) -> after deleting `middle` (13_500,
        // >= 13_000 -> stop before touching `newest`).
        let mut samples = [Some(9_500), Some(9_500), Some(11_500), Some(13_500)].into_iter();
        let report = auto_gc_with(&root, &policy, now, || samples.next().flatten()).unwrap();
        assert!(report.triggered_by_low_space);
        assert_eq!(report.deleted, 2);
        assert!(!oldest.exists());
        assert!(!middle.exists());
        assert!(newest.exists());
    }

    fn share(root: &Path, prefix: &Path, names: &[&str]) {
        crate::fs::private_dir(&root.join("jdixs/.jdix")).unwrap();
        let entry = |name: &&str| {
            fs::write(root.join("jdixs").join(name), [b'x'; 100]).unwrap();
            serde_json::json!({ "name": name, "store_path": name, "nar_hash": "" })
        };
        let objects: Vec<_> = names.iter().map(entry).collect();
        let list = serde_json::json!({ "version": 1, "objects": objects });
        fs::write(prefix.join("shared.json"), list.to_string()).unwrap();
    }

    fn shared(root: &Path) -> Vec<String> {
        let entries = fs::read_dir(root.join("jdixs")).unwrap();
        let mut names: Vec<_> = entries
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name != ".jdix")
            .collect();
        names.sort();
        names
    }

    /// `result` leads to an output that is a link out of its prefix.
    #[test]
    fn a_link_to_an_output_that_is_a_link_keeps_its_prefix() {
        let (dir, root) = private_root();
        let prefix = make_prefix(&root, "aa", "/nix/store/1", b"1", 1);
        fs::create_dir_all(prefix.join("r")).unwrap();
        fs::create_dir_all(root.join("jdixs/tool")).unwrap();
        let output = prefix.join("r/output");
        std::os::unix::fs::symlink(root.join("jdixs/tool"), &output).unwrap();
        let result = dir.path().join("result");
        std::os::unix::fs::symlink(&output, &result).unwrap();
        let record = roots_dir(&root).unwrap().join("result");
        std::os::unix::fs::symlink(&result, &record).unwrap();
        assert!(garbage(&root).unwrap().is_empty());
        fs::remove_file(&result).unwrap();
        assert_eq!(garbage(&root).unwrap().len(), 1);
    }

    #[test]
    fn auto_gc_deletes_shared_objects_with_their_last_prefix() {
        let (_dir, root) = private_root();
        let now = 1_700_000_000u64;
        let old = make_prefix(&root, "aa", "/nix/store/1", b"1", now - 999_999);
        let new = make_prefix(&root, "bb", "/nix/store/2", b"2", now - 10);
        share(&root, &old, &["AAAAAAAA-both", "BBBBBBBB-old"]);
        share(&root, &new, &["AAAAAAAA-both"]);
        let policy = AutoGcPolicy::default();
        let report = auto_gc_at(&root, &policy, now, Some(u64::MAX)).unwrap();
        assert_eq!(report.deleted, 1);
        assert!(report.freed_bytes >= 100);
        assert_eq!(shared(&root), ["AAAAAAAA-both"]);
        // A build that has only its list so far is one more user.
        fs::remove_file(new.join(MARKER)).unwrap();
        let _held = File::open(&new).unwrap();
        rustix::fs::flock(&_held, FlockOperation::LockShared).unwrap();
        auto_gc_at(&root, &policy, now + 999_999, Some(u64::MAX)).unwrap();
        assert_eq!(shared(&root), ["AAAAAAAA-both"]);
    }

    /// Or a prefix more than needed would go.
    #[test]
    fn low_space_counts_the_shared_objects_of_each_prefix() {
        let (_dir, root) = private_root();
        let now = 1_700_000_000u64;
        let old = make_prefix(&root, "aa", "/nix/store/1", b"1", now - 300);
        let new = make_prefix(&root, "bb", "/nix/store/2", b"2", now - 200);
        share(&root, &old, &["AAAAAAAA-old"]);
        share(&root, &new, &["BBBBBBBB-new"]);
        let policy = AutoGcPolicy {
            min_free: 1000,
            ..AutoGcPolicy::default()
        };
        let there = root.join("jdixs/AAAAAAAA-old");
        let free = || Some(if there.exists() { 900 } else { 1000 });
        let report = auto_gc_with(&root, &policy, now, free).unwrap();
        assert_eq!(report.deleted, 1);
        assert!(new.exists());
        assert_eq!(shared(&root), ["BBBBBBBB-new"]);
    }

    #[test]
    fn low_space_still_deletes_prefixes_if_a_list_is_unreadable() {
        let (_dir, root) = private_root();
        let now = 1_700_000_000u64;
        let one = make_prefix(&root, "aa", "/nix/store/1", b"1", now - 300);
        let two = make_prefix(&root, "bb", "/nix/store/2", b"2", now - 200);
        let bad = make_prefix(&root, "cc", "/nix/store/3", b"3", now - 100);
        share(&root, &one, &["AAAAAAAA-one"]);
        fs::write(bad.join("shared.json"), "{").unwrap();
        let policy = AutoGcPolicy {
            min_free: 1000,
            ..AutoGcPolicy::default()
        };
        let free = || Some(if two.exists() { 900 } else { 1000 });
        assert!(auto_gc_with(&root, &policy, now, free).is_err());
        assert!(!one.exists() && !two.exists() && bad.exists());
        assert_eq!(shared(&root), ["AAAAAAAA-one"]);
    }

    #[test]
    fn collections_at_the_same_time_all_succeed() {
        let (_dir, root) = private_root();
        let id = |at: usize| format!("p{at:02}");
        for at in 0..60 {
            let prefix = make_prefix(&root, &id(at), &format!("/nix/store/{at}"), b"x", 1);
            let deep = prefix.join("r/out/a/b/c");
            fs::create_dir_all(&deep).unwrap();
            fs::write(deep.join("file"), "").unwrap();
            if at % 2 == 0 {
                // As an interrupted collection leaves one.
                let left = root.join(format!("{DETACHED_PREFIX}{}", id(at)));
                fs::rename(&prefix, left).unwrap();
            }
        }
        std::thread::scope(|scope| {
            for at in 0..6 {
                let root = &root;
                scope.spawn(move || {
                    if at % 2 == 0 {
                        let policy = AutoGcPolicy::default();
                        auto_gc_at(root, &policy, 1_700_000_000, Some(u64::MAX)).unwrap();
                    } else {
                        for garbage in garbage(root).unwrap() {
                            delete(&garbage).unwrap();
                        }
                        forget_stale_roots(root).unwrap();
                    }
                });
            }
        });
        forget_stale_roots(&root).unwrap();
        let left = fs::read_dir(&root).unwrap().map(|entry| entry.unwrap());
        let mut names = left.map(|entry| entry.file_name().into_string().unwrap());
        assert!(!names.any(|name| name.starts_with('p') || name.starts_with(DETACHED_PREFIX)));
    }

    #[test]
    fn auto_gc_respects_max_deletions_in_routine_pass() {
        let (_dir, root) = private_root();
        let now = 1_700_000_000u64;
        let p1 = make_prefix(&root, "aa", "/nix/store/1", b"1", now - 300);
        let p2 = make_prefix(&root, "bb", "/nix/store/2", b"2", now - 200);
        let p3 = make_prefix(&root, "cc", "/nix/store/3", b"3", now - 100);
        let policy = AutoGcPolicy {
            enabled: true,
            interval_secs: 10,
            grace_secs: 50,
            min_free: 0,
            max_free: 0,
            max_deletions: 2,
        };
        let report = auto_gc_at(&root, &policy, now, None).unwrap();
        assert_eq!(report.deleted, 2);
        assert!(!p1.exists());
        assert!(!p2.exists());
        assert!(p3.exists());
    }

    #[test]
    fn touch_prefix_refreshes_last_used_time() {
        let (_dir, root) = private_root();
        let old_time = 1_600_000_000u64;
        let dir = make_prefix(&root, "aa", "/nix/store/1", b"1", old_time);
        assert_eq!(prefix_last_used(&dir), old_time);
        touch_prefix(&dir);
        assert!(prefix_last_used(&dir) > old_time);
    }

    #[test]
    fn locked_prefix_observed_during_auto_gc_refreshes_grace_window() {
        let (_dir, root) = private_root();
        let now = 1_700_000_000u64;
        let policy = AutoGcPolicy {
            enabled: true,
            interval_secs: 3600,
            grace_secs: 86_400,
            min_free: 0,
            max_free: 0,
            max_deletions: 64,
        };
        let active = make_prefix(&root, "aa", "/nix/store/active", b"1234", now - 90_000);
        // Dropping it must unlock it: another test's child, just forked, may
        // still share the descriptor.
        let lock = FileLock::shared(File::open(&active).unwrap()).unwrap();

        let report = auto_gc_at(&root, &policy, now, None).unwrap();
        assert_eq!(report.deleted, 0);
        assert_eq!(prefix_last_used(&active), now);
        drop(lock);

        // After the long-running process exits, the prefix still gets a full
        // grace window from when it was last active.
        let soon_after = auto_gc_at(&root, &policy, now + 4000, None).unwrap();
        assert_eq!(soon_after.deleted, 0);
        assert!(active.exists());

        let after_grace = auto_gc_at(&root, &policy, now + 90_000, None).unwrap();
        assert_eq!(after_grace.deleted, 1);
        assert!(!active.exists());
    }

    #[test]
    fn low_space_remeasures_under_lock_before_evicting() {
        let (_dir, root) = private_root();
        let now = 1_700_000_000u64;
        let policy = AutoGcPolicy {
            enabled: true,
            interval_secs: 86_400,
            grace_secs: 7 * 86_400,
            min_free: 10_000,
            max_free: 20_000,
            max_deletions: 64,
        };
        let fresh = make_prefix(&root, "aa", "/nix/store/fresh", b"1234", now - 10);
        record_last_gc(&root, now - 60);

        // First sample (before lock) looks low; second sample (under lock)
        // shows space was freed concurrently -> skip without deleting fresh.
        let mut samples = [Some(5_000), Some(50_000)].into_iter();
        let report = auto_gc_with(&root, &policy, now, || samples.next().flatten()).unwrap();
        assert_eq!(report.deleted, 0);
        assert!(!report.triggered_by_low_space);
        assert!(fresh.exists());
    }

    #[test]
    fn manual_gc_sweeps_leftover_detached_prefixes() {
        let (_dir, root) = private_root();
        let leftover = root.join(format!("{DETACHED_PREFIX}aa-99999-0"));
        fs::create_dir_all(leftover.join("r/out")).unwrap();
        forget_stale_roots(&root).unwrap();
        assert!(!leftover.exists());
    }

    fn make_runtime_store_object(store: &Path, name: &str, payload: &[u8]) -> PathBuf {
        let dir = store.join(name);
        fs::create_dir_all(dir.join("bin")).unwrap();
        fs::write(dir.join("bin/tool"), payload).unwrap();
        dir
    }

    fn write_signed_receipt(
        runtime_dir: &Path,
        key: &str,
        root_path: &str,
        prefix: Option<&str>,
        store_paths: &[&str],
    ) {
        let mut narinfos = serde_json::Map::new();
        for (i, path) in store_paths.iter().enumerate() {
            narinfos.insert(
                format!("{i:032}.narinfo"),
                serde_json::Value::String(format!("StorePath: {path}\nURL: nar/{i}.nar\n")),
            );
        }
        let mut obj = serde_json::Map::new();
        obj.insert("root".into(), serde_json::Value::String(root_path.into()));
        obj.insert("narinfos".into(), serde_json::Value::Object(narinfos));
        obj.insert("transform_version".into(), serde_json::Value::from(1));
        if let Some(prefix) = prefix {
            obj.insert("prefix".into(), serde_json::Value::String(prefix.into()));
        }
        fs::write(
            runtime_dir.join(format!("{key}.json")),
            serde_json::to_vec(&obj).unwrap(),
        )
        .unwrap();
    }

    fn test_session(root: &Path, cache_dir: &Path, policy: AutoGcPolicy) -> realise::Session {
        realise::Session::new(
            crate::Settings {
                root: root.to_path_buf(),
                cache_dir: cache_dir.to_path_buf(),
                substituters: Vec::new(),
                trusted_public_keys: Vec::new(),
                offline: true,
                connect_timeout: 0,
                system: None,
                warn_dirty: false,
                proxy: None,
                home: None,
                cores: None,
                access_tokens: Vec::new(),
                auto_gc: policy,
            },
            Box::new(crate::Quiet),
            Box::new(crate::TrustNothing),
        )
        .unwrap()
    }

    #[test]
    fn session_maybe_auto_gc_reclaims_unreferenced_runtime_store_objects_after_eviction() {
        let (_dir, root) = private_root();
        let cache = tempfile::tempdir().unwrap();
        let runtime_dir = root.join("runtime");
        let runtime_store = runtime_dir.join("store");
        crate::fs::private_dir(&runtime_dir).unwrap();
        crate::fs::private_dir(&runtime_store).unwrap();

        let now = unix_now();
        let old_name = "00000000000000000000000000000000-old-pkg";
        let live_name = "11111111111111111111111111111111-live-pkg";
        let orphan_name = "22222222222222222222222222222222-orphan";
        let old_path = format!("/nix/store/{old_name}");
        let live_path = format!("/nix/store/{live_name}");

        let old_prefix = make_prefix(&root, "aa", &old_path, b"old", now - 90_000);
        let live_prefix = make_prefix(&root, "bb", &live_path, b"live", now - 10);

        let old_obj = make_runtime_store_object(&runtime_store, old_name, b"old-bytes");
        let live_obj = make_runtime_store_object(&runtime_store, live_name, b"live-bytes");
        let orphan_obj = make_runtime_store_object(&runtime_store, orphan_name, b"orphan-bytes");

        write_signed_receipt(&runtime_dir, "old", &old_path, Some("aa"), &[&old_path]);
        write_signed_receipt(&runtime_dir, "live", &live_path, Some("bb"), &[&live_path]);

        let policy = AutoGcPolicy {
            enabled: true,
            interval_secs: 3600,
            grace_secs: 86_400,
            min_free: 0,
            max_free: 0,
            max_deletions: 64,
        };
        let session = test_session(&root, cache.path(), policy);
        session.maybe_auto_gc();

        assert!(!old_prefix.exists());
        assert!(live_prefix.exists());
        assert!(!old_obj.exists());
        assert!(!orphan_obj.exists());
        assert!(live_obj.exists());
    }

    #[test]
    fn session_maybe_auto_gc_respects_disabled_auto_gc() {
        let (_dir, root) = private_root();
        let cache = tempfile::tempdir().unwrap();
        let runtime_dir = root.join("runtime");
        let runtime_store = runtime_dir.join("store");
        crate::fs::private_dir(&runtime_dir).unwrap();
        crate::fs::private_dir(&runtime_store).unwrap();

        let now = unix_now();
        let old_name = "00000000000000000000000000000000-old-pkg";
        let old_path = format!("/nix/store/{old_name}");
        let old_prefix = make_prefix(&root, "aa", &old_path, b"old", now - 90_000);
        let old_obj = make_runtime_store_object(&runtime_store, old_name, b"old-bytes");

        let policy = AutoGcPolicy {
            enabled: false,
            interval_secs: 0,
            grace_secs: 0,
            min_free: 0,
            max_free: 0,
            max_deletions: 64,
        };
        let session = test_session(&root, cache.path(), policy);
        session.maybe_auto_gc();

        assert!(old_prefix.exists());
        assert!(old_obj.exists());
    }

    #[test]
    fn auto_gc_store_skips_when_runtime_lock_is_held() {
        let (_dir, root) = private_root();
        let runtime_dir = root.join("runtime");
        let runtime_store = runtime_dir.join("store");
        crate::fs::private_dir(&runtime_dir).unwrap();
        crate::fs::private_dir(&runtime_store).unwrap();

        let orphan_name = "22222222222222222222222222222222-orphan";
        let orphan_obj = make_runtime_store_object(&runtime_store, orphan_name, b"orphan-bytes");

        let lock = File::open(&runtime_dir).unwrap();
        rustix::fs::flock(&lock, FlockOperation::LockExclusive).unwrap();

        let policy = AutoGcPolicy {
            enabled: true,
            interval_secs: 0,
            grace_secs: 0,
            min_free: 0,
            max_free: 0,
            max_deletions: 64,
        };
        let report = auto_gc_store(&root, &policy, true).unwrap();
        assert!(report.skipped_busy);
        assert_eq!(report.deleted, 0);
        assert!(orphan_obj.exists());
    }

    #[test]
    fn auto_gc_store_skips_when_prefix_store_lock_is_held() {
        let (_dir, root) = private_root();
        let runtime_dir = root.join("runtime");
        let runtime_store = runtime_dir.join("store");
        crate::fs::private_dir(&runtime_dir).unwrap();
        crate::fs::private_dir(&runtime_store).unwrap();

        let orphan_name = "22222222222222222222222222222222-orphan";
        let orphan_obj = make_runtime_store_object(&runtime_store, orphan_name, b"orphan-bytes");

        // Hold the prefix-store lock exclusively (as `store gc` does).
        let _store = store_lock(&root, FlockOperation::LockExclusive).unwrap();

        let policy = AutoGcPolicy {
            enabled: true,
            interval_secs: 0,
            grace_secs: 0,
            min_free: 0,
            max_free: 0,
            max_deletions: 64,
        };
        let report = auto_gc_store(&root, &policy, true).unwrap();
        assert!(report.skipped_busy);
        assert_eq!(report.deleted, 0);
        assert!(orphan_obj.exists());
    }

    #[test]
    fn auto_gc_store_retires_orphaned_devshell_receipt_and_keeps_live_one() {
        let (_dir, root) = private_root();
        let runtime_dir = root.join("runtime");
        let runtime_store = runtime_dir.join("store");
        crate::fs::private_dir(&runtime_dir).unwrap();
        crate::fs::private_dir(&runtime_store).unwrap();

        let now = unix_now();
        let dead_drv = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-dead.drv";
        let live_drv = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-live.drv";
        let dead_name = "00000000000000000000000000000000-dead-shell-input";
        let live_name = "11111111111111111111111111111111-live-shell-input";
        let dead_obj = make_runtime_store_object(&runtime_store, dead_name, b"dead");
        let live_obj = make_runtime_store_object(&runtime_store, live_name, b"live");

        // Live devshell has its capture prefix `bb` still on disk; dead devshell's
        // prefix `aa` was already evicted.
        let _live_prefix = make_prefix(&root, "bb", live_drv, b"live", now);

        let write_devshell = |drv: &str, store_name: &str, prefix: &str| -> (PathBuf, PathBuf) {
            let devshell_key = hex::encode(Sha256::digest(format!("devshell:{drv}")));
            let devshell_path = runtime_dir.join(format!("{devshell_key}.json"));
            let mut narinfos = serde_json::Map::new();
            narinfos.insert(
                "00000000000000000000000000000000.narinfo".into(),
                serde_json::Value::String(format!(
                    "StorePath: /nix/store/{store_name}\nURL: nar/0.nar\n"
                )),
            );
            let saved = serde_json::json!({
                "receipt": {
                    "drv_path": drv,
                    "narinfos": narinfos,
                }
            });
            fs::write(&devshell_path, serde_json::to_vec(&saved).unwrap()).unwrap();

            let capture_key = hex::encode(Sha256::digest(format!("devenv-v2:{drv}")));
            let capture_path = runtime_dir.join(format!("{capture_key}.json"));
            let captured = serde_json::json!({
                "env": {},
                "outputs": {},
                "prefix": prefix,
            });
            fs::write(&capture_path, serde_json::to_vec(&captured).unwrap()).unwrap();
            (devshell_path, capture_path)
        };

        let (dead_receipt, dead_capture) = write_devshell(dead_drv, dead_name, "aa");
        let (live_receipt, live_capture) = write_devshell(live_drv, live_name, "bb");

        let policy = AutoGcPolicy {
            enabled: true,
            interval_secs: 0,
            grace_secs: 0,
            min_free: 0,
            max_free: 0,
            max_deletions: 64,
        };
        // A damaged record can be about any object or capture.
        for (name, text) in [("unknown", ""), (dead_name, "{\"receipt\"")] {
            let damaged = runtime_dir.join(format!("{name}.json"));
            fs::write(&damaged, text).unwrap();
            let warned = std::cell::RefCell::new(Vec::new());
            let warn = |message: &str| warned.borrow_mut().push(message.to_owned());
            let report = auto_gc_store_with(&root, &policy, true, warn, None).unwrap();
            assert_eq!(report.deleted, 0);
            assert!(dead_obj.exists() && dead_receipt.exists() && dead_capture.exists());
            let warned = warned.into_inner();
            assert_eq!(warned.len(), 1);
            assert!(warned[0].contains(&*damaged.to_string_lossy()));
            fs::remove_file(&damaged).unwrap();
        }

        let report = auto_gc_store(&root, &policy, true).unwrap();
        assert_eq!(report.deleted, 1);
        assert!(!dead_obj.exists());
        assert!(!dead_receipt.exists());
        assert!(!dead_capture.exists());
        assert!(live_obj.exists());
        assert!(live_receipt.exists());
        assert!(live_capture.exists());
    }

    #[test]
    fn auto_gc_store_forgets_a_shell_without_its_directory() {
        let (_dir, root) = private_root();
        let runtime_dir = root.join("runtime");
        let runtime_store = runtime_dir.join("store");
        for dir in [&runtime_dir, &runtime_store, &root.join("local")] {
            crate::fs::private_dir(dir).unwrap();
        }
        let shell = |n: usize, there: bool| {
            let build = format!("shell-{n}");
            if there {
                crate::fs::private_dir(&root.join("local").join(&build)).unwrap();
            }
            let name = format!("{}-input", n.to_string().repeat(32));
            let object = make_runtime_store_object(&runtime_store, &name, b"input");
            let shared = serde_json::json!({
                "build": build,
                "objects": [format!("/nix/store/{name}")],
            });
            let record = runtime_dir.join(format!("{n}.json"));
            let text = serde_json::json!({ "pin": "", "shared": shared }).to_string();
            fs::write(&record, text).unwrap();
            [object, record]
        };
        let (gone, there) = (shell(1, false), shell(2, true));
        let policy = AutoGcPolicy {
            interval_secs: 0,
            ..AutoGcPolicy::default()
        };
        // A record that can't be deleted doesn't stop the collection.
        let mode = |mode| {
            fs::set_permissions(
                &runtime_dir,
                std::os::unix::fs::PermissionsExt::from_mode(mode),
            )
        };
        mode(0o500).unwrap();
        let report = auto_gc_store(&root, &policy, true);
        mode(0o700).unwrap();
        assert_eq!(report.unwrap().deleted, 1);
        assert!(!gone[0].exists());
        auto_gc_store(&root, &policy, true).unwrap();
        assert!(gone.iter().all(|path| !path.exists()));
        assert!(there.iter().all(|path| path.exists()));
    }
}
