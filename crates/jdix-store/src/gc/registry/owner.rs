use super::{
    DIRECTORY, Object, PENDING, RANDOM_LEN, Registry, RootKind, StoreLock, encode, invalid,
    metadata, pending_record, read_record, store, sync_directory,
};
use rustix::fs::{CWD, RenameFlags, renameat_with};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsStr,
    fs::{self, File},
    io::{self, Write},
    os::unix::fs::DirBuilderExt,
    path::Path,
};

pub(super) const RETIRED: &str = "retired";

type Journal<'a> = &'a mut dyn FnMut(&str) -> io::Result<()>;

/// The caller must not publish or launch. Call [Self::cancel] before
/// retrying to retire any record left by a failed directory sync.
#[derive(thiserror::Error)]
#[error("could not commit store owner: {source}")]
pub struct ClaimError {
    source: io::Error,
    recovery: Option<Box<(Registry, Owner)>>,
}

impl std::fmt::Debug for ClaimError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClaimError")
            .field("source", &self.source)
            .field("needs_cancellation", &self.recovery.is_some())
            .finish()
    }
}

impl From<io::Error> for ClaimError {
    fn from(source: io::Error) -> Self {
        Self {
            source,
            recovery: None,
        }
    }
}

impl ClaimError {
    /// Cancel only this attempt. Safe to retry after a transient failure.
    /// A failure before the record became visible needs no cleanup. Dropping
    /// this error without cancellation may conservatively retain the root.
    pub fn cancel(&self) -> io::Result<()> {
        match self.recovery.as_deref() {
            Some((registry, owner)) => registry.retire(owner),
            None => Ok(()),
        }
    }
}

/// One supervised invocation. Only [Self::finish] retires its root. If the
/// launcher disappears its descendants may still be using the installation.
#[must_use]
pub struct ApplicationLease<'a> {
    registry: &'a Registry,
    owner: Owner,
}

impl ApplicationLease<'_> {
    /// Retire this invocation only after its entire workload has stopped, or
    /// when launch certainly failed before spawning. On timeout or an
    /// uncertain exit, leave the record in place. No store object is removed.
    /// A failed call can be retried, including after the rename succeeded
    /// but the directory sync failed. Success ends the lease immediately.
    pub fn finish(&self) -> io::Result<()> {
        self.registry.retire(&self.owner)
    }
}

