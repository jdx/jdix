use super::{
    BottleInput, PinnedManifest, archive, manifest, pair, prefix_parent, prepare_keg, publish,
    supported_host, write_private,
};
use crate::{Bottle, GroupLock, Index, Target, invalid};
use jdix_core::PackageRequest;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

const RECEIPT: &str = ".mise-pkg-brew-receipt.json";

#[derive(Serialize)]
struct Receipt<'a> {
    format: u32,
    group: &'a GroupLock,
    #[serde(flatten)]
    target: ReceiptTarget,
    prefix: &'a Path,
    tree_sha256: String,
}

// Linux receipts keep their original `glibc` field and bytes.
#[derive(Serialize)]
enum ReceiptTarget {
    #[serde(rename = "glibc")]
    Linux((u32, u32)),
    #[serde(rename = "macos")]
    MacOs(u32),
}

impl From<Target> for ReceiptTarget {
    fn from(target: Target) -> Self {
        match target {
            Target::LinuxX86_64 { glibc } => Self::Linux(glibc),
            Target::MacOsArm64 { major } => Self::MacOs(major),
        }
    }
}

impl GroupLock {
    /// Pour locked libraries from caller-supplied local inputs. Independent
    /// groups keep each keg's lib/pkgconfig directory. They require disjoint
    /// headers and library names, at most one shared object per keg, and no
    /// additional discovery roots. As with [Bottle::install], the caller must
    /// check the flags in each selected module before use.
    /// The trusted index, requests and all pinned manifests are checked before
    /// requesting any archives. The same target and private parent requirements
    /// as [Bottle::install] apply. Use a canonical UTF-8 prefix.
    ///
    /// Keep the returned receipt SHA-256 in trusted local state separately from
    /// the prefix. The receipt and payload appear together or neither appears.
    /// This does not activate the libraries or run package code.
    pub fn install<'a, 'b>(
        &self,
        index: &Index,
        requests: &[PackageRequest],
        target: Target,
        mut manifest: impl FnMut(&Bottle) -> io::Result<PinnedManifest<'a>>,
        mut archive: impl FnMut(&Bottle) -> io::Result<&'b [u8]>,
        prefix: &Path,
    ) -> io::Result<String> {
        supported_host(target)?;
        check_prefix(prefix)?;
        let mut pins = Vec::new();
        let plan = self.verify(index, requests, target, |b| {
            let pin = manifest(b)?;
            pins.push(pin);
            Ok(pin)
        })?;
        let inputs = plan
            .iter()
            .zip(pins)
            .map(|(bottle, pin)| {
                Ok(BottleInput {
                    bottle,
                    manifest_sha256: pin.sha256,
                    manifest: pin.bytes,
                    archive: archive(bottle)?,
                })
            })
            .collect::<io::Result<Vec<_>>>()?;
        publish(prefix, |payload| {
            match inputs.as_slice() {
                [dep, root] if !root.bottle.dependencies.is_empty() => {
                    let dep_tab = dep.verify(target, manifest::Role::Dependency)?;
                    let root_tab = root.verify(target, manifest::Role::Consumer(dep.bottle))?;
                    pair::stage_pair(payload, prefix, *dep, dep_tab, *root, root_tab)?;
                }
                leaves => {
                    let tabs = leaves
                        .iter()
                        .map(|input| input.verify(target, manifest::Role::Single))
                        .collect::<io::Result<Vec<_>>>()?;
                    let cellar = payload.join("Cellar");
                    let mut roots = Vec::new();
                    for (input, tab) in leaves.iter().zip(tabs) {
                        let keg = prepare_keg(payload, input.bottle)?;
                        let mode = if leaves.len() == 1 {
                            archive::Mode::Single
                        } else {
                            archive::Mode::Independent
                        };
                        archive::extract(&cellar, &keg, input.archive, tab, mode)?;
                        roots.push(cellar.join(keg));
                    }
                    if roots.len() > 1 {
                        super::discovery::check_leaves(&roots, target)?;
                    }
                }
            }
            let bytes = self.receipt(target, prefix, payload)?;
            write_private(&payload.join(RECEIPT), &bytes)?;
            Ok(hex::encode(Sha256::digest(bytes)))
        })
    }

    /// Validate the complete, quiescent installation offline against a trusted
    /// group and the digest returned by [GroupLock::install].
    /// Never obtain the expected digest from the prefix being checked.
    pub fn validate(&self, target: Target, prefix: &Path, receipt_sha256: &str) -> io::Result<()> {
        check_prefix(prefix)?;
        let bytes = self.receipt(target, prefix, prefix)?;
        if hex::encode(Sha256::digest(&bytes)) != receipt_sha256 {
            return Err(invalid("Homebrew installation mismatch"));
        }
        let path = prefix.join(RECEIPT);
        let meta = path.symlink_metadata()?;
        if !meta.is_file()
            || meta.mode() & 0o7777 != 0o600
            || meta.nlink() != 1
            || meta.uid() != rustix::process::geteuid().as_raw()
            || meta.len() != bytes.len() as u64
            || fs::read(path)? != bytes
        {
            return Err(invalid("invalid local Homebrew receipt"));
        }
        Ok(())
    }

