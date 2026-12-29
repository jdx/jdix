//! Signed objects that local builds and development shells share: `<root>/jdixs`
//! has each once, relocated, and the prefixes refer to them there.
//!
//! A prefix names what it uses in a list beside it, before anything is looked up
//! or written in the shared directory. Collection deletes only what no
//! list names, and nothing at all while it can't read one. Only the holder of the
//! [Runtime] writes there, so two builds never do at the same time. A command that
//! finds its result finished only reads there, without the [Runtime].
use crate::failure::Failure;
use crate::realise::{KeptMarker, MARKER, Runtime, remove_tree};
use crate::store::{DETACHED_PREFIX, prefixes, store_lock, tree_size};
use crate::{Error, Reporter, Result};
use jdix_core::{FileLock, sealed};
use jdix_nix_build::{BuildError, DevShellPlan, LocalPackage};
use jdix_relocate::{Report, SharedObjects, StoreObject};
use rustix::fs::FlockOperation;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// As short as possible, since the names in it need the room, but longer than
/// a prefix's. jdix 1.5 and earlier leave it alone. A root can be any directory of
/// the user, such as `~/.local`, so nothing else may have this name.
pub(crate) const DIR: &str = "jdixs";
/// In [DIR]: the fingerprint of each shared object, by its name. A directory without
/// it is not jdix's, whatever it is called.
const STATE: &str = ".jdix";
/// In a prefix's directory: what the prefix uses.
const LIST: &str = "shared.json";
/// In a prefix's directory: new objects on their way to [DIR].
const STAGE: &str = "s";
const VERSION: u32 = 1;
const MAX_LIST: u64 = 64 * 1024 * 1024;

#[derive(Serialize, Deserialize, PartialEq)]
struct List {
    version: u32,
    objects: Vec<Entry>,
}

#[derive(Serialize, Deserialize, PartialEq)]
struct Entry {
    /// Its name in [DIR].
    name: String,
    store_path: String,
    nar_hash: String,
}

/// Why a prefix can't refer to shared objects.
#[derive(Debug)]
pub(crate) enum Refused {
    /// Never on this host, in this root or for this package.
    Unsupported(String),
    Failed(Failure),
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(reason) => f.write_str(reason),
            Self::Failed(err) => err.fmt(f),
        }
    }
}

impl From<io::Error> for Refused {
    fn from(err: io::Error) -> Self {
        match err.kind() {
            io::ErrorKind::Unsupported => Self::Unsupported(err.to_string()),
            _ => Self::Failed(err.into()),
        }
    }
}

impl From<BuildError> for Refused {
    fn from(err: BuildError) -> Self {
        match err {
            BuildError::Io(err) => err.into(),
            err => Self::Failed(err.into()),
        }
    }
}

impl From<Failure> for Refused {
    fn from(err: Failure) -> Self {
        Self::Failed(err)
    }
}

impl From<Error> for Refused {
    fn from(err: Error) -> Self {
        Self::Failed(err.into())
    }
}

/// The list of the prefix directory `dir`, or None for a prefix that holds its whole
/// closure. An error if nobody can tell what it uses.
fn list(dir: &Path) -> Result<Option<List>> {
    let unknown = |reason: String| {
        Error::msg(format!(
            "cannot tell which shared files {} uses: {reason}",
            dir.display()
        ))
    };
    let mut bytes = Vec::new();
    match File::open(dir.join(LIST)) {
        Ok(file) => {
            (file.take(MAX_LIST).read_to_end(&mut bytes))
                .map_err(|err| unknown(err.to_string()))?;
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            // Without a marker nothing was kept there yet.
            return match fs::read(dir.join(MARKER)) {
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(err) => Err(unknown(err.to_string())),
                Ok(marker) => match serde_json::from_slice::<KeptMarker>(&marker) {
                    Ok(marker) if !marker.shared => Ok(None),
                    Ok(_) => Err(unknown(format!("{LIST} is missing"))),
                    Err(err) => Err(unknown(format!("{MARKER}: {err}"))),
                },
            };
        }
        Err(err) => return Err(unknown(err.to_string())),
    }
    let list: List =
        serde_json::from_slice(&bytes).map_err(|err| unknown(format!("{LIST}: {err}")))?;
    if list.version != VERSION {
        return Err(unknown(format!("{LIST} is from another version of jdix")));
    }
    Ok(Some(list))
}

/// Whether the prefix in `dir` uses shared objects, or can't be asked.
pub(crate) fn uses(dir: &Path) -> bool {
    !matches!(list(dir), Ok(None))
}

