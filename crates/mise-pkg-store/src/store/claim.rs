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
//!   was published at since. Releasing a claim and failing to confirm one
//!   retire their marker the same way.
//! - A confirmed stale marker whose name cannot be removed, such as a tree
//!   too deep to walk, stays: the name stays refused, and the error is
//!   reported to the claim that asks for that name. Claims on other names
//!   go ahead.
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
//! The holder must make sure nothing writes at the name once the holder's
//! own process is gone, since its lock goes with it and the next sweep then
//! removes the name. A builder in another process must die with the holder,
//! or hold the claim's lock itself: the marker's descriptor, from
//! [Claim::as_fd], can be duplicated into it, which keeps the claim live
//! until that process exits too.
//!
//! Every process that writes into the store must honor claims. An earlier
//! release of mise-pkg does not, and could publish over a claimed name, so
//! stop or upgrade every such writer before the first claim.
use super::{StoreLock, invalid, open_private, state_directory};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

const CLAIMS: &str = "claims-v1";
/// The content of a confirmed marker.
const CONFIRMED: &[u8] = b"mise-pkg claim v1\n";
/// A deeper tree than any build should write fails its removal instead.
const MAX_DEPTH: usize = 1024;

fn claims_directory(store: &Path) -> io::Result<PathBuf> {
    Ok(state_directory(store)?.join(CLAIMS))
}

/// Open the claims directory of `store`, creating it, and the state
/// directory where this user can, private to this user. For the system
/// store, setup creates the state directory, since only root can.
/// Each directory and its entry in its parent are synced, so a crash cannot
/// lose the claims written in them.
fn open_claims(store: &Path) -> io::Result<(PathBuf, File)> {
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
    let dir = open_private(&claims)?;
    Ok((claims, dir))
}

fn nofollow() -> i32 {
    rustix::fs::OFlags::NOFOLLOW.bits() as i32
}

fn open_marker(path: &Path, write: bool) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(write)
        .custom_flags(nofollow())
        .open(path)
}

