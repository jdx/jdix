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
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

pub(crate) const STORE: &str = "/nix/store/";
pub(crate) const NIX32: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";

/// [next_reference] decides a reference within its first bytes: the store
/// directory, a 32-character hash part, a dash and one name byte.
pub(crate) const SHORTEST_REFERENCE: usize = STORE.len() + 34;

/// Maximum byte length of a relocation prefix guaranteed to fit every valid
/// store path, including any dangling reference (`/nix/store/<32>-x`).
pub(crate) const MAX_PREFIX_LEN: usize = SHORTEST_REFERENCE - 2;

/// Where the dash before a store path's name is.
pub(crate) const NAME_AT: usize = STORE.len() + 32;

const HASH_ALIAS_VERSION: u32 = 2;
/// Digits of a digest, 40 bits, that identify an object together with its name.
/// Two objects with the same name and digits get ranks instead.
const MIN_HASH_LEN: usize = 8;
/// Every dangling alias, and nothing relocation creates, starts with this
/// byte. Object aliases start with an uppercase base32 digit.
const RESERVED: u8 = b'_';
/// Distinct dangling references one relocation may rewrite.
pub(crate) const MAX_DANGLING: usize = 4096;
/// Total length of the distinct dangling references one relocation may
/// rewrite: room for [MAX_DANGLING] paths with 4096-byte names. A single
/// name may use all of it. The output audit has the same bounds, so both
/// list the same paths.
pub(crate) const MAX_DANGLING_BYTES: usize = MAX_DANGLING * (STORE.len() + 4096);

/// Whether a name under the prefix belongs to the dangling namespace, which
/// relocation never creates.
pub(crate) fn is_reserved(name: &[u8]) -> bool {
    name.first() == Some(&RESERVED)
}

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

/// Where the first [next_reference] of a file of `len` bytes starts, reading
/// it in chunks with `read_at`.
pub(super) fn first_reference(
    len: u64,
    mut read_at: impl FnMut(u64, &mut [u8]) -> io::Result<()>,
) -> io::Result<Option<u64>> {
    const CHUNK: u64 = 1 << 20;
    let mut buffer = Vec::new();
    let mut at = 0;
    while at < len {
        let start = buffer.len();
        let n = CHUNK.min(len - at);
        buffer.resize(start + n as usize, 0);
        read_at(at, &mut buffer[start..])?;
        at += n;
        if let Some(found) = next_reference(&buffer, 0) {
            return Ok(Some(at - (buffer.len() - found.start) as u64));
        }
        // One could start in the last bytes and be decided by the next chunk.
        let decided = buffer.len().saturating_sub(SHORTEST_REFERENCE - 1);
        buffer.drain(..decided);
    }
    Ok(None)
}

/// The first `len` digits of an object's digest.
fn hash_digits(path: &str, nar_hash: &str, len: usize) -> String {
    let digest = Sha256::new()
        .chain_update(HASH_ALIAS_VERSION.to_be_bytes())
        .chain_update(path)
        .chain_update(nar_hash)
        .finalize();
    let mut digits = BASE32_NOPAD.encode(&digest);
    digits.truncate(len);
    digits
}

/// A store path that names no object of the closure: the reserved byte and
/// lowercase base32 of a digest of the path alone, then the name from its dash
/// on. Without room for that, as much of the end of the name as fits. The same
/// reference gets the same alias in every relocation and replay.
fn dangling_alias(path: &str, len: usize) -> String {
    let name = path.len() - NAME_AT;
    let digest = Sha256::new()
        .chain_update(b"mise-pkg-dangling-v1\0")
        .chain_update(path)
        .finalize();
    let mut alias = String::from(RESERVED as char);
    alias.push_str(&BASE32_NOPAD.encode(&digest).to_ascii_lowercase());
    alias.truncate(len.saturating_sub(name).max(1));
    alias.push_str(&path[path.len() - (len - alias.len())..]);
    alias
}

/// `rank` in `len` digits of the same single-case alphabet as digests, which
/// must fit.
fn rank_digits(len: usize, mut rank: usize) -> String {
    const DIGITS: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut digits = vec![0; len];
    for byte in digits.iter_mut().rev() {
        *byte = DIGITS[rank % DIGITS.len()];
        rank /= DIGITS.len();
    }
    debug_assert_eq!(rank, 0);
    String::from_utf8(digits).expect("ASCII base32 digits")
}

/// How many digits number `count` objects.
fn rank_len(count: usize) -> usize {
    count.saturating_sub(1).checked_ilog(32).unwrap_or(0) as usize + 1
}

/// Whether `name` continues one of `names`, or one of them continues it.
fn continues(names: &BTreeSet<String>, name: &str) -> bool {
    (1..name.len()).any(|len| names.contains(&name[..len]))
        || (names.range(name.to_owned()..).next()).is_some_and(|other| other.starts_with(name))
}

pub(crate) fn name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"+-._?=".contains(&b)
}

