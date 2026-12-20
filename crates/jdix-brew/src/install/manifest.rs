use crate::{Bottle, Cellar, Target, invalid};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::io;

#[derive(Deserialize)]
struct RawTab {
    arch: String,
    runtime_dependencies: Vec<RuntimeDependency>,
    changed_files: HashSet<String>,
    #[serde(default, deserialize_with = "inventory")]
    linkage_files: Option<HashSet<String>>,
    #[serde(default, deserialize_with = "inventory")]
    binary_relocation_files: Option<HashSet<String>>,
}

// Absent inventories are meaningful on old bottles. Explicit null is invalid.
fn inventory<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<HashSet<String>>, D::Error> {
    HashSet::deserialize(d).map(Some)
}

#[derive(Deserialize)]
struct RuntimeDependency {
    full_name: String,
    version: String,
    pkg_version: String,
    revision: u32,
    bottle_rebuild: u32,
    declared_directly: bool,
}

pub(super) struct Tab {
    pub target: Target,
    pub changed_files: HashSet<String>,
    pub linkage_files: HashSet<String>,
    pub scan_linkage: bool,
}

const REF: &str = "org.opencontainers.image.ref.name";

pub(super) fn valid_version(s: &str) -> bool {
    !matches!(s, "" | "." | "..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

#[derive(Clone, Copy)]
pub(super) enum Role<'a> {
    Single,
    Dependency,
    Consumer(&'a Bottle),
}

/// The largest bottle archive an authenticated manifest may declare.
pub const MAX_ARCHIVE: usize = 64 << 20;

pub(super) fn verify(
    bottle: &Bottle,
    manifest_sha256: &str,
    manifest: &[u8],
    archive: &[u8],
    target: Target,
    role: Role,
) -> io::Result<Tab> {
    let (tab, size) = verify_metadata(bottle, manifest_sha256, manifest, target, role)?;
    if archive.len() != size || bottle.sha256 != hex::encode(Sha256::digest(archive)) {
        return Err(invalid("bottle size or digest mismatch"));
    }
    Ok(tab)
}

/// An authenticated bottle that needs a newer glibc than the target. Only a
/// fresh lock treats this as unsupported; a pinned group still fails.
#[derive(Debug)]
struct NewerGlibc((u32, u32));

impl std::fmt::Display for NewerGlibc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "bottle requires glibc {}.{}", self.0.0, self.0.1)
    }
}

impl std::error::Error for NewerGlibc {}

pub(super) fn newer_glibc(required: (u32, u32)) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, NewerGlibc(required))
}

pub(super) fn requires_newer_glibc(err: &io::Error) -> bool {
    err.get_ref().is_some_and(|inner| inner.is::<NewerGlibc>())
}

