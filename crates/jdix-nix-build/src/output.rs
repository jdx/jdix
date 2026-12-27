use crate::BuildError;
use jdix_core::{is_fhs_link, is_fhs_link_at, is_system_link, is_system_link_at};
use memchr::memmem::Finder;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod modes;

/// Hash sorted relative paths, entry kinds, file and directory modes and payloads. Links
/// contribute their targets as written, never the target file's contents.
pub(super) fn digest(root: &Path, inputs: &[PathBuf]) -> Result<[u8; 32], BuildError> {
    if !root
        .symlink_metadata()
        .is_ok_and(|m| m.is_file() || m.is_dir() || m.is_symlink())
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
            let target = fs::read_link(&path)?;
            // Not the relative one, which only has a meaning in /nix/store.
            let bytes = target.as_os_str().as_encoded_bytes();
            let kept = path != root && (is_system_link(bytes) || is_fhs_link(relative, bytes));
            if !kept {
                crate::paths::resolve(&path, &roots)
                    .map_err(|_| BuildError::Output(path.clone()))?;
            }
            if path == root && !target.is_absolute() {
                return Err(BuildError::Output(path));
            }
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
/// Longest store base name: a 32-byte hash, a dash and 211 name bytes.
const MAX_NAME: usize = 244;
/// Bytes kept between reads, enough for a store directory and a whole name.
const KEEP: usize = STORE.len() + MAX_NAME;
/// Distinct dangling references one output may contain, as for relocation.
const MAX_DANGLING: usize = 4096;
/// Total length of the distinct dangling references one output may contain,
/// as for relocation: room for [MAX_DANGLING] paths with 4096-byte names.
/// Nix sets no limit, and a single name may use all of it, as nixpkgs' wrapper
/// tests do with 5000 bytes. It bounds memory, since a name that spans reads
/// is kept whole until it ends. More fails the audit.
const MAX_DANGLING_BYTES: usize = MAX_DANGLING * (STORE.len() + 4096);

/// Which bytes are in [NIX32]. The scanner asks for almost every byte of an
/// output, and searching the alphabet each time costs more than hashing.
const IS_NIX32: [bool; 256] = {
    let mut table = [false; 256];
    let mut i = 0;
    while i < NIX32.len() {
        table[NIX32[i] as usize] = true;
        i += 1;
    }
    table
};

fn nix32_byte(b: u8) -> bool {
    IS_NIX32[usize::from(b)]
}

fn name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"+-._?=".contains(&b)
}

/// Finds the hash parts of candidate paths in a byte stream, as Nix does,
/// and any complete store reference to another path.
pub(super) struct Scanner<'a> {
    candidates: &'a BTreeMap<[u8; 32], String>,
    found: BTreeSet<String>,
    dangling: BTreeSet<String>,
    /// Total length of [Self::dangling].
    dangling_bytes: usize,
    foreign: Option<String>,
    window: Vec<u8>,
    /// Where the next unchecked 32-byte window of [Self::window] starts.
    hashed: usize,
    /// The start in [Self::window] of a name the last read left open, and
    /// how many name bytes it had then, so a long name is not counted again.
    open: Option<(usize, usize)>,
    #[cfg(test)]
    feeds: usize,
}

impl<'a> Scanner<'a> {
    pub(super) fn new(candidates: &'a BTreeMap<[u8; 32], String>) -> Self {
        Self {
            candidates,
            found: BTreeSet::new(),
            dangling: BTreeSet::new(),
            dangling_bytes: 0,
            foreign: None,
            window: Vec::new(),
            hashed: 0,
            open: None,
            #[cfg(test)]
            feeds: 0,
        }
    }

    /// Matches can span calls. The last bytes of each call are scanned again
    /// with the next one, which can only repeat a match.
    pub(super) fn feed(&mut self, bytes: &[u8]) {
        #[cfg(test)]
        {
            self.feeds += 1;
        }
        self.window.extend_from_slice(bytes);
        let data = &self.window;
        // Look at the last byte of each 32-byte window first and skip past
        // any byte outside the alphabet. Bytes kept from earlier calls were
        // checked then, so a long name kept whole is not scanned again.
        let mut i = self.hashed;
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
        let unfinished = self.check_paths(false);
        let len = self.window.len();
        let keep_from = unfinished.unwrap_or(len).min(len - len.min(KEEP));
        self.window.drain(..keep_from);
        self.hashed = i.saturating_sub(keep_from);
        self.open = unfinished
            .zip(self.open)
            .map(|(start, (_, n))| (start - keep_from, n));
    }

    /// Check complete `/nix/store/<hash>-<name>` references against the
    /// exact candidate paths, as relocation will. A name that may continue
    /// in the next read is checked then: its start is returned, so the
    /// window keeps it whole. A path whose hash part names no
    /// candidate is text to Nix. Record it as dangling, never as a reference.
    /// A candidate's path followed by more name bytes, such as
    /// `<hash>-strip.sh-config`, is that reference with a suffix, which
    /// relocation keeps. Another name with a candidate's hash part is
    /// recorded as dangling, as relocation maps it to the reserved namespace.
    fn check_paths(&mut self, end: bool) -> Option<usize> {
        let data = &self.window;
        let mut offset = 0;
        while self.foreign.is_none()
            && let Some(position) = memchr::memmem::find(&data[offset..], STORE)
        {
            let start = offset + position;
            let tail = &data[start + STORE.len()..];
            let counted = match self.open {
                Some((at, n)) if at == start => n,
                _ => 0,
            };
            let n = counted
                + tail[counted..]
                    .iter()
                    .take_while(|&&b| name_byte(b))
                    .count();
            let shaped = n > 33 && tail[32] == b'-' && tail[..32].iter().copied().all(nix32_byte);
            let open = n == tail.len() && !end;
            // Ignore mentions of the store directory and scrubbed hashes,
            // however long, once their shape shows they are not references.
            // Resume at the final slash, which can begin the next reference,
            // as in `/nix/store/nix/store/<hash>-x`.
            if !shaped && !(open && n <= 33) {
                offset = start + STORE.len() - 1;
                continue;
            }
            // Shortened, as the name may be long.
            let overflow = |what: &str| {
                format!(
                    "/nix/store/{}-... (more than {what} of dangling store paths)",
                    String::from_utf8_lossy(&tail[..32])
                )
            };
            if shaped && STORE.len() + n > MAX_DANGLING_BYTES {
                self.foreign = Some(overflow(&format!("{MAX_DANGLING_BYTES} bytes")));
                break;
            }
            if open {
                self.open = Some((start, n));
                return Some(start);
            }
            let name = &tail[..n];
            let path = || format!("/nix/store/{}", String::from_utf8_lossy(name));
            match self.candidates.get(&name[..32]) {
                Some(candidate) if name.starts_with(&candidate.as_bytes()[STORE.len()..]) => {}
                _ => {
                    let path = path();
                    let bytes = self.dangling_bytes + path.len();
                    if self.dangling.contains(&path) {
                        // Seen before, or kept from the previous read.
                    } else if self.dangling.len() == MAX_DANGLING {
                        self.foreign = Some(overflow(&MAX_DANGLING.to_string()));
                    } else if bytes > MAX_DANGLING_BYTES {
                        self.foreign = Some(overflow(&format!("{MAX_DANGLING_BYTES} bytes")));
                    } else {
                        self.dangling_bytes = bytes;
                        self.dangling.insert(path);
                    }
                }
            }
            offset = start + STORE.len() + n;
        }
        None
    }

