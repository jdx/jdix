//! Cache captured development-shell environments bound to the slot fill they
//! name.
//!
//! A captured [DevShellEnv] embeds concrete host paths pointing into a reused
//! input slot (a short relocation directory on macOS, or host-visible relocated
//! copies on Linux). Keying a capture only by `flake.lock`, the derivation and
//! the trust decision would let a cached record outlive the slot fill it was
//! captured over: if the slot is later emptied or refilled with another shell,
//! applying the old record would point at missing paths or another shell's
//! inputs.
//!
//! [CaptureCache] couples each cached record to a random 128-bit [FillId]
//! written beside the slot when it is filled, and guards every read and write
//! with a `flock(2)` lock on that slot:
//!
//! - Filling or emptying a slot holds the slot's **exclusive** lock. Emptying
//!   removes the fill identity first, invalidates every cached record bound to
//!   that slot, drops its relocation fingerprint, and removes the slot tree.
//! - [CaptureCache::lookup] never fills or modifies a slot (suitable for shell
//!   activation / `hook-env`). It takes the slot's **shared** lock, verifies
//!   that the slot still holds the exact [FillId] recorded in the cache entry
//!   and that its directory is populated, and returns a [CachedCapture] holding
//!   that shared lock. Any mismatch, missing slot, or damaged record is a miss.
//! - [CaptureCache::capture_or_load] reuses a matching cached capture under the
//!   shared lock, or acquires the exclusive lock to verify or refill the slot,
//!   record a fresh [FillId] and capture, downgrade to a shared lock, and
//!   re-verify the [FillId] under that shared lock before returning.
//! - [SlotLock::keep_across_exec] clears `FD_CLOEXEC` and hands over the locked
//!   file without unlocking it, so callers such as `--flake` keep the shared
//!   lock held across `exec` until the launched process exits.

use crate::{BuildError, DevShellEnv, DevShellPlan};
use rustix::io::{FdFlags, fcntl_setfd};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::marker::PhantomData;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

// 2: captures have `NIX_LDFLAGS`, and no `NIX_ENFORCE_PURITY` from stdenv. A
// record from before is a miss, so the shell is captured again over its inputs.
// 3: the hook names the relocated inputs, as the variables do.
const FORMAT: u32 = 3;
const DOMAIN: &[u8] = b"jdix-capture-cache-v1\0";
const MAX_RECORD: u64 = 16 << 20;
const FILL_BYTES: usize = 16;
const FINGERPRINT_PREFIX: &str = ".mise-pkg-fingerprint-";
const MAX_DOWNGRADE_RETRIES: usize = 8;

type FileId = (u64, u64);

thread_local! {
    // Track lock files currently held by this thread so an exclusive lock
    // request on a slot this thread already holds fails fast instead of
    // self-deadlocking on flock(2).
    static HELD_SLOTS: RefCell<HashMap<FileId, usize>> = RefCell::new(HashMap::new());
}

fn file_id(file: &File) -> io::Result<FileId> {
    let meta = file.metadata()?;
    Ok((meta.dev(), meta.ino()))
}

fn mark_held(id: FileId) {
    HELD_SLOTS.with(|held| {
        *held.borrow_mut().entry(id).or_insert(0) += 1;
    });
}

fn unmark_held(id: FileId) {
    HELD_SLOTS.with(|held| {
        let mut map = held.borrow_mut();
        if let Some(count) = map.get_mut(&id) {
            *count -= 1;
            if *count == 0 {
                map.remove(&id);
            }
        }
    });
}

fn is_held_by_current_thread(id: FileId) -> bool {
    HELD_SLOTS.with(|held| held.borrow().contains_key(&id))
}

