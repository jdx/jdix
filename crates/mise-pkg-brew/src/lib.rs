//! Plan a whole group from a caller-supplied Homebrew core formula index.
//!
//! Plans are provisional. Before installing or locking a group, check each
//! bottle's `sh.brew.tab` against the planned runtime dependencies and target
//! host. A bottle can record a different dependency version than the current
//! formula index and require a newer glibc than the host provides.
//!
//! On Linux and macOS, up to four independent libraries or a linked pair can
//! be staged from pinned OCI index and bottle bytes.
//! Use `Index::lock` to validate the group against trusted OCI metadata before
//! downloading archives. Use `GroupLock::install` to publish a complete
//! private prefix and retain the returned digest separately for offline
//! validation with `GroupLock::validate`. Apple silicon bottles can only be
//! installed on macOS, which signs each rewritten library ad hoc. No downloads
//! or formula execution.

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod install;
mod metadata;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use install::{
    BottleInput, Installed, InstalledPair, MAX_ARCHIVE, PinnedManifest, check_prefix, install_pair,
};

/// The platform to lock and install a group for. No host detection occurs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    /// x86-64 Linux with a Core 2 or newer CPU and this glibc (major, minor).
    LinuxX86_64 { glibc: (u32, u32) },
    /// Apple silicon running this macOS major version, such as 15 or 26.
    /// A release without a bottle tag of its own is unsupported.
    MacOsArm64 { major: u32 },
}

impl Target {
    /// This exact platform's bottle tag, such as `x86_64_linux` or `arm64_tahoe`.
    pub fn tag(self) -> Option<String> {
        match self {
            Self::LinuxX86_64 { .. } => Some("x86_64_linux".into()),
            Self::MacOsArm64 { major } => metadata::MACOS_ARM64
                .iter()
                .find(|(_, m)| *m == major)
                .map(|(name, _)| format!("arm64_{name}")),
        }
    }

    /// Acceptable bottle tags, most preferred first. Like Homebrew, macOS
    /// falls back to the newest bottle built for an older release. A target
    /// without a tag of its own accepts none, so installation agrees with
    /// [Index::plan_for] that the release is unsupported.
    fn bottle_tags(self) -> Vec<String> {
        if self.tag().is_none() {
            return vec![];
        }
        match self {
            Self::LinuxX86_64 { .. } => self.tag().into_iter().collect(),
            Self::MacOsArm64 { major } => metadata::MACOS_ARM64
                .iter()
                .rev()
                .filter(|(_, m)| *m <= major)
                .map(|(name, _)| format!("arm64_{name}"))
                .collect(),
        }
    }
}

use Failure::{Invalid, Unsupported};
use metadata::{Entry, Formula, Variants};
use mise_pkg_core::{Availability, PackageRequest};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::{self, Read};

/// Upstream inputs for a private pour. Verify the downloaded bytes against sha256
/// before extraction. Local relocation must have its own output identity.
#[derive(Debug, PartialEq, Eq)]
pub struct Bottle {
    pub name: String,
    pub version: String,
    pub revision: u32,
    pub rebuild: u32,
    pub tag: String,
    pub url: String,
    pub sha256: String,
    pub cellar: Cellar,
    /// Canonical direct runtime dependencies, in declaration order.
    pub dependencies: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cellar {
    Any,
    AnySkipRelocation,
}

/// Upstream identities only. The trusted formula index supplies download URLs.
/// Entries are independent leaves or one dependency followed by its consumer.
/// Verify against the trusted plan and pinned tabs to distinguish these cases.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupLock {
    pub tag: String,
    pub bottles: Vec<LockedBottle>,
}

/// One unrevisioned, unrebuilt Homebrew core bottle and its OCI image index.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockedBottle {
    pub name: String,
    pub version: String,
    pub cellar: Cellar,
    pub sha256: String,
    pub manifest_sha256: String,
}

pub struct Index {
    formulae: HashMap<String, Variants>,
    names: HashMap<String, String>,
}