    fn receipt(&self, target: Target, prefix: &Path, payload: &Path) -> io::Result<Vec<u8>> {
        Ok(serde_json::to_vec(&Receipt {
            format: 1,
            group: self,
            target: target.into(),
            prefix,
            tree_sha256: tree_hash(payload, 64 << 20)?,
        })?)
    }
}

/// Check a group prefix as [`GroupLock::install`] does first,
/// so callers can refuse it before fetching any archive.
pub fn check_prefix(prefix: &Path) -> io::Result<()> {
    let parent = prefix_parent(prefix)?;
    let meta = parent.symlink_metadata()?;
    if prefix
        .to_str()
        .is_none_or(|s| s.contains('$') || s.contains(char::is_control))
        || parent
            .canonicalize()?
            .join(prefix.file_name().unwrap())
            .as_os_str()
            != prefix.as_os_str()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & 0o077 != 0
    {
        return Err(invalid("expected canonical prefix in a private parent"));
    }
    Ok(())
}

fn field(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_be_bytes());
    hash.update(bytes);
}

// Deterministic traversal, length-framed raw names and link targets. Bind
// hard links by first relative name, never by machine-specific inode numbers.
fn tree_hash(root: &Path, mut paths_left: usize) -> io::Result<String> {
    let mut hash = Sha256::new();
    let mut pending = vec![root.to_owned()];
    let mut links = HashMap::new();
    // Bound the entire walk even for a replaced tree. Count the paired
    // runtime files twice, once for each hard link.
    let mut budget = 512_u64 << 20;
    let mut entries_left = 100_000;
    while let Some(path) = pending.pop() {
        let relative = path.strip_prefix(root).unwrap();
        let meta = path.symlink_metadata()?;
        if meta.uid() != rustix::process::geteuid().as_raw() {
            return Err(invalid("unexpected Homebrew file owner"));
        }
        field(&mut hash, relative.as_os_str().as_encoded_bytes());
        hash.update(meta.mode().to_be_bytes());
        if meta.is_dir() {
            let mut entries = Vec::new();
            for entry in fs::read_dir(&path)? {
                let entry = entry?;
                if path == root && entry.file_name() == RECEIPT {
                    continue;
                }
                if entries_left == 0 {
                    return Err(invalid("too many Homebrew entries"));
                }
                entries_left -= 1;
                // The staging and published roots can have different lengths.
                let child = relative.join(entry.file_name());
                paths_left = paths_left
                    .checked_sub(child.as_os_str().len())
                    .ok_or_else(|| invalid("oversized Homebrew paths"))?;
                entries.push(child);
            }
            entries.sort_unstable();
            pending.extend(entries.into_iter().map(|child| root.join(child)));
        } else if path == root {
            return Err(invalid("expected Homebrew prefix directory"));
        } else if meta.is_symlink() {
            field(
                &mut hash,
                fs::read_link(path)?.as_os_str().as_encoded_bytes(),
            );
        } else if meta.is_file() {
            hash.update(meta.nlink().to_be_bytes());
            let first = links
                .entry((meta.dev(), meta.ino()))
                .or_insert_with(|| relative.to_owned());
            field(&mut hash, first.as_os_str().as_encoded_bytes());
            budget = budget
                .checked_sub(meta.len())
                .ok_or_else(|| invalid("oversized Homebrew installation"))?;
            hash.update(meta.len().to_be_bytes());
            if io::copy(
                &mut fs::File::open(path)?.take(meta.len()),
                &mut HashWriter(&mut hash),
            )? != meta.len()
            {
                return Err(invalid("truncated Homebrew file"));
            }
        } else {
            return Err(invalid("unsupported Homebrew file type"));
        }
    }
    Ok(hex::encode(hash.finalize()))
}

struct HashWriter<'a>(&'a mut Sha256);

impl io::Write for HashWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_receipts_keep_their_original_bytes() {
        #[derive(Serialize)]
        struct Original<'a> {
            format: u32,
            group: &'a GroupLock,
            glibc: (u32, u32),
            prefix: &'a Path,
            tree_sha256: String,
        }
        let group = GroupLock {
            tag: "x86_64_linux".into(),
            bottles: vec![],
        };
        let prefix = Path::new("/private/brew");
        let receipt = Receipt {
            format: 1,
            group: &group,
            target: Target::LinuxX86_64 { glibc: (2, 39) }.into(),
            prefix,
            tree_sha256: "t".into(),
        };
        let original = Original {
            format: 1,
            group: &group,
            glibc: (2, 39),
            prefix,
            tree_sha256: "t".into(),
        };
        assert_eq!(
            serde_json::to_vec(&receipt).unwrap(),
            serde_json::to_vec(&original).unwrap()
        );
    }

    #[test]
    fn path_budget_counts_only_relative_names() {
        let dir = tempfile::tempdir().unwrap();
        let stage = dir.path().join("stage");
        let prefix = dir.path().join("a-much-longer-published-prefix");
        fs::create_dir_all(stage.join("lib")).unwrap();
        fs::write(stage.join("lib/x"), b"x").unwrap();
        let budget = "lib".len() + "lib/x".len();
        let digest = tree_hash(&stage, budget).unwrap();
        fs::rename(stage, &prefix).unwrap();
        assert_eq!(tree_hash(&prefix, budget).unwrap(), digest);
        assert!(tree_hash(&prefix, budget - 1).is_err());
    }
}
