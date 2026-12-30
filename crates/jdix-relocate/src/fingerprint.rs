//! Fingerprints of a verified prefix, so reuse can skip reading every byte
//! of a sealed prefix nothing changed.
//!
//! After a full check passes, or a relocation is sealed, the metadata of
//! every entry in the prefix is recorded in a manifest outside it, bound to
//! the prefix's path, the closure it holds and [TRANSFORM_VERSION]. A later
//! reuse checks every recorded path with `lstat` alone, on several threads
//! for a large prefix, without listing directories: adding, removing or
//! renaming an entry changes its directory's ctime. ctime is the field that matters: no call a user can
//! make sets it, so a write, chmod, rename, replacement, link, extended
//! attribute, ACL or file flag changes it, and the device and inode change
//! with a copy, a restore from backup or another volume. Any difference,
//! and any manifest that is missing, unreadable, of another format or
//! bound to something else, falls back to the full byte check, which writes
//! the manifest again when it passes. Only the full check fails a reuse.
//!
//! A change time only shows a later change once the filesystem's clock
//! has moved past it: a kernel with a coarse clock can give two changes in
//! one tick the same ctime. So a manifest is written only after a probe
//! file beside it, on the same filesystem, has a later ctime than any
//! recorded entry ([settle]).
//!
//! A sealed prefix is recorded only after the host checks of the full
//! check pass, so a host label that makes the full check return
//! `Unsupported` is never recorded as reusable.
//!
//! Silent corruption of the device, and tampering by root or through raw
//! disk writes that keep ctime, go unnoticed. Root is outside the
//! single-user trust model, and Nix doesn't check store contents on use
//! either. The owner can change anything they own in any case.
use crate::threads::{self, Job};
use crate::{RelocatedObject, Report, StoreObject, TRANSFORM_VERSION, invalid, unsupported};
use jdix_core::sealed;
use rustix::fs::{Mode, OFlags};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// How reuse checks an existing prefix.
#[derive(Clone, Copy, Debug)]
pub enum Check<'a> {
    /// Read and compare every byte, trusting no earlier result.
    Full,
    /// Compare the prefix's metadata with the manifest at this path, which
    /// the last full check or sealing wrote, and read every byte only when
    /// anything differs. The manifest belongs in a private directory of the
    /// caller's, outside the prefix.
    Fingerprint(&'a Path),
}

pub(crate) const MAGIC: &[u8] = b"mise-pkg relocation fingerprint\0";
/// Change with the manifest's layout or what it records.
const FORMAT: u32 = 2;
/// Larger than the manifest of any prefix this would accept.
const MANIFEST_LIMIT: u64 = 1 << 30;
/// Relocation allows 256 levels below each object's root, which is one
/// level below the prefix this walk starts from.
pub(crate) const MAX_DEPTH: usize = 257;

/// Check an existing `prefix` that holds `closure` with `full`, or by its
/// fingerprint when `check` allows and nothing changed since it was taken.
pub(crate) fn reuse(
    prefix: &Path,
    closure: &[StoreObject],
    check: Check<'_>,
    full: impl FnOnce() -> io::Result<Report>,
) -> io::Result<Report> {
    let full = || {
        #[cfg(test)]
        FULL_CHECKS.with(|n| n.set(n.get() + 1));
        full()
    };
    let Check::Fingerprint(manifest) = check else {
        return full();
    };
    // Nothing vouches for a prefix that failed.
    let discard = || forget(manifest);
    // The owner and permission checks of the full check.
    crate::tree::check_prefix(prefix).inspect_err(|_| discard())?;
    let binding = binding(prefix, closure);
    if let Some((report, recorded)) = read(manifest, &binding)
        && unchanged(prefix, &recorded)
    {
        return Ok(report);
    }
    let before = walk(prefix, false);
    // Settle before the full check reads anything, so that every later
    // change has a newer ctime than this snapshot records.
    let settled = match &before {
        Ok(before) => private_parent(manifest).and_then(|parent| settle(&parent, before)),
        Err(_) => Err(unsupported("the prefix could not be walked")),
    };
    let report = full().inspect_err(|_| discard())?;
    // Record only what was there throughout the check.
    if let (Ok(before), Ok(())) = (&before, settled)
        && snapshot(prefix).is_ok_and(|after| after == before.bytes)
    {
        let _ = write(manifest, &binding, &report, &before.bytes);
    }
    Ok(report)
}

