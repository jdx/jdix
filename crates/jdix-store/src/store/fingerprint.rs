//! Reuse of an unchanged verbatim object without hashing its contents again.
//!
//! After an existing object's full NAR hash matches, or a new one's before
//! it is published, its metadata is recorded in a manifest in the store's
//! private state. The next reuse
//! checks each recorded path with lstat alone, without listing directories,
//! on several threads for a large object. If every entry still has the same path,
//! type, device, inode, size, mode, owner, group, link count, modification
//! and change times (nanoseconds), and symlink target, the object is reused
//! without reading its files. Anything else, including a missing or
//! unreadable manifest, falls back to the full hash, so the fingerprint can
//! only skip work, never fail an object.
//!
//! The change time is what makes this sound. No call available to a user
//! sets it: writing, truncating, chmod, chown, renaming, replacing, linking,
//! and setting an extended attribute, ACL or file flag all update it, and so
//! does restoring the modification time. A copy, a restore from backup or a
//! move to another volume changes the device or inode. What it cannot see is
//! bit rot on the device, and a change by root or by raw writes to the disk
//! that keeps or resets the change time.
//!
//! Manifests live outside the store, in the store's private state
//! directory beside it ([directory]), one per object under its store name.
//! Nothing is added to the store itself, which may be `/nix/store`.
//! Anything that removes an object should remove its manifest too, though a
//! manifest left behind can never vouch for a later object at the same name:
//! it binds the signed NAR hash and size, and a new tree has new inodes and
//! change times.
use super::invalid;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// The private state of the store `<parent>/<name>` lives in
/// `<parent>/.mise-pkg-state-<name>`.
const STATE_PREFIX: &str = ".mise-pkg-state-";
/// Object fingerprints, in the state directory.
const DIRECTORY: &str = "fingerprints-v1";
const MAGIC: &[u8] = b"mise-pkg store fingerprint\0";
const FORMAT: u8 = 2;
// 100,000 nodes with long names stay well below this.
const LIMIT: u64 = 64 << 20;

#[cfg(test)]
thread_local! {
    /// Full hashes of existing objects on this thread.
    pub(crate) static FULL: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Batches of objects matched at once on this thread.
    pub(crate) static MATCHED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// The bytes of manifests a batch may hold on this thread.
    pub(crate) static BUDGET: std::cell::Cell<u64> = const { std::cell::Cell::new(LIMIT) };
    /// The budget for the snapshots that this thread stages.
    pub(super) static STAGED: std::cell::Cell<&'static Budget> =
        const { std::cell::Cell::new(&HELD) };
}

/// Verify the existing object at `path` in `store`, which `full` hashes in
/// full. Skip `full` if the object is unchanged since a full hash recorded
/// its fingerprint. Record one after `full` succeeds, if the object did not
/// change while it ran. Discard it when `full` fails.
pub(super) fn verify(
    store: &Path,
    path: &Path,
    (nar_size, nar_hash): (u64, &str),
    full: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let name = path
        .file_name()
        .ok_or_else(|| invalid("invalid store name"))?;
    let full = || {
        #[cfg(test)]
        FULL.with(|n| n.set(n.get() + 1));
        full()
    };
    // A store named `..` or `/` has no state directory: hash in full.
    let Ok(directory) = directory(store) else {
        return full();
    };
    let manifest = directory.join(name);
    let binding = binding(name, nar_size, nar_hash);
    if let Ok(recorded) = read(&directory, &manifest)
        && let Some(entries) = recorded.strip_prefix(binding.as_slice())
        && unchanged(path, entries)
    {
        return Ok(());
    }
    // Without usable state nothing can be recorded: hash in full, without
    // walking the object first.
    if create(&directory).and_then(|_| open(&directory)).is_err() {
        // A record from when it was usable must not approve the object
        // again once it is, after a full hash that failed.
        let result = full();
        if result.is_err() {
            discard(&directory, &manifest);
        }
        return result;
    }
    let header = binding.len();
    let mut before = binding;
    let before = snapshot(path, &mut before).map(|()| before);
    // Before the full hash reads anything, so that every later change has a
    // newer change time than the snapshot records.
    let settled = match &before {
        Ok(before) => settle(&directory, &before[header..]),
        Err(_) => Err(invalid("no snapshot")),
    };
    if let Err(error) = full() {
        // Only an unchanged tree can match a manifest, so a stale one could
        // only cost a walk. Remove it anyway.
        let _ = forget(&directory, &manifest);
        return Err(error);
    }
    // A manifest is a cache. Failing to write one leaves the next reuse
    // to hash in full, so it never fails an object.
    if let (Ok(before), Ok(())) = (before, settled) {
        let mut after = before[..header].to_vec();
        if snapshot(path, &mut after).is_ok() && after == before {
            let _ = write(&directory, name, &with_count(&before, header));
        }
    }
    Ok(())
}