/// What selects a cached dev-shell environment capture.
///
/// Pass the same values to [CaptureCache::lookup] and
/// [CaptureCache::capture_or_load]. The cache binds the recorded environment
/// to these inputs and to the slot [FillId] it was captured over.
#[derive(Clone, Copy, Debug)]
pub struct CaptureKey<'a> {
    /// Identity of `flake.lock` (for example its contents or SHA-256 digest).
    pub flake_lock: &'a [u8],
    /// Derivation path or identity of the development shell.
    pub derivation: &'a str,
    /// Trust decision or grant identity that authorized this capture.
    pub trust: &'a [u8],
    /// Any additional caller-defined discriminator (format, hook mode, etc.).
    pub salt: &'a [u8],
}

impl CaptureKey<'_> {
    fn digest(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(DOMAIN);
        for field in [
            self.flake_lock,
            self.derivation.as_bytes(),
            self.trust,
            self.salt,
        ] {
            hasher.update((field.len() as u64).to_le_bytes());
            hasher.update(field);
        }
        hex::encode(hasher.finalize())
    }
}

/// The generation identity of a single population of a reused input slot.
///
/// Written atomically after a slot is filled and removed before the slot is
/// emptied or refilled, so a cached capture recorded over one fill can never
/// match a later fill of the same slot path.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct FillId(String);

impl FillId {
    /// Generate a fresh random 128-bit fill identity.
    fn generate() -> io::Result<Self> {
        let mut bytes = [0u8; FILL_BYTES];
        File::open("/dev/urandom")?.read_exact(&mut bytes)?;
        Ok(Self(hex::encode(bytes)))
    }

    /// The lowercase hex representation of this fill identity.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.len() == FILL_BYTES * 2
            && trimmed
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            Some(Self(trimmed.to_owned()))
        } else {
            None
        }
    }
}

/// Outcome of a capture callback passed to [CaptureCache::capture_with].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CaptureAttempt {
    /// The slot matched (or was populated) and produced this environment.
    Captured(DevShellEnv),
    /// The populated slot held different inputs; empty it and retry once.
    SlotMismatch,
}

/// A held shared `flock(2)` lock on a reused input slot.
///
/// Dropping this guard explicitly unlocks the file description (like
/// [jdix_core::FileLock]) so concurrent forks cannot accidentally keep the
/// slot locked. Call [Self::keep_across_exec] before `exec` when the replaced
/// process image must keep holding the shared lock until it exits.
///
/// Like [std::sync::MutexGuard], this guard is `!Send` so thread-local lock
/// tracking stays exact and same-thread exclusive lock attempts fail fast
/// instead of deadlocking.
#[derive(Debug)]
pub struct SlotLock {
    file: Option<File>,
    id: FileId,
    _not_send: PhantomData<*const ()>,
}

impl SlotLock {
    fn shared(file: File) -> io::Result<Self> {
        let id = file_id(&file)?;
        file.lock_shared()?;
        mark_held(id);
        Ok(Self {
            file: Some(file),
            id,
            _not_send: PhantomData,
        })
    }

    fn exclusive(file: File, slot: &str) -> Result<Self, BuildError> {
        let id = file_id(&file)?;
        if is_held_by_current_thread(id) {
            return Err(BuildError::Invalid(format!(
                "capture slot {slot:?} is already locked by this thread; drop any live \
                 CachedCapture before refilling or emptying it"
            )));
        }
        file.lock()?;
        mark_held(id);
        Ok(Self {
            file: Some(file),
            id,
            _not_send: PhantomData,
        })
    }

    /// Convert an exclusive lock to a shared lock.
    ///
    /// Note that `flock(2)` conversion is not guaranteed to be atomic across
    /// platforms (notably macOS), so callers must re-verify the slot's
    /// [FillId] after calling this.
    fn downgrade_to_shared(&mut self) -> io::Result<()> {
        let file = self
            .file
            .as_ref()
            .ok_or_else(|| io::Error::other("slot lock already consumed"))?;
        file.lock_shared()
    }