// Tests count full checks, per thread.
#[cfg(test)]
thread_local! {
    pub(crate) static FULL_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Record the fingerprint of `prefix`, which a relocation into it has just
/// written and sealed, as [reuse] does after a full check.
/// `beside` is for what the prefix refers to outside of it, as for [bound_with].
pub(crate) fn sealed(
    prefix: &Path,
    manifest: &Path,
    report: &Report,
    beside: Option<StoreObject>,
) -> io::Result<()> {
    if report.transform_version != TRANSFORM_VERSION {
        return Err(invalid("unexpected relocation version"));
    }
    crate::tree::check_prefix(prefix)?;
    let own = report.objects.iter().map(|o| o.source.clone());
    let closure: Vec<StoreObject> = own.chain(beside).collect();
    let walked = walk(prefix, true)?;
    // What the full check requires besides the bytes: a label it would
    // refuse as Unsupported is not recorded as reusable.
    crate::tree::check_host(prefix, &walked.paths)?;
    settle(&private_parent(manifest)?, &walked)?;
    write(manifest, &binding(prefix, &closure), report, &walked.bytes)
}

/// An object of a directory that many prefixes share, with its own manifest.
pub(crate) struct Alone<'a> {
    pub(crate) object: &'a StoreObject,
    /// What else decides its bytes, if its name doesn't have that, see [bound_with].
    pub(crate) closure: Option<StoreObject>,
    pub(crate) path: PathBuf,
    /// Where it is now, if not at `path`, where the caller moves it.
    pub(crate) held: Option<PathBuf>,
    pub(crate) manifest: PathBuf,
}

impl Alone<'_> {
    fn binding(&self) -> Vec<u8> {
        binding(&self.path, &self.bound())
    }

    fn bound(&self) -> Vec<StoreObject> {
        let object = std::iter::once(self.object.clone());
        object.chain(self.closure.clone()).collect()
    }

    fn now(&self) -> &Path {
        self.held.as_ref().unwrap_or(&self.path)
    }

    /// Whether nothing changed since the object was recorded.
    pub(crate) fn unchanged(&self) -> bool {
        read(&self.manifest, &self.binding())
            .is_some_and(|(_, recorded)| unchanged(self.now(), &recorded))
    }

    /// The report recorded with the object, if nothing changed since then.
    fn unchanged_report(&self) -> Option<Report> {
        let (report, recorded) = read(&self.manifest, &self.binding())?;
        unchanged(self.now(), &recorded).then_some(report)
    }

    /// [Self::unchanged], and for an object that is a file, also its bytes. See
    /// [made] for what the metadata of one can miss.
    pub(crate) fn unchanged_with_file(&self) -> bool {
        let Some(report) = self.unchanged_report() else {
            return false;
        };
        let file = (self.now().symlink_metadata()).is_ok_and(|meta| meta.is_file());
        !file
            || matches!(&report.objects[..], [object] if crate::tree::digest_within(self.now(), 0, u64::MAX)
                .is_ok_and(|digest| digest == object.tree_sha256))
    }

    /// Whether the entry of the object itself is as recorded, without a look at what
    /// is in it. Without a manifest, whether there is one. The caller checked that
    /// nobody else can write where the manifest is.
    fn in_place(&self) -> bool {
        let mut now = Vec::new();
        if describe(&self.path, &[], &mut now).is_err() {
            return false;
        }
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let mut file = match rustix::fs::open(&self.manifest, flags, Mode::empty()) {
            Ok(file) => File::from(file),
            Err(error) => return error == rustix::io::Errno::NOENT,
        };
        // The report has no objects, and the first entry is the object.
        let mut expected = self.binding();
        put_report(&mut expected, &Report::default());
        let mut start = vec![0; expected.len() + size_of::<u64>() + now.len()];
        file.read_exact(&mut start).is_ok() && start.starts_with(&expected) && start.ends_with(&now)
    }

    /// Whether nothing changed since a version of jdix, this one or another, compared
    /// every byte of the object with what it would write and recorded it. Without its
    /// manifest there is nothing to tell.
    pub(crate) fn unchanged_since_any(&self) -> bool {
        let Some(bytes) = load(&self.manifest) else {
            return false;
        };
        let mut input = Input(&bytes);
        self.recorded_by_any(&mut input)
            .is_some_and(|recorded| input.0.is_empty() && unchanged(&self.path, recorded))
    }

    /// The entries that a manifest of any version recorded for this object.
    fn recorded_by_any<'a>(&self, input: &mut Input<'a>) -> Option<&'a [u8]> {
        let start = input.bytes(MAGIC.len())? == MAGIC && input.u32()? == FORMAT;
        let _version = input.u32()?;
        // The kinds that version counts, which can be others.
        let counted = input.chunk()?;
        let mut bound = Vec::new();
        put_bound(&mut bound, &self.path, &self.bound());
        // An empty report: its version, the number of objects, each count and the
        // number of dangling paths.
        let counts = counted.iter().filter(|&&byte| byte == b',').count();
        let empty = size_of::<u32>() + (counts + 2) * size_of::<u64>();
        let same = start
            && input.bytes(bound.len())? == bound
            && input.bytes(empty)?.iter().all(|&byte| byte == 0);
        same.then(|| input.chunk())?
    }
}

