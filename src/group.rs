//! Choose one provider for a whole package group, lock it and install it.
//!
//! [lock] applies a [GroupPolicy] to the configured [Sources]: it replays a
//! compatible [GroupLock] after verifying its pins, or solves the group with
//! each eligible provider in order. [install] verifies the lock again and
//! installs it into a fresh private directory, returning the native search
//! paths for the installed packages.
//!
//! A provider without a configured source is skipped as unsupported. A
//! verification, network or installation failure stops the whole operation
//! and never falls back to another provider.
//!
//! Each provider keeps its own version semantics:
//!
//! - Nix needs an exact catalog version. The request name is both the catalog
//!   tool and the package attribute. Without named outputs it installs `bin`
//!   when the catalog has one and `out` otherwise, like Nix's default.
//! - Homebrew accepts `*`, `latest` or the exact stable version and currently
//!   locks one library or a library with its direct dependency.
//!   Apple silicon groups install only on macOS.
//! - Conda accepts Conda version expressions such as `>=1,<2`.

use crate::nix::{self, catalog};
#[cfg(feature = "brew")]
use jdix_brew as brew;
#[cfg(feature = "conda")]
use jdix_conda as conda;
use jdix_core::{Availability, PackageEnvironment, PackageRequest, Provider, Selection};
pub use jdix_core::{GroupPolicy, SelectionReason};
#[cfg(feature = "conda")]
pub use rattler_conda_types::{GenericVirtualPackage, RepoDataRecord, Subdir};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
#[cfg(any(feature = "brew", feature = "conda"))]
use std::path::PathBuf;

/// A portable lock for one group. It holds upstream identities only and
/// never local paths. Store it with the project and pass it back to [lock].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupLock {
    /// The exact requests that produced the pins. Any change, including the
    /// order, makes the lock incompatible and requires a fresh solve.
    pub requests: Vec<PackageRequest>,
    pub pins: Pins,
}

/// Opaque placeholder for pins belonging to a provider whose Cargo feature is
/// disabled. Deserializing a saved lock for a disabled provider succeeds so
/// [lock] can ignore it for another explicit provider or changed requests,
/// while replaying, installing, or re-serializing it fails closed.
#[cfg(not(all(feature = "brew", feature = "conda")))]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DisabledPins(());

#[cfg(not(all(feature = "brew", feature = "conda")))]
impl<'de> Deserialize<'de> for DisabledPins {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        serde::de::IgnoredAny::deserialize(deserializer)?;
        Ok(Self(()))
    }
}

#[cfg(not(all(feature = "brew", feature = "conda")))]
impl Serialize for DisabledPins {
    fn serialize<S: serde::Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
        Err(serde::ser::Error::custom(
            "cannot serialize a lock for a provider that is disabled at compile time",
        ))
    }
}

/// Provider-specific pins for the whole group.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "provider", content = "lock", rename_all = "lowercase")]
pub enum Pins {
    /// One signed catalog record per requested output, in request order.
    Nix(Vec<catalog::InstallRecord>),
    #[cfg(feature = "brew")]
    Brew(brew::GroupLock),
    #[cfg(not(feature = "brew"))]
    Brew(DisabledPins),
    #[cfg(feature = "conda")]
    Conda(conda::GroupLock),
    #[cfg(not(feature = "conda"))]
    Conda(DisabledPins),
}

impl Pins {
    #[must_use]
    pub fn provider(&self) -> Provider {
        match self {
            Self::Nix(_) => Provider::Nix,
            Self::Brew(_) => Provider::Brew,
            Self::Conda(_) => Provider::Conda,
        }
    }
}

/// Trusted metadata for each provider the caller enables. The caller
/// authenticates and refreshes these sources. Leave a provider unset to make
/// it unsupported for every group.
#[derive(Default)]
pub struct Sources<'a> {
    pub nix: Option<NixSource<'a>>,
    #[cfg(feature = "brew")]
    pub brew: Option<BrewSource<'a>>,
    #[cfg(feature = "conda")]
    pub conda: Option<CondaSource<'a>>,
}