impl Registry {
    /// Retain an authenticated, installed output before launching a flake app.
    /// Each invocation gets a distinct durable lease. Retain its handle until
    /// every consumer exits. This does not execute or monitor processes.
    /// On error, call [ClaimError::cancel] and do not launch.
    pub fn start_application(&self, object: &Object) -> Result<ApplicationLease<'_>, ClaimError> {
        Ok(ApplicationLease {
            registry: self,
            owner: self.claim(object, RootKind::Lease, None, sync_directory)?,
        })
    }

    /// Commit one installation's receipt before publishing its prefix.
    /// Hold [Self::lease] through publication. Persist the opaque ID alongside
    /// the authenticated root in trusted installation metadata. Each call
    /// creates an independent owner, even for identical packages.
    /// On error, call [ClaimError::cancel] and do not publish.
    ///
    /// If publication is uncertain, leave the receipt in place. Losing the ID
    /// conservatively retains the root. Keep IDs out of portable lockfiles.
    pub fn record_installation(&self, object: &Object) -> Result<String, ClaimError> {
        Ok(self
            .claim(object, RootKind::Receipt, None, sync_directory)?
            .id)
    }

    /// Register one installation after durably saving its generation locally.
    /// Hold the install lease and prefix reservation through publication.
    /// `save` receives a unique ID once, before it becomes a live root. It
    /// must persist that ID with its exact authenticated object, including
    /// syncing the recovery record and its parent directory. Do not publish,
    /// wait for other store operations or reenter this registry inside `save`.
    ///
    /// If interrupted, [Self::retire_installation] accepts the saved ID
    /// whether registration finished or not. Retire only after establishing
    /// that publication never happened or was durably undone. On any error,
    /// do not publish, and call [ClaimError::cancel] before retrying.
    pub fn record_installation_with(
        &self,
        object: &Object,
        mut save: impl FnMut(&str) -> io::Result<()>,
    ) -> Result<(), ClaimError> {
        self.claim(object, RootKind::Receipt, Some(&mut save), sync_directory)?;
        Ok(())
    }

    /// Check an exact installation generation without changing any records.
    /// Accept a matching inactive or already retired generation for recovery.
    /// Check before unpublishing or removing a prefix, while holding its
    /// reservation. This does not establish that the caller owns the prefix.
    pub fn check_installation(&self, object: &Object, id: &str) -> io::Result<()> {
        let (_, root) = encode(RootKind::Receipt, object)?;
        let owner = Owner::new(id, &root)?;
        let _activity = StoreLock::shared(store::open_private(&self.store)?)?;
        let directory = self.store.join(DIRECTORY);
        let _guard = StoreLock::shared(store::open_private(&directory)?)?;
        match read_record(&directory.join(owner.active())) {
            Ok((_, record)) if record == owner.record => Ok(()),
            Ok(_) => Err(invalid("owner record changed")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if retired_record(&directory, &owner)?.as_deref() == Some(&owner.record) {
                    Ok(())
                } else {
                    Err(invalid("missing or changed retirement record"))
                }
            }
            Err(e) => Err(e),
        }
    }

    /// Retire only the specified receipt. Serialize with prefix publication,
    /// ensure the prefix is durably unpublished and protect remaining users
    /// with their own leases first. Retrying the same retirement is safe.
    /// Permanent pins and [super::Lease::record_receipt] remain in force.
    pub fn retire_installation(&self, object: &Object, id: &str) -> io::Result<()> {
        let (_, root) = encode(RootKind::Receipt, object)?;
        self.retire(&Owner::new(id, &root)?)
    }

    fn claim(
        &self,
        object: &Object,
        kind: RootKind,
        journal: Option<Journal<'_>>,
        sync: impl FnOnce(&File) -> io::Result<()>,
    ) -> Result<Owner, ClaimError> {
        let (_, root) = encode(kind, object)?;
        let activity = StoreLock::shared(store::open_private(&self.store)?)?;
        let directory = self.store.join(DIRECTORY);
        let dir = self.prepare_durable(object, &activity, store::open_private(&directory)?)?;
        super::history::invalidate(&directory, object)?;
        let mut pending = pending_record(&directory)?;
        let nonce = pending
            .path()
            .file_name()
            .and_then(OsStr::to_str)
            .and_then(|name| name.strip_prefix(PENDING))
            .ok_or_else(|| invalid("invalid owner staging name"))?;
        let owner = Owner::new(nonce, &root)?;
        // Never reuse an old generation. A replayed uninstall must not affect
        // a new installation, even if the random suffix happens to repeat.
        if retired_record(&directory, &owner)?.is_some() {
            return Err(invalid("previously retired owner").into());
        }
        pending.write_all(owner.record.as_bytes())?;
        pending.as_file().sync_all()?;
        // Reserve the ID in the inactive archive before exposing it. A
        // crash during the callback leaves an idempotently retired receipt.
        // Only this uninterrupted call can activate the reservation.
        let active = directory.join(owner.active());
        let archive = if let Some(save) = journal {
            if active.try_exists()? {
                return Err(invalid("owner already in use").into());
            }
            let archive = ensure_archive(&directory, dir.file())?;
            renameat_with(
                CWD,
                pending.path(),
                &archive,
                owner.finished(),
                RenameFlags::NOREPLACE,
            )
            .map_err(io::Error::from)?;
            pending.disable_cleanup(true);
            sync_directory(&archive)?;
            sync_directory(dir.file())?;
            save(&owner.id)?;
            renameat_with(
                &archive,
                owner.finished(),
                CWD,
                active,
                RenameFlags::NOREPLACE,
            )
            .map_err(io::Error::from)?;
            Some(archive)
        } else {
            renameat_with(CWD, pending.path(), CWD, active, RenameFlags::NOREPLACE)
                .map_err(io::Error::from)?;
            pending.disable_cleanup(true);
            None
        };
        if let Err(source) = sync(dir.file()).and_then(|()| {
            if let Some(archive) = archive {
                sync_directory(&archive)?;
            }
            Ok(())
        }) {
            let registry = Registry {
                store: self.store.clone(),
            };
            return Err(ClaimError {
                source,
                recovery: Some(Box::new((registry, owner))),
            });
        }
        Ok(owner)
    }

    #[cfg(test)]
    pub(crate) fn fail_claim_sync(&self, object: &Object, kind: RootKind) -> ClaimError {
        self.claim(object, kind, None, |_| {
            Err(io::Error::other("test sync failure"))
        })
        .unwrap_err()
    }

    fn retire(&self, owner: &Owner) -> io::Result<()> {
        let _activity = StoreLock::shared(store::open_private(&self.store)?)?;
        let directory = self.store.join(DIRECTORY);
        let dir = StoreLock::exclusive(store::open_private(&directory)?)?;
        let active = directory.join(owner.active());
        match read_record(&active) {
            Ok((_, record)) if record == owner.record => {
                let archive = ensure_archive(&directory, dir.file())?;
                renameat_with(
                    CWD,
                    active,
                    &archive,
                    owner.finished(),
                    RenameFlags::NOREPLACE,
                )?;
                sync_directory(&archive)?;
            }
            Ok(_) => return Err(invalid("owner record changed")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if retired_record(&directory, owner)?.as_deref() != Some(&owner.record) {
                    return Err(invalid("missing or changed retirement record"));
                }
                if let Some(archive) = open_history(&directory)? {
                    sync_directory(&archive)?;
                }
            }
            Err(e) => return Err(e),
        }
        sync_directory(dir.file())
    }
}