pub(super) fn verify_metadata(
    bottle: &Bottle,
    manifest_sha256: &str,
    manifest: &[u8],
    target: Target,
    role: Role,
) -> io::Result<(Tab, usize)> {
    if !target.bottle_tags().contains(&bottle.tag)
        || match role {
            Role::Consumer(dep) => {
                bottle.dependencies.as_slice() != std::slice::from_ref(&dep.name)
            }
            _ => !bottle.dependencies.is_empty(),
        }
        || bottle.revision != 0
        || bottle.rebuild != 0
        || !valid_version(&bottle.version)
    {
        return Err(invalid("unexpected bottle tag or dependency list"));
    }
    if manifest.len() > 4 << 20 {
        return Err(invalid("oversized bottle input"));
    }
    if manifest_sha256 != hex::encode(Sha256::digest(manifest))
        || !crate::valid_core_bottle(&bottle.name, &bottle.sha256, &bottle.url)
    {
        return Err(invalid("bottle or manifest identity mismatch"));
    }
    let index: Value = serde_json::from_slice(manifest)?;
    let annotations = &index["annotations"];
    if annotations["org.opencontainers.image.title"] != bottle.name
        || annotations["org.opencontainers.image.version"] != bottle.version
        || annotations[REF] != bottle.version
    {
        return Err(invalid("OCI formula or version mismatch"));
    }
    let reference = format!("{}.{}", bottle.version, bottle.tag);
    let mut matches = index["manifests"]
        .as_array()
        .ok_or_else(|| invalid("missing OCI manifests"))?
        .iter()
        .filter(|m| m["annotations"][REF] == reference);
    let entry = matches
        .next()
        .ok_or_else(|| invalid("missing OCI bottle"))?;
    let a = &entry["annotations"];
    let size = a["sh.brew.bottle.size"]
        .as_str()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|size| (1..=MAX_ARCHIVE).contains(size))
        .ok_or_else(|| invalid("invalid or oversized OCI bottle"))?;
    let platform = &entry["platform"];
    let (os, architecture, arch) = match target {
        Target::LinuxX86_64 { .. } => ("linux", "amd64", "x86_64"),
        Target::MacOsArm64 { .. } => ("darwin", "arm64", "arm64"),
    };
    let compatible = match target {
        Target::LinuxX86_64 { .. } => a["sh.brew.bottle.cpu.variant"] == "core2",
        // The tag names the release the bottle was built on. Older bottles
        // are acceptable only through the target's tag fallback above.
        Target::MacOsArm64 { .. } => {
            platform["os.version"]
                .as_str()
                .and_then(|v| v.strip_prefix("macOS "))
                .and_then(|v| v.split('.').next()?.parse::<u32>().ok())
                == crate::arm64_macos_major(&bottle.tag)
        }
    };
    if matches.next().is_some()
        || platform["os"] != os
        || platform["architecture"] != architecture
        || !compatible
        || a["sh.brew.bottle.digest"] != bottle.sha256
    {
        return Err(invalid("incompatible or ambiguous OCI bottle"));
    }
    let required = match target {
        Target::LinuxX86_64 { glibc } => Some((
            glibc,
            a["sh.brew.bottle.glibc.version"]
                .as_str()
                .and_then(|s| s.split_once('.'))
                .and_then(|(major, minor)| {
                    Some((major.parse::<u32>().ok()?, minor.parse::<u32>().ok()?))
                })
                .ok_or_else(|| invalid("invalid bottle glibc requirement"))?,
        )),
        Target::MacOsArm64 { .. } => None,
    };
    // Report a newer glibc only after every other check passes, so a target
    // mismatch never hides invalid metadata.
    let newer_glibc = required.filter(|(glibc, required)| glibc < required);
    let raw: RawTab = serde_json::from_str(
        a["sh.brew.tab"]
            .as_str()
            .ok_or_else(|| invalid("missing sh.brew.tab"))?,
    )?;
    let matches_plan = match (role, raw.runtime_dependencies.as_slice()) {
        (Role::Single | Role::Dependency, []) => true,
        (Role::Consumer(dep), [record]) => {
            record.full_name == dep.name
                && record.version == dep.version
                && record.pkg_version == dep.version
                && record.revision == dep.revision
                && record.bottle_rebuild == dep.rebuild
                && record.declared_directly
        }
        _ => false,
    };
    if raw.arch != arch || !matches_plan {
        return Err(invalid(
            "bottle architecture or runtime dependency mismatch",
        ));
    }
    // Older skip-relocation leaf bottles omit both inventories. In pair
    // mode we inspect every installed ELF file and reject unknown placeholders.
    let (linkage_files, scan_linkage) = match (raw.linkage_files, raw.binary_relocation_files) {
        (Some(files), Some(binary)) if binary.is_empty() => (files, false),
        (None, None)
            if matches!(role, Role::Dependency) && bottle.cellar == Cellar::AnySkipRelocation =>
        {
            (HashSet::new(), true)
        }
        _ => return Err(invalid("unsupported bottle relocation inventory")),
    };
    if let Some((_, required)) = newer_glibc {
        return Err(self::newer_glibc(required));
    }
    Ok((
        Tab {
            target,
            changed_files: raw.changed_files,
            linkage_files,
            scan_linkage,
        },
        size,
    ))
}
