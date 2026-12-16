use crate::{StoreObject, TRANSFORM_VERSION, invalid, unsupported};
use data_encoding::BASE32_NOPAD;
use memchr::memmem;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

const STORE: &str = "/nix/store/";
const NIX32: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";

fn name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"+-._?=".contains(&b)
}

pub(crate) struct Paths {
    pub by_source: BTreeMap<String, PathBuf>,
}

impl Paths {
    pub fn new(prefix: &Path, closure: &[StoreObject]) -> io::Result<Self> {
        let root = prefix.as_os_str().as_bytes();
        if !prefix.is_absolute()
            || prefix.starts_with("/nix")
            || root.ends_with(b"/")
            || closure.is_empty()
        {
            return Err(invalid(
                "expected a private absolute prefix and nonempty closure",
            ));
        }
        // Paths may occur in shebangs, shell fragments and colon-separated runpaths.
        if !root
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-+".contains(b))
        {
            return Err(unsupported("prefix contains unsafe characters"));
        }
        let mut paths = BTreeMap::new();
        let mut names = BTreeSet::new();
        for object in closure {
            let path = &object.store_path;
            let Some((hash, name)) = path.strip_prefix(STORE).and_then(|s| s.split_once('-'))
            else {
                return Err(invalid("invalid store path"));
            };
            if hash.len() != 32
                || !hash.bytes().all(|b| NIX32.contains(&b))
                || name.is_empty()
                || name.len() > 211
                || !name.bytes().all(name_byte)
            {
                return Err(invalid(format!("invalid store path {path}")));
            }
            let nar = object.nar_hash.strip_prefix("sha256:").unwrap_or_default();
            if nar.len() != 52
                || nar.as_bytes()[0] > b'1'
                || !nar.bytes().all(|b| NIX32.contains(&b))
            {
                return Err(invalid(format!("invalid NAR hash for {path}")));
            }

            // Only the local alias is shortened. Use at least 130 bits, check
            // collisions, and never infer identity from a local directory name.
            let len = path.len().saturating_sub(root.len() + 1);
            if !(26..=255).contains(&len) {
                return Err(unsupported(format!(
                    "prefix cannot fit {path} (maximum {} bytes)",
                    path.len() - 27
                )));
            }
            let digest = Sha256::new()
                .chain_update(TRANSFORM_VERSION.to_be_bytes())
                .chain_update(path)
                .chain_update(object.nar_hash.as_bytes())
                .finalize();
            let mut alias = BASE32_NOPAD.encode(&digest);
            alias.truncate(len);
            if len > alias.len() {
                alias.extend(std::iter::repeat_n('_', len - alias.len()));
            }
            if !names.insert(alias.clone())
                || paths.insert(path.clone(), prefix.join(&alias)).is_some()
            {
                return Err(invalid(format!(
                    "duplicate path or alias collision for {path}"
                )));
            }
        }
        Ok(Self { by_source: paths })
    }

    /// Replace complete references at exactly the same byte offsets, including
    /// strings used outside loader metadata, e.g. glibc's compiled-in paths.
    pub fn rewrite(&self, bytes: &mut [u8]) -> io::Result<bool> {
        let mut changed = false;
        let mut offset = 0;
        while let Some(pos) = memmem::find(&bytes[offset..], STORE.as_bytes()) {
            let start = offset + pos;
            let tail = &bytes[start + STORE.len()..];
            let n = tail.iter().take_while(|&&b| name_byte(b)).count();
            offset = start + STORE.len() + n;
            // Ignore mentions of the store directory and scrubbed build
            // references (nixpkgs replaces their hash with 32 'e' bytes).
            if n <= 33 || tail[32] != b'-' || !tail[..32].iter().all(|b| NIX32.contains(b)) {
                continue;
            }
            let key = std::str::from_utf8(&bytes[start..offset]).unwrap();
            let target = self
                .by_source
                .get(key)
                .ok_or_else(|| invalid(format!("unmapped store reference {key}")))?;
            bytes[start..offset].copy_from_slice(target.as_os_str().as_bytes());
            changed = true;
        }
        Ok(changed)
    }

    pub fn link(&self, target: &Path, depth: usize) -> io::Result<PathBuf> {
        if target.is_absolute() {
            if target.components().any(|c| c == Component::ParentDir) {
                return Err(unsupported("parent traversal in absolute symlink"));
            }
            // Match normalized components, including equivalent spellings
            // such as /nix//store/./<object>. Keep the suffix byte-for-byte:
            // trailing slashes and /. require a directory.
            let Ok(relative) = target.strip_prefix(STORE) else {
                return Err(unsupported(format!(
                    "external symlink to {}",
                    target.display()
                )));
            };
            let Some(Component::Normal(name)) = relative.components().next() else {
                return Err(unsupported("symlink to the entire Nix store"));
            };
            let name = name
                .to_str()
                .ok_or_else(|| invalid("invalid store symlink"))?;
            let source = format!("{STORE}{name}");
            let path = self
                .by_source
                .get(&source)
                .ok_or_else(|| invalid(format!("unmapped store symlink to {source}")))?;
            // A validated object name cannot occur within 'nix', 'store' or '.'.
            let raw = target.as_os_str().as_bytes();
            let end = memmem::find(raw, name.as_bytes()).unwrap() + name.len();
            let mut local = path.as_os_str().to_owned();
            local.push(OsStr::from_bytes(&raw[end..]));
            return Ok(local.into());
        }

        // Allow leading ../ within this object only. A parent component
        // following a symlink could escape even if lexically balanced.
        let mut parents = depth.saturating_sub(1);
        for part in target.components() {
            match part {
                Component::ParentDir if parents > 0 => parents -= 1,
                Component::ParentDir => return Err(unsupported("symlink may escape its object")),
                Component::Normal(_) => parents = 0,
                _ => {}
            }
        }
        if depth == 0 {
            return Err(unsupported("relative symlink at object root"));
        }
        Ok(target.into())
    }
}
