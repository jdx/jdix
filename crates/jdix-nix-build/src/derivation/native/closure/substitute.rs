use super::{STORE, lookup, output};
use crate::closure::pins::{Expected, unwrap_refused};
use crate::derivation::{check_name, store::private_dir};
use crate::{BuildError, ClosurePlan};
use BuildError::Invalid;
use jdix_nix_eval::verified::FlakeClosure;
use jdix_relocate::{Report, StoreObject, relocate};
use jdix_store::{CacheSource, Client, DEFAULT_CONCURRENCY, SharedCacheSource};
use std::io::{self, Read};
use std::path::Path;

impl ClosurePlan {
    /// Install one named, input-addressed package output from a signed cache
    /// on macOS or Linux. Only the root and its signed runtime references are
    /// fetched. No build planning, builder execution or system Nix is involved.
    ///
    /// Pass the unmodified result of [crate::LocalFlake::closure] or
    /// [crate::FetchedSources::closure] from trusted sources. The caller
    /// authenticates the package selection. Signatures cover store objects.
    /// Use a dedicated, canonical private store for [Client::install_verbatim].
    /// Keep the store separate from the relocation directories and hold
    /// exclusive access to all three.
    /// As in [relocate], `destination` and `prefix` may be the same empty
    /// directory. Discard partial relocation on error. The first object in
    /// the report is the selected output.
    ///
    /// The transport receives relative cache keys as for [Client::install]. Return
    /// [io::ErrorKind::NotFound] only for definite misses. Only a missing
    /// root narinfo returns `Ok(None)`. An incomplete closure, transfer
    /// failure or invalid signature or archive is an error.
    pub fn substitute<R: Read>(
        closure: &FlakeClosure,
        name: &str,
        client: &Client,
        store: &Path,
        destination: &Path,
        prefix: &Path,
        mut fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Option<Report>, BuildError> {
        let expected = Expected::new(closure, Some(name));
        let client = expected.client(closure, client);
        Self::substitute_from_caches(
            closure,
            name,
            store,
            destination,
            prefix,
            &mut [CacheSource::new(&client, &mut fetch)],
        )
        .map_err(unwrap_refused)
    }

    /// Like [Self::substitute], using explicitly trusted cache sources in order.
    /// A pin of the output that the signed metadata can't show, such as the hash of
    /// a single file, is checked only once the output is in the store, unlike with
    /// [Self::substitute]. The caller can add [Client::with_tree_check].
    /// Only a definite narinfo miss advances to the next cache. The archive
    /// for each authenticated narinfo stays on that cache's transport.
    /// A conflict with an existing store object fails verification. Use a
    /// separate private verbatim store to substitute the conflicting object.
    pub fn substitute_from_caches<R: Read>(
        closure: &FlakeClosure,
        name: &str,
        store: &Path,
        destination: &Path,
        prefix: &Path,
        caches: &mut [CacheSource<'_, R>],
    ) -> Result<Option<Report>, BuildError> {
        let Some(objects) =
            Self::substitution_objects(closure, name, store, &[destination, prefix], caches)?
        else {
            return Ok(None);
        };
        Ok(Some(relocate(store, destination, prefix, &objects)?))
    }

    /// Like [Self::substitute], but fetches and verifies reachable narinfos
    /// concurrently level by level with up to [DEFAULT_CONCURRENCY] in-flight
    /// requests.
    pub fn substitute_concurrent<R: Read>(
        closure: &FlakeClosure,
        name: &str,
        client: &Client,
        store: &Path,
        destination: &Path,
        prefix: &Path,
        fetch: impl Fn(&str) -> io::Result<R> + Sync,
    ) -> Result<Option<Report>, BuildError> {
        let expected = Expected::new(closure, Some(name));
        let client = expected.client(closure, client);
        Self::substitute_from_caches_concurrent(
            closure,
            name,
            store,
            destination,
            prefix,
            &[SharedCacheSource::new(&client, &fetch)],
        )
        .map_err(unwrap_refused)
    }

    /// Like [Self::substitute_from_caches], but fetches and verifies reachable
    /// narinfos concurrently level by level with up to [DEFAULT_CONCURRENCY]
    /// in-flight requests.
    pub fn substitute_from_caches_concurrent<R: Read>(
        closure: &FlakeClosure,
        name: &str,
        store: &Path,
        destination: &Path,
        prefix: &Path,
        caches: &[SharedCacheSource<'_, R>],
    ) -> Result<Option<Report>, BuildError> {
        let Some(objects) = Self::substitution_objects_concurrent(
            closure,
            name,
            store,
            &[destination, prefix],
            caches,
        )?
        else {
            return Ok(None);
        };
        Ok(Some(relocate(store, destination, prefix, &objects)?))
    }

    pub(crate) fn substitution_objects<R: Read>(
        closure: &FlakeClosure,
        name: &str,
        store: &Path,
        targets: &[&Path],
        caches: &mut [CacheSource<'_, R>],
    ) -> Result<Option<Vec<StoreObject>>, BuildError> {
        let path = Self::prepare_substitution(closure, name, store, targets)?;
        let expected = Expected::new(closure, Some(name));
        let Some(installed) =
            Client::install_verbatim_from_caches_checked(&path, store, caches, |objects| {
                expected.check(objects)
            })?
        else {
            return Ok(None);
        };
        Ok(Some(into_store_objects(closure, name, &path, installed)?))
    }

    pub(crate) fn substitution_objects_concurrent<R: Read>(
        closure: &FlakeClosure,
        name: &str,
        store: &Path,
        targets: &[&Path],
        caches: &[SharedCacheSource<'_, R>],
    ) -> Result<Option<Vec<StoreObject>>, BuildError> {
        let path = Self::prepare_substitution(closure, name, store, targets)?;
        let expected = Expected::new(closure, Some(name));
        let Some(installed) = Client::install_verbatim_from_caches_checked_concurrent(
            &path,
            store,
            caches,
            DEFAULT_CONCURRENCY,
            |objects| expected.check(objects),
        )?
        else {
            return Ok(None);
        };
        Ok(Some(into_store_objects(closure, name, &path, installed)?))
    }

    fn prepare_substitution(
        closure: &FlakeClosure,
        name: &str,
        store: &Path,
        targets: &[&Path],
    ) -> Result<String, BuildError> {
        let drv = closure
            .drv_path
            .strip_prefix(STORE)
            .ok_or_else(|| Invalid("expected a full package derivation path".into()))?;
        check_name(drv)?;
        let root = lookup(closure, drv)?;
        if !drv.ends_with(".drv") || root.json["version"] != 4 {
            return Err(Invalid("expected a v4 package derivation".into()));
        }
        let path = format!("{STORE}{}", output(root, drv, name)?);
        private_dir(store)?;
        let canonical_store = store.canonicalize()?;
        for target in targets {
            private_dir(target)?;
            let target = target.canonicalize()?;
            if target.starts_with(&canonical_store) || canonical_store.starts_with(target) {
                return Err(Invalid("relocation overlaps the private store".into()));
            }
        }
        Ok(path)
    }
}

/// Checks the pinned hash of a fixed output as well.
fn into_store_objects(
    closure: &FlakeClosure,
    name: &str,
    path: &str,
    installed: Vec<jdix_store::Installed>,
) -> Result<Vec<StoreObject>, BuildError> {
    let drv = &closure.drv_path;
    let json = &closure.derivations[drv].json;
    if json["outputs"][name].get("hash").is_some() {
        let object = installed
            .iter()
            .find(|entry| entry.object.store_path == path);
        let object = object.ok_or_else(|| Invalid(format!("missing {path}")))?;
        crate::closure::check_cached_pin(drv, json, &crate::closure::local_object(object.clone()))?;
    }
    Ok(installed
        .into_iter()
        .map(|entry| StoreObject {
            store_path: entry.object.store_path,
            nar_hash: entry.object.nar_hash,
        })
        .collect())
}

#[cfg(test)]
mod tests;
