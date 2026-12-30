//! One store directory for all builds of a user: [STORE_DIR], on every Mac the same.
//!
//! Builds run in it side by side. Their inputs lie there once and stay for later builds,
//! so a build only copies what no build before it needed. A linker or compiler that
//! hashes the paths it sees gets the same ones everywhere, whichever builds came before.
//!
//! What the builds have in common is in a private directory of the user's, [State]. The
//! store directory itself is only in `/tmp` while a build runs, and otherwise in there,
//! out of reach of processes that a build left running and of the cleanup of `/tmp`.
//!
//! Builds may write under the names of their own outputs alone. Those leave the directory
//! when the builder ends and are never inputs by themselves: an input is always copied
//! from the verified objects that the plan names. But a process that left its group and
//! closed its standard input is not found, see the crate's README, and keeps its
//! permission for those names. A copy of the same output can lie there later. So all
//! inputs are compared with their records when the builder has ended, also those of
//! substituted outputs, whose names a build can have had before, and a build whose
//! inputs changed fails. The records only show every change of a file that nobody could
//! open before it was recorded. So an input that is a file and has the name of an output
//! that was built since the system started is added while no build runs and the store
//! directory is in [State], where no builder may write, see [State::add_apart].
//!
//! Some builds never use the directory, see [apart]. They have one of their own, at
//! another path, and no build waits for them. That depends on the plan alone and not on
//! what else runs, so the outputs of a build are the same every time.
//!
//! With sharing turned off that is so for all builds. If an input can't be shared, a build
//! waits until no other runs and gets a private directory at the path of the shared one.
//!
//! The locks, in the order in which a build takes them:
//! - The private store directory of the derivation, see [StorePlan::reserve]. It holds
//!   no inputs, but jdix 1.8.1 and older build in it, with the same build directory.
//! - `gate`, for a moment: who has it arranges the store directory and decides which
//!   build starts next. A build that waits until no other runs keeps it once it has
//!   waited for [PATIENCE], so that no more start.
//! - `running`, shared with others or alone, for the whole build.
//! - `adding`, while inputs are added. Nobody who has it waits for another lock.
//!
//! Nobody waits for another build's names while holding `running`, see [State::conflict].

use super::*;
use jdix_relocate::{SharedObject, StorePool};
use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::SystemTime;

/// As long as `/nix/store`. The `u` is in no hash of a store path, so no derivation has
/// this directory for itself, see [StorePlan::reserve].
const STORE_DIR: &str = "/tmp/ujdix";

/// Where [State] is, with the number of the user after it. Unlike `/tmp`, nothing cleans
/// this up.
const STATE: &str = "/private/var/tmp/jdix-builds-";

/// Turns sharing off. Read here, so that it also works in programs that embed jdix.
pub(super) const SETTING: &str = "JDIX_SHARE_BUILD_INPUTS";

/// Marks the store directory as this executor's, with [POOL] or [PRIVATE].
const KIND: &str = "dev.mise-pkg.shared-store";
const POOL: &[u8] = b"pool";
const PRIVATE: &[u8] = b"private";

/// The mode of the store directory with [POOL]. A process that an earlier build at the same
/// path left running, one that could list its own directory, can't list this one.
const UNLISTED: u32 = 0o300;

/// How long other builds may still start while one waits until none runs.
const PATIENCE: Duration = Duration::from_secs(30);

/// How often a build tries to replace inputs that changed before it takes private ones.
const ROUNDS: usize = 5;

/// Inputs that no build used for this long go when others are added.
const AGE: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// So do those not used for the longest time, above this size of all files. Most share
/// their space with the user's private store, so this takes up much less.
const SIZE: u64 = 20 << 30;
/// A [Temporary] without a lock is of a killed build, unless it is newer than this and
/// about to be locked.
const ABANDONED: Duration = Duration::from_secs(60);

/// Where the builds of this process share, and how.
#[derive(Clone, Debug)]
pub(super) struct Config {
    pub(super) store: PathBuf,
    pub(super) state: PathBuf,
    /// Without, every build is [apart].
    pub(super) share: bool,
    pub(super) age: Duration,
    pub(super) size: u64,
    pub(super) patience: Duration,
    /// See [ROUNDS].
    pub(super) rounds: usize,
    /// The [session], or None if the system doesn't say.
    pub(super) session: Option<String>,
}

/// Tests share only for the plans whose directory is in one of these.
#[cfg(test)]
pub(super) static CONFIGS: std::sync::Mutex<Vec<(PathBuf, Config)>> =
    std::sync::Mutex::new(Vec::new());

impl Config {
    #[cfg(not(test))]
    fn of(_: &StorePlan) -> Option<Self> {
        let off = |value: std::ffi::OsString| {
            ["0", "false", "no", "off"].contains(&&*value.to_string_lossy().to_lowercase())
        };
        let uid = rustix::process::getuid().as_raw();
        Some(Self {
            store: STORE_DIR.into(),
            state: format!("{STATE}{uid}").into(),
            share: !std::env::var_os(SETTING).is_some_and(off),
            age: AGE,
            size: SIZE,
            patience: PATIENCE,
            rounds: ROUNDS,
            session: session(),
        })
    }

    #[cfg(test)]
    fn of(plan: &StorePlan) -> Option<Self> {
        let _ = (STORE_DIR, STATE, AGE, SIZE, PATIENCE, ROUNDS);
        let configs = CONFIGS.lock().unwrap_or_else(|e| e.into_inner());
        let mut configs = configs.iter();
        let found = configs.find(|(root, _)| plan.directory.starts_with(root))?;
        Some(found.1.clone())
    }
}

