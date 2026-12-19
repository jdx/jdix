//! Reuse an earlier evaluation of a local flake when nothing it read changed.
//!
//! A traced evaluation ([LocalFlake::with_read_trace]) records every path of
//! the snapshot it looked up, listed or copied, whether it exposed the
//! identity of the whole snapshot (its store path or `narHash`), which
//! depends on every tracked file, and whether it forced Git metadata. [ActivationCache::store] saves that trace with the result and
//! a stat fingerprint and SHA-256 for each file it read.
//! [ActivationCache::lookup] compares the host tree with the trace without
//! taking a snapshot, fetching inputs or starting the evaluator. It
//! rehashes only the files whose fingerprint changed.
//!
//! The native evaluator is pure: `builtins.getEnv` returns an empty string,
//! `currentTime` and `currentSystem` are absent and unlocked fetches fail.
//! So the result depends only on the snapshot, its lock (and through it the
//! locked inputs), the selection, the system, the closure profile, the
//! Git metadata and the evaluator build, which the cache compares.
//! Evaluations that read derivation outputs (import from derivation) are
//! not cached. Any mismatch, unreadable entry or error is a miss, so the
//! caller evaluates again; a lookup never returns a stale result.
use crate::{BuildError, ClosureProfile, Installable, LocalFlake, ResolvedInstallable};
use mise_pkg_nix_eval::verified::{ClosureDerivation, FlakeClosure, LocalGitRevision};
use mise_pkg_store::source::{Entry, LargeSource, SourceReads};
use rustix::fs::{Mode, OFlags, open};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const MAGIC: &[u8; 16] = b"mise-pkg-activ\x00\x01";
const FORMAT: u32 = 1;
// A file changed less than this long before it was fingerprinted could
// change again without a visible stat change, so it is always rehashed.
const RACY: Duration = Duration::from_secs(2);
const MAX_ENTRY: u64 = 64 << 20;

/// Limits on the cache directory. The oldest entries by last use are
/// removed after each store until both hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActivationLimits {
    /// Most entries kept.
    pub entries: usize,
    /// Most bytes kept across entries.
    pub bytes: u64,
}

impl Default for ActivationLimits {
    fn default() -> Self {
        Self {
            entries: 256,
            bytes: 512 << 20,
        }
    }
}

/// A private directory of saved evaluations. See the [module docs](self).
///
/// Entries are written to a temporary file and renamed into place, so
/// concurrent writers and readers never see a partial entry. Each entry
/// ends in a SHA-256 of its contents and a damaged entry is a miss.
#[derive(Debug)]
pub struct ActivationCache {
    dir: PathBuf,
    limits: ActivationLimits,
}

/// What selects an entry. Pass the same values to
/// [ActivationCache::lookup] and [ActivationCache::store].
#[derive(Clone, Copy)]
pub struct ActivationKey<'a> {
    /// The absolute source root the snapshot was captured from.
    pub root: &'a Path,
    /// The flake directory relative to `root`, as for [LocalFlake::snapshot_at].
    pub flake_dir: &'a str,
    /// The system evaluated for.
    pub system: &'a str,
    /// The selected output.
    pub installable: Installable<'a>,
    /// The profile the snapshot is evaluated with.
    pub profile: ClosureProfile,
    /// Anything else the caller's result depends on, such as its own
    /// version, authorization policy or the meaning of `payload`. Mix in
    /// every grant the evaluation was allowed to use.
    pub salt: &'a [u8],
}

/// The current state of the source, as the caller would snapshot it now.
pub struct ActivationSource<'a> {
    /// The same selection as the snapshot's `include`.
    pub include: &'a mut dyn FnMut(&Path) -> bool,
    /// The same gitlinks as [LocalFlake::snapshot_at_with_gitlinks].
    pub gitlinks: &'a BTreeSet<PathBuf>,
    /// The Git metadata the caller would attach now.
    pub git: Option<&'a LocalGitRevision>,
}

/// A saved evaluation whose inputs are unchanged. A lookup reads only the
/// entry's small header. [Self::resolved] reads and decodes the result,
/// which can be megabytes of derivations, from the same open file.
#[derive(Debug)]
pub struct Activation {
    payload: Vec<u8>,
    drv_path: String,
    file: File,
    // The result section's offset and length, including its digest.
    result: (u64, u64),
}

impl Activation {
    /// The bytes the caller stored with the result.
    pub fn payload(&self) -> &[u8] {
        &self.payload
    }

