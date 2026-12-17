use super::manifest::{Role, requires_newer_glibc, valid_version, verify_metadata};
use crate::{Bottle, GroupLock, Index, LockedBottle, invalid};
use mise_pkg_core::{Availability, PackageRequest};
use std::io;

const TAG: &str = "x86_64_linux";

/// An OCI image index and its independently trusted SHA-256. The digest
/// must not be derived from unverified bytes or an untrusted project lock.
#[derive(Clone, Copy)]
pub struct PinnedManifest<'a> {
    pub sha256: &'a str,
    pub bytes: &'a [u8],
}

impl Index {
    /// Lock a leaf or one direct dependency and its consumer, without archives.
    /// Supply a trusted formula snapshot and pinned manifests for a Core 2 or
    /// newer x86-64 Linux target. The caller owns caching and authentication.
    /// Metadata verification cannot guarantee that the archives contain
    /// supported libraries. Installation still checks hashes, paths and ELF.
    /// A pinned manifest whose bottle needs a newer glibc than `glibc` makes
    /// the group unsupported. Every other manifest failure is an error.
    pub fn lock_linux_x86_64<'a>(
        &self,
        requests: &[PackageRequest],
        glibc: (u32, u32),
        manifest: impl FnMut(&Bottle) -> io::Result<PinnedManifest<'a>>,
    ) -> io::Result<Availability<GroupLock>> {
        let plan = match self.plan(TAG, requests)? {
            Availability::Available(plan) => plan,
            Availability::Unsupported(reason) => return Ok(Availability::Unsupported(reason)),
        };
        if !supported(&plan) {
            return Ok(Availability::Unsupported(
                "expected one unrevisioned, unrebuilt bottle or a direct dependency pair".into(),
            ));
        }
        match pin(&plan, glibc, manifest) {
            Ok(lock) => Ok(Availability::Available(lock)),
            Err(err) if requires_newer_glibc(&err) => {
                Ok(Availability::Unsupported(err.to_string()))
            }
            Err(err) => Err(err),
        }
    }
}

impl GroupLock {
    /// Reproduce the complete group from trusted metadata and current requests.
    /// Use the original cached formula snapshot if upstream stable versions have
    /// advanced. A missing or incompatible pin is an error, never a fresh solve.
    /// Only the returned dependency-first plan supplies URLs for installation.
    pub fn verify_linux_x86_64<'a>(
        &self,
        index: &Index,
        requests: &[PackageRequest],
        glibc: (u32, u32),
        manifest: impl FnMut(&Bottle) -> io::Result<PinnedManifest<'a>>,
    ) -> io::Result<Vec<Bottle>> {
        let Availability::Available(plan) = index.plan(TAG, requests)? else {
            return Err(invalid("locked Homebrew group unavailable"));
        };
        if self.tag != TAG || !supported(&plan) || pin(&plan, glibc, manifest)? != *self {
            return Err(invalid("locked Homebrew group mismatch"));
        }
        Ok(plan)
    }
}

fn supported(plan: &[Bottle]) -> bool {
    let linked = match plan {
        [_] => true,
        [dep, root] => root.dependencies.as_slice() == std::slice::from_ref(&dep.name),
        _ => false,
    };
    linked && plan.iter().all(|b| b.revision == 0 && b.rebuild == 0)
}

fn pin<'a>(
    plan: &[Bottle],
    glibc: (u32, u32),
    mut manifest: impl FnMut(&Bottle) -> io::Result<PinnedManifest<'a>>,
) -> io::Result<GroupLock> {
    if plan.iter().any(|b| !valid_version(&b.version)) {
        return Err(invalid("invalid Homebrew bottle version"));
    }
    let mut bottles = Vec::with_capacity(plan.len());
    // Check every bottle before reporting a newer glibc, so the target
    // mismatch is the only reason a fresh lock can be unsupported.
    let mut newer_glibc = None;
    for (i, bottle) in plan.iter().enumerate() {
        let role = if plan.len() == 1 {
            Role::Single
        } else if i == 0 {
            Role::Dependency
        } else {
            Role::Consumer(&plan[0])
        };
        let input = manifest(bottle)?;
        match verify_metadata(bottle, input.sha256, input.bytes, glibc, role) {
            Err(err) if requires_newer_glibc(&err) => {
                newer_glibc.get_or_insert(err);
                continue;
            }
            result => result?,
        };
        bottles.push(LockedBottle {
            name: bottle.name.clone(),
            version: bottle.version.clone(),
            cellar: bottle.cellar,
            sha256: bottle.sha256.clone(),
            manifest_sha256: input.sha256.to_owned(),
        });
    }
    if let Some(err) = newer_glibc {
        return Err(err);
    }
    Ok(GroupLock {
        tag: TAG.into(),
        bottles,
    })
}
