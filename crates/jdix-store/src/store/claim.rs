//! Claims on store names that a build writes in place, as an unsandboxed
//! build does in the system store.
//!
//! A claim is a marker file, `<state>/claims-v1/<name>`, in the store's
//! private state directory beside the store, `<parent>/.mise-pkg-state-<store
//! name>`. Nothing is added to the store itself. The holder keeps an
//! exclusive lock on the marker for as long as the claim lasts.
//!
//! Every publication into the store holds the store directory's shared
//! lock. Taking, releasing and sweeping claims hold its exclusive lock, the
//! one a GC observation takes, so none of them overlaps a publication.
//!
//! # Taking a claim
//!
//! Under the exclusive store lock:
//!
//! 1. Sweep stale claims (below).
//! 2. Create the marker empty, which is *unconfirmed*, and lock it. A marker
//!    that already exists is another holder's, so the claim is refused.
//! 3. Check that nothing is at `<store>/<name>`. If something is, remove the
//!    marker and refuse.
//! 4. Write the confirmation into the marker and sync it and its directory.
//!
//! Only then may the holder write at the name. So a *confirmed* marker means
//! that the name was empty when it was confirmed. It also means that no
//! publication has written there since, because every publication refuses
//! a confirmed name. Whatever is at the name is the holder's own unfinished
//! work.
//!
//! # Crash recovery
//!
//! A marker whose lock is free belongs to a holder that is gone: it crashed,
//! or a [Claim] was dropped while it could not take the store lock. Each
//! claim first sweeps them, under the exclusive store lock:
//!
//! - A confirmed stale marker: remove whatever is at the name and sync the
//!   store directory. Then empty the marker, sync it, and only then remove
//!   it. A crash before the emptying leaves the confirmed marker for the
//!   next sweep. A removal that a crash undoes brings back only an empty,
//!   unconfirmed marker, never a confirmed one over a name that something
//!   was published at since. If emptying the marker cannot be made durable,
//!   the confirmation is written back, so the name stays refused. Releasing
//!   a claim and failing to confirm one retire their marker the same way.
//! - A stale marker that cannot be finished, such as one this user cannot
//!   write, stays: the name stays
//!   refused, and the error is reported to the claim that asks for that
//!   name. Claims on other names go ahead.
//! - An unconfirmed stale marker: remove the marker only. Its holder stopped
//!   before step 4, so the name may hold a valid object that the claim was
//!   about to be refused for. That object is never touched.
//! - A locked marker is a live claim and stays.
//!
//! A publication sees only a confirmed marker as a claim, stale or live, and
//! refuses that name until a sweep or the holder's release removes it. It
//! ignores an unconfirmed marker, which can only be stale while it holds the
//! store lock.
//!
//! Store names are ASCII, and a store may fold case, so a claim covers every
//! spelling of its name that differs only in ASCII case.
//!
//! The holder must stop everything that writes at the name before it
//! releases or drops the [Claim], including while a panic unwinds: both
//! remove what is at the name, as soon as the store lock is free. The lock
//! is on the marker's open file description, which every duplicate of
//! [Claim::as_fd] shares, so releasing or dropping the claim unlocks it for
//! a builder holding a duplicate too.
//!
//! A builder that might outlive the holder's process can hold a duplicate
//! of [Claim::as_fd]. If the process exits without dropping the claim, or
//! lets go with [Claim::abandon], the duplicate keeps the claim live until
//! the builder exits too, and the next sweep then finishes it. Without one,
//! the claim goes stale when the holder's process does, and the next sweep
//! removes the name even if something still writes there.
//!
//! Removals go through the descriptor of the locked store directory, after
//! checking that it is the store the claim was taken in, so a claim never
//! removes anything from a store that replaced it.
//!
//! Every process that writes into the store must honor claims. An earlier
//! release of mise-pkg does not, and could publish over a claimed name, so
//! stop or upgrade every such writer before the first claim. Before going
//! back to such a release, finish every claim: with no build running, take
//! and release any claim, which sweeps the stale ones, and then check that
//! `<state>/claims-v1` is empty. A marker left there is one the sweep could
//! not finish, and taking a claim on its name reports why. Resolve it, or
//! remove the name and then the marker by hand, before the older release
//! runs. Otherwise a stale claim over an empty name lets the older release
//! publish there, and the next sweep after upgrading again removes what it
//! published.
//!
//! Claims live only in a state directory that this user owns. Any other
//! state path, missing, of another type or owner, or too long to name,
//! holds no claims, as beside a private store that never had any.
use super::{StoreLock, invalid, open_private, state_directory};
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, RenameFlags};
use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt};
use std::path::{Path, PathBuf};

const CLAIMS: &str = "claims-v1";
/// The content of a confirmed marker.
const CONFIRMED: &[u8] = b"mise-pkg claim v1\n";
/// How deep a removal descends before it moves a subtree up. Each level
/// holds a descriptor while its subtree is removed, so this bounds the
/// descriptors a removal needs, well below a low limit such as 64.
const MAX_DEPTH: usize = 16;

fn errno(error: rustix::io::Errno) -> io::Error {
    io::Error::from(error)
}

fn c_name(name: &[u8]) -> io::Result<CString> {
    CString::new(name).map_err(|_| invalid("invalid name"))
}

/// The claims directory of `store`, if its state directory can hold claims:
/// a directory this user owns. Anything else there holds none.
fn claims_directory(store: &Path) -> io::Result<Option<PathBuf>> {
    // A store path with no name, such as one ending in `..`, has no state
    // directory, so it holds no claims.
    if store.file_name().is_none() {
        return Ok(None);
    }
    let state = state_directory(store)?;
    match state.symlink_metadata() {
        Ok(meta) if meta.is_dir() && meta.uid() == rustix::process::geteuid().as_raw() => {
            Ok(Some(state.join(CLAIMS)))
        }
        Ok(_) => Ok(None),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::NotADirectory
                    | io::ErrorKind::InvalidFilename
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Open the claims directory of `store`, creating it, and the state
/// directory where this user can, private to this user. For the system
/// store, setup creates the state directory, since only root can.
/// Each directory and its entry in its parent are synced, so a crash cannot
/// lose the claims written in them.
fn open_claims(store: &Path) -> io::Result<File> {
    let state = state_directory(store)?;
    // Sync the parent whenever the entry may be new: an earlier claim that
    // created it may have stopped before its sync.
    let create = |path: &Path, parent: &Path| {
        match fs::DirBuilder::new().mode(0o700).create(path) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
                return Err(io::Error::new(
                    error.kind(),
                    format!("cannot create {}: {error}", path.display()),
                ));
            }
            _ => {}
        }
        File::open(parent)?.sync_all()
    };
    let parent = state
        .parent()
        .ok_or_else(|| invalid("expected a named store directory"))?;
    create(&state, parent)?;
    open_private(&state)?;
    let claims = state.join(CLAIMS);
    create(&claims, &state)?;
    open_private(&claims)
}

/// Every entry name in `dir`.
fn names(dir: &File) -> io::Result<Vec<Vec<u8>>> {
    let mut names = Vec::new();
    for entry in Dir::read_from(dir).map_err(errno)? {
        let entry = entry.map_err(errno)?;
        let name = entry.file_name().to_bytes();
        if name != b"." && name != b".." {
            names.push(name.to_vec());
        }
    }
    Ok(names)
}