    /// Clear `FD_CLOEXEC` and return the underlying locked [File] without
    /// releasing the shared lock, so an `exec`'d process keeps the slot locked
    /// for its lifetime.
    ///
    /// The lock is never released before that process exits, unless it closes
    /// or unlocks the file itself. If the file is passed to a spawned child
    /// instead, the lock can last a little longer than the child: on macOS, a
    /// spawn that fails, such as for each `PATH` directory without the program,
    /// can leave a process that holds a copy until it has exited. So wait for
    /// an exclusive lock, rather than expect it as soon as the child is reaped.
    pub fn keep_across_exec(mut self) -> io::Result<File> {
        let file = self
            .file
            .take()
            .ok_or_else(|| io::Error::other("slot lock already consumed"))?;
        unmark_held(self.id);
        if let Err(err) = fcntl_setfd(&file, FdFlags::empty()) {
            let _ = file.unlock();
            return Err(io::Error::from(err));
        }
        Ok(file)
    }
}

impl Drop for SlotLock {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            let _ = file.unlock();
            unmark_held(self.id);
        }
    }
}

impl AsFd for SlotLock {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.file
            .as_ref()
            .expect("slot lock file present while alive")
            .as_fd()
    }
}

/// A cached development-shell environment bound to a live, locked slot fill.
///
/// The slot's shared lock stays held as long as [Self::lock] is alive (or
/// handed across `exec` via [SlotLock::keep_across_exec]).
#[derive(Debug)]
pub struct CachedCapture {
    /// The captured environment whose paths name [Self::inputs_dir].
    pub env: DevShellEnv,
    /// The slot name holding the inputs.
    pub slot: String,
    /// The fill generation verified under [Self::lock].
    pub fill: FillId,
    /// The canonical host directory containing the relocated inputs.
    pub inputs_dir: PathBuf,
    /// The held shared lock keeping this slot fill live.
    pub lock: SlotLock,
}

#[derive(Serialize, Deserialize)]
struct Record {
    format: u32,
    /// The [jdix_relocate::TRANSFORM_VERSION] that filled the slot. Records
    /// from before this field were filled by 25 or earlier.
    #[serde(default)]
    transform_version: u32,
    key: String,
    slot: String,
    fill: FillId,
    env: DevShellEnv,
}

/// A private directory of reused input slots and slot-bound capture records.
///
/// Layout under `root`:
/// - `l/<slot>/`: reused relocated input directory (short name for relocation)
/// - `l/.lock-<slot>`: `flock(2)` lock file for `<slot>`
/// - `l/.fill-<slot>`: current [FillId] of `<slot>`
/// - `c/<key>.json`: cached capture records
#[derive(Debug, Clone)]
pub struct CaptureCache {
    slots: PathBuf,
    records: PathBuf,
}

impl CaptureCache {
    /// Open or create a private capture cache under `root`.
    ///
    /// `root` and its subdirectories are created with mode `0700` and checked
    /// to be private directories owned by the current user.
    pub fn open(root: &Path) -> io::Result<Self> {
        ensure_private_dir(root)?;
        let root = root.canonicalize()?;
        let slots = root.join("l");
        let records = root.join("c");
        ensure_private_dir(&slots)?;
        ensure_private_dir(&records)?;
        Ok(Self { slots, records })
    }

    /// Return the canonical path of `slot`'s input directory.
    pub fn slot_dir(&self, slot: &str) -> Result<PathBuf, BuildError> {
        validate_slot(slot)?;
        Ok(self.slots.join(slot))
    }

    /// Read the current [FillId] of `slot`, if any, without locking.
    ///
    /// Callers must not use this to authorize applying a cached capture without
    /// holding the slot's shared lock; use [Self::lookup] instead.
    pub fn fill_id(&self, slot: &str) -> Result<Option<FillId>, BuildError> {
        validate_slot(slot)?;
        Ok(self.read_fill(slot))
    }

