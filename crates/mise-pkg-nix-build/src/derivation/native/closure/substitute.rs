use super::{STORE, lookup, output};
use crate::derivation::{check_name, store::private_dir};
use crate::{BuildError, ClosurePlan};
use BuildError::{Invalid, Unsupported};
use mise_pkg_nix_eval::verified::FlakeClosure;
use mise_pkg_relocate::{Report, StoreObject, relocate};
use mise_pkg_store::{CacheSource, Client};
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
        Self::substitute_from_caches(
            closure,
            name,
            store,
            destination,
            prefix,
            &mut [CacheSource::new(client, &mut fetch)],
        )
    }

    /// Like [Self::substitute], using explicitly trusted cache sources in order.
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
        let report = relocate(store, destination, prefix, &objects)?;
        crate::derivation::store::record_fingerprint(destination, prefix, &report);
        Ok(Some(report))
    }

    pub(crate) fn substitution_objects<R: Read>(
        closure: &FlakeClosure,
        name: &str,
        store: &Path,
        targets: &[&Path],
        caches: &mut [CacheSource<'_, R>],
    ) -> Result<Option<Vec<StoreObject>>, BuildError> {
        let drv = closure
            .drv_path
            .strip_prefix(STORE)
            .ok_or_else(|| Invalid("expected a full package derivation path".into()))?;
        check_name(drv)?;
        let root = lookup(closure, drv)?;
        if !drv.ends_with(".drv") || root.json["version"] != 4 {
            return Err(Invalid("expected a v4 package derivation".into()));
        }
        if root.json["outputs"][name].get("hash").is_some() {
            return Err(Unsupported("cannot substitute a fixed-output root".into()));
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

        let Some(installed) =
            Client::install_verbatim_from_caches_checked(&path, store, caches, |objects| {
                crate::closure::check_imports(&closure.imported_outputs, objects)
            })?
        else {
            return Ok(None);
        };
        let objects = installed
            .into_iter()
            .map(|entry| StoreObject {
                store_path: entry.object.store_path,
                nar_hash: entry.object.nar_hash,
            })
            .collect();
        Ok(Some(objects))
    }
}

#[cfg(test)]
mod tests;
