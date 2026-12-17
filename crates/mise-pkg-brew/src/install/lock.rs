use super::manifest::{Role, requires_newer_glibc, valid_version, verify_metadata};
use crate::{Bottle, GroupLock, Index, LockedBottle, Target, invalid};
use mise_pkg_core::{Availability, PackageRequest};
use std::io;

/// An OCI image index and its independently trusted SHA-256. The digest
/// must not be derived from unverified bytes or an untrusted project lock.
#[derive(Clone, Copy)]
pub struct PinnedManifest<'a> {
    pub sha256: &'a str,
    pub bytes: &'a [u8],
}

impl Index {
    /// Lock up to four independent libraries or a direct dependency pair
    /// without archives. Supply a trusted formula snapshot and pinned manifests
    /// for the target. The caller owns caching and authentication.
    /// Metadata verification cannot guarantee that the archives contain
    /// supported libraries. Installation still checks hashes, paths and binaries.
    /// A pinned manifest whose bottle needs a newer glibc than the target makes
    /// the group unsupported. Every other manifest failure is an error.
    pub fn lock<'a>(
        &self,
        requests: &[PackageRequest],
        target: Target,
        manifest: impl FnMut(&Bottle) -> io::Result<PinnedManifest<'a>>,
    ) -> io::Result<Availability<GroupLock>> {
        let plan = match self.plan_for(target, requests)? {
            Availability::Available(plan) => plan,
            Availability::Unsupported(reason) => return Ok(Availability::Unsupported(reason)),
        };
        if !supported(&plan) {
            return Ok(Availability::Unsupported(
                "expected 1-4 independent bottles or a direct dependency pair without revisions or rebuilds".into(),
            ));
        }
        Ok(match pin(&plan, target, manifest)? {
            Ok(lock) => Availability::Available(lock),
            Err(newer_glibc) => Availability::Unsupported(newer_glibc.to_string()),
        })
    }
}

impl GroupLock {
    /// Reproduce the complete group from trusted metadata and current requests.
    /// Use the original cached formula snapshot if upstream stable versions have
    /// advanced. A missing or incompatible pin is an error, never a fresh solve.
    /// Only the returned dependency-first plan supplies URLs for installation.
    pub fn verify<'a>(
        &self,
        index: &Index,
        requests: &[PackageRequest],
        target: Target,
        manifest: impl FnMut(&Bottle) -> io::Result<PinnedManifest<'a>>,
    ) -> io::Result<Vec<Bottle>> {
        let Availability::Available(plan) = index.plan_for(target, requests)? else {
            return Err(invalid("locked Homebrew group unavailable"));
        };
        if target.tag().as_ref() != Some(&self.tag)
            || !supported(&plan)
            || pin(&plan, target, manifest)?? != *self
        {
            return Err(invalid("locked Homebrew group mismatch"));
        }
        Ok(plan)
    }

    /// Whether this lock's bottles are exactly those the trusted index plans
    /// for the requests on the lock's own tag, without fetching manifests.
    /// Use it to tell a lock made for another target from a corrupt one.
    /// False for an unknown tag, and also when the index has moved on since
    /// locking. Matching here is no substitute for [GroupLock::verify].
    pub fn agrees_with_index(
        &self,
        index: &Index,
        requests: &[PackageRequest],
    ) -> io::Result<bool> {
        let Some(tags) = crate::tag_bottle_tags(&self.tag) else {
            return Ok(false);
        };
        let Availability::Available(plan) = index.plan_tags(&self.tag, &tags, requests)? else {
            return Ok(false);
        };
        Ok(supported(&plan)
            && plan.len() == self.bottles.len()
            && plan.iter().zip(&self.bottles).all(|(bottle, locked)| {
                bottle.name == locked.name
                    && bottle.version == locked.version
                    && bottle.cellar == locked.cellar
                    && bottle.sha256 == locked.sha256
            }))
    }
}

fn supported(plan: &[Bottle]) -> bool {
    // Four 128 MiB expanded inputs fit the existing 512 MiB receipt budget.
    if !(1..=4).contains(&plan.len()) || plan.iter().any(|b| b.revision != 0 || b.rebuild != 0) {
        return false;
    }
    plan.iter().all(|b| b.dependencies.is_empty())
        || matches!(plan, [dep, root] if dep.dependencies.is_empty()
            && root.dependencies.as_slice() == std::slice::from_ref(&dep.name))
}

/// Pin every bottle's manifest. The inner error is the target verdict: every
/// manifest is authentic and valid, but one needs a newer glibc. Errors from
/// the lookup itself are always outer errors, whatever they carry.
fn pin<'a>(
    plan: &[Bottle],
    target: Target,
    mut manifest: impl FnMut(&Bottle) -> io::Result<PinnedManifest<'a>>,
) -> io::Result<Result<GroupLock, io::Error>> {
    if plan.iter().any(|b| !valid_version(&b.version)) {
        return Err(invalid("invalid Homebrew bottle version"));
    }
    let mut bottles = Vec::with_capacity(plan.len());
    // Check every bottle before reporting a newer glibc, so the target
    // mismatch is the only reason a fresh lock can be unsupported.
    let mut newer_glibc = None;
    for (i, bottle) in plan.iter().enumerate() {
        let role = match plan {
            [dep, root] if !root.dependencies.is_empty() => {
                if i == 0 {
                    Role::Dependency
                } else {
                    Role::Consumer(dep)
                }
            }
            _ => Role::Single,
        };
        let input = manifest(bottle)?;
        match verify_metadata(bottle, input.sha256, input.bytes, target, role) {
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
        return Ok(Err(err));
    }
    let tag = target
        .tag()
        .ok_or_else(|| invalid("no Homebrew bottle tag for target"))?;
    Ok(Ok(GroupLock { tag, bottles }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lookup_error_is_never_the_glibc_verdict() {
        let sha256 = "0".repeat(64);
        let formula = format!(
            r#"[{{"name":"zlib","versions":{{"stable":"1.4"}},"revision":0,"disabled":false,
            "post_install_defined":false,"dependencies":[],"uses_from_macos":[],"aliases":[],
            "bottle":{{"stable":{{"rebuild":0,"files":{{"x86_64_linux":{{"cellar":":any",
            "url":"https://ghcr.io/v2/homebrew/core/zlib/blobs/sha256:{sha256}",
            "sha256":"{sha256}"}}}}}}}}}}]"#
        );
        let index = Index::from_reader(formula.as_bytes()).unwrap();
        let request = PackageRequest {
            name: "zlib".into(),
            version: "*".into(),
            outputs: vec![],
        };
        // A callback may forward the marker from another verification. That
        // is a lookup failure, not this candidate's target verdict.
        let err = index
            .lock(&[request], Target::LinuxX86_64 { glibc: (2, 39) }, |_| {
                Err(super::super::manifest::newer_glibc((2, 40)))
            })
            .unwrap_err();
        assert!(requires_newer_glibc(&err));
    }
}