/// [Alone::unchanged] for each of `objects`, several at once: most have few files.
pub(crate) fn each_unchanged(objects: &[Alone<'_>]) -> Vec<bool> {
    let unchanged: Vec<_> = objects.iter().map(|_| AtomicBool::new(false)).collect();
    let next = AtomicUsize::new(0);
    let check = || {
        while let Some(n) =
            Some(next.fetch_add(1, Ordering::Relaxed)).filter(|&n| n < objects.len())
        {
            unchanged[n].store(objects[n].unchanged(), Ordering::Relaxed);
        }
    };
    let threads = std::thread::available_parallelism()
        .map_or(1, std::num::NonZero::get)
        .min(CHECK_THREADS)
        .min(objects.len());
    std::thread::scope(|scope| {
        for _ in 1..threads {
            // This thread checks what no other does.
            let _ = std::thread::Builder::new().spawn_scoped(scope, check);
        }
        check();
    });
    unchanged.into_iter().map(AtomicBool::into_inner).collect()
}

/// Whether each of `objects`, with their manifests in `dir`, is [Alone::in_place].
pub(crate) fn in_place<'a>(dir: &Path, objects: impl IntoIterator<Item = Alone<'a>>) -> bool {
    let probe = dir.join("manifest");
    let mut objects = objects.into_iter();
    private_parent(&probe).is_ok() && objects.all(|object| object.in_place())
}

/// Run `check`, which vouches for every byte of some of `objects` and returns whether
/// it did for each, or None to leave its record as it is, and record those that did not change meanwhile. All are
/// on one file system, and `dir` holds the manifests. What can't be recorded has every
/// byte read again next time. What the check refused is never [Alone::in_place] until
/// a later check or repair vouches for it, even if this process ends before that.
pub(crate) fn recording<T>(
    dir: &Path,
    objects: &[Alone<'_>],
    check: impl FnOnce() -> io::Result<T>,
    vouched: impl Fn(&T, &StoreObject) -> Option<bool>,
) -> io::Result<T> {
    let before: Vec<_> = (objects.iter())
        .map(|object| walk(&object.path, false).ok())
        .collect();
    // Before anything is read, as in [reuse]. One wait is enough for all.
    let newest = before.iter().flatten().max_by_key(|walk| walk.newest);
    let settled = newest.is_some_and(|newest| {
        let same = (before.iter().flatten()).all(|walk| walk.dev == newest.dev);
        same && settle(dir, newest).is_ok()
    });
    let checked = check()?;
    for (object, before) in objects.iter().zip(before) {
        match vouched(&checked, object.object) {
            Some(true) => {}
            Some(false) => {
                refuse(&object.manifest);
                continue;
            }
            None => continue,
        }
        let recorded = settled
            && before.is_some_and(|before| {
                snapshot(&object.path).is_ok_and(|after| after == before.bytes)
                    && write_with(
                        &object.manifest,
                        &object.binding(),
                        &Report::default(),
                        &before.bytes,
                        // One that a crash damages matches nothing.
                        false,
                    )
                    .is_ok()
            });
        if !recorded {
            forget(&object.manifest);
        }
    }
    Ok(checked)
}

/// An object that was just written, and is at the path `made`.
pub(crate) struct Made<'a> {
    pub(crate) alone: Alone<'a>,
    pub(crate) made: PathBuf,
    pub(crate) tree_sha256: [u8; 32],
}