fn is_store_object_name(name: &str) -> bool {
    let Some((hash, rest)) = name.split_once('-') else {
        return false;
    };
    hash.len() == 32
        && hash.bytes().all(|b| NIX32.contains(&b))
        && !rest.is_empty()
        && rest.len() <= 211
        && rest.bytes().all(name_byte)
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
        let Some(basename) = path.strip_prefix(STORE) else {
            return Err(invalid("invalid store path"));
        };
        if !basename.contains('-') {
            return Err(invalid("invalid store path"));
        }
        if !is_store_object_name(basename) {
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
    pub by_source: Arc<BTreeMap<String, PathBuf>>,
    /// Whether the local names come from digests of the objects.
    hashed: bool,
    /// Whether every local name ends with the whole name of its object.
    whole: bool,
    /// The directory of [Self::store], which renames the store directory
    /// only, so it maps every store path, not just the closure's.
    store: Option<PathBuf>,
    /// Normal components in the canonical directory of `store`, when known.
    physical_store_depth: Option<usize>,
    /// See [Self::before_store].
    before_store: Option<String>,
    /// The prefix when dangling references may be rewritten, and the ones
    /// rewritten so far.
    dangling: Option<Dangling>,
}

struct Dangling {
    prefix: Vec<u8>,
    found: Mutex<Found>,
}

/// Distinct dangling references, each with how many were found before it.
#[derive(Default)]
struct Found {
    order: BTreeMap<String, usize>,
    /// Their total length.
    bytes: usize,
}

impl Dangling {
    fn found(&self) -> MutexGuard<'_, Found> {
        self.found.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The dangling references of files copied at the same time, each with where
/// a copy of one file after the other would have found it first.
#[cfg(target_os = "linux")]
#[derive(Default)]
pub(crate) struct Together {
    first: BTreeMap<String, (Place, Arc<str>)>,
    bytes: usize,
    /// How many the walk itself found so far.
    walked: usize,
}

/// The number of a file in walk order, whether its own copy found the
/// reference rather than the walk before it got there, and how many
/// references that had found before.
#[cfg(target_os = "linux")]
type Place = (usize, bool, usize);

#[cfg(target_os = "linux")]
impl Together {
    /// Take what `paths` found: with `copied` in the copy of file `at`, else
    /// on the walk before that file. `input` names the place in errors.
    pub(crate) fn take(&mut self, paths: &Paths, at: usize, copied: bool, input: &str) {
        let Some(dangling) = &paths.dangling else {
            return;
        };
        let found = std::mem::take(&mut *dangling.found());
        if found.order.is_empty() {
            return;
        }
        let input: Arc<str> = input.into();
        let before = if copied { 0 } else { self.walked };
        self.walked += if copied { 0 } else { found.order.len() };
        for (key, order) in found.order {
            let place = (at, copied, before + order);
            match self.first.get_mut(&key) {
                Some(first) if first.0 <= place => {}
                Some(first) => *first = (place, input.clone()),
                None => {
                    self.bytes += key.len();
                    self.first.insert(key, (place, input.clone()));
                }
            }
        }
    }

    /// Whether there are more than one relocation may rewrite.
    pub(crate) fn too_many(&self) -> bool {
        self.first.len() > MAX_DANGLING || self.bytes > MAX_DANGLING_BYTES
    }

    /// Record in `paths` what the files up to number `last` hold, in their
    /// order. Fails as a copy of one after the other does.
    pub(crate) fn settle(self, paths: &Paths, last: usize) -> io::Result<()> {
        let mut found: Vec<_> = self.first.into_iter().collect();
        found.sort_by_key(|(_, (place, _))| *place);
        for (key, ((at, ..), input)) in found {
            if at > last {
                break;
            }
            (paths.record_dangling(&key))
                .map_err(|e| io::Error::new(e.kind(), format!("{input}: {e}")))?;
        }
        Ok(())
    }
}

/// A closure object and normalized in-object path a symlink accepted by
/// [Paths::link] points to, with whether its spelling requires a directory.
pub(crate) struct ResolvedLink<'a> {
    pub source: &'a str,
    pub path: PathBuf,
    pub directory_only: bool,
}

impl Paths {
    pub fn new(prefix: &Path, closure: &[StoreObject]) -> io::Result<Self> {
        Self::named(prefix, sources(prefix, closure)?)
    }

    /// As [Self::new], with names from the digest `keys` has for each store path
    /// instead of its NAR hash.
    pub fn with_keys(
        prefix: &Path,
        closure: &[StoreObject],
        keys: &BTreeMap<String, String>,
    ) -> io::Result<Self> {
        let mut sources = sources(prefix, closure)?;
        for (path, key) in &mut sources {
            *key = (keys.get(*path))
                .ok_or_else(|| invalid(format!("missing closure object {path}")))?;
        }
        Self::named(prefix, sources)
    }

    fn named(prefix: &Path, sources: BTreeMap<&String, &String>) -> io::Result<Self> {
        let root = prefix.as_os_str().as_bytes();
        // How many objects have an alias of each length.
        let mut widths = BTreeMap::<usize, usize>::new();
        for path in sources.keys() {
            let len = path.len().saturating_sub(root.len() + 1);
            if !(1..=255).contains(&len) {
                return Err(unsupported(format!(
                    "prefix cannot fit {path} (maximum {} bytes)",
                    path.len() - 2
                )));
            }
            *widths.entry(len).or_default() += 1;
        }
        // An alias ends like the path it replaces, from the dash before the
        // name on. A linker lets a string that equals the end of another one
        // share its bytes, so `16.2.0` can be the end of a path to
        // `gcc-16.2.0`, and must stay as it is. The digits before the name tell
        // the objects apart. Every alias has as many, so none continues
        // another. They are the start of a digest or, in a longer prefix, the
        // object's rank.
        let room = NAME_AT.saturating_sub(root.len() + 1);
        let hashed = room >= MIN_HASH_LEN && {
            let mut seen = BTreeSet::new();
            sources.iter().all(|(path, nar_hash)| {
                seen.insert((hash_digits(path, nar_hash, room), &path[NAME_AT..]))
            })
        };
        let whole = room >= rank_len(sources.len());
        let mut paths = BTreeMap::new();
        let mut names = BTreeSet::new();
        // BTreeMap visits full store paths in canonical order regardless of
        // the caller's traversal order. Adding an object can change ranks.
        let mut ranked: Vec<_> = sources.into_iter().enumerate().collect();
        if !hashed && !whole {
            // A short alias blocks all longer ones that start with it, so it
            // is chosen first.
            ranked.sort_by_key(|(_, (path, _))| path.len());
        }
        for (rank, (path, nar_hash)) in ranked {
            let len = path.len() - (root.len() + 1);
            let named = |digits: String| {
                let rest = &path[path.len() - (len - digits.len())..];
                digits + rest
            };
            let alias = if hashed {
                named(hash_digits(path, nar_hash, room))
            } else if whole {
                named(rank_digits(room, rank))
            } else {
                // Too little room for that. Each length has ranks of its own,
                // which only take as much of the names as they need.
                let digits = rank_len(widths[&len]);
                if digits > len {
                    return Err(unsupported(format!(
                        "too many objects for {len}-byte aliases, use a shorter prefix"
                    )));
                }
                let digits = digits.max(room.min(len));
                // At most all other names have the first of these. The others
                // differ in the first digit.
                let ranks = 32_usize.saturating_pow(digits as u32);
                let mut free = (0..=names.len())
                    .chain((1..32).map(|n| ranks / 32 * n))
                    .map(|n| rank.wrapping_add(n) % ranks)
                    .map(|rank| named(rank_digits(digits, rank)))
                    .filter(|alias| !names.contains(&alias.to_ascii_lowercase()));
                // If possible one that no other name continues: a reference
                // to a path that continues this object's would name the other.
                let first = free.next();
                let alone = |alias: &String| !continues(&names, &alias.to_ascii_lowercase());
                first
                    .clone()
                    .filter(alone)
                    .or_else(|| free.find(alone))
                    .or(first)
                    .ok_or_else(|| invalid(format!("alias collision for {path}")))?
            };
            if is_reserved(alias.as_bytes()) || !names.insert(alias.to_ascii_lowercase()) {
                return Err(invalid(format!("alias collision for {path}")));
            }
            paths.insert(path.clone(), prefix.join(alias));
        }
        Ok(Self {
            by_source: Arc::new(paths),
            hashed,
            whole,
            store: None,
            physical_store_depth: None,
            before_store: None,
            dangling: Some(Dangling {
                prefix: root.to_vec(),
                found: Mutex::default(),
            }),
        })
    }

    /// The same names for the objects of `closure` alone, which are the ones
    /// [Self::new] or [Self::store_at] gives them: only for names from digests or under
    /// a store directory. An object outside
    /// it is as absent as one outside the closure.
    pub fn only<'a>(&self, closure: impl Iterator<Item = &'a String>) -> io::Result<Self> {
        if !self.hashed && self.store.is_none() {
            return Err(unsupported("local names depend on the whole closure"));
        }
        let by_source = closure
            .map(|path| {
                let local = (self.by_source.get(path))
                    .ok_or_else(|| invalid(format!("missing closure object {path}")))?;
                Ok((path.clone(), local.clone()))
            })
            .collect::<io::Result<_>>()?;
        Ok(self.with(by_source))
    }

    /// The names of [Self::new], but with the objects of `elsewhere` where
    /// that has them, which is in another directory. Those must keep the length of
    /// every path.
    pub fn beside(&self, elsewhere: &BTreeMap<String, PathBuf>) -> io::Result<Self> {
        let mut by_source = (*self.by_source).clone();
        for (path, local) in elsewhere {
            if local.as_os_str().len() != path.len() {
                return Err(invalid(format!("{path} maps to a path of another length")));
            }
            let here = (by_source.get_mut(path))
                .ok_or_else(|| invalid(format!("missing closure object {path}")))?;
            *here = local.clone();
        }
        Ok(self.with(by_source))
    }

    fn with(&self, by_source: BTreeMap<String, PathBuf>) -> Self {
        Self {
            by_source: Arc::new(by_source),
            hashed: self.hashed,
            whole: self.whole,
            store: self.store.clone(),
            physical_store_depth: self.physical_store_depth,
            before_store: self.before_store.clone(),
            dangling: self.dangling.as_ref().map(|dangling| Dangling {
                prefix: dangling.prefix.clone(),
                found: Mutex::default(),
            }),
        }
    }

    /// Whether `path` is where an object of the closure is, exactly as it is written there.
    pub fn has_local(&self, path: &str) -> bool {
        (self.by_source.values()).any(|local| local.as_os_str() == path)
    }

    /// Whether the object at `local` is in the prefix, not beside it.
    pub fn in_prefix(&self, local: &Path) -> bool {
        let parent = local.parent().map(|parent| parent.as_os_str().as_bytes());
        self.dangling
            .as_ref()
            .is_none_or(|dangling| parent == Some(&dangling.prefix))
    }

    /// The same names, with a list of dangling references of its own, for
    /// the copy of one file beside others. [Together] takes the list.
    #[cfg(target_os = "linux")]
    pub fn for_file(&self) -> Self {
        Self {
            by_source: self.by_source.clone(),
            hashed: self.hashed,
            whole: self.whole,
            store: self.store.clone(),
            physical_store_depth: self.physical_store_depth,
            before_store: self.before_store.clone(),
            dangling: self.dangling.as_ref().map(|dangling| Dangling {
                prefix: dangling.prefix.clone(),
                found: Mutex::default(),
            }),
        }
    }

    /// Whether the objects' local names come from their store paths and NAR
    /// hashes, so that none can stand for another object in any other prefix.
    pub fn hashed(&self) -> bool {
        self.hashed
    }

    /// Whether [Self::rewrite] keeps the name of every store path, from the
    /// dash before it on.
    pub(super) fn keeps_names(&self) -> bool {
        self.whole
    }

    /// The longest prefix with which [Self::keeps_names] is true.
    pub(super) fn longest_prefix_keeping_names(&self) -> usize {
        NAME_AT - 1 - rank_len(self.by_source.len())
    }

    /// The longest prefix with which [Self::rewrite] keeps the reference `key`
    /// from `offset` on, which is in its name or at the dash before it.
    pub(super) fn longest_prefix_keeping(&self, key: &str, offset: usize) -> usize {
        // Objects whose paths are equally long share their ranks.
        let digits = self.object(key).map_or(1, |(path, _)| {
            let same = self.by_source.keys().filter(|p| p.len() == path.len());
            rank_len(same.count())
        });
        (self.longest_prefix_keeping_names()).max(offset - 1 - digits)
    }

    /// The dangling references rewritten so far, in store path order.
    pub fn dangling(&self) -> BTreeSet<String> {
        self.dangling
            .as_ref()
            .map(|d| d.found().order.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// Where an unmapped reference points instead: a path of the same length
    /// in the reserved namespace, which never exists. This includes a path
    /// that shares a closure object's hash part without matching or extending
    /// that object's path. In a store directory, every unmapped reference
    /// stays unmapped.
    fn dangling_target(&self, key: &str) -> io::Result<Vec<u8>> {
        let unmapped = || invalid(format!("unmapped store reference {key}"));
        let dangling = self.dangling.as_ref().ok_or_else(unmapped)?;
        // Without room for an alias, no path of the same length is sure
        // not to resolve: dropping the slash makes it relative, and a
        // shorter prefix can name an existing ancestor. Fail closed.
        let len = key.len().saturating_sub(dangling.prefix.len() + 1);
        if len == 0 {
            return Err(unsupported(format!(
                "prefix cannot fit dangling store reference {key} (maximum {} bytes; at most {MAX_PREFIX_LEN} bytes fits every store path), use a shorter prefix",
                key.len() - 2
            )));
        }
        let mut target = dangling.prefix.clone();
        target.push(b'/');
        target.extend_from_slice(dangling_alias(key, len).as_bytes());
        Ok(target)
    }

    /// Keep every object's own base name under a store directory exactly as
    /// long as `/nix/store`, so hash parts and names stay byte-identical.
    ///
    /// A mention of a store path outside the closure, such as a `.drv` path
    /// or a build-time tool named in a text file, moves with the directory
    /// too. Like a path absent from Nix's sandbox, it does not resolve, and
    /// restoring an output maps it back.
    #[cfg(any(test, feature = "fuzzing"))]
    pub fn store(prefix: &Path, closure: &[StoreObject]) -> io::Result<Self> {
        Self::store_with_physical(prefix, None, closure)
    }

    pub fn store_at(prefix: &Path, physical: &Path, closure: &[StoreObject]) -> io::Result<Self> {
        Self::store_with_physical(prefix, Some(physical), closure)
    }

    fn store_with_physical(
        prefix: &Path,
        physical: Option<&Path>,
        closure: &[StoreObject],
    ) -> io::Result<Self> {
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
        let physical_store_depth = physical
            .filter(|p| {
                p.is_absolute()
                    && p.components()
                        .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
            })
            .map(|p| {
                p.components()
                    .filter(|c| matches!(c, Component::Normal(_)))
                    .count()
            });
        let before_store = physical
            .and_then(|physical| physical.to_str()?.strip_suffix(prefix.to_str()?))
            .filter(|before| before.starts_with('/'))
            .filter(|before| {
                // Goes into a script.
                (before.bytes()).all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))
            })
            .map(str::to_owned);
        let by_source = sources(prefix, closure)?
            .into_keys()
            .map(|path| (path.clone(), prefix.join(&path[STORE.len()..])))
            .collect();
        Ok(Self {
            by_source: Arc::new(by_source),
            hashed: false,
            whole: true,
            store: Some(prefix.to_owned()),
            physical_store_depth,
            before_store,
            dangling: None,
        })
    }

    /// Whether this only renames the store directory ([Self::store]), which
    /// keeps every byte offset and length.
    pub fn renames_store(&self) -> bool {
        self.store.is_some()
    }

    /// What the canonical path of the directory of [Self::store_at] has before the one
    /// that files embed: `/private` for `/tmp/abcde` on macOS.
    pub fn before_store(&self) -> Option<&str> {
        self.before_store.as_deref()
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

    /// The closure objects that share the hash part of `key`, a scanned
    /// reference, with their local paths.
    pub(super) fn with_hash_of<'a>(
        &'a self,
        key: &'a str,
    ) -> impl Iterator<Item = (&'a str, &'a [u8])> {
        use std::ops::Bound;
        let object = &key[..STORE.len() + 33];
        self.by_source
            .range::<str, _>((Bound::Included(object), Bound::Unbounded))
            .take_while(move |(path, _)| path.starts_with(object))
            .map(|(path, local)| (path.as_str(), local.as_os_str().as_bytes()))
    }

    /// The closure object `key`, a scanned reference, is or continues past,
    /// with its local path.
    pub(super) fn object<'a>(&'a self, key: &'a str) -> Option<(&'a str, &'a [u8])> {
        self.with_hash_of(key)
            .filter(|(path, _)| key.starts_with(path))
            .max_by_key(|(path, _)| path.len())
    }

    /// The local path of a scanned reference that continues past the path of
    /// a closure object with the same hash part, such as a wrapper's
    /// `/nix/store/<hash>-strip.sh-config` built from `<hash>-strip.sh`. The
    /// scan cannot tell where a name ends, and Nix counts the reference by
    /// its hash, so map the longest such object path and keep the suffix.
    ///
    /// Short aliases are ranks, so an alias and a suffix can spell another
    /// object's alias, whole or before a separator such as the `?` of a URL
    /// query (`A` + `AAAA?x=1`). Refuse that, ignoring case as macOS volumes
    /// do, rather than point at the other object.
    fn suffixed(&self, key: &str) -> io::Result<Option<Vec<u8>>> {
        let Some((path, local)) = self
            .with_hash_of(key)
            .filter(|(path, _)| key.len() > path.len() && key.starts_with(path))
            .max_by_key(|(path, _)| path.len())
        else {
            return Ok(None);
        };
        let mut target = local.to_vec();
        target.extend_from_slice(&key.as_bytes()[path.len()..]);
        if self.by_source.iter().any(|(other, other_local)| {
            let other_local = other_local.as_os_str().as_bytes();
            other.as_str() != path
                && target.len() >= other_local.len()
                && target[..other_local.len()].eq_ignore_ascii_case(other_local)
                && target
                    .get(other_local.len())
                    .is_none_or(|b| !b.is_ascii_alphanumeric())
        }) {
            return Err(unsupported(format!(
                "{key} would name another object after relocation"
            )));
        }
        Ok(Some(target))
    }

    /// How much of `bytes`, a part of a longer stream, [Self::rewrite] can
    /// rename now. A reference that reaches the end of `bytes` may continue
    /// past it. In a prefix its full name decides its alias. Renaming the
    /// store directory, it decides whether it is a case alias of a closure
    /// path while it is no longer than the longest one. Leave it out.
    pub(super) fn settled(&self, bytes: &[u8]) -> usize {
        let run = bytes.iter().rev().take_while(|&&b| name_byte(b)).count();
        if !self.renames_store() {
            return match (bytes.len() - run).checked_sub(STORE.len()) {
                // A shorter one is not a reference yet, and the caller keeps
                // the bytes one could start in.
                Some(start) if next_reference(&bytes[start..], 0).is_some_and(|r| r.start == 0) => {
                    start
                }
                _ => bytes.len(),
            };
        }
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

    /// Whether `path` starts with a closure object's path in another case,
    /// also of the store directory or the hash part. [Self::rewrite] would
    /// not map it to that object.
    pub(super) fn in_other_case(&self, path: &[u8]) -> bool {
        self.by_source.keys().any(|source| {
            path.get(..source.len()).is_some_and(|head| {
                head != source.as_bytes() && head.eq_ignore_ascii_case(source.as_bytes())
            })
        })
    }

    /// Replace complete references at exactly the same byte offsets, including
    /// strings used outside loader metadata, e.g. glibc's compiled-in paths.
    /// Like Nix, treat a path whose hash part names no object of the closure
    /// as text. It points into the reserved namespace instead, so it can
    /// never resolve to an object or to a host store path.
    pub fn rewrite(&self, bytes: &mut [u8]) -> io::Result<bool> {
        Ok(self.rewrite_from(bytes, 0)?.is_some())
    }

    /// [Self::rewrite] from `offset`, returning where the last reference
    /// replaced ends.
    pub(super) fn rewrite_from(
        &self,
        bytes: &mut [u8],
        mut offset: usize,
    ) -> io::Result<Option<usize>> {
        let mut last = None;
        while let Some(range) = next_reference(bytes, offset) {
            let start = range.start;
            offset = range.end;
            let key = std::str::from_utf8(&bytes[start..offset]).unwrap();
            let target = self.replacement(key)?;
            self.record_dangling(key)?;
            bytes[start..offset].copy_from_slice(&target);
            last = Some(offset);
        }
        Ok(last)
    }

    /// [Self::rewrite] for bytes that may not be used in the end. If they are,
    /// the caller notes their references with [Self::record_dangling].
    pub(crate) fn rewrite_unrecorded(&self, bytes: &mut [u8]) -> io::Result<()> {
        let mut offset = 0;
        while let Some(range) = next_reference(bytes, offset) {
            offset = range.end;
            let key = std::str::from_utf8(&bytes[range.clone()]).unwrap();
            let target = self.replacement(key)?;
            bytes[range].copy_from_slice(&target);
        }
        Ok(())
    }

    /// Note a reference that [Self::rewrite] points at a path that does not
    /// exist.
    pub(crate) fn record_dangling(&self, key: &str) -> io::Result<()> {
        let Some(dangling) = &self.dangling else {
            return Ok(());
        };
        if self.target(key).is_some() || self.suffixed(key)?.is_some() {
            return Ok(());
        }
        let mut found = dangling.found();
        let Found { order, bytes } = &mut *found;
        if !order.contains_key(key) {
            if order.len() == MAX_DANGLING {
                return Err(unsupported(format!(
                    "more than {MAX_DANGLING} dangling store references"
                )));
            }
            if *bytes + key.len() > MAX_DANGLING_BYTES {
                return Err(unsupported(format!(
                    "more than {MAX_DANGLING_BYTES} bytes of dangling store references, at {}-...",
                    &key[..STORE.len() + 32]
                )));
            }
            *bytes += key.len();
            order.insert(key.to_owned(), order.len());
        }
        Ok(())
    }

    /// What [Self::rewrite] writes over the scanned reference `key`, as long
    /// as that.
    pub(super) fn replacement(&self, key: &str) -> io::Result<Vec<u8>> {
        let target = match self.target(key) {
            Some(target) => target.as_os_str().as_bytes().to_vec(),
            None => match self.suffixed(key)? {
                Some(target) => target,
                // A store rename maps every valid path it accepts, so
                // this is unmapped there, as it has no dangling namespace.
                None => self.dangling_target(key)?,
            },
        };
        if target.len() != key.len() {
            return Err(invalid(format!("{key} maps to a path of another length")));
        }
        Ok(target)
    }

    /// Rename the store directory where the shell script `bytes` names it
    /// alone, not as part of a reference: nixpkgs' `remove-references-to`
    /// matches its argument against `^/nix/store/` and a pattern for the hash
    /// part, and the arguments of a build name the renamed directory. Returns
    /// whether anything changed. Only for a store rename, after
    /// [Self::rewrite].
    pub(super) fn rename_words(&self, bytes: &mut [u8]) -> bool {
        let Some(store) = &self.store else {
            return false;
        };
        crate::shell::rename(bytes, store.as_os_str().as_bytes())
    }

    /// Whether [Self::rename_words] would change a script, read in pieces.
    pub(super) fn words(&self) -> Option<crate::shell::Words> {
        let store = self.store.as_ref()?;
        Some(crate::shell::Words::new(store.as_os_str().as_bytes()))
    }

    /// [Self::link] for the link at `path`, whose last `depth` names are its place in the
    /// object. It also keeps the links that [jdix_core::is_fhs_link] describes.
    pub(crate) fn link_at(&self, path: &Path, target: &Path, depth: usize) -> io::Result<PathBuf> {
        if jdix_core::is_fhs_link_at(path, depth, target) {
            return Ok(target.to_path_buf());
        }
        self.link(target, depth)
    }

    pub fn link(&self, target: &Path, depth: usize) -> io::Result<PathBuf> {
        // A relative link that climbs past `/nix/store` (such as systemd's
        // `lib/environment.d/99-environment.conf -> ../../../../../etc/environment`
        // at depth 3) would resolve inside the user's own directories under a
        // deeper private prefix if copied verbatim. Resolve it against
        // `/nix/store/<object>/...` and check the resulting absolute target
        // against the external allowlist; keep the relative spelling only in
        // store-rename mode when `extra` physical `..` traverses reach `/` from
        // the canonical store directory too (not e.g. `/private` on macOS).
        if let Some(resolved) = resolve_climbing(target, depth) {
            let (external, extra) = resolved?;
            if self
                .physical_store_depth
                .is_some_and(|store_depth| extra >= store_depth)
            {
                return Ok(target.to_path_buf());
            }
            return Ok(external);
        }
        // The private cache encodes absolute dependency links with exactly
        // enough parents to reach the store. Map the original object name
        // through this closure just like an absolute Nix link.
        if depth > 0
            && let Some(path) = target
                .to_str()
                .and_then(|s| s.strip_prefix(&"../".repeat(depth)))
        {
            if path.ends_with("/.") || path.split('/').any(|c| matches!(c, "" | "..")) {
                return Err(unsupported("invalid dependency symlink"));
            }
            return self.link(Path::new(&format!("{STORE}{path}")), depth);
        }
        if depth == 0
            && !target.is_absolute()
            && let Some(path) = target.to_str()
            && let (name, suffix) = match path.split_once('/') {
                Some((name, suffix)) => (name, Some(suffix)),
                None => (path, None),
            }
            && is_store_object_name(name)
        {
            if let Some(suffix) = suffix
                && (suffix == "."
                    || suffix.ends_with("/.")
                    || suffix.split('/').any(|c| matches!(c, "" | "..")))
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
                if depth > 0
                    && (allowed_external(target)
                        || jdix_core::is_system_link(target.as_os_str().as_bytes()))
                {
                    return Ok(target.to_path_buf());
                }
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

        if depth > 0
            && let Some(signed) = target.as_os_str().as_bytes().strip_prefix(SIBLING)
            && let Some(offset) = sibling(signed, depth)
        {
            return self.sibling_link(signed, offset);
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

    /// Whether [Self::link] accepts `target` as one outside the store.
    pub(super) fn leaves_store(&self, target: &Path, depth: usize) -> bool {
        self.link(target, depth).is_ok()
            && (resolve_climbing(target, depth).is_some()
                || target.is_absolute() && !target.starts_with(STORE))
    }

    /// A relative link that climbs to the store directory and continues into
    /// another object, as signed, with the object's name at `offset`. It
    /// stays relative: relocated objects are siblings too, so only the name
    /// changes. An object beside the prefix gets an absolute link.
    fn sibling_link(&self, signed: &[u8], offset: usize) -> io::Result<PathBuf> {
        let (climb, path) = signed.split_at(offset);
        let path = std::str::from_utf8(path).map_err(|_| invalid("invalid sibling symlink"))?;
        if path.ends_with("/.") || path.split('/').skip(1).any(|c| matches!(c, "" | "..")) {
            return Err(unsupported("invalid sibling symlink"));
        }
        let (name, suffix) = path.split_at(path.find('/').unwrap_or(path.len()));
        let source = format!("{STORE}{name}");
        let local = self
            .target(&source)
            .ok_or_else(|| invalid(format!("unmapped sibling symlink to {source}")))?;
        if !self.in_prefix(&local) {
            let mut relocated = local.into_owned().into_os_string();
            relocated.push(suffix);
            return Ok(relocated.into());
        }
        let mut relocated = climb.to_vec();
        relocated.extend_from_slice(local.file_name().unwrap().as_bytes());
        relocated.extend_from_slice(suffix.as_bytes());
        Ok(PathBuf::from(OsStr::from_bytes(&relocated)))
    }

    /// Resolve a symlink `target` at normalized relative path `at` inside
    /// `current_source` to a closure object and normalized in-object path,
    /// accepting only links that [Self::link] accepts.
    pub(crate) fn resolve_link<'a>(
        &'a self,
        current_source: &'a str,
        at: &Path,
        target: &Path,
    ) -> Option<ResolvedLink<'a>> {
        let depth = at.components().count();
        if depth == 0 || !at.components().all(|c| matches!(c, Component::Normal(_))) {
            return None;
        }
        self.link(target, depth).ok()?;

        if let Some(path) = target
            .to_str()
            .and_then(|s| s.strip_prefix(&"../".repeat(depth)))
        {
            if path == ".." || path.starts_with("../") {
                return None;
            }
            return self.resolve_store_target(Path::new(&format!("{STORE}{path}")));
        }
        if target.is_absolute() {
            return self.resolve_store_target(target);
        }
        if let Some(signed) = target.as_os_str().as_bytes().strip_prefix(SIBLING)
            && let Some(offset) = sibling(signed, depth)
        {
            let (_, path) = signed.split_at(offset);
            let path = std::str::from_utf8(path).ok()?;
            return self.resolve_store_target(Path::new(&format!("{STORE}{path}")));
        }

        let (source, _) = self.by_source.get_key_value(current_source)?;
        let mut path = at.parent()?.to_owned();
        for part in target.components() {
            match part {
                Component::CurDir => {}
                Component::ParentDir => {
                    if !path.pop() {
                        return None;
                    }
                }
                Component::Normal(part) => path.push(part),
                _ => return None,
            }
        }
        let raw = target.as_os_str().as_bytes();
        let directory_only = raw.ends_with(b"/") || raw.ends_with(b"/.");
        Some(ResolvedLink {
            source: source.as_str(),
            path,
            directory_only,
        })
    }

    /// Like [Self::resolve_link], for an object that is a link itself.
    pub(crate) fn resolve_root_link(&self, target: &Path) -> Option<ResolvedLink<'_>> {
        self.link(target, 0).ok()?;
        if target.is_absolute() {
            return self.resolve_store_target(target);
        }
        // The private store spells it from the store directory.
        self.resolve_store_target(&Path::new(STORE).join(target))
    }

    fn resolve_store_target(&self, target: &Path) -> Option<ResolvedLink<'_>> {
        if target.components().any(|c| c == Component::ParentDir) {
            return None;
        }
        let relative = target.strip_prefix(STORE).ok()?;
        let mut parts = relative.components();
        let Some(Component::Normal(name)) = parts.next() else {
            return None;
        };
        let key = format!("{STORE}{}", name.to_str()?);
        let (source, _) = self.by_source.get_key_value(&key)?;
        let mut path = PathBuf::new();
        for part in parts {
            match part {
                Component::CurDir => {}
                Component::Normal(part) => path.push(part),
                _ => return None,
            }
        }
        let raw = target.as_os_str().as_bytes();
        let directory_only = raw.ends_with(b"/") || raw.ends_with(b"/.");
        Some(ResolvedLink {
            source: source.as_str(),
            path,
            directory_only,
        })
    }
}

