use crate::{
    CacheSource, CachedObject, Client, Compression, Error, Object, SharedCacheSource, require_root,
    resolve_caches, resolve_caches_concurrent,
};
use crate::{
    derivation::FixedHash,
    metadata::{MAX_CLOSURE_SIZE, MAX_NAR_SIZE, PREFIX, transfer_limit},
};
use jdix_core::checks;
use jdix_core::progress::Task;
use rustix::fs::fsync;
use sha2::{Digest, Sha256, Sha512};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};

mod claim;
mod fingerprint;
mod nar;
mod owner;
mod replay;
mod syncs;

pub use claim::Claim;

/// The private state of the store `<parent>/<name>`, such as its claims and
/// object fingerprints, lives beside it in `<parent>/.mise-pkg-state-<name>`,
/// never in the store, which may be `/nix/store`. Every kind of state keeps
/// its own versioned subdirectory there. For the system store this is
/// [crate::system::STATE], which setup creates, since only root can.
const STATE_PREFIX: &str = ".mise-pkg-state-";

/// The private state directory of `store`, beside it in
/// `<parent>/.mise-pkg-state-<name>`, which holds its claims and object
/// fingerprints. Remove it with the store. See [STATE_PREFIX].
pub fn state_directory(store: &Path) -> io::Result<PathBuf> {
    let (Some(parent), Some(name)) = (store.parent(), store.file_name()) else {
        return Err(invalid("expected a named store directory"));
    };
    let mut state = std::ffi::OsString::from(STATE_PREFIX);
    state.push(name);
    Ok(parent.join(state))
}
#[cfg(test)]
pub(crate) use claim::{
    AFTER_MKDIR, BEFORE_COPY, BEFORE_RENAME, FAIL_AFTER_PUBLISH, FAIL_RESEAL, FAIL_TOP_OPEN,
    FORCE_COPY,
};
pub(crate) use claim::{Claimed, take as claim};
pub use replay::VerifiedGroup;

const STAGE_PREFIX: &str = ".mise-pkg-stage-";
/// Maximum number of missing verbatim objects staged together before one
/// `syncfs` makes all of them durable prior to publication. Bounds open
/// stage lock descriptors while eliminating per-object filesystem flushes.
const STAGE_BATCH: usize = 64;

/// The authenticated upstream object and the path to its verified local tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    pub object: Object,
    pub path: PathBuf,
}

/// Objects that verbatim installs into one store verified, each with the
/// signed NAR size and hash it matched, and the identity of its root and
/// fingerprint manifest read right after, while that install still held the
/// store. See [Client::install_verbatim_many_checked_after].
#[derive(Debug, Default, Clone)]
pub struct VerifiedObjects(HashMap<String, (u64, String, fingerprint::Evidence)>);

impl VerifiedObjects {
    /// Record `object`, just verified in `store`. One without a fingerprint
    /// manifest is not kept, and is checked each time.
    fn record(&mut self, object: &Object, store: &Path) {
        let name = &object.store_path[PREFIX.len()..];
        self.record_nar(store, name, (object.nar_size, &object.nar_hash));
    }

    /// [Self::record], for the object `name` with the NAR size and hash `nar`.
    fn record_nar(&mut self, store: &Path, name: &str, nar: (u64, &str)) {
        let path = format!("{PREFIX}{name}");
        match fingerprint::evidence(store, OsStr::new(name), nar) {
            Some(evidence) => {
                self.0.insert(path, (nar.0, nar.1.to_owned(), evidence));
            }
            None => {
                self.0.remove(&path);
            }
        }
    }

    /// Whether `object` in `store` was verified against the same signed NAR,
    /// and its root and manifest are the ones there then.
    fn vouches_for(&self, object: &Object, store: &Path) -> bool {
        let name = &object.store_path[PREFIX.len()..];
        self.vouches_for_nar(store, name, (object.nar_size, &object.nar_hash))
    }

    /// [Self::vouches_for], for the object `name` with the NAR size and hash `nar`.
    fn vouches_for_nar(&self, store: &Path, name: &str, nar: (u64, &str)) -> bool {
        self.0
            .get(&format!("{PREFIX}{name}"))
            .is_some_and(|(size, hash, evidence)| {
                (*size, hash.as_str()) == nar
                    && fingerprint::evidence(store, OsStr::new(name), nar)
                        .is_some_and(|now| now == *evidence)
            })
    }
}

/// An immutable local source verified against its recursive Nix store path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledSource {
    pub path: PathBuf,
    /// Full SHA-256 of the uncompressed NAR in Nix base32 with a sha256: prefix.
    pub nar_hash: String,
}

/// Materialize one reference-free, recursive SHA-256 source in a private store.
/// The caller authenticates the exact logical `store_path` and supplies the
/// complete uncompressed NAR (at most [crate::source::LargeSource::MAX_NAR]).
/// A path alone never authorizes reading from the host. Recompute the Nix
/// identity even on reuse and verify the sealed tree before returning it.
/// Store entry modification times are set to one second after the Unix epoch
/// and checked on reuse.
///
/// Use an existing canonical private directory under a trusted parent, outside
/// `/nix`. The archive may contain a directory or regular file at its root.
/// Links must stay within the object under [Client::install]'s rules.
/// This grants no cache signature, build permission or reference bindings.
pub fn install_source(store: &Path, store_path: &str, nar: &[u8]) -> io::Result<InstalledSource> {
    install_recursive_nar(store, store_path, nar, None, Keep::Checked)
}

/// Like [install_source], but keep interior symlinks verbatim for a verbatim
/// build store (see [Client::install_verbatim]). Reference-free source NARs
/// still reject a symlink at the root.
pub fn install_source_verbatim(
    store: &Path,
    store_path: &str,
    nar: &[u8],
) -> io::Result<InstalledSource> {
    install_recursive_nar(store, store_path, nar, None, Keep::Verbatim)
}

/// Like [install_source_verbatim], for an archive that was verified before.
///
/// An archive that keeps its bytes in a file (see
/// [crate::source::PinnedArchive::nar_file]) is copied block by block, without
/// loading it. Every block is checked against the pass that computed the
/// archive's hash, and that hash must give `store_path`. It may have
/// [crate::source::LargeSource::MAX_FILE_NAR]. As for each new
/// object, the unpacked tree is read back and must have the same hash before
/// it is published.
pub fn install_pinned_source_verbatim(
    store: &Path,
    store_path: &str,
    archive: &crate::source::PinnedArchive,
) -> io::Result<InstalledSource> {
    install_pinned(store, store_path, archive, Keep::Verbatim, None)
}

/// Like [install_pinned_source_verbatim], reusing an object in `verified` as
/// [crate::Client::install_verbatim_many_checked_after] does: without checking its
/// files again if it was verified against the same archive, and its root and
/// fingerprint manifest are unchanged since. A successful call adds the object. Pass
/// the same `verified` only to calls for one `store` that run moments apart.
pub fn install_pinned_source_verbatim_after(
    store: &Path,
    store_path: &str,
    archive: &crate::source::PinnedArchive,
    verified: &mut VerifiedObjects,
) -> io::Result<InstalledSource> {
    install_pinned(store, store_path, archive, Keep::Verbatim, Some(verified))
}

fn install_pinned(
    store: &Path,
    store_path: &str,
    archive: &crate::source::PinnedArchive,
    keep: Keep,
    verified: Option<&mut VerifiedObjects>,
) -> io::Result<InstalledSource> {
    if let Some(nar) = archive.resident_nar() {
        return install_recursive_nar_after(store, store_path, nar, None, keep, verified);
    }
    let bad_path = || invalid("invalid recursive source store path");
    crate::metadata::path_hash(store_path).ok_or_else(bad_path)?;
    let size = archive.nar_size();
    if size > crate::source::LargeSource::MAX_FILE_NAR {
        return Err(invalid("source NAR exceeds size limit"));
    }
    let basename = &store_path[PREFIX.len()..];
    let (_, name) = basename.split_once('-').ok_or_else(bad_path)?;
    let digest = archive.digest();
    if crate::identity::nar(name, digest, &[]).map_err(|_| bad_path())? != store_path {
        return Err(invalid("source NAR does not match its store path"));
    }
    let most = crate::nar::MAX_SOURCE_NODES;
    publish_verified_nar(
        store,
        basename,
        archive.reader(),
        (size, digest),
        keep,
        most,
        verified,
    )
}

/// Materialize an uncompressed, reference-free recursive fixed output.
/// The caller authenticates the derivation's expected `hash` and `store_path`.
/// Verify the full digest and store identity before publication or reuse.
/// The NAR size, supported nodes and private store requirements are those
/// of [install_source].
pub fn install_fixed_nar(
    store: &Path,
    store_path: &str,
    hash: FixedHash,
    nar: &[u8],
) -> io::Result<InstalledSource> {
    install_recursive_nar(store, store_path, nar, Some(hash), Keep::Checked)
}

/// Like [install_fixed_nar], but keep interior symlinks verbatim for a
/// verbatim build store (see [Client::install_verbatim]).
pub fn install_fixed_nar_verbatim(
    store: &Path,
    store_path: &str,
    hash: FixedHash,
    nar: &[u8],
) -> io::Result<InstalledSource> {
    install_recursive_nar(store, store_path, nar, Some(hash), Keep::Verbatim)
}

/// Maximum byte size of a single materialized store text object, such as a `.drv`.
pub const MAX_TEXT: usize = 16 << 20;

/// Materialize one Nix text store object, such as an evaluated `.drv` recipe,
/// as a sealed regular file in a private or system store.
///
/// Recomputes [crate::identity::text] from the object's store name, `contents`
/// SHA-256 and `references` (excluding self-references) before publishing or
/// reusing `<store>/<hash>-<name>`. The caller must also materialize every
/// store object in `references` before mounting the closure.
pub fn install_text(
    store: &Path,
    store_path: &str,
    contents: &[u8],
    references: &[&str],
) -> io::Result<InstalledSource> {
    install_text_as(store, store_path, contents, references, Keep::Checked)
}

fn install_text_as(
    store: &Path,
    store_path: &str,
    contents: &[u8],
    references: &[&str],
    keep: Keep,
) -> io::Result<InstalledSource> {
    let bad_path = || invalid("invalid text object store path");
    crate::metadata::path_hash(store_path).ok_or_else(bad_path)?;
    if contents.len() > MAX_TEXT {
        return Err(invalid("text object exceeds size limit"));
    }
    if references.contains(&store_path) {
        return Err(invalid("text object cannot reference itself"));
    }
    let basename = &store_path[PREFIX.len()..];
    let (_, name) = basename.split_once('-').ok_or_else(bad_path)?;
    let expected_path = crate::identity::text(name, contents, references)
        .map_err(|_| invalid("invalid text object name or reference"))?;
    if expected_path != store_path {
        return Err(invalid("text object does not match its store path"));
    }
    let mut nar = Vec::with_capacity(contents.len() + 128);
    for token in [
        crate::nar::MAGIC,
        b"(",
        b"type",
        b"regular",
        b"contents",
        contents,
        b")",
    ] {
        crate::nar::write_string(&mut nar, token)?;
    }
    let digest: [u8; 32] = Sha256::digest(&nar).into();
    let most = crate::nar::MAX_NODES;
    publish_verified_nar(
        store,
        basename,
        &*nar,
        (nar.len(), digest),
        keep,
        most,
        None,
    )
}

fn install_recursive_nar(
    store: &Path,
    store_path: &str,
    nar: &[u8],
    fixed: Option<FixedHash>,
    keep: Keep,
) -> io::Result<InstalledSource> {
    install_recursive_nar_after(store, store_path, nar, fixed, keep, None)
}

fn install_recursive_nar_after(
    store: &Path,
    store_path: &str,
    nar: &[u8],
    fixed: Option<FixedHash>,
    keep: Keep,
    verified: Option<&mut VerifiedObjects>,
) -> io::Result<InstalledSource> {
    let bad_path = || invalid("invalid recursive source store path");
    crate::metadata::path_hash(store_path).ok_or_else(bad_path)?;
    if nar.len() > crate::source::LargeSource::MAX_NAR {
        return Err(invalid("source NAR exceeds size limit"));
    }
    let basename = &store_path[PREFIX.len()..];
    let (_, name) = basename.split_once('-').ok_or_else(bad_path)?;
    let digest: [u8; 32] = Sha256::digest(nar).into();
    // Only a source, such as a flake input, may have more.
    let most = match fixed {
        Some(_) => crate::nar::MAX_NODES,
        None => crate::nar::MAX_SOURCE_NODES,
    };
    let hash = match fixed {
        Some(FixedHash::Nar(expected)) if expected == digest => FixedHash::Nar(expected),
        Some(FixedHash::NarSha512(expected))
            if <[u8; 64]>::from(Sha512::digest(nar)) == expected =>
        {
            FixedHash::NarSha512(expected)
        }
        Some(FixedHash::Nar(_) | FixedHash::NarSha512(_)) => {
            return Err(invalid("fixed output NAR digest mismatch"));
        }
        Some(FixedHash::NarSha1(_) | FixedHash::NarMd5(_)) => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "unsupported fixed output NAR hash algorithm",
            ));
        }
        Some(_) => return Err(invalid("expected a recursive fixed output hash")),
        None => FixedHash::Nar(digest),
    };
    if crate::identity::FixedOutput::from_hash(name, hash)
        .map_err(|_| bad_path())?
        .path
        != store_path
    {
        // `builtins.fetchurl` produces a flat-hashed single regular file.
        // Accept a canonical single-file NAR whose flat digest matches `store_path`.
        let matches_flat = fixed.is_none()
            && FixedHash::Nar(digest)
                .encode("sri")
                .ok()
                .and_then(|nar_sri| {
                    crate::source::VerifiedSource::verify_file(nar, &nar_sri)
                        .and_then(|source| source.file(""))
                        .ok()
                        .and_then(|bytes| {
                            crate::identity::flat(name, Sha256::digest(bytes).into()).ok()
                        })
                })
                .is_some_and(|flat_path| flat_path == store_path);
        if !matches_flat {
            return Err(invalid("source NAR does not match its store path"));
        }
    }
    let nar_of = (nar.len(), digest);
    publish_verified_nar(store, basename, nar, nar_of, keep, most, verified)
}

