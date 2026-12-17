//! Offline group resolution against one caller-provided Conda channel snapshot.
//! The caller owns channel configuration and supplies the target's virtual packages.
//! No host detection, network access or package execution occurs here.
#![forbid(unsafe_code)]

use mise_pkg_core::{Availability, PackageRequest};
use rattler_conda_types::{
    GenericVirtualPackage, MatchSpec, MatchSpecCondition, PackageName, PackageNameMatcher,
    ParseMatchSpecOptions, ParseStrictness, RepoDataRecord, RepodataRevision, Subdir, VersionSpec,
    package::DistArchiveType,
};
use rattler_solve::{SolveError, SolverImpl, SolverTask, resolvo::Solver};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use thiserror::Error;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GroupLock {
    pub platform: Subdir,
    pub virtual_packages: Vec<GenericVirtualPackage>,
    /// Full dependency closure in normalized name order, excluding virtual packages.
    pub packages: Vec<LockedPackage>,
}

/// Content identity within the configured channel. Resolve the archive against
/// that channel at fetch time and verify its bytes against the full SHA-256.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LockedPackage {
    pub name: String,
    pub version: String,
    pub build: String,
    pub subdir: String,
    pub filename: String,
    pub sha256: String,
    /// SHA-256 of the JSON tuple (depends, constrains, extra_depends).
    pub dependencies_sha256: String,
}

#[derive(Debug, Error)]
pub enum Error {
    #[error("expected a nonempty group of concrete Conda names and version expressions")]
    InvalidRequest,
    #[error("expected distinct virtual packages with names beginning with __")]
    InvalidVirtualPackage,
    #[error("expected a single Conda channel with unambiguous archive identities")]
    InvalidSnapshot,
    #[error("invalid dependency in Conda snapshot")]
    InvalidDependency,
    #[error("selected archive has an invalid identity or missing SHA-256")]
    InvalidArchive,
    #[error("Conda solver failed")]
    Solve(#[source] SolveError),
    #[error("the locked Conda closure cannot be reproduced")]
    LockMismatch,
}

fn spec(request: &PackageRequest) -> Result<MatchSpec, Error> {
    let name: PackageName = request.name.parse().map_err(|_| Error::InvalidRequest)?;
    if request.name.is_empty() || name.as_normalized().starts_with("__") {
        return Err(Error::InvalidRequest);
    }
    let version = VersionSpec::from_str(&request.version, ParseStrictness::Strict)
        .map_err(|_| Error::InvalidRequest)?;
    Ok(MatchSpec {
        name: PackageNameMatcher::Exact(name),
        version: Some(version),
        ..Default::default()
    })
}

fn lockable(record: &RepoDataRecord) -> bool {
    let package = &record.package_record;
    let id = &record.identifier.identifier;
    package.sha256.is_some()
        && matches!(record.identifier.archive_type, DistArchiveType::Conda(_))
        && safe_component(&id.name)
        && id.name == package.name.as_source()
        && id.version == package.version.to_string()
        && id.build_string == package.build.as_str()
        && safe_component(&id.build_string)
}

// Keep raw match specs, which may include credentials, out of the lock.
fn dependencies_sha256(
    depends: &[String],
    constrains: &[String],
    extras: &std::collections::BTreeMap<String, Vec<String>>,
) -> Result<String, Error> {
    let rules =
        serde_json::to_vec(&(depends, constrains, extras)).map_err(|_| Error::InvalidDependency)?;
    Ok(hex::encode(Sha256::digest(rules)))
}

fn locked(record: &RepoDataRecord) -> Result<LockedPackage, Error> {
    let package = &record.package_record;
    let id = &record.identifier.identifier;
    Ok(LockedPackage {
        dependencies_sha256: dependencies_sha256(
            &package.depends,
            &package.constrains,
            &package.extra_depends,
        )?,
        name: package.name.as_normalized().to_owned(),
        version: id.version.clone(),
        build: id.build_string.clone(),
        subdir: package.subdir.clone(),
        filename: record.identifier.to_file_name(),
        sha256: hex::encode(package.sha256.ok_or(Error::InvalidArchive)?),
    })
}

fn safe_component(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b))
}