    /// Look up a cached capture without ever filling or modifying a slot.
    ///
    /// Intended for both warm `--flake` lookups and shell activation
    /// (`hook-env`). Returns `Ok(Some(capture))` only while holding the slot's
    /// shared lock with a matching [FillId] and a populated slot directory.
    /// Any missing, refilled, or emptied slot, or any missing or damaged
    /// record, is a miss. Cache-managed slot directories are assumed not to be
    /// partially modified outside [CaptureCache].
    pub fn lookup(&self, key: CaptureKey<'_>) -> io::Result<Option<CachedCapture>> {
        let key_hex = key.digest();
        let Some(record) = self.read_record(&key_hex) else {
            return Ok(None);
        };
        if validate_slot(&record.slot).is_err() {
            return Ok(None);
        }
        let lock_file = match File::open(self.lock_path(&record.slot)) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        let lock = SlotLock::shared(lock_file)?;
        if !self.slot_matches_locked(&record.slot, &record.fill) {
            return Ok(None);
        }
        let inputs_dir = self.slots.join(&record.slot);
        Ok(Some(CachedCapture {
            env: record.env,
            slot: record.slot,
            fill: record.fill,
            inputs_dir,
            lock,
        }))
    }

    /// Acquire `slot`'s exclusive lock, remove its fill identity, invalidate
    /// every cached capture bound to it, forget its relocation fingerprint, and
    /// empty its input directory.
    ///
    /// Callers must drop any live [CachedCapture] for `slot` held by the same
    /// thread before calling this.
    pub fn empty_slot(&self, slot: &str) -> Result<(), BuildError> {
        validate_slot(slot)?;
        let lock_file = self.open_lock_for_write(slot)?;
        let _guard = SlotLock::exclusive(lock_file, slot)?;
        self.empty_slot_locked(slot)?;
        Ok(())
    }

    /// Return a cached capture for `key` in `slot` under its shared lock, or
    /// fill/verify `slot` using `plan` and record a fresh capture bound to the
    /// slot's fill identity.
    #[cfg(target_os = "linux")]
    pub fn capture_or_load(
        &self,
        slot: &str,
        key: CaptureKey<'_>,
        plan: &DevShellPlan,
    ) -> Result<CachedCapture, BuildError> {
        self.capture_with(slot, key, |inputs| {
            crate::check_sandbox()?;
            if dir_has_entries(inputs) && plan.verify_reused_inputs(inputs).is_err() {
                return Ok(CaptureAttempt::SlotMismatch);
            }
            Ok(CaptureAttempt::Captured(plan.capture_env_reused(inputs)?))
        })
    }

    /// Return a cached capture for `key` in `slot` under its shared lock, or
    /// fill/verify `slot` using `plan` and `scratch` and record a fresh capture
    /// bound to the slot's fill identity.
    #[cfg(target_os = "macos")]
    pub fn capture_or_load(
        &self,
        slot: &str,
        key: CaptureKey<'_>,
        plan: &DevShellPlan,
        scratch: &Path,
    ) -> Result<CachedCapture, BuildError> {
        self.capture_with(slot, key, |inputs| {
            crate::check_sandbox()?;
            if dir_has_entries(inputs) && plan.verify_reused_inputs(inputs).is_err() {
                return Ok(CaptureAttempt::SlotMismatch);
            }
            Ok(CaptureAttempt::Captured(
                plan.capture_env_reused(inputs, scratch)?,
            ))
        })
    }

