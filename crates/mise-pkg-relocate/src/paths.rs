use crate::{StoreObject, invalid, unsupported};
use data_encoding::BASE32_NOPAD;
use memchr::memmem;
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

const STORE: &str = "/nix/store/";
const NIX32: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";

/// [next_reference] decides a reference within its first bytes: the store
/// directory, a 32-character hash part, a dash and one name byte.
pub(super) const SHORTEST_REFERENCE: usize = STORE.len() + 34;

// Keep existing hash aliases stable across the introduction of compact names.
const HASH_ALIAS_VERSION: u32 = 1;
const MIN_HASH_LEN: usize = 26;

/// Shared boundaries for validating a container before rewriting its bytes.
pub(super) fn next_reference(bytes: &[u8], mut offset: usize) -> Option<std::ops::Range<usize>> {
    while let Some(pos) = memmem::find(&bytes[offset..], STORE.as_bytes()) {
        let start = offset + pos;
        let tail = &bytes[start + STORE.len()..];
        let n = tail.iter().take_while(|&&b| name_byte(b)).count();
        // Ignore mentions of the store directory and scrubbed build
        // references (nixpkgs replaces their hash with 32 'e' bytes).
        if n <= 33 || tail[32] != b'-' || !tail[..32].iter().all(|b| NIX32.contains(b)) {
            // Resume at the directory's final slash, which can also begin
            // the next reference, as in `/nix/store/nix/store/<hash>-x`.
            // Name bytes never include a slash, so nothing earlier can.
            offset = start + STORE.len() - 1;
            continue;
        }
        return Some(start..start + STORE.len() + n);
    }
    None
}

fn hash_alias(path: &str, nar_hash: &str, len: usize) -> String {
    let digest = Sha256::new()
        .chain_update(HASH_ALIAS_VERSION.to_be_bytes())
        .chain_update(path)
        .chain_update(nar_hash)
        .finalize();
    let mut alias = BASE32_NOPAD.encode(&digest);
    alias.truncate(len);
    if len > alias.len() {
        alias.extend(std::iter::repeat_n('_', len - alias.len()));
    }
    alias
}

// Use the same single-case alphabet as hash aliases. Dividing out one
// digit at a time avoids computing 32^len, which can overflow usize.
fn compact_alias(len: usize, mut rank: usize) -> io::Result<String> {
    const DIGITS: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut alias = vec![0; len];
    for byte in alias.iter_mut().rev() {
        *byte = DIGITS[rank % DIGITS.len()];
        rank /= DIGITS.len();
    }
    if rank != 0 {
        return Err(unsupported(format!(
            "too many objects for {len}-byte aliases, use a shorter prefix"
        )));
    }
    Ok(String::from_utf8(alias).expect("ASCII base32 digits"))
}

fn name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"+-._?=".contains(&b)
}