/// Record each of `objects` with its digest, under its own path. With `rename`, move
/// each there first, and record it only if nothing but that happened to it. Without,
/// the caller renames the directory that holds them all, which changes none of them.
/// `dir` holds the manifests. Returns whether each has a record.
///
/// Someone who may write to an object's path, but not where it was made, can open one of
/// its files for writing only after the rename. That takes a change of its mode, which
/// shows as a newer change time. The object's own entry gets a new change time from the
/// rename, though. Of a directory, all that is in it is compared again after that, and
/// an access control list of its own is refused. A file could have been opened in
/// between, and mapped memory can change it later without another trace. So the caller
/// must add a file that someone else may write to where they can't reach it.
pub(crate) fn made(dir: &Path, objects: &[Made<'_>], rename: bool) -> io::Result<Vec<bool>> {
    let none = vec![Job::default(); objects.len()];
    let before = threads::each(&none, |at| walk(&objects[at].made, false))?;
    let mut there = vec![true; objects.len()];
    if rename {
        for (object, there) in objects.iter().zip(&mut there) {
            let renamed = sealed::rename_path_noreplace(&object.made, object.alone.now());
            *there = match renamed {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
                renamed => renamed.map(|()| true)?,
            };
        }
        #[cfg(test)]
        if let Some(then) = MOVED.take() {
            then();
        }
    }
    let after = threads::each(&none, |at| {
        if !rename || !there[at] {
            return Ok(None);
        }
        let now = objects[at].alone.now();
        let after = walk(now, false).ok();
        let same = |after: &Walk| same_but_moved(&before[at].bytes, &after.bytes);
        Ok(after.filter(|after| same(after) && !has_acl(now)))
    })?;
    let walks: Vec<_> = (before.into_iter().zip(after))
        .map(|(before, after)| if rename { after } else { Some(before) })
        .collect();
    // One wait for each device and kind of probe is enough.
    let mut newest = BTreeMap::new();
    for walk in walks.iter().flatten() {
        let last = newest.entry((walk.dev, walk.directory)).or_insert(walk);
        if walk.newest > last.newest {
            *last = walk;
        }
    }
    for walk in newest.values() {
        settle(dir, walk)?;
    }
    threads::each(&none, |at| {
        let Made {
            alone, tree_sha256, ..
        } = &objects[at];
        let Some(walk) = &walks[at] else {
            return Ok(false);
        };
        let report = Report {
            transform_version: TRANSFORM_VERSION,
            objects: vec![RelocatedObject {
                source: alone.object.clone(),
                path: alone.path.clone(),
                tree_sha256: *tree_sha256,
            }],
            ..Report::default()
        };
        // One that a crash damages matches nothing.
        write_with(
            &alone.manifest,
            &alone.binding(),
            &report,
            &walk.bytes,
            false,
        )?;
        Ok(true)
    })
}

#[cfg(test)]
thread_local! {
    /// Runs once in [made] after the renames.
    pub(crate) static MOVED: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
}

/// Record the object at `path` as it is now in the manifest that [made] wrote for it.
#[cfg(test)]
pub(crate) fn record_again(manifest: &Path, path: &Path) {
    let bytes = load(manifest).unwrap();
    let recorded = snapshot(path).unwrap();
    // One entry, of the same length.
    let start = bytes.len() - recorded.len();
    fs::write(manifest, [&bytes[..start], &recorded].concat()).unwrap();
}

/// Whether two snapshots differ in the change time of their first entry at most.
fn same_but_moved(before: &[u8], after: &[u8]) -> bool {
    // An empty relative path, the kind, and nine numbers.
    const CTIME: std::ops::Range<usize> = 8 + 1 + 9 * 8..8 + 1 + 11 * 8;
    before.len() == after.len()
        && before.len() >= CTIME.end
        && before[..CTIME.start] == after[..CTIME.start]
        && before[CTIME.end..] == after[CTIME.end..]
}

/// The size of all files in the object that [made] recorded in the manifest at `path`.
pub(crate) fn recorded_size(path: &Path) -> Option<u64> {
    let bytes = load(path)?;
    let mut input = Input(&bytes);
    // The rest of a [binding] depends on the object.
    let start = input.bytes(MAGIC.len())? == MAGIC && input.u32()? == FORMAT;
    let same = input.u32()? == TRANSFORM_VERSION && input.chunk()? == COUNTED.as_bytes();
    (start && same).then_some(())?;
    input.chunk()?;
    for _ in 0..input.u64()? {
        input.chunk()?;
        input.chunk()?;
    }
    report(&mut input)?;
    let entries = recorded(input.chunk()?)?;
    let size = |entry: &Recorded<'_>| {
        // Its name, its kind, and the first of the numbers of [describe].
        let mut input = Input(entry.bytes);
        input.chunk()?;
        let kind = input.bytes(1)?;
        let [_device, _number, size] = [input.u64()?, input.u64()?, input.u64()?];
        Some(if kind == b"f" { size } else { 0 })
    };
    entries.iter().map(size).sum()
}

/// Binds a manifest to a digest of more than the objects in it. No object has such
/// a store path.
pub(crate) fn bound_with(digest: String) -> StoreObject {
    StoreObject {
        store_path: "closure".into(),
        nar_hash: digest,
    }
}

/// What a manifest is bound to.
fn binding(prefix: &Path, closure: &[StoreObject]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(MAGIC);
    put_u32(&mut out, FORMAT);
    put_u32(&mut out, TRANSFORM_VERSION);
    put_bytes(&mut out, COUNTED.as_bytes());
    put_bound(&mut out, prefix, closure);
    out
}

