use super::{Body, ClosurePlan, MAX_NARINFO, Transport};
use crate::BuildError;
use jdix_nix_eval::verified::FlakeClosure;
use jdix_relocate::{Check, Report, StoreObject, TRANSFORM_VERSION, relocate};
use jdix_store::{CacheSource, Client};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::io::{self, Cursor, Read};
use std::path::Path;
use std::sync::{Mutex, PoisonError};

/// Original cache metadata for one successful [ClosurePlan::substitute_recorded].
/// Keep this private and separate from the verbatim store and portable locks.
/// It includes unsigned fields from the transport. Never use it as a trust
/// anchor or as evidence that the corresponding objects still exist.
/// Bound serialized input before deserialization. The store client accepts
/// up to 16 MiB of raw narinfos before JSON escaping and framing.
#[derive(Serialize, Deserialize)]
pub struct SubstitutionReceipt {
    pub(super) root: String,
    pub(super) narinfos: BTreeMap<String, String>,
    /// The [TRANSFORM_VERSION] of the last relocation this receipt made.
    /// Zero for a receipt from before this field, or one that has not
    /// relocated anything.
    #[serde(default)]
    pub(super) transform_version: u32,
}

impl ClosurePlan {
    /// Like [Self::substitute], retaining the exact signed narinfos for a
    /// second, offline relocation. Persist the receipt only on success.
    /// No archives, transformed bytes or private paths are needed in it.
    pub fn substitute_recorded<R: Read>(
        closure: &FlakeClosure,
        name: &str,
        client: &Client,
        store: &Path,
        destination: &Path,
        prefix: &Path,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Option<(Report, SubstitutionReceipt)>, BuildError> {
        let mut transport = Transport::new(fetch);
        let Some(report) =
            Self::substitute(closure, name, client, store, destination, prefix, |key| {
                transport.get(key)
            })?
        else {
            return Ok(None);
        };
        // The client has already parsed every body as UTF-8, checked the
        // aggregate metadata budget and verified the whole closure.
        let receipt = SubstitutionReceipt {
            root: report.objects[0].source.store_path.clone(),
            narinfos: transport.into_narinfos()?,
            transform_version: report.transform_version,
        };
        Ok(Some((report, receipt)))
    }

    /// Like [Self::substitute_recorded], but fetches and verifies reachable
    /// narinfos concurrently level by level with up to
    /// [jdix_store::DEFAULT_CONCURRENCY] in-flight requests.
    pub fn substitute_recorded_concurrent<R: Read>(
        closure: &FlakeClosure,
        name: &str,
        client: &Client,
        store: &Path,
        destination: &Path,
        prefix: &Path,
        fetch: impl Fn(&str) -> io::Result<R> + Sync,
    ) -> Result<Option<(Report, SubstitutionReceipt)>, BuildError> {
        let transport = SharedTransport::new(fetch);
        let Some(report) = Self::substitute_concurrent(
            closure,
            name,
            client,
            store,
            destination,
            prefix,
            |key| transport.get(key),
        )?
        else {
            return Ok(None);
        };
        let receipt = SubstitutionReceipt {
            root: report.objects[0].source.store_path.clone(),
            narinfos: transport.into_narinfos()?,
            transform_version: report.transform_version,
        };
        Ok(Some((report, receipt)))
    }
}

impl SubstitutionReceipt {
    /// Relocate the same output into a fresh private prefix without a
    /// transport. Apply [ClosurePlan::substitute]'s trust and directory
    /// requirements. Recheck the caller's selection, every signature and
    /// every stored tree. Missing or damaged objects are errors. Never use
    /// a previously relocated tree as the source of a new installation.
    ///
    /// Records this version's [TRANSFORM_VERSION] in the receipt, so that
    /// [Self::verify_relocated] accepts the new prefix. Persist the receipt
    /// again after a replay.
    pub fn replay(
        &mut self,
        closure: &FlakeClosure,
        name: &str,
        client: &Client,
        store: &Path,
        destination: &Path,
        prefix: &Path,
    ) -> Result<Report, BuildError> {
        let objects =
            self.verified_objects(closure, name, client, store, &[destination, prefix])?;
        let report = relocate(store, destination, prefix, &objects)?;
        self.transform_version = report.transform_version;
        Ok(report)
    }

    /// On Linux and macOS, authenticate an existing signed substitution at its final private
    /// prefix without writing another copy. As in [Self::replay], supply the
    /// trusted selection and client independently. Revalidate all narinfos
    /// and verbatim objects, then compare the exact prefix contents against
    /// their expected relocation, reading every byte. No saved relocation
    /// report is trusted. See [Self::verify_relocated_with] to compare a
    /// fingerprint first.
    ///
    /// Hold exclusive access to the private store and prefix, including
    /// stable ancestors and mounts. Keep the result immutable and available
    /// throughout use. Apply [crate::AppProgram::path] separately for apps.
    /// A damaged or unsupported result is an error. This API never repairs
    /// or removes it. Use [Self::replay] into a new empty prefix on hosts
    /// without mount IDs or extended attribute inspection, or with automatic
    /// SELinux labels or macOS provenance attributes. See
    /// [jdix_relocate::verify_relocated] for limits.
    ///
    /// A prefix that another [TRANSFORM_VERSION] relocated, or one whose
    /// receipt predates the version record, holds other bytes than this
    /// version would write. That is also an `Unsupported` error, before any
    /// comparison: replay into a fresh prefix, which records this version.
    /// Bytes that differ at the same version are `InvalidData`.
    pub fn verify_relocated(
        &self,
        closure: &FlakeClosure,
        name: &str,
        client: &Client,
        store: &Path,
        prefix: &Path,
    ) -> Result<Report, BuildError> {
        self.verify_relocated_with(closure, name, client, store, prefix, Check::Full)
    }