/// Whether the macOS that runs has been tested with a shared directory: 15 or later.
fn tested_system() -> bool {
    let system = rustix::system::uname();
    let major = system.release().to_str().ok();
    let major = major.and_then(|release| release.split('.').next()?.parse::<u32>().ok());
    major.is_some_and(|darwin| darwin >= 24)
}

#[cfg(test)]
mod tests;

/// Changes with every start of the system, whose crash can lose what was written.
fn session() -> Option<String> {
    static SESSION: OnceLock<Option<String>> = OnceLock::new();
    let ask = || {
        let output = Command::new("/usr/sbin/sysctl")
            .env_clear()
            .args(["-n", "kern.bootsessionuuid"])
            .stdin(std::process::Stdio::null())
            .output()
            .ok()?;
        let text = String::from_utf8(output.stdout).ok()?.trim().to_owned();
        (output.status.success() && text.len() == 36).then_some(text)
    };
    SESSION.get_or_init(ask).clone()
}

/// Whether the builder probably opens its store directory for listing, which shows the
/// names of all that is in it, and fails if it can't: `rsync` when it writes to `$out`,
/// and what formats Haskell with Ormolu.
fn lists_its_store(plan: &StorePlan) -> bool {
    plan.closure
        .keys()
        .filter_map(|name| name.get(33..))
        .any(|name| {
            let rsync = name.strip_prefix("rsync-");
            rsync.is_some_and(|version| version.starts_with(|c: char| c.is_ascii_digit()))
                || name.contains("ormolu")
        })
}

/// Whether an input is a single file that a derivation made, other than a download with a
/// known hash. Adding one that was built here to the shared directory can take waiting for
/// all other builds, see [State::add_apart]. Where the file came from does not count: it
/// can be from a cache on the next Mac, and the outputs depend on the path.
fn has_derived_file(plan: &StorePlan) -> bool {
    let objects = plan
        .derived
        .iter()
        .filter_map(|name| plan.closure.get(name));
    let mut kinds = objects.filter_map(|object| object.path.symlink_metadata().ok());
    kinds.any(|meta| meta.is_file())
}

/// Whether this build has a store directory of its own, see [StorePlan::reserve]: it may
/// list it, has too many inputs for rules with their whole names, or [has_derived_file].
/// Nothing about the other builds or earlier ones counts here, as the outputs depend on
/// the path.
fn apart(plan: &StorePlan, physical: &Path) -> bool {
    let paths = |names: Vec<&String>| -> Vec<_> {
        let paths = names.into_iter().map(|name| physical.join(name));
        paths.collect()
    };
    let read = paths(plan.closure.keys().collect());
    let write = paths(plan.outputs.values().collect());
    lists_its_store(plan)
        || has_derived_file(plan)
        || !tested_system()
        || !sandbox::whole_names_fit(&read, &write, physical)
}

/// Waits a little longer each time, and says what for after [NOTICE], as [wait_for] does.
/// Fails once the builds are to stop.
#[derive(Default)]
struct Waiting {
    since: Option<Instant>,
    said: String,
    task: Option<Task>,
    pause: Duration,
}

impl Waiting {
    fn pause(&mut self, what: &str) -> io::Result<()> {
        stop::check()?;
        let since = self.since.get_or_insert_with(Instant::now);
        if since.elapsed() >= NOTICE && self.said != what {
            *since = Instant::now();
            what.clone_into(&mut self.said);
            if let Some(task) = self.task.take() {
                task.finish();
            }
            self.task = say(&format!("waiting for {what}"));
        }
        self.pause = (self.pause * 2).clamp(Duration::from_millis(2), RETRY);
        thread::sleep(self.pause);
        Ok(())
    }

    /// What it waited for is over.
    fn over(&mut self) {
        self.pause = Duration::ZERO;
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.finish();
        }
    }
}

/// What is at the path of the store directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Found {
    Nothing,
    Pool,
    /// Of one build that did not finish, if the caller has `running`.
    Private,
    /// This executor's, but something changed it.
    Damaged,
    /// Another user's, or nothing that this executor made.
    Foreign,
}

/// The private directory with what the builds of a user have in common:
/// - the locks, and `session` with the [session] that the rest is from;
/// - `pool`, the store directory while no build runs, and `placed` with the [Identity] of
///   the one that was last at its place, whose attributes can't be read there;
/// - `records`, one for each input in it, see [StorePool];
/// - `builds`, one for each build that runs or did not finish, see [Place::claim];
/// - `made`, an empty file for each output that a build may have made in the store
///   directory since the system started, also one that failed;
/// - `added`, while inputs were added since [State::evict] last ran;
/// - directories that a build is writing or removing, see [Temporary].
struct State {
    config: Config,
    /// The canonical path of the store directory.
    physical: PathBuf,
    uid: u32,
}

