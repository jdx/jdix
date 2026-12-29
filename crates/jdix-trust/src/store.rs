//! The trust directory on disk: permission checks, locking and atomic
//! rewrites.
//!
//! Layout under the trust directory:
//!
//! - `v1/lock`: the writers' exclusive lock (`flock` on Unix, `LockFileEx` via
//!   `File::lock` on Windows).
//! - `v1/projects/<id>.json`: one project's grants, and a yes to it.
//! - `v1/refusals/<id>.json`: a no to one project (see [super::answer]).
//!
//! The trust directory, `v1`, `v1/projects`, `v1/refusals`, the lock and each
//! project and refusal file are the components the store owns. On Linux and macOS each must be owned by
//! the effective user, grant group and others no access at all (directories
//! 0700, files 0600 as created), and be the directory or regular file itself,
//! not a symlink. Components are opened relative to their already-checked
//! parent with `O_NOFOLLOW`, and the checks run on the open descriptor. On
//! Windows each must be owned by the current user's token SID and must not be
//! a reparse point; components are opened with `FILE_FLAG_OPEN_REPARSE_POINT`
//! and checked on the open handle. The directories above the trust directory
//! are not checked. [TrustStore::refusal] alone skips the owner and mode checks.
use super::{Error, Grant, ProjectGrants, Result, Revoke, is_sha256_hex, sha256_hex};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The largest project file read. Real files are a few kilobytes.
pub(super) const MAX_FILE: u64 = 4 << 20;

/// The lowercase hex SHA-256 of the project root's bytes: the `<id>` in
/// `v1/projects/<id>.json`. The root must be absolute, UTF-8 and already
/// canonical (no `.` or `..` components, repeated or trailing slashes);
/// making it so is the caller's job, with [canonical_root]. The file records the root as
/// JSON text, so a project under a path that is not UTF-8 cannot be trusted.
///
/// On Windows, a verbatim disk prefix (`\\?\C:\...`) is stripped and an ASCII
/// drive letter is uppercased before hashing UTF-8 bytes so `\\?\c:\app`,
/// `\\?\C:\app`, `c:\app`, and `C:\app` map to the same id.
pub fn project_id(root: &Path) -> Result<String> {
    let root = checked_root(root)?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(sha256_hex(root.as_os_str().as_bytes()))
    }
    #[cfg(target_os = "windows")]
    {
        let text = root.to_str().ok_or_else(|| {
            Error::invalid(format!("project root {} is not UTF-8", root.display()))
        })?;
        Ok(sha256_hex(text.as_bytes()))
    }
}

/// The canonical root of the project directory `path`, in the one form that
/// every tool must use: it resolves links, and on Windows it is
/// `C:\app` rather than `\\?\C:\app`. Every function here that takes a root
/// wants this form and none makes it, since a link or a second spelling would
/// get an id, and so an answer, of its own.
///
/// `path` must be a directory that exists, and its canonical path must be
/// UTF-8. Keep the result with whatever you record about the project: when the
/// directory is gone, only that can take the trust back.
///
/// This finds no project around `path`; which directory is the root is the
/// caller's question. A bind mount, or on Linux a file system that ignores case,
/// can still give one directory two canonical paths.
pub fn canonical_root(path: &Path) -> Result<PathBuf> {
    let real = path.canonicalize().map_err(|e| Error::io(path, e))?;
    if !real.is_dir() {
        return Err(Error::invalid(format!(
            "project root {} is not a directory",
            path.display()
        )));
    }
    Ok(checked_root(&real)?.into_owned())
}

/// Check a root by its text alone. The directory may be gone, or be something
/// else by now, and must not be looked at.
pub(super) fn checked_root(root: &Path) -> Result<std::borrow::Cow<'_, Path>> {
    check_root(root)?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        Ok(std::borrow::Cow::Borrowed(root))
    }
    #[cfg(target_os = "windows")]
    {
        let text = root.to_str().ok_or_else(|| {
            Error::invalid(format!("project root {} is not UTF-8", root.display()))
        })?;
        match normalize_windows_root(text) {
            std::borrow::Cow::Borrowed(s) => Ok(std::borrow::Cow::Borrowed(Path::new(s))),
            std::borrow::Cow::Owned(s) => Ok(std::borrow::Cow::Owned(PathBuf::from(s))),
        }
    }
}

/// Normalize a canonical Windows path string for `project_id`: strip a
/// verbatim disk prefix (`\\?\X:\...`) and uppercase the ASCII drive letter.
#[cfg(any(target_os = "windows", test))]
pub(super) fn normalize_windows_root(path: &str) -> std::borrow::Cow<'_, str> {
    let bytes = path.as_bytes();
    if bytes.len() >= 7
        && &bytes[..4] == br"\\?\"
        && bytes[4].is_ascii_alphabetic()
        && bytes[5] == b':'
        && bytes[6] == b'\\'
    {
        let rest = &path[4..];
        if bytes[4].is_ascii_lowercase() {
            let mut out = String::with_capacity(rest.len());
            out.push(bytes[4].to_ascii_uppercase() as char);
            out.push_str(&rest[1..]);
            return std::borrow::Cow::Owned(out);
        }
        return std::borrow::Cow::Borrowed(rest);
    }
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && bytes[2] == b'\\'
        && bytes[0].is_ascii_lowercase()
    {
        let mut out = String::with_capacity(path.len());
        out.push(bytes[0].to_ascii_uppercase() as char);
        out.push_str(&path[1..]);
        return std::borrow::Cow::Owned(out);
    }
    std::borrow::Cow::Borrowed(path)
}