/// Host locations outside `/nix/store` that a private object's non-root
/// symlink may point to, always written as an absolute link without `..`.
fn allowed_external(target: &Path) -> bool {
    let raw = target.as_os_str().as_bytes();
    if !target.is_absolute()
        || target.components().any(|c| {
            !matches!(
                c,
                Component::RootDir | Component::CurDir | Component::Normal(_)
            )
        })
    {
        return false;
    }
    if target == Path::new("/dev/null") {
        return !raw.ends_with(b"/") && !raw.ends_with(b"/.");
    }
    target.starts_with("/etc") || target.starts_with("/run")
}

/// Resolve a relative symlink at `depth` (> 0) that climbs past `/nix/store`
/// (`parents > depth`) against `/nix/store/<object>/...`, returning the
/// allowlisted absolute target and `parents - depth`, or refusing it by name.
fn resolve_climbing(target: &Path, depth: usize) -> Option<io::Result<(PathBuf, usize)>> {
    let raw = target.as_os_str().as_bytes();
    if depth == 0 || raw.starts_with(b"/") {
        return None;
    }
    let mut parents = 0;
    let mut offset = 0;
    let mut has_tail = false;
    for component in raw.split(|&b| b == b'/') {
        match component {
            b"" | b"." => {}
            b".." => parents += 1,
            _ => {
                has_tail = true;
                break;
            }
        }
        offset += component.len() + 1;
    }
    if parents <= depth {
        return None;
    }
    let leave = || {
        unsupported(format!(
            "symlink to {} leaves the Nix store",
            target.display()
        ))
    };
    let tail = if has_tail { &raw[offset..] } else { &[][..] };
    if tail.split(|&b| b == b'/').any(|c| c == b"..") {
        return Some(Err(leave()));
    }
    let extra = parents - depth;
    let mut resolved = if extra == 1 {
        b"/nix".to_vec()
    } else {
        b"/".to_vec()
    };
    for part in tail.split(|&b| b == b'/') {
        if matches!(part, b"" | b".") {
            continue;
        }
        if !resolved.ends_with(b"/") {
            resolved.push(b'/');
        }
        resolved.extend_from_slice(part);
    }
    if (tail.ends_with(b"/") || tail.ends_with(b"/.") || tail == b".") && !resolved.ends_with(b"/")
    {
        resolved.push(b'/');
    }
    let external = PathBuf::from(OsStr::from_bytes(&resolved));
    if allowed_external(&external) {
        Some(Ok((external, extra)))
    } else {
        Some(Err(leave()))
    }
}