/// Whether what the prefix in `dir` shares is there, by the quick look of
/// [SharedObjects::are_in_place]. The caller holds the prefix.
pub(crate) fn in_place(root: &Path, dir: &Path) -> bool {
    look(root, dir, |_, state, objects| {
        SharedObjects::are_in_place(state, objects)
    })
}

/// Whether what the prefix in `dir` shares is just as the version of jdix that made it
/// left it, by [SharedObjects::are_unchanged]. For a prefix of another version,
/// whose objects this one can't compare with their originals. If not, the first one
/// that is not. The caller holds the prefix.
pub(crate) fn unchanged(root: &Path, dir: &Path) -> std::result::Result<(), PathBuf> {
    let mut changed = root.join(DIR);
    let unchanged = look(root, dir, |share, state, objects| {
        let one = |object| SharedObjects::are_unchanged(share, state, [object]);
        SharedObjects::are_unchanged(share, state, objects.iter().cloned())
            || objects.into_iter().all(|(object, path)| {
                changed.clone_from(&path);
                one((object, path))
            })
    });
    unchanged.then_some(()).ok_or(changed)
}

/// The store paths of what the prefix in `dir` shares, whose originals are signed.
pub(crate) fn originals(dir: &Path) -> Result<Vec<String>> {
    let objects = list(dir)?.map(|list| list.objects).unwrap_or_default();
    Ok(objects.into_iter().map(|entry| entry.store_path).collect())
}

/// Whether the prefix in `dir` has or shares a start script of `buildFHSEnv` that
/// [jdix_relocate::is_old_fhs_start] describes, or `hook` is one.
pub(crate) fn has_old_start(root: &Path, dir: &Path, hook: Option<&str>) -> bool {
    let own = fs::read_dir(dir.join("r")).into_iter().flatten().flatten();
    let own: BTreeSet<_> = own.map(|entry| entry.path()).collect();
    let shared = list(dir).ok().flatten().map(|list| list.objects);
    let shared: BTreeSet<_> = (shared.into_iter().flatten())
        .map(|entry| root.join(DIR).join(entry.name))
        .collect();
    // What is shared never refers to what only this prefix has.
    let is_shared = |path: &str| has(&shared, path);
    let is_object = |path: &str| has(&own, path) || is_shared(path);
    hook.is_some_and(|hook| jdix_relocate::adapted_fhs_start(hook, &is_object).is_some())
        || own.iter().any(|path| is_old_start(path, &is_object))
        || shared.iter().any(|path| is_old_start(path, &is_shared))
}

/// Whether one of `objects` is at `path`, exactly as it is written there.
fn has(objects: &BTreeSet<PathBuf>, path: &str) -> bool {
    (objects.get(Path::new(path))).is_some_and(|object| object.as_os_str() == path)
}

/// nixpkgs names them so since 23.05.
fn is_old_start(path: &Path, is_object: jdix_relocate::IsObject<'_>) -> bool {
    path.as_os_str().as_encoded_bytes().ends_with(b"-bwrap")
        && jdix_relocate::is_old_fhs_start(path, is_object)
}

type Places<'a> = Vec<(&'a StoreObject, PathBuf)>;

