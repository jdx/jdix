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
//! Silent corruption of the device, and tampering by root or through raw
//! disk writes that keep ctime, go unnoticed. Root is outside the
//! single-user trust model, and Nix doesn't check store contents on use
//! either. The owner can change anything they own in any case.
use crate::{RelocatedObject, Report, StoreObject, TRANSFORM_VERSION, invalid, unsupported};
use rustix::fs::{Mode, OFlags};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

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
const FORMAT: u32 = 1;
/// Larger than the manifest of any prefix this would accept.
const MANIFEST_LIMIT: u64 = 1 << 30;
const MAX_DEPTH: usize = 256;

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
    // The owner and permission checks of the full check.
    crate::tree::check_prefix(prefix)?;
    let binding = binding(prefix, closure);
    if let Some((report, recorded)) = read(manifest, &binding)
        && unchanged(prefix, &recorded)
    {
        return Ok(report);
    }
    let Ok(before) = snapshot(prefix) else {
        return full();
    };
    let report = full().inspect_err(|_| {
        // Nothing vouches for a prefix that failed.
        if private_parent(manifest).is_ok() {
            let _ = fs::remove_file(manifest);
        }
    })?;
    // Record only what was there throughout the check.
    if snapshot(prefix).is_ok_and(|after| after == before) {
        let _ = write(manifest, &binding, &report, &before);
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
pub(crate) fn sealed(prefix: &Path, manifest: &Path, report: &Report) -> io::Result<()> {
    if report.transform_version != TRANSFORM_VERSION {
        return Err(invalid("unexpected relocation version"));
    }
    crate::tree::check_prefix(prefix)?;
    let closure: Vec<StoreObject> = report.objects.iter().map(|o| o.source.clone()).collect();
    write(
        manifest,
        &binding(prefix, &closure),
        report,
        &snapshot(prefix)?,
    )
}

/// What a manifest is bound to.
fn binding(prefix: &Path, closure: &[StoreObject]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(MAGIC);
    put_u32(&mut out, FORMAT);
    put_u32(&mut out, TRANSFORM_VERSION);
    put_bytes(&mut out, prefix.as_os_str().as_bytes());
    put_u64(&mut out, closure.len() as u64);
    for object in closure {
        put_bytes(&mut out, object.store_path.as_bytes());
        put_bytes(&mut out, object.nar_hash.as_bytes());
    }
    out
}

/// The metadata of every entry under `prefix`, the prefix included, in
/// walk order, without following links.
pub(crate) fn snapshot(prefix: &Path) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    entry(prefix, &mut Vec::new(), 0, &mut out)?;
    Ok(out)
}

fn entry(path: &Path, relative: &mut Vec<u8>, depth: usize, out: &mut Vec<u8>) -> io::Result<()> {
    if depth > MAX_DEPTH {
        return Err(unsupported("tree is too deep"));
    }
    if describe(path, relative, out)? {
        let mut names = fs::read_dir(path)?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<io::Result<Vec<OsString>>>()?;
        names.sort();
        for name in names {
            let len = relative.len();
            relative.push(b'/');
            relative.extend_from_slice(name.as_bytes());
            entry(&path.join(&name), relative, depth + 1, out)?;
            relative.truncate(len);
        }
    }
    Ok(())
}

/// Append the metadata of the entry at `path` alone, recorded as
/// `relative`. Returns whether it is a directory.
fn describe(path: &Path, relative: &[u8], out: &mut Vec<u8>) -> io::Result<bool> {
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
    Ok(kind.is_dir())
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
        let checks: Vec<_> = entries
            .chunks(chunk)
            .map(|entries| scope.spawn(move || check(entries)))
            .collect();
        checks
            .into_iter()
            .all(|check| check.join().unwrap_or(false))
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

/// The report and entries a manifest at `path` recorded, if it is ours and
/// bound to `binding`.
fn read(path: &Path, binding: &[u8]) -> Option<(Report, Vec<u8>)> {
    private_parent(path).ok()?;
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = File::from(rustix::fs::open(path, flags, Mode::empty()).ok()?);
    let meta = file.metadata().ok()?;
    if !meta.is_file()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
        || meta.len() > MANIFEST_LIMIT
    {
        return None;
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MANIFEST_LIMIT).read_to_end(&mut bytes).ok()?;
    let mut input = Input(&bytes);
    if input.bytes(binding.len())? != binding {
        return None;
    }
    let report = report(&mut input)?;
    let recorded = input.chunk()?;
    input.0.is_empty().then(|| (report, recorded.to_vec()))
}

/// Replace the manifest at `path` atomically, readable by the owner alone.
fn write(path: &Path, binding: &[u8], report: &Report, snapshot: &[u8]) -> io::Result<()> {
    let parent = private_parent(path)?;
    let mut bytes = binding.to_vec();
    put_report(&mut bytes, report);
    put_bytes(&mut bytes, snapshot);
    let name = path
        .file_name()
        .ok_or_else(|| invalid("expected a manifest file name"))?;
    let mut temporary = OsString::from(".");
    temporary.push(name);
    temporary.push(format!(".{}.tmp", std::process::id()));
    let temporary = parent.join(temporary);
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let _ = fs::remove_file(&temporary);
    let mut file = File::from(rustix::fs::open(
        &temporary,
        flags,
        Mode::from_raw_mode(0o600),
    )?);
    let written = file
        .write_all(&bytes)
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::rename(&temporary, path));
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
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
    {
        return Err(invalid(format!(
            "insecure manifest directory {}",
            parent.display()
        )));
    }
    Ok(parent.to_owned())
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
    for count in counts(report) {
        put_u64(out, count as u64);
    }
    put_u64(out, report.dangling.len() as u64);
    for path in &report.dangling {
        put_bytes(out, path.as_bytes());
    }
}

fn counts(report: &Report) -> [usize; 9] {
    [
        report.text_files_changed,
        report.elf_files_changed,
        report.terminfo_files_changed,
        report.python_bytecode_changed,
        report.python_source_hashes_changed,
        report.macho_files_signed,
        report.archives_changed,
        report.zsh_wordcode_changed,
        report.links_changed,
    ]
}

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
    let mut counts = [0; 9];
    for count in &mut counts {
        *count = input.count()?;
    }
    [
        report.text_files_changed,
        report.elf_files_changed,
        report.terminfo_files_changed,
        report.python_bytecode_changed,
        report.python_source_hashes_changed,
        report.macho_files_signed,
        report.archives_changed,
        report.zsh_wordcode_changed,
        report.links_changed,
    ] = counts;
    let dangling = input.count()?;
    let mut paths = BTreeSet::new();
    for _ in 0..dangling {
        paths.insert(input.string()?);
    }
    report.dangling = paths;
    Some(report)
}