/// How the private store marks a relative link that the NAR spells with
/// exactly enough parents to reach the store directory, keeping it apart from
/// the `../` form of an absolute link (jdix-store's `SIBLING`).
const SIBLING: &[u8] = b"./";

/// The offset of the object name in a relative link that climbs exactly
/// `depth` parents to the store directory, as jdix-store finds it.
fn sibling(target: &[u8], depth: usize) -> Option<usize> {
    let mut parents = 0;
    let mut offset = 0;
    for component in target.split(|b| *b == b'/') {
        match component {
            b"" | b"." => {}
            b".." => parents += 1,
            _ => return (parents == depth && !target.starts_with(b"/")).then_some(offset),
        }
        offset += component.len() + 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_aliases_never_enter_the_dangling_namespace() {
        for len in 1..MIN_HASH_LEN {
            for rank in [0, 1, 31] {
                assert!(!is_reserved(rank_digits(len, rank).as_bytes()));
            }
        }
        let path = "/nix/store/00000000000000000000000000000000-x-1.0";
        let nar = format!("sha256:{}", "0".repeat(52));
        for len in MIN_HASH_LEN..NAME_AT {
            assert!(!is_reserved(hash_digits(path, &nar, len).as_bytes()));
        }
        for len in 1..path.len() {
            let alias = dangling_alias(path, len);
            assert!(is_reserved(alias.as_bytes()));
            assert_eq!(alias.len(), len);
            assert!(alias.bytes().all(name_byte) && alias != "." && alias != "..");
            assert_eq!(alias, dangling_alias(path, len));
            // It ends like the path, with the whole name if that fits.
            assert!(path.ends_with(&alias[len.saturating_sub(6).max(1)..]));
        }
    }

    #[test]
    fn ranks_take_as_many_digits_as_their_count_needs() {
        for (count, len) in [(1, 1), (32, 1), (33, 2), (1024, 2), (1025, 3)] {
            assert_eq!(rank_len(count), len);
            assert_eq!(rank_digits(len, count - 1).len(), len);
        }
    }
}
