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
//! - A confirmed stale marker: remove whatever is at the name, sync the
//!   store directory, then remove the marker. A crash in between leaves the
//!   confirmed marker, and the next sweep removes it.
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
//! Every process that writes into the store must honor claims. An earlier
//! release of mise-pkg does not, and could publish over a claimed name.
use super::{StoreLock, invalid, open_private};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// The private state of the store `<parent>/<name>` lives in
/// `<parent>/.mise-pkg-state-<name>`.
const STATE_PREFIX: &str = ".mise-pkg-state-";
const CLAIMS: &str = "claims-v1";
/// The content of a confirmed marker.
const CONFIRMED: &[u8] = b"mise-pkg claim v1\n";
/// A deeper tree than any build should write fails its removal instead.
const MAX_DEPTH: usize = 1024;

/// The private state directory of `store`, beside it.
pub(crate) fn state_directory(store: &Path) -> io::Result<PathBuf> {
    let (Some(parent), Some(name)) = (store.parent(), store.file_name()) else {
        return Err(invalid("expected a named store directory"));
    };
    let mut state = std::ffi::OsString::from(STATE_PREFIX);
    state.push(name);
    Ok(parent.join(state))
}

fn claims_directory(store: &Path) -> io::Result<PathBuf> {
    Ok(state_directory(store)?.join(CLAIMS))
}

/// Open the claims directory of `store`, creating it, and the state
/// directory where this user can, private to this user. For the system
/// store, setup creates the state directory, since only root can.
fn open_claims(store: &Path) -> io::Result<(PathBuf, File)> {
    let state = state_directory(store)?;
    let create = |path: &Path| match fs::DirBuilder::new().mode(0o700).create(path) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => Err(io::Error::new(
            error.kind(),
            format!("cannot create {}: {error}", path.display()),
        )),
        _ => Ok(()),
    };
    create(&state)?;
    open_private(&state)?;
    let claims = state.join(CLAIMS);
    create(&claims)?;
    let dir = open_private(&claims)?;
    Ok((claims, dir))
}

fn nofollow() -> i32 {
    rustix::fs::OFlags::NOFOLLOW.bits() as i32
}

fn open_marker(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(nofollow())
        .open(path)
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

/// Whether a claim covers `name` in `store`. Call only while holding the
/// store directory's lock, shared or exclusive: then no claim is being
/// taken, so only a confirmed marker counts.
pub(crate) fn claimed(store: &Path, name: &str) -> io::Result<bool> {
    let marker = claims_directory(store)?.join(name);
    match open_marker(&marker) {
        Ok(file) => is_confirmed(&file),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Refuse to publish or reuse `name` in `store` while it is claimed. The
/// caller holds the store directory's lock.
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
    sweep_locked(store, &claims)?;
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
        let _ = fs::remove_file(&marker);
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
/// store lock.
fn sweep_locked(store: &Path, claims: &Path) -> io::Result<()> {
    let mut removed = false;
    for entry in fs::read_dir(claims)? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if crate::metadata::path_hash(&format!("{}{name}", crate::metadata::PREFIX)).is_none() {
            continue;
        }
        let marker = entry.path();
        let file = match open_marker(&marker) {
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
            remove_tree(&store.join(&name))?;
            File::open(store)?.sync_all()?;
        }
        fs::remove_file(&marker)?;
        removed = true;
    }
    if removed {
        File::open(claims)?.sync_all()?;
    }
    Ok(())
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
    /// Move a finished output out of the store before releasing it.
    pub fn release(mut self) -> io::Result<()> {
        self.finish(true)
    }

    fn finish(&mut self, wait: bool) -> io::Result<()> {
        // Dropping the marker's lock unlocks it on every path below.
        let Some(_marker) = self.lock.take() else {
            return Ok(());
        };
        let _store_lock = exclusive(&self.store, || Ok(()), wait)?;
        remove_tree(&self.path())?;
        File::open(&self.store)?.sync_all()?;
        fs::remove_file(&self.marker)?;
        File::open(&self.claims)?.sync_all()
    }

    #[cfg(test)]
    pub(crate) fn marker(&self) -> &File {
        &self.lock.as_ref().unwrap().0
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        let _ = self.finish(false);
    }
}