    /// Like [Self::verify_relocated], comparing the prefix as `check` says.
    /// [Check::Full] reads every byte and trusts no earlier result.
    /// [Check::Fingerprint] names a manifest in a private directory outside
    /// the prefix, which the first full comparison writes and later ones
    /// compare before reading any bytes. Remove it with the prefix. The
    /// signatures are checked either way. `check` covers only the prefix:
    /// verbatim store objects are checked as the verbatim installs do, in
    /// full or, once a full hash recorded it, by the store's fingerprint
    /// of the object (see `forget_verbatim_fingerprints`).
    pub fn verify_relocated_with(
        &self,
        closure: &FlakeClosure,
        name: &str,
        client: &Client,
        store: &Path,
        prefix: &Path,
        check: Check<'_>,
    ) -> Result<Report, BuildError> {
        if self.transform_version != TRANSFORM_VERSION {
            return Err(BuildError::Io(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "relocated by transform version {}, not {TRANSFORM_VERSION}: replay it",
                    self.transform_version
                ),
            )));
        }
        let objects = self.verified_objects(closure, name, client, store, &[prefix])?;
        Ok(jdix_relocate::verify_relocated_with(
            store, prefix, &objects, check,
        )?)
    }

    fn verified_objects(
        &self,
        closure: &FlakeClosure,
        name: &str,
        client: &Client,
        store: &Path,
        targets: &[&Path],
    ) -> Result<Vec<StoreObject>, BuildError> {
        let selected = closure
            .derivations
            .get(&closure.drv_path)
            .and_then(|drv| drv.outputs.get(name));
        if selected != Some(&self.root) {
            return Err(BuildError::Invalid(
                "receipt does not match the selected output".into(),
            ));
        }
        let mut fetch = |key: &str| offline(&self.narinfos, key);
        ClosurePlan::substitution_objects(
            closure,
            name,
            store,
            targets,
            &mut [CacheSource::new(client, &mut fetch)],
        )?
        .ok_or_else(|| BuildError::Invalid("missing offline root".into()))
    }
}

struct SharedTransport<F> {
    fetch: F,
    narinfos: Mutex<HashMap<String, Option<Vec<u8>>>>,
}

impl<R: Read, F: Fn(&str) -> io::Result<R> + Sync> SharedTransport<F> {
    fn new(fetch: F) -> Self {
        Self {
            fetch,
            narinfos: Mutex::new(HashMap::new()),
        }
    }

    fn get(&self, key: &str) -> io::Result<Body<R>> {
        if !key.ends_with(".narinfo") {
            return (self.fetch)(key).map(Body::Live);
        }
        {
            let guard = self.narinfos.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(memo) = guard.get(key) {
                return match memo {
                    Some(bytes) => Ok(Body::Memo(Cursor::new(bytes.clone()))),
                    None => Err(io::ErrorKind::NotFound.into()),
                };
            }
        }
        // Only the transport's own answer can be a definite miss. A failure
        // while reading the body is a transfer error, whatever its kind.
        // Do not hold the mutex across network I/O.
        let reader = match (self.fetch)(key) {
            Ok(reader) => reader,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.narinfos
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(key.to_owned(), None);
                return Err(e);
            }
            Err(e) => return Err(e),
        };
        let mut bytes = Vec::new();
        reader
            .take(MAX_NARINFO)
            .read_to_end(&mut bytes)
            .map_err(|e| io::Error::other(format!("reading {key}: {e}")))?;
        self.narinfos
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.to_owned(), Some(bytes.clone()));
        Ok(Body::Memo(Cursor::new(bytes)))
    }

    fn into_narinfos(self) -> Result<BTreeMap<String, String>, BuildError> {
        let map = self
            .narinfos
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        narinfos_from_map(map)
    }
}

impl<F> Transport<F> {
    fn into_narinfos(self) -> Result<BTreeMap<String, String>, BuildError> {
        narinfos_from_map(self.narinfos)
    }
}

fn narinfos_from_map(
    map: HashMap<String, Option<Vec<u8>>>,
) -> Result<BTreeMap<String, String>, BuildError> {
    let mut narinfos = BTreeMap::new();
    for (key, body) in map {
        let text = body
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .ok_or_else(|| BuildError::Invalid(format!("missing verified metadata for {key}")))?;
        narinfos.insert(key, text);
    }
    Ok(narinfos)
}

fn offline<'a>(narinfos: &'a BTreeMap<String, String>, key: &str) -> io::Result<&'a [u8]> {
    if !key.ends_with(".narinfo") {
        return Err(io::Error::other(format!(
            "missing offline object for {key}"
        )));
    }
    narinfos
        .get(key)
        .map(String::as_bytes)
        .ok_or_else(|| io::Error::other(format!("missing offline metadata for {key}")))
}

mod develop;
pub use develop::DevShellReceipt;
