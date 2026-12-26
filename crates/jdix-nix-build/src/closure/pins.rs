//! What a binary cache has for a fixed output must be what its derivation pins, although
//! it is signed.
use super::{base, is_fixed_json};
use crate::BuildError;
use crate::derivation::{check_signed, decode_nix32};
use base64::prelude::*;
use jdix_nix_eval::verified::FlakeClosure;
#[cfg(target_os = "linux")]
use jdix_store::CacheSource;
use jdix_store::{CachedObject, Client};
use std::collections::{BTreeMap, BTreeSet};
use std::io;

/// The signed metadata that a plan accepts.
#[derive(Default)]
pub(crate) struct Expected {
    /// The NAR hashes that evaluation read, by store path.
    pub(super) imported: BTreeMap<String, String>,
    /// The SHA-256 pins of the NARs of fixed outputs, by store path. Comparing them needs
    /// nothing but the metadata, unlike any other kind of pin.
    nars: BTreeMap<String, NarPin>,
    /// A fixed output that was asked for itself, and its derivation.
    root: Option<(String, String)>,
}

struct NarPin {
    drv: String,
    digest: [u8; 32],
}

/// The digest of a SHA-256 `NarHash`, which metadata has in Nix base32 or in hex.
fn decode(nar_hash: &str) -> Option<[u8; 32]> {
    decode_nix32(nar_hash).or_else(|| {
        let digest = hex::decode(nar_hash.strip_prefix("sha256:")?).ok()?;
        digest.try_into().ok()
    })
}

impl NarPin {
    fn accepts(&self, nar_hash: &str) -> bool {
        decode(nar_hash) == Some(self.digest)
    }

    fn refused(&self, nar_hash: &str) -> BuildError {
        let sri = |digest: [u8; 32]| format!("sha256-{}", BASE64_STANDARD.encode(digest));
        // Nothing has checked the text.
        let found = decode(nar_hash).map_or_else(|| "an invalid hash".to_owned(), sri);
        let pinned = sri(self.digest);
        refused(
            &self.drv,
            &format!("hash mismatch, expected {pinned}, but its metadata has {found}"),
        )
    }
}

fn refused(drv: &str, reason: &str) -> BuildError {
    BuildError::Fixed {
        drv: base(drv).to_owned(),
        reason: format!("the output in the binary cache: {reason}"),
    }
}

/// Why signed objects are not installed.
pub(crate) struct Refusal {
    pub(super) error: BuildError,
    /// If that is a wrong fixed output, it and every object that needs it.
    pub(super) users: BTreeSet<String>,
}

impl From<BuildError> for Refusal {
    fn from(error: BuildError) -> Self {
        Self {
            error,
            users: BTreeSet::new(),
        }
    }
}

impl From<jdix_store::Error> for Refusal {
    fn from(error: jdix_store::Error) -> Self {
        BuildError::from(error).into()
    }
}

impl From<Refusal> for BuildError {
    fn from(refusal: Refusal) -> Self {
        refusal.error
    }
}

/// `path` and what refers to it, directly or not.
fn users(selected: &[CachedObject], path: &str) -> BTreeSet<String> {
    let mut by_reference: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for CachedObject { object, .. } in selected {
        for reference in &object.references {
            let users = by_reference.entry(reference).or_default();
            users.push(&object.store_path);
        }
    }
    let mut found = BTreeSet::new();
    let mut pending = vec![path];
    while let Some(path) = pending.pop() {
        if found.insert(path.to_owned()) {
            pending.extend(by_reference.get(path).into_iter().flatten());
        }
    }
    found
}

impl Expected {
    /// For `closure`, of which the `root` output was asked for itself.
    pub(crate) fn new(closure: &FlakeClosure, root: Option<&str>) -> Self {
        let mut nars = BTreeMap::new();
        for (drv, derivation) in &closure.derivations {
            let output = &derivation.json["outputs"]["out"];
            if output["method"] == "nar"
                && let Some(hash) = output["hash"].as_str()
                && let Some(hash) = hash.strip_prefix("sha256-")
                // An invalid pin is reported where the derivation is used.
                && let Ok(digest) = BASE64_STANDARD.decode(hash)
                && let Ok(digest) = digest.try_into()
                && let Some(path) = derivation.outputs.get("out")
            {
                let drv = drv.clone();
                nars.entry(path.clone()).or_insert(NarPin { drv, digest });
            }
        }
        // The caller refuses a closure without its own derivation.
        let selected = closure.derivations.get(&closure.drv_path);
        let root = selected
            .filter(|selected| is_fixed_json(&selected.json))
            .and_then(|selected| selected.outputs.get(root?))
            .map(|path| (path.clone(), closure.drv_path.clone()));
        Self {
            imported: closure.imported_outputs.clone(),
            nars,
            root,
        }
    }