fn look(root: &Path, dir: &Path, all: impl FnOnce(&Path, &Path, Places<'_>) -> bool) -> bool {
    let objects = match list(dir) {
        Ok(None) => return true,
        Ok(Some(list)) => list.objects,
        Err(_) => return false,
    };
    let share = root.join(DIR);
    let objects: Vec<_> = (objects.into_iter())
        .map(|entry| {
            let object = StoreObject {
                store_path: entry.store_path,
                nar_hash: entry.nar_hash,
            };
            (object, share.join(entry.name))
        })
        .collect();
    let objects = objects.iter().map(|(object, path)| (object, path.clone()));
    all(&share, &share.join(STATE), objects.collect())
}

/// What has signed objects to share.
pub(crate) trait Sharing {
    fn shared_objects(&self, dir: &Path) -> std::result::Result<SharedObjects, BuildError>;
    /// Relocate the others into the empty `prefix`.
    fn relocate_beside(
        &self,
        shared: &SharedObjects,
        prefix: &Path,
    ) -> std::result::Result<Report, BuildError>;
}

impl Sharing for LocalPackage {
    fn shared_objects(&self, dir: &Path) -> std::result::Result<SharedObjects, BuildError> {
        self.shared_objects(dir)
    }

    fn relocate_beside(
        &self,
        shared: &SharedObjects,
        prefix: &Path,
    ) -> std::result::Result<Report, BuildError> {
        self.relocate_beside(shared, prefix)
    }
}

impl Sharing for DevShellPlan {
    fn shared_objects(&self, dir: &Path) -> std::result::Result<SharedObjects, BuildError> {
        self.shared_objects(dir)
    }

    fn relocate_beside(
        &self,
        shared: &SharedObjects,
        prefix: &Path,
    ) -> std::result::Result<Report, BuildError> {
        self.relocate_inputs_beside(shared, prefix)
    }
}

/// [relocate], or None if `package` needs a prefix with everything, which is then
/// empty again. `what` it is, for the message.
pub(crate) fn try_relocate(
    runtime: &Runtime,
    root: &Path,
    report: &dyn Reporter,
    (what, package): (&str, &dyn Sharing),
    dir: &Path,
    every_byte: bool,
) -> std::result::Result<Option<(SharedObjects, Report)>, Failure> {
    match relocate(runtime, root, package, dir, every_byte) {
        Ok(relocated) => Ok(Some(relocated)),
        Err(err) => {
            let said = format!("not sharing the dependencies of this {what}: {err}");
            match &err {
                Refused::Unsupported(_) => report.debug(&said),
                Refused::Failed(failure) => {
                    if !failure.harmless {
                        jdix_core::checks::refused(&said);
                    }
                    report.warn(&said);
                }
            }
            abandon(dir)?;
            Ok(None)
        }
    }
}

/// Relocate `package` into the empty prefix in `dir`, with its signed
/// dependencies in the shared directory. With `every_byte`, those that
/// are there already are compared in full.
fn relocate(
    runtime: &Runtime,
    root: &Path,
    package: &dyn Sharing,
    dir: &Path,
    every_byte: bool,
) -> std::result::Result<(SharedObjects, Report), Refused> {
    let shared = provide(runtime, root, package, dir, every_byte)?;
    let report = package.relocate_beside(&shared, &dir.join("r"))?;
    Ok((shared, report))
}

/// Check the kept prefix in `dir`, which [relocate] made, and restore the shared
/// objects it uses.
pub(crate) fn verify(
    runtime: &Runtime,
    root: &Path,
    package: &LocalPackage,
    dir: &Path,
) -> std::result::Result<(SharedObjects, Report), Refused> {
    let shared = provide(runtime, root, package, dir, true)?;
    let report = package.verify_beside(&shared, &dir.join("r"))?;
    Ok((shared, report))
}

/// [verify] for a process that holds the prefix, but not the [Runtime]. It writes
/// nothing, and restores nothing: what is missing or different is an error. While the
/// prefix is held, its list keeps what this found.
pub(crate) fn verify_only(
    root: &Path,
    package: &LocalPackage,
    dir: &Path,
) -> std::result::Result<(SharedObjects, Report), Refused> {
    let share = root.join(DIR);
    if !is_ours(&share)? {
        return Err(Error::msg("no shared files").into());
    }
    let shared = package.shared_objects(&share)?;
    if list(dir)?.as_ref() != Some(&wanted(&shared)) {
        return Err(Error::msg("the prefix uses other shared files").into());
    }
    if let Some((path, err)) = shared.check_only()?.first_key_value() {
        return Err(Error::msg(format!("{path}: {err}")).into());
    }
    let report = package.verify_beside(&shared, &dir.join("r"))?;
    Ok((shared, report))
}

/// The list for a prefix that uses `shared`.
fn wanted(shared: &SharedObjects) -> List {
    let objects = (shared.objects())
        .map(|(object, path)| Entry {
            name: name(path),
            store_path: object.store_path.clone(),
            nar_hash: object.nar_hash.clone(),
        })
        .collect();
    List {
        version: VERSION,
        objects,
    }
}

/// Undo what a failed [relocate] left in `dir`, which then has an empty prefix that
/// uses nothing shared.
fn abandon(dir: &Path) -> std::result::Result<(), Failure> {
    remove(&dir.join(STAGE))?;
    remove(&dir.join("r"))?;
    crate::fs::make_private(&dir.join("r"))?;
    match fs::remove_file(dir.join(LIST)) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err.into()),
        _ => Ok(()),
    }
}

fn remove(tree: &Path) -> io::Result<()> {
    jdix_relocate::remove_tree(tree)
}