// `nar` has `size` bytes with the SHA-256 `digest`, and may have `most` entries. One that
// `verified` vouches for is not checked again.
fn publish_verified_nar(
    store: &Path,
    basename: &str,
    nar: impl io::Read,
    (size, digest): (usize, [u8; 32]),
    keep: Keep,
    most: usize,
    mut verified: Option<&mut VerifiedObjects>,
) -> io::Result<InstalledSource> {
    let verbatim = match keep {
        Keep::Checked => false,
        Keep::Verbatim => true,
        Keep::Present { verbatim } => {
            let nar_hash = nix_hash(&digest);
            let path = check_present(store, basename, (size as u64, &nar_hash), verbatim, most)?;
            return Ok(InstalledSource { path, nar_hash });
        }
    };
    // The system store always keeps links verbatim, as at their original paths.
    let system = crate::system::guard(store)?;
    let verbatim = verbatim || system;
    if store.canonicalize()?.as_os_str() != store.as_os_str() {
        return Err(invalid("expected a canonical store directory"));
    }
    let _activity = install_lock(store, system)?;
    let path = store.join(basename);
    let nar_hash = nix_hash(&digest);
    let expected = (size as u64, nar_hash.as_str());
    // Under the lock, as for a signed object.
    let known = verified
        .as_ref()
        .is_some_and(|verified| verified.vouches_for_nar(store, basename, expected));
    let links = nar::Links {
        store,
        max_nodes: match system {
            true => crate::nar::MAX_NODES,
            false => most,
        },
        dependencies: HashSet::new(),
        own: None,
        references: &nar::no_references,
        verbatim,
        check_root_reference: true,
        fingerprinted: verbatim && known,
        deferred: None,
        tree_check: None,
    };
    let publication = install_archive(
        &path,
        &links,
        expected,
        &never_linked,
        None,
        || Ok(()),
        || Ok(nar),
    )?;
    if let Publication::Reused = publication {
        crate::gc::check_reuse(store, basename)?;
        // A batched installation may have left this rename to a later sync.
        // In the system store, whose writers may have been interrupted
        // before their sync, always sync before reporting success.
        let dir = File::open(store)?;
        if system || batched_sync(&dir)? {
            sync_store(&dir)?;
        }
    }
    if let Some(verified) = &mut verified {
        verified.record_nar(store, basename, expected);
    }
    Ok(InstalledSource { path, nar_hash })
}

/// What becomes of an object that is given to a store.
#[derive(Clone, Copy)]
enum Keep {
    /// Install it unless it is there, checking its links.
    Checked,
    /// Install it unless it is there, with its links as they are.
    Verbatim,
    /// Only check the one that is there.
    Present { verbatim: bool },
}

/// The objects that are in a private store already. The functions here make the same
/// checks as the ones that install, but write nothing in the store or beside it: a
/// missing object is a `NotFound` error, and one that was hashed in full is not
/// recorded as such. So they are safe while another process replaces or removes the
/// store.
#[derive(Debug, Clone, Copy)]
pub struct Present<'a>(&'a Path);

impl<'a> Present<'a> {
    /// An existing store as for [install_source], but not the system store.
    pub const fn new(store: &'a Path) -> Self {
        Self(store)
    }

    /// Check what [install_source_verbatim] installed.
    pub fn source_verbatim(self, store_path: &str, nar: &[u8]) -> io::Result<InstalledSource> {
        install_recursive_nar(self.0, store_path, nar, None, Self::VERBATIM)
    }

    /// Check what [install_pinned_source_verbatim] installed.
    pub fn pinned_source_verbatim(
        self,
        store_path: &str,
        archive: &crate::source::PinnedArchive,
    ) -> io::Result<InstalledSource> {
        install_pinned(self.0, store_path, archive, Self::VERBATIM, None)
    }

    /// Check what [install_fixed_nar_verbatim] installed.
    pub fn fixed_nar_verbatim(
        self,
        store_path: &str,
        hash: FixedHash,
        nar: &[u8],
    ) -> io::Result<InstalledSource> {
        install_recursive_nar(self.0, store_path, nar, Some(hash), Self::VERBATIM)
    }

    /// Check what [install_text] installed.
    pub fn text(
        self,
        store_path: &str,
        contents: &[u8],
        references: &[&str],
    ) -> io::Result<InstalledSource> {
        let keep = Keep::Present { verbatim: false };
        install_text_as(self.0, store_path, contents, references, keep)
    }

    /// Check that the store has the object of a narinfo, with the contents that it
    /// signs, and return its path. `client` checks the narinfo as
    /// [Client::check_narinfo] does with `key`, but one that other keys signed is an
    /// error here. The object is one that a verbatim install of a [Client] left. If it
    /// changed since it was last hashed, or never was, this reads all of it.
    pub fn narinfo(self, client: &Client, key: &str, text: &str) -> io::Result<PathBuf> {
        let signed = client.check_narinfo(key, text).map_err(io::Error::other)?;
        let path = signed.ok_or_else(|| invalid("no trusted key signed the narinfo"))?;
        let object = client.parse(&path, text).map_err(invalid)?;
        let basename = &path[PREFIX.len()..];
        let expected = (object.nar_size, object.nar_hash.as_str());
        check_present(self.0, basename, expected, true, crate::nar::MAX_NODES)
    }

    const VERBATIM: Keep = Keep::Present { verbatim: true };
}

fn check_present(
    store: &Path,
    basename: &str,
    (nar_size, nar_hash): (u64, &str),
    verbatim: bool,
    most: usize,
) -> io::Result<PathBuf> {
    if crate::system::guard(store)? {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "expected a private store",
        ));
    }
    if store.canonicalize()?.as_os_str() != store.as_os_str() {
        return Err(invalid("expected a canonical store directory"));
    }
    // Unlike [private_dir], this leaves abandoned stages alone.
    let _activity = StoreLock::shared(open_private(store)?)?;
    claim::refuse_claimed(store, basename)?;
    let path = store.join(basename);
    path.symlink_metadata()?;
    let object = [(OsStr::new(basename), nar_size, nar_hash)];
    if !(verbatim && fingerprint::matched(store, &object) == [true]) {
        let links = nar::Links {
            store,
            max_nodes: most,
            dependencies: HashSet::new(),
            own: None,
            references: &nar::no_references,
            verbatim,
            check_root_reference: true,
            fingerprinted: false,
            deferred: None,
            tree_check: None,
        };
        verify_existing(&path, &links, nar_size, nar_hash, false, None)?;
    }
    crate::gc::check_reuse(store, basename)?;
    Ok(path)
}

/// Make the next reuse of every object in a verbatim `store` hash its
/// contents in full.
///
/// [Client::install_verbatim] and the other verbatim installs hash a new
/// object before publishing it, or an existing one once, then record its
/// file metadata in the store's private state directory,
/// `.mise-pkg-state-<store name>` beside the store. Later installs
/// reuse it by that metadata alone while nothing about it changed, change
/// times included, and hash it in full otherwise. This removes those
/// records. Use it to check for corruption the metadata cannot show, such
/// as bit rot on the device.
///
/// It waits for the installs into `store` that are running, so that none
/// records a fingerprint after it returns. Do not call it from an install's
/// callback: that install waits for the callback.
pub fn forget_verbatim_fingerprints(store: &Path) -> io::Result<()> {
    fingerprint::forget_all(store)
}

/// Remove the object `store_path` and its fingerprint from a private verbatim
/// `store`, so that the next install downloads it again. For an object that an
/// install refused because it no longer has its signed contents: installs never
/// replace one themselves. Returns whether there was an object.
///
/// Waits for the installs into `store` that are running, and holds others off.
/// Someone who only reads the store isn't noticed, so keep those out yourself.
/// The object leaves its path in one step. If this process dies after that, the
/// next install removes the rest.
///
/// Refuses, before changing anything there, an object with a file of another
/// user or that a build writes in place, the system store, and a store with a
/// [crate::gc::Registry], which has [crate::gc::Registry::repair].
pub fn remove_damaged(store: &Path, store_path: &str) -> io::Result<bool> {
    let (store, _activity) = hold_for_repair(store, store_path)?;
    let name = &store_path[PREFIX.len()..];
    let path = store.join(name);
    let Some(meta) = own_object(&store, name)? else {
        return Ok(false);
    };
    fingerprint::forget_one(&store, name)?;
    if meta.is_dir() {
        // Under a stage's name, a later install clears what is left. The object
        // is sealed, and macOS 15 refuses a plain rename of it.
        let stage = tempfile::Builder::new()
            .prefix(STAGE_PREFIX)
            .rand_bytes(40 - STAGE_PREFIX.len())
            .make_in(&store, |stage| jdix_core::sealed::rename(&path, stage))?;
        let (_, stage) = stage.into_parts();
        #[cfg(test)]
        if CRASH_REMOVING.take() {
            let _ = stage.keep();
            return Err(invalid("stopped while removing"));
        }
        claim::remove_stage(&File::open(&store)?, &stage)?;
    } else {
        fs::remove_file(&path)?;
    }
    fsync(File::open(&store)?)?;
    Ok(true)
}

/// Move the object `store_path` out of a private verbatim `store` to `to`, which must be
/// on the same file system, and remove its fingerprint. The caller deletes it there,
/// without keeping installs waiting meanwhile. Returns whether there was an object.
///
/// Waits and refuses as [remove_damaged] does, and notices readers as little.
pub fn detach_object(store: &Path, store_path: &str, to: &Path) -> io::Result<bool> {
    let (store, _activity) = hold_for_repair(store, store_path)?;
    let name = &store_path[PREFIX.len()..];
    if own_object(&store, name)?.is_none() {
        return Ok(false);
    }
    fingerprint::forget_one(&store, name)?;
    jdix_core::sealed::rename_path_noreplace(&store.join(name), to)?;
    fsync(File::open(&store)?)?;
    Ok(true)
}

/// Lock a private verbatim store for changing the object `store_path`, and
/// clear abandoned stages. Returns its canonical path.
fn hold_for_repair(store: &Path, store_path: &str) -> io::Result<(PathBuf, StoreLock)> {
    crate::metadata::path_hash(store_path).ok_or_else(|| invalid("invalid store path"))?;
    let store = store.canonicalize()?;
    if crate::system::guard(&store)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the system store has its own repair",
        ));
    }
    let activity = StoreLock::exclusive(open_private(&store)?)?;
    if store.join(".mise-pkg-roots-v1").symlink_metadata().is_ok() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "use Registry::repair for a registry-managed store",
        ));
    }
    clear_stages(&store)?;
    for entry in fs::read_dir(&store)? {
        clear_swapped(&entry?)?;
    }
    Ok((store, activity))
}

/// The object `name`, if it is there. One with a file of another user or that
/// a build writes in place is an error.
fn own_object(store: &Path, name: &str) -> io::Result<Option<fs::Metadata>> {
    claim::refuse_claimed(store, name)?;
    let path = store.join(name);
    let meta = match path.symlink_metadata() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        meta => meta?,
    };
    // Also makes every directory searchable, so that nothing hides below one.
    owner::ownership(&path, true)?.require_own()?;
    Ok(Some(meta))
}