/// The macOS major version an Apple silicon bottle tag was built for.
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
/// The bottle tags a target with this exact tag accepts, or none for a tag
/// no supported target has. Planning by tag needs no glibc version.
fn tag_bottle_tags(tag: &str) -> Option<Vec<String>> {
    if tag == "x86_64_linux" {
        return Some(vec![tag.into()]);
    }
    arm64_macos_major(tag).map(|major| Target::MacOsArm64 { major }.bottle_tags())
}

fn arm64_macos_major(tag: &str) -> Option<u32> {
    let name = tag.strip_prefix("arm64_")?;
    metadata::MACOS_ARM64
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, major)| *major)
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

impl Index {
    /// Parse formula.json once for reuse across groups and target tags.
    pub fn from_reader(reader: impl Read) -> io::Result<Self> {
        let entries: Vec<Entry> = serde_json::from_reader(io::BufReader::new(reader))?;
        let mut formulae = HashMap::new();
        let mut names = HashMap::new();
        for Entry {
            name,
            aliases,
            variants,
        } in entries
        {
            for key in std::iter::once(&name).chain(&aliases) {
                if names.insert(key.clone(), name.clone()).is_some() {
                    return Err(invalid(format!("ambiguous formula name {key}")));
                }
            }
            formulae.insert(name, variants);
        }
        Ok(Self { formulae, names })
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.formulae.keys().map(String::as_str)
    }

    /// Exact platform bottles only. Accept "*", "latest" or the exact stable version.
    /// Unsupported groups may fall through to another provider. Invalid metadata
    /// and cycles stop selection. Available plans are dependency-first candidates
    /// pending verification of per-bottle runtime versions and host requirements.
    pub fn plan(
        &self,
        tag: &str,
        requests: &[PackageRequest],
    ) -> io::Result<Availability<Vec<Bottle>>> {
        self.plan_tags(tag, &[tag.into()], requests)
    }

    /// Plan for a target, falling back to older macOS bottles as Homebrew
    /// does. Formula variations and macOS-provided dependencies still follow
    /// the target's own release. A target without a bottle tag is unsupported.
    pub fn plan_for(
        &self,
        target: Target,
        requests: &[PackageRequest],
    ) -> io::Result<Availability<Vec<Bottle>>> {
        let Some(tag) = target.tag() else {
            return Ok(Availability::Unsupported(format!(
                "no Homebrew bottle tag for {target:?}"
            )));
        };
        self.plan_tags(&tag, &target.bottle_tags(), requests)
    }

    fn plan_tags(
        &self,
        tag: &str,
        bottle_tags: &[String],
        requests: &[PackageRequest],
    ) -> io::Result<Availability<Vec<Bottle>>> {
        if tag == "all" || tag.is_empty() {
            return Ok(Availability::Unsupported(
                "expected a concrete bottle tag".into(),
            ));
        }
        let mut solver = Solver {
            index: self,
            tag,
            bottle_tags,
            path: vec![],
            done: HashSet::new(),
            bottles: vec![],
        };
        for request in requests {
            if !request.outputs.is_empty() {
                return Ok(Availability::Unsupported(format!(
                    "{}: named outputs unavailable",
                    request.name
                )));
            }
            if let Err(error) = solver.visit(&request.name, &request.version) {
                let path = solver.path.join(" -> ");
                return match error {
                    Invalid(reason) => Err(invalid(format!("{path}: {reason}"))),
                    Unsupported(reason) => {
                        Ok(Availability::Unsupported(format!("{path}: {reason}")))
                    }
                };
            }
        }
        Ok(Availability::Available(solver.bottles))
    }
}

enum Failure {
    Invalid(String),
    Unsupported(String),
}

struct Solver<'a> {
    index: &'a Index,
    tag: &'a str,
    bottle_tags: &'a [String],
    path: Vec<String>,
    done: HashSet<String>,
    bottles: Vec<Bottle>,
}