    /// Like [Self::capture_or_load], using a caller-provided capture callback
    /// over the slot's input directory.
    ///
    /// On a cache miss, the exclusive slot lock is held while `capture` runs.
    /// If the slot is already populated and `capture` returns
    /// [CaptureAttempt::SlotMismatch], the slot is emptied — invalidating its
    /// old fill identity and cached records — and `capture` is retried once on
    /// the empty slot. Any other error leaves a verified slot intact. Before
    /// returning, the exclusive lock is downgraded to a shared lock and the
    /// slot's [FillId] is re-verified under that shared lock (retrying if a
    /// concurrent writer changed the slot during downgrade).
    ///
    /// Callers must drop any live [CachedCapture] for `slot` held by the same
    /// thread before calling this.
    pub fn capture_with<F>(
        &self,
        slot: &str,
        key: CaptureKey<'_>,
        mut capture: F,
    ) -> Result<CachedCapture, BuildError>
    where
        F: FnMut(&Path) -> Result<CaptureAttempt, BuildError>,
    {
        validate_slot(slot)?;
        let key_hex = key.digest();
        let inputs_dir = self.slots.join(slot);

        for _ in 0..MAX_DOWNGRADE_RETRIES {
            if let Some(hit) = self.lookup(key)?
                && hit.slot == slot
            {
                return Ok(hit);
            }

            let lock_file = self.open_lock_for_write(slot)?;
            let mut lock = SlotLock::exclusive(lock_file, slot)?;

            // Re-check under the exclusive lock in case another writer just
            // filled and recorded this exact key while we waited.
            if let Some(record) = self.read_record(&key_hex)
                && record.slot == slot
                && self.slot_matches_locked(slot, &record.fill)
            {
                lock.downgrade_to_shared()?;
                if self.slot_matches_locked(slot, &record.fill) {
                    return Ok(CachedCapture {
                        env: record.env,
                        slot: record.slot,
                        fill: record.fill,
                        inputs_dir,
                        lock,
                    });
                }
                continue;
            }

            let populated = dir_has_entries(&inputs_dir);
            let (env, fill) = if populated {
                match capture(&inputs_dir)? {
                    CaptureAttempt::Captured(env) => {
                        let fill = match self.read_fill(slot) {
                            Some(existing) => existing,
                            None => {
                                let fresh = FillId::generate()?;
                                self.write_fill_locked(slot, &fresh)?;
                                fresh
                            }
                        };
                        (env, fill)
                    }
                    CaptureAttempt::SlotMismatch => {
                        self.empty_slot_locked(slot)?;
                        ensure_private_dir(&inputs_dir)?;
                        let env = capture_into_empty(&inputs_dir, &mut capture)?;
                        let fill = FillId::generate()?;
                        self.write_fill_locked(slot, &fill)?;
                        (env, fill)
                    }
                }
            } else {
                self.empty_slot_locked(slot)?;
                ensure_private_dir(&inputs_dir)?;
                let env = capture_into_empty(&inputs_dir, &mut capture)?;
                let fill = FillId::generate()?;
                self.write_fill_locked(slot, &fill)?;
                (env, fill)
            };

            let record = Record {
                format: FORMAT,
                transform_version: jdix_relocate::TRANSFORM_VERSION,
                key: key_hex.clone(),
                slot: slot.to_owned(),
                fill: fill.clone(),
                env: env.clone(),
            };
            self.write_record(&key_hex, &record)?;

            // flock(2) downgrade from exclusive to shared is not guaranteed to
            // be atomic (notably on macOS), so re-verify the slot fill while
            // holding the shared lock before returning it.
            lock.downgrade_to_shared()?;
            if self.slot_matches_locked(slot, &fill) {
                return Ok(CachedCapture {
                    env,
                    slot: slot.to_owned(),
                    fill,
                    inputs_dir,
                    lock,
                });
            }
        }

        Err(BuildError::Io(io::Error::other(format!(
            "capture slot {slot:?} changed concurrently during lock downgrade"
        ))))
    }

    fn lock_path(&self, slot: &str) -> PathBuf {
        self.slots.join(format!(".lock-{slot}"))
    }

    fn fill_path(&self, slot: &str) -> PathBuf {
        self.slots.join(format!(".fill-{slot}"))
    }

    fn fingerprint_path(&self, slot: &str) -> PathBuf {
        self.slots.join(format!("{FINGERPRINT_PREFIX}{slot}"))
    }

    fn record_path(&self, key_hex: &str) -> PathBuf {
        self.records.join(format!("{key_hex}.json"))
    }