    /// Check all of a signed closure before any of its archives is requested.
    pub(crate) fn check(&self, selected: &[CachedObject]) -> Result<(), Refusal> {
        super::check_imports(&self.imported, selected)?;
        let wrong = selected.iter().find_map(|CachedObject { object, .. }| {
            let pin = self.nars.get(&object.store_path)?;
            (!pin.accepts(&object.nar_hash)).then(|| (object, pin.refused(&object.nar_hash)))
        });
        if let Some((object, error)) = wrong {
            return Err(Refusal {
                users: users(selected, &object.store_path),
                error,
            });
        }
        for CachedObject { object, .. } in selected {
            if let Some((_, drv)) = self.root.as_ref().filter(|(p, _)| *p == object.store_path)
                && !object.references.is_empty()
            {
                return Err(refused(drv, "a fixed output can't have references").into());
            }
        }
        Ok(())
    }

    /// Whether [Self::check] compares the NAR hash of `path`.
    pub(super) fn is_nar_pin(&self, path: &str) -> bool {
        self.nars.contains_key(path)
    }

    /// Why `narinfo`, which need not be signed, can't be used for `path`.
    pub(crate) fn refuse(&self, path: &str, narinfo: &str) -> Option<String> {
        let pin = self.nars.get(path)?;
        let mut lines = narinfo.lines();
        // Without a hash, the installer refuses it.
        let nar_hash = lines.find_map(|line| line.strip_prefix("NarHash: "))?;
        (!pin.accepts(nar_hash)).then(|| pin.refused(nar_hash).to_string())
    }

    /// Whether what the cache has for `path` needs a wrong fixed output, so that the plan
    /// builds it. Any other problem is left to the plan.
    #[cfg(target_os = "linux")]
    pub(crate) fn refuse_closure<R: io::Read>(
        &self,
        client: &Client,
        path: &str,
        mut fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> bool {
        let caches = &mut [CacheSource::new(client, &mut fetch)];
        Client::resolve_from_caches(path, caches)
            .is_ok_and(|closure| matches!(self.check(&closure), Err(r) if !r.users.is_empty()))
    }

    /// A client that checks the output that was asked for before it is in the store, if
    /// [Self::check] does not already do so.
    pub(crate) fn client(&self, closure: &FlakeClosure, client: &Client) -> Client {
        let client = client.clone();
        let Some((path, drv)) = &self.root else {
            return client;
        };
        if self.nars.contains_key(path) {
            return client;
        }
        let (path, drv) = (path.clone(), drv.clone());
        let json = closure.derivations[&drv].json.to_string();
        client.with_tree_check(move |object, tree| {
            if object != path {
                return Ok(());
            }
            check_signed(base(&drv), &json, &path, tree).map_err(|err| {
                io::Error::other(match err {
                    BuildError::Fixed { reason, .. } => refused(&drv, &reason),
                    err => err,
                })
            })
        })
    }
}

/// The error of [Expected::client]'s check, if that is why an install failed.
pub(crate) fn unwrap_refused(err: BuildError) -> BuildError {
    match err {
        BuildError::Cache(jdix_store::Error::Store { path, source }) => {
            match source.downcast::<BuildError>() {
                Ok(err) => err,
                Err(source) => BuildError::Cache(jdix_store::Error::Store { path, source }),
            }
        }
        err => err,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::derivation::store::nix32;

    #[test]
    fn a_nar_pin_accepts_both_forms_of_its_hash() {
        let digest = [7; 32];
        let drv = "/nix/store/00000000000000000000000000000000-a.drv".to_owned();
        let pin = NarPin { drv, digest };
        assert!(pin.accepts(&nix32(&digest)));
        assert!(pin.accepts(&format!("sha256:{}", hex::encode(digest))));
        assert!(!pin.accepts(&nix32(&[8; 32])));
        assert!(!pin.accepts(&hex::encode(digest)));
        let other = format!("sha256-{}", BASE64_STANDARD.encode([8; 32]));
        for (hash, shown) in [
            (nix32(&[8; 32]), &*other),
            ("sha256:\u{1b}[31m".to_owned(), "an invalid hash"),
            (format!("sha256:{}", "0".repeat(65)), "an invalid hash"),
        ] {
            let error = pin.refused(&hash).to_string();
            assert!(error.ends_with(&format!("metadata has {shown}")), "{error}");
        }
    }
}