/// Open `name` in `dir`, never following a link.
fn open_at(dir: &File, name: &CStr, flags: OFlags, mode: Mode) -> io::Result<File> {
    rustix::fs::openat(dir, name, flags | OFlags::NOFOLLOW | OFlags::CLOEXEC, mode)
        .map(File::from)
        .map_err(errno)
}

fn open_marker(dir: &File, name: &CStr, write: bool) -> io::Result<File> {
    let access = if write { OFlags::RDWR } else { OFlags::RDONLY };
    open_at(dir, name, access, Mode::empty())
}

/// Whether `name` in `dir` is still the file `held`.
fn same_at(dir: &File, name: &CStr, held: &File) -> io::Result<bool> {
    let now = rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW).map_err(errno)?;
    let held = held.metadata()?;
    Ok((held.dev(), held.ino()) == (now.st_dev as u64, now.st_ino as u64))
}

/// Remove a marker so that a crash can only bring it back unconfirmed:
/// empty it and sync it first. If that fails and `confirmed` says the
/// marker may hold the confirmation, write it back, so that publications
/// keep refusing the name until a sweep finishes it.
fn retire(marker: &File, dir: &File, name: &CStr, confirmed: bool) -> io::Result<()> {
    if let Err(error) = marker.set_len(0).and_then(|()| marker.sync_all()) {
        if confirmed {
            let restored = marker
                .set_len(0)
                .and_then(|()| marker.write_all_at(CONFIRMED, 0))
                .and_then(|()| marker.sync_all());
            if let Err(again) = restored {
                return Err(io::Error::new(
                    error.kind(),
                    format!("{error}, and restoring the claim failed: {again}"),
                ));
            }
        }
        return Err(error);
    }
    rustix::fs::unlinkat(dir, name, AtFlags::empty()).map_err(errno)?;
    dir.sync_all()
}

fn is_confirmed(marker: &File) -> io::Result<bool> {
    let meta = marker.metadata()?;
    if !meta.is_file() || meta.len() != CONFIRMED.len() as u64 {
        return Ok(false);
    }
    let mut text = Vec::with_capacity(CONFIRMED.len());
    let reader = marker;
    reader.take(CONFIRMED.len() as u64).read_to_end(&mut text)?;
    Ok(text == CONFIRMED)
}

fn busy(store: &Path, name: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        format!(
            "{} is claimed by a build that writes it in place",
            store.join(name).display()
        ),
    )
}

/// Every name with a confirmed claim in `store`, in lower case. Read it
/// only while holding the store directory's lock, shared or exclusive: then
/// no claim is being taken, so only a confirmed marker counts. A marker
/// that cannot be read counts as a claim on its own name only.
pub(crate) struct Claimed(std::collections::BTreeSet<Vec<u8>>);

impl Claimed {
    pub(crate) fn read(store: &Path) -> io::Result<Self> {
        Self::read_matching(store, None)
    }

    /// Read only the markers for `only`, in any ASCII case, if given.
    fn read_matching(store: &Path, only: Option<&str>) -> io::Result<Self> {
        let mut confirmed = std::collections::BTreeSet::new();
        let Some(claims) = claims_directory(store)? else {
            return Ok(Self(confirmed));
        };
        // Claims are only ever created in a private directory, never
        // through a link or in anything else at this path.
        let dir = match rustix::fs::open(
            &claims,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(dir) => File::from(dir),
            Err(rustix::io::Errno::NOENT | rustix::io::Errno::NOTDIR | rustix::io::Errno::LOOP) => {
                return Ok(Self(confirmed));
            }
            Err(error) => return Err(errno(error)),
        };
        for name in names(&dir)? {
            if only.is_some_and(|only| !name.eq_ignore_ascii_case(only.as_bytes())) {
                continue;
            }
            let claim = match open_marker(&dir, &c_name(&name)?, false) {
                Ok(file) => is_confirmed(&file).unwrap_or(true),
                Err(error) if error.kind() == io::ErrorKind::NotFound => false,
                // Fail closed for this name alone.
                Err(_) => true,
            };
            if claim {
                confirmed.insert(name.to_ascii_lowercase());
            }
        }
        Ok(Self(confirmed))
    }

    /// Fail with WouldBlock if a claim covers `name`, in any ASCII case.
    pub(crate) fn refuse(&self, store: &Path, name: &str) -> io::Result<()> {
        if self.0.contains(&name.as_bytes().to_ascii_lowercase()) {
            return Err(busy(store, name));
        }
        Ok(())
    }
}

/// Refuse to publish or reuse `name` in `store` while it is claimed. The
/// caller holds the store directory's lock.
pub(crate) fn refuse_claimed(store: &Path, name: &str) -> io::Result<()> {
    Claimed::read_matching(store, Some(name))?.refuse(store, name)
}

/// The device and inode of a file.
fn identity(file: &File) -> io::Result<(u64, u64)> {
    let meta = file.metadata()?;
    Ok((meta.dev(), meta.ino()))
}

/// Lock an existing store exclusively, approve it with `check` under the
/// lock, and make sure the path still names the locked directory.
fn exclusive(
    store: &Path,
    check: impl FnOnce() -> io::Result<()>,
    wait: bool,
) -> io::Result<StoreLock> {
    let dir = open_private(store)?;
    let lock = if wait {
        StoreLock::exclusive(dir)?
    } else {
        StoreLock::try_exclusive(dir)?
    };
    check()?;
    let now = store.symlink_metadata()?;
    if identity(lock.file())? != (now.dev(), now.ino()) {
        return Err(invalid("the store was replaced while it was locked"));
    }
    Ok(lock)
}

/// A store name that a build writes in place. Dropping it releases it if
/// the store lock is free at once. Otherwise it only unlocks the marker,
/// which leaves the claim stale for the next sweep to finish.
pub struct Claim {
    store: PathBuf,
    /// The store directory the claim was taken in.
    store_id: (u64, u64),
    name: String,
    claims: File,
    /// The locked marker. [Self::finish] unlocks it explicitly, which
    /// unlocks every duplicate of it too. [Self::abandon] only closes it.
    marker: Option<File>,
    /// A failed copy could not seal the output again, so its modes may no
    /// longer be the ones the build left, and it is never moved.
    unsealed: bool,
    /// A copy of the output reached its destination, so it is out, even if
    /// what followed failed, and never moved again.
    published: bool,
}

impl std::fmt::Debug for Claim {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Claim").field("path", &self.path()).finish()
    }
}