impl State {
    /// None if another user has taken the path or could have access, or it is on another
    /// file system.
    fn open(config: Config) -> Result<Option<Self>, BuildError> {
        use rustix::fs::{Mode, fstat, mkdirat, openat};
        let split = |path: &Path| {
            let (parent, name) = (path.parent()?, path.file_name()?);
            Some((parent.canonicalize().ok()?, name.to_owned()))
        };
        let (Some((tmp, name)), Some((parent, own))) = (split(&config.store), split(&config.state))
        else {
            return Ok(None);
        };
        // [StorePlan::reserve] needs only the second.
        let (Ok(parent), Ok(beside)) = (trusted_parent(&parent), trusted_parent(&tmp)) else {
            return Ok(None);
        };
        match mkdirat(&parent, &own, Mode::from_raw_mode(0o700)) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => (),
            Err(e) => return Err(io::Error::from(e).into()),
        }
        let Ok(opened) = openat(&parent, &own, DIRECTORY, Mode::empty()) else {
            return Ok(None);
        };
        let stat = fstat(&opened).map_err(io::Error::from)?;
        let uid = rustix::process::getuid().as_raw();
        let beside = fstat(&beside).map_err(io::Error::from)?;
        if stat.st_uid != uid
            || stat.st_mode & 0o7777 != 0o700
            || stat.st_dev != beside.st_dev
            || StorePool::has_access_list(&config.state)
        {
            return Ok(None);
        }
        let state = Self {
            config,
            physical: tmp.join(name),
            uid,
        };
        for name in ["records", "builds", MADE] {
            state.directory(name)?;
        }
        Ok(Some(state))
    }

    /// Create the directory `name` if it is not there. [Self::open] does so without a lock.
    fn directory(&self, name: &str) -> io::Result<()> {
        match fs::DirBuilder::new().mode(0o700).create(self.at(name)) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            result => result,
        }
    }

    fn at(&self, name: &str) -> PathBuf {
        self.config.state.join(name)
    }

    fn file(&self, name: &str) -> io::Result<fs::File> {
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(self.at(name))
    }

    /// Lock the file `name`, or None if that takes waiting.
    fn try_lock(&self, name: &str, shared: bool) -> io::Result<Option<FileLock>> {
        let file = self.file(name)?;
        loop {
            let locked = match shared {
                true => file.try_lock_shared(),
                false => file.try_lock(),
            };
            match locked {
                Ok(()) => {
                    let lock = FileLock::held(file);
                    self.still_holds(name, &lock)?;
                    return Ok(Some(lock));
                }
                Err(fs::TryLockError::WouldBlock) => return Ok(None),
                Err(fs::TryLockError::Error(e)) if e.kind() == io::ErrorKind::Interrupted => (),
                Err(fs::TryLockError::Error(e)) => return Err(e),
            }
        }
    }

    /// Fail if `lock` is no longer on the file `name`: somebody removed the directory, so
    /// builds that start now know nothing of the one that has this.
    fn still_holds(&self, name: &str, lock: &FileLock) -> io::Result<()> {
        still_leads_to(&self.at(name), lock, &self.config.state)
    }

    fn lock(
        &self,
        name: &str,
        shared: bool,
        waiting: &mut Waiting,
        what: &str,
    ) -> io::Result<FileLock> {
        loop {
            if let Some(lock) = self.try_lock(name, shared)? {
                waiting.over();
                return Ok(lock);
            }
            let text = format!("{what} (`lsof {}` lists them)", self.at(name).display());
            waiting.pause(&text)?;
        }
    }

    fn temporary(&self) -> io::Result<Temporary> {
        let made = tempfile::Builder::new()
            .prefix("new-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&self.config.state)?;
        let lock = FileLock::try_exclusive(fs::File::open(made.path())?)?;
        Ok(Temporary(made.keep(), Some(lock)))
    }

    /// Move `path` out of the way, to be removed with `into`. A builder can lock its output
    /// with a file flag or an access control list, so that macOS refuses to move it. Then
    /// remove it here, which takes them off.
    fn discard(&self, path: &Path, into: &Temporary) -> io::Result<()> {
        let mut number = 0;
        loop {
            let to = into.0.join(number.to_string());
            match jdix_core::sealed::rename_path_noreplace(path, &to) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => number += 1,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return remove_tree(path),
                result => return result,
            }
        }
    }

    fn found(&self) -> io::Result<Found> {
        let meta = match self.physical.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Found::Nothing),
            meta => meta?,
        };
        if !meta.is_dir() || meta.uid() != self.uid {
            return Ok(Found::Foreign);
        }
        let unlisted = meta.mode() & 0o7777 == UNLISTED;
        if unlisted && identity(&self.physical)? == fs::read_to_string(self.at(PLACED)).ok() {
            return Ok(Found::Pool);
        }
        let mode = |mode| fs::set_permissions(&self.physical, fs::Permissions::from_mode(mode));
        if unlisted {
            // Only its owner may read its attributes, and only like this.
            mode(0o700)?;
        }
        let mut kind = [0; 16];
        let kind = rustix::fs::lgetxattr(&self.physical, KIND, &mut kind).map(|len| &kind[..len]);
        if unlisted {
            mode(UNLISTED)?;
        }
        Ok(match kind {
            Err(_) => Found::Foreign,
            Ok(PRIVATE) if meta.mode() & 0o7777 == 0o700 => Found::Private,
            Ok(_) => Found::Damaged,
        })
    }

    /// Move the pool into the state directory, where no builder may write. The caller
    /// has `gate` and `running`, the latter alone, and found it at its place.
    fn put_away(&self, old: &Temporary) -> io::Result<()> {
        let pool = self.at("pool");
        self.discard(&pool, old)?;
        fs::rename(&self.physical, &pool)?;
        fs::set_permissions(&pool, fs::Permissions::from_mode(0o700))
    }

    /// Move the `pool` to the path of the store directory, unless something is there.
    fn place_pool(&self, pool: &Path) -> io::Result<bool> {
        fs::set_permissions(pool, fs::Permissions::from_mode(UNLISTED))?;
        fs::write(self.at(PLACED), identity(pool)?.unwrap_or_default())?;
        self.place(pool)
    }

    /// Rename a directory to the store directory, unless something is there.
    fn place(&self, directory: &Path) -> io::Result<bool> {
        match jdix_core::sealed::rename_path_noreplace(directory, &self.physical) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Forget everything if the system has started again since, or the store directory
    /// is damaged. The caller has `gate`, and this waits for all builds to end. None can
    /// run if the system has started again.
    fn renew(&self, gate: &FileLock, waiting: &mut Waiting) -> Result<(), BuildError> {
        // Without an answer, `made` has to stay: see [State::add_apart].
        let session = self.config.session.as_deref();
        let session = session.ok_or_else(|| Invalid("no boot session".into()))?;
        let last = match fs::read_to_string(self.at("session")) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            last => Some(last?),
        };
        let last = last.as_deref();
        if last == Some(session) && self.found()? != Found::Damaged {
            return Ok(());
        }
        let _running = self.lock("running", false, waiting, "all other builds")?;
        self.still_holds("gate", gate)?;
        let old = self.temporary()?;
        if matches!(self.found()?, Found::Pool | Found::Private | Found::Damaged) {
            self.discard(&self.physical, &old)?;
        }
        self.discard(&self.at("pool"), &old)?;
        self.discard(&self.at("records"), &old)?;
        self.directory("records")?;
        if last != Some(session) {
            for entry in fs::read_dir(self.at("builds"))? {
                let path = entry?.path();
                let left = self.left(&path);
                if let (Some(build), Some(id)) = (&left.build, left.identity) {
                    remove_created(&path, build, left.removing.as_deref(), id, self.uid)?;
                }
                self.discard(&path, &old)?;
            }
            self.discard(&self.at(MADE), &old)?;
            self.directory(MADE)?;
            fs::write(self.at("session"), session)?;
        }
        Ok(())
    }

    /// What the directory `records` of a build that did not finish says about it.
    fn left(&self, records: &Path) -> Left {
        let tmp = |path: &Path| path.parent().map(Path::to_owned).unwrap_or_default();
        let (seen, tmp) = (tmp(&self.config.store), tmp(&self.physical));
        Left::recorded(records.to_owned(), records.to_owned(), &tmp, seen)
    }

    /// Have the pool at the path of the store directory, or nothing if `alone`. The
    /// caller has `gate` and `running`, the latter alone if `alone`. False if something
    /// foreign is there.
    fn arrange(&self, alone: bool) -> io::Result<bool> {
        let old = self.temporary()?;
        let mut found = self.found()?;
        if found == Found::Private {
            // Its build was killed: with one that runs, nobody else has `running`.
            self.discard(&self.physical, &old)?;
            found = Found::Nothing;
        }
        let pool = self.at("pool");
        match (found, alone) {
            (Found::Pool, false) | (Found::Nothing, true) => Ok(true),
            (Found::Pool, true) => self.put_away(&old).map(|()| true),
            (Found::Nothing, false) => {
                if pool.symlink_metadata().is_ok() {
                    return self.place_pool(&pool);
                }
                let made = self.temporary()?;
                mark(&made.0, KIND, POOL)?;
                self.place_pool(&made.0)
            }
            (Found::Private | Found::Damaged | Found::Foreign, _) => Ok(false),
        }
    }

    /// The inputs of `plan` that are files, and that a process which a build left running
    /// may write to, by store path. See [Self::add_apart].
    fn exposed(&self, plan: &StorePlan) -> io::Result<BTreeSet<String>> {
        let mut exposed = BTreeSet::new();
        for (name, object) in &plan.closure {
            let meta = object.path.symlink_metadata()?;
            if !meta.is_dir() && !meta.is_symlink() && self.at(MADE).join(name).try_exists()? {
                exposed.insert(object.store_path.clone());
            }
        }
        Ok(exposed)
    }

    /// Those of the inputs `names`, by store path, that are missing or not as they were
    /// recorded. The caller has `gate`.
    fn missing_of(
        &self,
        plan: &StorePlan,
        names: &BTreeSet<String>,
    ) -> io::Result<BTreeSet<String>> {
        if names.is_empty() {
            return Ok(BTreeSet::new());
        }
        let mut inputs = pool(plan, self, &self.at("records"))?;
        if self.found()? != Found::Pool {
            inputs = inputs.held_at(&self.at("pool"));
        }
        Ok(&inputs.missing()? & names)
    }

    /// Add the inputs `wanted` to the pool while it is in the state directory. A builder's
    /// permission is for a path, so whatever an earlier one left running can't open them
    /// before they are recorded, and if it does so later, that shows. The caller has
    /// `gate` and `running`, the latter alone.
    fn add_apart(&self, plan: &StorePlan, wanted: &BTreeSet<String>) -> io::Result<()> {
        let held = self.at("pool");
        let old = self.temporary()?;
        if held.symlink_metadata().is_err() {
            let mut made = self.temporary()?;
            mark(&made.0, KIND, POOL)?;
            fs::rename(&made.0, &held)?;
            made.1 = None;
        }
        // It keeps the mode of its place if a build was killed at the wrong moment.
        fs::set_permissions(&held, fs::Permissions::from_mode(0o700))?;
        for name in wanted.iter().filter_map(|path| path.strip_prefix(STORE)) {
            self.discard(&held.join(name), &old)?;
            self.discard(&self.at("records").join(name), &old)?;
        }
        let stage = self.temporary()?;
        fs::write(self.at(ADDED), "")?;
        let inputs = pool(plan, self, &self.at("records"))?.held_at(&held);
        // Those that failed are still missing.
        inputs.add(wanted, &stage.0).map(|_| ())
    }

    /// The builds that run, with what they said about themselves, see [Place::claim].
    /// The caller has `gate`, so none starts meanwhile.
    fn builds(&self) -> io::Result<Vec<Names>> {
        let mut builds = Vec::new();
        for entry in fs::read_dir(self.at("builds"))? {
            let path = entry?.path();
            let lock = match fs::File::open(&path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                lock => lock?,
            };
            match lock.try_lock() {
                // Only its directory is left.
                Ok(()) => drop(FileLock::held(lock)),
                Err(fs::TryLockError::WouldBlock) => match fs::read_to_string(path.join(NAMES)) {
                    // It has just ended.
                    Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                    names => builds.push(Names::parse(&names?)),
                },
                Err(fs::TryLockError::Error(e)) => return Err(e),
            }
        }
        Ok(builds)
    }

    /// Something that a build which runs makes or uses, and that `plan` can't start
    /// with: it makes one of the same outputs, one of the two makes what the other
    /// needs, or it uses one of the inputs to replace, `altered`.
    fn conflict(&self, plan: &StorePlan, altered: &BTreeSet<String>) -> io::Result<Option<String>> {
        let own = |name: &String| plan.outputs.values().any(|output| output == name);
        for names in self.builds()? {
            let made = |name: &&String| own(name) || plan.closure.contains_key(*name);
            let used = |name: &&String| own(name) || altered.contains(*name);
            let made = names.outputs.iter().find(made);
            if let Some(name) = made.or_else(|| names.inputs.iter().find(used)) {
                return Ok(Some(name.clone()));
            }
        }
        Ok(None)
    }

    /// Put the store directory away if no build runs, and remove what killed builds left,
    /// and old inputs if some were [ADDED], by this or an earlier build. Another build that
    /// starts now does it later.
    fn tidy(&self) -> io::Result<()> {
        let old = self.temporary()?;
        {
            let Some(gate) = self.try_lock("gate", false)? else {
                return Ok(());
            };
            let Some(_running) = self.try_lock("running", false)? else {
                return Ok(());
            };
            self.still_holds("gate", &gate)?;
            let pool = self.at("pool");
            match self.found()? {
                Found::Pool => {
                    self.put_away(&old)?;
                    self.remove_left(&pool, &old)?;
                }
                // A build that was alone has put it away. Nobody uses it without `running`.
                Found::Nothing if pool.try_exists()? => (),
                _ => return Ok(()),
            }
            let added = self.at(ADDED);
            if added.try_exists()? {
                self.evict(&pool, &old)?;
                fs::remove_file(added)?;
            }
        }
        // Without the locks, as this can take a while.
        drop(old);
        Ok(())
    }

    /// Remove what builds left whose jdix was killed. The caller has all locks.
    fn remove_left(&self, pool: &Path, old: &Temporary) -> io::Result<()> {
        let names = |directory: &Path| -> io::Result<BTreeSet<_>> {
            let entries = fs::read_dir(directory)?;
            entries.map(|entry| Ok(entry?.file_name())).collect()
        };
        let records = self.at("records");
        let (there, recorded) = (names(pool)?, names(&records)?);
        for name in there.difference(&recorded) {
            self.discard(&pool.join(name), old)?;
        }
        for name in recorded.difference(&there) {
            self.discard(&records.join(name), old)?;
        }
        for entry in fs::read_dir(self.at("builds"))? {
            let path = entry?.path();
            let names = Names::parse(&fs::read_to_string(path.join(NAMES)).unwrap_or_default());
            let mut left = self.left(&path);
            left.others = self.named(names.outputs.iter());
            if !left.others.is_empty() {
                // If it stays, another build of the same derivation says why.
                let _ = self.remove_build(&left);
            }
        }
        for entry in fs::read_dir(&self.config.state)? {
            let entry = entry?;
            let new = entry.file_name().to_string_lossy().starts_with("new-");
            if new && age(&entry.metadata()?) > ABANDONED {
                let lock = fs::File::open(entry.path()).and_then(FileLock::try_exclusive);
                if lock.is_ok() {
                    self.discard(&entry.path(), old)?;
                }
            }
        }
        Ok(())
    }

    /// The outputs `names` as a builder knew them, without what follows the hash: a `+`
    /// there would be special to `pgrep`.
    fn named<'n>(&self, names: impl Iterator<Item = &'n String>) -> Vec<PathBuf> {
        let hashes = names.filter_map(|name| name.get(..32));
        hashes
            .flat_map(|hash| [self.config.store.join(hash), self.physical.join(hash)])
            .collect()
    }

    /// Remove the directories of a build that did not finish, if none of its processes
    /// can still run. The caller has `gate` and has seen that the build isn't running.
    fn remove_build(&self, left: &Left) -> Result<bool, BuildError> {
        if left.build.is_none() || !stale(left, self.uid)? {
            return Ok(false);
        }
        if let (Some(build), Some(id)) = (&left.build, left.identity) {
            let removing = left.removing.as_deref();
            remove_created(&left.physical, build, removing, id, self.uid)?;
        }
        remove_tree(&left.physical)?;
        Ok(true)
    }

    fn evict(&self, pool: &Path, old: &Temporary) -> io::Result<()> {
        let mut records = BTreeMap::new();
        for entry in fs::read_dir(self.at("records"))? {
            let entry = entry?;
            records.insert(entry.file_name(), age(&entry.metadata()?));
        }
        let mut kept = Vec::new();
        for entry in fs::read_dir(pool)? {
            let entry = entry?;
            let record = self.at("records").join(entry.file_name());
            let size = StorePool::recorded_size(&record);
            match (records.remove(&entry.file_name()), size) {
                (Some(age), Some(size)) if age <= self.config.age => {
                    kept.push((age, size, entry.path(), record));
                }
                _ => {
                    self.discard(&entry.path(), old)?;
                    self.discard(&record, old)?;
                }
            }
        }
        kept.sort();
        let mut total = 0;
        for (_, size, path, record) in kept {
            total += size;
            if total > self.config.size {
                self.discard(&path, old)?;
                self.discard(&record, old)?;
            }
        }
        Ok(())
    }
}