    /// The selected derivation's store path.
    pub fn drv_path(&self) -> &str {
        &self.drv_path
    }

    /// The evaluation result, as [LocalFlake::resolve_installable] returned
    /// it. Each generated source is checked against its store path. An
    /// error means the entry is damaged: evaluate again.
    pub fn resolved(&self) -> io::Result<ResolvedInstallable> {
        use std::os::unix::fs::FileExt;
        let (offset, len) = self.result;
        let mut bytes = vec![0; usize::try_from(len).map_err(io::Error::other)?];
        self.file.read_exact_at(&mut bytes, offset)?;
        let damaged = || io::Error::new(io::ErrorKind::InvalidData, "damaged activation entry");
        let body = checked(&bytes).ok_or_else(damaged)?;
        let (json_len, rest) = take_len(body).ok_or_else(damaged)?;
        let (json, mut rest) = rest.split_at_checked(json_len).ok_or_else(damaged)?;
        let stored: StoredResult = serde_json::from_slice(json).map_err(|_| damaged())?;
        let mut blobs = Vec::new();
        for _ in &stored.generated_sources {
            let (len, next) = take_len(rest).ok_or_else(damaged)?;
            let (blob, next) = next.split_at_checked(len).ok_or_else(damaged)?;
            blobs.push(blob.to_vec());
            rest = next;
        }
        if !rest.is_empty() || stored.drv_path != self.drv_path {
            return Err(damaged());
        }
        stored.restore(blobs).ok_or_else(damaged)
    }
}

/// The outcome of [ActivationCache::lookup].
#[derive(Debug)]
pub enum Lookup {
    /// Nothing the saved evaluation read has changed.
    Hit(Box<Activation>),
    /// Evaluate again, then [ActivationCache::store] the result.
    Miss(Miss),
}

/// Why a lookup missed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Miss {
    /// No entry for this key.
    Absent,
    /// The entry is damaged or from another format.
    Unreadable,
    /// The entry was saved by a different build of the evaluator.
    Evaluator,
    /// The Git metadata differs in a way the evaluation could see.
    Git,
    /// A source path the evaluation read changed. Holds the archive path.
    Changed(String),
    /// A host error while checking. Holds its description.
    Error(String),
}

/// Why [ActivationCache::store] did not save a result.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Skipped {
    /// The snapshot was not traced with [LocalFlake::with_read_trace].
    Untraced,
    /// The evaluation read derivation outputs.
    Imports,
    /// The snapshot includes expanded Git submodules.
    Submodules,
    /// The key does not describe this snapshot.
    Key,
    /// A file the evaluation read changed after the snapshot was taken.
    Changed(String),
    /// The entry would exceed 64 MiB.
    Size,
    /// The running executable could not be identified.
    Evaluator,
    /// The evaluation read a path that is not UTF-8.
    Path,
}

impl ActivationCache {
    /// Open or create a private cache directory, which must not be inside
    /// any source root it caches. [Self::store] refuses roots that contain it.
    pub fn open(dir: &Path) -> io::Result<Self> {
        Self::with_limits(dir, ActivationLimits::default())
    }