/// Claim `name` in `store`, approved by `check` under the exclusive store
/// lock. Sweeps stale claims first. Fails with WouldBlock if `name` is
/// claimed already, and with AlreadyExists if anything is at `name`.
///
/// This waits for every installation into `store` to finish, so never call
/// it while this process holds a lock on the same store.
pub(crate) fn take(
    store: &Path,
    name: &str,
    check: impl FnOnce() -> io::Result<()>,
) -> io::Result<Claim> {
    if crate::metadata::path_hash(&format!("{}{name}", crate::metadata::PREFIX)).is_none() {
        return Err(invalid("invalid store name"));
    }
    let store_lock = exclusive(store, check, true)?;
    // One descriptor, opened under the store lock, serves every step below,
    // so the marker is created in, and synced with, the same directory.
    let claims = open_claims(store)?;
    // A stale claim that could not be finished keeps only its own name.
    for (stale, error) in sweep_locked(store_lock.file(), &claims)? {
        if stale.eq_ignore_ascii_case(name.as_bytes()) {
            return Err(io::Error::new(
                error.kind(),
                format!(
                    "a crashed build's claim on {} cannot be finished: {error}",
                    store.join(OsStr::from_bytes(&stale)).display()
                ),
            ));
        }
    }
    // Every marker left is a live claim, perhaps on another spelling of
    // the same name.
    if names(&claims)?
        .iter()
        .any(|other| other.eq_ignore_ascii_case(name.as_bytes()))
    {
        return Err(busy(store, name));
    }
    let c = c_name(name.as_bytes())?;
    let file = match open_at(
        &claims,
        &c,
        OFlags::RDWR | OFlags::CREATE | OFlags::EXCL,
        Mode::RUSR | Mode::WUSR,
    ) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            return Err(busy(store, name));
        }
        Err(error) => return Err(error),
    };
    let store_id = identity(store_lock.file())?;
    // Nothing else opens a new marker while the store lock is held. A
    // process spawned meanwhile may inherit a duplicate of it, so a failure
    // below unlocks it explicitly rather than only closing it.
    file.try_lock()?;
    let lock = file;
    // From here a crash leaves an unconfirmed marker, which a sweep removes
    // without touching the name.
    let mut written = false;
    let mut confirm = || -> io::Result<()> {
        match rustix::fs::statat(store_lock.file(), &c, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("{} is in the store already", store.join(name).display()),
                ));
            }
            Err(rustix::io::Errno::NOENT) => {}
            Err(error) => return Err(errno(error)),
        }
        written = true;
        lock.write_all_at(CONFIRMED, 0)?;
        lock.sync_all()?;
        claims.sync_all()
    };
    if let Err(error) = confirm() {
        // The marker may be confirmed already. Retire it so that no crash
        // can bring it back confirmed over something published later.
        let _ = retire(&lock, &claims, &c, written);
        let _ = lock.unlock();
        return Err(error);
    }
    Ok(Claim {
        store: store.to_owned(),
        store_id,
        name: name.to_owned(),
        claims,
        marker: Some(lock),
        unsealed: false,
        published: false,
    })
}

/// Finish every stale claim in the store `store_dir`, whose exclusive lock
/// the caller holds. Returns each stale claim it could not finish, which
/// stays, with the reason.
fn sweep_locked(store_dir: &File, claims: &File) -> io::Result<Vec<(Vec<u8>, io::Error)>> {
    let mut stuck = Vec::new();
    for name in names(claims)? {
        let valid = std::str::from_utf8(&name).is_ok_and(|name| {
            crate::metadata::path_hash(&format!("{}{name}", crate::metadata::PREFIX)).is_some()
        });
        if !valid {
            continue;
        }
        let c = c_name(&name)?;
        let finish = || -> io::Result<()> {
            let file = match open_marker(claims, &c, true) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error),
            };
            let lock = match StoreLock::try_exclusive(file) {
                Ok(lock) => lock,
                // A live claim.
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) => return Err(error),
            };
            // Finish only the marker at this name, never one it replaced.
            if !same_at(claims, &c, lock.file())? {
                return Ok(());
            }
            let confirmed = is_confirmed(lock.file())?;
            if confirmed {
                remove_tree_at(store_dir, &c)?;
                store_dir.sync_all()?;
            }
            retire(lock.file(), claims, &c, confirmed)
        };
        if let Err(error) = finish() {
            stuck.push((name, error));
        }
    }
    Ok(stuck)
}

/// Refuse a descriptor for anything but the entry `stat` describes.
fn same(opened: &impl AsFd, stat: &rustix::fs::Stat) -> io::Result<()> {
    let now = rustix::fs::fstat(opened).map_err(errno)?;
    if (now.st_dev, now.st_ino) != (stat.st_dev, stat.st_ino) {
        return Err(invalid("a claimed tree changed while it was handled"));
    }
    Ok(())
}

/// Set the mode of the directory or file at `name` in `dir`, which `stat`
/// found there, even one a build sealed with mode `0000`. A link is never
/// followed, and a different entry at the name by now is refused, so the
/// change never reaches outside the claimed tree.
fn set_mode(dir: &File, name: &CStr, stat: &rustix::fs::Stat, mode: Mode) -> io::Result<()> {
    // A file opens without blocking, whatever may be swapped in for it.
    let kind = if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
        OFlags::DIRECTORY
    } else {
        OFlags::NONBLOCK
    };
    match open_at(dir, name, OFlags::RDONLY | kind, Mode::empty()) {
        Ok(opened) => {
            same(&opened, stat)?;
            return rustix::fs::fchmod(&opened, mode).map_err(errno);
        }
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {}
        Err(error) => return Err(error),
    }
    // Sealed against reading, so it cannot be opened to change its mode.
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        // A path descriptor needs no access to the directory. fchmod
        // refuses one, but its /proc link names exactly that directory.
        let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC | (kind & OFlags::DIRECTORY);
        let entry = rustix::fs::openat(dir, name, flags, Mode::empty()).map_err(errno)?;
        same(&entry, stat)?;
        let link = format!("/proc/self/fd/{}", entry.as_raw_fd());
        rustix::fs::chmod(link.as_str(), mode).map_err(errno)
    }
    #[cfg(not(target_os = "linux"))]
    {
        // fchmodat with this flag changes a link itself, never its target,
        // so at most a link swapped in meanwhile changes mode.
        rustix::fs::chmodat(dir, name, mode, AtFlags::SYMLINK_NOFOLLOW).map_err(errno)?;
        let now = rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW).map_err(errno)?;
        if (now.st_dev, now.st_ino) != (stat.st_dev, stat.st_ino) {
            return Err(invalid("a claimed tree changed while it was handled"));
        }
        Ok(())
    }
}

/// The permission bits `stat` holds.
fn mode_of(stat: &rustix::fs::Stat) -> Mode {
    Mode::from_raw_mode(stat.st_mode)
        & (Mode::RWXU | Mode::RWXG | Mode::RWXO | Mode::SUID | Mode::SGID | Mode::SVTX)
}

/// Make the directory at `name`, which `stat` found there, this user's to
/// search, read and write, as a build may have sealed it, and open it.
fn open_unsealed(dir: &File, name: &CStr, stat: &rustix::fs::Stat) -> io::Result<File> {
    set_mode(dir, name, stat, Mode::RWXU)?;
    let opened = open_at(dir, name, OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty())?;
    same(&opened, stat)?;
    Ok(opened)
}