/// Have every signed dependency of `package` in the shared directory, for the
/// prefix in `dir`, which this process holds.
fn provide(
    _: &Runtime,
    root: &Path,
    package: &dyn Sharing,
    dir: &Path,
    every_byte: bool,
) -> std::result::Result<SharedObjects, Refused> {
    let share = root.join(DIR);
    let state = share.join(STATE);
    crate::fs::make_private(&share)?;
    if !is_ours(&share)? {
        if fs::read_dir(&share)?.next().is_some() {
            return Err(Error::msg(format!(
                "{} has files that jdix did not put there",
                share.display()
            ))
            .into());
        }
        crate::fs::make_private(&state)?;
        File::open(&share)?.sync_all()?;
    }
    // What a host adds to every file would fail every later check.
    jdix_relocate::check_reusable_prefix(&share)
        .map_err(|err| Refused::Unsupported(err.to_string()))?;
    let shared = package.shared_objects(&share)?;
    let wanted = wanted(&shared);
    // Collection reads the lists under the exclusive lock. From here on it leaves
    // these objects alone.
    let store = store_lock(root, FlockOperation::LockShared)?;
    if !list(dir).is_ok_and(|list| list.as_ref() == Some(&wanted)) {
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(&serde_json::to_vec(&wanted).map_err(io::Error::from)?)?;
        file.as_file().sync_all()?;
        file.persist(dir.join(LIST)).map_err(|err| err.error)?;
        File::open(dir)?.sync_all()?;
    }
    drop(store);
    step("listed");

    let mut different = shared.check(&state, every_byte)?;
    // Without `every_byte`, their fingerprints would do.
    let places: BTreeSet<_> = shared.objects().map(|(_, path)| path.into()).collect();
    let is_object = |path: &str| has(&places, path);
    let old: BTreeSet<_> = (shared.objects())
        .filter(|(object, path)| {
            !different.contains_key(&object.store_path) && is_old_start(path, &is_object)
        })
        .map(|(object, _)| object.store_path.clone())
        .collect();
    if !old.is_empty() {
        different.extend(shared.check_some(old, &state, true)?);
    }
    if different.is_empty() {
        return Ok(shared);
    }
    let damaged = |path: &str| different[path].kind() != io::ErrorKind::NotFound;
    if different.keys().any(|path| damaged(path)) {
        // Digests are cut to the room there is. Never swap an object under
        // a prefix that uses another one by the same name.
        for (dir, _) in prefixes(root)? {
            let Some(other) = list(&dir)? else { continue };
            for there in &other.objects {
                let same = |entry: &&Entry| entry.name == there.name;
                if let Some(entry) = wanted.objects.iter().find(same)
                    && entry != there
                {
                    let reason = "two objects have the same shared name".into();
                    return Err(Refused::Unsupported(reason));
                }
            }
        }
    }
    let stage = dir.join(STAGE);
    remove(&stage)?;
    crate::fs::make_private(&stage)?;
    let missing: BTreeSet<_> = different.keys().cloned().collect();
    shared.relocate(&missing, &stage)?;
    step("staged");
    for (object, path) in shared.objects() {
        if !missing.contains(&object.store_path) {
            continue;
        }
        let new = stage.join(name(path));
        match damaged(&object.store_path) {
            false => sealed::rename_path_noreplace(&new, path)?,
            true => replace(&new, path)?,
        }
        step("published one");
    }
    File::open(&share)?.sync_all()?;
    step("published");
    shared.record(&missing, &state)?;
    step("recorded");
    remove(&stage)?;
    Ok(shared)
}

fn name(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default();
    name.to_string_lossy().into_owned()
}

/// Put `new` in the place of the damaged `old` in one step, so that a running program
/// always finds one of them, and leave the old one at `new`.
fn replace(new: &Path, old: &Path) -> io::Result<()> {
    if old.symlink_metadata()?.is_dir() {
        // Moving a directory can need write access to it.
        fs::set_permissions(old, fs::Permissions::from_mode(0o755))?;
    }
    let locked = match new.symlink_metadata()?.is_dir() {
        true => new,
        false => new.parent().expect("a stage"),
    };
    let lock = FileLock::exclusive(File::open(locked)?)?;
    match sealed::exchange_paths_locked(&lock, new, old) {
        Err(err) if err.kind() == io::ErrorKind::Unsupported => {
            // In two steps then. If this process dies between them, the next build
            // finds the object missing.
            fs::rename(old, new.with_extension("old"))?;
            sealed::rename_path_noreplace_locked(&lock, new, old)
        }
        swapped => swapped,
    }
}