fn check_root(root: &Path) -> Result<()> {
    if !root.is_absolute() {
        return Err(Error::invalid(format!(
            "project root must be an absolute canonical path, got {}",
            root.display()
        )));
    }
    if root.to_str().is_none() {
        return Err(Error::invalid(format!(
            "project root {} is not UTF-8",
            root.display()
        )));
    }
    let rebuilt: PathBuf = root.components().collect();
    let dots = root
        .components()
        .any(|c| matches!(c, Component::CurDir | Component::ParentDir));
    if dots || rebuilt.as_os_str() != root.as_os_str() {
        return Err(Error::invalid(format!(
            "project root {} is not canonical",
            root.display()
        )));
    }
    Ok(())
}

/// The trust and grant store in one trust directory.
#[derive(Clone, Debug)]
pub struct TrustStore {
    dir: PathBuf,
}

impl TrustStore {
    /// A store in `dir`, which must be absolute and end in a directory
    /// name. Nothing is created or checked until a call reads or writes.
    ///
    /// A trailing `/` or `/.` is dropped: on Unix `O_NOFOLLOW` does not apply
    /// to a path that ends in one, so it would open a symlink's target.
    pub fn new(dir: impl Into<PathBuf>) -> Result<Self> {
        let dir: PathBuf = dir.into();
        if !dir.is_absolute() {
            return Err(Error::invalid(format!(
                "trust directory must be absolute, got {}",
                dir.display()
            )));
        }
        let normal: PathBuf = dir.components().collect();
        if !matches!(normal.components().next_back(), Some(Component::Normal(_))) {
            return Err(Error::invalid(format!(
                "trust directory must end in a directory name, got {}",
                dir.display()
            )));
        }
        Ok(Self { dir: normal })
    }

    /// The store in [super::trust_dir_from_env].
    pub fn from_env() -> Result<Self> {
        Self::new(super::trust_dir_from_env()?)
    }

    /// The trust directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The path of a project's file, for watching it. It may not exist.
    ///
    /// `root` is a canonical root, as [canonical_root] gives it. It need
    /// not exist any more.
    pub fn project_file(&self, root: &Path) -> Result<PathBuf> {
        Ok(self.projects_path().join(file_name(&project_id(root)?)))
    }

    /// A project's grants. A missing store or file holds none. Takes no lock:
    /// writers rename files into place, so a reader sees the old file or the
    /// new one. Any error means no grant applies.
    ///
    /// **This ignores a refusal.** Ask [TrustStore::answer] first.
    ///
    /// `root` is a canonical root, as [canonical_root] gives it. It need
    /// not exist any more.
    pub fn load(&self, root: &Path) -> Result<ProjectGrants> {
        Ok(self
            .show(root)?
            .unwrap_or_else(|| ProjectGrants::empty(root)))
    }

    /// A project's file for `trust --show`: every entry with its `granted`
    /// and `via`, unknown kinds included. `None` when there is no file.
    ///
    /// **This ignores a refusal.** Ask [TrustStore::answer] first.
    ///
    /// `root` is a canonical root, as [canonical_root] gives it. It need
    /// not exist any more.
    pub fn show(&self, root: &Path) -> Result<Option<ProjectGrants>> {
        let root = checked_root(root)?;
        let name = file_name(&project_id(&root)?);
        let Some(bytes) = sys::read(self, PROJECTS, &name)? else {
            return Ok(None);
        };
        parse_project(&root, &self.projects_path().join(name), &bytes).map(Some)
    }

    /// Validate `grant` and record it, with the current time as `granted`
    /// and `via` (such as `jdix 0.1.0`). Creates the store as needed.
    ///
    /// Returns false, writing nothing, when a grant with the same pin is
    /// already recorded. A hook grant replaces the pin for the same flake and
    /// attribute, and a `nix-config` grant replaces the old set. A `project`
    /// grant never brings back a shared yes that was taken back. Checking a
    /// pin against the current artifact, and asking, are the caller's job.
    ///
    /// `root` is a canonical root, as [canonical_root] gives it. It need
    /// not exist any more.
    pub fn allow(&self, root: &Path, grant: Grant, via: &str) -> Result<bool> {
        let root = checked_root(root)?;
        let name = file_name(&project_id(&root)?);
        let Some(locked) = self.locked(true)? else {
            return Err(Error::invalid("trust store could not be created"));
        };
        self.allow_in(&locked, &name, &root, grant, via)
    }

    /// [TrustStore::allow] with the lock held.
    pub(super) fn allow_in(
        &self,
        locked: &sys::Locked,
        name: &str,
        root: &Path,
        grant: Grant,
        via: &str,
    ) -> Result<bool> {
        let grant = grant.validate()?;
        let mut project =
            read_project(locked, name, root)?.unwrap_or_else(|| ProjectGrants::empty(root));
        // A `project` grant given again must not bring a taken back yes back
        // to life, even in the second that yes was given.
        let mut now = SystemTime::now();
        while grant == Grant::Project && project.would_pair(&rfc3339_utc(now), via) {
            now += Duration::from_secs(1);
        }
        if !project.add(grant, rfc3339_utc(now), via) {
            sys::sync(&locked.projects)?;
            return Ok(false);
        }
        replace_or_restore(&locked.projects, name, &project.to_bytes()?, MAX_FILE)?;
        Ok(true)
    }

    /// Remove the grants `revoke` matches. Returns how many were removed;
    /// the file is rewritten only when that is not zero.
    ///
    /// `root` is a canonical root, as [canonical_root] gives it. It need
    /// not exist any more.
    pub fn revoke(&self, root: &Path, revoke: &Revoke) -> Result<usize> {
        let root = checked_root(root)?;
        let name = file_name(&project_id(&root)?);
        let Some(locked) = self.locked(false)? else {
            return Ok(0);
        };
        self.revoke_in(&locked, &name, &root, revoke)
    }

    /// [TrustStore::revoke] with the lock held.
    pub(super) fn revoke_in(
        &self,
        locked: &sys::Locked,
        name: &str,
        root: &Path,
        revoke: &Revoke,
    ) -> Result<usize> {
        let Some(mut project) = read_project(locked, name, root)? else {
            sys::sync(&locked.projects)?;
            return Ok(0);
        };
        let removed = project.remove(revoke);
        if removed > 0 {
            sys::replace(&locked.projects, name, &project.to_bytes()?, MAX_FILE)?;
        } else {
            sys::sync(&locked.projects)?;
        }
        Ok(removed)
    }