/// The part of a [binding] that every version of jdix writes the same.
fn put_bound(out: &mut Vec<u8>, prefix: &Path, closure: &[StoreObject]) {
    put_bytes(out, prefix.as_os_str().as_bytes());
    put_u64(out, closure.len() as u64);
    for object in closure {
        put_bytes(out, object.store_path.as_bytes());
        put_bytes(out, object.nar_hash.as_bytes());
    }
}

/// The metadata of every entry under `prefix`, the prefix included, in
/// walk order, without following links.
pub(crate) fn snapshot(prefix: &Path) -> io::Result<Vec<u8>> {
    Ok(walk(prefix, false)?.bytes)
}

/// Every entry under `prefix`, the prefix included, in walk order,
/// without following links.
pub(crate) fn entries(prefix: &Path) -> io::Result<Vec<PathBuf>> {
    Ok(walk(prefix, true)?.paths)
}

/// A walk of a prefix: its [snapshot], and what [settle] and the host
/// checks need.
struct Walk {
    bytes: Vec<u8>,
    /// Every entry's path, when asked for.
    paths: Vec<PathBuf>,
    /// The prefix's device.
    dev: u64,
    /// Whether the prefix is a directory, and not an object that is a file or a link.
    directory: bool,
    /// The newest change time of any entry, in seconds and nanoseconds.
    newest: (i64, i64),
    with_paths: bool,
}

fn walk(prefix: &Path, with_paths: bool) -> io::Result<Walk> {
    let meta = prefix.symlink_metadata()?;
    let mut walk = Walk {
        bytes: Vec::new(),
        paths: Vec::new(),
        dev: meta.dev(),
        directory: meta.is_dir(),
        newest: (i64::MIN, 0),
        with_paths,
    };
    entry(prefix, &mut Vec::new(), 0, &mut walk)?;
    Ok(walk)
}

fn entry(path: &Path, relative: &mut Vec<u8>, depth: usize, walk: &mut Walk) -> io::Result<()> {
    if depth > MAX_DEPTH {
        return Err(unsupported("tree is too deep"));
    }
    let meta = describe(path, relative, &mut walk.bytes)?;
    walk.newest = walk.newest.max((meta.ctime(), meta.ctime_nsec()));
    if walk.with_paths {
        walk.paths.push(path.to_owned());
    }
    if meta.is_dir() {
        let mut names = fs::read_dir(path)?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<io::Result<Vec<OsString>>>()?;
        names.sort();
        for name in names {
            let len = relative.len();
            relative.push(b'/');
            relative.extend_from_slice(name.as_bytes());
            entry(&path.join(&name), relative, depth + 1, walk)?;
            relative.truncate(len);
        }
    }
    Ok(())
}

/// Append the metadata of the entry at `path` alone, recorded as
/// `relative`, and return it.
fn describe(path: &Path, relative: &[u8], out: &mut Vec<u8>) -> io::Result<fs::Metadata> {
    let meta = path.symlink_metadata()?;
    let kind = meta.file_type();
    put_bytes(out, relative);
    out.push(match () {
        _ if kind.is_dir() => b'd',
        _ if kind.is_symlink() => b'l',
        _ if kind.is_file() => b'f',
        _ => b'o',
    });
    for value in [
        meta.dev(),
        meta.ino(),
        meta.size(),
        u64::from(meta.mode()),
        u64::from(meta.uid()),
        u64::from(meta.gid()),
        meta.nlink(),
    ] {
        put_u64(out, value);
    }
    for value in [
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec(),
    ] {
        put_u64(out, value as u64);
    }
    if kind.is_symlink() {
        put_bytes(out, fs::read_link(path)?.as_os_str().as_bytes());
    }
    Ok(meta)
}