impl Solver<'_> {
    fn visit(&mut self, requested: &str, version: &str) -> Result<String, Failure> {
        let Some(name) = self.index.names.get(requested) else {
            self.path.push(requested.into());
            return Err(Unsupported("unknown formula".into()));
        };
        self.path.push(name.clone());
        let variants = &self.index.formulae[name];
        let formula = variants.overrides.get(self.tag).unwrap_or(&variants.base);
        if !matches!(version, "*" | "latest") && version != formula.versions.stable {
            return Err(Unsupported(format!(
                "requested {version}, stable is {}",
                formula.versions.stable
            )));
        }
        if !self.done.contains(name) {
            if self.path[..self.path.len() - 1].contains(name) {
                return Err(Invalid("dependency cycle".into()));
            }
            if self.path.len() > 256 {
                return Err(Invalid("dependency depth exceeded".into()));
            }
            let mut bottle = formula.bottle_for(name, self.tag, self.bottle_tags)?;
            for dep in formula.runtime_dependencies(self.tag).map_err(Invalid)? {
                let canonical = self.visit(dep, "latest")?;
                if !bottle.dependencies.contains(&canonical) {
                    bottle.dependencies.push(canonical);
                }
            }
            self.bottles.push(bottle);
            self.done.insert(name.clone());
        }
        self.path.pop();
        Ok(name.clone())
    }
}

impl Formula {
    fn bottle_for(&self, name: &str, tag: &str, bottle_tags: &[String]) -> Result<Bottle, Failure> {
        if self.disabled {
            return Err(Unsupported("disabled formula".into()));
        }
        if let Some(condition) = &self.pour_bottle_only_if {
            return Err(Unsupported(format!("conditional pour: {condition}")));
        }
        if self.post_install_defined || !self.post_install_steps.is_empty() {
            return Err(Unsupported("requires post-install actions".into()));
        }
        let stable = self
            .bottle
            .stable
            .as_ref()
            .ok_or_else(|| Unsupported("no stable bottle".into()))?;
        let (bottle_tag, file) = bottle_tags
            .iter()
            .find_map(|t| stable.files.get(t).map(|file| (t, file)))
            .ok_or_else(|| Unsupported(format!("no bottle for {tag}")))?;
        let cellar = match file.cellar.as_str() {
            ":any" => Cellar::Any,
            ":any_skip_relocation" => Cellar::AnySkipRelocation,
            other => return Err(Unsupported(format!("fixed or unknown cellar {other}"))),
        };
        let digest = &file.sha256;
        if !valid_core_bottle(name, digest, &file.url) {
            return Err(Invalid("invalid core bottle URL or SHA-256".into()));
        }
        Ok(Bottle {
            name: name.into(),
            version: self.versions.stable.clone(),
            revision: self.revision,
            rebuild: stable.rebuild,
            tag: bottle_tag.clone(),
            url: file.url.clone(),
            sha256: digest.clone(),
            cellar,
            dependencies: vec![],
        })
    }
}

// Only the registry repository is escaped. The formula, keg directory and
// OCI title all retain the canonical name.
fn valid_core_bottle(name: &str, digest: &str, url: &str) -> bool {
    let repo = name.replace('@', "/").replace('+', "x");
    digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"@+._-".contains(&b))
        && repo.split('/').all(|part| !matches!(part, "" | "." | ".."))
        && url == format!("https://ghcr.io/v2/homebrew/core/{repo}/blobs/sha256:{digest}")
}

#[cfg(test)]
mod tests {
    use super::Target;

    #[test]
    fn releases_without_a_tag_accept_no_bottle() {
        for major in [10, 16, 25, 28] {
            let target = Target::MacOsArm64 { major };
            assert_eq!(target.tag(), None);
            assert!(target.bottle_tags().is_empty(), "macOS {major}");
        }
        let tahoe = Target::MacOsArm64 { major: 26 }.bottle_tags();
        assert_eq!(tahoe.first().map(String::as_str), Some("arm64_tahoe"));
        assert_eq!(tahoe.last().map(String::as_str), Some("arm64_big_sur"));
    }
}