/// What stands in for a check of an object that an install verified moments
/// before: the device, inode and change time of the object's root and of its
/// manifest. Removing and publishing the object again gives its root a new
/// inode, and [forget_all] removes the manifest, so either voids it.
pub(super) type Evidence = [(u64, u64, i64, i64); 2];

/// The [Evidence] for the object `name` in `store` as it is now. None
/// unless the object is present and has a manifest that [read] trusts and
/// that is bound to the signed NAR, as one [verify] would match.
pub(super) fn evidence(
    store: &Path,
    name: &OsStr,
    (nar_size, nar_hash): (u64, &str),
) -> Option<Evidence> {
    let directory = directory(store).ok()?;
    let binding = binding(name, nar_size, nar_hash);
    let (file, manifest) = open_trusted(&directory, &directory.join(name)).ok()?;
    let mut start = Vec::with_capacity(binding.len());
    file.take(binding.len() as u64)
        .read_to_end(&mut start)
        .ok()?;
    if start != binding {
        return None;
    }
    let root = store.join(name).symlink_metadata().ok()?;
    let identity = |meta: &fs::Metadata| (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec());
    Some([identity(&root), identity(&manifest)])
}

/// The bytes of snapshots that staged objects may hold together until they
/// are published. An install stages many objects ahead, and each snapshot
/// may be as large as a manifest.
pub(super) struct Budget(AtomicU64);

/// Shared by every install in the process. One object may use all of it.
static HELD: Budget = Budget::new(LIMIT);

impl Budget {
    pub(super) const fn new(limit: u64) -> Self {
        Self(AtomicU64::new(limit))
    }

    #[cfg(test)]
    pub(super) fn left(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }

    fn lease(&'static self) -> Lease {
        Lease {
            budget: self,
            bytes: 0,
        }
    }
}

/// One snapshot's share of a [Budget], returned when dropped.
struct Lease {
    budget: &'static Budget,
    bytes: u64,
}