/// Validate the prefix and the closure's identities. Maps each store path
/// to its NAR hash.
fn sources<'a>(
    prefix: &Path,
    closure: &'a [StoreObject],
) -> io::Result<BTreeMap<&'a String, &'a String>> {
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
    if !crate::has_safe_prefix_chars(prefix) {
        return Err(unsupported("prefix contains unsafe characters"));
    }
    let mut sources = BTreeMap::new();
    for object in closure {
        let path = &object.store_path;
        let Some((hash, name)) = path.strip_prefix(STORE).and_then(|s| s.split_once('-')) else {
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
        if nar.len() != 52 || nar.as_bytes()[0] > b'1' || !nar.bytes().all(|b| NIX32.contains(&b)) {
            return Err(invalid(format!("invalid NAR hash for {path}")));
        }
        if sources.insert(path, &object.nar_hash).is_some() {
            return Err(invalid(format!("duplicate store path {path}")));
        }
    }
    Ok(sources)
}

pub(crate) struct Paths {
    pub by_source: BTreeMap<String, PathBuf>,
    /// The directory of [Self::store], which renames the store directory
    /// only, so it maps every store path, not just the closure's.
    store: Option<PathBuf>,
}

impl Paths {
    pub fn new(prefix: &Path, closure: &[StoreObject]) -> io::Result<Self> {
        let root = prefix.as_os_str().as_bytes();
        let sources = sources(prefix, closure)?;
        // Each width has an independent namespace inside this empty prefix.
        // BTreeMap visits full store paths in canonical order regardless of
        // the caller's traversal order. Adding an object can change ranks.
        let mut next_rank = [0; MIN_HASH_LEN];
        let mut paths = BTreeMap::new();
        let mut names = BTreeSet::new();
        for (path, nar_hash) in sources {
            let len = path.len().saturating_sub(root.len() + 1);
            if !(1..=255).contains(&len) {
                return Err(unsupported(format!(
                    "prefix cannot fit {path} (maximum {} bytes)",
                    path.len() - 2
                )));
            }
            let alias = if len < MIN_HASH_LEN {
                let alias = compact_alias(len, next_rank[len])?;
                next_rank[len] += 1;
                alias
            } else {
                hash_alias(path, nar_hash, len)
            };
            if !names.insert(alias.clone()) {
                return Err(invalid(format!("alias collision for {path}")));
            }
            paths.insert(path.clone(), prefix.join(alias));
        }
        Ok(Self {
            by_source: paths,
            store: None,
        })
    }

    /// Keep every object's own base name under a store directory exactly as
    /// long as `/nix/store`, so hash parts and names stay byte-identical.
    ///
    /// A mention of a store path outside the closure, such as a `.drv` path
    /// or a build-time tool named in a text file, moves with the directory
    /// too. Like a path absent from Nix's sandbox, it does not resolve, and
    /// restoring an output maps it back.
    pub fn store(prefix: &Path, closure: &[StoreObject]) -> io::Result<Self> {
        if prefix.as_os_str().len() != STORE.len() - 1 {
            return Err(invalid("expected a store directory as long as /nix/store"));
        }
        // Spelled plainly, as a join spells it, so every replacement keeps
        // the length of the reference it replaces.
        let plain: PathBuf = prefix.components().collect();
        if !prefix.is_absolute()
            || plain.as_os_str() != prefix.as_os_str()
            || prefix.components().any(|c| c == Component::ParentDir)
        {
            return Err(invalid("expected a plain absolute store directory"));
        }
        // Like `/nix/store`, so ASCII-only strings and text stay valid.
        if !prefix.as_os_str().is_ascii() {
            return Err(invalid("expected an ASCII store directory"));
        }
        let by_source = sources(prefix, closure)?
            .into_keys()
            .map(|path| (path.clone(), prefix.join(&path[STORE.len()..])))
            .collect();
        Ok(Self {
            by_source,
            store: Some(prefix.to_owned()),
        })
    }

    /// Whether this only renames the store directory ([Self::store]), which
    /// keeps every byte offset and length.
    pub fn renames_store(&self) -> bool {
        self.store.is_some()
    }

    /// The local path of a complete, validated `/nix/store/<hash>-<name>`.
    fn target(&self, source: &str) -> Option<Cow<'_, Path>> {
        if let Some(path) = self.by_source.get(source) {
            return Some(Cow::Borrowed(path));
        }
        let store = self.store.as_ref()?;
        let base = source.strip_prefix(STORE)?.as_bytes();
        let valid = base.len() > 33
            && base[32] == b'-'
            && base[..32].iter().all(|b| NIX32.contains(b))
            && base[33..].iter().all(|&b| name_byte(b));
        if !valid || self.case_alias(source) {
            return None;
        }
        Some(Cow::Owned(store.join(&source[STORE.len()..])))
    }

    /// How much of `bytes`, a part of a longer stream, [Self::rewrite] can
    /// rename now. A reference that reaches the end of `bytes` may continue
    /// past it, and while it is no longer than the longest closure path, its
    /// full name decides whether it is a case alias of one. Leave it out.
    pub(super) fn settled(&self, bytes: &[u8]) -> usize {
        let run = bytes.iter().rev().take_while(|&&b| name_byte(b)).count();
        let longest = self.by_source.keys().map(String::len).max().unwrap_or(0);
        match (bytes.len() - run).checked_sub(STORE.len()) {
            Some(start)
                if bytes[start..].starts_with(STORE.as_bytes()) && STORE.len() + run <= longest =>
            {
                start
            }
            _ => bytes.len(),
        }
    }

    /// Whether `source`, a valid store path outside the closure, starts
    /// with a closure object's path in another case. macOS volumes usually
    /// ignore case, so it would reach that object, unlike in Nix's store.
    /// A prefix counts too: the scan joins name bytes that follow a path,
    /// such as a marshal tag, to its name.
    fn case_alias(&self, source: &str) -> bool {
        use std::ops::Bound;
        let object = &source[..STORE.len() + 33];
        self.by_source
            .range::<str, _>((Bound::Included(object), Bound::Unbounded))
            .take_while(|(path, _)| path.starts_with(object))
            .any(|(path, _)| {
                source
                    .get(..path.len())
                    .is_some_and(|head| head != path.as_str() && head.eq_ignore_ascii_case(path))
            })
    }

    /// Replace complete references at exactly the same byte offsets, including
    /// strings used outside loader metadata, e.g. glibc's compiled-in paths.
    pub fn rewrite(&self, bytes: &mut [u8]) -> io::Result<bool> {
        let mut changed = false;
        let mut offset = 0;
        while let Some(range) = next_reference(bytes, offset) {
            let start = range.start;
            offset = range.end;
            let key = std::str::from_utf8(&bytes[start..offset]).unwrap();
            let target = self
                .target(key)
                .ok_or_else(|| invalid(format!("unmapped store reference {key}")))?;
            let target = target.as_os_str().as_bytes();
            if target.len() != offset - start {
                return Err(invalid(format!("{key} maps to a path of another length")));
            }
            bytes[start..offset].copy_from_slice(target);
            changed = true;
        }
        Ok(changed)
    }

    pub fn link(&self, target: &Path, depth: usize) -> io::Result<PathBuf> {
        // The private cache encodes absolute dependency links with exactly
        // enough parents to reach the store. Map the original object name
        // through this closure just like an absolute Nix link.
        if depth > 0
            && let Some(path) = target
                .to_str()
                .and_then(|s| s.strip_prefix(&"../".repeat(depth)))
        {
            if !path.contains('/')
                || path.ends_with("/.")
                || path.split('/').any(|c| matches!(c, "" | ".."))
            {
                return Err(unsupported("invalid dependency symlink"));
            }
            return self.link(Path::new(&format!("{STORE}{path}")), depth);
        }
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
                .target(&source)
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