    /// Delete the project's file, and with it every grant, unknown kinds
    /// included. Returns whether there was one. The file itself is not
    /// checked first, so an unreadable or insecure file can be removed.
    ///
    /// This records no refusal, except when the file shows a shared yes that
    /// was taken back: that must not be forgotten along with it. Use
    /// [TrustStore::set_answer] with [super::Answer::Revoked] to take a yes back
    /// in every tool.
    ///
    /// `root` is a canonical root, as [canonical_root] gives it. It need
    /// not exist any more.
    pub fn untrust(&self, root: &Path) -> Result<bool> {
        let root = checked_root(root)?;
        let name = file_name(&project_id(&root)?);
        let Some(locked) = self.locked(false)? else {
            return Ok(false);
        };
        self.delete_project(&locked, &name, &root)
    }

    /// Wait for the writers' lock and take it. `None` when there is no store and
    /// `create` isn't set.
    pub(super) fn locked(&self, create: bool) -> Result<Option<sys::Locked>> {
        #[cfg(test)]
        if let Some(other) = BEFORE_LOCK.take() {
            other();
        }
        sys::lock(self, create)
    }

    fn v1_path(&self) -> PathBuf {
        self.dir.join("v1")
    }

    fn projects_path(&self) -> PathBuf {
        self.v1_path().join(PROJECTS)
    }
}

/// The directories of `v1` that hold one file per project.
pub(super) const PROJECTS: &str = "projects";
pub(super) const REFUSALS: &str = "refusals";

/// Read the project file while the lock is held.
pub(super) fn read_project(
    locked: &sys::Locked,
    name: &str,
    root: &Path,
) -> Result<Option<ProjectGrants>> {
    let Some(bytes) = sys::read_in(&locked.projects, name, MAX_FILE)? else {
        return Ok(None);
    };
    parse_project(root, &locked.projects.path.join(name), &bytes).map(Some)
}

fn parse_project(root: &Path, path: &Path, bytes: &[u8]) -> Result<ProjectGrants> {
    if bytes.len() as u64 > MAX_FILE {
        return Err(Error::malformed(path, "larger than 4 MiB"));
    }
    ProjectGrants::parse(root, path, bytes)
}

/// Whether `path` is that of a project's file in one of them.
pub(super) fn is_record_path(path: &Path) -> bool {
    let name = |p: &Path| p.file_name().and_then(|n| n.to_str()).map(str::to_owned);
    let in_store = path
        .parent()
        .and_then(name)
        .is_some_and(|dir| dir == PROJECTS || dir == REFUSALS);
    in_store
        && name(path)
            .and_then(|n| n.strip_suffix(".json").map(is_sha256_hex))
            .unwrap_or(false)
}

pub(super) fn file_name(id: &str) -> String {
    format!("{id}.json")
}