pub struct NixSource<'a> {
    /// The Nix system to install for, such as `x86_64-linux`.
    pub system: &'a str,
    /// Verified catalog shards for that system, keyed by tool name.
    pub shards: &'a HashMap<String, catalog::Shard>,
    /// The binary cache trust anchor.
    pub client: &'a nix::Client,
    /// The private store of verified upstream objects. It is reused across
    /// installations and must be disjoint from every installation root. See
    /// [nix::install] for its requirements.
    pub store: &'a Path,
}

#[cfg(feature = "brew")]
pub struct BrewSource<'a> {
    /// A trusted formula snapshot. Keep the snapshot used to lock a group
    /// for later replays: newer stable versions make the old lock unavailable.
    pub index: &'a brew::Index,
    /// The platform to lock and install for. No host detection occurs.
    pub target: brew::Target,
    /// The raw OCI image index for a bottle and its independently trusted
    /// SHA-256. Never derive the digest from the bytes or a project lock.
    pub manifest: &'a dyn Fn(&brew::Bottle) -> io::Result<brew::PinnedManifest<'a>>,
}

#[cfg(feature = "conda")]
pub struct CondaSource<'a> {
    pub platform: Subdir,
    /// The target's virtual packages. No host detection occurs.
    pub virtual_packages: &'a [GenericVirtualPackage],
    /// The complete candidate set of one channel snapshot, including
    /// transitive dependencies.
    pub records: &'a [RepoDataRecord],
}

/// Supplies artifact bytes during [install]. Implement the methods for the
/// providers you enable. The defaults fail, which stops the installation.
pub trait Artifacts {
    /// Read a Nix binary cache file by its key relative to the trusted cache
    /// origin. Keys name `.narinfo` files and the NAR files they reference.
    fn nix(&mut self, key: &str) -> io::Result<Box<dyn Read>> {
        Err(missing_artifacts(Provider::Nix, key))
    }

    /// Read the gzipped bottle tarball. Its SHA-256 is checked before use, and
    /// at most [`brew::MAX_ARCHIVE`] bytes are read before it is refused.
    #[cfg(feature = "brew")]
    fn brew(&mut self, bottle: &brew::Bottle) -> io::Result<Box<dyn Read>> {
        Err(missing_artifacts(Provider::Brew, &bottle.name))
    }

    /// Return the archive bytes for a locked package from the configured
    /// channel. Its SHA-256 is checked before use.
    #[cfg(feature = "conda")]
    fn conda(&mut self, package: &conda::LockedPackage) -> io::Result<Vec<u8>> {
        Err(missing_artifacts(Provider::Conda, &package.filename))
    }
}

fn missing_artifacts(provider: Provider, name: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!("no {provider:?} artifacts available for {name}"),
    )
}

/// A completed installation. Keep it in trusted local state and never
/// serialize its paths into a portable lock.
#[derive(Debug)]
pub struct Installed {
    /// Native search paths for the installed packages. Before building
    /// against them, check discovery as each provider documents.
    pub environment: PackageEnvironment,
    pub local: Local,
}