/// Remove whatever is at `name` in `dir`, making directories writable
/// first, as a build may have sealed them. Links are removed, never
/// followed, and every step is relative to a held directory. A subtree at
/// [MAX_DEPTH] is moved up to the top of the tree and removed in a later
/// pass, so a tree of any depth goes, while at most [MAX_DEPTH] descriptors
/// are open at once.
fn remove_tree_at(dir: &File, name: &CStr) -> io::Result<()> {
    fn remove(
        top: &File,
        dir: &File,
        name: &CStr,
        depth: usize,
        moved: &mut u64,
    ) -> io::Result<()> {
        let stat = match rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(rustix::io::Errno::NOENT) => return Ok(()),
            Err(error) => return Err(errno(error)),
        };
        if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
            return rustix::fs::unlinkat(dir, name, AtFlags::empty()).map_err(errno);
        }
        if depth >= MAX_DEPTH {
            // Nothing else writes in the tree: its claim is being finished
            // under the exclusive store lock. Moving a directory to another
            // parent rewrites its `..`, which needs write access to it.
            set_mode(dir, name, &stat, Mode::RWXU)?;
            loop {
                let to = c_name(format!(".mise-pkg-deep-{moved}").as_bytes())?;
                *moved += 1;
                match rustix::fs::statat(top, &to, AtFlags::SYMLINK_NOFOLLOW) {
                    Err(rustix::io::Errno::NOENT) => {
                        return rustix::fs::renameat(dir, name, top, &to).map_err(errno);
                    }
                    Ok(_) => continue,
                    Err(error) => return Err(errno(error)),
                }
            }
        }
        let sub = open_unsealed(dir, name, &stat)?;
        for entry in names(&sub)? {
            remove(top, &sub, &c_name(&entry)?, depth + 1, moved)?;
        }
        rustix::fs::unlinkat(dir, name, AtFlags::REMOVEDIR).map_err(errno)
    }
    let stat = match rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(rustix::io::Errno::NOENT) => return Ok(()),
        Err(error) => return Err(errno(error)),
    };
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        return rustix::fs::unlinkat(dir, name, AtFlags::empty()).map_err(errno);
    }
    let top = open_unsealed(dir, name, &stat)?;
    // Each pass empties the top but for the subtrees it moved there, each
    // MAX_DEPTH levels shallower than it was.
    let mut moved = 0;
    loop {
        let entries = names(&top)?;
        if entries.is_empty() {
            break;
        }
        for entry in entries {
            remove(&top, &top, &c_name(&entry)?, 1, &mut moved)?;
        }
    }
    rustix::fs::unlinkat(dir, name, AtFlags::REMOVEDIR).map_err(errno)
}

#[cfg(test)]
thread_local! {
    /// Make [Claim::move_out] copy, as across file systems.
    pub(crate) static FORCE_COPY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Run just before a copy creates its temporary name, with the
    /// directory and the name, as another writer could.
    pub(crate) static BEFORE_COPY: std::cell::Cell<fn(&File, &CStr)> = const { std::cell::Cell::new(|_, _| {}) };
    /// Run between making a copy's top directory and opening it, likewise.
    pub(crate) static AFTER_MKDIR: std::cell::Cell<fn(&File, &CStr)> = const { std::cell::Cell::new(|_, _| {}) };
    /// Fail opening a copy's new top directory as a umask clearing owner
    /// read would, even for root, likewise.
    pub(crate) static FAIL_TOP_OPEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Fail a copy right after it is published, likewise.
    pub(crate) static FAIL_AFTER_PUBLISH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Run between a copy and its rename into place, likewise.
    pub(crate) static BEFORE_RENAME: std::cell::Cell<fn(&File, &CStr)> = const { std::cell::Cell::new(|_, _| {}) };
    /// Make [reseal] fail, as on a file system gone read-only.
    pub(crate) static FAIL_RESEAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A directory below a copy's top, by its names from the top, each with the
/// stat of the directory first found there.
type Below = Vec<(CString, rustix::fs::Stat)>;

/// Open the directory `path` below `top`, one no-follow step at a time,
/// checking each step is the directory first found there.
fn walk(top: &File, path: &Below) -> io::Result<File> {
    let mut dir: Option<File> = None;
    for (name, stat) in path {
        let next = open_at(
            dir.as_ref().unwrap_or(top),
            name,
            OFlags::RDONLY | OFlags::DIRECTORY,
            Mode::empty(),
        )?;
        same(&next, stat)?;
        dir = Some(next);
    }
    match dir {
        Some(dir) => Ok(dir),
        None => top.try_clone(),
    }
}

/// An entry a copy opened up in its source, to seal again if the copy is
/// abandoned: the directory it is in below the source's top, or None for
/// the top itself, its name, and its stat from before.
struct Loosened {
    below: Option<Below>,
    name: CString,
    stat: rustix::fs::Stat,
}

/// Copy the tree at `name` in `from` to a new `to_name` in `to`, with the
/// same modes. Directories and files a build sealed are opened up in the
/// source as needed, each noted in `loosened` so that [reseal] can seal
/// them again. `to_name` is made before anything in the source changes,
/// and `made` gets its stat once it is known to be the entry made here:
/// only that one is ever to be removed or published. Links are copied,
/// never followed. A directory is reached again from the top for each one
/// copied rather than held open, so a tree of any depth is copied with a
/// few descriptors open at once.
fn copy_tree_at(
    from: &File,
    name: &CStr,
    to: &File,
    to_name: &CStr,
    loosened: &mut Vec<Loosened>,
    made: &mut Option<rustix::fs::Stat>,
) -> io::Result<()> {
    *made = None;
    let stat = rustix::fs::statat(from, name, AtFlags::SYMLINK_NOFOLLOW).map_err(errno)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        let notes = Notes {
            below: None,
            loosened,
            made,
        };
        return copy_entry(from, name, &stat, to, to_name, notes, &mut Vec::new());
    }
    rustix::fs::mkdirat(to, to_name, Mode::RWXU).map_err(errno)?;
    let first = rustix::fs::statat(to, to_name, AtFlags::SYMLINK_NOFOLLOW).ok();
    #[cfg(test)]
    AFTER_MKDIR.get()(to, to_name);
    // No call makes a directory and opens it at once, so what is opened
    // must be one only this user could have made: this user's, closed to
    // everyone else, and empty.
    #[cfg(test)]
    let fail_open = FAIL_TOP_OPEN.get();
    #[cfg(not(test))]
    let fail_open = false;
    let opened = if fail_open {
        Err(io::ErrorKind::PermissionDenied.into())
    } else {
        open_at(
            to,
            to_name,
            OFlags::RDONLY | OFlags::DIRECTORY,
            Mode::empty(),
        )
    };
    let opened = opened.and_then(|target| {
        let top = rustix::fs::fstat(&target).map_err(errno)?;
        if top.st_uid != rustix::process::geteuid().as_raw()
            || mode_of(&top).intersects(Mode::RWXG | Mode::RWXO)
            || !names(&target)?.is_empty()
        {
            return Err(invalid("something replaced the copy's new directory"));
        }
        private(&target, &top)?;
        Ok((target, top))
    });
    let (target, top) = match opened {
        Ok(opened) => opened,
        Err(error) => {
            // A umask that clears owner read keeps even the directory made
            // here from being opened. Removing only an empty directory, and
            // only this user's, never costs anyone anything.
            if let Some(first) = first
                && first.st_uid == rustix::process::geteuid().as_raw()
                && same_entry(to, to_name, &first)
            {
                let _ = rustix::fs::unlinkat(to, to_name, AtFlags::REMOVEDIR);
            }
            return Err(error);
        }
    };
    *made = Some(top);
    loosened.push(Loosened {
        below: None,
        name: name.to_owned(),
        stat,
    });
    let source = open_unsealed(from, name, &stat)?;
    // Each directory still to copy, below the source and the target.
    let mut pending: Vec<(Below, Below)> = vec![(Vec::new(), Vec::new())];
    let mut modes: Vec<(Below, Mode)> = Vec::new();
    while let Some((path, made)) = pending.pop() {
        let from = walk(&source, &path)?;
        let to = walk(&target, &made)?;
        let mut dirs = Vec::new();
        for entry in names(&from)? {
            let entry = c_name(&entry)?;
            let stat =
                rustix::fs::statat(&from, &entry, AtFlags::SYMLINK_NOFOLLOW).map_err(errno)?;
            let notes = Notes {
                below: Some(&path),
                loosened: &mut *loosened,
                made: &mut None,
            };
            copy_entry(&from, &entry, &stat, &to, &entry, notes, &mut dirs)?;
        }
        to.sync_all()?;
        for (entry, stat, made_stat) in dirs {
            let mut sub = path.clone();
            sub.push((entry.clone(), stat));
            let mut sub_made = made.clone();
            sub_made.push((entry, made_stat));
            modes.push((sub_made.clone(), mode_of(&stat)));
            pending.push((sub, sub_made));
        }
    }
    // Deepest first, so each parent can still be searched.
    modes.sort_by_key(|(path, _)| std::cmp::Reverse(path.len()));
    for (path, mode) in modes {
        // Synced again: the sync of its entries came before the mode.
        let dir = walk(&target, &path)?;
        rustix::fs::fchmod(&dir, mode).map_err(errno)?;
        dir.sync_all()?;
    }
    rustix::fs::fchmod(&target, mode_of(&stat)).map_err(errno)?;
    target.sync_all()
}