/// Whether every entry recorded in `entries` still has the recorded
/// metadata, checking each recorded path under `prefix` with lstat alone.
///
/// No directory is listed: adding, removing or renaming an entry changes
/// its directory's ctime, so a directory whose metadata matches holds the
/// same names. Every entry must match, so the order of the checks does not
/// matter, and a large prefix is checked on several threads.
fn unchanged(prefix: &Path, entries: &[u8]) -> bool {
    let Some(entries) = recorded(entries) else {
        return false;
    };
    let check = |entries: &[Recorded<'_>]| {
        let mut out = Vec::new();
        entries.iter().all(|entry| {
            out.clear();
            let path = match entry.relative {
                [] => prefix.to_path_buf(),
                relative => prefix.join(std::ffi::OsStr::from_bytes(&relative[1..])),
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
        checks.into_iter().all(|check| match check {
            Ok(thread) => thread.join().unwrap_or(false),
            Err(checked) => checked,
        })
    })
}

/// Prefixes with at least this many entries are checked on several threads.
const PARALLEL_ENTRIES: usize = 4096;
const CHECK_THREADS: usize = 8;

/// One recorded entry: its path relative to the prefix and all its bytes.
pub(crate) struct Recorded<'a> {
    relative: &'a [u8],
    bytes: &'a [u8],
}

/// Split recorded entries, the prefix itself first, each later one a path
/// of named components that each start with `/`. None if they do not
/// parse or name a path outside the prefix.
pub(crate) fn recorded(entries: &[u8]) -> Option<Vec<Recorded<'_>>> {
    let mut input = Input(entries);
    let mut out = Vec::new();
    while !input.0.is_empty() {
        let start = input.0;
        let relative = input.chunk()?;
        let kind = input.bytes(1)?[0];
        input.bytes(11 * 8)?;
        if kind == b'l' {
            input.chunk()?;
        }
        let inside = match relative.split_first() {
            None => out.is_empty(),
            Some((b'/', rest)) => {
                !out.is_empty()
                    && rest
                        .split(|&byte| byte == b'/')
                        .all(|name| !matches!(name, b"" | b"." | b".."))
            }
            Some(_) => false,
        };
        if !inside {
            return None;
        }
        out.push(Recorded {
            relative,
            bytes: &start[..start.len() - input.0.len()],
        });
    }
    (!out.is_empty()).then_some(out)
}

/// Longest wait for a filesystem's clock to pass a recorded change time.
#[cfg(not(test))]
const SETTLE_LIMIT: std::time::Duration = std::time::Duration::from_secs(3);
#[cfg(test)]
const SETTLE_LIMIT: std::time::Duration = std::time::Duration::from_millis(200);

/// Wait until a change made now in `dir` gets a later ctime than any entry
/// of `walk`, so that every later change to an entry shows. A coarse
/// clock can give changes within one tick the same ctime. `dir` must be on
/// the prefix's filesystem, which sets the timestamps' granularity.
fn settle(dir: &Path, walk: &Walk) -> io::Result<()> {
    static PROBES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let probe = PROBES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = dir.join(format!(".settle.{}.{probe}.tmp", std::process::id()));
    // Created afresh, never over something else at that name: one left by
    // an earlier process of this pid only skips recording this time.
    // A directory if the prefix is one, and else a file: overlayfs over layers on
    // different filesystems gives files their layer's device but directories its own.
    if walk.directory {
        fs::DirBuilder::new().mode(0o700).create(&name)?;
    } else {
        let mut new = fs::OpenOptions::new();
        new.write(true).create_new(true).mode(0o600).open(&name)?;
    }
    // The umask may have left it unreadable.
    let settled = fs::set_permissions(&name, fs::Permissions::from_mode(0o700))
        .and_then(|_| settle_with(&name, walk));
    let _ = match walk.directory {
        true => fs::remove_dir(&name),
        false => fs::remove_file(&name),
    };
    settled
}