    /// The references found by hash, and the dangling store paths.
    pub(super) fn finish(mut self) -> Result<(BTreeSet<String>, BTreeSet<String>), String> {
        self.check_paths(true);
        match self.foreign {
            Some(reference) => Err(reference),
            None => Ok((self.found, self.dangling)),
        }
    }
}

/// A built output's NAR hash and size and the store paths it references.
pub(super) struct Audit {
    pub nar_sha256: [u8; 32],
    pub nar_size: u64,
    pub references: BTreeSet<String>,
    /// Store paths in the output that name no input or output, so they never
    /// enter a closure. One with a candidate's hash part still puts that
    /// candidate in [Self::references], as in Nix.
    pub dangling: BTreeSet<String>,
}

/// How much of a NAR to collect before hashing and scanning it.
const CHUNK: usize = 65536;

struct Nar<'a> {
    /// [CHUNK] bytes, of which the first [Self::filled] are the end of the
    /// NAR so far, not yet hashed or scanned. The NAR of an output with many
    /// small entries is mostly short strings, and on every call the scanner
    /// searches up to [KEEP] earlier bytes again.
    buffer: Vec<u8>,
    filled: usize,
    hash: Sha256,
    size: u64,
    scanner: Scanner<'a>,
    candidates: &'a BTreeMap<[u8; 32], String>,
}

impl<'a> Nar<'a> {
    fn new(candidates: &'a BTreeMap<[u8; 32], String>) -> Self {
        Self {
            buffer: vec![0; CHUNK],
            filled: 0,
            hash: Sha256::new(),
            size: 0,
            scanner: Scanner::new(candidates),
            candidates,
        }
    }

    fn write(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let room = self.room();
            let n = room.len().min(bytes.len());
            room[..n].copy_from_slice(&bytes[..n]);
            self.filled += n;
            bytes = &bytes[n..];
        }
    }

    /// Where the next bytes of the NAR go. Never empty.
    fn room(&mut self) -> &mut [u8] {
        if self.filled == self.buffer.len() {
            self.flush();
        }
        &mut self.buffer[self.filled..]
    }

    /// Hash and scan what [Self::buffer] holds.
    fn flush(&mut self) {
        let bytes = &self.buffer[..self.filled];
        self.hash.update(bytes);
        self.size += bytes.len() as u64;
        self.scanner.feed(bytes);
        self.filled = 0;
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
            if executable(&meta).ok_or_else(invalid)? {
                self.string(b"executable");
                self.string(b"");
            }
            self.string(b"contents");
            self.write(&meta.len().to_le_bytes());
            let mut file = File::open(path)?;
            let mut total = 0;
            loop {
                let n = file.read(self.room())?;
                if n == 0 {
                    break;
                }
                self.filled += n;
                total += n as u64;
            }
            if total != meta.len() {
                return Err(invalid());
            }
            self.write(&[0; 8][..((8 - meta.len() % 8) % 8) as usize]);
        } else if meta.is_symlink() {
            let target = fs::read_link(path)?;
            let self_root = depth == 0
                && path.file_name().is_some_and(|own| {
                    target
                        .strip_prefix("/nix/store")
                        .ok()
                        .and_then(|r| r.components().next())
                        == Some(Component::Normal(own))
                });
            if self_root || !self.link_allowed(path, &target, depth) {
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

    fn candidate(&self, name: &[u8]) -> bool {
        name.len() > 33
            && self
                .candidates
                .get(&name[..32])
                .is_some_and(|path| path.as_bytes()[STORE.len()..] == *name)
    }

    /// The same links relocation accepts: absolute links into a candidate
    /// object, relative links with exactly enough parents to reach the store
    /// and continue into a candidate, or relative links that stay inside this
    /// object. A root link must be an absolute link into a candidate. Any
    /// other link may name one of the files of the system that NixOS links to
    /// ([is_system_link_at]), or be one of nixpkgs' `buildFHSEnv` ([is_fhs_link_at]).
    fn link_allowed(&self, path: &Path, target: &Path, depth: usize) -> bool {
        if is_system_link_at(target.as_os_str().as_encoded_bytes(), depth)
            || is_fhs_link_at(path, depth, target)
        {
            return true;
        }
        if target.is_absolute() {
            let Ok(relative) = target.strip_prefix("/nix/store") else {
                return false;
            };
            return match relative.components().next() {
                Some(Component::Normal(name)) => {
                    self.candidate(name.as_encoded_bytes())
                        && !target.components().any(|c| c == Component::ParentDir)
                        && (depth > 0
                            || target
                                .to_str()
                                .and_then(|s| s.strip_prefix("/nix/store/"))
                                .is_some_and(|path| match path.split_once('/') {
                                    Some((_, suffix)) => {
                                        suffix != "."
                                            && !suffix.ends_with("/.")
                                            && !suffix.split('/').any(|c| matches!(c, "" | ".."))
                                    }
                                    None => true,
                                }))
                }
                _ => false,
            };
        }
        if depth == 0 {
            return false;
        }
        if let Some(path) = target
            .to_str()
            .and_then(|s| s.strip_prefix(&"../".repeat(depth)))
        {
            return path.split_once('/').is_some_and(|(name, _)| {
                self.candidate(name.as_bytes())
                    && !path.ends_with("/.")
                    && !path.split('/').any(|c| matches!(c, "" | ".."))
            });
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

/// Only Nix's canonical file modes, so that the NAR's executable flag and
/// relocation's published mode cannot disagree for the same identity.
fn executable(meta: &fs::Metadata) -> Option<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        match meta.permissions().mode() & 0o7777 {
            0o444 => Some(false),
            0o555 => Some(true),
            _ => None,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        Some(false)
    }
}

/// Whether there is anything at `path`. A link is not followed.
#[cfg(not(target_os = "macos"))]
pub(crate) fn exists(path: &Path) -> std::io::Result<bool> {
    match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        result => result.map(|_| true),
    }
}

/// Give this user access to everything in the tree at `path`: search, read
/// and write on directories, read on files. A builder may leave neither, as
/// `cp -r` of a store path does, but moving a directory needs write access to
/// it, and the audit reads every file. Links are never followed. Nothing else
/// may change the tree meanwhile: its builder must be gone or locked out.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn open_up(path: &Path) -> std::io::Result<()> {
    modes::open_up(path)
}

/// Give a finished output the modes and times that Nix gives it, whatever its
/// builder left. Directories become 0555. Regular files become read-only, and
/// executable for everyone exactly when the owner could execute them. Files,
/// directories and symlinks are last modified one second after the Unix epoch.
/// Links are never followed.
///
/// A NAR doesn't record the modes of directories, but a later build sees them
/// and may copy them, for example into an initrd. The tree can't be changed
/// afterwards, and some systems refuse to move it, so do that first. Remove it
/// with [jdix_relocate::remove_tree].
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn canonicalize(path: &Path) -> Result<(), BuildError> {
    Ok(modes::canonicalize(path)?)
}

/// These builds don't run here, and the modes of other systems differ.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn canonicalize(path: &Path) -> Result<(), BuildError> {
    path.symlink_metadata()?;
    Ok(())
}