#[cfg(test)]
thread_local! {
    /// What another process does for a test while the next writer on this
    /// thread waits for the lock.
    pub(super) static BEFORE_LOCK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

impl sys::Locked {
    /// Whether anything is in the place of a project's file.
    pub(super) fn has_project(&self, name: &str) -> Result<bool> {
        sys::exists(&self.projects, name)
    }
}

/// Replace a record. If that fails when the new one is in place already, as
/// when the directory can't be brought to disk, put back what was there: after
/// an error nothing may count that didn't before.
pub(super) fn replace_or_restore(dir: &sys::Dir, name: &str, bytes: &[u8], max: u64) -> Result<()> {
    let old = sys::read_in(dir, name, max);
    sys::replace(dir, name, bytes, max).inspect_err(|_| {
        // Nothing more can be done if this fails, too.
        let _ = match old {
            Ok(old) if sys::read_in(dir, name, max).is_ok_and(|now| now == old) => Ok(()),
            Ok(Some(old)) => sys::replace(dir, name, &old, max),
            Ok(None) => sys::remove(dir, name).map(drop),
            // What can't be read may have been a lasting no, so something that
            // can't be understood takes its place.
            Err(_)
                if sys::read_in(dir, name, max).is_ok_and(|now| now.as_deref() == Some(bytes)) =>
            {
                sys::replace(dir, name, b"{", max)
            }
            Err(_) => Ok(()),
        };
    })
}

/// Remove a refusal, as the last step of what ends it. If that fails, it
/// stands.
pub(super) fn remove_refusal(refusals: &sys::Dir, name: &str, max: u64) -> Result<bool> {
    let old = sys::read_in(refusals, name, max).ok().flatten();
    sys::remove(refusals, name).inspect_err(|_| {
        if sys::exists(refusals, name).is_ok_and(|there| !there) {
            // One that can't be read is a no as well.
            let _ = sys::replace(refusals, name, &old.unwrap_or_else(|| b"{}".into()), max);
        }
    })
}

#[cfg(test)]
type Fault = Box<dyn FnMut(&str, &Path) -> bool>;

#[cfg(test)]
thread_local! {
    /// Says for a test which `write`, `delete` or `sync` of a path fails.
    pub(super) static FAULT: std::cell::RefCell<Option<Fault>> =
        const { std::cell::RefCell::new(None) };
    /// Whether a test does without flushing to disk.
    pub(super) static NO_FLUSH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Fail here if a test wants that.
fn fault(what: &str, path: &Path) -> Result<()> {
    #[cfg(test)]
    if FAULT.with_borrow_mut(|f| f.as_mut().is_some_and(|f| f(what, path))) {
        return Err(Error::io(path, std::io::Error::other(format!("no {what}"))));
    }
    let _ = (what, path);
    Ok(())
}

/// Bring a file or a directory to disk with `sync`.
fn flush(sync: impl FnOnce() -> std::io::Result<()>) -> std::io::Result<()> {
    #[cfg(test)]
    if NO_FLUSH.get() {
        return Ok(());
    }
    sync()
}

#[derive(Clone, Copy)]
enum Expect {
    Dir,
    File,
}

/// Which checks an opened component must pass.
#[derive(Clone, Copy, PartialEq)]
enum Checks {
    /// Its type, owner and, on Unix, mode.
    All,
    /// Its type only, for [TrustStore::refusal].
    Type,
    /// All but its owner.
    NotOwner,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) mod sys {
    use super::super::FOREIGN_OWNER;
    use super::super::{Error, Result};
    use super::{Checks, Expect, MAX_FILE, PROJECTS, REFUSALS, TrustStore, fault, flush};
    use rustix::fs::{AtFlags, CWD, FileType, FlockOperation, Mode, OFlags};
    use rustix::io::Errno;
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::fd::{AsFd, BorrowedFd};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    use std::path::{Path, PathBuf};

    /// An open directory of `v1` and its path, for errors.
    pub(in super::super) struct Dir {
        file: File,
        pub(in super::super) path: PathBuf,
    }

    /// An open, checked `v1/projects` while `v1/lock` is held. Dropping it
    /// releases the lock.
    pub(in super::super) struct Locked {
        pub(in super::super) projects: Dir,
        v1: File,
        _lock: File,
    }

    impl Locked {
        /// Open and check `v1/refusals`. With `create` a missing one is made,
        /// and is on disk before this returns: a no must not be lost to a
        /// power cut that the deletion of the yes survives.
        pub(in super::super) fn refusals(
            &self,
            store: &TrustStore,
            create: bool,
        ) -> Result<Option<Dir>> {
            let v1_path = store.v1_path();
            let path = v1_path.join(REFUSALS);
            let Some(file) = subdir(&self.v1, REFUSALS, &path, create)? else {
                return Ok(None);
            };
            if create {
                sync_dir(&self.v1, &v1_path)?;
            }
            Ok(Some(Dir { file, path }))
        }
    }

    /// Read `name` in the directory `sub` of `v1`, with every check and no
    /// lock. A missing directory or file is `None`. A file over [MAX_FILE]
    /// is cut one byte after it.
    pub(in super::super) fn read(
        store: &TrustStore,
        sub: &str,
        name: &str,
    ) -> Result<Option<Vec<u8>>> {
        let read = read_with(store, sub, name, MAX_FILE, Checks::All);
        if read.as_ref().is_err_and(Error::is_foreign_owner) {
            // The check stopped there. Name what else is wrong, if anything.
            read_with(store, sub, name, 0, Checks::NotOwner)?;
        }
        read
    }

    /// [read] for a refusal whose owner and mode don't matter. Somebody else
    /// may control every component, so none may be a link, and nothing is
    /// read from anything but a regular file.
    pub(in super::super) fn read_unowned(
        store: &TrustStore,
        name: &str,
        max: u64,
    ) -> Result<Option<Vec<u8>>> {
        read_with(store, REFUSALS, name, max, Checks::Type)
    }

    fn read_with(
        store: &TrustStore,
        sub: &str,
        name: &str,
        max: u64,
        checks: Checks,
    ) -> Result<Option<Vec<u8>>> {
        let Some(top) = open_dir_with(CWD, &store.dir, &store.dir, checks)? else {
            return Ok(None);
        };
        let v1_path = store.v1_path();
        let Some(v1) = open_dir_with(top.as_fd(), "v1", &v1_path, checks)? else {
            return Ok(None);
        };
        let path = v1_path.join(sub);
        let Some(file) = open_dir_with(v1.as_fd(), sub, &path, checks)? else {
            return Ok(None);
        };
        read_file(&Dir { file, path }, name, max, checks)
    }

    /// Open the store for writing and take the exclusive lock on `v1/lock`.
    /// With `create`, missing directories are created; without it, a missing
    /// directory is `None`.
    pub(in super::super) fn lock(store: &TrustStore, create: bool) -> Result<Option<Locked>> {
        let top = match open_dir(CWD, &store.dir, &store.dir)? {
            Some(top) => top,
            None if create => create_top(&store.dir)?,
            None => return Ok(None),
        };
        let v1_path = store.v1_path();
        let Some(v1) = subdir(&top, "v1", &v1_path, create)? else {
            return Ok(None);
        };
        let lock_path = v1_path.join("lock");
        let lock = open_lock(&v1, &lock_path)?;
        check(&lock, &lock_path, Expect::File)?;
        loop {
            match rustix::fs::flock(&lock, FlockOperation::LockExclusive) {
                Ok(()) => break,
                Err(Errno::INTR) => continue,
                Err(e) => return Err(Error::io(&lock_path, e)),
            }
        }
        let path = store.projects_path();
        let Some(file) = subdir(&v1, PROJECTS, &path, create)? else {
            return Ok(None);
        };
        Ok(Some(Locked {
            projects: Dir { file, path },
            v1,
            _lock: lock,
        }))
    }

    /// Read and check a file of an open directory. One over `max` is cut one
    /// byte after it.
    pub(in super::super) fn read_in(dir: &Dir, name: &str, max: u64) -> Result<Option<Vec<u8>>> {
        read_file(dir, name, max, Checks::All)
    }

    /// Whether anything has that name, whatever it is.
    pub(in super::super) fn exists(dir: &Dir, name: &str) -> Result<bool> {
        match rustix::fs::statat(&dir.file, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => Ok(true),
            Err(Errno::NOENT) => Ok(false),
            Err(e) => Err(Error::io(dir.path.join(name), e)),
        }
    }

    /// Delete a file without checking it. Returns whether there was one.
    pub(in super::super) fn remove(dir: &Dir, name: &str) -> Result<bool> {
        let path = dir.path.join(name);
        fault("delete", &path)?;
        let removed = match rustix::fs::unlinkat(&dir.file, name, AtFlags::empty()) {
            Ok(()) => true,
            Err(Errno::NOENT) => false,
            Err(e) => return Err(Error::io(path, e)),
        };
        sync(dir)?;
        Ok(removed)
    }

    /// Bring what changed in a directory to disk. A caller that finds nothing
    /// to do does this as well: an earlier one may have changed it and failed
    /// here.
    pub(in super::super) fn sync(dir: &Dir) -> Result<()> {
        sync_dir(&dir.file, &dir.path)
    }

    fn sync_dir(dir: &File, path: &Path) -> Result<()> {
        fault("sync", path)?;
        flush(|| Ok(rustix::fs::fsync(dir)?)).map_err(|e| Error::io(path, e))
    }

    /// Write `bytes` to a temporary file in `dir`, fsync it, rename it
    /// over `name` and fsync the directory. The caller holds the lock, so one
    /// temporary name per project suffices; a stale one from a crash is removed.
    /// More than `max` bytes is refused, leaving the old file as it was.
    pub(in super::super) fn replace(dir: &Dir, name: &str, bytes: &[u8], max: u64) -> Result<()> {
        let projects = &dir.file;
        let dir_path = &dir.path;
        if bytes.len() as u64 > max {
            return Err(Error::invalid(format!(
                "the record {} would be larger than {} KiB",
                dir_path.join(name).display(),
                max >> 10
            )));
        }
        let temp = format!(".{name}.tmp");
        let temp_path = dir_path.join(&temp);
        match rustix::fs::unlinkat(projects, temp.as_str(), AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => {}
            Err(e) => return Err(Error::io(&temp_path, e)),
        }
        let written = (|| -> Result<()> {
            fault("write", &dir_path.join(name))?;
            let fd = rustix::fs::openat(
                projects,
                temp.as_str(),
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            )
            .map_err(|e| Error::io(&temp_path, e))?;
            let mut file = File::from(fd);
            rustix::fs::fchmod(&file, Mode::RUSR | Mode::WUSR)
                .map_err(|e| Error::io(&temp_path, e))?;
            file.write_all(bytes)
                .map_err(|e| Error::io(&temp_path, e))?;
            flush(|| file.sync_all()).map_err(|e| Error::io(&temp_path, e))?;
            rustix::fs::renameat(projects, temp.as_str(), projects, name)
                .map_err(|e| Error::io(dir_path.join(name), e))
        })();
        if written.is_err() {
            let _ = rustix::fs::unlinkat(projects, temp.as_str(), AtFlags::empty());
        }
        written?;
        sync(dir)
    }

    /// The ownership, mode and type checks, on an open descriptor.
    fn check(file: &File, path: &Path, expect: Expect) -> Result<()> {
        check_with(file, path, expect, Checks::All)
    }

    fn check_with(file: &File, path: &Path, expect: Expect, checks: Checks) -> Result<()> {
        let meta = file.metadata().map_err(|e| Error::io(path, e))?;
        let (right_type, what, mode) = match expect {
            Expect::Dir => (meta.is_dir(), "a directory", "0700"),
            Expect::File => (meta.is_file(), "a regular file", "0600"),
        };
        if !right_type {
            return Err(Error::insecure(path, format!("not {what}")));
        }
        if checks == Checks::Type {
            return Ok(());
        }
        let uid = rustix::process::geteuid().as_raw();
        if checks != Checks::NotOwner && meta.uid() != uid {
            return Err(Error::insecure(
                path,
                format!(
                    "{FOREIGN_OWNER}uid {}, not the current user ({uid})",
                    meta.uid()
                ),
            ));
        }
        if meta.mode() & 0o077 != 0 {
            return Err(Error::insecure(
                path,
                format!(
                    "mode {:04o} gives group or others access; expected {mode}",
                    meta.mode() & 0o7777
                ),
            ));
        }
        Ok(())
    }

    /// Open `v1/lock` for writing. A new lock is made 0600 whatever the umask; an
    /// existing one keeps its inode, which other writers may hold.
    fn open_lock(v1: &File, path: &Path) -> Result<File> {
        let flags = OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
        let owner = Mode::RUSR | Mode::WUSR;
        loop {
            match rustix::fs::openat(v1, "lock", flags, Mode::empty()) {
                Ok(fd) => return Ok(File::from(fd)),
                Err(Errno::NOENT) => {}
                Err(e) => return Err(open_error(v1.as_fd(), "lock", path, e, Expect::File)),
            }
            match rustix::fs::openat(v1, "lock", flags | OFlags::CREATE | OFlags::EXCL, owner) {
                Ok(fd) => {
                    let lock = File::from(fd);
                    rustix::fs::fchmod(&lock, owner).map_err(|e| Error::io(path, e))?;
                    return Ok(lock);
                }
                // Another writer created it first.
                Err(Errno::EXIST) => {}
                Err(e) => return Err(open_error(v1.as_fd(), "lock", path, e, Expect::File)),
            }
        }
    }

    /// Turn a failed `O_NOFOLLOW` open into an error, naming a symlink.
    fn open_error(
        dir: BorrowedFd<'_>,
        name: &str,
        path: &Path,
        err: Errno,
        expect: Expect,
    ) -> Error {
        let stat = match err {
            Errno::LOOP | Errno::NOTDIR => rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW),
            _ => return Error::io(path, err),
        };
        match stat.map(|s| (FileType::from_raw_mode(s.st_mode), expect)) {
            Ok((FileType::Symlink, _)) => Error::insecure(path, "is a symlink"),
            Ok((_, Expect::Dir)) => Error::insecure(path, "not a directory"),
            _ => Error::io(path, err),
        }
    }

    /// Open and check a directory. A missing one is `None`. `name` is relative
    /// to `dir`, or absolute with [CWD].
    fn open_dir(dir: BorrowedFd<'_>, name: impl AsRef<Path>, path: &Path) -> Result<Option<File>> {
        open_dir_with(dir, name, path, Checks::All)
    }

    fn open_dir_with(
        dir: BorrowedFd<'_>,
        name: impl AsRef<Path>,
        path: &Path,
        checks: Checks,
    ) -> Result<Option<File>> {
        let name = name.as_ref();
        match rustix::fs::openat(
            dir,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => {
                let file = File::from(fd);
                check_with(&file, path, Expect::Dir, checks)?;
                Ok(Some(file))
            }
            Err(Errno::NOENT) => Ok(None),
            Err(err) => Err(dir_open_error(dir, name, path, err)),
        }
    }

    fn dir_open_error(dir: BorrowedFd<'_>, name: &Path, path: &Path, err: Errno) -> Error {
        match name.to_str() {
            Some(name) => open_error(dir, name, path, err, Expect::Dir),
            None => Error::io(path, err),
        }
    }

    /// Create the trust directory and any missing parents. The directory
    /// itself is made as [new_dir] makes one.
    fn create_top(dir: &Path) -> Result<File> {
        if let Some(parent) = dir.parent() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)
                .map_err(|e| Error::io(parent, e))?;
        }
        new_dir(CWD, dir, dir)
    }

    /// Open a subdirectory, creating it with [new_dir] when `create` is set and
    /// it is missing.
    fn subdir(parent: &File, name: &str, path: &Path, create: bool) -> Result<Option<File>> {
        if let Some(dir) = open_dir(parent.as_fd(), name, path)? {
            return Ok(Some(dir));
        }
        if !create {
            return Ok(None);
        }
        new_dir(parent.as_fd(), Path::new(name), path).map(Some)
    }

    /// Create a directory 0700 whatever the umask, then open and check it. One
    /// another writer created first is only opened and checked. One this call
    /// created but could not make usable is removed again.
    fn new_dir(parent: BorrowedFd<'_>, name: &Path, path: &Path) -> Result<File> {
        match rustix::fs::mkdirat(parent, name, Mode::RWXU) {
            Ok(()) => {}
            Err(Errno::EXIST) => {
                return open_dir(parent, name, path)?.ok_or_else(|| Error::io(path, Errno::NOENT));
            }
            Err(e) => return Err(Error::io(path, e)),
        }
        let made = open_new_dir(parent, name, path);
        if made.is_err() {
            let _ = rustix::fs::unlinkat(parent, name, AtFlags::REMOVEDIR);
        }
        made
    }

    /// Open a directory just created, first giving the owner access when the
    /// umask took it, and make it private.
    fn open_new_dir(parent: BorrowedFd<'_>, name: &Path, path: &Path) -> Result<File> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let opened = match rustix::fs::openat(parent, name, flags, Mode::empty()) {
            Err(Errno::ACCESS) => {
                chmod_unopened(parent, name, path)?;
                rustix::fs::openat(parent, name, flags, Mode::empty())
            }
            opened => opened,
        };
        let fd = opened.map_err(|e| dir_open_error(parent, name, path, e))?;
        make_private(File::from(fd), path)
    }

    /// Set a directory the owner cannot read to 0700 without opening it for
    /// reading. An `O_PATH` descriptor needs no permission on the directory,
    /// and a chmod through `/proc/self/fd` reaches the inode it opened, never a
    /// symlink put in its place.
    #[cfg(target_os = "linux")]
    fn chmod_unopened(parent: BorrowedFd<'_>, name: &Path, path: &Path) -> Result<()> {
        use std::os::fd::AsRawFd;
        let fd = rustix::fs::openat(
            parent,
            name,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| dir_open_error(parent, name, path, e))?;
        rustix::fs::chmod(format!("/proc/self/fd/{}", fd.as_raw_fd()), Mode::RWXU)
            .map_err(|e| Error::io(path, e))
    }

    /// Set a directory the owner cannot read to 0700 without opening it. With
    /// `AT_SYMLINK_NOFOLLOW`, a symlink put in its place is changed instead of
    /// its target, and the open that follows refuses it.
    #[cfg(target_os = "macos")]
    fn chmod_unopened(parent: BorrowedFd<'_>, name: &Path, path: &Path) -> Result<()> {
        rustix::fs::chmodat(parent, name, Mode::RWXU, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|e| Error::io(path, e))
    }

    /// Set a just-created directory we own to 0700, then check it.
    fn make_private(dir: File, path: &Path) -> Result<File> {
        let meta = dir.metadata().map_err(|e| Error::io(path, e))?;
        if meta.is_dir() && meta.uid() == rustix::process::geteuid().as_raw() {
            rustix::fs::fchmod(&dir, Mode::RWXU).map_err(|e| Error::io(path, e))?;
        }
        check(&dir, path, Expect::Dir)?;
        Ok(dir)
    }

    /// Open, check and read a file. `O_NONBLOCK` keeps a FIFO or device from
    /// blocking the open and `O_NOCTTY` a terminal from becoming ours, before
    /// the type check refuses them.
    fn read_file(dir: &Dir, name: &str, max: u64, checks: Checks) -> Result<Option<Vec<u8>>> {
        let path = dir.path.join(name);
        let fd = match rustix::fs::openat(
            &dir.file,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(e) => {
                return Err(open_error(dir.file.as_fd(), name, &path, e, Expect::File));
            }
        };
        let file = File::from(fd);
        check_with(&file, &path, Expect::File, checks)?;
        let mut bytes = Vec::new();
        file.take(max + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| Error::io(&path, e))?;
        Ok(Some(bytes))
    }
}