/// Provider-specific local results.
#[derive(Debug)]
pub enum Local {
    /// One relocated closure per requested output, in lock order. The first
    /// object in each report is the requested output.
    Nix(Vec<nix::Report>),
    /// Keep the receipt digest separately from the prefix and pass both to
    /// [brew::GroupLock::validate] to check the installation later.
    #[cfg(feature = "brew")]
    Brew {
        prefix: PathBuf,
        receipt_sha256: String,
    },
    #[cfg(feature = "conda")]
    Conda { prefix: PathBuf },
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("the lock uses {0:?}, which has no configured source")]
    MissingSource(Provider),
    #[error("the lock does not match its {0:?} source")]
    LockMismatch(Provider),
    #[error("expected at least one package in the group")]
    EmptyGroup,
    #[error(transparent)]
    NixCatalog(#[from] catalog::SelectError),
    #[error(transparent)]
    NixInstall(#[from] nix::InstallError),
    #[cfg(feature = "brew")]
    #[error("Homebrew group failed")]
    Brew(#[source] io::Error),
    #[cfg(feature = "conda")]
    #[error(transparent)]
    Conda(#[from] conda::Error),
    #[cfg(feature = "conda")]
    #[error(transparent)]
    CondaInstall(#[from] conda::MaterializeError),
    #[error("cannot prepare the group installation")]
    Local(#[source] io::Error),
}

/// Select and lock one provider for the whole group without installing it.
///
/// A `locked` group is reused when its provider is allowed by the policy and
/// its requests and target still match. Its pins are then verified against
/// the current sources, and any mismatch is an error rather than a new
/// solve. Otherwise each candidate provider solves the group in turn.
/// Unconfigured providers and incompatible groups are recorded in
/// [Selection::skipped].
pub fn lock(
    requests: &[PackageRequest],
    policy: &GroupPolicy<'_>,
    locked: Option<GroupLock>,
    sources: &Sources<'_>,
) -> Result<(SelectionReason, Selection<GroupLock>), Error> {
    if requests.is_empty() {
        return Err(Error::EmptyGroup);
    }
    policy.select(
        requests,
        locked.map(|lock| (lock.pins.provider(), lock)),
        |_, requests, lock| compatible(sources, requests, lock),
        |_, _, lock| verify(sources, lock).map(drop),
        |provider| Ok(eligible(sources, provider)),
        |provider, requests| solve(sources, provider, requests),
    )
}

/// Verify the lock against the sources again and install the whole group.
///
/// Supply a fresh, empty, canonical directory with mode `0700` for each
/// attempt. Its parent must be private to the user. On success the root
/// holds a provider-specific layout: one numbered prefix per Nix output
/// plus [NIX_PKG_CONFIG_DIR], one Homebrew prefix or one Conda prefix. On failure, discard the root
/// once no writer is active. Keep the root short and stable: installed
/// files can embed its absolute path, so never move it.
pub fn install(
    lock: &GroupLock,
    sources: &Sources<'_>,
    artifacts: &mut dyn Artifacts,
    root: &Path,
) -> Result<Installed, Error> {
    check_root(root).map_err(Error::Local)?;
    match (verify(sources, lock)?, &lock.pins) {
        (Verified::Nix(outputs), _) => {
            let source = sources
                .nix
                .as_ref()
                .ok_or(Error::MissingSource(Provider::Nix))?;
            // Check every derived prefix first, so a long root publishes nothing.
            for (i, output) in outputs.iter().enumerate() {
                output.check_prefix(&root.join(i.to_string()))?;
            }
            install_nix_outputs(&outputs, root, |output, prefix| {
                output.install(source.client, source.store, prefix, |key| {
                    artifacts.nix(key)
                })
            })
        }
        #[cfg(feature = "brew")]
        (Verified::Brew(plan, manifests), Pins::Brew(pins)) => {
            let source = sources
                .brew
                .as_ref()
                .ok_or(Error::MissingSource(Provider::Brew))?;
            // Refuse the prefix before fetching anything, as the installer would.
            let prefix = root.join("brew");
            brew::check_prefix(&prefix).map_err(Error::Brew)?;
            let archives = plan
                .iter()
                .map(|bottle| Ok((bottle.name.as_str(), read_bottle(artifacts, bottle)?)))
                .collect::<io::Result<HashMap<_, _>>>()
                .map_err(Error::Brew)?;
            let receipt_sha256 = pins
                .install(
                    source.index,
                    &lock.requests,
                    source.target,
                    // The installer verifies the same plan again, in order,
                    // from the manifests verification already obtained.
                    {
                        let mut manifests = manifests.into_iter();
                        move |bottle| {
                            manifests
                                .next()
                                .ok_or_else(|| missing_artifacts(Provider::Brew, &bottle.name))
                        }
                    },
                    |bottle| {
                        archives
                            .get(bottle.name.as_str())
                            .map(Vec::as_slice)
                            .ok_or_else(|| missing_artifacts(Provider::Brew, &bottle.name))
                    },
                    &prefix,
                )
                .map_err(Error::Brew)?;
            // Consumers first, so a requested library precedes its dependency.
            let kegs = plan.iter().rev().map(|b| prefix.join("opt").join(&b.name));
            let environment = jdix_env::from_output_roots(kegs).map_err(Error::Local)?;
            Ok(Installed {
                environment,
                local: Local::Brew {
                    prefix,
                    receipt_sha256,
                },
            })
        }
        #[cfg(feature = "conda")]
        (Verified::Conda, Pins::Conda(pins)) => {
            let source = sources
                .conda
                .as_ref()
                .ok_or(Error::MissingSource(Provider::Conda))?;
            let installed = pins.materialize(
                &lock.requests,
                source.platform,
                source.virtual_packages,
                source.records,
                root,
                |package| artifacts.conda(package),
            )?;
            Ok(Installed {
                environment: installed.environment,
                local: Local::Conda {
                    prefix: installed.prefix,
                },
            })
        }
        #[cfg(any(feature = "brew", feature = "conda"))]
        _ => unreachable!("verification follows the pinned provider"),
    }
}

/// The directory of a Nix group root that holds the group's `.pc` files,
/// with runtime library paths. See [`jdix_env::pkg_config_overlay`],
/// which explains why it isn't named `pkgconfig`.
/// It exists only if the group has `.pc` files that could all be copied,
/// and then [Installed::environment] names it as the group's only
/// pkg-config directory. A caller that rediscovers an installed group uses
/// it, when present, in place of the outputs' own pkg-config directories,
/// and otherwise uses those directories.
pub const NIX_PKG_CONFIG_DIR: &str = "pc";

// Both catalog pins and evaluated outputs install one verified closure per
// output. Their different selection and cache checks stay with each caller.
pub(crate) fn install_nix_outputs<T>(
    outputs: &[T],
    root: &Path,
    mut install: impl FnMut(&T, &Path) -> Result<nix::Report, nix::InstallError>,
) -> Result<Installed, Error> {
    let mut reports = Vec::with_capacity(outputs.len());
    for (i, output) in outputs.iter().enumerate() {
        let prefix = root.join(i.to_string());
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&prefix)
            .map_err(Error::Local)?;
        reports.push(install(output, &prefix)?);
    }
    // A file output has no search directories. Directory outputs may
    // link search directories into their verified closure.
    let mut roots = Vec::with_capacity(reports.len());
    for report in &reports {
        let output = &report.objects[0].path;
        if fs::metadata(output).map_err(Error::Local)?.is_dir() {
            roots.push(output);
        }
    }
    let environment = jdix_env::from_closure_roots(
        roots,
        reports.iter().flat_map(|r| &r.objects).map(|o| &o.path),
    )
    .map_err(Error::Local)?;
    let environment = jdix_env::pkg_config_overlay(&environment, &root.join(NIX_PKG_CONFIG_DIR))
        .map_err(Error::Local)?;
    Ok(Installed {
        environment,
        local: Local::Nix(reports),
    })
}

/// Buffer one bottle, refusing more bytes than any manifest may declare.
#[cfg(feature = "brew")]
fn read_bottle(artifacts: &mut dyn Artifacts, bottle: &brew::Bottle) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    artifacts
        .brew(bottle)?
        .take(brew::MAX_ARCHIVE as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > brew::MAX_ARCHIVE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("oversized Homebrew bottle {}", bottle.name),
        ));
    }
    Ok(bytes)
}

fn check_root(root: &Path) -> io::Result<()> {
    let invalid = |reason| io::Error::new(io::ErrorKind::InvalidInput, reason);
    if !root.is_absolute() || root.canonicalize()? != root {
        return Err(invalid("expected a canonical installation root"));
    }
    if !root.symlink_metadata()?.is_dir() || root.read_dir()?.next().is_some() {
        return Err(invalid("expected an empty installation root"));
    }
    Ok(())
}

fn eligible(sources: &Sources<'_>, provider: Provider) -> Availability<()> {
    let configured = match provider {
        Provider::Nix => sources.nix.is_some(),
        #[cfg(feature = "brew")]
        Provider::Brew => sources.brew.is_some(),
        #[cfg(not(feature = "brew"))]
        Provider::Brew => false,
        #[cfg(feature = "conda")]
        Provider::Conda => sources.conda.is_some(),
        #[cfg(not(feature = "conda"))]
        Provider::Conda => false,
    };
    if configured {
        Availability::Available(())
    } else {
        Availability::Unsupported(format!("no {provider:?} source configured"))
    }
}

fn compatible(
    sources: &Sources<'_>,
    requests: &[PackageRequest],
    lock: &GroupLock,
) -> Result<bool, Error> {
    // Changed requests make any saved lock obsolete, so decide that before
    // requiring its provider's source or checking its records.
    if lock.requests != requests {
        return Ok(false);
    }
    let same_target = match &lock.pins {
        Pins::Nix(records) => {
            let source = sources
                .nix
                .as_ref()
                .ok_or(Error::MissingSource(Provider::Nix))?;
            // A whole lock for another system is a different target. Records
            // that disagree with each other are a broken lock, never a reason
            // to solve again.
            let mut systems = records.iter().map(|r| r.resolution.system.as_str());
            let first = systems.next();
            if systems.any(|system| Some(system) != first) {
                return Err(Error::LockMismatch(Provider::Nix));
            }
            first.is_none_or(|system| system == source.system)
        }
        #[cfg(feature = "brew")]
        Pins::Brew(pins) => {
            let source = sources
                .brew
                .as_ref()
                .ok_or(Error::MissingSource(Provider::Brew))?;
            // Pins for this tag must verify exactly. A lock for another tag
            // is a different target only if its bottles are the ones the
            // index lists for that tag; otherwise it is a broken lock.
            if source.target.tag().as_deref() == Some(pins.tag.as_str()) {
                true
            } else if pins
                .agrees_with_index(source.index, requests)
                .map_err(Error::Brew)?
            {
                false
            } else {
                return Err(Error::LockMismatch(Provider::Brew));
            }
        }
        #[cfg(not(feature = "brew"))]
        Pins::Brew(_) => return Err(Error::MissingSource(Provider::Brew)),
        #[cfg(feature = "conda")]
        Pins::Conda(pins) => {
            let source = sources
                .conda
                .as_ref()
                .ok_or(Error::MissingSource(Provider::Conda))?;
            let mut wanted = source.virtual_packages.to_vec();
            let mut locked = pins.virtual_packages.clone();
            wanted.sort();
            locked.sort();
            pins.platform == source.platform && locked == wanted
        }
        #[cfg(not(feature = "conda"))]
        Pins::Conda(_) => return Err(Error::MissingSource(Provider::Conda)),
    };
    Ok(same_target)
}

enum Verified<'a> {
    Nix(Vec<catalog::Output<'a>>),
    /// The plan and the manifests its verification used, in plan order.
    #[cfg(feature = "brew")]
    Brew(Vec<brew::Bottle>, Vec<brew::PinnedManifest<'a>>),
    #[cfg(feature = "conda")]
    Conda,
}

/// Check every pin against the current sources. A missing or changed pin is
/// an error, never a reason to select something else.
fn verify<'a>(sources: &Sources<'a>, lock: &GroupLock) -> Result<Verified<'a>, Error> {
    // A loaded lock can skip `lock`'s check. Never install an empty group.
    if lock.requests.is_empty() {
        return Err(Error::EmptyGroup);
    }
    match &lock.pins {
        Pins::Nix(records) => {
            let source = sources
                .nix
                .as_ref()
                .ok_or(Error::MissingSource(Provider::Nix))?;
            let mismatch = || Error::LockMismatch(Provider::Nix);
            let mut outputs = Vec::with_capacity(records.len());
            let mut records = records.iter();
            for request in &lock.requests {
                let shard = source.shards.get(&request.name).ok_or_else(mismatch)?;
                for output in nix_outputs(shard, request) {
                    let record = records.next().ok_or_else(mismatch)?;
                    outputs.push(catalog::select_locked(
                        shard,
                        &request.name,
                        source.system,
                        &request.name,
                        &request.version,
                        output,
                        record,
                    )?);
                }
            }
            if records.next().is_some() {
                return Err(mismatch());
            }
            Ok(Verified::Nix(outputs))
        }
        #[cfg(feature = "brew")]
        Pins::Brew(pins) => {
            let source = sources
                .brew
                .as_ref()
                .ok_or(Error::MissingSource(Provider::Brew))?;
            // Keep the manifests, so installation never needs a second lookup.
            let mut manifests = Vec::new();
            let plan = pins
                .verify(source.index, &lock.requests, source.target, |bottle| {
                    let manifest = (source.manifest)(bottle)?;
                    manifests.push(manifest);
                    Ok(manifest)
                })
                .map_err(Error::Brew)?;
            Ok(Verified::Brew(plan, manifests))
        }
        #[cfg(not(feature = "brew"))]
        Pins::Brew(_) => Err(Error::MissingSource(Provider::Brew)),
        #[cfg(feature = "conda")]
        Pins::Conda(pins) => {
            let source = sources
                .conda
                .as_ref()
                .ok_or(Error::MissingSource(Provider::Conda))?;
            pins.verify(
                &lock.requests,
                source.platform,
                source.virtual_packages,
                source.records,
            )?;
            Ok(Verified::Conda)
        }
        #[cfg(not(feature = "conda"))]
        Pins::Conda(_) => Err(Error::MissingSource(Provider::Conda)),
    }
}

