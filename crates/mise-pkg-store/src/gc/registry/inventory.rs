//! Retain authenticated object metadata independently of prefix ownership.
//! The store directory determines membership. A narinfo is never a live root.
use super::{
    Registry, StoreLock, identity, invalid, metadata, pending_record, read_private_record, store,
    sync_directory,
};
use crate::{Client, Error, Installed, MAX_INFO, Object};
use rustix::fs::{CWD, RenameFlags, renameat_with};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Cursor, Read, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;

pub(super) const DIRECTORY: &str = "narinfo-v1";
const HEADER: u64 = 64 + 1; // hex identity and newline

fn key(path: &str) -> io::Result<String> {
    let hash = metadata::path_hash(path).ok_or_else(|| invalid("invalid inventory path"))?;
    Ok(format!("{hash}.narinfo"))
}

// Durable registrations do not take a Client. Keep a commitment to the
// signed identity alongside the proof so they can reject conflicts under
// the same registry lock. It is never a substitute for the signature.
fn header(object: &Object) -> io::Result<String> {
    let hash = sha2::digest::Output::<sha2::Sha256>::from(identity(object)?);
    Ok(format!("{hash:x}\n"))
}

fn check_header(record: &str, object: &Object) -> io::Result<()> {
    let header = header(object)?;
    if !record.starts_with(&header) {
        return Err(invalid("conflicting signed inventory metadata"));
    }
    Ok(())
}

fn read_record(path: &Path) -> io::Result<String> {
    Ok(read_private_record(path, HEADER + MAX_INFO)?.1)
}