/// Copy what a NAR holds of the tree at `from` to `to`, which must not exist.
/// Links are copied as links. The copy shares no file with the original, though
/// some file systems let both use the same blocks until one changes.
pub(crate) fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut pending = vec![(from.to_owned(), to.to_owned())];
    while let Some((from, to)) = pending.pop() {
        let meta = from.symlink_metadata()?;
        if meta.is_dir() {
            // Writable until [canonicalize] seals it.
            fs::create_dir(&to)?;
            for entry in fs::read_dir(&from)? {
                let entry = entry?;
                pending.push((entry.path(), to.join(entry.file_name())));
            }
        } else if meta.is_symlink() {
            #[cfg(unix)]
            std::os::unix::fs::symlink(fs::read_link(&from)?, &to)?;
            #[cfg(not(unix))]
            return Err(std::io::ErrorKind::Unsupported.into());
        } else if meta.is_file() {
            fs::copy(&from, &to)?;
        } else {
            return Err(std::io::Error::other(format!(
                "unsupported file type: {}",
                from.display()
            )));
        }
    }
    Ok(())
}

/// The NAR digest of a fixed output, whose contents are pinned by its hash
/// rather than audited for references. The root must be a regular file,
/// directory or symlink. Links are hashed as data and never followed. As in
/// Nix, a file is executable exactly when its owner can execute it.
pub(crate) fn nar_digest<D: Digest>(root: &Path) -> Result<sha2::digest::Output<D>, BuildError> {
    let mut hash = D::new();
    nar_write(root, &mut DigestWriter(&mut hash))?;
    Ok(hash.finalize())
}

/// The size of an object's NAR, under the same rules as [nar_digest].
pub(crate) fn nar_size(root: &Path) -> Result<u64, BuildError> {
    struct Counter(u64);
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len() as u64;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    nar_write(root, &mut counter)?;
    Ok(counter.0)
}

pub(crate) fn nar_write<W: std::io::Write>(root: &Path, hash: &mut W) -> Result<(), BuildError> {
    struct Plain<'a, W>(&'a mut W);
    impl<W: std::io::Write> std::io::Write for Plain<'_, W> {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.write(bytes)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.0.flush()
        }
    }
    impl<W: std::io::Write> NarSink for Plain<'_, W> {}
    nar_walk(root, &mut Plain(hash))
}

/// Receives a NAR in order, and can see which bytes are a link's target or
/// a file's contents.
pub(crate) trait NarSink: std::io::Write + Sized {
    /// The target of a symlink `depth` components below the root.
    fn link(&mut self, target: &[u8], _depth: usize) -> std::io::Result<()> {
        nar_string(self, target)
    }

    /// The contents of a regular file, without their length and padding.
    /// Returns the number of bytes copied.
    fn contents(&mut self, file: &mut File) -> std::io::Result<u64> {
        std::io::copy(file, self)
    }
}

/// A length-prefixed, zero-padded NAR string.
pub(crate) fn nar_string<W: std::io::Write>(hash: &mut W, bytes: &[u8]) -> std::io::Result<()> {
    hash.write_all(&(bytes.len() as u64).to_le_bytes())?;
    hash.write_all(bytes)?;
    hash.write_all(&[0; 8][..(8 - bytes.len() % 8) % 8])
}

/// Serialize an object as a NAR, under the same rules as [nar_digest].
pub(crate) fn nar_walk<W: NarSink>(root: &Path, hash: &mut W) -> Result<(), BuildError> {
    use nar_string as string;
    string(hash, b"nix-archive-1")?;
    // Directory entries are closed after their children.
    enum Step {
        Open(PathBuf, usize),
        Close(usize),
    }
    let mut pending = vec![Step::Open(root.to_owned(), 0)];
    while let Some(step) = pending.pop() {
        let (path, depth) = match step {
            Step::Open(path, depth) => (path, depth),
            Step::Close(depth) => {
                string(hash, b")")?;
                if depth > 0 {
                    string(hash, b")")?;
                }
                continue;
            }
        };
        let invalid = || BuildError::Output(path.clone());
        if depth > 256 {
            return Err(invalid());
        }
        let meta = path.symlink_metadata()?;
        if depth > 0 {
            string(hash, b"entry")?;
            string(hash, b"(")?;
            string(hash, b"name")?;
            string(hash, path.file_name().unwrap().as_encoded_bytes())?;
            string(hash, b"node")?;
        }
        string(hash, b"(")?;
        string(hash, b"type")?;
        if meta.is_dir() {
            string(hash, b"directory")?;
            let mut names = fs::read_dir(&path)?
                .map(|entry| entry.map(|e| e.file_name()))
                .collect::<Result<Vec<_>, _>>()?;
            names.sort_unstable();
            pending.push(Step::Close(depth));
            pending.extend(
                names
                    .into_iter()
                    .rev()
                    .map(|name| Step::Open(path.join(name), depth + 1)),
            );
            continue;
        }
        if meta.is_file() {
            string(hash, b"regular")?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if meta.permissions().mode() & 0o100 != 0 {
                    string(hash, b"executable")?;
                    string(hash, b"")?;
                }
            }
            string(hash, b"contents")?;
            hash.write_all(&meta.len().to_le_bytes())?;
            let copied = hash.contents(&mut File::open(&path)?)?;
            if copied != meta.len() {
                return Err(invalid());
            }
            hash.write_all(&[0; 8][..((8 - meta.len() % 8) % 8) as usize])?;
        } else if meta.is_symlink() {
            string(hash, b"symlink")?;
            string(hash, b"target")?;
            hash.link(fs::read_link(&path)?.as_os_str().as_encoded_bytes(), depth)?;
        } else {
            return Err(invalid());
        }
        string(hash, b")")?;
        if depth > 0 {
            string(hash, b")")?;
        }
    }
    Ok(())
}