fn solve(
    sources: &Sources<'_>,
    provider: Provider,
    requests: &[PackageRequest],
) -> Result<Availability<GroupLock>, Error> {
    let pins = match provider {
        Provider::Nix => solve_nix(sources.nix.as_ref(), requests)?,
        #[cfg(feature = "brew")]
        Provider::Brew => {
            let source = sources
                .brew
                .as_ref()
                .ok_or(Error::MissingSource(Provider::Brew))?;
            source
                .index
                .lock(requests, source.target, source.manifest)
                .map_err(Error::Brew)?
                .map(Pins::Brew)
        }
        #[cfg(not(feature = "brew"))]
        Provider::Brew => return Err(Error::MissingSource(Provider::Brew)),
        #[cfg(feature = "conda")]
        Provider::Conda => {
            let source = sources
                .conda
                .as_ref()
                .ok_or(Error::MissingSource(Provider::Conda))?;
            // A name or version that is not a Conda spec, such as Homebrew's
            // `latest`, is outside Conda's semantics, so another provider may
            // still solve the group. Snapshot and solver errors stay fatal.
            match conda::solve_group(
                requests,
                source.platform,
                source.virtual_packages,
                source.records,
            ) {
                Err(conda::Error::InvalidRequest) => {
                    Availability::Unsupported(conda::Error::InvalidRequest.to_string())
                }
                result => result?.map(Pins::Conda),
            }
        }
        #[cfg(not(feature = "conda"))]
        Provider::Conda => return Err(Error::MissingSource(Provider::Conda)),
    };
    Ok(pins.map(|pins| GroupLock {
        requests: requests.to_vec(),
        pins,
    }))
}