fn ensure_archive(directory: &Path, dir: &File) -> io::Result<File> {
    let archive = match open_history(directory)? {
        Some(dir) => dir,
        None => {
            let path = directory.join(RETIRED);
            fs::DirBuilder::new().mode(0o700).create(&path)?;
            store::open_private(&path)?
        }
    };
    // Retry even if a previous attempt already created the directory.
    sync_directory(dir)?;
    Ok(archive)
}

pub(super) fn open_history(directory: &Path) -> io::Result<Option<File>> {
    match store::open_private(&directory.join(RETIRED)) {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn retired_record(directory: &Path, owner: &Owner) -> io::Result<Option<String>> {
    // Look up this generation directly, including a prior flat marker.
    let name = owner.finished();
    let archived = open_history(directory)?.map(|_| directory.join(RETIRED).join(&name));
    for path in archived.into_iter().chain([directory.join(name)]) {
        match read_record(&path) {
            Ok((_, record)) => return Ok(Some(record)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(None)
}

// Bind both the name and the record to the exact generation, role and
// authenticated root. A renamed application must never look like an idle
// process lease. Completed records intentionally remain for safe retries.
#[derive(Debug)]
struct Owner {
    id: String,
    suffix: String,
    record: String,
}

impl Owner {
    fn new(id: &str, root: &str) -> io::Result<Self> {
        if id.len() != RANDOM_LEN || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(invalid("invalid owner ID"));
        }
        let key = root
            .lines()
            .nth(1)
            .and_then(metadata::path_hash)
            .ok_or_else(|| invalid("invalid owner root"))?;
        let record = format!("owner\n{id}\n{root}");
        let suffix = format!(
            "{key}-{id}-{}",
            crate::identity::hex(&Sha256::digest(record.as_bytes()))
        );
        Ok(Self {
            id: id.to_owned(),
            suffix,
            record,
        })
    }

    fn active(&self) -> String {
        format!("active-{}", self.suffix)
    }
    fn finished(&self) -> String {
        format!("retired-{}", self.suffix)
    }
}

pub(super) enum State<'a> {
    Active(&'a str),
    Finished,
}

pub(super) fn parse<'a>(name: &OsStr, record: &'a str) -> io::Result<Option<State<'a>>> {
    let Some(rest) = record.strip_prefix("owner\n") else {
        return Ok(None);
    };
    let (id, root) = rest
        .split_once('\n')
        .ok_or_else(|| invalid("missing owner ID"))?;
    let owner = Owner::new(id, root)?;
    if name == owner.active().as_str() {
        Ok(Some(State::Active(root)))
    } else if name == owner.finished().as_str() {
        Ok(Some(State::Finished))
    } else {
        Err(invalid("owner name does not match record"))
    }
}

pub(super) fn check_claims(directory: &Path, object: &Object) -> io::Result<()> {
    let key =
        metadata::path_hash(&object.store_path).ok_or_else(|| invalid("invalid owner root"))?;
    let prefix = format!("active-{key}-");
    let (_, receipt) = encode(RootKind::Receipt, object)?;
    let (_, lease) = encode(RootKind::Lease, object)?;
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.as_encoded_bytes().starts_with(prefix.as_bytes()) {
            let (_, record) = read_record(&entry.path())?;
            if !matches!(parse(&name, &record)?, Some(State::Active(root)) if root == receipt || root == lease)
            {
                return Err(invalid("conflicting owner root"));
            }
        }
    }
    Ok(())
}