impl Client {
    /// Replace the object `store_path` in a private verbatim `store`, which an
    /// install refused, with a new download. Unlike with [remove_damaged], the
    /// old one stays until the new one is complete and has the contents that a
    /// trusted key signed. `fetch` gets the key of the narinfo, then that of
    /// the archive. On an error, the old object is still there, unless the new
    /// one took its place and could not be made read-only. An install refuses
    /// that one, too.
    ///
    /// The two change places in one step, so that a process that dies leaves
    /// either. A file system that can't do that needs two steps: if the process
    /// dies between them, the object is missing, and the next install downloads
    /// it.
    ///
    /// Locks and refuses the same as [remove_damaged].
    pub fn replace_damaged<R: Read>(
        &self,
        store: &Path,
        store_path: &str,
        mut fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Replaced, Error> {
        let local = |source| Error::Store {
            path: store_path.to_owned(),
            source,
        };
        let (store, _activity) = hold_for_repair(store, store_path).map_err(local)?;
        let name = &store_path[PREFIX.len()..];
        if own_object(&store, name).map_err(local)?.is_none() {
            return Err(local(io::ErrorKind::NotFound.into()));
        }
        let mut text = String::new();
        fetch(&format!("{}.narinfo", &name[..32]))
            .and_then(|body| {
                body.take(crate::MAX_NARINFO_SIZE + 1)
                    .read_to_string(&mut text)
            })
            .map_err(local)?;
        if text.len() as u64 > crate::MAX_NARINFO_SIZE {
            return Err(local(invalid("narinfo is too large")));
        }
        let object = self
            .parse(store_path, &text)
            .map_err(|reason| crate::wrong(store_path, reason))?;
        replace_object(&store, name, &object, self.tree_check(), &mut fetch).map_err(local)
    }
}

/// What [Client::replace_damaged] did.
#[derive(Debug)]
#[non_exhaustive]
pub struct Replaced {
    /// Why the store could not be synced after that. The new object is at its
    /// path and its contents are on disk, but after a power loss the old one
    /// can be back.
    pub unsynced: Option<io::Error>,
}

/// [Client::replace_damaged] for an object that the caller authenticated and
/// whose `store` it holds.
fn replace_object<R: Read>(
    store: &Path,
    name: &str,
    object: &Object,
    tree_check: Option<&crate::TreeCheck>,
    fetch: &mut impl FnMut(&str) -> io::Result<R>,
) -> io::Result<Replaced> {
    let path = store.join(name);
    let links = nar::Links {
        store,
        max_nodes: crate::nar::MAX_NODES,
        dependencies: HashSet::new(),
        own: None,
        references: &nar::no_references,
        verbatim: true,
        check_root_reference: true,
        fingerprinted: false,
        deferred: None,
        tree_check,
    };
    let store_dir = File::open(store)?;
    let batched = batched_sync(&store_dir)?;
    let budget = TransferBudget::new(MAX_CLOSURE_SIZE);
    let staged = stage_one(object, name, &links, fetch, &budget, batched)?;
    flush_device(&store_dir, batched, staged.links)?;

    fingerprint::forget_one(store, name)?;
    let new = staged.tree.symlink_metadata()?;
    let old = path.symlink_metadata()?;
    if old.is_dir() {
        // Moving a directory to another parent needs write access to it, and
        // on macOS 15 any move does.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
    }
    let replaced = match swap_staged(staged, &path, &store_dir) {
        Ok(result) => result,
        Err(staged) => {
            let expected = (object.nar_size, object.nar_hash.as_str());
            move_aside(*staged, &path, &links, expected, &store_dir)
        }
    };
    let Err(error) = replaced else {
        return Ok(Replaced { unsynced: None });
    };
    // Some errors follow the move.
    let now = path.symlink_metadata()?;
    if (now.dev(), now.ino()) == (new.dev(), new.ino()) {
        let unsynced = match now.is_dir() && now.mode() != new.mode() {
            true => {
                seal_moved(&path, &new)?;
                sync_store(&store_dir).err()
            }
            false => Some(error),
        };
        return Ok(Replaced { unsynced });
    }
    if old.is_dir() {
        // Seal it again. It is damaged either way.
        let _ = fs::set_permissions(&path, old.permissions());
    }
    Err(error)
}

/// Seal the directory `new` at `path`, which was opened up to be moved there. No
/// one may take it for an object before that.
fn seal_moved(path: &Path, new: &fs::Metadata) -> io::Result<()> {
    use rustix::fs::{Mode, OFlags, fchmod, open};
    #[cfg(test)]
    if REPLACING.get() == Replacing::FailSeal {
        return Err(invalid("could not seal it at all"));
    }
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let tree = File::from(open(path, flags, Mode::empty())?);
    let meta = tree.metadata()?;
    if (meta.dev(), meta.ino()) != (new.dev(), new.ino()) {
        return Err(invalid("the new object was replaced"));
    }
    fchmod(&tree, Mode::from_raw_mode(new.mode() as _))?;
    tree.sync_all()
}

/// Put a verified and flushed tree at `path` in one step, and remove what was
/// there. Gives the tree back if the file system can't do that.
fn swap_staged(
    mut staged: Staged,
    path: &Path,
    store_dir: &File,
) -> Result<io::Result<()>, Box<Staged>> {
    #[cfg(test)]
    if REPLACING.get() == Replacing::NoSwap || REPLACING.get() == Replacing::FailMove {
        return Err(Box::new(staged));
    }
    // The stage's lock is on the tree itself if that is a directory.
    let swapped = jdix_core::sealed::exchange_paths_locked(&staged.stage.lock, &staged.tree, path);
    #[cfg(test)]
    let swapped = swapped.and_then(|()| match tests::FAIL_RESEAL.get() {
        true => fs::set_permissions(path, fs::Permissions::from_mode(0o755))
            .and(Err(io::Error::other("could not seal it again"))),
        false => Ok(()),
    });
    if let Err(error) = &swapped
        && error.kind() == io::ErrorKind::Unsupported
    {
        return Err(Box::new(staged));
    }
    // An error can follow the swap too. So the stage has either tree now, and
    // making its directories writable by path could follow links of the old one.
    staged.directories.0.clear();
    let synced = swapped.and_then(|()| {
        if let Some(fingerprint) = staged.fingerprint.take() {
            fingerprint::record_published(fingerprint, path);
        }
        sync_store(store_dir)
    });
    #[cfg(test)]
    let synced = match REPLACING.get() {
        Replacing::FailSync => Err(invalid("could not sync")),
        _ => synced,
    };
    // What stays of the old one, a later install clears, or if it is no
    // directory, a repair or collection.
    let Stage { dir, lock: _lock } = staged.stage;
    #[cfg(test)]
    if REPLACING.get() == Replacing::DieAfterSwap {
        let _ = dir.keep();
        return Ok(Err(invalid("stopped after the swap")));
    }
    let _ = claim::remove_stage(store_dir, &dir.keep());
    Ok(synced)
}

/// As [swap_staged] in two steps, for a file system that can't swap. If this
/// process is killed between them, the object is missing and gets downloaded.
fn move_aside(
    staged: Staged,
    path: &Path,
    links: &nar::Links,
    expected: (u64, &str),
    store_dir: &File,
) -> io::Result<()> {
    let old = Stage::new(links.store, 40)?;
    let aside = old.dir.path().join("old");
    jdix_core::sealed::rename(path, &aside)?;
    let admit = || {
        #[cfg(test)]
        if REPLACING.get() == Replacing::FailMove {
            return Err(invalid("stopped while replacing"));
        }
        Ok(())
    };
    let published = publish_staged(
        staged,
        path,
        links,
        expected,
        &never_linked,
        (store_dir, false),
        admit,
    );
    if published.is_err() && path.symlink_metadata().is_err() {
        jdix_core::sealed::rename(&aside, path)?;
    }
    let Stage { dir, lock: _lock } = old;
    let _ = claim::remove_stage(store_dir, &dir.keep());
    published.map(drop)
}

/// What a test makes of [Client::replace_damaged].
#[cfg(test)]
#[derive(Clone, Copy, PartialEq)]
enum Replacing {
    Normal,
    /// Act as a file system that can't swap.
    NoSwap,
    /// As [Self::NoSwap], and fail with the old object moved aside.
    FailMove,
    FailSync,
    /// Fail to seal the new object after an error that followed the move.
    FailSeal,
    DieAfterSwap,
}

#[cfg(test)]
thread_local! {
    /// Make the next [remove_damaged] on this thread stop halfway.
    static CRASH_REMOVING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static REPLACING: std::cell::Cell<Replacing> = const { std::cell::Cell::new(Replacing::Normal) };
}

/// Publish a local object, such as a build output, verbatim at
/// `<store>/<name>` from its uncompressed NAR, which must hash to
/// `(nar_size, nar_hash)`. An existing object must match the same hash.
/// Links are kept as they are. References are the caller's to check.
/// Import into an existing store, which it never creates, after `check`
/// approves it. The check runs while this holds the store directory open
/// and locked, and the path must still name that directory afterwards.
pub(crate) fn import_verbatim<R: Read>(
    store: &Path,
    check: impl FnOnce() -> io::Result<()>,
    store_path: &str,
    expected: (u64, &str),
    references: &[String],
    nar: R,
) -> io::Result<PathBuf> {
    crate::metadata::path_hash(store_path).ok_or_else(|| invalid("invalid store path"))?;
    let basename = &store_path[PREFIX.len()..];
    let _activity = locked_existing(store, check)?;
    let path = store.join(basename);
    let links = nar::Links {
        store,
        // Even for a source in the closure. Collecting garbage, in released versions
        // too, fails for the whole store if one object has more.
        max_nodes: crate::nar::MAX_NODES,
        dependencies: HashSet::new(),
        own: None,
        references: &nar::no_references,
        verbatim: true,
        check_root_reference: false,
        fingerprinted: false,
        deferred: None,
        tree_check: None,
    };
    let open = || Ok(BufReader::with_capacity(COPY_BUF_LEN, nar));
    // A stale record goes under the name's publication lock, held until
    // the new record is written below.
    let admit = || crate::gc::clear_local(store, store_path, expected, references);
    let publication = install_archive(&path, &links, expected, &never_linked, None, admit, open)?;
    if let Publication::Reused = publication {
        crate::gc::check_reuse(store, basename)?;
        // An earlier or concurrent publication may not have synced its
        // rename yet, or that sync failed: sync before reporting success.
        sync_store(&File::open(store)?)?;
    }
    // The object verified against `expected`, so record it for GC. Still
    // under the store's shared lock, so no GC pass sees it unrecorded but
    // after a crash. A publication holds its name's lock through this; a
    // reuse takes the same lock, so it records after the publisher does.
    let _reuse = match &publication {
        Publication::Reused => crate::gc::lock_reuse(store)?,
        Publication::Published { .. } => None,
    };
    crate::gc::record_local(store, store_path, expected, references)?;
    Ok(path)
}

pub(crate) enum InstallEvent<'a> {
    Selected(&'a [crate::CachedObject]),
    // These trees are complete in private staging. One flush of the
    // filesystem follows, which also covers anything written here.
    Staged(&'a [&'a Object]),
    // Both the admission check and the proof for a newly published tree
    // are serialized with other writers by the same publication lock.
    Publishing(&'a [&'a Object]),
    Verified(&'a Object, Option<&'a StoreLock>),
    // Every object published under this lock has been reported.
    Reported,
}