#[cfg(target_os = "windows")]
pub(super) mod sys {
    use super::super::FOREIGN_OWNER;
    use super::super::{Error, Result};
    use super::{Checks, Expect, MAX_FILE, PROJECTS, REFUSALS, TrustStore, fault, flush};
    use std::fs::{self, File, OpenOptions};
    use std::io::{self, Read, Write};
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::path::{Path, PathBuf};
    use std::time::Duration;
    use windows_permissions::constants::{SeObjectType, SecurityInformation};
    use windows_permissions::utilities::current_process_sid;
    use windows_permissions::wrappers::{GetSecurityDescriptorOwner, GetSecurityInfo};

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const BUILTIN_ADMINISTRATORS_SID: &str = "S-1-5-32-544";

    /// An open directory of `v1`. The handle has no `FILE_SHARE_DELETE`, so
    /// the directory can't be renamed or replaced with a junction while
    /// operations run on paths underneath it.
    pub(in super::super) struct Dir {
        _file: File,
        pub(in super::super) path: PathBuf,
    }

    /// Open, checked store directory handles while `v1/lock` is held, each
    /// kept from being replaced as in [Dir]. Dropping releases the handles and
    /// lock.
    pub(in super::super) struct Locked {
        _top: File,
        _v1: File,
        pub(in super::super) projects: Dir,
        _lock: File,
    }

