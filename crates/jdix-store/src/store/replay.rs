//! Read-only, bounded replay of an installed group from signed metadata.
use super::{
    CacheSource, Client, Error, Installed, PREFIX, StoreLock, open_private, require_root,
    resolve_caches, unrecorded, verify_tree,
};
use std::{collections::BTreeMap, io, path::Path};

/// The exact union of installed cache closures, held against collection.
/// Keep the private store immutable until the last user has finished.
pub struct VerifiedGroup {
    objects: Vec<Installed>,
    count: usize,
    _activity: StoreLock,
}

impl VerifiedGroup {
    /// Roots in caller order, followed by their deduplicated dependencies.
    pub fn objects(&self) -> &[Installed] {
        &self.objects
    }

    /// The independently selected outputs, in caller order.
    pub fn roots(&self) -> &[Installed] {
        &self.objects[..self.count]
    }
}

impl Client {
    /// Replay a saved set of narinfos for exact, independently pinned paths.
    /// Use the regular [Self::install] layout. This verifies signed references
    /// and rehashes each installed tree, reversing local link normalization.
    /// No network or archive fallback. Requires a private, stable store.
    pub fn replay_group(
        &self,
        roots: &[&str],
        store: &Path,
        mut infos: BTreeMap<String, String>,
    ) -> Result<VerifiedGroup, Error> {
        let first = *roots.first().ok_or(Error::InvalidPath)?;
        let mut fetch = |key: &str| {
            infos
                .remove(key)
                .map(io::Cursor::new)
                .ok_or_else(|| io::Error::other("missing installed library metadata"))
        };
        let records = require_root(
            first,
            resolve_caches(roots, &mut [CacheSource::new(self, &mut fetch)])?,
        )?;
        if !infos.is_empty()
            || !records
                .iter()
                .take(roots.len())
                .map(|e| e.object.store_path.as_str())
                .eq(roots.iter().copied())
        {
            return Err(Error::Metadata {
                path: store.display().to_string(),
                reason: "wrong installed library closure",
            });
        }

        let failure = |source| Error::Store {
            path: store.display().to_string(),
            source,
        };
        if !store.is_absolute()
            || store.canonicalize().map_err(failure)? != store
            || store.starts_with("/nix")
        {
            return Err(failure(io::Error::other(
                "expected a canonical private store outside /nix",
            )));
        }
        let activity = open_private(store)
            .and_then(StoreLock::shared)
            .map_err(failure)?;
        let names = records.iter().map(|e| &e.object.store_path[PREFIX.len()..]);
        if !crate::gc::preflight(store, names)
            .map_err(failure)?
            .is_empty()
        {
            return Err(failure(io::Error::other(
                "missing installed library object",
            )));
        }
        let known: BTreeMap<_, _> = records
            .iter()
            .map(|e| (e.object.store_path.clone(), e.object.references.clone()))
            .collect();
        let references = |name: &str, path: &str| {
            let references = known.get(&format!("{PREFIX}{name}"));
            let references = references.ok_or_else(|| unrecorded(name))?;
            Ok(references.iter().any(|reference| reference == path))
        };
        let mut objects = Vec::with_capacity(records.len());
        for record in records {
            let object = record.object;
            crate::gc::linked(store, &object)
                .and_then(|shared| verify_tree(store, &object, shared, &references))
                .map_err(|source| Error::Store {
                    path: object.store_path.clone(),
                    source,
                })?;
            objects.push(Installed {
                path: store.join(&object.store_path[PREFIX.len()..]),
                object,
            });
        }
        Ok(VerifiedGroup {
            objects,
            count: roots.len(),
            _activity: activity,
        })
    }
}