/// Remove a marker so that a crash can only bring it back unconfirmed:
/// empty it and sync it first.
fn retire(marker: &File, path: &Path, claims: &File) -> io::Result<()> {
    marker.set_len(0)?;
    marker.sync_all()?;
    fs::remove_file(path)?;
    claims.sync_all()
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

/// Whether a claim covers `name`, in any ASCII case, in `store`. Call only
/// while holding the store directory's lock, shared or exclusive: then no
/// claim is being taken, so only a confirmed marker counts.
pub(crate) fn claimed(store: &Path, name: &str) -> io::Result<bool> {
    let claims = claims_directory(store)?;
    let entries = match fs::read_dir(&claims) {
        Ok(entries) => entries,
        // No claims directory, or a state path that is no directory at
        // all, as beside a private store that never had claims.
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        if !entry
            .file_name()
            .as_encoded_bytes()
            .eq_ignore_ascii_case(name.as_bytes())
        {
            continue;
        }
        match open_marker(&entry.path(), false) {
            Ok(file) if is_confirmed(&file)? => return Ok(true),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

/// Refuse to publish or reuse `name` in `store` while it is claimed. The
/// caller holds the store directory's lock.
/// Every name with a confirmed claim in `store`, in lower case, read once
/// for a pass over the whole store. The same locking rule as [claimed]
/// applies.
pub(crate) struct Claimed(std::collections::BTreeSet<String>);

impl Claimed {
    pub(crate) fn read(store: &Path) -> io::Result<Self> {
        let mut names = std::collections::BTreeSet::new();
        let claims = claims_directory(store)?;
        let entries = match fs::read_dir(&claims) {
            Ok(entries) => entries,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(Self(names));
            }
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            let Some(name) = entry.file_name().to_str().map(str::to_ascii_lowercase) else {
                continue;
            };
            match open_marker(&entry.path(), false) {
                Ok(file) if is_confirmed(&file)? => {
                    names.insert(name);
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(Self(names))
    }

    /// Fail with WouldBlock if a claim covers `name`, in any ASCII case.
    pub(crate) fn refuse(&self, store: &Path, name: &str) -> io::Result<()> {
        if self.0.contains(&name.to_ascii_lowercase()) {
            return Err(busy(store, name));
        }
        Ok(())
    }
}

pub(crate) fn refuse_claimed(store: &Path, name: &str) -> io::Result<()> {
    if claimed(store, name)? {
        return Err(busy(store, name));
    }
    Ok(())
}

fn same_file(file: &File, path: &Path) -> io::Result<bool> {
    let (held, now) = (file.metadata()?, path.symlink_metadata()?);
    Ok((held.dev(), held.ino()) == (now.dev(), now.ino()))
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
    if !same_file(&lock.0, store)? {
        return Err(invalid("the store was replaced while it was locked"));
    }
    Ok(lock)
}

/// A store name that a build writes in place. Dropping it releases it if
/// the store lock is free at once. Otherwise it only unlocks the marker,
/// which leaves the claim stale for the next sweep to finish.
pub struct Claim {
    store: PathBuf,
    name: String,
    marker: PathBuf,
    claims: PathBuf,
    // Unlocks explicitly when dropped, even if a spawned process holds a
    // duplicate of the descriptor.
    lock: Option<StoreLock>,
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
    let (claims, claims_dir) = open_claims(store)?;
    let _store_lock = exclusive(store, check, true)?;
    // A stale claim that could not be finished keeps only its own name.
    for (stale, error) in sweep_locked(store, &claims, &claims_dir)? {
        if stale.eq_ignore_ascii_case(name) {
            return Err(io::Error::new(
                error.kind(),
                format!(
                    "a crashed build's claim on {} cannot be finished: {error}",
                    store.join(&stale).display()
                ),
            ));
        }
    }
    // Every marker left is a live claim, perhaps on another spelling of
    // the same name.
    for entry in fs::read_dir(&claims)? {
        if entry?
            .file_name()
            .as_encoded_bytes()
            .eq_ignore_ascii_case(name.as_bytes())
        {
            return Err(busy(store, name));
        }
    }
    let marker = claims.join(name);
    let file = match OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(nofollow())
        .open(&marker)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            return Err(busy(store, name));
        }
        Err(error) => return Err(error),
    };
    // Nothing else opens a new marker while the store lock is held.
    let lock = StoreLock::try_exclusive(file)?;
    // From here a crash leaves an unconfirmed marker, which a sweep removes
    // without touching the name.
    let confirm = || -> io::Result<()> {
        match store.join(name).symlink_metadata() {
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("{} is in the store already", store.join(name).display()),
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        (&lock.0).write_all(CONFIRMED)?;
        lock.0.sync_all()?;
        claims_dir.sync_all()
    };
    if let Err(error) = confirm() {
        // The marker may be confirmed already. Retire it so that no crash
        // can bring it back confirmed over something published later.
        let _ = retire(&lock.0, &marker, &claims_dir);
        return Err(error);
    }
    Ok(Claim {
        store: store.to_owned(),
        name: name.to_owned(),
        marker,
        claims,
        lock: Some(lock),
    })
}

/// Finish every stale claim in `store`. The caller holds the exclusive
/// store lock. Returns each stale claim it could not finish, which stays.
fn sweep_locked(
    store: &Path,
    claims: &Path,
    claims_dir: &File,
) -> io::Result<Vec<(String, io::Error)>> {
    let mut stuck = Vec::new();
    for entry in fs::read_dir(claims)? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if crate::metadata::path_hash(&format!("{}{name}", crate::metadata::PREFIX)).is_none() {
            continue;
        }
        let marker = entry.path();
        let file = match open_marker(&marker, true) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let lock = match StoreLock::try_exclusive(file) {
            Ok(lock) => lock,
            // A live claim.
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
            Err(error) => return Err(error),
        };
        // Finish only the marker at this path, never one it replaced.
        if !same_file(&lock.0, &marker)? {
            continue;
        }
        if is_confirmed(&lock.0)? {
            let removed =
                remove_tree(&store.join(&name)).and_then(|()| File::open(store)?.sync_all());
            if let Err(error) = removed {
                stuck.push((name, error));
                continue;
            }
        }
        retire(&lock.0, &marker, claims_dir)?;
    }
    Ok(stuck)
}

/// Remove whatever is at `path`, making directories writable first, as a
/// build may have sealed them. Links are removed, never followed.
fn remove_tree(path: &Path) -> io::Result<()> {
    fn remove(path: &Path, depth: usize) -> io::Result<()> {
        if depth > MAX_DEPTH {
            return Err(invalid("claimed tree exceeds depth limit"));
        }
        let meta = match path.symlink_metadata() {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        if !meta.is_dir() {
            return fs::remove_file(path);
        }
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        for entry in fs::read_dir(path)? {
            remove(&entry?.path(), depth + 1)?;
        }
        fs::remove_dir(path)
    }
    remove(path, 0)
}

impl Claim {
    /// The claimed path, `<store>/<name>`.
    pub fn path(&self) -> PathBuf {
        self.store.join(&self.name)
    }

    /// A duplicate of the descriptor that holds the claim's lock, for a
    /// process that writes at the claimed path. The lock belongs to the
    /// open file, so while that process or anything it starts keeps the
    /// duplicate open, the claim stays live even if this process dies:
    /// a sweep leaves the path alone. Releasing the claim, or dropping it,
    /// still unlocks it. Like every descriptor here it is close-on-exec,
    /// so it reaches a child only if mapped there explicitly.
    pub fn lock_descriptor(&self) -> io::Result<std::os::fd::OwnedFd> {
        use std::os::fd::AsFd;
        let lock = self
            .lock
            .as_ref()
            .ok_or_else(|| invalid("the claim was released"))?;
        lock.0.as_fd().try_clone_to_owned()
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

    fn finish(&mut self, wait: bool) -> io::Result<()> {
        // Dropping the marker's lock unlocks it on every path below.
        let Some(_marker) = self.lock.take() else {
            return Ok(());
        };
        let _store_lock = exclusive(&self.store, || Ok(()), wait)?;
        // Touch nothing unless this claim's marker is still the one in
        // place, as it is unless the store was torn down and set up again.
        match same_file(&_marker.0, &self.marker) {
            Ok(true) => {}
            Ok(false) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        }
        remove_tree(&self.path())?;
        File::open(&self.store)?.sync_all()?;
        // The store lock is held until the marker's removal is durable.
        retire(&_marker.0, &self.marker, &open_private(&self.claims)?)
    }

    #[cfg(test)]
    pub(crate) fn marker(&self) -> &File {
        &self.lock.as_ref().unwrap().0
    }
}

/// The marker's descriptor, whose lock is the claim. A duplicate held by a
/// builder keeps the claim live until that builder exits too.
impl AsFd for Claim {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.lock
            .as_ref()
            .expect("a claim holds its marker until released")
            .0
            .as_fd()
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        let _ = self.finish(false);
    }
}