    impl Locked {
        /// Open and check `v1/refusals`. With `create` a missing one is made.
        pub(in super::super) fn refusals(
            &self,
            store: &TrustStore,
            create: bool,
        ) -> Result<Option<Dir>> {
            let path = store.v1_path().join(REFUSALS);
            Ok(subdir(&path, create)?.map(|_file| Dir { _file, path }))
        }
    }

    /// Read `name` in the directory `sub` of `v1`, with every check and no
    /// lock. A missing directory or file is `None`. A file over [MAX_FILE]
    /// is cut one byte after it.
    pub(in super::super) fn read(
        store: &TrustStore,
        sub: &str,
        name: &str,
    ) -> Result<Option<Vec<u8>>> {
        let read = read_with(store, sub, name, MAX_FILE, Checks::All);
        if read.as_ref().is_err_and(Error::is_foreign_owner) {
            // The check stopped there. Name what else is wrong, if anything.
            read_with(store, sub, name, 0, Checks::NotOwner)?;
        }
        read
    }

    /// [read] for a refusal whose owner doesn't matter. Somebody else may
    /// control every component, so none may be a reparse point, and nothing
    /// is read from anything but a regular file.
    pub(in super::super) fn read_unowned(
        store: &TrustStore,
        name: &str,
        max: u64,
    ) -> Result<Option<Vec<u8>>> {
        read_with(store, REFUSALS, name, max, Checks::Type)
    }