impl Client {
    /// Resolve the complete closure, then verify and publish immutable objects
    /// one by one. Returns the root first. An error may leave complete verified
    /// objects for reuse, never a partially extracted object at its final path.
    ///
    /// Supply a dedicated, user-owned directory under a trusted parent. It will be
    /// created with mode 0700 if absent. Existing objects are rehashed without
    /// downloading their archives. Store entry modification times are set
    /// to one second after the Unix epoch and checked on reuse.
    /// The store reserves the `.mise-pkg-stage-`
    /// prefix. Cleanup reclaims interrupted stages and skips locked ones.
    /// No relocation or execution takes place.
    ///
    /// Each object may contain up to 100,000 nodes, nested at most 64 levels.
    /// Relative links must stay inside their object, or climb exactly to the
    /// store directory and continue into a verified direct dependency, like
    /// glibc-bin's `bin/ld.so -> ../../<glibc>/lib/ld-linux-x86-64.so.2`.
    /// Absolute Nix links into verified direct dependencies are stored
    /// relatively, including root symlinks to a whole dependency or a path
    /// inside one, and links into a dependency that are relative already are
    /// stored with a leading `./` to tell the two apart. Targets can be real
    /// directories, regular files or further links, and a directory on the way
    /// can be a link too. That makes at most 17 links in a row. Each of those
    /// stays in its object or leads into one that the object refers to itself.
    /// One can be `.`, the directory that it is in, but not end in `/.` or `..`.
    /// Relative root symlinks and targets containing `..` after a named
    /// component are unsupported.
    /// A link to one of the few files of the system that NixOS links to
    /// ([jdix_core::is_system_link]), such as `/dev/null` for a disabled
    /// systemd unit, is kept as it is unless it is the object itself. So is
    /// systemd's relative link to `/etc/environment`
    /// ([jdix_core::is_system_link_at]), which leads to another file from
    /// `store`: never follow it there. Relocation makes it absolute.
    /// Earlier releases refuse relative links into a dependency, so they
    /// cannot verify, reuse or collect a store that holds such an object.
    pub fn install<R: Read>(
        &self,
        root: &str,
        store: &Path,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Vec<Installed>, Error> {
        self.install_roots(&[root], store, fetch, false, |_| Ok(()))
    }

    /// Like [Self::install], but keep every symlink target exactly as
    /// signed, absolute `/nix/store` targets and links between objects
    /// included. Links are neither checked nor followed, so the objects are
    /// only meaningful at their original store paths, such as build inputs
    /// mounted read-only at `/nix/store` in a sandbox. The store layouts
    /// differ, so never share a directory with [Self::install]. An object in
    /// the other layout fails verification.
    ///
    /// The full hash of a newly published object, or of an existing one on
    /// its first reuse, records its file metadata in the store's private
    /// state directory, `.mise-pkg-state-<store name>` beside the store,
    /// never in the store itself. Later reuses skip the hash while that
    /// metadata, change times included, is unchanged. An object whose root
    /// is a file is recorded only by its first reuse. See
    /// [forget_verbatim_fingerprints].
    pub fn install_verbatim<R: Read>(
        &self,
        root: &str,
        store: &Path,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Vec<Installed>, Error> {
        self.install_verbatim_many(&[root], store, fetch)
    }

    /// Install the union of signed closures with [Self::install_verbatim]'s
    /// store layout. The limits of [Self::resolve] apply to the whole union.
    /// Returns each distinct root in first-seen order followed by dependencies
    /// in breadth-first order. Shared objects are verified once per call,
    /// including on reuse. Keep the store immutable while using the results.
    pub fn install_verbatim_many<R: Read>(
        &self,
        roots: &[&str],
        store: &Path,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Vec<Installed>, Error> {
        self.install_roots(roots, store, fetch, true, |_| Ok(()))
    }

    /// Like [Self::install_verbatim_many], but check the entire authenticated
    /// selection before fetching, publishing or reusing any archive.
    pub fn install_verbatim_many_checked<R: Read, E: From<Error>>(
        &self,
        roots: &[&str],
        store: &Path,
        fetch: impl FnMut(&str) -> io::Result<R>,
        validate: impl FnOnce(&[CachedObject]) -> Result<(), E>,
    ) -> Result<Vec<Installed>, E> {
        let mut verified = VerifiedObjects::default();
        self.install_verbatim_many_checked_after(roots, store, &mut verified, fetch, validate)
    }

    /// Like [Self::install_verbatim_many_checked], reusing each object in
    /// `verified` without checking it again if it was verified against the
    /// NAR this selection signs and its root and fingerprint manifest are
    /// unchanged since, and adding each object this install verifies. Pass
    /// the same `verified` to the installs into one `store` that run moments
    /// apart, as one plan's do root by root, so that the objects their
    /// closures share are checked once. Removing the object or
    /// [forget_verbatim_fingerprints] voids its entry.
    pub fn install_verbatim_many_checked_after<R: Read, E: From<Error>>(
        &self,
        roots: &[&str],
        store: &Path,
        verified: &mut VerifiedObjects,
        mut fetch: impl FnMut(&str) -> io::Result<R>,
        validate: impl FnOnce(&[CachedObject]) -> Result<(), E>,
    ) -> Result<Vec<Installed>, E> {
        let mut caches = [CacheSource::new(self, &mut fetch)];
        let result = Self::install_with(
            roots,
            store,
            InstallCaches::Sequential(&mut caches),
            (true, verified),
            validate,
            |_| Ok(()),
        )?;
        require_root(roots.first().copied().unwrap_or_default(), result).map_err(E::from)
    }

    /// Like [Self::install_verbatim_many_checked_after], but resolves and
    /// verifies reachable narinfos concurrently level by level and downloads,
    /// verifies, and stages missing NAR archives concurrently with up to
    /// `max_in_flight` in-flight requests (clamped to `1..=64`).
    ///
    /// Output order, signature verification, closure limits, transfer budget
    /// enforcement, fail-closed error handling, and deterministic postorder
    /// installation match [Self::install_verbatim_many_checked_after].
    pub fn install_verbatim_many_checked_after_concurrent<R: Read, E: From<Error>>(
        &self,
        roots: &[&str],
        store: &Path,
        verified: &mut VerifiedObjects,
        max_in_flight: usize,
        fetch: impl Fn(&str) -> io::Result<R> + Sync,
        validate: impl FnOnce(&[CachedObject]) -> Result<(), E>,
    ) -> Result<Vec<Installed>, E> {
        let caches = [SharedCacheSource::new(self, &fetch)];
        let result = Self::install_with(
            roots,
            store,
            InstallCaches::Concurrent(&caches, max_in_flight),
            (true, verified),
            validate,
            |_| Ok(()),
        )?;
        require_root(roots.first().copied().unwrap_or_default(), result).map_err(E::from)
    }

    pub(crate) fn install_roots<R: Read>(
        &self,
        roots: &[&str],
        store: &Path,
        mut fetch: impl FnMut(&str) -> io::Result<R>,
        verbatim: bool,
        check: impl FnMut(InstallEvent<'_>) -> io::Result<()>,
    ) -> Result<Vec<Installed>, Error> {
        let mut caches = [CacheSource::new(self, &mut fetch)];
        require_root(
            roots.first().copied().unwrap_or_default(),
            Self::install_with::<_, Error>(
                roots,
                store,
                InstallCaches::Sequential(&mut caches),
                (verbatim, &mut VerifiedObjects::default()),
                |_| Ok(()),
                check,
            )?,
        )
    }

    /// Like [Self::install_roots], downloading and staging on up to
    /// `max_in_flight` workers. `check` runs only on the calling thread, in
    /// the order of a sequential install, for a batch of objects at a time.
    pub(crate) fn install_concurrent<R: Read>(
        &self,
        root: &str,
        store: &Path,
        max_in_flight: usize,
        verbatim: bool,
        fetch: impl Fn(&str) -> io::Result<R> + Sync,
        check: impl FnMut(InstallEvent<'_>) -> io::Result<()>,
    ) -> Result<Vec<Installed>, Error> {
        let caches = [SharedCacheSource::new(self, &fetch)];
        require_root(
            root,
            Self::install_with::<_, Error>(
                &[root],
                store,
                InstallCaches::Concurrent(&caches, max_in_flight),
                (verbatim, &mut VerifiedObjects::default()),
                |_| Ok(()),
                check,
            )?,
        )
    }

    /// Install verbatim using the ordered lookups of [Self::resolve_from_caches].
    /// Each archive is fetched from the cache that authenticated its narinfo.
    /// A root narinfo miss on every cache returns `Ok(None)`. A missing
    /// dependency or any other metadata or archive error is fatal.
    ///
    /// Each cache can sign any path it is asked for. Cache order only sets
    /// lookup precedence. If a later lookup selects a different signed NAR
    /// for an installed path, verification fails and preserves the existing
    /// object. Use a separate private verbatim store for the conflicting NAR.
    pub fn install_verbatim_from_caches<R: Read>(
        root: &str,
        store: &Path,
        caches: &mut [CacheSource<'_, R>],
    ) -> Result<Option<Vec<Installed>>, Error> {
        Self::install_verbatim_from_caches_checked(root, store, caches, |_| Ok(()))
    }

    /// Like [Self::install_verbatim_from_caches], with the pre-install
    /// check of [Self::install_verbatim_many_checked]. A root miss skips it.
    pub fn install_verbatim_from_caches_checked<R: Read, E: From<Error>>(
        root: &str,
        store: &Path,
        caches: &mut [CacheSource<'_, R>],
        validate: impl FnOnce(&[CachedObject]) -> Result<(), E>,
    ) -> Result<Option<Vec<Installed>>, E> {
        Self::install_with(
            &[root],
            store,
            InstallCaches::Sequential(caches),
            (true, &mut VerifiedObjects::default()),
            validate,
            |_| Ok(()),
        )
    }

    /// Like [Self::install_verbatim_from_caches_checked], but resolves and
    /// verifies reachable narinfos concurrently level by level and downloads,
    /// verifies, and stages missing NAR archives concurrently with up to
    /// `max_in_flight` in-flight requests (clamped to `1..=64`).
    ///
    /// Per-path cache precedence, output order, signature verification,
    /// closure limits, transfer budget enforcement, fail-closed error
    /// handling, and deterministic postorder installation match
    /// [Self::install_verbatim_from_caches_checked].
    pub fn install_verbatim_from_caches_checked_concurrent<R: Read, E: From<Error>>(
        root: &str,
        store: &Path,
        caches: &[SharedCacheSource<'_, R>],
        max_in_flight: usize,
        validate: impl FnOnce(&[CachedObject]) -> Result<(), E>,
    ) -> Result<Option<Vec<Installed>>, E> {
        Self::install_with(
            &[root],
            store,
            InstallCaches::Concurrent(caches, max_in_flight),
            (true, &mut VerifiedObjects::default()),
            validate,
            |_| Ok(()),
        )
    }

    /// Install `roots` as their own closures, with the verbatim layout or not.
    /// A verbatim install reuses the objects `trusted` vouches for without
    /// checking them, and records in it each object it verifies.
    fn install_with<R: Read, E: From<Error>>(
        roots: &[&str],
        store: &Path,
        mut caches: InstallCaches<'_, '_, R>,
        (verbatim, trusted): (bool, &mut VerifiedObjects),
        validate: impl FnOnce(&[CachedObject]) -> Result<(), E>,
        mut check: impl FnMut(InstallEvent<'_>) -> io::Result<()>,
    ) -> Result<Option<Vec<Installed>>, E> {
        // Anchor before any callback can change the working directory. Trim
        // trailing slashes and /. without resolving the final symlink.
        let store =
            std::path::absolute(store.components().as_path()).map_err(|source| Error::Store {
                path: store.display().to_string(),
                source,
            })?;
        // A store under /nix must be the user's own system store, never one
        // that Nix manages. Its objects sit at their original paths, where
        // absolute links between them resolve, so it takes only the verbatim
        // layout.
        let system = crate::system::guard(&store).map_err(|source| Error::Store {
            path: store.display().to_string(),
            source,
        })?;
        if system && !verbatim {
            return Err(Error::Store {
                path: store.display().to_string(),
                source: invalid("the system store holds objects verbatim only"),
            }
            .into());
        }
        let task = Task::start("looking up store paths");
        let Some(objects) = caches.resolve(roots)? else {
            task.finish();
            return Ok(None);
        };
        task.finish();
        validate(&objects)?;
        // Cover stage cleanup, publication and warm verification. Concurrent
        // installers share this lock. Only a GC snapshot needs exclusivity.
        let _activity = install_lock(&store, system).map_err(|source| Error::Store {
            path: store.display().to_string(),
            source,
        })?;
        let missing = crate::gc::preflight(
            &store,
            objects
                .iter()
                .map(|record| &record.object.store_path[PREFIX.len()..]),
        )
        .map_err(|source| Error::Store {
            path: store.display().to_string(),
            source,
        })?;
        check(InstallEvent::Selected(&objects)).map_err(|source| Error::Store {
            path: store.display().to_string(),
            source,
        })?;
        let store_error = |source| Error::Store {
            path: store.display().to_string(),
            source,
        };
        // Opened before any rename below, so a sync through it reports the
        // writeback errors of every one: each publication's staging syncfs
        // and the closing fsync both use it.
        let store_dir = File::open(&store).map_err(store_error)?;
        // A batched publication leaves its rename to a later sync, here or
        // in the installer that published it, which may still be running
        // or may have failed. So a reused object may not be durable yet
        // either. Every other installer synced its rename at once.
        let batched = batched_sync(&store_dir).map_err(store_error)?;
        // Objects that may not be durable yet, and any reported after them,
        // in order. Verified means durable, so each waits for a sync that
        // started after its rename: the next publication's, or the last
        // one below.
        let mut unsynced: Vec<&Object> = Vec::new();
        // Reverse breadth-first order can visit a shared dependency too late.
        // Walk references in postorder, skipping back edges. Absolute links
        // across a back edge fail closed even with a populated local cache.
        let by_path: HashMap<_, _> = objects
            .iter()
            .map(|record| (record.object.store_path.as_str(), record))
            .collect();
        let references = |name: &str, path: &str| {
            let record = by_path.get(format!("{PREFIX}{name}").as_str());
            let object = &record.ok_or_else(|| unrecorded(name))?.object;
            Ok(object.references.iter().any(|reference| reference == path))
        };
        // An object this install's caller verified against the same signed
        // NAR is not checked again while its root and manifest are the ones
        // seen then, checked here before any fetch. A republished object has
        // a new root and a reset removes the manifest, so either is checked
        // in turn. So is one the registry found missing.
        let known: HashSet<&str> = if verbatim {
            objects
                .iter()
                .map(|record| &record.object)
                .filter(|object| {
                    !missing.contains(&object.store_path[PREFIX.len()..])
                        && trusted.vouches_for(object, &store)
                })
                .map(|object| object.store_path.as_str())
                .collect()
        } else {
            HashSet::new()
        };
        // Check every verbatim object's fingerprint at once, on shared
        // threads, rather than each in turn below. The answers are used only
        // when every object is present and matched. Then no fetch runs
        // between this check and the reuse it allows, and the check is as
        // recent as one made in turn. Otherwise each is checked in turn.
        let fingerprinted: HashSet<&str> = if verbatim
            && objects.iter().all(|record| {
                let name = &record.object.store_path[PREFIX.len()..];
                !missing.contains(name) && store.join(name).symlink_metadata().is_ok()
            }) {
            let keys: Vec<_> = objects
                .iter()
                .filter(|record| !known.contains(record.object.store_path.as_str()))
                .map(|record| {
                    let object = &record.object;
                    let name = OsStr::new(&object.store_path[PREFIX.len()..]);
                    (name, object.nar_size, object.nar_hash.as_str())
                })
                .collect();
            let matched = keys.is_empty() || {
                let matched = fingerprint::matched(&store, &keys);
                matched.iter().all(|matched| *matched)
            };
            if matched {
                objects
                    .iter()
                    .map(|record| record.object.store_path.as_str())
                    .collect()
            } else {
                known
            }
        } else {
            known
        };
        let task = Task::counted("installing store paths", objects.len() as u64);
        let mut seen = HashSet::new();
        let mut verified = HashSet::new();
        let transfer_budget = TransferBudget::new(MAX_CLOSURE_SIZE);
        let mut pending: Vec<_> = objects.iter().rev().map(|record| (record, false)).collect();
        let batch_stage = verbatim && batched;
        let mut staged_batch: Vec<StagedObject<'_, '_>> = Vec::new();
        // Dependencies staged earlier in the current verbatim batch have already
        // been fetched and verified against their signed NAR, and will be
        // published in postorder before any dependent in the batch.
        let mut staged_paths: HashSet<&str> = HashSet::new();
        let install_ctx = InstallContext {
            store: &store,
            verbatim,
            batched,
            system,
            missing: &missing,
        };
        if let InstallCaches::Concurrent(shared_caches, max_in_flight) = caches {
            let mut order = Vec::with_capacity(objects.len());
            let mut prior = HashSet::new();
            let mut fetch_indices = Vec::new();
            while let Some((record, expanded)) = pending.pop() {
                let object = &record.object;
                if !expanded {
                    if seen.insert(&object.store_path) {
                        pending.push((record, true));
                        for reference in &object.references {
                            pending.push((by_path[reference.as_str()], false));
                        }
                    }
                    continue;
                }
                let name = &object.store_path[PREFIX.len()..];
                let path = store.join(name);
                let links = nar::Links {
                    store: &store,
                    max_nodes: crate::nar::MAX_NODES,
                    dependencies: object
                        .references
                        .iter()
                        .filter(|r| {
                            prior.contains(r.as_str()) || !verbatim && **r == object.store_path
                        })
                        .map(|r| &r[PREFIX.len()..])
                        .collect(),
                    own: (!verbatim).then_some(name),
                    references: &references,
                    verbatim,
                    check_root_reference: true,
                    fingerprinted: fingerprinted.contains(object.store_path.as_str()),
                    deferred: None,
                    tree_check: shared_caches[record.cache_index].client.tree_check(),
                };
                let needs_fetch = match path.symlink_metadata() {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        claim::refuse_claimed(&store, name).is_ok()
                    }
                    _ => false,
                };
                if needs_fetch {
                    fetch_indices.push(order.len());
                }
                prior.insert(object.store_path.as_str());
                order.push(PlannedObject {
                    record,
                    name,
                    path,
                    links,
                    needs_fetch,
                });
            }
            let mut commit = CommitState {
                store_dir: &store_dir,
                ctx: &install_ctx,
                trusted,
                unsynced: &mut unsynced,
                verified: &mut verified,
                staged_batch: &mut staged_batch,
                share: &StagingShare::new(&STAGING),
                check: &mut check,
            };
            install_plan_concurrent(
                &order,
                &fetch_indices,
                shared_caches,
                max_in_flight,
                &transfer_budget,
                &task,
                &mut commit,
            )?;
        } else {
            while let Some((record, expanded)) = pending.pop() {
                let object = &record.object;
                if !expanded {
                    if seen.insert(&object.store_path) {
                        pending.push((record, true));
                        for reference in &object.references {
                            pending.push((by_path[reference.as_str()], false));
                        }
                    }
                    continue;
                }
                let name = &object.store_path[PREFIX.len()..];
                task.message(object.store_path.clone());
                let path = store.join(name);
                let links = nar::Links {
                    store: &store,
                    max_nodes: crate::nar::MAX_NODES,
                    dependencies: object
                        .references
                        .iter()
                        .filter(|r| {
                            verified.contains(r.as_str())
                                || staged_paths.contains(r.as_str())
                                || !verbatim && **r == object.store_path
                        })
                        .map(|r| &r[PREFIX.len()..])
                        .collect(),
                    own: (!verbatim).then_some(name),
                    references: &references,
                    verbatim,
                    check_root_reference: true,
                    fingerprinted: fingerprinted.contains(object.store_path.as_str()),
                    deferred: None,
                    tree_check: caches.client(record.cache_index).tree_check(),
                };
                let local = |source| Error::Store {
                    path: object.store_path.clone(),
                    source,
                };
                if batch_stage {
                    match check_existing(object, &path, &links, &never_linked).map_err(local)? {
                        Some(publication) => {
                            // Publish earlier staged dependencies before finishing a
                            // reused dependent, preserving postorder durability.
                            flush_staged_batch(
                                &mut staged_batch,
                                &store_dir,
                                &install_ctx,
                                trusted,
                                &mut unsynced,
                                &mut verified,
                                &mut check,
                            )?;
                            staged_paths.clear();
                            finish_one(
                                object,
                                &install_ctx,
                                (publication, true),
                                trusted,
                                &mut unsynced,
                                &mut verified,
                                &mut check,
                            )?;
                            task.advance(1);
                        }
                        None => {
                            let staged = stage_one(
                                object,
                                name,
                                &links,
                                &mut |key| caches.fetch(record.cache_index, key),
                                &transfer_budget,
                                true,
                            )
                            .map_err(local)?;
                            task.advance(1);
                            staged_paths.insert(object.store_path.as_str());
                            staged_batch.push((object, path, links, staged));
                            if staged_batch.len() >= STAGE_BATCH {
                                flush_staged_batch(
                                    &mut staged_batch,
                                    &store_dir,
                                    &install_ctx,
                                    trusted,
                                    &mut unsynced,
                                    &mut verified,
                                    &mut check,
                                )?;
                                staged_paths.clear();
                            }
                        }
                    }
                    continue;
                }
                let publication = install_one(
                    object,
                    &path,
                    &links,
                    &mut |key| caches.fetch(record.cache_index, key),
                    &transfer_budget,
                    Some(&store_dir),
                    || check(InstallEvent::Publishing(&[object])),
                )
                .map_err(local)?;
                finish_one(
                    object,
                    &install_ctx,
                    (publication, true),
                    trusted,
                    &mut unsynced,
                    &mut verified,
                    &mut check,
                )?;
                task.advance(1);
            }
        }
        let flushed: Result<(), E> = flush_staged_batch(
            &mut staged_batch,
            &store_dir,
            &install_ctx,
            trusted,
            &mut unsynced,
            &mut verified,
            &mut check,
        );
        staged_paths.clear();
        // A refused batch does not concern the objects still waiting. After a
        // failed sync none are.
        let settled = settle_unsynced(&mut unsynced, &store_dir, &install_ctx, &mut check);
        flushed?;
        settled?;
        task.finish();
        let installed = objects
            .into_iter()
            .map(|record| Installed {
                path: store.join(&record.object.store_path[PREFIX.len()..]),
                object: record.object,
            })
            .collect();
        Ok(Some(installed))
    }
}

enum InstallCaches<'s, 'c, R> {
    Sequential(&'s mut [CacheSource<'c, R>]),
    Concurrent(&'s [SharedCacheSource<'c, R>], usize),
}

impl<'c, R: Read> InstallCaches<'_, 'c, R> {
    fn resolve(&mut self, roots: &[&str]) -> Result<Option<Vec<CachedObject>>, Error> {
        match self {
            Self::Sequential(caches) => resolve_caches(roots, caches),
            Self::Concurrent(caches, max_in_flight) => {
                resolve_caches_concurrent(roots, caches, *max_in_flight)
            }
        }
    }

    fn client(&self, cache_index: usize) -> &'c Client {
        match self {
            Self::Sequential(caches) => caches[cache_index].client,
            Self::Concurrent(caches, _) => caches[cache_index].client,
        }
    }

    fn fetch(&mut self, cache_index: usize, key: &str) -> io::Result<R> {
        match self {
            Self::Sequential(caches) => (caches[cache_index].fetch)(key),
            Self::Concurrent(caches, _) => (caches[cache_index].fetch)(key),
        }
    }
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

/// Not of kind InvalidData: the tree that needs them isn't damaged, and repair
/// must leave it alone.
fn unrecorded(name: &str) -> io::Error {
    io::Error::other(format!("the references of {PREFIX}{name} aren't recorded"))
}

pub(crate) fn create_private(path: &Path) -> io::Result<File> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    open_private(path)
}

pub(crate) fn open_private(path: &Path) -> io::Result<File> {
    use rustix::fs::{Mode, OFlags, open};

    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let dir = File::from(open(path, flags, Mode::empty())?);
    let meta = dir.metadata()?;
    if !meta.is_dir()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & 0o077 != 0
    {
        return Err(invalid("expected a private, user-owned directory"));
    }
    Ok(dir)
}

// Closing a descriptor alone leaves its lock live if a concurrent spawn
// duplicated the open file description before exec. The guard unlocks at
// the end of each operation. Each holder opens its own independent
// description.
pub(crate) type StoreLock = jdix_core::FileLock;

pub(crate) fn is_stage_name(name: &std::ffi::OsStr) -> bool {
    (34 - nar::FILE_SUFFIX_LEN..=244).contains(&name.len())
        && name
            .as_encoded_bytes()
            .strip_prefix(STAGE_PREFIX.as_bytes())
            .is_some_and(|random| random.iter().all(u8::is_ascii_alphanumeric))
}

fn private_dir(path: &Path) -> io::Result<StoreLock> {
    let activity = StoreLock::shared(create_private(path)?)?;
    clear_stages(path)?;
    Ok(activity)
}

/// Lock an existing store, which this never creates, and approve it with
/// `check` while the lock is held. The path must still name the locked
/// directory afterwards. Only then are abandoned stages cleared, so that a
/// store `check` refuses is never changed.
pub(crate) fn locked_existing(
    path: &Path,
    check: impl FnOnce() -> io::Result<()>,
) -> io::Result<StoreLock> {
    let activity = StoreLock::shared(open_private(path)?)?;
    check()?;
    let (held, now) = (activity.file().metadata()?, path.symlink_metadata()?);
    if (held.dev(), held.ino()) != (now.dev(), now.ino()) {
        return Err(invalid("the store was replaced while importing"));
    }
    clear_stages(path)?;
    Ok(activity)
}

/// The lock for an installation into `store`. The system store must exist
/// and pass its checks under the lock; a private store is created if needed.
fn install_lock(store: &Path, system: bool) -> io::Result<StoreLock> {
    if system {
        locked_existing(store, || crate::system::guard(store).map(drop))
    } else {
        private_dir(store)
    }
}

/// Remove abandoned stages from a locked store.
pub(crate) fn clear_stages(path: &Path) -> io::Result<()> {
    let store = File::open(path)?;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if is_stage_name(&entry.file_name())
            && let Some(_lock) = try_lock_stage(&entry.path())?
        {
            claim::remove_stage(&store, &entry.path())?;
        }
    }
    Ok(())
}

/// Remove what a killed jdix 1.5 or older can have left in a store: the name
/// that an [anonymous_file] had for a moment where the system can't make one
/// without. The file is empty for as long as it has the name. Downloads hold
/// the store shared, so the caller, which holds it exclusively, takes none
/// away. Anything else stays.
pub(crate) fn clear_temporary(store: &Path) -> io::Result<()> {
    for entry in fs::read_dir(store)? {
        let entry = entry?;
        let name = entry.file_name();
        let temporary = name
            .as_encoded_bytes()
            .strip_prefix(b".tmp")
            .is_some_and(|random| {
                random.len() == 6 && random.iter().all(u8::is_ascii_alphanumeric)
            });
        if !temporary {
            continue;
        }
        // Links are not followed.
        let meta = entry.metadata()?;
        if meta.is_file() && meta.len() == 0 && meta.uid() == rustix::process::geteuid().as_raw() {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// Remove `entry` of a store if it has a stage's name but is no directory: what
/// [swap_staged] took out, if its process died then. Links are not followed, and
/// a file of another user stays. No lock is on the entry itself, so the caller
/// holds the store exclusively.
pub(crate) fn clear_swapped(entry: &fs::DirEntry) -> io::Result<()> {
    if is_stage_name(&entry.file_name()) {
        let meta = entry.metadata()?;
        if !meta.is_dir() && meta.uid() == rustix::process::geteuid().as_raw() {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

// A publisher and a cleaner contend only for the same stage. The lock
// follows its inode through rename. StoreLock explicitly unlocks it
// even if a concurrent spawn still holds a duplicate descriptor.
fn try_lock_stage(path: &Path) -> io::Result<Option<StoreLock>> {
    use rustix::fs::{Mode, OFlags, open};
    use rustix::io::Errno;

    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let directory = match open(path, flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let lock = match StoreLock::try_exclusive(directory) {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(None),
        Err(error) => return Err(error),
    };
    // The stage may have been published or removed between open and lock.
    let current = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let locked = lock.file().metadata()?;
    Ok((current.dev() == locked.dev() && current.ino() == locked.ino()).then_some(lock))
}

struct Stage {
    // Drop the temporary tree before releasing the lock, including on errors.
    dir: tempfile::TempDir,
    lock: StoreLock,
}

impl Stage {
    fn new(store: &Path, len: usize) -> io::Result<Self> {
        for _ in 0..8 {
            let dir = tempfile::Builder::new()
                .prefix(STAGE_PREFIX)
                .rand_bytes(len - STAGE_PREFIX.len())
                .tempdir_in(store)?;
            if let Some(lock) = try_lock_stage(dir.path())? {
                return Ok(Self { dir, lock });
            }
            // A sweep claimed the still-empty directory between mkdir and
            // lock. Leave removal to that sweep and choose another name.
            let _ = dir.keep();
        }
        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "could not reserve a staging directory",
        ))
    }
}

enum Publication {
    Reused,
    /// With `unsynced`, the rename is not durable yet: sync the store
    /// directory before reporting the object as installed.
    Published {
        lock: Option<StoreLock>,
        unsynced: bool,
    },
}

fn report_verified<E: From<Error>>(
    object: &Object,
    lock: Option<&StoreLock>,
    check: &mut dyn FnMut(InstallEvent<'_>) -> io::Result<()>,
) -> Result<(), E> {
    check(InstallEvent::Verified(object, lock)).map_err(|source| {
        Error::Store {
            path: object.store_path.clone(),
            source,
        }
        .into()
    })
}

/// An object in private staging, waiting for its batch to be published.
type StagedObject<'a, 'l> = (&'a Object, PathBuf, nar::Links<'l>, Staged);

fn flush_staged_batch<'a, E: From<Error>>(
    batch: &mut Vec<StagedObject<'a, '_>>,
    store_dir: &File,
    ctx: &InstallContext<'_>,
    trusted: &mut VerifiedObjects,
    unsynced: &mut Vec<&'a Object>,
    verified: &mut HashSet<&'a str>,
    check: &mut dyn FnMut(InstallEvent<'_>) -> io::Result<()>,
) -> Result<(), E> {
    if batch.is_empty() {
        return Ok(());
    }
    let store_error = |source| Error::Store {
        path: ctx.store.display().to_string(),
        source,
    };
    // Taken before the flush: a second one would not report the same lost
    // write again, so a batch whose flush failed must never be published.
    let mut batch = std::mem::take(batch).into_iter();
    let objects: Vec<_> = batch.as_slice().iter().map(|entry| entry.0).collect();
    check(InstallEvent::Staged(&objects)).map_err(store_error)?;
    if let Err(source) = flush_device(store_dir, true, true) {
        // Nor can a later sync vouch for the renames waiting on one.
        unsynced.clear();
        return Err(store_error(source).into());
    }
    let mut synced_before = true;
    while !batch.as_slice().is_empty() {
        let objects: Vec<_> = batch.as_slice().iter().map(|entry| entry.0).collect();
        let lock = crate::gc::lock_registry(ctx.store).map_err(store_error)?;
        let Some(lock) = lock else {
            // Without a registry nothing serializes publications.
            let Some((object, path, links, staged)) = batch.next() else {
                break;
            };
            let local = |source| Error::Store {
                path: object.store_path.clone(),
                source,
            };
            let publication = publish_staged(
                staged,
                &path,
                &links,
                (object.nar_size, object.nar_hash.as_str()),
                &|| shared(ctx, object),
                (store_dir, true),
                || check(InstallEvent::Publishing(&[object])),
            )
            .map_err(local)?;
            // Only the first object's rename follows the batch's syncfs directly;
            // later objects in the batch share that sync and do not cover each other.
            let publication = (publication, std::mem::take(&mut synced_before));
            finish_one(object, ctx, publication, trusted, unsynced, verified, check)?;
            continue;
        };
        let (published, stopped) = publish_locked(
            &mut batch,
            &objects,
            (store_dir, &lock),
            ctx,
            unsynced,
            check,
        );
        for object in &published {
            if ctx.verbatim {
                trusted.record(object, ctx.store);
            }
            verified.insert(object.store_path.as_str());
        }
        // Never report a reused object under the publication lock: the
        // registry takes it again to record one.
        drop(lock);
        if !published.is_empty() {
            // The sync of these renames covers every earlier one, also when
            // the install stops here.
            for earlier in std::mem::take(unsynced) {
                report_verified(earlier, None, check)?;
            }
        }
        let Some((object, path, links, staged)) = stopped? else {
            continue;
        };
        drop(staged);
        let local = |source| Error::Store {
            path: object.store_path.clone(),
            source,
        };
        // Another installer won publication. Verify its tree before anything
        // that links into it is published.
        let expected = (object.nar_size, object.nar_hash.as_str());
        verify_linkable(&path, &links, expected, &|| shared(ctx, object)).map_err(local)?;
        let publication = (Publication::Reused, true);
        finish_one(object, ctx, publication, trusted, unsynced, verified, check)?;
    }
    Ok(())
}

/// Whether managed prefixes may link this object's files. Only a regular
/// store records that.
fn shared(ctx: &InstallContext<'_>, object: &Object) -> io::Result<bool> {
    Ok(!ctx.verbatim && crate::gc::linked(ctx.store, object)?)
}

/// Publish objects from a flushed `batch` under one hold of the registry's
/// publication lock, with one sync for all their renames before any is
/// reported. Stops before an object that another installer published first,
/// and returns it to be verified without the lock. An object the registry
/// refuses fails the install, but not the ones before it.
///
/// Also returns the objects that were renamed and reported, which a later
/// failure in the batch leaves in the store.
fn publish_locked<'a, 'l>(
    batch: &mut std::vec::IntoIter<StagedObject<'a, 'l>>,
    objects: &[&'a Object],
    (store_dir, lock): (&File, &StoreLock),
    ctx: &InstallContext<'_>,
    unsynced: &mut Vec<&'a Object>,
    check: &mut dyn FnMut(InstallEvent<'_>) -> io::Result<()>,
) -> (Vec<&'a Object>, Result<Option<StagedObject<'a, 'l>>, Error>) {
    let store_error = |source| Error::Store {
        path: ctx.store.display().to_string(),
        source,
    };
    // The lock keeps every other claim on these names out until it is
    // released, so one check covers the batch. Only after a failure look for
    // the first object it concerns.
    let mut admit = |objects: &[&Object]| {
        let names = objects.iter().map(|o| &o.store_path[PREFIX.len()..]);
        crate::gc::missing_names(ctx.store, names)?;
        check(InstallEvent::Publishing(objects))
    };
    let mut admitted = objects.len();
    let mut stopped = Ok(None);
    if let Err(source) = admit(objects) {
        let refused = objects.iter().enumerate().find_map(|(index, object)| {
            let refusal = admit(&[object]).err()?;
            Some((index, object.store_path.clone(), refusal))
        });
        // Trust none of them if each passes by itself.
        let (index, path, source) =
            refused.unwrap_or_else(|| (0, ctx.store.display().to_string(), source));
        admitted = index;
        stopped = Err(Error::Store { path, source });
    }
    let mut published = Vec::new();
    let names = objects[..admitted].iter();
    let names = names.map(|object| &object.store_path[PREFIX.len()..]);
    if let Err(source) = crate::gc::forget_missing(ctx.store, names) {
        return (published, Err(store_error(source)));
    }
    for (object, path, links, mut staged) in batch.by_ref().take(admitted) {
        match rename_staged(&mut staged, &path, &links) {
            Ok(true) => published.push(object),
            Ok(false) => {
                stopped = Ok(Some((object, path, links, staged)));
                break;
            }
            Err(source) => {
                stopped = Err(Error::Store {
                    path: object.store_path.clone(),
                    source,
                });
                break;
            }
        }
    }
    if published.is_empty() {
        return (published, stopped);
    }
    if let Err(source) = sync_store(store_dir) {
        // No later sync reports this failure again.
        unsynced.clear();
        return (Vec::new(), Err(store_error(source)));
    }
    let verified = published
        .iter()
        .try_for_each(|object| report_verified(object, Some(lock), check));
    // Also covers what was reported before a failure.
    let reported = check(InstallEvent::Reported).map_err(store_error);
    match verified.and(reported) {
        Ok(()) => (published, stopped),
        // An object that is not reported is not verified either. This matters
        // more than why the batch stopped.
        Err(error) => (Vec::new(), Err(error)),
    }
}

/// Sync the store directory and report the objects that waited for that.
///
/// Each object's contents were synced before its rename, so syncing the
/// directory, which holds every rename, covers them all. With nothing left
/// to write back it costs next to nothing.
fn settle_unsynced<E: From<Error>>(
    unsynced: &mut Vec<&Object>,
    store_dir: &File,
    ctx: &InstallContext<'_>,
    check: &mut dyn FnMut(InstallEvent<'_>) -> io::Result<()>,
) -> Result<(), E> {
    let waiting = std::mem::take(unsynced);
    if waiting.is_empty() {
        return Ok(());
    }
    sync_store(store_dir).map_err(|source| Error::Store {
        path: ctx.store.display().to_string(),
        source,
    })?;
    waiting
        .into_iter()
        .try_for_each(|object| report_verified(object, None, check))
}

struct PlannedObject<'a> {
    record: &'a CachedObject,
    name: &'a str,
    path: PathBuf,
    links: nar::Links<'a>,
    needs_fetch: bool,
}

struct CommitState<'a, 'b, 'c> {
    store_dir: &'b File,
    ctx: &'b InstallContext<'a>,
    trusted: &'b mut VerifiedObjects,
    unsynced: &'b mut Vec<&'a Object>,
    verified: &'b mut HashSet<&'a str>,
    staged_batch: &'b mut Vec<StagedObject<'a, 'a>>,
    share: &'b StagingShare<'b>,
    check: &'c mut dyn FnMut(InstallEvent<'_>) -> io::Result<()>,
}

impl<'a> CommitState<'a, '_, '_> {
    fn flush_batch<E: From<Error>>(&mut self) -> Result<(), E> {
        flush_staged_batch(
            self.staged_batch,
            self.store_dir,
            self.ctx,
            self.trusted,
            self.unsynced,
            self.verified,
            self.check,
        )
    }

    /// Publish the batch if `item` is installed already and links into an
    /// object still in it: a reused object is verified against its published
    /// dependencies, and never reported before them.
    fn settle_dependencies<E: From<Error>>(&mut self, item: &PlannedObject<'a>) -> Result<(), E> {
        let staged = self.staged_batch.iter().any(|(object, ..)| {
            let name = &object.store_path[PREFIX.len()..];
            item.links.dependencies.contains(name)
        });
        if staged && item.path.symlink_metadata().is_ok() {
            self.flush_batch()?;
        }
        Ok(())
    }

    fn finish_reused<E: From<Error>>(
        &mut self,
        object: &'a Object,
        publication: Publication,
    ) -> Result<(), E> {
        finish_one(
            object,
            self.ctx,
            (publication, true),
            self.trusted,
            self.unsynced,
            self.verified,
            self.check,
        )
    }

    fn commit_staged<E: From<Error>>(
        &mut self,
        item: &PlannedObject<'a>,
        staged: Staged,
    ) -> Result<(), E> {
        let object = &item.record.object;
        if self.ctx.batched {
            self.staged_batch
                .push((object, item.path.clone(), item.links.clone(), staged));
            if self.staged_batch.len() >= self.share.batch() {
                self.flush_batch()?;
            }
            return Ok(());
        }
        let local = |source| Error::Store {
            path: object.store_path.clone(),
            source,
        };
        flush_device(self.store_dir, false, staged.links).map_err(local)?;
        let publication = publish_staged(
            staged,
            &item.path,
            &item.links,
            (object.nar_size, object.nar_hash.as_str()),
            &|| shared(self.ctx, object),
            (self.store_dir, true),
            || (self.check)(InstallEvent::Publishing(&[object])),
        )
        .map_err(local)?;
        finish_one(
            object,
            self.ctx,
            (publication, true),
            self.trusted,
            self.unsynced,
            self.verified,
            self.check,
        )
    }
}

struct StageWindow {
    // First position not yet assigned, and positions assigned beyond it.
    next: usize,
    early: BTreeMap<usize, u64>,
    commit: usize,
    first_err: usize,
    stop: bool,
    results: VecDeque<(usize, io::Result<Staged>)>,
}

impl StageWindow {
    fn new(workers: usize) -> Self {
        Self {
            next: 0,
            early: BTreeMap::new(),
            commit: 0,
            first_err: usize::MAX,
            stop: false,
            results: VecDeque::with_capacity(workers),
        }
    }

    fn outstanding(&self) -> usize {
        self.next - self.commit + self.early.len()
    }

    /// Start a few expensive archives while earlier objects are still staging.
    /// Completed stages occupy a slot until the publisher reaches them. Keep
    /// the front moving even if every early stage finishes immediately.
    fn claim(&mut self, workers: usize, end: usize, size: impl Fn(usize) -> u64) -> usize {
        // Bound the scan under the mutex. At default concurrency this sees
        // eight windows ahead. Only large transfers justify jumping the queue.
        const LOOKAHEAD: usize = 128;
        const LARGE: u64 = 32 << 20;
        if self.next != self.commit
            && self.first_err == usize::MAX
            && self.early.len() < (workers / 4).min(4)
        {
            // The early stages together may claim at most one maximum-size
            // archive's worth of uncompressed data. They also count against
            // the normal window and the shared transfer budget.
            let room = MAX_NAR_SIZE - self.early.values().sum::<u64>();
            let mut best = self.next;
            let mut largest = size(best);
            for pos in self.next + 1..end.min(self.next + LOOKAHEAD) {
                let bytes = size(pos);
                if bytes >= LARGE
                    && bytes > largest
                    && bytes <= room
                    && !self.early.contains_key(&pos)
                {
                    best = pos;
                    largest = bytes;
                }
            }
            if best != self.next {
                self.early.insert(best, largest);
                return best;
            }
        }

        let pos = self.next;
        self.next += 1;
        while self.early.remove(&self.next).is_some() {
            self.next += 1;
        }
        pos
    }
}

struct StopStageOnPanic<'a> {
    window: &'a Mutex<StageWindow>,
    cvar: &'a Condvar,
    armed: bool,
}

impl Drop for StopStageOnPanic<'_> {
    fn drop(&mut self) {
        if self.armed {
            let mut guard = self.window.lock().unwrap_or_else(|e| e.into_inner());
            guard.stop = true;
            self.cvar.notify_all();
        }
    }
}

fn commit_item_sequential<'a, R: Read, E: From<Error>>(
    item: &PlannedObject<'a>,
    caches: &[SharedCacheSource<'_, R>],
    transfer_budget: &TransferBudget,
    task: &Task,
    commit: &mut CommitState<'a, '_, '_>,
) -> Result<(), E> {
    let object = &item.record.object;
    task.message(object.store_path.clone());
    let local = |source| Error::Store {
        path: object.store_path.clone(),
        source,
    };
    commit.settle_dependencies(item)?;
    let linked = || shared(commit.ctx, object);
    match check_existing(object, &item.path, &item.links, &linked).map_err(local)? {
        Some(publication) => {
            commit.finish_reused(object, publication)?;
        }
        None => {
            let staged = stage_one(
                object,
                item.name,
                &item.links,
                &mut |key| (caches[item.record.cache_index].fetch)(key),
                transfer_budget,
                commit.ctx.batched,
            )
            .map_err(local)?;
            commit.commit_staged(item, staged)?;
        }
    }
    task.advance(1);
    Ok(())
}

/// Concurrent installs running in this process.
static STAGING: AtomicUsize = AtomicUsize::new(0);

/// One concurrent install's part of the stages this process may keep, each
/// with a lock descriptor. It shrinks while other installs run.
struct StagingShare<'a> {
    installs: &'a AtomicUsize,
    /// The process's soft limit of open files.
    descriptors: Option<u64>,
}

impl<'a> StagingShare<'a> {
    fn new(installs: &'a AtomicUsize) -> Self {
        installs.fetch_add(1, Ordering::Relaxed);
        Self {
            installs,
            descriptors: rustix::process::getrlimit(rustix::process::Resource::Nofile).current,
        }
    }

    /// How many staged objects to publish with one flush.
    ///
    /// A batched commit stops for that flush, which is bound by the disk, so
    /// the workers stage as many again meanwhile. At most two batches, and an
    /// object per worker, then hold a stage.
    fn batch(&self) -> usize {
        #[cfg(test)]
        if let Some(batch) = tests::BATCH_SIZE.with(|size| size.get()) {
            return batch;
        }
        stage_batch(self.installs.load(Ordering::Relaxed), self.descriptors)
    }
}

impl Drop for StagingShare<'_> {
    fn drop(&mut self) {
        self.installs.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The batch size at which `installs` together keep the stages of their two
/// batches within a quarter of the open files the process may have.
fn stage_batch(installs: usize, descriptors: Option<u64>) -> usize {
    let room = descriptors.map_or(u64::MAX, |limit| limit / 4);
    let share = room / (2 * installs.max(1) as u64);
    share.clamp(1, STAGE_BATCH as u64) as usize
}

/// Install `plan` in order, downloading and staging the objects at
/// `fetch_indices` on up to `max_in_flight` workers.
///
/// Every object before the one that fails is still published, as a
/// sequential install does, so a retry need not download it again.
fn install_plan_concurrent<'a, R: Read, E: From<Error>>(
    plan: &[PlannedObject<'a>],
    fetch_indices: &[usize],
    caches: &[SharedCacheSource<'_, R>],
    max_in_flight: usize,
    transfer_budget: &TransferBudget,
    task: &Task,
    commit: &mut CommitState<'a, '_, '_>,
) -> Result<(), E> {
    let result = run_plan_concurrent(
        plan,
        fetch_indices,
        caches,
        max_in_flight,
        transfer_budget,
        task,
        commit,
    );
    if result.is_err() {
        // What is left holds only verified objects that precede the failed
        // one. Its failure is the one to report.
        let _ = commit.flush_batch::<E>();
        let _ = settle_unsynced::<E>(
            commit.unsynced,
            commit.store_dir,
            commit.ctx,
            &mut *commit.check,
        );
    }
    result
}

fn run_plan_concurrent<'a, R: Read, E: From<Error>>(
    plan: &[PlannedObject<'a>],
    fetch_indices: &[usize],
    caches: &[SharedCacheSource<'_, R>],
    max_in_flight: usize,
    transfer_budget: &TransferBudget,
    task: &Task,
    commit: &mut CommitState<'a, '_, '_>,
) -> Result<(), E> {
    let max_in_flight = max_in_flight.clamp(1, crate::MAX_CONCURRENCY);
    let workers = fetch_indices.len().min(max_in_flight);
    if workers <= 1 {
        for item in plan {
            commit_item_sequential(item, caches, transfer_budget, task, commit)?;
        }
        return Ok(());
    }

    let fetch_len = fetch_indices.len();
    let batched = commit.ctx.batched;
    let share = commit.share;
    // How many objects staging may run ahead of the commits.
    let ahead = || workers + if batched { share.batch() } else { 0 };
    let window = Mutex::new(StageWindow::new(workers));
    let cvar = Condvar::new();
    let progress = jdix_core::progress::context();

    let early_result: Option<Result<(), E>> = std::thread::scope(|scope| {
        let mut helpers = Vec::with_capacity(workers);
        for _ in 0..workers {
            let window = &window;
            let cvar = &cvar;
            let progress = progress.as_ref();
            let ahead = &ahead;
            let work = move || {
                jdix_core::progress::enter(progress, || {
                    let mut stop_guard = StopStageOnPanic {
                        window,
                        cvar,
                        armed: true,
                    };
                    loop {
                        let fetch_pos = {
                            let mut guard = window.lock().unwrap_or_else(|e| e.into_inner());
                            loop {
                                if guard.stop
                                    || guard.next >= fetch_len
                                    || guard.next >= guard.first_err
                                {
                                    stop_guard.armed = false;
                                    return;
                                }
                                if guard.outstanding() < ahead() {
                                    break guard.claim(workers, fetch_len, |pos| {
                                        plan[fetch_indices[pos]].record.object.nar_size
                                    });
                                }
                                guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                            }
                        };
                        let item = &plan[fetch_indices[fetch_pos]];
                        let outcome = stage_one(
                            &item.record.object,
                            item.name,
                            &item.links,
                            &mut |key| (caches[item.record.cache_index].fetch)(key),
                            transfer_budget,
                            batched,
                        );
                        let mut guard = window.lock().unwrap_or_else(|e| e.into_inner());
                        if outcome.is_err() {
                            guard.first_err = guard.first_err.min(fetch_pos);
                        }
                        if guard.stop {
                            stop_guard.armed = false;
                            return;
                        }
                        guard.results.push_back((fetch_pos, outcome));
                        cvar.notify_all();
                    }
                });
            };
            if let Ok(handle) = std::thread::Builder::new().spawn_scoped(scope, work) {
                helpers.push(handle);
            }
        }

        let mut early: Option<Result<(), E>> = None;
        if helpers.is_empty() {
            for item in plan {
                if let Err(err) =
                    commit_item_sequential(item, caches, transfer_budget, task, commit)
                {
                    early = Some(Err(err));
                    break;
                }
            }
        } else {
            let mut pending_staged: BTreeMap<usize, io::Result<Staged>> = BTreeMap::new();
            let mut commit_fetch = 0usize;
            for item in plan {
                if !item.needs_fetch {
                    if let Err(err) =
                        commit_item_sequential(item, caches, transfer_budget, task, commit)
                    {
                        early = Some(Err(err));
                        break;
                    }
                    continue;
                }
                let object = &item.record.object;
                task.message(object.store_path.clone());
                let local = |source| Error::Store {
                    path: object.store_path.clone(),
                    source,
                };
                let outcome = loop {
                    if let Some(outcome) = pending_staged.remove(&commit_fetch) {
                        break Some(outcome);
                    }
                    let next = {
                        let mut guard = window.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if guard.stop {
                                break None;
                            }
                            if let Some(res) = guard.results.pop_front() {
                                break Some(res);
                            }
                            guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                        }
                    };
                    let Some((pos, outcome)) = next else {
                        break None;
                    };
                    if pos >= commit_fetch {
                        pending_staged.insert(pos, outcome);
                    }
                };
                let Some(outcome) = outcome else {
                    break;
                };
                commit_fetch += 1;
                {
                    let mut guard = window.lock().unwrap_or_else(|e| e.into_inner());
                    guard.commit = commit_fetch;
                    cvar.notify_all();
                }
                let staged = match outcome {
                    Ok(staged) => staged,
                    Err(err) => {
                        early = Some(Err(local(err).into()));
                        break;
                    }
                };
                if let Err(err) = commit.commit_staged(item, staged) {
                    early = Some(Err(err));
                    break;
                }
                task.advance(1);
            }
            {
                let mut guard = window.lock().unwrap_or_else(|e| e.into_inner());
                guard.stop = true;
                guard.results.clear();
                cvar.notify_all();
            }
            drop(pending_staged);
        }

        for helper in helpers {
            helper
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        }
        early
    });

    early_result.unwrap_or(Ok(()))
}

struct InstallContext<'a> {
    store: &'a Path,
    verbatim: bool,
    batched: bool,
    system: bool,
    missing: &'a HashSet<&'a str>,
}

fn finish_one<'a, E: From<Error>>(
    object: &'a Object,
    ctx: &InstallContext<'_>,
    (publication, synced_before): (Publication, bool),
    trusted: &mut VerifiedObjects,
    unsynced: &mut Vec<&'a Object>,
    verified: &mut HashSet<&'a str>,
    check: &mut dyn FnMut(InstallEvent<'_>) -> io::Result<()>,
) -> Result<(), E> {
    let name = &object.store_path[PREFIX.len()..];
    let local = |source| Error::Store {
        path: object.store_path.clone(),
        source,
    };
    // Read while this install holds the store, which removing an
    // object or resetting fingerprints must hold alone, so the
    // identity is that of the object just verified.
    if ctx.verbatim {
        trusted.record(object, ctx.store);
    }
    let (lock, wait, covered) = match publication {
        Publication::Reused => {
            if ctx.missing.contains(name) {
                // A concurrent writer won since preflight. Matching bytes
                // alone cannot distinguish a case-folded path alias.
                crate::gc::check_reuse(ctx.store, name).map_err(local)?;
            }
            // The system store syncs every reuse: its earlier writer
            // may have stopped before syncing its rename.
            (
                None,
                ctx.batched || ctx.system || !unsynced.is_empty(),
                Vec::new(),
            )
        }
        // Publishing synced the filesystem before its rename, or the
        // store directory after it. Either covers every earlier rename
        // into the store. When several staged objects share one sync,
        // only the first covers earlier renames; later ones wait too.
        Publication::Published {
            lock,
            unsynced: own,
        } => {
            let covered = if synced_before || !own {
                std::mem::take(unsynced)
            } else {
                Vec::new()
            };
            (lock, own, covered)
        }
    };
    // A deferred report never runs under a publication lock: the
    // registry takes that lock again to record a reused object. So
    // an object reported with its lock goes first.
    if lock.is_none() {
        for earlier in covered {
            report_verified(earlier, None, check)?;
        }
        if wait {
            unsynced.push(object);
        } else {
            report_verified(object, None, check)?;
        }
    } else {
        report_verified(object, lock.as_ref(), check)?;
        drop(lock);
        for earlier in covered {
            report_verified(earlier, None, check)?;
        }
    }
    // A dependent's own sync precedes its rename, so it can never
    // be durable without this object.
    verified.insert(object.store_path.as_str());
    Ok(())
}

/// Sealed staging directories in postorder. Restored to writable on drop
/// unless cleared after publication moved them to their final path.
struct SealedDirs(Vec<PathBuf>);

impl Drop for SealedDirs {
    fn drop(&mut self) {
        if !self.0.is_empty() {
            let _ = restore_writable(&self.0);
        }
    }
}

/// A sealed tree in private staging that [verify_staged] has checked against
/// its signed NAR. Only its flush and rename are left.
struct Staged {
    // Restore sealed directories to writable before `stage` removes the tree.
    directories: SealedDirs,
    stage: Stage,
    tree: PathBuf,
    /// A verbatim object's fingerprint, taken before its full hash, so that
    /// its first reuse need not hash it again.
    fingerprint: Option<fingerprint::Staged>,
    /// Links into dependencies and the object itself that [rename_staged] has
    /// yet to check.
    deferred: BTreeSet<String>,
    /// Whether it has symbolic links, whose times no sync of its files and
    /// directories makes durable.
    links: bool,
}

fn restore_writable(directories: &[PathBuf]) -> io::Result<()> {
    for dir in directories {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn open_verified<R: Read>(
    object: &Object,
    store: &Path,
    fetch: &mut impl FnMut(&str) -> io::Result<R>,
    budget: &TransferBudget,
) -> io::Result<BufReader<File>> {
    // FileHash and FileSize are outside the signature, and a cache may
    // recompress an archive without updating them: cache.nixos.org serves
    // glibc-2.42-67's .nar.zst with a different size and hash than its
    // narinfo states. As in Nix, only the signed NarHash and NarSize
    // authenticate the decoded archive. The transfer is still spooled,
    // within the per-object bound, before anything decodes it, and its
    // actual bytes count against the closure's transfer budget.
    let (size, hash) = (object.nar_size, &object.nar_hash);
    if size > MAX_NAR_SIZE {
        return Err(invalid("size exceeded"));
    }
    let limit = transfer_limit(size);
    let transfer = Metered {
        inner: fetch(&object.url)?,
        budget,
    };
    let archive = match object.compression {
        Compression::None => verified_file(store, transfer, size, hash)?,
        compression => {
            let transfer = spooled_file(store, transfer, limit)?;
            let decoder = crate::decoded::decoded(compression, transfer)?;
            verified_file(store, decoder, size, hash)?
        }
    };
    Ok(BufReader::with_capacity(COPY_BUF_LEN, archive))
}

fn check_existing(
    object: &Object,
    path: &Path,
    links: &nar::Links,
    linked: &Linked,
) -> io::Result<Option<Publication>> {
    check_there(object, path, links, linked)
        .inspect_err(|err| checks::judge(&object.store_path, err))
}

fn check_there(
    object: &Object,
    path: &Path,
    links: &nar::Links,
    linked: &Linked,
) -> io::Result<Option<Publication>> {
    let basename = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid("invalid store name"))?;
    // A build writing this name in place owns whatever is there. The
    // caller's store lock keeps claims from changing until this returns.
    claim::refuse_claimed(links.store, basename)?;
    // Refuse a link record for other contents even if there is no tree yet.
    linked()?;
    let expected = (object.nar_size, object.nar_hash.as_str());
    let there = verify_there(path, links, expected, linked)?;
    Ok(there.then_some(Publication::Reused))
}

/// Verify what is at `path`, or return false if nothing is. Links that lost
/// their time get it back first, see [restore_link_times].
fn verify_there(
    path: &Path,
    links: &nar::Links,
    expected: (u64, &str),
    linked: &Linked,
) -> io::Result<bool> {
    let verify = || match links.verbatim {
        // Prefixes never link a verbatim object, so its fingerprint covers
        // every link to its files. One that matched before the walk is
        // reused at once.
        true if links.fingerprinted => Ok(()),
        true => fingerprint::verify(links.store, path, expected, || {
            verify_linkable(path, links, expected, linked)
        }),
        false => verify_linkable(path, links, expected, linked),
    };
    match path.symlink_metadata() {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    }
    match verify() {
        Err(e) if e.kind() == io::ErrorKind::InvalidData => {
            restore_link_times(path, links, expected, linked).map_err(|failed| {
                // Something else is wrong too, and the first error says more.
                // But one of the system says why the times stay as they are.
                match failed.kind() {
                    io::ErrorKind::InvalidData => e,
                    _ => failed,
                }
            })?;
            verify()?;
        }
        result => result?,
    }
    Ok(true)
}

/// Set the times of an object's symbolic links again if they are all that is
/// wrong with it. A power cut could leave them so on ZFS, see [flush_device],
/// and no install accepts the object then.
///
/// Everything else is checked first as always: the owner, modes, other times
/// and the signed hash, which covers where each link leads. Anything else that
/// is wrong is an error, and nothing is changed.
///
/// Another install can have set them since the caller looked. That one may not
/// have synced them yet, so this syncs even if it finds nothing to set. An
/// install that finds the right times at once doesn't get here. If the power is
/// cut before the other one's sync, the next install sets them again.
fn restore_link_times(
    path: &Path,
    links: &nar::Links,
    (nar_size, nar_hash): (u64, &str),
    linked: &Linked,
) -> io::Result<()> {
    let mut stale = Vec::new();
    let found = Some(&mut stale);
    verify_existing(path, links, nar_size, nar_hash, linked()?, found)?;
    let store_dir = File::open(links.store)?;
    for link in &stale {
        nar::normalize_mtime(link)?;
    }
    flush_device(&store_dir, false, true)
}

/// Fetch and stage an object whose dependencies may not be published yet.
/// Its links into them are checked when it is.
fn stage_one<R: Read>(
    object: &Object,
    basename: &str,
    links: &nar::Links,
    fetch: &mut impl FnMut(&str) -> io::Result<R>,
    budget: &TransferBudget,
    batched: bool,
) -> io::Result<Staged> {
    // Nothing was received then, which says nothing about it.
    let mut unsent = false;
    let mut fetch = |key: &str| fetch(key).inspect_err(|_| unsent = true);
    let open = || open_verified(object, links.store, &mut fetch, budget);
    let expected = (object.nar_size, object.nar_hash.as_str());
    let staged = stage_archive(links, basename, expected, batched, open);
    // Here, as other objects are staged at the same time and one that can't be had can
    // come first.
    staged.inspect_err(|err| {
        if !unsent {
            checks::judge(&object.store_path, err);
        }
    })
}

/// Extract, seal and verify an object for the store name `basename`.
/// Concurrent installs run this on their workers, so everything whose cost
/// grows with the object belongs here rather than in [publish_staged], which
/// runs for one object at a time.
fn stage_archive<R: Read>(
    links: &nar::Links,
    basename: &str,
    expected: (u64, &str),
    batched: bool,
    open: impl FnOnce() -> io::Result<R>,
) -> io::Result<Staged> {
    let deferred = Mutex::new(BTreeSet::new());
    let links = &nar::Links {
        // Nothing checks or follows a verbatim link.
        deferred: (!links.verbatim).then_some(&deferred),
        ..links.clone()
    };
    let mut directories = Vec::new();
    let mut syncs = syncs::Syncs::new(batched);
    let extracted = nar::extract(open()?, links, basename.len(), &mut directories, &mut syncs);
    let (stage, tree) = match extracted {
        Ok(extracted) => extracted,
        Err(error) => return syncs.finish(Err(error)),
    };
    let mut staged = Staged {
        directories: SealedDirs(directories),
        stage,
        tree,
        fingerprint: None,
        deferred: BTreeSet::new(),
        links: syncs.has_links(),
    };
    // Extraction records directories in postorder. Seal them after the
    // files and children, before publishing the root.
    let sealed = staged.directories.0.iter().try_for_each(|dir| {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o555))?;
        nar::normalize_mtime(dir)?;
        syncs.directory(dir)
    });
    // Reading the tree back needs no sync, so it can go on beside them.
    let verified = sealed.and_then(|()| verify_staged(&mut staged, basename, links, expected));
    syncs.finish(verified)?;
    staged.deferred = deferred.into_inner().unwrap_or_else(|e| e.into_inner());
    Ok(staged)
}

/// Check what the filesystem retained, including filename bytes on
/// filesystems that normalize Unicode, before anything can publish it.
///
/// This reads the tree back before the flush that precedes the rename. The
/// flush reports a lost write itself, and reading after it would be served
/// from the same page cache. The tree stays in its private stage until then.
fn verify_staged(
    staged: &mut Staged,
    basename: &str,
    links: &nar::Links,
    (nar_size, nar_hash): (u64, &str),
) -> io::Result<()> {
    if links.verbatim {
        staged.fingerprint = fingerprint::stage(
            links.store,
            &staged.tree,
            OsStr::new(basename),
            (nar_size, nar_hash),
        );
    }
    // Nothing links a tree that has not been published yet.
    verify_existing(&staged.tree, links, nar_size, nar_hash, false, None)?;
    match links.tree_check {
        Some(check) => check(&format!("{PREFIX}{basename}"), &staged.tree),
        None => Ok(()),
    }
}

/// Rename a verified tree to its final path, or return false if another
/// installer published one there first. The caller has flushed the tree and
/// holds any publication lock.
fn rename_staged(staged: &mut Staged, path: &Path, links: &nar::Links) -> io::Result<bool> {
    let checked = links.check_deferred(&staged.deferred, &staged.tree);
    let renamed = checked.and_then(|()| {
        // The stage's lock is on the tree itself if that is a directory.
        let lock = &staged.stage.lock;
        let renamed = jdix_core::sealed::rename_path_noreplace_locked(lock, &staged.tree, path);
        #[cfg(test)]
        let renamed = renamed.and_then(|()| match tests::FAIL_RESEAL.get() {
            true => fs::set_permissions(path, fs::Permissions::from_mode(0o755))
                .and(Err(io::Error::other("could not seal it again"))),
            false => Ok(()),
        });
        match renamed {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(e),
        }
    });
    if !matches!(renamed, Ok(true)) {
        let restored = restore_writable(&staged.directories.0);
        // The rename's own error comes first. It can follow the move, if the
        // tree could not be sealed again, and then nothing is left to restore.
        let published = renamed?;
        restored?;
        staged.directories.0.clear();
        return Ok(published);
    }
    staged.directories.0.clear();
    if staged.tree == staged.stage.dir.path() {
        staged.stage.dir.disable_cleanup(true);
    }
    if let Some(fp) = staged.fingerprint.take() {
        fingerprint::record_published(fp, path);
    }
    #[cfg(test)]
    if let Some(name) = path.file_name() {
        let entry = format!("rename {}", name.display());
        tests::SYNC_LOG.with(|log| log.borrow_mut().push(entry));
    }
    Ok(true)
}

/// Publish a verified tree at its final path. The caller has flushed it.
fn publish_staged(
    mut staged: Staged,
    path: &Path,
    links: &nar::Links,
    expected: (u64, &str),
    linked: &Linked,
    (store_dir, defer): (&File, bool),
    admit: impl FnOnce() -> io::Result<()>,
) -> io::Result<Publication> {
    let basename = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid("invalid store name"))?;
    // A link record for other contents may have appeared since the download.
    linked()?;
    let publication = crate::gc::lock_publication(links.store, basename)?;
    admit()?;
    if publication.is_some() {
        crate::gc::forget_missing(links.store, [basename])?;
    }
    if !rename_staged(&mut staged, path, links)? {
        drop(publication);
        drop(staged);
        // A concurrent installer won publication. Verify its tree too.
        return verify_linkable(path, links, expected, linked).map(|()| Publication::Reused);
    }
    // A batched rename can be left to the caller's next sync. A registry
    // lock is held through the caller's report, so it cannot wait for the
    // next object's publication: sync the rename now.
    let batched = batched_sync(store_dir)?;
    let unsynced = defer && batched && publication.is_none();
    if !unsynced {
        sync_store(store_dir)?;
    }
    Ok(Publication::Published {
        lock: publication,
        unsynced,
    })
}

fn install_one<R: Read>(
    object: &Object,
    path: &Path,
    links: &nar::Links,
    fetch: &mut impl FnMut(&str) -> io::Result<R>,
    budget: &TransferBudget,
    store_dir: Option<&File>,
    admit: impl FnOnce() -> io::Result<()>,
) -> io::Result<Publication> {
    // Nothing was received, or the caller doesn't want it. Neither says that something
    // is wrong with the object.
    let other = std::cell::Cell::new(false);
    let mut fetch = |key: &str| fetch(key).inspect_err(|_| other.set(true));
    let open = || open_verified(object, links.store, &mut fetch, budget);
    let admit = || admit().inspect_err(|_| other.set(true));
    // Only a regular store records objects that managed prefixes link.
    let linked = || Ok(!links.verbatim && crate::gc::linked(links.store, object)?);
    let expected = (object.nar_size, object.nar_hash.as_str());
    install_archive(path, links, expected, &linked, store_dir, admit, open).inspect_err(|err| {
        if !other.get() {
            checks::judge(&object.store_path, err);
        }
    })
}

/// Verify the object at `path`, or extract, verify and publish it.
/// `expected` is the signed NAR size and hash. Pass `store_dir` to leave a
/// batched rename to the caller's next sync through that descriptor, which
/// must have been opened before any rename it is to cover.
fn install_archive<R: Read>(
    path: &Path,
    links: &nar::Links,
    (nar_size, nar_hash): (u64, &str),
    linked: &Linked,
    store_dir: Option<&File>,
    admit: impl FnOnce() -> io::Result<()>,
    open: impl FnOnce() -> io::Result<R>,
) -> io::Result<Publication> {
    let basename = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid("invalid store name"))?;
    // A build writing this name in place owns whatever is there. The
    // caller's store lock keeps claims from changing until this returns.
    claim::refuse_claimed(links.store, basename)?;
    // Refuse a link record for other contents even if there is no tree yet.
    linked()?;
    if verify_there(path, links, (nar_size, nar_hash), linked)? {
        return Ok(Publication::Reused);
    }
    // Open before extraction: on Linux, syncing through this descriptor
    // reports any writeback error on the filesystem since this point. The
    // caller's descriptor also predates every rename it leaves unsynced.
    let opened;
    let (store_dir, defer) = match store_dir {
        Some(dir) => (dir, true),
        None => {
            opened = File::open(links.store)?;
            (&opened, false)
        }
    };
    let batched = batched_sync(store_dir)?;
    let staged = stage_archive(links, basename, (nar_size, nar_hash), batched, open)?;
    // Make the whole object durable before the rename can publish it.
    flush_device(store_dir, batched, staged.links)?;
    publish_staged(
        staged,
        path,
        links,
        (nar_size, nar_hash),
        linked,
        (store_dir, defer),
        admit,
    )
}

/// Persist the entries of the store directory, renames included.
fn sync_store(dir: &File) -> io::Result<()> {
    fsync(dir)?;
    #[cfg(test)]
    tests::SYNC_LOG.with(|log| log.borrow_mut().push("sync".to_owned()));
    Ok(())
}

/// With `batched`, one syncfs persists every file and directory of the
/// staged object, where a sync per node cost a journal commit each and
/// dominated cold installs. It also writes back other dirty data on the
/// filesystem. It reports any writeback error on the filesystem since `dir`
/// was opened, which was before extraction, so a lost write still fails
/// the installation. An unrelated writer's error fails it too.
///
/// Without it each file and directory is synced already. If the object has
/// symbolic `links`, their times are still missing. On ZFS a power cut
/// right after the installation reset them to the time of the extraction.
#[cfg(target_os = "linux")]
fn flush_device(dir: &File, batched: bool, links: bool) -> io::Result<()> {
    if !batched && !links {
        return Ok(());
    }
    #[cfg(test)]
    tests::DEVICE_FLUSHES.with(|n| n.set(n.get() + 1));
    rustix::io::retry_on_intr(|| rustix::fs::syncfs(dir))?;
    #[cfg(test)]
    tests::SYNC_LOG.with(|log| log.borrow_mut().push("sync".to_owned()));
    Ok(())
}

/// Whether [flush_device] syncs the object staged in `dir` at once, instead
/// of extraction syncing each node. Before Linux 5.8 syncfs does not report
/// writeback errors. A stacked filesystem such as OverlayFS can lose one
/// from the filesystem beneath it. So only a kernel from 5.8 on and a
/// filesystem that records errors on its own superblock qualify.
#[cfg(target_os = "linux")]
pub(crate) fn batched_sync(dir: &File) -> io::Result<bool> {
    #[cfg(test)]
    if let Some(batched) = tests::BATCHED.get() {
        return Ok(batched);
    }
    static KERNEL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let kernel = *KERNEL
        .get_or_init(|| reports_writeback_errors(rustix::system::uname().release().to_bytes()));
    Ok(kernel && records_own_errors(rustix::fs::fstatfs(dir)?.f_type as u32))
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn batched_sync(_: &File) -> io::Result<bool> {
    Ok(false)
}

/// Whether a kernel release such as `5.15.0-91-generic` is 5.8 or later.
/// A release that does not parse counts as older.
#[cfg(target_os = "linux")]
fn reports_writeback_errors(release: &[u8]) -> bool {
    let mut parts = release.split(|&byte| byte == b'.').map(|part| {
        let digits = part.iter().take_while(|byte| byte.is_ascii_digit()).count();
        std::str::from_utf8(&part[..digits])
            .ok()?
            .parse::<u32>()
            .ok()
    });
    match (parts.next().flatten(), parts.next().flatten()) {
        (Some(major), Some(minor)) => (major, minor) >= (5, 8),
        _ => false,
    }
}

/// Local filesystems whose writeback errors are recorded on their own
/// superblock, by statfs magic: ext2, ext3 and ext4 share one; then XFS,
/// Btrfs and tmpfs.
#[cfg(target_os = "linux")]
fn records_own_errors(magic: u32) -> bool {
    matches!(magic, 0xEF53 | 0x5846_5342 | 0x9123_683E | 0x0102_1994)
}

/// On macOS, fsync leaves data in the device's volatile write cache, and
/// F_FULLFSYNC on any descriptor flushes all of it. Extraction syncs each
/// file and directory, so one request covers the whole staged object.
#[cfg(target_os = "macos")]
fn flush_device(dir: &File, _: bool, _: bool) -> io::Result<()> {
    #[cfg(test)]
    tests::DEVICE_FLUSHES.with(|n| n.set(n.get() + 1));
    Ok(rustix::io::retry_on_intr(|| {
        rustix::fs::fcntl_fullfsync(dir)
    })?)
}

/// Elsewhere the per-node syncs already reach stable storage.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn flush_device(_: &File, _: bool, _: bool) -> io::Result<()> {
    Ok(())
}

// The same as [verify_inventory_object], but an object that is unchanged since
// its hash last matched isn't hashed again.
pub(crate) fn verify_unchanged_object(store: &Path, object: &Object) -> io::Result<()> {
    let path = store.join(&object.store_path[PREFIX.len()..]);
    let nar = (object.nar_size, object.nar_hash.as_str());
    fingerprint::verify(store, &path, nar, || verify_inventory_object(store, object))
}

// The registry validates all paths and matches the exact installed name
// before calling this. Reconstruct the normal installation layout.
pub(crate) fn verify_inventory_object(store: &Path, object: &Object) -> io::Result<()> {
    verify_inventory_tree(store, object, crate::gc::linked(store, object)?)
}

// Hash one installed tree, given whether a prefix may link its files. Errors
// of kind InvalidData mean the tree itself no longer matches. The caller holds
// the store or its registry exclusively, and whoever links holds a lease, so no
// link record appears meanwhile.
pub(crate) fn verify_inventory_tree(store: &Path, object: &Object, shared: bool) -> io::Result<()> {
    let known = Mutex::new(HashMap::<String, HashSet<String>>::new());
    let references = |name: &str, path: &str| {
        let mut known = known.lock().unwrap_or_else(|e| e.into_inner());
        if !known.contains_key(name) {
            // Whatever is wrong with the record, `object` isn't damaged.
            let references = crate::gc::references(store, name)
                .map_err(|e| io::Error::other(format!("{}: {e}", unrecorded(name))))?
                .ok_or_else(|| unrecorded(name))?;
            known.insert(name.to_owned(), HashSet::from_iter(references));
        }
        Ok(known[name].contains(path))
    };
    verify_tree(store, object, &|| Ok(shared), &references)
}

fn verify_tree(
    store: &Path,
    object: &Object,
    linked: &Linked,
    references: &nar::References,
) -> io::Result<()> {
    let links = nar::Links {
        store,
        max_nodes: crate::nar::MAX_NODES,
        dependencies: object
            .references
            .iter()
            .map(|p| &p[PREFIX.len()..])
            .collect(),
        own: Some(&object.store_path[PREFIX.len()..]),
        references,
        // The system store keeps every link as signed.
        verbatim: crate::system::is_system_store(store),
        check_root_reference: true,
        fingerprinted: false,
        deferred: None,
        tree_check: None,
    };
    let path = store.join(&object.store_path[PREFIX.len()..]);
    verify_linkable(&path, &links, (object.nar_size, &object.nar_hash), linked)
}

/// Whether managed prefixes may hard-link the files of an object now, by its
/// link record.
type Linked<'a> = dyn Fn() -> io::Result<bool> + 'a;

fn never_linked() -> io::Result<bool> {
    Ok(false)
}

/// [verify_existing] for a published object, whose files prefixes may link.
///
/// The link record is written before the first link, but by another installer
/// that can be at work now: the store's lock is shared between them. So a
/// check that started without the record can come upon a link. If there is a
/// record by then, the whole tree is checked again, once.
fn verify_linkable(
    path: &Path,
    links: &nar::Links,
    (nar_size, nar_hash): (u64, &str),
    linked: &Linked,
) -> io::Result<()> {
    let verify = |shared| {
        verify_existing(path, links, nar_size, nar_hash, shared, None)
            .map_err(|e| damaged(path, shared, e))
    };
    let shared = linked()?;
    #[cfg(test)]
    if let Some(meanwhile) = tests::DURING_CHECK.take() {
        meanwhile();
    }
    match verify(shared) {
        Err(e) if !shared && e.kind() == io::ErrorKind::InvalidData && linked()? => verify(true),
        result => result,
    }
}

// Name the repair for an object that prefixes may have edited through a link.
fn damaged(path: &Path, shared: bool, error: io::Error) -> io::Error {
    if !shared || error.kind() != io::ErrorKind::InvalidData {
        return error;
    }
    io::Error::new(
        error.kind(),
        format!(
            "{} no longer matches its signed hash ({error}). Prefixes hard-link its \
             files, so one of them may have been edited. Repair it with \
             Registry::repair, then reinstall it and the prefixes that link it",
            path.display()
        ),
    )
}

pub(crate) use nar::{is_local_root_link, is_store_root_link};
pub(crate) use owner::{Ownership, ownership as tree_ownership, set_directory_mode};

// Who owns this installed object's tree, by metadata alone. See
// [owner::ownership] for `restore`.
pub(crate) fn ownership(store: &Path, object: &Object, restore: bool) -> io::Result<Ownership> {
    owner::ownership(&store.join(&object.store_path[PREFIX.len()..]), restore)
}

// The cheap part of [verify_inventory_object]: an owned, sealed root with
// the canonical store timestamp. Contents are not read.
pub(crate) fn check_inventory_root(store: &Path, object: &Object) -> io::Result<()> {
    let path = store.join(&object.store_path[PREFIX.len()..]);
    nar::check_root(&path, false).or_else(|error| {
        // Only a recorded object may have a linked file root.
        if crate::gc::linked(store, object)? {
            nar::check_root(&path, true)
        } else {
            Err(error)
        }
    })
}

fn verify_existing(
    path: &Path,
    links: &nar::Links,
    nar_size: u64,
    nar_hash: &str,
    shared: bool,
    stale: Option<&mut Vec<PathBuf>>,
) -> io::Result<()> {
    // Ownership is settled over the whole tree before any shape or hash
    // check, so another user's tree is always refused as such.
    owner::ownership(path, false)?.require_own()?;
    let mut hash = CheckedWriter::new(io::sink(), nar_size);
    nar::encode(path, &mut hash, links, shared, stale)?;
    hash.finish(nar_hash)
}

// Shared closure transfer budget enforced across sequential or concurrent
// archive transfers.
struct TransferBudget(AtomicU64);

impl TransferBudget {
    fn new(limit: u64) -> Self {
        Self(AtomicU64::new(limit))
    }

    fn consume(&self, bytes: u64) -> io::Result<()> {
        if bytes == 0 {
            return Ok(());
        }
        let mut current = self.0.load(Ordering::Relaxed);
        loop {
            let next = current
                .checked_sub(bytes)
                .ok_or_else(|| invalid("closure transfer limit exceeded"))?;
            match self
                .0
                .compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return Ok(()),
                Err(actual) => current = actual,
            }
        }
    }

    #[cfg(test)]
    fn remaining(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

// Counts the bytes actually read from one closure's archive transfers.
struct Metered<'a, R> {
    inner: R,
    budget: &'a TransferBudget,
}

impl<R: Read> Read for Metered<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf)?;
        self.budget.consume(read as u64)?;
        Ok(read)
    }
}

const COPY_BUF_LEN: usize = 64 * 1024;

// Copy with a larger fixed buffer than `io::copy`'s 8 KiB default to cut
// syscall and hashing overhead when spooling and verifying multi-MiB archives.
#[inline(never)]
pub(super) fn copy_buffered(mut reader: impl Read, mut writer: impl Write) -> io::Result<u64> {
    let mut buf = [0u8; COPY_BUF_LEN];
    let mut total = 0u64;
    loop {
        let read = match reader.read(&mut buf) {
            Ok(0) => return Ok(total),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        writer.write_all(&buf[..read])?;
        total += read as u64;
    }
}

/// A file without a name on the filesystem of `store`. Some systems, such as
/// macOS, can only make one with a name and remove that. This happens in a
/// stage, which is cleared if the process dies in between.
fn anonymous_file(store: &Path) -> io::Result<File> {
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{Mode, OFlags, open};
        let flags = OFlags::RDWR | OFlags::TMPFILE | OFlags::CLOEXEC;
        if let Ok(file) = open(store, flags, Mode::RUSR | Mode::WUSR) {
            return Ok(file.into());
        }
    }
    let stage = Stage::new(store, 40)?;
    tempfile::tempfile_in(stage.dir.path())
}

// Spool a compressed transfer of at most `limit` bytes to an anonymous file.
fn spooled_file(store: &Path, reader: impl Read, limit: u64) -> io::Result<File> {
    let mut file = anonymous_file(store)?;
    if copy_buffered(reader.take(limit + 1), &mut file)? > limit {
        return Err(invalid("size exceeded"));
    }
    file.rewind()?;
    Ok(file)
}

// Spool bounded inputs to anonymous files so a partially authenticated NAR
// is never interpreted as filesystem operations.
fn verified_file(store: &Path, reader: impl Read, size: u64, expected: &str) -> io::Result<File> {
    let mut file = anonymous_file(store)?;
    let mut writer = CheckedWriter::new(&mut file, size);
    copy_buffered(reader.take(size + 1), &mut writer)?;
    writer.finish(expected)?;
    file.rewind()?;
    Ok(file)
}

struct CheckedWriter<W> {
    inner: W,
    remaining: u64,
    hash: Sha256,
}

impl<W> CheckedWriter<W> {
    fn new(inner: W, size: u64) -> Self {
        Self {
            inner,
            remaining: size,
            hash: Sha256::new(),
        }
    }

    fn finish(self, expected: &str) -> io::Result<()> {
        if self.remaining != 0 {
            return Err(invalid("size mismatch"));
        }
        if nix_hash(&self.hash.finalize().into()) != expected {
            return Err(invalid("SHA-256 mismatch"));
        }
        Ok(())
    }
}

impl<W: Write> Write for CheckedWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.remaining {
            return Err(invalid("size exceeded"));
        }
        let count = self.inner.write(bytes)?;
        self.remaining -= count as u64;
        self.hash.update(&bytes[..count]);
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn nix_hash(bytes: &[u8; 32]) -> String {
    let mut result = String::from("sha256:");
    crate::identity::append_nix32(&mut result, bytes);
    result
}

#[cfg(test)]
mod tests;