/// Solve all roots together. Versions use Conda version expressions (e.g. `*`
/// or `>=1,<2`), never channel qualifiers or arbitrary match-spec attributes.
/// Supply the complete candidate set, including transitive dependencies. Only
/// incompatible groups and unsupported output selections permit provider fallback.
pub fn solve_group(
    requests: &[PackageRequest],
    platform: Subdir,
    virtual_packages: &[GenericVirtualPackage],
    records: &[RepoDataRecord],
) -> Result<Availability<GroupLock>, Error> {
    solve(requests, platform, virtual_packages, records.iter())
}

impl GroupLock {
    /// Check a previously selected closure against the current requests and target.
    /// A newer candidate cannot displace a locked archive. Missing archives,
    /// changed hashes and changed dependency rules are hard errors throughout
    /// the closure. This checks metadata only.
    pub fn verify(
        &self,
        requests: &[PackageRequest],
        platform: Subdir,
        virtual_packages: &[GenericVirtualPackage],
        records: &[RepoDataRecord],
    ) -> Result<(), Error> {
        let archives: std::collections::HashSet<_> = self
            .packages
            .iter()
            .map(|p| (p.subdir.as_str(), p.filename.as_str()))
            .collect();
        let candidates = records.iter().filter(|r| {
            archives.contains(&(
                r.package_record.subdir.as_str(),
                r.identifier.to_file_name().as_str(),
            ))
        });
        match solve(requests, platform, virtual_packages, candidates)? {
            Availability::Available(actual) if actual == *self => Ok(()),
            _ => Err(Error::LockMismatch),
        }
    }
}

fn solve<'a>(
    requests: &[PackageRequest],
    platform: Subdir,
    virtual_packages: &[GenericVirtualPackage],
    records: impl Iterator<Item = &'a RepoDataRecord>,
) -> Result<Availability<GroupLock>, Error> {
    if requests.is_empty() {
        return Err(Error::InvalidRequest);
    }
    let mut specs = requests.iter().map(spec).collect::<Result<Vec<_>, _>>()?;
    if requests.iter().any(|r| !r.outputs.is_empty()) {
        return Ok(Availability::Unsupported(
            "Conda has no named outputs".into(),
        ));
    }
    specs.sort_by_cached_key(ToString::to_string);
    let mut virtual_packages = virtual_packages.to_vec();
    virtual_packages.sort();
    if virtual_packages.iter().any(|p| {
        !p.name.as_normalized().starts_with("__")
            || (!p.build_string.as_str().is_empty() && !safe_component(p.build_string.as_str()))
    }) || virtual_packages
        .windows(2)
        .any(|pair| pair[0].name == pair[1].name)
    {
        return Err(Error::InvalidVirtualPackage);
    }

    let mut available: Vec<_> = records
        .filter(|r| {
            let subdir = &r.package_record.subdir;
            subdir == platform.as_str() || subdir == "noarch"
        })
        .collect();
    available.sort_unstable_by_key(|r| (&r.package_record.subdir, &r.identifier));
    if available
        .iter()
        .any(|r| r.package_record.name.as_normalized().starts_with("__"))
        || available.windows(2).any(|pair| {
            pair[0].channel != pair[1].channel
                || (pair[0].package_record.subdir == pair[1].package_record.subdir
                    && pair[0].identifier == pair[1].identifier
                    && pair[0] != pair[1])
        })
    {
        return Err(Error::InvalidSnapshot);
    }
    available.dedup();
    let prepared = available
        .iter()
        .copied()
        .map(prepare)
        .collect::<Result<Vec<_>, _>>()?;
    let candidates: Vec<_> = prepared
        .iter()
        .map(Cow::as_ref)
        .filter(|r| lockable(r))
        .collect();
    let skipped = candidates.len() != available.len();
    let result = match resolve(&specs, &virtual_packages, candidates) {
        Ok(result) => result,
        Err(SolveError::Unsolvable(reasons)) => {
            // Distinguish a genuine incompatibility from a solution that
            // requires an unverifiable archive. Only the former permits fallback.
            if skipped {
                match resolve(
                    &specs,
                    &virtual_packages,
                    prepared.iter().map(Cow::as_ref).collect(),
                ) {
                    Ok(_) => return Err(Error::InvalidArchive),
                    Err(SolveError::Unsolvable(_)) => {}
                    Err(error) => return Err(Error::Solve(error)),
                }
            }
            return Ok(Availability::Unsupported(reasons.join("\n")));
        }
        Err(error) => return Err(Error::Solve(error)),
    };
    // Hash the original rules, never the solver-specific translation.
    let mut packages = result
        .iter()
        .map(|r| {
            let index = available
                .binary_search_by_key(&(&r.package_record.subdir, &r.identifier), |item| {
                    (&item.package_record.subdir, &item.identifier)
                })
                .map_err(|_| Error::InvalidSnapshot)?;
            locked(available[index])
        })
        .collect::<Result<Vec<_>, _>>()?;
    packages.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    Ok(Availability::Available(GroupLock {
        platform,
        virtual_packages,
        packages,
    }))
}