pub(super) fn check_identity(registry: &Path, object: &Object) -> io::Result<()> {
    let directory = registry.join(DIRECTORY);
    let check = || {
        store::open_private(&directory)?;
        read_record(&directory.join(key(&object.store_path)?))
    };
    match check() {
        Ok(text) => check_header(&text, object),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn parse(record: &str, client: &Client, logical: &str) -> io::Result<Object> {
    let text = record
        .get(HEADER as usize..)
        .ok_or_else(|| invalid("truncated inventory metadata"))?;
    let object = client.parse(logical, text).map_err(invalid)?;
    check_header(record, &object)?;
    Ok(object)
}

impl Registry {
    /// Read signed metadata for every installed object, including unowned
    /// dependencies. Uses no network, prefix metadata or live-root assumptions.
    /// Requires the same trusted signing key used by [Self::install].
    ///
    /// Pass these objects as entries with no timestamps to [Self::observe],
    /// accounting separately for all external roots. That step rechecks the
    /// store membership, immutable trees, reference graph and live registry.
    /// This list alone does not authorize use or deletion.
    ///
    /// Returns WouldBlock during publication. An interrupted install, a
    /// pre-registry store or a direct [Client::install] can lack evidence.
    /// Retry [Self::install] with authenticated narinfos to populate missing
    /// evidence on warm reuse. Damaged or conflicting records require
    /// reconciliation with all writers stopped. Never treat an error as an
    /// empty inventory. Older registry readers reject the new metadata
    /// directory, so only use compatible readers and writers in this store.
    pub fn objects(&self, client: &Client) -> io::Result<Vec<Object>> {
        let _activity = StoreLock::try_exclusive(store::open_private(&self.store)?)?;
        let registry = self.store.join(super::DIRECTORY);
        store::open_private(&registry)?;
        let directory = registry.join(DIRECTORY);
        let mut objects = Vec::new();
        for entry in fs::read_dir(&self.store)? {
            let entry = entry?;
            let name = entry.file_name();
            if name == super::DIRECTORY {
                continue;
            }
            let kind = entry.file_type()?;
            if !kind.is_dir() && !kind.is_file() {
                return Err(invalid("unexpected store object type"));
            }
            if objects.is_empty() {
                store::open_private(&directory)?;
            }
            let name = name.to_str().ok_or_else(|| invalid("invalid store name"))?;
            let path = format!("{}{name}", metadata::PREFIX);
            let record = read_record(&directory.join(key(&path)?))?;
            objects.push(parse(&record, client, &path)?);
        }
        objects.sort_unstable_by(|a, b| a.store_path.cmp(&b.store_path));
        Ok(objects)
    }

    // Only collect bounded narinfos, never buffer an archive. The installer's
    // normal per-closure limits apply. Persist the exact bytes it authenticated.
    pub(super) fn install_recorded<R: Read>(
        &self,
        client: &Client,
        root: &str,
        mut fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Vec<Installed>, Error> {
        use store::InstallEvent;
        let mut infos = HashMap::new();
        let mut verified = Vec::new();
        let installed = client.install_roots(
            &[root],
            &self.store,
            |key| -> io::Result<Box<dyn Read + '_>> {
                let input = fetch(key)?;
                if !key.ends_with(".narinfo") {
                    return Ok(Box::new(input));
                }
                let mut data = Vec::new();
                input.take(MAX_INFO + 1).read_to_end(&mut data)?;
                infos.insert(key.to_owned(), data.clone());
                Ok(Box::new(Cursor::new(data)))
            },
            false,
            |event| match event {
                InstallEvent::Selected(selection) => {
                    self.check_selection(client, selection.iter().map(|item| &item.object), None)
                }
                InstallEvent::Verified(object) => {
                    verified.push(object.clone());
                    Ok(())
                }
            },
        );
        // Trees are published in dependency order. Even if verification
        // of a later tree failed, retain evidence for every verified tree.
        if !verified.is_empty() {
            self.check_selection(client, verified.iter(), Some(&infos))
                .map_err(|source| Error::Store {
                    path: self.store.display().to_string(),
                    source,
                })?;
        }
        installed
    }

    // Reject known conflicts before downloading or publishing any archive.
    // Recheck after tree verification under the same lock as the proof writes
    // because another registrar can commit during the transport callbacks.
    fn check_selection<'a>(
        &self,
        client: &Client,
        selected: impl Iterator<Item = &'a Object>,
        infos: Option<&HashMap<String, Vec<u8>>>,
    ) -> io::Result<()> {
        let registry = self.store.join(super::DIRECTORY);
        let guard = StoreLock::exclusive(store::open_private(&registry)?)?;
        let directory = registry.join(DIRECTORY);
        if let Err(err) = fs::DirBuilder::new().mode(0o700).create(&directory)
            && err.kind() != io::ErrorKind::AlreadyExists
        {
            return Err(err);
        }
        let dir = store::open_private(&directory)?;
        if infos.is_some() {
            sync_directory(&guard.0)?;
        }
        // A caller may already hold a lease for another signed version
        // of the same bytes. Never commit a record that could block its
        // receipt handoff, even if a later file write fails.
        let objects: HashMap<_, _> = selected
            .map(|object| (object.store_path.as_str(), object))
            .collect();
        let mut conflicts = HashSet::new();
        self.check_roots(
            |path, _| Ok(objects.get(path).copied()),
            |path| {
                conflicts.insert(path.to_owned());
                Ok(())
            },
        )?;
        // A concurrent writer can win after admission. Reject this install
        // without withholding proofs for unrelated verified dependencies.
        let mut error = (!conflicts.is_empty())
            .then(|| invalid("registered root disagrees with signed metadata"));
        for object in objects.into_values() {
            if conflicts.contains(&object.store_path) {
                continue;
            }
            let key = key(&object.store_path)?;
            let path = directory.join(&key);
            match read_record(&path) {
                // Recompression or another mirror does not change the
                // signed identity. Never silently replace signed edges.
                Ok(text) => {
                    if let Err(err) = check_header(&text, object)
                        .and_then(|()| parse(&text, client, &object.store_path))
                    {
                        error.get_or_insert(err);
                    }
                    continue;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            let Some(infos) = infos else {
                continue;
            };
            let mut file = pending_record(&directory)?;
            file.write_all(header(object)?.as_bytes())?;
            file.write_all(infos.get(&key).ok_or_else(|| invalid("missing narinfo"))?)?;
            file.as_file().sync_all()?;
            renameat_with(CWD, file.path(), CWD, &path, RenameFlags::NOREPLACE)?;
            file.disable_cleanup(true);
        }
        if infos.is_some() {
            sync_directory(&dir)?;
        }
        error.map_or(Ok(()), Err)
    }
}