    fn open_lock_for_write(&self, slot: &str) -> io::Result<File> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(self.lock_path(slot))
    }

    fn read_fill(&self, slot: &str) -> Option<FillId> {
        let raw = fs::read_to_string(self.fill_path(slot)).ok()?;
        FillId::parse(&raw)
    }

    fn write_fill_locked(&self, slot: &str, fill: &FillId) -> io::Result<()> {
        write_atomic(&self.slots, &self.fill_path(slot), fill.as_str().as_bytes())
    }

    fn slot_matches_locked(&self, slot: &str, expected: &FillId) -> bool {
        self.read_fill(slot).as_ref() == Some(expected) && dir_has_entries(&self.slots.join(slot))
    }

    fn empty_slot_locked(&self, slot: &str) -> io::Result<()> {
        // Remove the fill identity first so no reader can match an old record
        // even if emptying is interrupted halfway through.
        remove_if_exists(&self.fill_path(slot))?;
        self.invalidate_slot_records(slot)?;
        jdix_relocate::forget_fingerprint(&self.fingerprint_path(slot));
        let slot_dir = self.slots.join(slot);
        match jdix_relocate::remove_tree(&slot_dir) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }

    fn invalidate_slot_records(&self, slot: &str) -> io::Result<()> {
        let entries = match fs::read_dir(&self.records) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            };
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Some(record) = read_record_file(&path) else {
                continue;
            };
            if record.slot == slot {
                remove_if_exists(&path)?;
            }
        }
        Ok(())
    }

    fn read_record(&self, key_hex: &str) -> Option<Record> {
        let record = read_record_file(&self.record_path(key_hex))?;
        if record.format != FORMAT
            || record.transform_version != jdix_relocate::TRANSFORM_VERSION
            || record.key != key_hex
        {
            return None;
        }
        Some(record)
    }

    fn write_record(&self, key_hex: &str, record: &Record) -> io::Result<()> {
        let bytes = serde_json::to_vec(record)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        if bytes.len() as u64 > MAX_RECORD {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "captured environment record is too large ({} bytes)",
                    bytes.len()
                ),
            ));
        }
        write_atomic(&self.records, &self.record_path(key_hex), &bytes)
    }
}

fn capture_into_empty<F>(inputs_dir: &Path, capture: &mut F) -> Result<DevShellEnv, BuildError>
where
    F: FnMut(&Path) -> Result<CaptureAttempt, BuildError>,
{
    match capture(inputs_dir)? {
        CaptureAttempt::Captured(env) => Ok(env),
        CaptureAttempt::SlotMismatch => Err(BuildError::Invalid(format!(
            "capture callback reported slot mismatch on empty slot {}",
            inputs_dir.display()
        ))),
    }
}

fn read_record_file(path: &Path) -> Option<Record> {
    let file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_RECORD {
        return None;
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_RECORD + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_RECORD {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn write_atomic(dir: &Path, target: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut tmp = tempfile::Builder::new()
        .prefix(".tmp-")
        .permissions(fs::Permissions::from_mode(0o600))
        .tempfile_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(target).map_err(|err| err.error)?;
    Ok(())
}

fn remove_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn dir_has_entries(path: &Path) -> bool {
    fs::read_dir(path)
        .ok()
        .and_then(|mut entries| entries.next())
        .is_some()
}

fn ensure_private_dir(path: &Path) -> io::Result<()> {
    match fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
    {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }
    let meta = path.symlink_metadata()?;
    let uid = rustix::process::getuid().as_raw();
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "expected a private (0700) directory owned by the current user at {}",
                path.display()
            ),
        ));
    }
    Ok(())
}

fn validate_slot(slot: &str) -> Result<(), BuildError> {
    if slot.is_empty()
        || slot.starts_with('.')
        || slot.starts_with('@')
        || !slot
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(BuildError::Invalid(format!(
            "invalid capture slot name: {slot:?}"
        )));
    }
    Ok(())
}