/// How long ago something was modified.
fn age(meta: &fs::Metadata) -> Duration {
    let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    modified.elapsed().unwrap_or_default()
}

/// A private directory in that of [State], removed with all that is in it. It is locked
/// until then.
struct Temporary(PathBuf, Option<FileLock>);

impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = remove_tree(&self.0);
    }
}

/// Fail if `lock` is no longer on what is at `path`, below the directory `state`.
fn still_leads_to(path: &Path, lock: &FileLock, state: &Path) -> io::Result<()> {
    let held = lock.file().metadata()?;
    match path.symlink_metadata() {
        Ok(there) if (there.dev(), there.ino()) == (held.dev(), held.ino()) => Ok(()),
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Err(io::Error::other(format!(
            "{} was removed or replaced while a build used it. Only delete {} while no \
             build runs. Restart the Mac, then build again.",
            path.display(),
            state.display()
        ))),
    }
}

fn mark(path: &Path, name: &str, value: &[u8]) -> io::Result<()> {
    rustix::fs::setxattr(path, name, value, rustix::fs::XattrFlags::empty())
        .map_err(io::Error::from)
}

/// The [Identity] of a directory, as text.
fn identity(path: &Path) -> io::Result<Option<String>> {
    match rustix::fs::lstat(path) {
        Ok(stat) => Ok(Some(Identity::of(&stat).to_string())),
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// See [State].
const MADE: &str = "made";
const PLACED: &str = "placed";
const ADDED: &str = "added";

/// In the directory of a build: its [Names].
const NAMES: &str = "names";

/// The base names of a build's outputs and inputs.
#[derive(Debug, Default, PartialEq)]
struct Names {
    outputs: Vec<String>,
    inputs: Vec<String>,
}

impl Names {
    fn text(plan: &StorePlan) -> String {
        let outputs = plan.outputs.values().map(|name| format!("out {name}\n"));
        let inputs = plan.closure.keys().map(|name| format!("in {name}\n"));
        outputs.chain(inputs).collect()
    }

    fn parse(text: &str) -> Self {
        let mut names = Self::default();
        for line in text.lines() {
            match line.split_once(' ') {
                Some(("out", name)) => names.outputs.push(name.to_owned()),
                Some(("in", name)) => names.inputs.push(name.to_owned()),
                _ => (),
            }
        }
        names
    }
}

/// The private directory of a build that is alone, before it is at its place.
struct Private {
    /// Holds `store` and `records`.
    beside: Temporary,
    inputs: StorePool,
}

/// The place of one build in the store directory, until it is dropped.
pub(super) struct Place<'a> {
    plan: &'a StorePlan,
    state: State,
    /// Its directory in `builds`, with the same records as a private store directory of
    /// [StorePlan::reserve], and locked in the same way.
    pub(super) records: PathBuf,
    /// The name of the build directory to create.
    pub(super) build: String,
    /// None if the inputs are shared.
    private: Option<Private>,
    inputs: StorePool,
    locks: Option<[FileLock; 2]>,
}

impl<'a> Place<'a> {
    /// None if the path of the store directory is not free for this user, or if the build
    /// is [apart] or sharing is turned off. It then uses one of its own, see [StorePlan::reserve].
    pub(super) fn take(plan: &'a StorePlan) -> Result<Option<Self>, BuildError> {
        let Some(config) = Config::of(plan) else {
            return Ok(None);
        };
        // Before anything of the state is touched.
        if !config.share || config.session.is_none() {
            return Ok(None);
        }
        let Some(state) = State::open(config.clone())? else {
            return Ok(None);
        };
        if apart(plan, &state.physical) {
            return Ok(None);
        }
        let mut waiting = Waiting::default();
        let mut altered = BTreeSet::new();
        for _ in 0..config.rounds {
            stop::check()?;
            let place = Self::enter(plan, &config, None, &altered, &mut waiting)?;
            let Some(place) = place else {
                return Ok(None);
            };
            match place.provide(&mut waiting) {
                Ok(failed) if failed.is_empty() => return Ok(Some(place)),
                Ok(failed) => altered = failed,
                // Private copies may still work, and have an error of their own if not.
                Err(_) => break,
            }
        }
        stop::check()?;
        // Copied before it waits for the others to end.
        let beside = state.temporary()?;
        let [store, records] = ["store", "records"].map(|name| beside.0.join(name));
        for directory in [&store, &records] {
            fs::DirBuilder::new().mode(0o700).create(directory)?;
        }
        let inputs = pool(plan, &state, &records)?;
        inputs.fill(&store)?;
        mark(&store, KIND, PRIVATE)?;
        let private = Private { beside, inputs };
        Self::enter(plan, &config, Some(private), &BTreeSet::new(), &mut waiting)
    }

    /// Wait until this build can start, and claim its names. Remove the inputs `altered`,
    /// but not those that another build has replaced by then.
    fn enter(
        plan: &'a StorePlan,
        config: &Config,
        private: Option<Private>,
        altered: &BTreeSet<String>,
        waiting: &mut Waiting,
    ) -> Result<Option<Self>, BuildError> {
        let Some(state) = State::open(config.clone())? else {
            return Ok(None);
        };
        let alone = private.is_some();
        let own = super::super::log::display_name(plan.outputs.values().map(String::as_str));
        let (begun, mut pause) = (Instant::now(), Duration::ZERO);
        loop {
            let gate = state.lock("gate", false, waiting, "another build to start")?;
            state.renew(&gate, waiting)?;
            let exposed = match alone {
                true => BTreeSet::new(),
                false => state.exposed(plan)?,
            };
            let wanted = state.missing_of(plan, &exposed)?;
            let apart = !wanted.is_empty();
            let what = match (alone, apart) {
                (true, _) => format!("all other builds, as {own} can't share its store directory"),
                (_, true) => format!("all other builds, to copy an input of {own} safely"),
                _ => "a build that can't share its store directory".to_owned(),
            };
            let mut running = if (alone || apart) && begun.elapsed() < config.patience {
                let Some(running) = state.try_lock("running", false)? else {
                    drop(gate);
                    // The others need `gate`, too.
                    waiting.pause = pause;
                    waiting.pause(&what)?;
                    pause = waiting.pause;
                    continue;
                };
                running
            } else {
                state.lock("running", !alone && !apart, waiting, &what)?
            };
            // Or this has the old one and another build the new one.
            state.still_holds("gate", &gate)?;
            // Another build with the same inputs can have replaced them while this one waited.
            // It uses them now, so waiting for it would be for nothing.
            let altered = altered
                .iter()
                .map(|name| format!("{STORE}{name}"))
                .collect();
            let altered: BTreeSet<String> = (state.missing_of(plan, &altered)?.iter())
                .filter_map(|path| path.strip_prefix(STORE).map(str::to_owned))
                .collect();
            if let Some(name) = state.conflict(plan, &altered)? {
                drop((running, gate));
                waiting.pause(&format!("another build that makes or uses {STORE}{name}"))?;
                continue;
            }
            if !state.arrange(alone || apart)? {
                return Ok(None);
            }
            if apart {
                // What fails is missing in [Self::provide], too.
                let _ = state.add_apart(plan, &wanted);
                if !state.arrange(false)? {
                    return Ok(None);
                }
                // Nobody takes it in between without `gate`.
                drop(running);
                running = state.lock("running", true, waiting, &what)?;
                state.still_holds("gate", &gate)?;
            }
            let old = state.temporary()?;
            if !alone {
                // Nobody uses them: see [State::conflict]. The exposed ones are right by now,
                // or go when they are added again.
                let exposed = |name: &&String| exposed.contains(&format!("{STORE}{name}"));
                let altered = altered.iter().filter(|name| !exposed(name));
                for name in plan.outputs.values().chain(altered) {
                    state.discard(&state.physical.join(name), &old)?;
                    state.discard(&state.at("records").join(name), &old)?;
                }
            }
            let inputs = match &private {
                Some(private) => private.inputs.clone(),
                None => pool(plan, &state, &state.at("records"))?,
            };
            let Some((records, build, lock)) = Self::claim(plan, &state)? else {
                drop((running, gate));
                waiting.pause("another build of the same derivation to end")?;
                continue;
            };
            let place = Self {
                plan,
                state,
                records,
                build,
                private,
                inputs,
                locks: Some([lock, running]),
            };
            if let Some(private) = &place.private
                && !place.state.place(&private.beside.0.join("store"))?
            {
                return Ok(None);
            }
            drop(gate);
            waiting.over();
            return Ok(Some(place));
        }
    }

    /// Make this build's directory in `builds`, named after its first output. One that is
    /// there is of a build that did not finish, as those that run are a
    /// [State::conflict]: its builder may still run and write to the same names, so
    /// remove it only if that is ruled out, as [StorePlan::reserve] does. None if a build
    /// is just removing it.
    fn claim(
        plan: &StorePlan,
        state: &State,
    ) -> Result<Option<(PathBuf, String, FileLock)>, BuildError> {
        let first = plan.outputs.values().next();
        let first = first.ok_or_else(|| Invalid("no outputs".into()))?;
        let path = state.at("builds").join(first);
        if path.symlink_metadata().is_ok() {
            let _lock = match fs::File::open(&path).and_then(FileLock::try_exclusive) {
                Err(e)
                    if [io::ErrorKind::WouldBlock, io::ErrorKind::NotFound].contains(&e.kind()) =>
                {
                    return Ok(None);
                }
                lock => lock?,
            };
            let mut left = state.left(&path);
            left.others = state.named(plan.outputs.values());
            if !state.remove_build(&left)? {
                return Err(Invalid(left.refusal()));
            }
        }
        let build = plan.build_name()?;
        let mut new = state.temporary()?;
        mark(&new.0, MARKER, VERSION)?;
        mark(&new.0, BUILD_MARKER, build.as_bytes())?;
        mark(&new.0, super::STATE, PENDING)?;
        fs::write(new.0.join(NAMES), Names::text(plan))?;
        for name in plan.outputs.values() {
            // Before the builder can start, and for as long as a process of it can run.
            fs::write(state.at(MADE).join(name), "")?;
        }
        fs::rename(&new.0, &path)?;
        let lock = new.1.take();
        let lock = lock.ok_or_else(|| Invalid("no lock".into()))?;
        Ok(Some((path, build, lock)))
    }

    /// Add the inputs that are missing. Returns the names of those that this may not add
    /// now: some are there but not as they were recorded and have to go first, and
    /// others are for [State::add_apart].
    fn provide(&self, waiting: &mut Waiting) -> io::Result<BTreeSet<String>> {
        let names = |paths: BTreeSet<String>| -> BTreeSet<String> {
            let names = paths.iter().filter_map(|path| path.strip_prefix(STORE));
            names.map(str::to_owned).collect()
        };
        let there = |names: &BTreeSet<String>| -> BTreeSet<String> {
            let path = |name: &&String| self.state.physical.join(name);
            let there = names
                .iter()
                .filter(|name| path(name).symlink_metadata().is_ok());
            there.cloned().collect()
        };
        let mut missing = self.inputs.missing()?;
        let mut altered = BTreeSet::new();
        if !missing.is_empty() {
            let what = "another build to copy its inputs";
            let _adding = self.state.lock("adding", false, waiting, what)?;
            self.is_known()?;
            // Another build may have added them.
            missing = self.inputs.missing()?;
            let exposed = &self.state.exposed(self.plan)? & &missing;
            altered = &there(&names(missing.clone())) | &names(exposed);
            if altered.is_empty() && !missing.is_empty() {
                let stage = self.state.temporary()?;
                fs::write(self.state.at(ADDED), "")?;
                altered = names(self.inputs.add(&missing, &stage.0)?);
            }
        }
        // For [State::evict].
        let now = SystemTime::now();
        for name in self.plan.closure.keys() {
            if let Ok(record) = fs::File::open(self.state.at("records").join(name)) {
                let _ = record.set_modified(now);
            }
        }
        Ok(altered)
    }

    pub(super) fn store(&self) -> &Path {
        &self.state.config.store
    }

    pub(super) fn physical(&self) -> &Path {
        &self.state.physical
    }

    pub(super) fn shared(&self) -> bool {
        self.private.is_none()
    }

    /// Fail if other builds no longer see that this one runs, or its names.
    pub(super) fn is_known(&self) -> io::Result<()> {
        match &self.locks {
            Some(locks) => self.sees(locks),
            None => Ok(()),
        }
    }

    fn sees(&self, [records, running]: &[FileLock; 2]) -> io::Result<()> {
        self.state.still_holds("running", running)?;
        still_leads_to(&self.records, records, &self.state.config.state)
    }

    /// Fail if an input is not what it was when the build started. The caller has moved
    /// the outputs out of reach of all processes of the build.
    pub(super) fn check(&self) -> Result<(), BuildError> {
        self.is_known()?;
        match self.inputs.changed()?.first() {
            None => Ok(()),
            Some(path) => Err(Invalid(format!(
                "{path} changed while this build used it, so its result is not kept. A process \
                 that an earlier build of that path left running can do this. Find and stop it, \
                 then build again."
            ))),
        }
    }

    /// Remove what the build left in the store directory, and let others go on. None of
    /// that says anything about the build's result, and what stays because of an error is
    /// never used: the next build removes it, or fails if it needs that path itself.
    fn close(&mut self) {
        let Some(locks) = self.locks.take() else {
            return;
        };
        // Otherwise what is there can be another build's. The next one removes the rest.
        let known = self.sees(&locks).is_ok();
        let [lock, running] = locks;
        // Removed after the locks are free, as that can take a while.
        let old = self.state.temporary();
        if known && self.shared() {
            for name in self.plan.outputs.values() {
                let _ = remove_tree(&self.state.physical.join(name));
            }
        } else if known && let (Ok(Found::Private), Ok(old)) = (self.state.found(), &old) {
            let _ = self.state.discard(&self.state.physical, old);
        }
        if known {
            let _ = remove_tree(&self.records);
        }
        drop(lock);
        drop(running);
        let _ = self.state.tidy();
    }
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        self.close();
    }
}

