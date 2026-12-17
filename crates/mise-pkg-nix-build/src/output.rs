use crate::BuildError;
use memchr::memmem::Finder;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

/// Hash sorted relative paths, entry kinds, file and directory modes and payloads. Links
/// contribute their targets as written, never the target file's contents.
pub(super) fn digest(root: &Path, inputs: &[PathBuf]) -> Result<[u8; 32], BuildError> {
    if !root
        .symlink_metadata()
        .is_ok_and(|m| m.is_file() || m.is_dir())
    {
        return Err(BuildError::Output(root.into()));
    }
    let mut roots = inputs.to_vec();
    roots.push(root.to_owned());
    let mut hash = Sha256::new();
    hash.update(b"mise-pkg-private-tree-v1");
    let work = root.with_file_name("work");
    let work = work.as_os_str().as_encoded_bytes();
    let forbidden = [Finder::new(work), Finder::new(b"/nix/store/")];
    let overlap = work.len().max(b"/nix/store/".len()) - 1;
    let mut buffer = vec![0; 16384 + overlap];
    let mut pending = vec![root.to_owned()];
    while let Some(path) = pending.pop() {
        let meta = path.symlink_metadata()?;
        let relative = path
            .strip_prefix(root)
            .unwrap()
            .as_os_str()
            .as_encoded_bytes();
        hash.update((relative.len() as u64).to_le_bytes());
        hash.update(relative);
        if meta.is_dir() {
            hash.update(b"d");
            hash_mode(&mut hash, &meta);
            let mut children = fs::read_dir(&path)?
                .map(|entry| entry.map(|e| e.path()))
                .collect::<Result<Vec<_>, _>>()?;
            children.sort_unstable();
            pending.extend(children);
        } else if meta.is_symlink() {
            crate::paths::resolve(&path, &roots).map_err(|_| BuildError::Output(path.clone()))?;
            let target = fs::read_link(path)?;
            let bytes = target.as_os_str().as_encoded_bytes();
            hash.update(b"l");
            hash.update((bytes.len() as u64).to_le_bytes());
            hash.update(bytes);
        } else if meta.is_file() {
            hash.update(b"f");
            hash_mode(&mut hash, &meta);
            hash.update(meta.len().to_le_bytes());
            let mut file = File::open(&path)?;
            let mut total = 0;
            let mut kept = 0;
            loop {
                let n = file.read(&mut buffer[kept..])?;
                if n == 0 {
                    break;
                }
                let end = kept + n;
                if forbidden
                    .iter()
                    .any(|needle| needle.find(&buffer[..end]).is_some())
                {
                    return Err(BuildError::Output(path));
                }
                hash.update(&buffer[kept..end]);
                // Carry partial matches across reads, even after a short read.
                kept = end.min(overlap);
                buffer.copy_within(end - kept..end, 0);
                total += n as u64;
            }
            if total != meta.len() {
                return Err(BuildError::Output(path));
            }
        } else {
            return Err(BuildError::Output(path));
        }
    }
    Ok(hash.finalize().into())
}

fn hash_mode(hash: &mut Sha256, meta: &fs::Metadata) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        hash.update(meta.permissions().mode().to_le_bytes());
    }
    #[cfg(not(unix))]
    hash.update([u8::from(meta.permissions().readonly())]);
}

const STORE: &[u8] = b"/nix/store/";
const NIX32: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";
/// Bytes needed to recognize `/nix/store/<hash>-`.
const REFERENCE: usize = STORE.len() + 33;

fn nix32_byte(b: u8) -> bool {
    NIX32.contains(&b)
}

/// Finds the hash parts of candidate paths in a byte stream, as Nix does,
/// and any complete store reference to another path.
pub(super) struct Scanner<'a> {
    candidates: &'a BTreeMap<[u8; 32], String>,
    found: BTreeSet<String>,
    foreign: Option<String>,
    window: Vec<u8>,
}

impl<'a> Scanner<'a> {
    pub(super) fn new(candidates: &'a BTreeMap<[u8; 32], String>) -> Self {
        Self {
            candidates,
            found: BTreeSet::new(),
            foreign: None,
            window: Vec::new(),
        }
    }