/// Whether `name` could be the ASCII `tmp` on a file system that ignores
/// case: ASCII case, and the two other letters that fold to ASCII ones, the
/// Kelvin sign and the long s.
fn aliases(tmp: &str, name: &OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    let mut folded = name.chars().map(|c| match c {
        '\u{212A}' => 'k',
        '\u{017F}' => 's',
        c => c.to_ascii_lowercase(),
    });
    tmp.chars().all(|c| folded.next() == Some(c)) && folded.next().is_none()
}

/// Refuse the top of a copy, `made` and open as `file`, if it has an access
/// control list. On macOS a new entry inherits one from the destination's
/// directory, and an entry in it can let another user change the copy
/// before it is published, whatever its mode. Everything below a top with
/// no list inherits none. On Linux a default ACL's mask follows the mode
/// a new entry is made with, so it grants no one else anything here.
fn private(file: &File, made: &rustix::fs::Stat) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        // ACLs are read by path, so the path must still name this entry
        // once read. Only someone who can rename entries along the path
        // could swap it away and back while it is read, and they could
        // replace the published output anyway: see [Claim::move_out].
        let path = rustix::fs::getpath(file).map_err(errno)?;
        let path = Path::new(OsStr::from_bytes(path.to_bytes()));
        let acl = exacl::getfacl(path, exacl::AclOption::SYMLINK_ACL);
        let now = rustix::fs::lstat(path).map_err(errno)?;
        if (now.st_dev, now.st_ino) != (made.st_dev, made.st_ino) {
            return Err(invalid(
                "something replaced the copy while its ACL was read",
            ));
        }
        let unsupported = |error: &io::Error| {
            error.kind() == io::ErrorKind::Unsupported
                || error.raw_os_error() == Some(rustix::io::Errno::NOTSUP.raw_os_error())
        };
        match acl {
            Ok(acl) if acl.is_empty() => Ok(()),
            Ok(_) => Err(invalid(
                "the destination's directory gives new entries an access control list, \
                 which could let others change the copy before it is moved into place: \
                 move the output to a directory without an inheritable ACL",
            )),
            Err(error) if unsupported(&error) => Ok(()),
            Err(error) => Err(error),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (file, made);
        Ok(())
    }
}

/// Whether `name` in `dir` is the entry whose stat was `made`.
fn same_entry(dir: &File, name: &CStr, made: &rustix::fs::Stat) -> bool {
    rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)
        .is_ok_and(|now| (now.st_dev, now.st_ino) == (made.st_dev, made.st_ino))
}

/// Rename the copy `made` from `from` to `to` in `parent`, never over
/// anything. Linux and macOS 26 rename a sealed directory within one parent.
/// macOS 15 needs write access to it there too.
fn rename_copy(parent: &File, from: &CStr, to: &CStr, made: &rustix::fs::Stat) -> io::Result<()> {
    let renamed = rustix::fs::renameat_with(parent, from, parent, to, RenameFlags::NOREPLACE);
    if cfg!(target_os = "macos") && renamed == Err(rustix::io::Errno::ACCESS) {
        return rename_opened(parent, from, to, made);
    }
    renamed.map_err(errno)
}

/// Open up the sealed copy `made` for its rename, and seal it again where
/// it ends up. Nothing but that copy ever changes mode.
fn rename_opened(parent: &File, from: &CStr, to: &CStr, made: &rustix::fs::Stat) -> io::Result<()> {
    let stat = rustix::fs::statat(parent, from, AtFlags::SYMLINK_NOFOLLOW).map_err(errno)?;
    let mode = mode_of(&stat);
    if (stat.st_dev, stat.st_ino) != (made.st_dev, made.st_ino)
        || FileType::from_raw_mode(stat.st_mode) != FileType::Directory
        || mode.contains(Mode::WUSR)
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    // Not even readable, maybe, so its mode changes before it is opened.
    set_mode(parent, from, &stat, mode | Mode::RWXU)?;
    // Held open from before the rename, so that sealing it again never
    // depends on finding or opening it at its new name.
    let flags = OFlags::RDONLY | OFlags::DIRECTORY;
    let opened = open_at(parent, from, flags, Mode::empty())
        .and_then(|copy| same(&copy, &stat).map(|_| copy));
    let copy = match opened {
        Ok(copy) => copy,
        Err(error) => {
            if same_entry(parent, from, made) {
                let _ = set_mode(parent, from, &stat, mode);
            }
            return Err(error);
        }
    };
    let rename = |from, to| {
        rustix::fs::renameat_with(parent, from, parent, to, RenameFlags::NOREPLACE).map_err(errno)
    };
    let renamed = rename(from, to);
    let sealed = rustix::fs::fchmod(&copy, mode).map_err(errno);
    if renamed.is_ok()
        && let Err(error) = &sealed
    {
        // A writable copy is no output: take it back.
        rename(to, from).map_err(|back| {
            io::Error::new(
                error.kind(),
                format!("it could not be made read-only ({error}) or taken back ({back})"),
            )
        })?;
    }
    renamed.and(sealed)
}