fn settle_with(probe: &Path, walk: &Walk) -> io::Result<()> {
    let mut flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    flags.set(OFlags::DIRECTORY, walk.directory);
    let probe = File::from(rustix::fs::open(probe, flags, Mode::empty())?);
    let start = std::time::Instant::now();
    for mode in [0o500, 0o700].into_iter().cycle() {
        // A change of mode sets the ctime from the filesystem's clock.
        rustix::fs::fchmod(&probe, Mode::from_raw_mode(mode))?;
        let meta = probe.metadata()?;
        if meta.dev() != walk.dev {
            return Err(unsupported("fingerprint manifest on another filesystem"));
        }
        if (meta.ctime(), meta.ctime_nsec()) > walk.newest {
            return Ok(());
        }
        if start.elapsed() > SETTLE_LIMIT {
            return Err(unsupported(
                "filesystem clock did not pass the recorded change times",
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    unreachable!("an endless cycle")
}

/// The report and entries a manifest at `path` recorded, if it is ours and
/// bound to `binding`.
fn read(path: &Path, binding: &[u8]) -> Option<(Report, Vec<u8>)> {
    let bytes = load(path)?;
    let mut input = Input(&bytes);
    if input.bytes(binding.len())? != binding {
        return None;
    }
    let report = report(&mut input)?;
    let recorded = input.chunk()?;
    input.0.is_empty().then(|| (report, recorded.to_vec()))
}

/// All of the manifest at `path`, if nobody else could have written it.
fn load(path: &Path) -> Option<Vec<u8>> {
    private_parent(path).ok()?;
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = File::from(rustix::fs::open(path, flags, Mode::empty()).ok()?);
    let meta = file.metadata().ok()?;
    if !meta.is_file()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
        || meta.len() > MANIFEST_LIMIT
        || has_acl(path)
    {
        return None;
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MANIFEST_LIMIT).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

/// Replace the manifest at `path` atomically, readable by the owner alone.
fn write(path: &Path, binding: &[u8], report: &Report, snapshot: &[u8]) -> io::Result<()> {
    write_with(path, binding, report, snapshot, true)
}

fn write_with(
    path: &Path,
    binding: &[u8],
    report: &Report,
    snapshot: &[u8],
    sync: bool,
) -> io::Result<()> {
    let parent = private_parent(path)?;
    if !replaceable(path) {
        return Err(invalid("a file that is not a fingerprint is in the way"));
    }
    let mut bytes = binding.to_vec();
    put_report(&mut bytes, report);
    put_bytes(&mut bytes, snapshot);
    let name = path
        .file_name()
        .ok_or_else(|| invalid("expected a manifest file name"))?;
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    // Each write its own name, created exclusively. Nothing already there is
    // removed: the manifest's directory is the caller's, and only the
    // manifest is ours. A taken name moves on to the next.
    static WRITES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let mut attempts = 0;
    let (temporary, mut file) = loop {
        let write = WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut temporary = OsString::from(".");
        temporary.push(name);
        temporary.push(format!(".{}.{write}.tmp", std::process::id()));
        let temporary = parent.join(temporary);
        match rustix::fs::open(&temporary, flags, Mode::from_raw_mode(0o600)) {
            Ok(file) => break (temporary, File::from(file)),
            Err(rustix::io::Errno::EXIST) if attempts < 100 => attempts += 1,
            Err(error) => return Err(error.into()),
        }
    };
    // The umask may have left it unreadable.
    let written = rustix::fs::fchmod(&file, Mode::from_raw_mode(0o600))
        .map_err(io::Error::from)
        .and_then(|()| file.write_all(&bytes))
        .and_then(|()| match sync {
            true => file.sync_all(),
            false => Ok(()),
        })
        .and_then(|()| fs::rename(&temporary, path));
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

/// Leave a manifest at `path` that matches nothing.
fn refuse(path: &Path) {
    let cut = || {
        // On a full disk.
        let file = File::options().write(true).open(path)?;
        file.set_len(MAGIC.len() as u64)
    };
    if write_with(path, MAGIC, &Report::default(), &[], false).is_err()
        && (private_parent(path).is_err() || !replaceable(path) || cut().is_err())
    {
        forget(path);
    }
}

/// Remove the manifest at `path`, if it is one in a private directory.
/// Anything else at that path is left alone.
pub(crate) fn forget(path: &Path) {
    if private_parent(path).is_ok() && path.symlink_metadata().is_ok() && replaceable(path) {
        let _ = fs::remove_file(path);
    }
}

/// Whether `path` is free for a manifest or holds one: nothing there, or a
/// regular file of this user's that starts like a manifest. Anything else
/// there is not ours to replace or remove. In a private directory only its
/// owner can change this before the rename or unlink that follows.
fn replaceable(path: &Path) -> bool {
    let meta = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(error) => return error.kind() == io::ErrorKind::NotFound,
    };
    if !meta.is_file() || meta.uid() != rustix::process::geteuid().as_raw() {
        return false;
    }
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let Ok(file) = rustix::fs::open(path, flags, Mode::empty()) else {
        return false;
    };
    let mut start = Vec::with_capacity(MAGIC.len());
    File::from(file)
        .take(MAGIC.len() as u64)
        .read_to_end(&mut start)
        .is_ok_and(|_| start == MAGIC)
}

/// The directory holding a manifest: the owner's, and writable by no one else.
fn private_parent(path: &Path) -> io::Result<PathBuf> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => return Err(invalid("expected a manifest in a directory")),
    };
    let meta = parent.symlink_metadata()?;
    if !meta.is_dir()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & 0o022 != 0
        || has_acl(parent)
    {
        return Err(invalid(format!(
            "insecure manifest directory {}",
            parent.display()
        )));
    }
    Ok(parent.to_owned())
}

/// Whether `path` has an access control list, or one cannot be read. On
/// macOS an entry, possibly inherited from a parent, can grant another
/// user access that the mode bits do not show. On Linux a POSIX ACL's
/// mask is the group bits, so no group or other bits means no one else
/// has access.
pub(crate) fn has_acl(path: &Path) -> bool {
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

fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    put_u64(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

fn put_report(out: &mut Vec<u8>, report: &Report) {
    put_u32(out, report.transform_version);
    put_u64(out, report.objects.len() as u64);
    for object in &report.objects {
        put_bytes(out, object.source.store_path.as_bytes());
        put_bytes(out, object.source.nar_hash.as_bytes());
        put_bytes(out, object.path.as_os_str().as_bytes());
        out.extend_from_slice(&object.tree_sha256);
    }
    put_counts(out, report);
    put_u64(out, report.dangling.len() as u64);
    for path in &report.dangling {
        put_bytes(out, path.as_bytes());
    }
}

/// The counts of a report, in the order a manifest records them.
macro_rules! counts {
    ($($field:ident),* $(,)?) => {
        /// Bound to every manifest: builds that count different kinds of
        /// files don't read each other's reports, even when they share
        /// [TRANSFORM_VERSION] between releases.
        const COUNTED: &str = concat!($(stringify!($field), ","),*);

        fn put_counts(out: &mut Vec<u8>, report: &Report) {
            $(put_u64(out, report.$field as u64);)*
        }

        fn read_counts(input: &mut Input<'_>, report: &mut Report) -> Option<()> {
            $(report.$field = input.count()?;)*
            Some(())
        }
    };
}
counts!(
    text_files_changed,
    elf_files_changed,
    terminfo_files_changed,
    python_bytecode_changed,
    python_source_hashes_changed,
    macho_files_signed,
    archives_changed,
    zsh_wordcode_changed,
    typelib_files_changed,
    ghc_iface_files_changed,
    ghc_pkg_db_files_changed,
    jimage_files_changed,
    ocaml_files_changed,
    beam_files_changed,
    phar_files_changed,
    links_changed,
);

/// The rest of a manifest being read. Every read checks its bounds.
struct Input<'a>(&'a [u8]);

impl<'a> Input<'a> {
    fn bytes(&mut self, len: usize) -> Option<&'a [u8]> {
        if len > self.0.len() {
            return None;
        }
        let (bytes, rest) = self.0.split_at(len);
        self.0 = rest;
        Some(bytes)
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.bytes(4)?.try_into().ok()?))
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.bytes(8)?.try_into().ok()?))
    }

    fn count(&mut self) -> Option<usize> {
        usize::try_from(self.u64()?).ok()
    }

    fn chunk(&mut self) -> Option<&'a [u8]> {
        let len = self.count()?;
        self.bytes(len)
    }

    fn string(&mut self) -> Option<String> {
        String::from_utf8(self.chunk()?.to_vec()).ok()
    }
}

