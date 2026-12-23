//! Mount only authenticated objects, once per logical store path.
use super::DevShellLibraries;
use crate::BuildError::{Invalid, Unsupported};
use crate::{BuildError, LocalObject};
use command_fds::FdMapping;
use jdix_store::{Installed, VerifiedGroup};
use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Command;

pub(crate) enum Mounts {
    Relocated { directory: File, prefix: PathBuf },
    Store { group: VerifiedGroup, _lease: File },
}

impl DevShellLibraries {
    /// Keep the installed generation and the authenticated store leased.
    /// Only selected outputs contribute search paths. The full closure is
    /// visible at the original store names. The regular store may represent
    /// absolute dependency links as equivalent relative links. Only real
    /// directories provide discovery hints. Linked aliases are skipped.
    pub fn from_store(group: VerifiedGroup, lease: File) -> Result<Self, BuildError> {
        let mut pcs = Vec::new();
        let mut cmake = Vec::new();
        for entry in group.roots() {
            let logical = &entry.object.store_path;
            if !entry.path.symlink_metadata()?.is_dir() {
                continue;
            }
            let mut prefix = directory(&entry.path.join("include"))?;
            for part in ["lib", "lib64", "share"] {
                let base = entry.path.join(part);
                if !directory(&base)? {
                    continue;
                }
                if directory(&base.join("pkgconfig"))? {
                    pcs.push(format!("{logical}/{part}/pkgconfig"));
                }
                prefix |= part != "share" || directory(&base.join("cmake"))?;
            }
            if prefix {
                cmake.push(logical.clone());
            }
        }
        if pcs.is_empty() && cmake.is_empty() {
            return Err(Invalid(
                "no library search directories in selected outputs".into(),
            ));
        }
        Ok(Self {
            mounts: Mounts::Store {
                group,
                _lease: lease,
            },
            pkg_config: pcs.join(":"),
            cmake: cmake.join(":"),
        })
    }
}

// Replay has already checked signed links against the closure. Never
// descend through one on the host, even for a common lib64 -> lib alias.
// A real sibling still contributes its own search path.
fn directory(path: &Path) -> Result<bool, BuildError> {
    match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
        Ok(m) => Ok(m.is_dir()),
    }
}

impl Mounts {
    /// Descriptors up to `used` are taken.
    pub(crate) fn attach(
        &self,
        shell: &BTreeMap<String, LocalObject>,
        command: &mut Command,
        mappings: &mut Vec<FdMapping>,
        used: i32,
    ) -> Result<(), BuildError> {
        match self {
            Self::Relocated { directory, prefix } => {
                mappings.push(FdMapping {
                    parent_fd: directory.try_clone()?.into(),
                    child_fd: 4,
                });
                command.args(["--ro-bind-fd", "4"]).arg(prefix);
            }
            Self::Store { group, .. } => {
                let mut next = mappings.iter().map(|m| m.child_fd).fold(used, i32::max);
                for entry in additional(shell, group)? {
                    let object = &entry.object;
                    if entry.path.symlink_metadata()?.is_symlink() {
                        let target = std::fs::read_link(&entry.path)?;
                        let resolved = if target.is_absolute() {
                            target
                        } else {
                            Path::new(crate::derivation::STORE).join(target)
                        };
                        command
                            .arg("--symlink")
                            .arg(resolved)
                            .arg(&object.store_path);
                        continue;
                    }
                    next = next
                        .checked_add(1)
                        .ok_or_else(|| Invalid("library descriptor overflow".into()))?;
                    if next > 512 {
                        return Err(Unsupported("too many library mount descriptors".into()));
                    }
                    let flags = rustix::fs::OFlags::PATH | rustix::fs::OFlags::CLOEXEC;
                    let fd = rustix::fs::openat2(
                        rustix::fs::CWD,
                        &entry.path,
                        flags,
                        rustix::fs::Mode::empty(),
                        rustix::fs::ResolveFlags::NO_SYMLINKS,
                    )
                    .map_err(std::io::Error::from)?;
                    mappings.push(FdMapping {
                        parent_fd: fd,
                        child_fd: next,
                    });
                    command
                        .arg("--ro-bind-fd")
                        .arg(next.to_string())
                        .arg(&object.store_path);
                }
            }
        }
        Ok(())
    }
}

// Check the whole union before adding even the first mount. Physical roots
// differ between the regular and verbatim stores. Equal signed objects
// always keep the shell's original, verbatim mount.
fn additional<'a>(
    shell: &BTreeMap<String, LocalObject>,
    group: &'a VerifiedGroup,
) -> Result<Vec<&'a Installed>, BuildError> {
    let mut identities = BTreeMap::new();
    for object in shell.values() {
        insert(
            &mut identities,
            &object.store_path,
            &object.nar_hash,
            object.references.iter().map(String::as_str),
        )?;
    }
    let mut result = Vec::new();
    for entry in group.objects() {
        let object = &entry.object;
        if insert(
            &mut identities,
            &object.store_path,
            &object.nar_hash,
            object.references.iter().map(String::as_str),
        )? {
            result.push(entry);
        }
    }
    Ok(result)
}

type Identity<'a> = (&'a str, &'a str, std::collections::BTreeSet<&'a str>);

fn insert<'a>(
    seen: &mut BTreeMap<&'a str, Identity<'a>>,
    path: &'a str,
    hash: &'a str,
    refs: impl Iterator<Item = &'a str>,
) -> Result<bool, BuildError> {
    use std::collections::btree_map::Entry;
    let name = crate::derivation::store::store_name(path)?;
    let identity = (path, hash, refs.collect());
    match seen.entry(&name[..32]) {
        Entry::Vacant(slot) => {
            slot.insert(identity);
            Ok(true)
        }
        Entry::Occupied(slot) if slot.get() == &identity => Ok(false),
        _ => Err(Invalid(format!(
            "conflicting development shell object {path}"
        ))),
    }
}

#[test]
fn only_identical_objects_share_a_logical_mount() {
    let mut objects = BTreeMap::new();
    let path = "/nix/store/00000000000000000000000000000000-dev";
    let alias = "/nix/store/00000000000000000000000000000000-other";
    let refs = ["lib", "out"];
    assert!(insert(&mut objects, path, "nar", refs.into_iter()).unwrap());
    assert!(!insert(&mut objects, path, "nar", refs.into_iter().rev()).unwrap());
    assert!(insert(&mut objects, path, "other", refs.into_iter()).is_err());
    assert!(insert(&mut objects, path, "nar", ["lib"].into_iter()).is_err());
    assert!(insert(&mut objects, alias, "nar", refs.into_iter()).is_err());
    assert!(insert(&mut objects, "/nix/store/bad", "nar", refs.into_iter()).is_err());
}