impl Lease {
    /// Grow this share to `bytes`, or fail if the budget lacks the rest.
    fn cover(&mut self, bytes: u64) -> io::Result<()> {
        let more = bytes.saturating_sub(self.bytes);
        let left = &self.budget.0;
        let mut current = left.load(Ordering::Relaxed);
        loop {
            let next = current
                .checked_sub(more)
                .ok_or_else(|| invalid("too many snapshots held"))?;
            match left.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
        self.bytes += more;
        Ok(())
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.budget.0.fetch_add(self.bytes, Ordering::Relaxed);
    }
}

/// A freshly extracted tree's snapshot, taken before its full hash, for
/// [record_published] to record once the tree is published.
pub(super) struct Staged {
    directory: PathBuf,
    snapshot: Vec<u8>,
    header: usize,
    held: Lease,
}

/// Before the full hash of `tree`, freshly extracted for the store name
/// `name` with the signed NAR size and hash, snapshot it and wait for the
/// clock to pass its change times, as [verify] does before its hash. None
/// if nothing can be recorded, or if the snapshots already held leave no
/// room for this one. Either only leaves the first reuse to hash.
pub(super) fn stage(
    store: &Path,
    tree: &Path,
    name: &OsStr,
    (nar_size, nar_hash): (u64, &str),
) -> Option<Staged> {
    #[cfg(not(test))]
    let budget = &HELD;
    #[cfg(test)]
    let budget = STAGED.get();
    let directory = directory(store).ok()?;
    create(&directory).and_then(|()| open(&directory)).ok()?;
    let mut before = binding(name, nar_size, nar_hash);
    let header = before.len();
    let mut held = budget.lease();
    snapshot_within(tree, &mut before, &mut |bytes| held.cover(bytes)).ok()?;
    // The lease counts the bytes used, not the room left to grow.
    before.shrink_to_fit();
    settle(&directory, &before[header..]).ok()?;
    Some(Staged {
        directory,
        snapshot: before,
        header,
        held,
    })
}

/// Record the fingerprint of the object now at `path`, after its tree
/// passed the full hash that followed `staged` and was renamed there.
///
/// The rename sets the root's change time, so the root alone may differ
/// in that. It must be a directory, whose contents are its names, which
/// the walk lists, or a symlink, whose target the walk records: a file
/// root's change time would also hide an edit of its bytes, so a file
/// root records nothing. The root's new change time
/// is later than the settle before the hash, so settle again and walk once
/// more: a change since the walk then either shows in this walk or gets a
/// later change time than the one recorded.
pub(super) fn record_published(staged: Staged, path: &Path) {
    let Staged {
        directory,
        snapshot: before,
        header,
        held: _held,
    } = staged;
    let Some(name) = path.file_name() else {
        return;
    };
    let walk = || {
        let mut after = before[..header].to_vec();
        snapshot(path, &mut after).map(|()| after)
    };
    let Ok(after) = walk() else {
        return;
    };
    if !renamed_only(&before[header..], &after[header..])
        || settle(&directory, &after[header..]).is_err()
    {
        return;
    }
    if walk().is_ok_and(|again| again == after) {
        let _ = write(&directory, name, &with_count(&after, header));
    }
}

/// Whether the snapshot `after` equals `before` but for the root's change
/// time, and the root is a directory or symlink.
pub(super) fn renamed_only(before: &[u8], after: &[u8]) -> bool {
    let (Some(before), Some(after)) = (entries(before), entries(after)) else {
        return false;
    };
    // The root's path is empty: its length, its type, then the fields, of
    // which the change time is the last two, followed by any link target.
    const TYPE: usize = 8;
    const CTIME: usize = TYPE + 1 + 9 * 8;
    const END_CTIME: usize = CTIME + 2 * 8;
    let (root, rest) = (&before[0].bytes, &after[0].bytes);
    before.len() == after.len()
        && matches!(root[TYPE], b'd' | b'l')
        && root.len() == rest.len()
        && root[..CTIME] == rest[..CTIME]
        && root[END_CTIME..] == rest[END_CTIME..]
        && before[1..]
            .iter()
            .zip(&after[1..])
            .all(|(before, after)| before.bytes == after.bytes)
}

/// For each of `objects` in `store`, by name and signed NAR size and hash:
/// whether a recorded fingerprint matches it unchanged, as the fast path
/// of [verify] checks. An object that does not match is left to [verify].
///
/// Every entry of every object is checked on one set of threads, so many
/// small objects take no longer than one large one with as many entries.
pub(super) fn matched(store: &Path, objects: &[(&OsStr, u64, &str)]) -> Vec<bool> {
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    let Ok(directory) = directory(store) else {
        return vec![false; objects.len()];
    };
    // At most one manifest's worth in all, as checking one object at a time
    // holds. A closure whose manifests are larger is checked that way.
    #[cfg(not(test))]
    let mut budget = LIMIT;
    #[cfg(test)]
    let mut budget = BUDGET.get();
    let mut manifests: Vec<Option<Vec<u8>>> = Vec::with_capacity(objects.len());
    for &(name, nar_size, nar_hash) in objects {
        // Nothing larger than what is left is read, or allocated for.
        let recorded = match read_within(&directory, &directory.join(name), budget) {
            Err(error) if error.kind() == io::ErrorKind::FileTooLarge => {
                return vec![false; objects.len()];
            }
            recorded => recorded.ok(),
        };
        let manifest = recorded.and_then(|mut recorded| {
            let binding = binding(name, nar_size, nar_hash);
            recorded.starts_with(&binding).then(|| {
                // Draining the binding keeps the whole buffer: charge it.
                budget = budget.saturating_sub(recorded.capacity() as u64);
                recorded.drain(..binding.len());
                recorded
            })
        });
        manifests.push(manifest);
    }
    #[cfg(test)]
    MATCHED.with(|n| n.set(n.get() + 1));
    let parsed: Vec<Option<Vec<Recorded<'_>>>> = manifests
        .iter()
        .map(|manifest| recorded(manifest.as_deref()?))
        .collect();
    let failed: Vec<AtomicBool> = parsed
        .iter()
        .map(|entries| AtomicBool::new(entries.is_none()))
        .collect();
    // Up to this many entries of one object per job.
    const CHUNK: usize = 512;
    let jobs: Vec<(usize, &[Recorded<'_>])> = parsed
        .iter()
        .enumerate()
        .filter_map(|(index, entries)| Some((index, entries.as_deref()?)))
        .flat_map(|(index, entries)| entries.chunks(CHUNK).map(move |chunk| (index, chunk)))
        .collect();
    let next = AtomicUsize::new(0);
    let work = || {
        let mut out = Vec::new();
        while let Some(&(index, entries)) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) {
            if failed[index].load(Ordering::Relaxed) {
                continue;
            }
            let root = store.join(objects[index].0);
            let unchanged = entries.iter().all(|entry| {
                out.clear();
                let path = match entry.relative {
                    [] => root.clone(),
                    relative => root.join(OsStr::from_bytes(relative)),
                };
                describe(&path, entry.relative, &mut out).is_ok() && out == entry.bytes
            });
            if !unchanged {
                failed[index].store(true, Ordering::Relaxed);
            }
        }
    };
    let threads = std::thread::available_parallelism()
        .map_or(1, std::num::NonZero::get)
        .min(CHECK_THREADS)
        .min(jobs.len());
    std::thread::scope(|scope| {
        // Jobs no helper could be made for are left to this thread.
        let helpers: Vec<_> = (1..threads)
            .filter_map(|_| std::thread::Builder::new().spawn_scoped(scope, work).ok())
            .collect();
        work();
        // A helper that panicked leaves its jobs unchecked: match nothing.
        // Every helper is joined, so that none's panic outlives the scope.
        let panicked = helpers
            .into_iter()
            .fold(false, |panicked, helper| helper.join().is_err() | panicked);
        if panicked {
            for failed in &failed {
                failed.store(true, Ordering::Relaxed);
            }
        }
    });
    failed
        .iter()
        .map(|failed| !failed.load(Ordering::Relaxed))
        .collect()
}

/// Remove every fingerprint in `store`, so that the next reuse of each
/// verbatim object hashes it in full.
pub(crate) fn forget_all(store: &Path) -> io::Result<()> {
    // Installs open the store without following a final symlink and record
    // beside the directory itself, so every spelling of an existing store,
    // one ending in `..` included, names the state they recorded in. One
    // that does not exist keeps its spelling, without trailing slashes or
    // `/.`, as the installs do.
    let (store, lock) = match fs::canonicalize(store) {
        Ok(store) => {
            // Wait for the installs of this store, which hold it shared
            // throughout, so that none records after this returns.
            // A directory only: a FIFO there would block the open.
            let flags = rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::DIRECTORY
                | rustix::fs::OFlags::CLOEXEC;
            let dir = rustix::fs::open(&store, flags, rustix::fs::Mode::empty())?;
            let lock = super::StoreLock::exclusive(File::from(dir))?;
            (store, Some(lock))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            (std::path::absolute(store.components().as_path())?, None)
        }
        Err(error) => return Err(error),
    };
    // A store without a state directory records nothing.
    let Ok(directory) = directory(&store) else {
        return Ok(());
    };
    let result = match open(&directory) {
        Ok(_) => remove_recorded(&directory),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    };
    drop(lock);
    result
}

/// Remove the fingerprint of the object `name` in `store`, if there is one.
/// The caller holds the store exclusively.
pub(super) fn forget_one(store: &Path, name: &str) -> io::Result<()> {
    let directory = directory(store)?;
    match forget(&directory, &directory.join(name)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Remove what installs record in the fingerprint `directory`: manifests,
/// and the temporary files and settle probes an interrupted install leaves.
/// Anything else there is not ours and stays, and so does the directory.
fn remove_recorded(directory: &Path) -> io::Result<()> {
    let uid = rustix::process::geteuid().as_raw();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        let meta = match path.symlink_metadata() {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if meta.uid() != uid {
            continue;
        }
        let name = entry.file_name();
        let name = name.as_bytes();
        let removed = if is_scratch(name, SETTLE) && meta.is_dir() {
            fs::remove_dir(&path)
        } else if meta.is_file()
            && (is_scratch(name, SETTLE) || is_scratch(name, TEMPORARY) || is_manifest(&path)?)
        {
            fs::remove_file(&path)
        } else {
            continue;
        };
        match removed {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    }
    match fs::remove_dir(directory) {
        Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => Ok(()),
        result => result,
    }
}

/// Whether the regular file at `path` starts like a manifest. A file that
/// can't be read, as at mode 000, is an error: it may be a manifest that a
/// later change of mode makes usable again.
fn is_manifest(path: &Path) -> io::Result<bool> {
    use rustix::fs::{Mode, OFlags};
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = match rustix::fs::open(path, flags, Mode::empty()) {
        Err(rustix::io::Errno::NOENT) => return Ok(false),
        file => File::from(file?),
    };
    let mut start = Vec::with_capacity(MAGIC.len());
    file.take(MAGIC.len() as u64).read_to_end(&mut start)?;
    Ok(start == MAGIC)
}

/// Settle probes and temporary manifests: `.<kind>-<pid>-<n>`.
const SETTLE: &str = "settle";
const TEMPORARY: &str = "tmp";

/// Whether `name` is exactly a scratch name of `kind`, as [scratch] makes.
fn is_scratch(name: &[u8], kind: &str) -> bool {
    let Some(rest) = name
        .strip_prefix(b".")
        .and_then(|rest| rest.strip_prefix(kind.as_bytes()))
        .and_then(|rest| rest.strip_prefix(b"-"))
    else {
        return false;
    };
    let number = |part: &[u8]| !part.is_empty() && part.iter().all(u8::is_ascii_digit);
    let mut parts = rest.split(|&byte| byte == b'-');
    matches!((parts.next(), parts.next(), parts.next()), (Some(pid), Some(n), None) if number(pid) && number(n))
}

/// Create a scratch entry of `kind` in `directory` with `create`, which
/// must fail with `AlreadyExists` when the name is taken. Nothing at a
/// name is removed: a taken one moves on to the next.
fn scratch<T>(
    directory: &Path,
    kind: &str,
    create: impl Fn(&Path) -> io::Result<T>,
) -> io::Result<(PathBuf, T)> {
    use std::sync::atomic::AtomicUsize;
    static NAMES: AtomicUsize = AtomicUsize::new(0);
    for _ in 0..100 {
        let n = NAMES.fetch_add(1, Ordering::Relaxed);
        let path = directory.join(format!(".{kind}-{}-{n}", std::process::id()));
        match create(&path) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            result => return result.map(|made| (path, made)),
        }
    }
    Err(io::Error::from(io::ErrorKind::AlreadyExists))
}

/// Whether a manifest may be written or removed at `path`: nothing is
/// there, a symlink is (replacing it leaves its target alone), or a
/// manifest is. An unrelated file or directory at an object's name stays.
fn replaceable(path: &Path) -> io::Result<bool> {
    match path.symlink_metadata() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
        Ok(meta) if meta.is_symlink() => Ok(true),
        Ok(meta) if !meta.is_file() => Ok(false),
        Ok(_) => is_manifest(path),
    }
}

/// The directory of fingerprints for the objects in `store`. It may not
/// exist, or this user may not be able to create it, as for `/nix/store`
/// under a `/nix` that only root can change. Then nothing is recorded and
/// every reuse hashes in full.
pub(super) fn directory(store: &Path) -> io::Result<PathBuf> {
    let (Some(parent), Some(name)) = (store.parent(), store.file_name()) else {
        return Err(invalid("expected a named store directory"));
    };
    let mut state = OsString::from(STATE_PREFIX);
    state.push(name);
    Ok(parent.join(state).join(DIRECTORY))
}

/// Open the fingerprint `directory` if it and its state directory are
/// private and this user's.
fn open(directory: &Path) -> io::Result<File> {
    // Opened first, so that a missing directory is NotFound.
    super::open_private(directory.parent().unwrap())?;
    let file = super::open_private(directory)?;
    if has_acl(directory.parent().unwrap()) || has_acl(directory) {
        return Err(invalid(
            "store fingerprint directory has an access control list",
        ));
    }
    Ok(file)
}

/// Create the fingerprint `directory` and its state directory, 0700, never
/// through a symlink: each is opened without following one, and the
/// fingerprint directory is made inside the state directory so opened.
fn create(directory: &Path) -> io::Result<()> {
    let state = directory.parent().unwrap();
    match fs::DirBuilder::new().mode(0o700).create(state) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
        _ => {}
    }
    let state = super::open_private(state)?;
    match rustix::fs::mkdirat(&state, DIRECTORY, rustix::fs::Mode::from_raw_mode(0o700)) {
        Err(rustix::io::Errno::EXIST) | Ok(()) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Remove the manifest at `manifest` when the fingerprint directory is not
/// usable now, as when another user may read it, but this user owns it and
/// its state directory and no one else can write either.
fn discard(directory: &Path, manifest: &Path) {
    let uid = rustix::process::geteuid().as_raw();
    let owned = |path: &Path| {
        path.symlink_metadata()
            .is_ok_and(|meta| meta.is_dir() && meta.uid() == uid && meta.mode() & 0o022 == 0)
    };
    if owned(directory.parent().unwrap()) && owned(directory) {
        let _ = remove_manifest(manifest);
    }
}

fn forget(directory: &Path, manifest: &Path) -> io::Result<()> {
    open(directory)?;
    remove_manifest(manifest)
}

/// Remove the manifest at `manifest` to invalidate it. A regular file
/// there that can't be read is removed too, since it may be a manifest a
/// later change of mode makes usable. A readable file that is not a
/// manifest stays.
fn remove_manifest(manifest: &Path) -> io::Result<()> {
    match replaceable(manifest) {
        Ok(false) => return Ok(()),
        Ok(true) => {}
        Err(_) if !manifest.symlink_metadata().is_ok_and(|meta| meta.is_file()) => return Ok(()),
        Err(_) => {}
    }
    match fs::remove_file(manifest) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn binding(name: &OsStr, nar_size: u64, nar_hash: &str) -> Vec<u8> {
    let mut bytes = MAGIC.to_vec();
    bytes.push(FORMAT);
    bytes_field(&mut bytes, name.as_bytes());
    bytes.extend(nar_size.to_le_bytes());
    bytes_field(&mut bytes, nar_hash.as_bytes());
    bytes
}

/// A manifest: the binding in `snapshot[..header]`, then the number of
/// entries, then the entries. A manifest cut short between two entries
/// then has fewer than it says, and does not match.
fn with_count(snapshot: &[u8], header: usize) -> Vec<u8> {
    let count = entries(&snapshot[header..]).map_or(0, |entries| entries.len());
    let mut bytes = snapshot[..header].to_vec();
    bytes.extend((count as u64).to_le_bytes());
    bytes.extend(&snapshot[header..]);
    bytes
}

fn bytes_field(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend((bytes.len() as u64).to_le_bytes());
    out.extend(bytes);
}

/// Append the metadata of every entry under `root`, root first, in sorted
/// order, without following links. Bounded like an object.
pub(super) fn snapshot(root: &Path, out: &mut Vec<u8>) -> io::Result<()> {
    snapshot_within(root, out, &mut |_| Ok(()))
}

/// [snapshot], which stops when `admit` refuses the size `out` has reached.
fn snapshot_within(
    root: &Path,
    out: &mut Vec<u8>,
    admit: &mut dyn FnMut(u64) -> io::Result<()>,
) -> io::Result<()> {
    let mut remaining = crate::nar::MAX_SOURCE_NODES;
    entry(root, &mut Vec::new(), out, 0, &mut remaining, admit)
}

fn entry(
    path: &Path,
    relative: &mut Vec<u8>,
    out: &mut Vec<u8>,
    depth: usize,
    remaining: &mut usize,
    admit: &mut dyn FnMut(u64) -> io::Result<()>,
) -> io::Result<()> {
    if depth > crate::nar::MAX_DEPTH {
        return Err(invalid("stored tree exceeds depth limit"));
    }
    *remaining = remaining
        .checked_sub(1)
        .ok_or_else(|| invalid("too many entries"))?;
    let directory = describe(path, relative, out)?;
    // Larger than a manifest can be, with its entry count: it could never
    // be read back.
    if out.len() as u64 + 8 > LIMIT {
        return Err(invalid("too many entries to record"));
    }
    admit(out.len() as u64)?;
    if directory {
        // No more names than the entries left, before any are sorted.
        let mut names = Vec::new();
        for entry in fs::read_dir(path)? {
            if names.len() >= *remaining {
                return Err(invalid("too many entries"));
            }
            names.push(entry?.file_name());
        }
        names.sort_unstable();
        for name in names {
            let len = relative.len();
            if len > 0 {
                relative.push(b'/');
            }
            relative.extend(name.as_bytes());
            entry(
                &path.join(&name),
                relative,
                out,
                depth + 1,
                remaining,
                admit,
            )?;
            relative.truncate(len);
        }
    }
    Ok(())
}

/// Append the metadata of the entry at `path` alone. Returns whether it is
/// a directory.
fn describe(path: &Path, relative: &[u8], out: &mut Vec<u8>) -> io::Result<bool> {
    let meta = path.symlink_metadata()?;
    let kind = meta.file_type();
    bytes_field(out, relative);
    out.push(if kind.is_dir() {
        b'd'
    } else if kind.is_file() {
        b'f'
    } else if kind.is_symlink() {
        b'l'
    } else if kind.is_fifo() || kind.is_socket() || kind.is_block_device() || kind.is_char_device()
    {
        b'o'
    } else {
        b'?'
    });
    for field in [
        meta.dev(),
        meta.ino(),
        meta.size(),
        u64::from(meta.mode()),
        u64::from(meta.uid()),
        u64::from(meta.gid()),
        meta.nlink(),
        meta.mtime() as u64,
        meta.mtime_nsec() as u64,
        meta.ctime() as u64,
        meta.ctime_nsec() as u64,
    ] {
        out.extend(field.to_le_bytes());
    }
    if kind.is_symlink() {
        bytes_field(out, fs::read_link(path)?.as_os_str().as_bytes());
    }
    Ok(kind.is_dir())
}

/// Whether every entry recorded in `entries` still has the recorded
/// metadata, checking each recorded path with lstat alone.
///
/// The directories are not listed. Adding, removing or renaming an entry
/// changes its directory's change time, so a directory whose metadata
/// matches holds the same names. Every entry must match, so the order of
/// the checks does not matter, and a large object is checked on several
/// threads.
fn unchanged(root: &Path, entries: &[u8]) -> bool {
    let Some(entries) = recorded(entries) else {
        return false;
    };
    let check = |entries: &[Recorded<'_>]| {
        let mut out = Vec::new();
        entries.iter().all(|entry| {
            out.clear();
            let path = match entry.relative {
                [] => root.to_path_buf(),
                relative => root.join(OsStr::from_bytes(relative)),
            };
            describe(&path, entry.relative, &mut out).is_ok() && out == entry.bytes
        })
    };
    let threads = std::thread::available_parallelism()
        .map_or(1, std::num::NonZero::get)
        .min(CHECK_THREADS);
    if threads < 2 || entries.len() < PARALLEL_ENTRIES {
        return check(&entries);
    }
    let chunk = entries.len().div_ceil(threads);
    std::thread::scope(|scope| {
        // A chunk no thread could be made for is checked here.
        let checks: Vec<_> = entries
            .chunks(chunk)
            .map(|entries| {
                std::thread::Builder::new()
                    .spawn_scoped(scope, move || check(entries))
                    .map_err(|_| check(entries))
            })
            .collect();
        // Every helper is joined, so that none's panic outlives the scope.
        checks
            .into_iter()
            .map(|check| match check {
                Ok(thread) => thread.join().unwrap_or(false),
                Err(checked) => checked,
            })
            .fold(true, |all, unchanged| unchanged & all)
    })
}

/// Objects with at least this many entries are checked on several threads.
const PARALLEL_ENTRIES: usize = 4096;
const CHECK_THREADS: usize = 8;

/// One entry of a manifest: its relative path and all of its bytes.
pub(super) struct Recorded<'a> {
    relative: &'a [u8],
    bytes: &'a [u8],
}

/// Split the entries of a manifest after its binding, root first. None if
/// they do not parse, are not as many as it says, or name a path outside
/// the object.
pub(super) fn recorded(payload: &[u8]) -> Option<Vec<Recorded<'_>>> {
    let (count, rest) = payload.split_first_chunk::<8>()?;
    let entries = entries(rest)?;
    (u64::try_from(entries.len()).ok()? == u64::from_le_bytes(*count)).then_some(entries)
}

/// Split the entries of a snapshot, root first, as [recorded] does.
fn entries(mut rest: &[u8]) -> Option<Vec<Recorded<'_>>> {
    fn field<'a>(rest: &mut &'a [u8]) -> Option<&'a [u8]> {
        let (len, tail) = rest.split_first_chunk::<8>()?;
        let len = usize::try_from(u64::from_le_bytes(*len)).ok()?;
        let (field, tail) = tail.split_at_checked(len)?;
        *rest = tail;
        Some(field)
    }
    let mut entries = Vec::new();
    while !rest.is_empty() {
        let start = rest;
        let relative = field(&mut rest)?;
        let (&kind, tail) = rest.split_first()?;
        rest = tail.get(11 * 8..)?;
        if kind == b'l' {
            field(&mut rest)?;
        }
        let root = entries.is_empty();
        let confined = relative
            .split(|&byte| byte == b'/')
            .all(|name| !matches!(name, b"" | b"." | b".."));
        if root != relative.is_empty() || !root && !confined {
            return None;
        }
        entries.push(Recorded {
            relative,
            bytes: &start[..start.len() - rest.len()],
        });
        if entries.len() > crate::nar::MAX_SOURCE_NODES {
            return None;
        }
    }
    (!entries.is_empty()).then_some(entries)
}