fn report(input: &mut Input<'_>) -> Option<Report> {
    let mut report = Report {
        transform_version: input.u32()?,
        ..Report::default()
    };
    let objects = input.count()?;
    for _ in 0..objects {
        let source = StoreObject {
            store_path: input.string()?,
            nar_hash: input.string()?,
        };
        let path = PathBuf::from(std::ffi::OsStr::from_bytes(input.chunk()?));
        let tree_sha256 = input.bytes(32)?.try_into().ok()?;
        report.objects.push(RelocatedObject {
            source,
            path,
            tree_sha256,
        });
    }
    read_counts(input, &mut report)?;
    let dangling = input.count()?;
    let mut paths = BTreeSet::new();
    for _ in 0..dangling {
        paths.insert(input.string()?);
    }
    report.dangling = paths;
    Some(report)
}

#[cfg(test)]
mod settle_tests {
    use super::{Walk, settle, walk};
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn settle_waits_for_the_clock_to_pass_every_change() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("file"), b"").unwrap();
        let walked = walk(dir.path(), false).unwrap();
        settle(dir.path(), &walked).unwrap();
        // Nothing is left behind.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        // For an object that is a file, the probe is one, too.
        let single = walk(&dir.path().join("file"), false).unwrap();
        assert!(walked.directory && !single.directory);
        settle(dir.path(), &single).unwrap();
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        // A change after settling has a newer ctime than any recorded.
        std::fs::write(dir.path().join("file"), b"x").unwrap();
        let meta = dir.path().join("file").metadata().unwrap();
        assert!((meta.ctime(), meta.ctime_nsec()) > walked.newest);
    }

    #[test]
    fn settle_refuses_a_clock_that_never_passes() {
        let dir = tempfile::tempdir().unwrap();
        let mut walked: Walk = walk(dir.path(), false).unwrap();
        walked.newest = (i64::MAX, 0);
        let start = std::time::Instant::now();
        assert!(settle(dir.path(), &walked).is_err());
        assert!(start.elapsed() >= super::SETTLE_LIMIT);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn settle_refuses_another_filesystem() {
        let dir = tempfile::tempdir().unwrap();
        let mut walked = walk(dir.path(), false).unwrap();
        walked.dev = walked.dev.wrapping_add(1);
        assert!(settle(dir.path(), &walked).is_err());
    }
}
