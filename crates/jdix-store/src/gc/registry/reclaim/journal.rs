use super::super::{
    Client, Object, identity, invalid, inventory, is_pending, metadata, pending_record,
    read_private_record, store, sync_directory,
};
use super::{DETACHED, DIRECTORY, tree};
use base64::prelude::*;
use rustix::fs::{AtFlags, CWD, RenameFlags, renameat_with, unlinkat};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;

const RECORD: &str = "record";
const MAX_RECORD: u64 = 512 + crate::nar::MAX_NODES as u64 * 44;

// The journal commits to the authenticated object, physical identities and
// contents of its nodes. None of its bytes become deletion paths. On recovery
// every surviving node must match before any further modification.
pub(super) struct Journal {
    nodes: HashSet<[u8; 32]>,
    size: u64,
    /// The store path and identity of the object being removed.
    object: Option<(String, [u8; 32])>,
}

impl Journal {
    pub(super) fn prepare(
        store: &File,
        object: &Object,
        dir: &Path,
        journal: &File,
    ) -> io::Result<Self> {
        let name = &object.store_path[metadata::PREFIX.len()..];
        let nodes = tree::capture(store, name, object.nar_size)?;
        let bytes: Vec<_> = nodes.iter().copied().collect();
        // The size is kept too: a local output's record can be replaced
        // by a reimport before an interrupted removal is recovered.
        let body = format!(
            "{}\n{}\n{}\n{}",
            object.store_path,
            BASE64_STANDARD.encode(identity(object)?),
            object.nar_size,
            BASE64_STANDARD.encode(bytes.as_flattened())
        );
        let mut file = pending_record(dir)?;
        write!(
            file,
            "{body}\n{}",
            BASE64_STANDARD.encode(Sha256::digest(&body))
        )?;
        file.as_file().sync_all()?;
        #[cfg(test)]
        super::INTERRUPT.get()("staged")?;
        renameat_with(CWD, file.path(), journal, RECORD, RenameFlags::NOREPLACE)?;
        file.disable_cleanup(true);
        sync_directory(journal)?;
        Ok(Self {
            nodes,
            size: object.nar_size,
            object: None,
        })
    }