fn pool(plan: &StorePlan, state: &State, records: &Path) -> io::Result<StorePool> {
    let objects = plan.closure.values().map(|object| {
        let source = jdix_relocate::StoreObject {
            store_path: object.store_path.clone(),
            nar_hash: object.nar_hash.clone(),
        };
        SharedObject::new(source, object.path.clone(), object.references.clone())
    });
    StorePool::new(
        &state.config.store,
        &state.physical,
        records,
        objects.collect(),
    )
}

/// Looks in a build log for a sign that the builder could not list the store directory
/// that it shares.
pub(super) struct Refused {
    /// The end of the last line.
    line: Vec<u8>,
    directory: Vec<u8>,
    pub(super) seen: bool,
}

impl Refused {
    pub(super) fn new(store: &Path) -> Self {
        let directory = store.as_os_str().as_encoded_bytes().to_vec();
        Self {
            line: Vec::new(),
            directory,
            seen: false,
        }
    }

    pub(super) fn read(&mut self, bytes: &[u8]) {
        for part in bytes.split_inclusive(|&byte| byte == b'\n') {
            let room = 4096_usize.saturating_sub(self.line.len());
            self.line.extend_from_slice(&part[..part.len().min(room)]);
            if part.ends_with(b"\n") {
                self.end();
            }
        }
    }

    /// The message names the directory itself, not something in it.
    pub(super) fn end(&mut self) {
        let has = |text: &[u8]| self.line.windows(text.len()).position(|part| part == text);
        self.seen |= has(b"peration not permitted").is_some()
            && has(&self.directory).is_some_and(|at| {
                let rest = self.line[at + self.directory.len()..].strip_prefix(b"/");
                rest.is_none_or(|rest| !rest.first().is_some_and(u8::is_ascii_alphanumeric))
            });
        self.line.clear();
    }
}