fn solve_nix(
    source: Option<&NixSource<'_>>,
    requests: &[PackageRequest],
) -> Result<Availability<Pins>, Error> {
    let source = source.ok_or(Error::MissingSource(Provider::Nix))?;
    let mut records = Vec::new();
    for request in requests {
        let Some(shard) = source.shards.get(&request.name) else {
            return Ok(Availability::Unsupported(format!(
                "{}: not in the Nix catalog",
                request.name
            )));
        };
        for output in nix_outputs(shard, request) {
            match catalog::select(
                shard,
                &request.name,
                source.system,
                &request.name,
                [request.version.as_str()],
                output,
            ) {
                Ok(selected) => records.push(selected.record().clone()),
                Err(catalog::SelectError::NoMatch) => {
                    return Ok(Availability::Unsupported(format!(
                        "{} {}: no exact {output} output in the Nix catalog",
                        request.name, request.version
                    )));
                }
                Err(err) => return Err(err.into()),
            }
        }
    }
    Ok(Availability::Available(Pins::Nix(records)))
}

/// Named outputs, or Nix's default: `bin` if the package has one, else `out`.
fn nix_outputs<'r>(shard: &catalog::Shard, request: &'r PackageRequest) -> Vec<&'r str> {
    if !request.outputs.is_empty() {
        return request.outputs.iter().map(String::as_str).collect();
    }
    let has_bin = shard
        .lookup(&request.name, &request.version, "bin")
        .is_some();
    vec![if has_bin { "bin" } else { "out" }]
}

