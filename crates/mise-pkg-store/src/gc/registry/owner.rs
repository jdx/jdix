use super::{
    DIRECTORY, Object, PENDING, RANDOM_LEN, Registry, RootKind, StoreLock, encode, invalid,
    metadata, pending_record, read_record, store, sync_directory,
};
use rustix::fs::{CWD, RenameFlags, renameat_with};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsStr,
    fs,
    io::{self, Write},
    path::Path,
};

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
    pub fn start_application(&self, object: &Object) -> io::Result<ApplicationLease<'_>> {
        Ok(ApplicationLease {
            registry: self,
            owner: self.claim(object, RootKind::Lease)?,
        })
    }

    /// Commit one installation's receipt before publishing its prefix.
    /// Hold [Self::lease] through publication. Persist the opaque ID alongside
    /// the authenticated root in trusted installation metadata. Each call
    /// creates an independent owner, even for identical packages.
    ///
    /// If publication is uncertain, leave the receipt in place. Losing the ID
    /// conservatively retains the root. Keep IDs out of portable lockfiles.
    pub fn record_installation(&self, object: &Object) -> io::Result<String> {
        Ok(self.claim(object, RootKind::Receipt)?.id)
    }

    /// Retire only the specified receipt. Serialize with prefix publication,
    /// ensure the prefix is durably unpublished and protect remaining users
    /// with their own leases first. Retrying the same retirement is safe.
    /// Permanent pins and [super::Lease::record_receipt] remain in force.
    pub fn retire_installation(&self, object: &Object, id: &str) -> io::Result<()> {
        let (_, root) = encode(RootKind::Receipt, object)?;
        self.retire(&Owner::new(id, &root)?)
    }

    fn claim(&self, object: &Object, kind: RootKind) -> io::Result<Owner> {
        let (_, root) = encode(kind, object)?;
        let activity = StoreLock::shared(store::open_private(&self.store)?)?;
        let directory = self.store.join(DIRECTORY);
        let dir = self.prepare_durable(object, &activity, store::open_private(&directory)?)?;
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
        match fs::symlink_metadata(directory.join(owner.finished())) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
            Ok(_) => return Err(invalid("previously retired owner")),
        }
        pending.write_all(owner.record.as_bytes())?;
        pending.as_file().sync_all()?;
        renameat_with(
            CWD,
            pending.path(),
            CWD,
            directory.join(owner.active()),
            RenameFlags::NOREPLACE,
        )?;
        pending.disable_cleanup(true);
        sync_directory(&dir.0)?;
        Ok(owner)
    }

    fn retire(&self, owner: &Owner) -> io::Result<()> {
        let _activity = StoreLock::shared(store::open_private(&self.store)?)?;
        let directory = self.store.join(DIRECTORY);
        let dir = StoreLock::exclusive(store::open_private(&directory)?)?;
        let active = directory.join(owner.active());
        let finished = directory.join(owner.finished());
        match read_record(&active) {
            Ok((_, record)) if record == owner.record => {
                renameat_with(CWD, active, CWD, finished, RenameFlags::NOREPLACE)?;
            }
            Ok(_) => return Err(invalid("owner record changed")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if read_record(&finished)?.1 != owner.record {
                    return Err(invalid("retired owner record changed"));
                }
            }
            Err(e) => return Err(e),
        }
        sync_directory(&dir.0)
    }
}

// Bind both the name and the record to the exact generation, role and
// authenticated root. A renamed application must never look like an idle
// process lease. Completed records intentionally remain for safe retries.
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
        let suffix = format!("{key}-{id}-{:x}", Sha256::digest(record.as_bytes()));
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