    /// Like [Self::open], with explicit size limits.
    pub fn with_limits(dir: &Path, limits: ActivationLimits) -> io::Result<Self> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        let dir = dir.canonicalize()?;
        if !fs::metadata(&dir)?.is_dir() {
            return Err(io::Error::other("activation cache is not a directory"));
        }
        Ok(Self { dir, limits })
    }

    /// Return a saved evaluation if nothing it depends on changed. This
    /// reads only the paths the evaluation read, never runs package code or
    /// shell hooks and needs no snapshot. Authorize the source as for a
    /// fresh evaluation first: a hit grants nothing a fresh evaluation of
    /// the same tree would not.
    pub fn lookup(&self, key: &ActivationKey<'_>, source: ActivationSource<'_>) -> Lookup {
        let path = self.entry_path(key);
        let (file, mut stored, result) = match read_header(&path) {
            Ok(Some(entry)) => entry,
            Ok(None) => return Lookup::Miss(Miss::Absent),
            Err(_) => return Lookup::Miss(Miss::Unreadable),
        };
        if stored.key != key_text(key) {
            return Lookup::Miss(Miss::Unreadable);
        }
        match evaluator_identity() {
            Some(identity) if identity == stored.evaluator => {}
            _ => return Lookup::Miss(Miss::Evaluator),
        }
        if !git_matches(&stored.git, source.git, stored.metadata) {
            return Lookup::Miss(Miss::Git);
        }
        let mut host = Host::new(key.root, source.include, source.gitlinks);
        let refreshed = match host.check(&mut stored.facts) {
            Ok(refreshed) => refreshed,
            Err(miss) => return Lookup::Miss(miss),
        };
        if refreshed {
            // Save the fingerprints of files that were touched but kept
            // their contents, so the next lookup need not hash them.
            use std::os::unix::fs::FileExt;
            let mut section = vec![0; result.1 as usize];
            if file.read_exact_at(&mut section, result.0).is_ok() {
                let _ = self.write(key, &stored, &section);
            }
        } else {
            touch(&path);
        }
        Lookup::Hit(Box::new(Activation {
            payload: std::mem::take(&mut stored.payload),
            drv_path: std::mem::take(&mut stored.drv_path),
            file,
            result,
        }))
    }

    /// Save a traced evaluation of `flake` and the caller's `payload`.
    /// `resolved` must be the result of evaluating `flake` for `key`.
    /// Returns `Ok(Err(_))` when the result cannot be cached; the caller
    /// can still use it. Files the evaluation read are hashed again from
    /// the host to bind their fingerprints to the snapshot's contents.
    pub fn store(
        &self,
        key: &ActivationKey<'_>,
        flake: &LocalFlake,
        resolved: &ResolvedInstallable,
        payload: &[u8],
    ) -> Result<Result<(), Skipped>, BuildError> {
        let Some(reads) = flake.read_trace() else {
            return Ok(Err(Skipped::Untraced));
        };
        if !resolved.closure.imported_outputs.is_empty() {
            return Ok(Err(Skipped::Imports));
        }
        if flake.git().is_some_and(LocalGitRevision::has_submodules) {
            return Ok(Err(Skipped::Submodules));
        }
        if key.flake_dir != flake.flake_dir()
            || key.profile != flake.profile()
            || self.dir.starts_with(key.root)
        {
            return Ok(Err(Skipped::Key));
        }
        let Some(evaluator) = evaluator_identity() else {
            return Ok(Err(Skipped::Evaluator));
        };
        let source = flake.source()?;
        let facts = match record(&source, &reads, key.root)? {
            Ok(facts) => facts,
            Err(skipped) => return Ok(Err(skipped)),
        };
        let stored = Header {
            key: key_text(key),
            evaluator,
            lock: hex(&Sha256::digest(flake.lock())),
            git: flake.git().map(StoredGit::from),
            identity: reads.identity,
            metadata: reads.metadata,
            facts,
            drv_path: resolved.closure.drv_path.clone(),
            payload: payload.to_vec(),
        };
        let Some(section) = encode_result(resolved) else {
            return Ok(Err(Skipped::Size));
        };
        match self.write(key, &stored, &section)? {
            true => Ok(Ok(())),
            false => Ok(Err(Skipped::Size)),
        }
    }

    fn entry_path(&self, key: &ActivationKey<'_>) -> PathBuf {
        let digest = Sha256::digest(key_text(key).as_bytes());
        self.dir.join(format!("{}.entry", hex(&digest)))
    }

    // Write a header and an encoded result section in place of the entry.
    fn write(&self, key: &ActivationKey<'_>, stored: &Header, section: &[u8]) -> io::Result<bool> {
        let Some(header) = encode_header(stored) else {
            return Ok(false);
        };
        if (header.len() + section.len()) as u64 > MAX_ENTRY {
            return Ok(false);
        }
        let path = self.entry_path(key);
        let tmp = self.dir.join(format!(
            ".tmp-{}-{}",
            std::process::id(),
            hex(&Sha256::digest(
                format!("{:?}{:?}", std::thread::current().id(), SystemTime::now()).as_bytes()
            ))
        ));
        let result = (|| {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?;
            file.write_all(&header)?;
            file.write_all(section)?;
            drop(file);
            fs::rename(&tmp, &path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result?;
        self.collect(&path);
        Ok(true)
    }

    // Remove the least recently used entries beyond the limits. Errors are
    // ignored: another process may be collecting at the same time.
    fn collect(&self, keep: &Path) {
        let Ok(dir) = fs::read_dir(&self.dir) else {
            return;
        };
        let mut entries = Vec::new();
        let now = SystemTime::now();
        for item in dir.flatten() {
            let path = item.path();
            let Ok(meta) = item.metadata() else { continue };
            let name = item.file_name();
            let name = name.as_bytes();
            if name.starts_with(b".tmp-") {
                // A writer that died leaves its temporary file behind.
                let stale = meta
                    .modified()
                    .ok()
                    .and_then(|time| now.duration_since(time).ok())
                    .is_some_and(|age| age > Duration::from_secs(3600));
                if stale {
                    let _ = fs::remove_file(&path);
                }
                continue;
            }
            if !name.ends_with(b".entry") || !meta.is_file() {
                continue;
            }
            let used = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            entries.push((used, meta.len(), path));
        }
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.0));
        let mut count = 0;
        let mut bytes = 0u64;
        for (_, len, path) in entries {
            count += 1;
            bytes = bytes.saturating_add(len);
            if path != keep && (count > self.limits.entries || bytes > self.limits.bytes) {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

fn touch(path: &Path) {
    if let Ok(file) = File::options().write(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

// An open entry, its checked header, and the offset and length of the
// result section that follows the header.
type OpenEntry = (File, Header, (u64, u64));

fn read_header(path: &Path) -> io::Result<Option<OpenEntry>> {
    use std::os::unix::fs::FileExt;
    let file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(OFlags::NOFOLLOW.bits() as i32)
        .open(path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let damaged = || io::Error::new(io::ErrorKind::InvalidData, "damaged activation entry");
    let size = file.metadata()?.len();
    if !file.metadata()?.is_file() || size > MAX_ENTRY {
        return Err(damaged());
    }
    let mut prefix = [0; MAGIC.len() + 4 + 8];
    file.read_exact_at(&mut prefix, 0)?;
    let rest = prefix.strip_prefix(MAGIC.as_slice()).ok_or_else(damaged)?;
    let (format, rest) = rest.split_at(4);
    if u32::from_le_bytes(format.try_into().map_err(|_| damaged())?) != FORMAT {
        return Err(damaged());
    }
    let (len, _) = take_len(rest).ok_or_else(damaged)?;
    let header_end = (prefix.len() as u64)
        .checked_add(len as u64)
        .and_then(|end| end.checked_add(32))
        .filter(|end| *end <= size)
        .ok_or_else(damaged)?;
    let mut header = vec![0; (header_end - prefix.len() as u64) as usize];
    file.read_exact_at(&mut header, prefix.len() as u64)?;
    let mut whole = prefix.to_vec();
    whole.extend_from_slice(&header);
    let json = checked(&whole).ok_or_else(damaged)?;
    let stored: Header = serde_json::from_slice(&json[prefix.len()..]).map_err(|_| damaged())?;
    Ok(Some((file, stored, (header_end, size - header_end))))
}

// The bytes before a trailing SHA-256 of them, if it matches.
fn checked(bytes: &[u8]) -> Option<&[u8]> {
    let (body, digest) = bytes.split_at_checked(bytes.len().checked_sub(32)?)?;
    (Sha256::digest(body).as_slice() == digest).then_some(body)
}

fn key_text(key: &ActivationKey<'_>) -> String {
    let installable = match key.installable {
        Installable::Package(name) => format!("package\0{name}"),
        Installable::DevShell(name) => {
            format!("devshell\0{}\0{}", name.is_some(), name.unwrap_or(""))
        }
        Installable::App(name) => format!("app\0{}\0{}", name.is_some(), name.unwrap_or("")),
        _ => format!("{:?}", key.installable),
    };
    let mut text = String::from("mise-pkg-activation-v1\0");
    for part in [
        hex(key.root.as_os_str().as_bytes()),
        hex(key.flake_dir.as_bytes()),
        hex(key.system.as_bytes()),
        hex(installable.as_bytes()),
        format!("{:?}", key.profile),
        hex(key.salt),
    ] {
        text.push_str(&part);
        text.push('\0');
    }
    text
}

// The crate version alone does not identify a build from a Git revision,
// so include the running executable's file identity.
fn evaluator_identity() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let meta = fs::metadata(exe).ok()?;
    Some(format!(
        "{}:{FORMAT}:{}:{}:{}:{}.{}",
        env!("CARGO_PKG_VERSION"),
        meta.dev(),
        meta.ino(),
        meta.size(),
        meta.mtime(),
        meta.mtime_nsec()
    ))
}

fn hex(bytes: &[u8]) -> String {
    hex::encode(bytes)
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
struct StoredGit {
    revision: String,
    last_modified: u64,
    rev_count: Option<u64>,
    dirty: bool,
}

impl From<&LocalGitRevision> for StoredGit {
    fn from(git: &LocalGitRevision) -> Self {
        Self {
            revision: git.revision().to_owned(),
            last_modified: git.last_modified(),
            rev_count: git.rev_count(),
            dirty: git.is_dirty(),
        }
    }
}

// Which metadata fields exist is always visible, through `?` and `or`.
// Their values are visible only when an evaluation forced one.
fn git_matches(
    stored: &Option<StoredGit>,
    current: Option<&LocalGitRevision>,
    metadata: bool,
) -> bool {
    if current.is_some_and(LocalGitRevision::has_submodules) {
        return false;
    }
    let current = current.map(StoredGit::from);
    match (stored, &current) {
        (None, None) => true,
        (Some(a), Some(b)) if metadata => a == b,
        (Some(a), Some(b)) => a.dirty == b.dirty && a.rev_count.is_some() == b.rev_count.is_some(),
        _ => false,
    }
}

// What a fresh snapshot shows at one archive path.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
enum Node {
    Absent,
    Directory,
    File {
        executable: bool,
        size: u64,
        sha256: String,
        // None when the file changed too recently to trust its stat.
        stat: Option<Fingerprint>,
    },
    Symlink(Vec<u8>),
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
struct Fingerprint {
    dev: u64,
    ino: u64,
    size: u64,
    mode: u32,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl Fingerprint {
    fn of(meta: &fs::Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.size(),
            mode: meta.mode(),
            mtime: (meta.mtime(), meta.mtime_nsec()),
            ctime: (meta.ctime(), meta.ctime_nsec()),
        }
    }

    // Changed too recently for a later edit to show in the stat.
    fn racy(&self) -> bool {
        let newest = self.mtime.max(self.ctime);
        let Ok(now) = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH) else {
            return true;
        };
        let limit = now.saturating_sub(RACY);
        newest.0 < 0
            || (newest.0 as u64, newest.1 as u32) >= (limit.as_secs(), limit.subsec_nanos())
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Directory,
    File,
    Symlink,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
struct Facts {
    nodes: BTreeMap<String, Node>,
    listings: BTreeMap<String, Vec<(String, Kind)>>,
}

// Expand the trace against the snapshot the evaluation read. A file whose
// host contents differ from the snapshot returns its path.
fn record(
    source: &LargeSource<'_>,
    reads: &SourceReads,
    root: &Path,
) -> Result<Result<Facts, Skipped>, BuildError> {
    let mut nodes: BTreeSet<Vec<u8>> = reads.entries.clone();
    let mut listings: BTreeSet<Vec<u8>> = reads.listings.clone();
    let mut subtrees = reads.subtrees.clone();
    if reads.identity {
        subtrees.insert(Vec::new());
    }
    if !subtrees.is_empty() {
        for (path, entry) in source.entries() {
            if subtrees.iter().any(|tree| within(path, tree)) {
                nodes.insert(path.to_vec());
                if matches!(entry, Entry::Directory) {
                    listings.insert(path.to_vec());
                }
            }
        }
    }
    let mut facts = Facts::default();
    for path in nodes {
        let Ok(text) = std::str::from_utf8(&path) else {
            return Ok(Err(Skipped::Path));
        };
        let node = match source.resolve_metered(text, false, |_| Ok(())) {
            Ok((resolved, _)) if resolved != text => {
                return Err(BuildError::Invalid(format!(
                    "traced path {text} is not canonical"
                )));
            }
            Ok((_, Entry::Directory)) => Node::Directory,
            Ok((_, Entry::Symlink { target })) => Node::Symlink(target.to_vec()),
            Ok((
                _,
                Entry::Regular {
                    contents,
                    executable,
                },
            )) => {
                let bytes = contents.bytes()?;
                let sha256 = hex(&Sha256::digest(bytes));
                match fingerprint(&root.join(OsStr::from_bytes(&path)), executable, &sha256)? {
                    Some(stat) => Node::File {
                        executable,
                        size: bytes.len() as u64,
                        sha256,
                        stat: (!stat.racy()).then_some(stat),
                    },
                    None => return Ok(Err(Skipped::Changed(text.to_owned()))),
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Node::Absent,
            Err(err) => return Err(err.into()),
        };
        facts.nodes.insert(text.to_owned(), node);
    }
    for path in listings {
        let Ok(text) = std::str::from_utf8(&path) else {
            return Ok(Err(Skipped::Path));
        };
        let mut children = Vec::new();
        for (name, entry) in source.read_dir(text)? {
            let kind = match entry {
                Entry::Directory => Kind::Directory,
                Entry::Regular { .. } => Kind::File,
                Entry::Symlink { .. } => Kind::Symlink,
            };
            let Ok(name) = std::str::from_utf8(name) else {
                return Ok(Err(Skipped::Path));
            };
            children.push((name.to_owned(), kind));
        }
        facts.listings.insert(text.to_owned(), children);
    }
    Ok(Ok(facts))
}

fn within(path: &[u8], tree: &[u8]) -> bool {
    tree.is_empty()
        || path == tree
        || (path.starts_with(tree) && path.get(tree.len()) == Some(&b'/'))
}

// Hash the host file and return its stat if it still holds the bytes the
// snapshot captured and did not change while being read.
fn fingerprint(path: &Path, executable: bool, sha256: &str) -> io::Result<Option<Fingerprint>> {
    let Some((before, digest)) = hash_file(path)? else {
        return Ok(None);
    };
    let after = match fs::symlink_metadata(path) {
        Ok(meta) => Fingerprint::of(&meta),
        Err(_) => return Ok(None),
    };
    let same = before == after && digest == sha256 && (before.mode & 0o100 != 0) == executable;
    Ok(same.then_some(before))
}

// Open without following links or blocking on a FIFO, then hash. Returns
// None if the path is not a regular file.
fn hash_file(path: &Path) -> io::Result<Option<(Fingerprint, String)>> {
    let fd = match open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT | rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR) => {
            return Ok(None);
        }
        Err(err) => return Err(err.into()),
    };
    let mut file = File::from(fd);
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Ok(None);
    }
    let mut hash = Sha256::new();
    let mut buf = vec![0; 64 << 10];
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        hash.update(&buf[..read]);
    }
    Ok(Some((Fingerprint::of(&meta), hex(&hash.finalize()))))
}

// The host tree seen through the caller's selection, as a snapshot would
// capture it now. Views are memoized for one lookup.
struct Host<'a> {
    root: &'a Path,
    include: &'a mut dyn FnMut(&Path) -> bool,
    gitlinks: &'a BTreeSet<PathBuf>,
    views: HashMap<Vec<u8>, View>,
}

#[derive(Clone)]
enum View {
    Absent,
    Directory,
    File(fs::Metadata),
    Symlink(Vec<u8>),
    Unsupported,
}

impl<'a> Host<'a> {
    fn new(
        root: &'a Path,
        include: &'a mut dyn FnMut(&Path) -> bool,
        gitlinks: &'a BTreeSet<PathBuf>,
    ) -> Self {
        Self {
            root,
            include,
            gitlinks,
            views: HashMap::new(),
        }
    }

    // Returns whether any fingerprint was refreshed.
    fn check(&mut self, facts: &mut Facts) -> Result<bool, Miss> {
        let mut refreshed = false;
        for (path, node) in &mut facts.nodes {
            let changed = || Miss::Changed(path.clone());
            let view = self.view(path.as_bytes())?;
            match (node, view) {
                (Node::Absent, View::Absent) | (Node::Directory, View::Directory) => {}
                (Node::Symlink(target), View::Symlink(current)) if *target == current => {}
                (
                    Node::File {
                        executable,
                        size,
                        sha256,
                        stat,
                    },
                    View::File(current),
                ) => {
                    let current = Fingerprint::of(&current);
                    if (current.mode & 0o100 != 0) != *executable || current.size != *size {
                        return Err(changed());
                    }
                    if *stat == Some(current) {
                        continue;
                    }
                    // Touched, replaced or recently written: compare contents.
                    let host = self.root.join(path);
                    match hash_file(&host) {
                        Ok(Some((now, digest))) if now == current && digest == *sha256 => {
                            if !now.racy() {
                                *stat = Some(now);
                                refreshed = true;
                            }
                        }
                        Ok(_) => return Err(changed()),
                        Err(err) => return Err(Miss::Error(err.to_string())),
                    }
                }
                _ => return Err(changed()),
            }
        }
        for (path, children) in &facts.listings {
            if self.listing(path)? != *children {
                return Err(Miss::Changed(path.clone()));
            }
        }
        Ok(refreshed)
    }

    fn view(&mut self, path: &[u8]) -> Result<View, Miss> {
        if let Some(view) = self.views.get(path) {
            return Ok(view.clone());
        }
        let view = self.compute(path)?;
        self.views.insert(path.to_vec(), view.clone());
        Ok(view)
    }

    fn compute(&mut self, path: &[u8]) -> Result<View, Miss> {
        let host = self.root.join(OsStr::from_bytes(path));
        if path.is_empty() {
            return match fs::symlink_metadata(&host) {
                Ok(meta) if meta.is_dir() => Ok(View::Directory),
                Ok(_) => Ok(View::Unsupported),
                Err(err) => Err(Miss::Error(err.to_string())),
            };
        }
        let relative = Path::new(OsStr::from_bytes(path));
        let parent = match path.iter().rposition(|&b| b == b'/') {
            Some(slash) => &path[..slash],
            None => b"",
        };
        // A gitlink is captured as an empty directory.
        if !matches!(self.view(parent)?, View::Directory)
            || self.gitlinks.contains(Path::new(OsStr::from_bytes(parent)))
            || !(self.include)(relative)
        {
            return Ok(View::Absent);
        }
        let meta = match fs::symlink_metadata(&host) {
            Ok(meta) => meta,
            Err(err)
                if err.kind() == io::ErrorKind::NotFound
                    || err.kind() == io::ErrorKind::NotADirectory =>
            {
                return Ok(View::Absent);
            }
            Err(err) => return Err(Miss::Error(err.to_string())),
        };
        if self.gitlinks.contains(relative) {
            return Ok(View::Directory);
        }
        let kind = meta.file_type();
        Ok(if kind.is_dir() {
            View::Directory
        } else if kind.is_file() {
            View::File(meta)
        } else if kind.is_symlink() {
            match fs::read_link(&host) {
                Ok(target) => View::Symlink(target.into_os_string().into_vec()),
                Err(err) => return Err(Miss::Error(err.to_string())),
            }
        } else {
            View::Unsupported
        })
    }

    fn listing(&mut self, path: &str) -> Result<Vec<(String, Kind)>, Miss> {
        let changed = || Miss::Changed(path.to_owned());
        if !matches!(self.view(path.as_bytes())?, View::Directory) {
            return Err(changed());
        }
        if !path.is_empty() && self.gitlinks.contains(Path::new(path)) {
            return Ok(Vec::new());
        }
        let host = self.root.join(path);
        let dir = fs::read_dir(&host).map_err(|err| Miss::Error(err.to_string()))?;
        let mut names = Vec::new();
        for item in dir {
            let item = item.map_err(|err| Miss::Error(err.to_string()))?;
            names.push(item.file_name().as_bytes().to_vec());
        }
        names.sort_unstable();
        let mut children = Vec::new();
        for name in names {
            let mut child = path.as_bytes().to_vec();
            if !child.is_empty() {
                child.push(b'/');
            }
            child.extend_from_slice(&name);
            let kind = match self.view(&child)? {
                View::Absent => continue,
                View::Directory => Kind::Directory,
                View::File(_) => Kind::File,
                View::Symlink(_) => Kind::Symlink,
                View::Unsupported => return Err(changed()),
            };
            // A name that is not UTF-8 was not in the recorded listing.
            let Ok(name) = String::from_utf8(name) else {
                return Err(changed());
            };
            children.push((name, kind));
        }
        Ok(children)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
struct StoredResult {
    attribute: String,
    drv_path: String,
    output_name: Option<String>,
    derivations: BTreeMap<String, (BTreeMap<String, String>, serde_json::Value)>,
    sources: BTreeSet<String>,
    // Bodies follow the JSON document in this order.
    generated_sources: Vec<String>,
    program: Option<String>,
    ignored_nix_config: Vec<String>,
}

impl From<&ResolvedInstallable> for StoredResult {
    fn from(resolved: &ResolvedInstallable) -> Self {
        let closure = &resolved.closure;
        Self {
            attribute: closure.attribute.clone(),
            drv_path: closure.drv_path.clone(),
            output_name: closure.output_name.clone(),
            derivations: closure
                .derivations
                .iter()
                .map(|(path, drv)| (path.clone(), (drv.outputs.clone(), drv.json.clone())))
                .collect(),
            sources: closure.sources.clone(),
            generated_sources: closure.generated_sources.keys().cloned().collect(),
            program: resolved.program.clone(),
            ignored_nix_config: resolved
                .ignored_nix_config
                .iter()
                .map(|name| (*name).to_owned())
                .collect(),
        }
    }
}

// The settings the evaluator reports. Anything else is not from this build.
const NIX_CONFIG: [&str; 4] = [
    "allow-import-from-derivation",
    "commit-lock-file-summary",
    "extra-substituters",
    "extra-trusted-public-keys",
];

impl StoredResult {
    fn restore(&self, blobs: Vec<Vec<u8>>) -> Option<ResolvedInstallable> {
        if blobs.len() != self.generated_sources.len() {
            return None;
        }
        let mut generated = BTreeMap::new();
        for (path, nar) in self.generated_sources.iter().zip(blobs) {
            // Each generated source is a NAR named by its own digest.
            let name = path
                .strip_prefix("/nix/store/")?
                .split_once('-')
                .map(|(_, name)| name)?;
            let expected =
                mise_pkg_store::identity::nar(name, Sha256::digest(&nar).into(), &[]).ok()?;
            if expected != *path {
                return None;
            }
            generated.insert(path.clone(), nar);
        }
        let ignored_nix_config = self
            .ignored_nix_config
            .iter()
            .map(|name| {
                NIX_CONFIG
                    .iter()
                    .find(|known| **known == name.as_str())
                    .copied()
            })
            .collect::<Option<Vec<_>>>()?;
        let derivations: BTreeMap<String, ClosureDerivation> = self
            .derivations
            .iter()
            .map(|(path, (outputs, json))| {
                (
                    path.clone(),
                    ClosureDerivation {
                        outputs: outputs.clone(),
                        json: json.clone(),
                    },
                )
            })
            .collect();
        if !derivations.contains_key(&self.drv_path) {
            return None;
        }
        Some(ResolvedInstallable {
            closure: FlakeClosure {
                attribute: self.attribute.clone(),
                drv_path: self.drv_path.clone(),
                output_name: self.output_name.clone(),
                derivations,
                sources: self.sources.clone(),
                generated_sources: generated,
                imported_outputs: BTreeSet::new(),
            },
            program: self.program.clone(),
            ignored_nix_config,
        })
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
struct Header {
    key: String,
    evaluator: String,
    // Recorded for diagnostics. The lock file is also a traced node.
    lock: String,
    git: Option<StoredGit>,
    // Recorded for diagnostics. The facts already cover every node.
    identity: bool,
    metadata: bool,
    facts: Facts,
    drv_path: String,
    payload: Vec<u8>,
}

// An entry is a header section and a result section, each ending in the
// SHA-256 of its bytes, so a lookup can check the header alone. The header
// is MAGIC, FORMAT, the JSON length and the JSON. The result is the JSON
// length, the JSON, then each generated source as its length and bytes.
fn encode_header(stored: &Header) -> Option<Vec<u8>> {
    let json = serde_json::to_vec(stored).ok()?;
    let mut out = Vec::with_capacity(json.len() + 64);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&FORMAT.to_le_bytes());
    out.extend_from_slice(&(json.len() as u64).to_le_bytes());
    out.extend_from_slice(&json);
    let digest = Sha256::digest(&out);
    out.extend_from_slice(&digest);
    Some(out)
}

fn encode_result(resolved: &ResolvedInstallable) -> Option<Vec<u8>> {
    let stored = StoredResult::from(resolved);
    let blobs = &resolved.closure.generated_sources;
    let json = serde_json::to_vec(&stored).ok()?;
    let total = json.len() as u64 + blobs.values().map(|b| b.len() as u64 + 8).sum::<u64>() + 40;
    if total > MAX_ENTRY {
        return None;
    }
    let mut out = Vec::with_capacity(total as usize);
    out.extend_from_slice(&(json.len() as u64).to_le_bytes());
    out.extend_from_slice(&json);
    for body in blobs.values() {
        out.extend_from_slice(&(body.len() as u64).to_le_bytes());
        out.extend_from_slice(body);
    }
    let digest = Sha256::digest(&out);
    out.extend_from_slice(&digest);
    Some(out)
}

fn take_len(bytes: &[u8]) -> Option<(usize, &[u8])> {
    let (len, rest) = bytes.split_at_checked(8)?;
    let len = usize::try_from(u64::from_le_bytes(len.try_into().ok()?)).ok()?;
    Some((len, rest))
}