/// Give each entry in `loosened`, which [copy_tree_at] opened up in the
/// tree at `name` in `from`, its mode from before again, innermost first,
/// so that a later copy sees the modes the build left. Returns the first
/// error, after trying every entry.
fn reseal(from: &File, name: &CStr, loosened: &[Loosened]) -> io::Result<()> {
    #[cfg(test)]
    if FAIL_RESEAL.get() {
        return Err(io::Error::other("forced to fail"));
    }
    let top = loosened.first().filter(|entry| entry.below.is_none());
    let mut result = Ok(());
    for entry in loosened.iter().rev() {
        let resealed = match &entry.below {
            None => set_mode(from, &entry.name, &entry.stat, mode_of(&entry.stat)),
            Some(below) => (|| {
                let top = top.ok_or_else(|| invalid("a copy noted no top to reseal"))?;
                let root = open_at(
                    from,
                    name,
                    OFlags::RDONLY | OFlags::DIRECTORY,
                    Mode::empty(),
                )?;
                same(&root, &top.stat)?;
                let dir = walk(&root, below)?;
                set_mode(&dir, &entry.name, &entry.stat, mode_of(&entry.stat))
            })(),
        };
        if result.is_ok() {
            result = resealed;
        }
    }
    result
}

/// Where a copy notes what it opens up: `below` is where the directory
/// being copied is below the source's top, or None for the directory the
/// top is in.
struct Notes<'a> {
    below: Option<&'a Below>,
    loosened: &'a mut Vec<Loosened>,
    /// The stat of the entry made at `to_name`, once it is made, so that
    /// only one made here is ever removed or published.
    made: &'a mut Option<rustix::fs::Stat>,
}

/// Copy the file or link at `name` in `from`, which `stat` found there, to
/// a new `to_name` in `to`, noting in `notes` what it opens up and what
/// it makes. A directory
/// is only made, empty and this user's, and added to `dirs` with its stat
/// and the new one's, to be filled later. Anything else fails with
/// InvalidData.
fn copy_entry(
    from: &File,
    name: &CStr,
    stat: &rustix::fs::Stat,
    to: &File,
    to_name: &CStr,
    notes: Notes<'_>,
    dirs: &mut Vec<(CString, rustix::fs::Stat, rustix::fs::Stat)>,
) -> io::Result<()> {
    let Notes {
        below,
        loosened,
        made,
    } = notes;
    let mut note = || {
        loosened.push(Loosened {
            below: below.cloned(),
            name: name.to_owned(),
            stat: *stat,
        })
    };
    match FileType::from_raw_mode(stat.st_mode) {
        FileType::Directory => {
            // Searched and read when it is copied.
            note();
            set_mode(from, name, stat, mode_of(stat) | Mode::RWXU)?;
            // Only ever below a top only this user can write to.
            rustix::fs::mkdirat(to, to_name, Mode::RWXU).map_err(errno)?;
            let new = rustix::fs::statat(to, to_name, AtFlags::SYMLINK_NOFOLLOW).map_err(errno)?;
            *made = Some(new);
            dirs.push((name.to_owned(), *stat, new));
            Ok(())
        }
        FileType::RegularFile => {
            let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL;
            let mut target = open_at(to, to_name, flags, Mode::RUSR | Mode::WUSR)?;
            let new = rustix::fs::fstat(&target).map_err(errno)?;
            *made = Some(new);
            // Only the top of a copy can inherit from a directory not made
            // here.
            if below.is_none() {
                private(&target, &new)?;
            }
            let flags = OFlags::RDONLY | OFlags::NONBLOCK;
            let mut source = match open_at(from, name, flags, Mode::empty()) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                    note();
                    set_mode(from, name, stat, mode_of(stat) | Mode::RUSR)?;
                    let file = open_at(from, name, flags, Mode::empty())?;
                    // Sealed again at once, the descriptor reading on: a
                    // hard link to it found later sees the mode the build
                    // left, not this one.
                    set_mode(from, name, stat, mode_of(stat))?;
                    file
                }
                Err(error) => return Err(error),
            };
            same(&source, stat)?;
            io::copy(&mut source, &mut target)?;
            rustix::fs::fchmod(&target, mode_of(stat)).map_err(errno)?;
            target.sync_all()
        }
        FileType::Symlink => {
            let link = rustix::fs::readlinkat(from, name, Vec::new()).map_err(errno)?;
            rustix::fs::symlinkat(&link, to, to_name).map_err(errno)?;
            // A link made and found by name, so only this user's counts.
            let new = rustix::fs::statat(to, to_name, AtFlags::SYMLINK_NOFOLLOW).map_err(errno)?;
            if new.st_uid != rustix::process::geteuid().as_raw() {
                return Err(invalid("something replaced the copy's new link"));
            }
            *made = Some(new);
            Ok(())
        }
        _ => Err(invalid(
            "a claimed tree holds something other than a directory, file or link",
        )),
    }
}

impl Claim {
    /// The claimed path, `<store>/<name>`.
    pub fn path(&self) -> PathBuf {
        self.store.join(&self.name)
    }

    /// Release the claim: remove anything left at its path, then the
    /// marker. This waits for installations into the store to finish, so
    /// never call it while this process holds a lock on the same store.
    /// Move a finished output out of the store before releasing it, and
    /// make sure nothing still writes at its path. On an error the claim
    /// stays, refusing its name, until a later claim's sweep finishes it.
    pub fn release(mut self) -> io::Result<()> {
        self.finish(true)
    }

    /// Let go of the claim without finishing it: close this process's
    /// descriptor of the marker without unlocking it, and leave the marker
    /// and whatever is at the path. Use it when a builder that holds a
    /// duplicate of [Claim::as_fd] may still be running and cannot be
    /// stopped. The claim stays live until the last duplicate closes, and
    /// then the next claim's sweep removes the path and the marker. With
    /// no duplicate open, the claim is stale at once.
    pub fn abandon(mut self) {
        drop(self.marker.take());
    }