/// Where tests stop this process.
pub(crate) fn step(_name: &str) {
    #[cfg(debug_assertions)]
    if std::env::var_os("JDIX_TEST_SHARE_KILL").is_some_and(|name| name == _name) {
        let _ =
            rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::KILL);
    }
}

/// Where tests run out of space.
pub(crate) fn space() -> io::Result<()> {
    #[cfg(debug_assertions)]
    if std::env::var_os("JDIX_TEST_NO_SPACE").is_some() {
        return Err(io::ErrorKind::StorageFull.into());
    }
    Ok(())
}

/// Whether `share` is a directory that [provide] made, not a link to one or
/// another program's.
fn is_ours(share: &Path) -> io::Result<bool> {
    for dir in [share, &share.join(STATE)] {
        let meta = match dir.symlink_metadata() {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            meta => meta?,
        };
        let own = meta.uid() == rustix::process::geteuid().as_raw();
        if !meta.is_dir() || !own || meta.mode() & 0o077 != 0 {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether a shared object can have this name: digits of its digest, then its own.
fn is_object(path: &Path) -> bool {
    let digit = |b: u8| matches!(b, b'A'..=b'Z' | b'2'..=b'7');
    let name = name(path);
    (name.split_once('-')).is_some_and(|(digits, _)| digits.len() >= 8 && digits.bytes().all(digit))
}

/// The shared objects that no prefix uses but those in `dead`. The caller holds the
/// exclusive store lock.
fn unused(root: &Path, dead: &[&Path]) -> Result<Vec<PathBuf>> {
    let share = root.join(DIR);
    if !is_ours(&share)? {
        return Ok(Vec::new());
    }
    let mut there = fs::read_dir(&share)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<io::Result<BTreeSet<_>>>()?;
    there.retain(|path| is_object(path));
    for (dir, _) in prefixes(root)? {
        if dead.contains(&&*dir) {
            continue;
        }
        for object in list(&dir)?.into_iter().flat_map(|list| list.objects) {
            there.remove(&share.join(object.name));
        }
    }
    Ok(there.into_iter().collect())
}

/// The shared objects that [collect] would delete once the prefixes in `dead` are gone.
pub fn garbage(root: &Path, dead: &[crate::store::Garbage]) -> Result<Vec<PathBuf>> {
    let _store = store_lock(root, FlockOperation::LockExclusive)?;
    let dead: Vec<_> = dead.iter().map(|garbage| &*garbage.dir).collect();
    unused(root, &dead)
}

/// What [collect] deleted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Collected {
    pub deleted: usize,
    pub freed_bytes: u64,
}

/// Delete the shared objects that no prefix uses, until `max` bytes are freed.
/// Call it after deleting prefixes.
pub fn collect(root: &Path, max: Option<u64>) -> Result<Collected> {
    collect_locked(root, max, store_lock(root, FlockOperation::LockExclusive)?)
}

/// [collect] with the exclusive store lock, which it gives up once the objects are
/// out of the shared directory.
pub(crate) fn collect_locked(root: &Path, max: Option<u64>, store: FileLock) -> Result<Collected> {
    let mut collected = Collected::default();
    let detached = {
        let _store = store;
        let unused = unused(root, &[])?;
        forget_missing(root);
        if unused.is_empty() {
            return Ok(collected);
        }
        // What an interrupted collection leaves of it, the next one removes.
        let detached = tempfile::Builder::new()
            .prefix(&format!("{DETACHED_PREFIX}{DIR}-"))
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(root)?
            .keep();
        for path in unused {
            if max.is_some_and(|max| collected.freed_bytes >= max) {
                break;
            }
            let name = name(&path);
            let size = tree_size(&path);
            sealed::rename(&path, &detached.join(&name))?;
            let _ = fs::remove_file(root.join(DIR).join(STATE).join(&name));
            collected.deleted += 1;
            collected.freed_bytes += size;
        }
        detached
    };
    remove_tree(&detached)?;
    Ok(collected)
}

/// Remove the fingerprints of objects that are gone. A build that is just writing one
/// can do without it.
fn forget_missing(root: &Path) {
    let share = root.join(DIR);
    if !is_ours(&share).unwrap_or(false) {
        return;
    }
    let Ok(entries) = fs::read_dir(share.join(STATE)) else {
        return;
    };
    for entry in entries.flatten() {
        let object = share.join(entry.file_name());
        if is_object(&object) && object.symlink_metadata().is_err() {
            let _ = fs::remove_file(entry.path());
        }
    }
}