    fn read_with(
        store: &TrustStore,
        sub: &str,
        name: &str,
        max: u64,
        checks: Checks,
    ) -> Result<Option<Vec<u8>>> {
        let Some(_top) = open_dir_with(&store.dir, checks)? else {
            return Ok(None);
        };
        let v1_path = store.v1_path();
        let Some(_v1) = open_dir_with(&v1_path, checks)? else {
            return Ok(None);
        };
        let path = v1_path.join(sub);
        let Some(_file) = open_dir_with(&path, checks)? else {
            return Ok(None);
        };
        read_file(&Dir { _file, path }, name, max, checks)
    }

    /// Open the store for writing and take the exclusive lock on `v1/lock`.
    /// With `create`, missing directories are created; without it, a missing
    /// directory is `None`.
    pub(in super::super) fn lock(store: &TrustStore, create: bool) -> Result<Option<Locked>> {
        let top = match open_dir(&store.dir)? {
            Some(top) => top,
            None if create => create_top(&store.dir)?,
            None => return Ok(None),
        };
        let v1_path = store.v1_path();
        let Some(v1) = subdir(&v1_path, create)? else {
            return Ok(None);
        };
        let lock_path = v1_path.join("lock");
        let lock = open_lock(&lock_path)?;
        check(&lock, &lock_path, Expect::File)?;
        lock.lock().map_err(|e| Error::io(&lock_path, e))?;
        let path = store.v1_path().join(PROJECTS);
        let Some(_file) = subdir(&path, create)? else {
            return Ok(None);
        };
        Ok(Some(Locked {
            _top: top,
            _v1: v1,
            projects: Dir { _file, path },
            _lock: lock,
        }))
    }

    /// Read and check a file of an open directory. One over `max` is cut one
    /// byte after it.
    pub(in super::super) fn read_in(dir: &Dir, name: &str, max: u64) -> Result<Option<Vec<u8>>> {
        read_file(dir, name, max, Checks::All)
    }