/// Feeds written bytes into a digest.
pub(super) struct DigestWriter<'a, D>(pub &'a mut D);

impl<D: Digest> std::io::Write for DigestWriter<'_, D> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Serialize an unrelocated output as a NAR. Returns its SHA-256 and the
/// candidate store paths whose hash parts occur in it. The root must be a
/// regular file, directory or symlink and every file mode canonical. Special files,
/// links leaving the output or the candidates and too many dangling store
/// paths are rejected.
pub(super) fn audit_store(
    root: &Path,
    candidates: &BTreeMap<[u8; 32], String>,
) -> Result<Audit, BuildError> {
    let mut nar = Nar::new(candidates);
    nar.string(b"nix-archive-1");
    nar.node(root, 0)?;
    nar.flush();
    let Nar {
        hash,
        size,
        scanner,
        ..
    } = nar;
    let (references, dangling) = scanner
        .finish()
        .map_err(|reference| BuildError::Reference {
            output: root.to_owned(),
            reference,
        })?;
    Ok(Audit {
        nar_sha256: hash.finalize().into(),
        nar_size: size,
        references,
        dangling,
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::test_support::temp_dir;
    use std::os::unix::fs::{PermissionsExt, symlink};

    const A: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-a";
    const SELF: &str = "/nix/store/ssssssssssssssssssssssssssssssss-self";

    fn candidates() -> BTreeMap<[u8; 32], String> {
        [A, SELF]
            .map(|p| (p.as_bytes()[11..43].try_into().unwrap(), p.to_owned()))
            .into()
    }

    #[test]
    fn a_copy_has_the_same_nar_and_no_shared_file() {
        use std::os::unix::fs::MetadataExt;
        let tmp = temp_dir();
        let (from, to) = (tmp.path().join("from"), tmp.path().join("to"));
        fs::create_dir_all(from.join("dir/empty")).unwrap();
        fs::write(from.join("dir/data"), "data").unwrap();
        fs::write(from.join("run"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(from.join("run"), fs::Permissions::from_mode(0o755)).unwrap();
        symlink("dir/data", from.join("link")).unwrap();
        symlink("/nowhere", from.join("broken")).unwrap();
        canonicalize(&from).unwrap();
        copy_tree(&from, &to).unwrap();
        canonicalize(&to).unwrap();
        let digest = |path: &Path| nar_digest::<sha2::Sha256>(path).unwrap();
        assert_eq!(digest(&from), digest(&to));
        assert_eq!(
            fs::read_link(to.join("link")).unwrap(),
            Path::new("dir/data")
        );
        let inode = |path: &Path| path.symlink_metadata().unwrap().ino();
        assert_ne!(inode(&from.join("dir/data")), inode(&to.join("dir/data")));
        // An existing target is refused.
        assert!(copy_tree(&from, &to).is_err());
        let socket = tmp.path().join("s");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        assert!(copy_tree(&socket, &tmp.path().join("new")).is_err());
    }

    // Outputs may nest 256 levels, more than a process may hold open.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn canonicalizes_deep_outputs_with_few_descriptors() {
        if !crate::test_support::with_descriptor_limit(64) {
            return;
        }
        let tmp = temp_dir();
        let mut dir = tmp.path().join("out");
        for _ in 0..200 {
            dir.push("d");
        }
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("tool"), "x").unwrap();
        fs::set_permissions(dir.join("tool"), fs::Permissions::from_mode(0o744)).unwrap();
        canonicalize(&tmp.path().join("out")).unwrap();
        let mode = fs::metadata(dir.join("tool")).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o555);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_a_missing_output_does_not_exist() {
        let tmp = temp_dir();
        let file = tmp.path().join("file");
        assert!(!exists(&file).unwrap());
        fs::write(&file, "").unwrap();
        assert!(exists(&file).unwrap());
        let link = tmp.path().join("link");
        symlink("missing", &link).unwrap();
        assert!(exists(&link).unwrap());
        // It can't be looked up, which does not say that it is missing.
        exists(&file.join("out")).unwrap_err();
    }

    #[cfg(unix)]
    #[test]
    fn opened_up_outputs_can_be_moved_and_read() {
        let tmp = temp_dir();
        let outside = tmp.path().join("outside");
        fs::write(&outside, "").unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        let chmod = |path: &Path, mode| {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap()
        };
        let root = tmp.path().join("store/out");
        fs::create_dir_all(root.join("closed")).unwrap();
        fs::write(root.join("closed/tool"), "x").unwrap();
        fs::write(root.join("data"), "x").unwrap();
        symlink(&outside, root.join("link")).unwrap();
        chmod(&outside, 0o000);
        chmod(&root.join("closed/tool"), 0o111);
        chmod(&root.join("data"), 0o444);
        chmod(&root.join("closed"), 0o000);
        chmod(&root, 0o555);

        open_up(&root).unwrap();
        let moved = tmp.path().join("out");
        fs::rename(&root, &moved).unwrap();
        assert_eq!(mode(&moved), 0o755);
        assert_eq!(mode(&moved.join("closed")), 0o700);
        // Still executable, and nothing else changes.
        assert_eq!(mode(&moved.join("closed/tool")), 0o511);
        assert_eq!(mode(&moved.join("data")), 0o444);
        assert_eq!(mode(&outside), 0o000);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn directories_get_the_mode_nix_gives_them() {
        let tmp = tempfile::tempdir().unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        let chmod = |path: &Path, mode| {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap()
        };
        let outside = tmp.path().join("outside");
        fs::create_dir_all(outside.join("dir")).unwrap();
        fs::write(outside.join("file"), "x").unwrap();
        let root = tmp.path().join("out");
        fs::create_dir(&root).unwrap();
        let modes = [0o000, 0o500, 0o555, 0o700, 0o755, 0o775, 0o1777];
        for mode in modes {
            let dir = root.join(format!("{mode:o}"));
            fs::create_dir_all(dir.join("sub")).unwrap();
            fs::write(dir.join("sub/file"), "x").unwrap();
            chmod(&dir.join("sub"), mode);
            chmod(&dir, mode);
        }
        symlink(&outside, root.join("dir-link")).unwrap();
        symlink(outside.join("file"), root.join("file-link")).unwrap();
        chmod(&outside.join("dir"), 0o750);
        chmod(&outside.join("file"), 0o640);
        chmod(&outside, 0o750);
        chmod(&root, 0o500);

        open_up(&root).unwrap();
        canonicalize(&root).unwrap();
        // Again changes nothing.
        canonicalize(&root).unwrap();
        assert_eq!(mode(&root), 0o555);
        for name in modes {
            let dir = root.join(format!("{name:o}"));
            assert_eq!(mode(&dir), 0o555, "{name:o}");
            assert_eq!(mode(&dir.join("sub")), 0o555, "{name:o}");
            assert_eq!(mode(&dir.join("sub/file")), 0o444, "{name:o}");
        }
        // Nothing changes through a link.
        assert_eq!(mode(&outside), 0o750);
        assert_eq!(mode(&outside.join("dir")), 0o750);
        assert_eq!(mode(&outside.join("file")), 0o640);
        jdix_relocate::remove_tree(&root).unwrap();
        tmp.close().unwrap();
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn canonicalizes_modes_and_resets_mtimes_to_store_epoch() {
        use std::os::unix::fs::MetadataExt;
        let tmp = temp_dir();
        let root = tmp.path().join("out");
        let sub = root.join("dir");
        let bin = root.join("bin");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&bin).unwrap();
        let data = sub.join("refdb.h");
        let tool = bin.join("tool");
        let link = root.join("link");
        let dangling = root.join("dangling");
        fs::write(&data, "header").unwrap();
        fs::write(&tool, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&data, fs::Permissions::from_mode(0o640)).unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o700)).unwrap();
        symlink("dir/refdb.h", &link).unwrap();
        symlink("missing-target", &dangling).unwrap();

        canonicalize(&root).unwrap();

        for path in [&root, &sub, &bin, &data, &tool, &link, &dangling] {
            let meta = fs::symlink_metadata(path).unwrap();
            assert_eq!(meta.mtime(), 1, "expected mtime 1 for {}", path.display());
            assert_eq!(
                meta.mtime_nsec(),
                0,
                "expected mtime_nsec 0 for {}",
                path.display()
            );
        }
        assert_eq!(
            fs::metadata(&data).unwrap().permissions().mode() & 0o7777,
            0o444
        );
        assert_eq!(
            fs::metadata(&tool).unwrap().permissions().mode() & 0o7777,
            0o555
        );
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
            let (found, dangling) = scanner.finish().unwrap();
            assert_eq!(found, BTreeSet::from([A.into(), SELF.into()]), "{split}");
            assert!(dangling.is_empty());
        }
    }

    #[test]
    fn long_dangling_names_are_kept_whole_across_reads() {
        let candidates = candidates();
        let name = format!("{}-{}", "b".repeat(32), "e".repeat(213));
        let text = format!("{}/nix/store/{name}\n", "x".repeat(65280));
        let mut scanner = Scanner::new(&candidates);
        for chunk in text.as_bytes().chunks(65536) {
            scanner.feed(chunk);
        }
        let path = format!("/nix/store/{name}");
        assert_eq!(
            scanner.finish(),
            Ok((BTreeSet::new(), BTreeSet::from([path])))
        );
        // Like Nix, any name is text when its hash names no candidate, as
        // in nixpkgs' wrapper tests, whole or split. The name is kept whole.
        let long = format!("/nix/store/{}-l{}ng", "b".repeat(32), "o".repeat(5000));
        let text = format!("PATH={long}:{A}/bin\n");
        for size in [1, 7, 4096, text.len()] {
            let mut scanner = Scanner::new(&candidates);
            for chunk in text.as_bytes().chunks(size) {
                scanner.feed(chunk);
            }
            let found = Ok((BTreeSet::from([A.into()]), BTreeSet::from([long.clone()])));
            assert_eq!(scanner.finish(), found, "{size}");
        }
        // The total length of dangling paths is bounded, and a single name
        // can use it up. Errors name only the hash part.
        let name = |n| format!("/nix/store/{}-{}", "b".repeat(32), "o".repeat(n));
        let fits = name(MAX_DANGLING_BYTES - 44);
        assert_eq!(fits.len(), MAX_DANGLING_BYTES);
        for more in ["", " /nix/store/cccccccccccccccccccccccccccccccc-c"] {
            let text = format!("{}{more}", name(MAX_DANGLING_BYTES - 44));
            let mut scanner = Scanner::new(&candidates);
            for chunk in text.as_bytes().chunks(65536) {
                scanner.feed(chunk);
            }
            let result = scanner.finish();
            if more.is_empty() {
                assert_eq!(
                    result,
                    Ok((BTreeSet::new(), BTreeSet::from([fits.clone()])))
                );
            } else {
                assert!(result.unwrap_err().contains("cccc"));
            }
        }
        let mut scanner = Scanner::new(&candidates);
        for chunk in name(MAX_DANGLING_BYTES - 43).as_bytes().chunks(65536) {
            scanner.feed(chunk);
        }
        let error = scanner.finish().unwrap_err();
        assert!(error.len() < 200, "{error}");
        // Long text that is not a reference is inert, as for relocation.
        for text in [
            format!("/nix/store/{}\n", "e".repeat(5000)),
            format!("/nix/store/{}{}\n", "b".repeat(32), "x".repeat(5000)),
        ] {
            for size in [1, 4096, text.len()] {
                let mut scanner = Scanner::new(&candidates);
                for chunk in text.as_bytes().chunks(size) {
                    scanner.feed(chunk);
                }
                assert_eq!(scanner.finish(), Ok(Default::default()), "{size}");
            }
        }
    }

    #[test]
    fn audit_joins_strings_and_files_across_chunks() {
        let candidates = candidates();
        let tmp = temp_dir();
        let other = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-b";
        // Move the entries over a chunk's end one step at a time, so that it
        // falls into a file, a name, a link's target and the framing.
        for pad in (CHUNK - 1200..CHUNK + 64).step_by(72) {
            let root = tmp.path().join(pad.to_string());
            fs::create_dir(&root).unwrap();
            fs::write(root.join("a"), "x".repeat(pad)).unwrap();
            fs::write(root.join("b"), format!("{SELF} {other}")).unwrap();
            fs::write(root.join(format!("c{}", &A[11..])), "").unwrap();
            symlink(format!("{A}/bin"), root.join("d")).unwrap();
            fs::write(root.join("e"), "y".repeat(CHUNK + 1)).unwrap();
            canonicalize(&root).unwrap();
            let audit = audit_store(&root, &candidates).unwrap();
            assert_eq!(
                audit.nar_sha256[..],
                nar_digest::<Sha256>(&root).unwrap()[..],
                "{pad}"
            );
            assert_eq!(audit.nar_size, nar_size(&root).unwrap(), "{pad}");
            assert_eq!(
                audit.references,
                BTreeSet::from([A.to_owned(), SELF.to_owned()]),
                "{pad}"
            );
            assert_eq!(audit.dangling, BTreeSet::from([other.to_owned()]), "{pad}");
        }
    }

    #[test]
    fn audit_scans_whole_chunks_not_every_string() {
        let candidates = candidates();
        let tmp = temp_dir();
        let root = tmp.path().join("out");
        fs::create_dir(&root).unwrap();
        for i in 0..500 {
            symlink(format!("{A}/{i}"), root.join(i.to_string())).unwrap();
        }
        let mut nar = Nar::new(&candidates);
        nar.node(&root, 0).unwrap();
        nar.flush();
        // Five hundred links need thousands of strings.
        assert!(nar.size > CHUNK as u64);
        assert_eq!(nar.scanner.feeds as u64, nar.size.div_ceil(CHUNK as u64));
    }

    #[test]
    fn nix32_bytes_match_the_alphabet() {
        for b in 0..=u8::MAX {
            assert_eq!(nix32_byte(b), NIX32.contains(&b), "{b}");
        }
    }

    #[test]
    fn other_paths_and_same_hash_other_names_are_dangling() {
        let candidates = candidates();
        let scan = |text: &str| {
            let mut scanner = Scanner::new(&candidates);
            for byte in text.as_bytes() {
                scanner.feed(std::slice::from_ref(byte));
            }
            scanner.finish()
        };
        // Like Nix, a hash that names no candidate is not a reference.
        let other = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-b";
        assert_eq!(
            scan(&format!("ok {A} then {other}/lib")),
            Ok((BTreeSet::from([A.into()]), BTreeSet::from([other.into()])))
        );
        // A store directory followed directly by a reference shares a slash.
        let nested = format!("/nix/store{other}/lib");
        let dangling = Ok((BTreeSet::new(), BTreeSet::from([other.into()])));
        assert_eq!(scan(&nested), dangling);
        let mut scanner = Scanner::new(&candidates);
        scanner.feed(nested.as_bytes());
        assert_eq!(scanner.finish(), dangling);
        // A known hash with another name is recorded as dangling, matching
        // prefix relocation. The scanner still records the matched hash part.
        let other_name = format!("{}-other", &A[..43]);
        assert_eq!(
            scan(&format!("{other_name}/bin")),
            Ok((
                BTreeSet::from([A.into()]),
                BTreeSet::from([other_name.clone()])
            ))
        );
        assert_eq!(
            scan(&other_name),
            Ok((BTreeSet::from([A.into()]), BTreeSet::from([other_name])))
        );
        let vendor = "/nix/store/bm28szh8xqb0cf3v9dq3d6qpq6ma8pbx-vendor-cargo-deps";
        let vendor_deps = "/nix/store/bm28szh8xqb0cf3v9dq3d6qpq6ma8pbx-vendor--deps";
        let mut vendor_candidates = BTreeMap::new();
        vendor_candidates.insert(
            vendor.as_bytes()[11..43].try_into().unwrap(),
            vendor.to_owned(),
        );
        let mut scanner = Scanner::new(&vendor_candidates);
        scanner.feed(vendor_deps.as_bytes());
        assert_eq!(
            scanner.finish(),
            Ok((
                BTreeSet::from([vendor.to_owned()]),
                BTreeSet::from([vendor_deps.to_owned()])
            ))
        );
        // A candidate's path with more name bytes is that reference, which
        // relocation maps keeping the suffix (pkg-config-wrapper's
        // `<hash>-strip.sh-config`).
        assert_eq!(
            scan(&format!("{A}-config {A}.d/x")),
            Ok((BTreeSet::from([A.into()]), BTreeSet::new()))
        );
        assert_eq!(
            scan(&format!("{A}/bin {SELF}")),
            Ok((BTreeSet::from([A.into(), SELF.into()]), BTreeSet::new()))
        );
        // The number of distinct dangling paths is bounded.
        let many: String = (0..=MAX_DANGLING)
            .map(|i| format!("/nix/store/{:0>32}-x\n", nix32_number(i)))
            .collect();
        let mut scanner = Scanner::new(&candidates);
        scanner.feed(many.as_bytes());
        assert!(scanner.finish().is_err());
        // Mentions of the store, scrubbed hashes and partial names are inert.
        for text in [
            "/nix/store/",
            "/nix/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-scrubbed",
            "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-short",
            "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-",
        ] {
            assert_eq!(scan(text), Ok(Default::default()), "{text}");
        }
    }

    fn nix32_number(mut n: usize) -> String {
        let mut digits = Vec::new();
        while n > 0 {
            digits.push(NIX32[n % 32]);
            n /= 32;
        }
        digits.reverse();
        String::from_utf8(digits).unwrap()
    }

    fn token(out: &mut Vec<u8>, bytes: &[u8]) {
        out.extend((bytes.len() as u64).to_le_bytes());
        out.extend(bytes);
        out.extend(&[0; 8][..(8 - bytes.len() % 8) % 8]);
    }

    #[test]
    fn audit_hashes_the_nar_and_checks_links() {
        let tmp = temp_dir();
        let root = tmp.path().join("out");
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::write(root.join("bin/run"), format!("#!{A}/bin/sh\n")).unwrap();
        fs::set_permissions(root.join("bin/run"), fs::Permissions::from_mode(0o744)).unwrap();
        let candidates = candidates();
        // Only canonical modes are accepted. Group and other bits do not count.
        assert!(audit_store(&root, &candidates).is_err());
        canonicalize(&root).unwrap();
        let mode = fs::metadata(root.join("bin/run"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o7777, 0o555);
        open_up(&root).unwrap();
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
        let audit = audit_store(&root, &candidates).unwrap();
        let hash = audit.nar_sha256;
        assert_eq!(hash, <[u8; 32]>::from(Sha256::digest(&nar)));
        assert_eq!(audit.nar_size, nar.len() as u64);
        assert_eq!(audit.references, BTreeSet::from([A.to_owned()]));
        assert_eq!(nar_digest::<Sha256>(&root).unwrap()[..], hash[..]);
        let file = root.join("bin/run");
        let mut single = Vec::new();
        for t in [
            "nix-archive-1",
            "(",
            "type",
            "regular",
            "executable",
            "",
            "contents",
            &contents,
            ")",
        ] {
            token(&mut single, t.as_bytes());
        }
        assert_eq!(
            nar_digest::<Sha256>(&file).unwrap(),
            Sha256::digest(&single)
        );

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
            // Relocation's relative form for a dependency: exactly enough
            // parents to reach the store, then a mounted object.
            (format!("../{}/bin/sh", &A[11..]), true),
            (format!("../../{}/bin/sh", &A[11..]), false),
            (format!("../{}", &A[11..]), false),
            ("../bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-b/bin".into(), false),
            (format!("../{}/../x", &A[11..]), false),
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

        // Root symlinks: only absolute links into another candidate succeed.
        for target in [format!("{A}/bin/sh"), A.to_owned()] {
            let root_link = tmp.path().join(&SELF[11..]);
            symlink(&target, &root_link).unwrap();
            let mut expected = Vec::new();
            for t in [
                "nix-archive-1",
                "(",
                "type",
                "symlink",
                "target",
                &target,
                ")",
            ] {
                token(&mut expected, t.as_bytes());
            }
            let audit = audit_store(&root_link, &candidates).unwrap();
            assert_eq!(
                audit.nar_sha256,
                <[u8; 32]>::from(Sha256::digest(&expected))
            );
            assert_eq!(audit.nar_size, expected.len() as u64);
            assert_eq!(audit.references, BTreeSet::from([A.to_owned()]));
            assert_eq!(
                nar_digest::<Sha256>(&root_link).unwrap()[..],
                audit.nar_sha256[..]
            );
            assert_eq!(nar_size(&root_link).unwrap(), audit.nar_size);
            fs::remove_file(&root_link).unwrap();
        }
        for bad in [
            "/etc/passwd".to_owned(),
            "bin/sh".to_owned(),
            format!("{}/bin/sh", &A[11..]),
            format!("../{}/bin/sh", &A[11..]),
            "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-b".to_owned(),
            format!("{A}/"),
            format!("{A}/."),
            format!("{A}/../x"),
            SELF.to_owned(),
            format!("{SELF}/bin"),
        ] {
            let root_link = tmp.path().join(&SELF[11..]);
            symlink(&bad, &root_link).unwrap();
            assert!(audit_store(&root_link, &candidates).is_err(), "{bad}");
            fs::remove_file(&root_link).unwrap();
        }
    }
    /// Every way to spell the device that is not exactly `/dev/null`, and
    /// what lies below it.
    const OTHER_SPELLINGS: [&str; 10] = [
        "/dev//null",
        "/dev/./null",
        "/dev/null/",
        "/dev/null/.",
        "/dev/null/x",
        "//dev/null",
        "/dev/../dev/null",
        "../../dev/null",
        "../../../../../dev/null",
        "/dev/zero",
    ];

    #[test]
    fn audit_keeps_links_to_exactly_the_null_device() {
        let tmp = temp_dir();
        let root = tmp.path().join("out");
        fs::create_dir_all(root.join("units")).unwrap();
        let unit = root.join("units/getty.service");
        symlink("/dev/null", &unit).unwrap();
        open_up(&root).unwrap();
        canonicalize(&root).unwrap();
        assert_eq!(fs::read_link(&unit).unwrap(), Path::new("/dev/null"));
        let mut nar = Vec::new();
        for t in [
            "nix-archive-1",
            "(",
            "type",
            "directory",
            "entry",
            "(",
            "name",
            "units",
            "node",
            "(",
            "type",
            "directory",
            "entry",
            "(",
            "name",
            "getty.service",
            "node",
            "(",
            "type",
            "symlink",
            "target",
            "/dev/null",
            ")",
            ")",
            ")",
            ")",
            ")",
        ] {
            token(&mut nar, t.as_bytes());
        }
        let candidates = candidates();
        let audit = audit_store(&root, &candidates).unwrap();
        assert_eq!(
            audit.nar_sha256,
            <[u8; 32]>::from(Sha256::digest(&nar)),
            "the target is hashed as text"
        );
        assert_eq!(audit.nar_size, nar.len() as u64);
        assert!(audit.references.is_empty());
        assert!(audit.dangling.is_empty());
        digest(&root, &[]).unwrap();

        open_up(&root).unwrap();
        for target in OTHER_SPELLINGS {
            fs::remove_file(&unit).unwrap();
            symlink(target, &unit).unwrap();
            assert!(audit_store(&root, &candidates).is_err(), "{target}");
            assert!(digest(&root, &[]).is_err(), "{target}");
        }
        fs::remove_file(&unit).unwrap();

        // The output itself must not be such a link.
        let link = tmp.path().join(&SELF[11..]);
        symlink("/dev/null", &link).unwrap();
        assert!(audit_store(&link, &candidates).is_err());
        assert!(digest(&link, &[]).is_err());
    }

    /// Each link counts by its own target. One to another link of the output
    /// is judged as before, and no path may continue through the device.
    #[test]
    fn a_link_to_a_null_device_link_gets_no_exception() {
        let tmp = temp_dir();
        let root = tmp.path().join("out");
        fs::create_dir_all(root.join("wants")).unwrap();
        symlink("/dev/null", root.join("a.service")).unwrap();
        let candidates = candidates();
        let link = root.join("wants/a.service");
        symlink("../a.service", &link).unwrap();
        // This audit reads targets as text, and the link stays inside.
        assert!(audit_store(&root, &candidates).is_ok());
        // This one follows them, and the chain leaves the output.
        assert!(digest(&root, &[]).is_err());
        for target in ["../a.service/../../etc/passwd", "../../../dev/null"] {
            fs::remove_file(&link).unwrap();
            symlink(target, &link).unwrap();
            assert!(audit_store(&root, &candidates).is_err(), "{target}");
            assert!(digest(&root, &[]).is_err(), "{target}");
        }
    }
    #[test]
    fn audit_keeps_the_links_nixos_makes_to_system_files() {
        const CLIMBING: &str = "../../../etc/environment";
        let tmp = temp_dir();
        let candidates = candidates();
        for target in [
            "/proc/mounts",
            "/etc/fonts/fonts.conf",
            "/etc/zoneinfo/UTC",
            "/etc/zoneinfo/Europe/Berlin",
            "/var/lib/cups",
            "/run/systemd/resolve/stub-resolv.conf",
            "/run/systemd/resolve/resolv.conf",
            "/run/opengl-driver/share/egl/egl_external_platform.d/",
            "/etc/environment",
            CLIMBING,
            "/etc/bluetooth/input.conf",
            "/etc/bluetooth/main.conf",
            "/etc/bluetooth/network.conf",
        ] {
            let root = tmp.path().join("out");
            fs::create_dir(&root).unwrap();
            let link = root.join("link");
            symlink(target, &link).unwrap();
            // Would fail, or change a file of the system, through the link.
            open_up(&root).unwrap();
            canonicalize(&root).unwrap();
            assert_eq!(fs::read_link(&link).unwrap().as_os_str(), target);
            let mut nar = Vec::new();
            for t in [
                "nix-archive-1",
                "(",
                "type",
                "directory",
                "entry",
                "(",
                "name",
                "link",
                "node",
                "(",
                "type",
                "symlink",
                "target",
                target,
                ")",
                ")",
                ")",
            ] {
                token(&mut nar, t.as_bytes());
            }
            let audit = audit_store(&root, &candidates).unwrap();
            assert_eq!(audit.nar_sha256, <[u8; 32]>::from(Sha256::digest(&nar)));
            assert!(audit.references.is_empty() && audit.dangling.is_empty());
            // This tree stays where it is, so the relative link would lead
            // to another file.
            assert_eq!(digest(&root, &[]).is_ok(), target != CLIMBING, "{target}");
            jdix_relocate::remove_tree(&root).unwrap();

            // The output itself must not be such a link.
            let link = tmp.path().join(&SELF[11..]);
            symlink(target, &link).unwrap();
            assert!(audit_store(&link, &candidates).is_err(), "{target}");
            assert!(digest(&link, &[]).is_err(), "{target}");
            fs::remove_file(&link).unwrap();
        }
        let root = tmp.path().join("out");
        fs::create_dir(&root).unwrap();
        for target in [
            "/var/lib/cups/",
            "/var/lib//cups",
            "/var/lib/cups/x",
            "/var/lib/cups/../cups",
            "/var/lib",
            "../../var/lib/cups",
            "/run/systemd/resolve/stub-resolv.conf/",
            "/run/systemd/resolve/resolv.conf/x",
            "/run/systemd/resolve",
            "../../run/systemd/resolve/resolv.conf",
            "/run/opengl-driver/share/egl/egl_external_platform.d",
            "/run/opengl-driver/share/egl/egl_external_platform.d//",
            "/run/opengl-driver/share/egl/egl_external_platform.d/x",
            "/run/opengl-driver/share/egl/",
            "../../run/opengl-driver/share/egl/egl_external_platform.d/",
            "/proc/mounts/",
            "/proc/self/mounts",
            "../../proc/mounts",
            "/etc/fonts/local.conf",
            "/etc/fonts//fonts.conf",
            "/etc/zoneinfo",
            "/etc/zoneinfo/",
            "/etc/zoneinfo/../passwd",
            "/etc/zoneinfo/UTC/",
            "/etc/zoneinfo/UTC\n",
            "/etc/passwd",
            "/etc/environment/",
            "/etc//environment",
            "../../etc/environment",
            "../../../../etc/environment",
            "./../../../etc/environment",
            "../../../etc/./environment",
            "../../../etc/passwd",
            "/etc/bluetooth",
            "/etc/bluetooth/",
            "/etc/bluetooth/main.conf/",
            "/etc/bluetooth/../bluetooth/main.conf",
            "/etc/bluetooth/mesh.conf",
            "../../../etc/bluetooth/main.conf",
        ] {
            let link = root.join("link");
            symlink(target, &link).unwrap();
            assert!(audit_store(&root, &candidates).is_err(), "{target:?}");
            assert!(digest(&root, &[]).is_err(), "{target:?}");
            fs::remove_file(&link).unwrap();
        }
    }

    #[test]
    fn audit_keeps_fhs_links_only_in_their_place() {
        const FHS: [(&str, &str); 9] = [
            ("bin", "/usr/bin"),
            ("sbin", "/usr/sbin"),
            ("lib", "/usr/lib"),
            ("lib32", "/usr/lib32"),
            ("lib64", "/usr/lib64"),
            ("libexec", "/usr/libexec"),
            ("usr/lib", "/usr/lib64"),
            ("usr/lib", "/usr/lib32"),
            ("usr/lib64/ld-linux.so.2", "/usr/lib32/ld-linux.so.2"),
        ];
        const NEAR_MISSES: [(&str, &str); 14] = [
            ("bin", "/usr/sbin"),
            ("bin", "/usr/bin/"),
            ("bin", "/usr//bin"),
            ("bin", "/usr/bin/env"),
            ("bin", "/bin"),
            ("bin", "../../../usr/bin"),
            ("lib", "/usr/lib64"),
            ("lib64", "/usr/lib"),
            ("share", "/usr/share"),
            ("share/bin", "/usr/bin"),
            ("usr/bin", "/usr/bin"),
            ("usr/lib", "/usr/lib"),
            ("usr/lib64", "/usr/lib64"),
            ("usr/lib/ld-linux.so.2", "/usr/lib32/ld-linux.so.2"),
        ];
        let tmp = temp_dir();
        let candidates = candidates();
        let check = |place: &str, target: &str, accepted: bool| {
            let root = tmp.path().join("out");
            let link = root.join(place);
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            symlink(target, &link).unwrap();
            open_up(&root).unwrap();
            canonicalize(&root).unwrap();
            assert_eq!(fs::read_link(&link).unwrap().as_os_str(), target);
            let audit = audit_store(&root, &candidates);
            assert_eq!(audit.is_ok(), accepted, "{place} -> {target}");
            if let Ok(audit) = audit {
                assert!(audit.references.is_empty() && audit.dangling.is_empty());
            }
            assert_eq!(digest(&root, &[]).is_ok(), accepted, "{place} -> {target}");
            jdix_relocate::remove_tree(&root).unwrap();
        };
        for (place, target) in FHS {
            check(place, target, true);
        }
        for (place, target) in NEAR_MISSES {
            check(place, target, false);
        }
        let link = tmp.path().join(&SELF[11..]);
        symlink("/usr/bin", &link).unwrap();
        assert!(audit_store(&link, &candidates).is_err());
        assert!(digest(&link, &[]).is_err());
    }
}