    // Only the exclusive collector creates files here. Validate the entire
    // reserved namespace before removing even a partially written stage.
    pub(super) fn recover_pending(
        store: &File,
        parent: &File,
        registry: &Path,
        client: &Client,
    ) -> io::Result<()> {
        let directory = registry.join(DIRECTORY);
        let journal = match store::open_private(&directory) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        let mut stages = Vec::new();
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let name = entry.file_name();
            if name == RECORD {
                continue;
            }
            if !is_pending(&name) || !entry.file_type()?.is_file() {
                return Err(invalid("unknown reclamation entry"));
            }
            read_private_record(&entry.path(), MAX_RECORD)?;
            stages.push(name);
        }
        if let Some(mut tx) = Self::open(&directory, registry, client)? {
            // A local output's record goes with it before the journal goes,
            // so a crash in between leaves this to the next recovery. A
            // record a reimport wrote for the entry now at the name stays,
            // even for the same bytes. A prepared-only journal rolls back,
            // leaving the entry and its record, unless a signed install has
            // taken the name since.
            if let Some((path, id)) = tx.object.take() {
                let name = &path[metadata::PREFIX.len()..];
                let live = match rustix::fs::statat(store, name, AtFlags::SYMLINK_NOFOLLOW) {
                    Ok(stat) => Some(stat.st_ino),
                    Err(rustix::io::Errno::NOENT) => None,
                    Err(e) => return Err(e.into()),
                };
                // A detach that stopped before its rename can have left
                // the live entry opened up. Whatever else holds the name by
                // now is not this journal's to change.
                if tree::opened_up_root(store, name, tx.size, &tx.nodes)? {
                    jdix_core::sealed::reseal(store, Path::new(name))?;
                }
                let signed = live.is_some() && inventory::has_record(registry, &path)?;
                if signed {
                    sync_directory(store)?;
                    super::super::local::forget(registry, &path, &id, None)?;
                } else if live.is_none() || tree::present(store, DETACHED)? {
                    sync_directory(store)?;
                    super::super::local::forget(registry, &path, &id, live)?;
                }
            }
            tx.recover(store, &journal)?;
        } else if tree::present(store, DETACHED)? {
            return Err(invalid("missing reclamation journal"));
        }
        for name in stages {
            unlinkat(&journal, name, AtFlags::empty())?;
        }
        sync_directory(&journal)?;
        Self::close(parent)
    }

    // A completed batch leaves no new metadata for other registry versions.
    pub(super) fn close(parent: &File) -> io::Result<()> {
        unlinkat(parent, DIRECTORY, AtFlags::REMOVEDIR)?;
        sync_directory(parent)
    }

    fn open(directory: &Path, registry: &Path, client: &Client) -> io::Result<Option<Self>> {
        let text = match read_private_record(&directory.join(RECORD), MAX_RECORD) {
            Ok((_, text)) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let bad = || invalid("invalid reclamation journal");
        let (body, digest) = text.rsplit_once('\n').ok_or_else(bad)?;
        if BASE64_STANDARD.encode(Sha256::digest(body)) != digest {
            return Err(bad());
        }
        let (logical, rest) = body.split_once('\n').ok_or_else(bad)?;
        let (id, rest) = rest.split_once('\n').ok_or_else(bad)?;
        // Journals from before the size was kept hold no size line.
        let (size, bytes) = match rest.split_once('\n') {
            Some((size, bytes)) => (Some(size.parse::<u64>().map_err(|_| bad())?), bytes),
            None => (None, rest),
        };
        let identity_bytes: [u8; 32] = BASE64_STANDARD
            .decode(id)
            .ok()
            .and_then(|id| id.try_into().ok())
            .ok_or_else(bad)?;
        let size =
            match inventory::authenticated(&registry.join(inventory::DIRECTORY), client, logical) {
                // The signed proof of the object detached.
                Ok(object) if identity(&object)? == identity_bytes => object.nar_size,
                // A later signed install has taken the name since the detach.
                // The digest-checked journal still binds the detached tree:
                // its own size counts.
                Ok(_) => size.ok_or_else(bad)?,
                // A local output. Its record may have been replaced since, so
                // the journal's own size counts.
                Err(e) if e.kind() == io::ErrorKind::NotFound => match size {
                    Some(size) => size,
                    None => {
                        let object =
                            super::super::local::recorded(registry, logical)?.ok_or_else(bad)?;
                        if identity(&object)? != identity_bytes {
                            return Err(bad());
                        }
                        object.nar_size
                    }
                },
                Err(e) => return Err(e),
            };
        if !(1..=metadata::MAX_NAR_SIZE).contains(&size) {
            return Err(bad());
        }
        let raw = BASE64_STANDARD.decode(bytes).map_err(invalid)?;
        let (entries, rest) = raw.as_chunks::<32>();
        let nodes: HashSet<_> = entries.iter().copied().collect();
        if !rest.is_empty()
            || nodes.is_empty()
            || nodes.len() > crate::nar::MAX_NODES
            || entries.len() != nodes.len()
        {
            return Err(bad());
        }
        Ok(Some(Self {
            nodes,
            size,
            object: Some((logical.to_owned(), identity_bytes)),
        }))
    }

    // After a crash the remaining subset must be verified in its entirety
    // before resuming. A prepared-only journal never touches the live name.
    pub(super) fn recover(mut self, store: &File, journal: &File) -> io::Result<()> {
        if !tree::present(store, DETACHED)? {
            sync_directory(store)?;
            return Self::clear(journal);
        }
        let remaining = tree::capture(store, DETACHED, self.size)?;
        if !remaining.is_subset(&self.nodes) {
            return Err(invalid("unexpected node in detached tree"));
        }
        self.nodes = remaining;
        self.finish(store, journal)
    }

    pub(super) fn finish(self, store: &File, journal: &File) -> io::Result<()> {
        // Persist the detach before changing permissions. For an uninterrupted
        // rename the same lock covers capture and purge. Each node is matched
        // against that capture at deletion without a second preflight walk.
        sync_directory(store)?;
        tree::purge(store, DETACHED, self.size, self.nodes)?;
        sync_directory(store)?;
        #[cfg(test)]
        super::INTERRUPT.get()("purged")?;
        Self::clear(journal)
    }

    fn clear(journal: &File) -> io::Result<()> {
        unlinkat(journal, RECORD, AtFlags::empty())?;
        sync_directory(journal)
    }
}