    /// Whether anything has that name, whatever it is.
    pub(in super::super) fn exists(dir: &Dir, name: &str) -> Result<bool> {
        let path = dir.path.join(name);
        match fs::symlink_metadata(&path) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(Error::io(path, e)),
        }
    }

    /// Delete a file without checking it. Returns whether there was one.
    pub(in super::super) fn remove(dir: &Dir, name: &str) -> Result<bool> {
        let path = dir.path.join(name);
        fault("delete", &path)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(Error::io(path, e)),
        }
    }

    /// Windows has no way to bring only a directory to disk.
    pub(in super::super) fn sync(_dir: &Dir) -> Result<()> {
        Ok(())
    }

    /// Write `bytes` to a temporary file in `dir`, sync it, drop the
    /// handle, and rename it over `name`. The caller holds the lock, so one
    /// temporary name per project suffices; a stale one from a crash is removed.
    /// More than `max` bytes is refused, leaving the old file as it was.
    pub(in super::super) fn replace(dir: &Dir, name: &str, bytes: &[u8], max: u64) -> Result<()> {
        let dir_path = &dir.path;
        if bytes.len() as u64 > max {
            return Err(Error::invalid(format!(
                "the record {} would be larger than {} KiB",
                dir_path.join(name).display(),
                max >> 10
            )));
        }
        let temp = format!(".{name}.tmp");
        let temp_path = dir_path.join(&temp);
        match fs::remove_file(&temp_path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::io(&temp_path, e)),
        }
        let written = (|| -> Result<()> {
            fault("write", &dir_path.join(name))?;
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&temp_path)
                .map_err(|e| Error::io(&temp_path, e))?;
            file.write_all(bytes)
                .map_err(|e| Error::io(&temp_path, e))?;
            flush(|| file.sync_all()).map_err(|e| Error::io(&temp_path, e))?;
            drop(file);
            fs::rename(&temp_path, dir_path.join(name))
                .map_err(|e| Error::io(dir_path.join(name), e))
        })();
        if written.is_err() {
            let _ = fs::remove_file(&temp_path);
        }
        written
    }

    /// Ownership and type checks on an open handle. Unix mode checks are
    /// skipped on Windows; reparse points are refused where Unix refuses
    /// symlinks.
    fn check(file: &File, path: &Path, expect: Expect) -> Result<()> {
        check_with(file, path, expect, Checks::All)
    }

    fn check_with(file: &File, path: &Path, expect: Expect, checks: Checks) -> Result<()> {
        let meta = file.metadata().map_err(|e| Error::io(path, e))?;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(Error::insecure(path, "is a reparse point"));
        }
        let (right_type, what) = match expect {
            Expect::Dir => (meta.is_dir(), "a directory"),
            Expect::File => (meta.is_file(), "a regular file"),
        };
        if !right_type {
            return Err(Error::insecure(path, format!("not {what}")));
        }
        if checks != Checks::All {
            return Ok(());
        }
        check_owner(file, path)
    }

    /// Whether the user owns a file or directory that may be anywhere.
    pub(crate) fn own(path: &Path) -> Result<()> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .map_err(|e| Error::io(path, e))?;
        let meta = file.metadata().map_err(|e| Error::io(path, e))?;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(Error::insecure(path, "is a reparse point"));
        }
        check_owner(&file, path)
    }

    fn check_owner(file: &File, path: &Path) -> Result<()> {
        let sd = GetSecurityInfo(
            file,
            SeObjectType::SE_FILE_OBJECT,
            SecurityInformation::Owner,
        )
        .map_err(|e| Error::io(path, e))?;
        let owner = GetSecurityDescriptorOwner(&sd)
            .map_err(|e| Error::io(path, e))?
            .ok_or_else(|| Error::insecure(path, "has no owner SID"))?;
        let current = current_process_sid().map_err(|e| Error::io(path, e))?;
        if owner == &*current {
            return Ok(());
        }
        // Elevated administrator processes on Windows create files owned by
        // BUILTIN\Administrators (S-1-5-32-544) by default.
        let admins: windows_permissions::LocalBox<windows_permissions::Sid> =
            BUILTIN_ADMINISTRATORS_SID
                .parse()
                .map_err(|e| Error::io(path, e))?;
        if owner == &*admins {
            return Ok(());
        }
        Err(Error::insecure(
            path,
            format!("{FOREIGN_OWNER}{owner}, not the current user ({current})"),
        ))
    }

    fn open_lock(path: &Path) -> Result<File> {
        loop {
            match OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(path)
            {
                Ok(file) => return Ok(file),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(Error::io(path, e)),
            }
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(path)
            {
                Ok(file) => return Ok(file),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(Error::io(path, e)),
            }
        }
    }

    fn open_dir(path: &Path) -> Result<Option<File>> {
        open_dir_with(path, Checks::All)
    }

    fn open_dir_with(path: &Path, checks: Checks) -> Result<Option<File>> {
        match OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
        {
            Ok(file) => {
                check_with(&file, path, Expect::Dir, checks)?;
                Ok(Some(file))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::io(path, e)),
        }
    }

    fn create_top(dir: &Path) -> Result<File> {
        if let Some(parent) = dir.parent() {
            fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
        }
        new_dir(dir)
    }

    fn subdir(path: &Path, create: bool) -> Result<Option<File>> {
        if let Some(dir) = open_dir(path)? {
            return Ok(Some(dir));
        }
        if !create {
            return Ok(None);
        }
        new_dir(path).map(Some)
    }

    fn new_dir(path: &Path) -> Result<File> {
        match fs::create_dir(path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                return open_dir(path)?
                    .ok_or_else(|| Error::io(path, io::Error::from(io::ErrorKind::NotFound)));
            }
            Err(e) => return Err(Error::io(path, e)),
        }
        let opened = open_dir(path)?
            .ok_or_else(|| Error::io(path, io::Error::from(io::ErrorKind::NotFound)));
        if opened.is_err() {
            let _ = fs::remove_dir(path);
        }
        opened
    }

    /// Open, check and read a file.
    fn read_file(dir: &Dir, name: &str, max: u64, checks: Checks) -> Result<Option<Vec<u8>>> {
        let path = dir.path.join(name);
        let mut tries = 0;
        let opened = loop {
            let opened = OpenOptions::new()
                .read(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&path);
            match opened {
                // Also while another writer replaces or deletes the file.
                // One that stays closed to us is still an error.
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied && tries < 50 => {
                    tries += 1;
                    std::thread::sleep(Duration::from_millis(1));
                }
                opened => break opened,
            }
        };
        let file = match opened {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::io(path, e)),
        };
        check_with(&file, &path, Expect::File, checks)?;
        let mut bytes = Vec::new();
        file.take(max + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| Error::io(&path, e))?;
        Ok(Some(bytes))
    }
}

/// `t` as RFC 3339 in UTC to the second, such as `2026-12-19T20:15:03Z`.
/// Times before 1970 are written as the epoch.
pub(super) fn rfc3339_utc(t: SystemTime) -> String {
    let secs = t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (year, month, day) = civil_from_days(secs / 86_400);
    let rem = secs % 86_400;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// The proleptic Gregorian date `days` after 1970-01-01, by counting
/// 400-year eras of 146097 days from 0000-03-01.
fn civil_from_days(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    (year, month, day)
}