fn resolve(
    specs: &[MatchSpec],
    virtual_packages: &[GenericVirtualPackage],
    available: Vec<&RepoDataRecord>,
) -> Result<Vec<RepoDataRecord>, SolveError> {
    // Rattler deduplicates filenames within each repodata index. Keep the
    // target and noarch indices separate, even when their filenames overlap.
    let (native, portable): (Vec<_>, Vec<_>) = available
        .into_iter()
        .partition(|r| r.package_record.subdir != "noarch");
    let mut task: SolverTask<_> = [native, portable].into_iter().collect();
    task.specs = specs.to_vec();
    task.virtual_packages = virtual_packages.to_vec();
    Ok(Solver.solve(task)?.records)
}

// Resolvo silently ignores source selectors and treats malformed dependencies
// as unusable candidates. Neither should allow a different package or provider.
fn dependency(rule: &str) -> Result<MatchSpec, Error> {
    let options = ParseMatchSpecOptions::lenient().with_repodata_revision(RepodataRevision::V3);
    let spec = MatchSpec::from_str(rule, options).map_err(|_| Error::InvalidDependency)?;
    validate_spec(&spec)?;
    Ok(spec)
}

fn validate_spec(spec: &MatchSpec) -> Result<(), Error> {
    if spec.channel.is_some()
        || spec.subdir.is_some()
        || spec.file_name.is_some()
        || spec.url.is_some()
        || spec.namespace.is_some()
        || spec.name.as_exact().is_none()
    {
        return Err(Error::InvalidDependency);
    }
    fn validate_condition(condition: &MatchSpecCondition) -> Result<(), Error> {
        match condition {
            MatchSpecCondition::MatchSpec(inner) => validate_spec(inner),
            MatchSpecCondition::And(a, b) | MatchSpecCondition::Or(a, b) => {
                validate_condition(a)?;
                validate_condition(b)
            }
        }
    }
    if let Some(condition) = &spec.condition {
        validate_condition(condition)?;
    }
    Ok(())
}

fn prepare(record: &RepoDataRecord) -> Result<Cow<'_, RepoDataRecord>, Error> {
    let package = &record.package_record;
    for rule in package
        .depends
        .iter()
        .chain(package.extra_depends.values().flatten())
    {
        dependency(rule)?;
    }
    let mut prepared = Cow::Borrowed(record);
    for (index, rule) in package.constrains.iter().enumerate().rev() {
        let mut constraint = dependency(rule)?;
        if let Some(condition) = constraint.condition.take() {
            // Resolvo supports conditions on dependencies but ignores them on
            // constraints. Require the constraint only if its target is also
            // selected, so a constraint can never pull in an absent package.
            let present = MatchSpecCondition::MatchSpec(Box::new(MatchSpec {
                name: constraint.name.clone(),
                ..Default::default()
            }));
            constraint.condition = Some(MatchSpecCondition::And(
                Box::new(condition),
                Box::new(present),
            ));
            let translated = constraint
                .to_canonical_string()
                .map_err(|_| Error::InvalidDependency)?;
            if dependency(&translated)? != constraint {
                return Err(Error::InvalidDependency);
            }
            let rewritten = &mut prepared.to_mut().package_record;
            rewritten.constrains.remove(index);
            rewritten.depends.push(translated);
        }
    }
    Ok(prepared)
}

#[cfg(unix)]
mod materialize;
#[cfg(all(unix, feature = "fuzzing"))]
#[doc(hidden)]
pub use materialize::fuzzing;
#[cfg(unix)]
pub use materialize::{InstalledGroup, MaterializeError};