/// Longest wait for a filesystem's clock to pass a recorded change time.
#[cfg(not(test))]
const SETTLE_LIMIT: std::time::Duration = std::time::Duration::from_secs(3);
#[cfg(test)]
const SETTLE_LIMIT: std::time::Duration = std::time::Duration::from_millis(200);

/// Wait until a change made now in `directory` gets a later change time
/// than any of `entries`, so that every later change to an entry shows. A
/// coarse clock can give changes within one tick the same change time.
/// `directory` must be on the object's filesystem, which sets the
/// timestamps' granularity.
pub(super) fn settle(directory: &Path, entries: &[u8]) -> io::Result<()> {
    use rustix::fs::{Mode, OFlags};

    let entries = self::entries(entries).ok_or_else(|| invalid("unreadable snapshot"))?;
    // Fields after the path and type: dev, ino, size, mode, uid, gid,
    // nlink, mtime, mtime_nsec, ctime, ctime_nsec.
    let field = |entry: &Recorded<'_>, index: usize| {
        let at = 8 + entry.relative.len() + 1 + index * 8;
        i64::from_le_bytes(entry.bytes[at..at + 8].try_into().unwrap())
    };
    let dev = field(&entries[0], 0) as u64;
    let newest = entries
        .iter()
        .map(|entry| (field(entry, 9), field(entry, 10)))
        .max()
        .unwrap_or_default();
    // The same kind as the object's root: overlayfs over layers on
    // different filesystems gives files their layer's device but
    // directories its own.
    let dir = entries[0].bytes[8] == b'd';
    let (name, ()) = scratch(directory, SETTLE, |name| match dir {
        true => fs::DirBuilder::new().mode(0o700).create(name),
        false => fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(name)
            .map(drop),
    })?;
    let remove = || match dir {
        true => fs::remove_dir(&name),
        false => fs::remove_file(&name),
    };
    let settled = (|| {
        // The umask may have left it unreadable.
        fs::set_permissions(
            &name,
            fs::Permissions::from_mode(if dir { 0o700 } else { 0o600 }),
        )?;
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let probe = File::from(rustix::fs::open(&name, flags, Mode::empty())?);
        let start = std::time::Instant::now();
        for mode in [0o500, 0o700].into_iter().cycle() {
            let mode = if dir { mode } else { mode & 0o600 };
            // A change of mode sets the change time from the filesystem's clock.
            rustix::fs::fchmod(&probe, Mode::from_raw_mode(mode))?;
            let meta = probe.metadata()?;
            if meta.dev() != dev {
                return Err(invalid("store fingerprints on another filesystem"));
            }
            if (meta.ctime(), meta.ctime_nsec()) > newest {
                return Ok(());
            }
            if start.elapsed() > SETTLE_LIMIT {
                return Err(invalid(
                    "filesystem clock did not pass the recorded change times",
                ));
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        unreachable!("an endless cycle")
    })();
    let _ = remove();
    settled
}

/// Whether `path` has an access control list, or one cannot be read. On
/// macOS an entry, possibly inherited from a parent, can grant another
/// user access that the mode bits do not show. On Linux a POSIX ACL's
/// mask is the group bits, so no group or other bits means no one else
/// has access.
fn has_acl(path: &Path) -> bool {
    #[cfg(target_os = "macos")]
    return !matches!(
        exacl::getfacl(path, exacl::AclOption::SYMLINK_ACL),
        Ok(acl) if acl.is_empty()
    );
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        false
    }
}