    /// Move whatever is at the claimed path to `to`, then finish the claim,
    /// as a build does with its output. Under the exclusive store lock it
    /// first checks that the claim still covers the path: the store, its
    /// claims directory and this claim's marker are the ones it was taken
    /// in. Otherwise something else may be at the path, so nothing is
    /// moved and this fails with InvalidData.
    ///
    /// `to` must not exist. Across file systems the output is copied to a
    /// new name beside `to` under the same lock and checks, renamed into
    /// place, and then removed from the store. Sealed directories and files
    /// are opened up in the source as they are copied, and the copy keeps
    /// their modes. On any failure before the move the claim is kept, and
    /// so are the output's modes. After success the claim is finished, and
    /// dropping it does nothing. Make sure nothing still writes at the path
    /// first. This waits for installations into the store to finish, so
    /// never call it while this process holds a lock on the same store.
    ///
    /// Use a `to` whose every directory only you can change: whoever can
    /// rename entries along that path can replace the output once it is
    /// moved, and nothing here can stop them. A copy is made of new entries
    /// in `to`'s directory. On macOS a directory that gives new entries an
    /// ACL is refused, since one could let others change the copy, even
    /// with no say over the path. Only the copy
    /// made here is published: if another entry takes its temporary name,
    /// this fails and the output stays. An error that says the output is at
    /// `to` came after the rename: `to` holds it, but may not be durable
    /// yet. Once a copy is published, or if a failed copy cannot seal the
    /// output again, later moves fail with InvalidData.
    pub fn move_out(&mut self, to: &Path) -> io::Result<()> {
        if self.published {
            return Err(invalid(
                "the output was copied out already, so it is never moved again: \
                 release the claim",
            ));
        }
        if self.unsealed {
            return Err(invalid(
                "a failed copy could not seal this output again, so its modes may not \
                 be the ones the build left: release the claim and build again",
            ));
        }
        let marker = self
            .marker
            .as_ref()
            .ok_or_else(|| invalid("the claim was finished already"))?;
        let store_lock = exclusive(&self.store, || Ok(()), true)?;
        let c = c_name(self.name.as_bytes())?;
        if !self.covers(store_lock.file(), &c, marker)? {
            return Err(invalid(
                "the claim no longer covers its path, so nothing was moved",
            ));
        }
        let (Some(parent), Some(name)) = (to.parent(), to.file_name()) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("cannot move a claimed output to {}", to.display()),
            ));
        };
        let parent = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let parent_dir = File::from(rustix::fs::open(parent, flags, Mode::empty()).map_err(errno)?);
        // Anywhere in the store, by any spelling, the output could take a
        // name another claim reserves, or be taken for a store object.
        let store_id = identity(store_lock.file())?;
        for ancestor in fs::canonicalize(parent)?.ancestors() {
            let meta = fs::metadata(ancestor)?;
            if (meta.dev(), meta.ino()) == store_id {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "cannot move a claimed output to {}, inside the store",
                        to.display()
                    ),
                ));
            }
        }
        let parent = parent_dir;
        let stat =
            rustix::fs::statat(store_lock.file(), &c, AtFlags::SYMLINK_NOFOLLOW).map_err(errno)?;
        // Moving a directory to another parent rewrites its `..`, which
        // needs write access to it. A sealed one is opened up for the move
        // and sealed again where it lands.
        let sealed = FileType::from_raw_mode(stat.st_mode) == FileType::Directory
            && !mode_of(&stat).contains(Mode::WUSR);
        if sealed {
            set_mode(store_lock.file(), &c, &stat, mode_of(&stat) | Mode::RWXU)?;
        }
        let moved =
            rustix::fs::renameat_with(store_lock.file(), &c, &parent, name, RenameFlags::NOREPLACE);
        #[cfg(test)]
        let moved = match moved {
            Ok(()) if FORCE_COPY.get() => {
                rustix::fs::renameat_with(
                    &parent,
                    name,
                    store_lock.file(),
                    &c,
                    RenameFlags::NOREPLACE,
                )
                .map_err(errno)?;
                Err(rustix::io::Errno::XDEV)
            }
            moved => moved,
        };
        if sealed {
            let _ = match moved {
                Ok(()) => set_mode(&parent, &c_name(name.as_bytes())?, &stat, mode_of(&stat)),
                Err(_) => set_mode(store_lock.file(), &c, &stat, mode_of(&stat)),
            };
        }
        if moved == Err(rustix::io::Errno::XDEV) {
            // Across file systems: copied, still under the exclusive store
            // lock and after the checks above, then removed here.
            return self.copy_out(&store_lock, &c, &parent, name, to);
        }
        moved.map_err(|error| {
            io::Error::new(
                io::Error::from(error).kind(),
                format!(
                    "cannot move {} to {}: {error}",
                    self.path().display(),
                    to.display()
                ),
            )
        })?;
        parent.sync_all()?;
        store_lock.file().sync_all()?;
        // Unlocked once retired, or on an error, which leaves the confirmed
        // marker for a sweep, over a name that is empty now.
        let marker = StoreLock::held(self.marker.take().expect("checked above"));
        retire(marker.file(), &self.claims, &c, true)
    }

    /// Finish [Claim::move_out] across file systems, under the exclusive
    /// store lock `store_lock` it took: copy the output to a new name
    /// beside `to` in `parent`, rename that into place, never over
    /// anything, then remove the output and retire the marker. On a failure
    /// before the rename the copy is removed and the claim kept. A crash
    /// during the copy can leave it beside `to`.
    fn copy_out(
        &mut self,
        store_lock: &StoreLock,
        c: &CStr,
        parent: &File,
        name: &OsStr,
        to: &Path,
    ) -> io::Result<()> {
        let path = self.path();
        let context = |error: io::Error| {
            io::Error::new(
                error.kind(),
                format!(
                    "cannot copy {} to {}: {error}",
                    path.display(),
                    to.display()
                ),
            )
        };
        match rustix::fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => return Err(context(io::ErrorKind::AlreadyExists.into())),
            Err(rustix::io::Errno::NOENT) => {}
            Err(error) => return Err(context(errno(error))),
        }
        let mut copy = None;
        // What the copy opens up in the output is sealed again if the
        // output stays, so a later copy sees the modes the build left.
        let mut loosened = Vec::new();
        for n in 0..1000 {
            let tmp = format!(".mise-pkg-copy-{}-{n}", std::process::id());
            // Never the destination itself, nor a name a case-insensitive
            // file system takes for it.
            if aliases(&tmp, name) {
                continue;
            }
            let tmp = c_name(tmp.as_bytes())?;
            match rustix::fs::statat(parent, &tmp, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) => continue,
                Err(rustix::io::Errno::NOENT) => {}
                Err(error) => return Err(context(errno(error))),
            }
            #[cfg(test)]
            BEFORE_COPY.get()(parent, &tmp);
            let mut made = None;
            let copied = copy_tree_at(store_lock.file(), c, parent, &tmp, &mut loosened, &mut made);
            match (copied, made) {
                (Ok(()), Some(made)) => {
                    copy = Some((tmp, made));
                    break;
                }
                // Another writer made the name first: it is theirs, and
                // nothing in the output changed yet.
                (Err(error), None) if error.kind() == io::ErrorKind::AlreadyExists => {}
                (copied, made) => {
                    if let Some(made) = made
                        && same_entry(parent, &tmp, &made)
                    {
                        let _ = remove_tree_at(parent, &tmp);
                    }
                    self.reseal(store_lock, c, &loosened);
                    let error = copied
                        .err()
                        .unwrap_or_else(|| invalid("a copy made nothing"));
                    return Err(context(error));
                }
            }
        }
        let (copy, made) = copy.ok_or_else(|| context(io::ErrorKind::AlreadyExists.into()))?;
        // The temporary name is in a directory the store does not lock:
        // only the entry made here is ever removed or published.
        let replaced = || {
            context(invalid(
                "something replaced the copy before it was renamed into place, so the \
                 output stays in the store",
            ))
        };
        if !same_entry(parent, &copy, &made) {
            self.reseal(store_lock, c, &loosened);
            return Err(replaced());
        }
        #[cfg(test)]
        BEFORE_RENAME.get()(parent, &copy);
        let to_c = c_name(name.as_bytes())?;
        if let Err(error) = rename_copy(parent, &copy, &to_c, &made) {
            if same_entry(parent, &copy, &made) {
                let _ = remove_tree_at(parent, &copy);
            } else if same_entry(parent, &to_c, &made) {
                // It got there but could not be taken back, so the output
                // is out all the same, and nothing may move it again.
                self.published = true;
                let _ = parent.sync_all();
                return Err(io::Error::new(
                    error.kind(),
                    format!("the output is at {}, but {error}", to.display()),
                ));
            }
            self.reseal(store_lock, c, &loosened);
            return Err(context(error));
        }
        if !same_entry(parent, &to_c, &made) {
            // Replaced after the check: what was renamed is not the copy,
            // so it goes back out of the destination.
            let _ = rustix::fs::renameat_with(parent, &to_c, parent, &copy, RenameFlags::NOREPLACE);
            self.reseal(store_lock, c, &loosened);
            return Err(replaced());
        }
        // The output is out. The store's copy keeps the modes the copy
        // opened up, so nothing may move it again.
        self.published = true;
        #[cfg(test)]
        if FAIL_AFTER_PUBLISH.get() {
            return Err(io::Error::other("injected failure after publication"));
        }
        parent.sync_all().map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("the output is at {}, but {error}", to.display()),
            )
        })?;
        // From here the output is out. A failure leaves the claim, and a
        // later sweep removes what is left at the path.
        remove_tree_at(store_lock.file(), c)?;
        store_lock.file().sync_all()?;
        let marker = StoreLock::held(self.marker.take().expect("checked by move_out"));
        retire(marker.file(), &self.claims, c, true)
    }

    /// Seal again what a failed copy opened up in the output, or, if that
    /// fails, never move it.
    fn reseal(&mut self, store_lock: &StoreLock, c: &CStr, loosened: &[Loosened]) {
        if reseal(store_lock.file(), c, loosened).is_err() {
            self.unsealed = true;
        }
    }

    /// Whether the claim still covers its name, under the store lock
    /// `store`: the locked store is the one the claim was taken in, the
    /// claims directory's path still names the directory it was taken in,
    /// and this claim's marker is still the one in place. All hold unless
    /// the store or its state was torn down and set up again.
    fn covers(&self, store: &File, c: &CStr, marker: &File) -> io::Result<bool> {
        if identity(store)? != self.store_id {
            return Ok(false);
        }
        // Publications look for claims at the claims directory's path.
        let current = match claims_directory(&self.store)? {
            Some(claims) => match claims.symlink_metadata() {
                Ok(meta) => (meta.dev(), meta.ino()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(error) => return Err(error),
            },
            None => return Ok(false),
        };
        if identity(&self.claims)? != current {
            return Ok(false);
        }
        match same_at(&self.claims, c, marker) {
            Ok(same) => Ok(same),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn finish(&mut self, wait: bool) -> io::Result<()> {
        // Dropping the marker's lock unlocks it on every path below, for
        // every duplicate of its descriptor too.
        let Some(marker) = self.marker.take() else {
            return Ok(());
        };
        let marker = StoreLock::held(marker);
        let store_lock = exclusive(&self.store, || Ok(()), wait)?;
        let c = c_name(self.name.as_bytes())?;
        // Touch nothing unless the claim still covers its name.
        if !self.covers(store_lock.file(), &c, marker.file())? {
            return Ok(());
        }
        remove_tree_at(store_lock.file(), &c)?;
        store_lock.file().sync_all()?;
        // The store lock is held until the marker's removal is durable.
        retire(marker.file(), &self.claims, &c, true)
    }

    #[cfg(test)]
    pub(crate) fn marker(&self) -> &File {
        self.marker.as_ref().unwrap()
    }
}

/// The marker's descriptor, whose lock is the claim. Every duplicate of it,
/// such as one a builder inherits, shares one open file description and so
/// one lock: releasing or dropping the [Claim] unlocks them all. A
/// duplicate keeps the claim live only once this process lets go without
/// unlocking: it exits without dropping the claim, or calls
/// [Claim::abandon].
impl AsFd for Claim {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.marker
            .as_ref()
            .expect("a claim holds its marker until released")
            .as_fd()
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        let _ = self.finish(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn stat_at(dir: &File, name: &CStr) -> rustix::fs::Stat {
        rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW).unwrap()
    }

    #[test]
    fn a_mode_change_never_follows_a_link_swapped_in() {
        let temp = tempfile::tempdir().unwrap();
        let dir = File::open(temp.path()).unwrap();
        let outside = temp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o750)).unwrap();
        for sealed in [false, true] {
            fs::create_dir(temp.path().join("a")).unwrap();
            if sealed {
                fs::set_permissions(temp.path().join("a"), fs::Permissions::from_mode(0o000))
                    .unwrap();
            }
            let stat = stat_at(&dir, c"a");
            fs::remove_dir(temp.path().join("a")).unwrap();
            std::os::unix::fs::symlink(&outside, temp.path().join("a")).unwrap();
            assert!(set_mode(&dir, c"a", &stat, Mode::RWXU).is_err(), "{sealed}");
            let mode = fs::metadata(&outside).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o750, "{sealed}");
            fs::remove_file(temp.path().join("a")).unwrap();
        }
    }

    #[test]
    fn a_mode_change_opens_a_directory_sealed_against_everything() {
        let temp = tempfile::tempdir().unwrap();
        let dir = File::open(temp.path()).unwrap();
        fs::create_dir(temp.path().join("a")).unwrap();
        fs::set_permissions(temp.path().join("a"), fs::Permissions::from_mode(0o000)).unwrap();
        let stat = stat_at(&dir, c"a");
        set_mode(&dir, c"a", &stat, Mode::RWXU).unwrap();
        let mode = fs::metadata(temp.path().join("a"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    // The macOS 15 fallback by itself, on any platform.
    #[test]
    fn only_a_sealed_copy_is_opened_up_for_its_rename() {
        let temp = tempfile::tempdir().unwrap();
        let parent = File::open(temp.path()).unwrap();
        let mode = |name: &str| {
            let meta = temp.path().join(name).symlink_metadata().unwrap();
            meta.permissions().mode() & 0o7777
        };
        for (name, sealed) in [("copy", 0o555), ("other", 0o555), ("open", 0o755)] {
            fs::create_dir(temp.path().join(name)).unwrap();
            fs::set_permissions(temp.path().join(name), fs::Permissions::from_mode(sealed))
                .unwrap();
        }
        let [copy, other, open, out] = [c"copy", c"other", c"open", c"out"];
        let made = stat_at(&parent, copy);
        for (from, made) in [(other, made), (open, stat_at(&parent, open))] {
            let error = rename_opened(&parent, from, out, &made).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        }
        let error = rename_opened(&parent, copy, other, &made).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            (mode("copy"), mode("other"), mode("open")),
            (0o555, 0o555, 0o755)
        );
        rename_opened(&parent, copy, out, &made).unwrap();
        assert_eq!(mode("out"), 0o555);
        assert!(!same_entry(&parent, copy, &made));
        // A build can leave a root that not even its owner can read.
        for sealed in [0o000, 0o111] {
            let path = temp.path().join("out");
            fs::set_permissions(path, fs::Permissions::from_mode(sealed)).unwrap();
            rename_opened(&parent, out, copy, &made).unwrap();
            assert_eq!(mode("copy"), sealed);
            rename_opened(&parent, copy, out, &made).unwrap();
        }
    }
}