trait MapAvailable<T> {
    fn map<U>(self, f: impl FnOnce(T) -> U) -> Availability<U>;
}

impl<T> MapAvailable<T> for Availability<T> {
    fn map<U>(self, f: impl FnOnce(T) -> U) -> Availability<U> {
        match self {
            Availability::Available(value) => Availability::Available(f(value)),
            Availability::Unsupported(reason) => Availability::Unsupported(reason),
        }
    }
}

#[cfg(all(test, feature = "brew"))]
mod tests {
    use super::*;

    struct Bottles(u64);

    impl Artifacts for Bottles {
        fn brew(&mut self, _: &brew::Bottle) -> io::Result<Box<dyn Read>> {
            Ok(Box::new(io::repeat(0).take(self.0)))
        }
    }

    #[test]
    fn bottle_reads_stop_at_the_archive_limit() {
        let bottle = brew::Bottle {
            name: "zlib".into(),
            version: "1.3.1".into(),
            revision: 0,
            rebuild: 0,
            tag: "x86_64_linux".into(),
            url: String::new(),
            sha256: String::new(),
            cellar: brew::Cellar::Any,
            dependencies: Vec::new(),
        };
        let limit = brew::MAX_ARCHIVE as u64;
        assert_eq!(
            read_bottle(&mut Bottles(limit), &bottle).unwrap().len(),
            brew::MAX_ARCHIVE
        );
        let err = read_bottle(&mut Bottles(u64::MAX), &bottle).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}

#[cfg(all(test, not(feature = "brew"), not(feature = "conda")))]
mod disabled_provider_tests {
    use super::*;