// Only a private manifest in a private directory, both owned by this user,
// can vouch for an object.
fn read(directory: &Path, manifest: &Path) -> io::Result<Vec<u8>> {
    read_within(directory, manifest, LIMIT)
}

/// Like [read], failing with [io::ErrorKind::FileTooLarge] before reading
/// a manifest larger than `limit`.
fn read_within(directory: &Path, manifest: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let (file, meta) = open_trusted(directory, manifest)?;
    let too_large = || io::Error::from(io::ErrorKind::FileTooLarge);
    if meta.len() > limit {
        return Err(too_large());
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(limit + 1).read_to_end(&mut bytes)?;
    // It grew while being read.
    if bytes.len() as u64 > limit {
        return Err(too_large());
    }
    Ok(bytes)
}

/// Open the manifest at `manifest` if [read] may trust it, with its metadata.
fn open_trusted(directory: &Path, manifest: &Path) -> io::Result<(File, fs::Metadata)> {
    use rustix::fs::{Mode, OFlags};

    open(directory)?;
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = File::from(rustix::fs::open(manifest, flags, Mode::empty())?);
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
        || meta.len() > LIMIT
        || has_acl(manifest)
    {
        return Err(invalid("untrusted store fingerprint"));
    }
    Ok((file, meta))
}

// Neither the file nor the rename is synced: a manifest lost or cut short
// in a crash only fails to match, which costs one full hash.
fn write(directory: &Path, name: &OsStr, bytes: &[u8]) -> io::Result<()> {
    // Creates the state directory too, both 0700.
    create(directory)?;
    open(directory)?;
    let manifest = directory.join(name);
    if !replaceable(&manifest)? {
        return Err(invalid("not a store fingerprint"));
    }
    let (temporary, mut file) = scratch(directory, TEMPORARY, |path| {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
    })?;
    let written = (|| {
        file.write_all(bytes)?;
        // The umask may have left it unreadable.
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        fs::rename(&temporary, &manifest)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}