    /// Matches can span calls. The last bytes of each call are scanned again
    /// with the next one, which can only repeat a match.
    pub(super) fn feed(&mut self, bytes: &[u8]) {
        self.window.extend_from_slice(bytes);
        let data = &self.window;
        // Look at the last byte of each 32-byte window first and skip past
        // any byte outside the alphabet.
        let mut i = 0;
        while i + 32 <= data.len() {
            if let Some(bad) = data[i..i + 32].iter().rposition(|&b| !nix32_byte(b)) {
                i += bad + 1;
                continue;
            }
            if let Some(path) = self.candidates.get(&data[i..i + 32]) {
                self.found.insert(path.clone());
            }
            i += 1;
        }
        if self.foreign.is_none() {
            for start in memchr::memmem::find_iter(data, STORE) {
                let Some(tail) = data.get(start + STORE.len()..start + REFERENCE) else {
                    break;
                };
                if tail[32] == b'-'
                    && tail[..32].iter().copied().all(nix32_byte)
                    && !self.candidates.contains_key(&tail[..32])
                {
                    let name = String::from_utf8_lossy(&tail[..32]);
                    self.foreign = Some(format!("/nix/store/{name}-…"));
                    break;
                }
            }
        }
        let keep = self.window.len().min(REFERENCE - 1);
        self.window.drain(..self.window.len() - keep);
    }

    pub(super) fn finish(self) -> Result<BTreeSet<String>, String> {
        match self.foreign {
            Some(reference) => Err(reference),
            None => Ok(self.found),
        }
    }
}

struct Nar<'a> {
    hash: Sha256,
    scanner: Scanner<'a>,
    candidates: &'a BTreeMap<[u8; 32], String>,
}

impl Nar<'_> {
    fn write(&mut self, bytes: &[u8]) {
        self.hash.update(bytes);
        self.scanner.feed(bytes);
    }

    fn string(&mut self, bytes: &[u8]) {
        self.write(&(bytes.len() as u64).to_le_bytes());
        self.write(bytes);
        self.write(&[0; 8][..(8 - bytes.len() % 8) % 8]);
    }

    fn node(&mut self, path: &Path, depth: usize) -> Result<(), BuildError> {
        let invalid = || BuildError::Output(path.to_owned());
        if depth > 256 {
            return Err(invalid());
        }
        let meta = path.symlink_metadata()?;
        self.string(b"(");
        self.string(b"type");
        if meta.is_dir() {
            self.string(b"directory");
            let mut names = fs::read_dir(path)?
                .map(|entry| entry.map(|e| e.file_name()))
                .collect::<Result<Vec<_>, _>>()?;
            names.sort_unstable();
            for name in names {
                self.string(b"entry");
                self.string(b"(");
                self.string(b"name");
                self.string(name.as_encoded_bytes());
                self.string(b"node");
                self.node(&path.join(name), depth + 1)?;
                self.string(b")");
            }
        } else if meta.is_file() {
            self.string(b"regular");
            if executable(&meta) {
                self.string(b"executable");
                self.string(b"");
            }
            self.string(b"contents");
            self.write(&meta.len().to_le_bytes());
            let mut file = File::open(path)?;
            let mut buffer = vec![0; 65536];
            let mut total = 0;
            loop {
                let n = file.read(&mut buffer)?;
                if n == 0 {
                    break;
                }
                self.write(&buffer[..n]);
                total += n as u64;
            }
            if total != meta.len() {
                return Err(invalid());
            }
            self.write(&[0; 8][..((8 - meta.len() % 8) % 8) as usize]);
        } else if meta.is_symlink() && depth > 0 {
            let target = fs::read_link(path)?;
            if !self.link_allowed(&target, depth) {
                return Err(invalid());
            }
            self.string(b"symlink");
            self.string(b"target");
            self.string(target.as_os_str().as_encoded_bytes());
        } else {
            return Err(invalid());
        }
        self.string(b")");
        Ok(())
    }

    /// The same links relocation accepts: absolute links into a candidate
    /// object, or relative links that stay inside this object.
    fn link_allowed(&self, target: &Path, depth: usize) -> bool {
        if target.is_absolute() {
            let Ok(relative) = target.strip_prefix("/nix/store") else {
                return false;
            };
            return match relative.components().next() {
                Some(Component::Normal(name)) => {
                    let name = name.as_encoded_bytes();
                    name.len() > 33
                        && self
                            .candidates
                            .get(&name[..32])
                            .is_some_and(|path| path.as_bytes()[STORE.len()..] == *name)
                        && !target.components().any(|c| c == Component::ParentDir)
                }
                _ => false,
            };
        }
        let mut parents = depth - 1;
        for part in target.components() {
            match part {
                Component::ParentDir if parents > 0 => parents -= 1,
                Component::ParentDir => return false,
                Component::Normal(_) => parents = 0,
                _ => {}
            }
        }
        !target.as_os_str().is_empty()
    }
}

fn executable(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o100 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        false
    }
}