    fn sample_lock(provider: &str, name: &str, version: &str) -> GroupLock {
        let json = serde_json::json!({
            "requests": [
                { "name": name, "version": version, "outputs": [] }
            ],
            "pins": {
                "provider": provider,
                "lock": { "arbitrary": [1, 2, 3], "nested": { "ok": true } }
            }
        });
        serde_json::from_value(json).expect("disabled provider lock should deserialize")
    }

    #[test]
    fn disabled_provider_locks_deserialize_and_follow_policy() {
        let shards = HashMap::new();
        let client = nix::Client::default();
        let sources = Sources {
            nix: Some(NixSource {
                system: "x86_64-linux",
                shards: &shards,
                client: &client,
                store: Path::new("/nonexistent"),
            }),
        };
        let req = PackageRequest {
            name: "demo".into(),
            version: "1.0".into(),
            outputs: vec![],
        };
        let changed = PackageRequest {
            name: "demo".into(),
            version: "2.0".into(),
            outputs: vec![],
        };

        for (name, provider) in [("brew", Provider::Brew), ("conda", Provider::Conda)] {
            let saved = sample_lock(name, "demo", "1.0");
            assert_eq!(saved.pins.provider(), provider);
            assert!(
                serde_json::to_string(&saved).is_err(),
                "disabled provider lock must not re-serialize"
            );

            // Explicit Nix policy ignores the saved Brew/Conda lock and runs a fresh solve.
            let explicit_nix = GroupPolicy {
                explicit: Some(Provider::Nix),
                preference: &[],
            };
            let (reason, selection) = lock(
                std::slice::from_ref(&req),
                &explicit_nix,
                Some(saved.clone()),
                &sources,
            )
            .unwrap();
            assert_eq!(reason, SelectionReason::Explicit);
            assert_eq!(selection.selected, None);
            assert_eq!(selection.skipped.len(), 1);
            assert_eq!(selection.skipped[0].0, Provider::Nix);

            // Changed requests make the saved Brew/Conda lock obsolete so a fresh solve runs.
            let prefer_nix = GroupPolicy {
                explicit: None,
                preference: &[Provider::Nix],
            };
            let (reason, selection) = lock(
                std::slice::from_ref(&changed),
                &prefer_nix,
                Some(saved.clone()),
                &sources,
            )
            .unwrap();
            assert_eq!(reason, SelectionReason::Preference);
            assert_eq!(selection.selected, None);
            assert_eq!(selection.skipped.len(), 1);
            assert_eq!(selection.skipped[0].0, Provider::Nix);

            // Unchanged requests with automatic policy fail closed instead of silently switching.
            let err = lock(
                std::slice::from_ref(&req),
                &prefer_nix,
                Some(saved),
                &sources,
            )
            .unwrap_err();
            assert!(
                matches!(err, Error::MissingSource(p) if p == provider),
                "unexpected error for {name}: {err:?}"
            );
        }
    }
}
