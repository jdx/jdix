use super::super::{
    Client, Object, identity, invalid, inventory, is_pending, metadata, pending_record,
    read_private_record, store, sync_directory,
};
use super::{DETACHED, tree};
use base64::prelude::*;
use rustix::fs::{CWD, RenameFlags, renameat_with};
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
        let body = format!(
            "{}\n{}\n{}",
            object.store_path,
            BASE64_STANDARD.encode(identity(object)?),
            BASE64_STANDARD.encode(bytes.as_flattened())
        );
        let mut file = pending_record(dir)?;
        write!(
            file,
            "{body}\n{}",
            BASE64_STANDARD.encode(Sha256::digest(&body))
        )?;
        file.as_file().sync_all()?;
        renameat_with(CWD, file.path(), journal, RECORD, RenameFlags::NOREPLACE)?;
        file.disable_cleanup(true);
        sync_directory(journal)?;
        Ok(Self {
            nodes,
            size: object.nar_size,
        })
    }

    pub(super) fn open(
        directory: &Path,
        registry: &Path,
        client: &Client,
    ) -> io::Result<Option<Self>> {
        match store::open_private(directory) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        }
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            if entry.file_name() != RECORD
                && !(is_pending(&entry.file_name()) && entry.file_type()?.is_file())
            {
                return Err(invalid("unknown reclamation entry"));
            }
        }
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
        let (id, bytes) = rest.split_once('\n').ok_or_else(bad)?;
        let proofs = registry.join(inventory::DIRECTORY);
        store::open_private(&proofs)?;
        let object = inventory::authenticated(&proofs, client, logical)?;
        if BASE64_STANDARD.encode(identity(&object)?) != id {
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
            size: object.nar_size,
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
        rustix::fs::unlinkat(journal, RECORD, rustix::fs::AtFlags::empty())?;
        sync_directory(journal)
    }
}