/// Serialize an unrelocated output as a NAR. Returns its SHA-256 and the
/// candidate store paths whose hash parts occur in it. The root must be a
/// regular file or directory. Special files, links leaving the output or the
/// candidates and complete references to any other store path are rejected.
pub(super) fn audit_store(
    root: &Path,
    candidates: &BTreeMap<[u8; 32], String>,
) -> Result<([u8; 32], BTreeSet<String>), BuildError> {
    let mut nar = Nar {
        hash: Sha256::new(),
        scanner: Scanner::new(candidates),
        candidates,
    };
    nar.string(b"nix-archive-1");
    nar.node(root, 0)?;
    let Nar { hash, scanner, .. } = nar;
    let references = scanner
        .finish()
        .map_err(|reference| BuildError::Reference {
            output: root.to_owned(),
            reference,
        })?;
    Ok((hash.finalize().into(), references))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    const A: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-a";
    const SELF: &str = "/nix/store/ssssssssssssssssssssssssssssssss-self";

    fn candidates() -> BTreeMap<[u8; 32], String> {
        [A, SELF]
            .map(|p| (p.as_bytes()[11..43].try_into().unwrap(), p.to_owned()))
            .into()
    }

    #[test]
    fn hash_parts_are_found_across_chunk_boundaries() {
        let candidates = candidates();
        for split in 0..=60 {
            let text = format!("xx {SELF}/bin -L{}", &A[11..43]);
            let mut scanner = Scanner::new(&candidates);
            for chunk in text.as_bytes()[..split.min(text.len())]
                .chunks(7)
                .chain([&text.as_bytes()[split.min(text.len())..]])
            {
                scanner.feed(chunk);
            }
            let found = scanner.finish().unwrap();
            assert_eq!(found, BTreeSet::from([A.into(), SELF.into()]), "{split}");
        }
    }

    #[test]
    fn only_complete_references_to_other_paths_are_rejected() {
        let candidates = candidates();
        let scan = |text: &str| {
            let mut scanner = Scanner::new(&candidates);
            for byte in text.as_bytes() {
                scanner.feed(std::slice::from_ref(byte));
            }
            scanner.finish()
        };
        let other = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-b";
        assert!(scan(&format!("ok {A} then {other}/lib")).is_err());
        // Mentions of the store, scrubbed hashes and partial names are inert.
        for text in [
            "/nix/store/",
            "/nix/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-scrubbed",
            "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-short",
            "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        ] {
            assert_eq!(scan(text), Ok(BTreeSet::new()), "{text}");
        }
    }

    fn token(out: &mut Vec<u8>, bytes: &[u8]) {
        out.extend((bytes.len() as u64).to_le_bytes());
        out.extend(bytes);
        out.extend(&[0; 8][..(8 - bytes.len() % 8) % 8]);
    }

    #[test]
    fn audit_hashes_the_nar_and_checks_links() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("out");
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::write(root.join("bin/run"), format!("#!{A}/bin/sh\n")).unwrap();
        fs::set_permissions(root.join("bin/run"), fs::Permissions::from_mode(0o755)).unwrap();
        symlink("run", root.join("bin/alias")).unwrap();
        let mut nar = Vec::new();
        let contents = format!("#!{A}/bin/sh\n");
        for t in [
            "nix-archive-1",
            "(",
            "type",
            "directory",
            "entry",
            "(",
            "name",
            "bin",
            "node",
            "(",
            "type",
            "directory",
            "entry",
            "(",
            "name",
            "alias",
            "node",
            "(",
            "type",
            "symlink",
            "target",
            "run",
            ")",
            ")",
            "entry",
            "(",
            "name",
            "run",
            "node",
            "(",
            "type",
            "regular",
            "executable",
            "",
            "contents",
            &contents,
            ")",
            ")",
            ")",
            ")",
            ")",
        ] {
            token(&mut nar, t.as_bytes());
        }
        let candidates = candidates();
        let (hash, references) = audit_store(&root, &candidates).unwrap();
        assert_eq!(hash, <[u8; 32]>::from(Sha256::digest(&nar)));
        assert_eq!(references, BTreeSet::from([A.to_owned()]));

        for (target, ok) in [
            (format!("{A}/bin/sh"), true),
            (SELF.into(), true),
            ("../bin/run".into(), false),
            ("/etc/passwd".into(), false),
            (
                "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-b".into(),
                false,
            ),
            (format!("{A}/../x"), false),
        ] {
            let link = root.join("link");
            symlink(&target, &link).unwrap();
            assert_eq!(audit_store(&root, &candidates).is_ok(), ok, "{target}");
            fs::remove_file(link).unwrap();
        }
        symlink("../run", root.join("bin/up")).unwrap();
        assert!(audit_store(&root, &candidates).is_ok());
        let link = tmp.path().join("link");
        symlink("out", &link).unwrap();
        assert!(audit_store(&link, &candidates).is_err());
    }
}
