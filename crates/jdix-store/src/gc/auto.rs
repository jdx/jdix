//! Opportunistic, non-blocking automatic garbage collection for private stores.
//!
//! Provides [AutoGcPolicy] and [AutoGcReport] on all platforms. On Linux and
//! macOS, [Registry::auto_reclaim] wraps [Registry::reclaim] with throttling
//! (`store-gc.last` in the store's sidecar state directory), `statvfs`-based
//! `min_free`/`max_free` disk-pressure overrides, and silent `WouldBlock`
//! skipping, while [auto_collect_garbage] provides the same policy and
//! non-blocking behavior for plain private stores without a [Registry].

#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::{Registry, Root};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::{
    Client, metadata,
    store::{self, StoreLock, state_directory},
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use rustix::fs::{Mode, OFlags, open};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::collections::{BTreeMap, BTreeSet};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::fs::{self, File};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::io::{self, Read, Write};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::path::{Path, PathBuf};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Default minimum seconds between routine automatic store GC checks (24 hours).
pub const DEFAULT_AUTO_GC_INTERVAL_SECS: u64 = 24 * 60 * 60;
/// Default minimum seconds an unreferenced store object is kept before routine
/// automatic GC removes it (7 days).
pub const DEFAULT_AUTO_GC_GRACE_SECS: u64 = 7 * 24 * 60 * 60;
/// Default maximum store objects removed in one routine automatic GC pass.
pub const DEFAULT_AUTO_GC_MAX_DELETIONS: usize = 64;

/// Policy for opportunistic automatic garbage collection of unreferenced
/// private-store objects.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoGcPolicy {
    /// Enable automatic GC. When `false`, automatic GC calls are no-ops.
    pub enabled: bool,
    /// Minimum seconds between routine scheduled checks.
    pub interval_secs: u64,
    /// Minimum seconds an unreferenced object is kept before routine
    /// collection removes it.
    pub grace_secs: u64,
    /// When free bytes on the store filesystem drop below this threshold,
    /// collect unreferenced objects immediately (bypassing `interval_secs`
    /// and `grace_secs`) until free space reaches `max_free` or no
    /// unreferenced objects remain (`0` disables the threshold).
    pub min_free: u64,
    /// Target free bytes for a low-space collection triggered by `min_free`.
    /// When `0` or `<= min_free`, frees until available space reaches
    /// `min_free`.
    pub max_free: u64,
    /// Maximum objects to remove in a single routine pass so opportunistic
    /// collection stays bounded (during `min_free` pressure, each batch is
    /// still bounded to `max_deletions.max(1)` per lock acquisition).
    pub max_deletions: usize,
}

impl Default for AutoGcPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_secs: DEFAULT_AUTO_GC_INTERVAL_SECS,
            grace_secs: DEFAULT_AUTO_GC_GRACE_SECS,
            min_free: 0,
            max_free: 0,
            max_deletions: DEFAULT_AUTO_GC_MAX_DELETIONS,
        }
    }
}

/// Summary of one opportunistic automatic store GC pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AutoGcReport {
    /// Number of store objects deleted in this pass.
    pub deleted: usize,
    /// Bytes freed (signed NAR bytes for [Registry::auto_reclaim], or on-disk
    /// tree bytes for [auto_collect_garbage]).
    pub freed_bytes: u64,
    /// True when available disk space was below [AutoGcPolicy::min_free].
    pub triggered_by_low_space: bool,
    /// True when another process held the store lock so GC skipped without
    /// blocking.
    pub skipped_busy: bool,
    /// True when GC was skipped because the policy was disabled or the
    /// throttle interval had not elapsed.
    pub skipped_throttled: bool,
    /// Foreign-owned objects kept unchecked (populated by
    /// [Registry::auto_reclaim]).
    pub foreign: Vec<String>,
    /// Unverifiable objects kept unchecked (populated by
    /// [Registry::auto_reclaim]).
    pub unverifiable: Vec<String>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
const STATE_SUBDIR: &str = "auto-gc-v1";
#[cfg(any(target_os = "linux", target_os = "macos"))]
const STAMP_FILE: &str = "store-gc.last";
#[cfg(any(target_os = "linux", target_os = "macos"))]
const AGES_FILE: &str = "ages";
#[cfg(any(target_os = "linux", target_os = "macos"))]
const MAX_AGES_BYTES: u64 = 4 << 20;

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn auto_gc_dir(store: &Path) -> Option<PathBuf> {
    let state = state_directory(store).ok()?;
    Some(state.join(STATE_SUBDIR))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn ensure_private_dir(path: &Path) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }
    let meta = path.symlink_metadata()?;
    if !meta.is_dir()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & 0o077 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsafe auto-gc state directory",
        ));
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn ensure_auto_gc_dir(store: &Path) -> io::Result<PathBuf> {
    let state = state_directory(store)?;
    ensure_private_dir(&state)?;
    let dir = state.join(STATE_SUBDIR);
    ensure_private_dir(&dir)?;
    Ok(dir)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn last_gc(store: &Path) -> Option<u64> {
    let path = auto_gc_dir(store)?.join(STAMP_FILE);
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() || meta.uid() != rustix::process::geteuid().as_raw() {
        return None;
    }
    meta.modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn record_last_gc(store: &Path, now: u64) {
    let Ok(dir) = ensure_auto_gc_dir(store) else {
        return;
    };
    let path = dir.join(STAMP_FILE);
    if let Ok(file) = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(OFlags::NOFOLLOW.bits() as i32)
        .open(&path)
    {
        let _ = file.set_modified(UNIX_EPOCH + Duration::from_secs(now));
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn is_throttled(store: &Path, policy: &AutoGcPolicy, now: u64) -> bool {
    if policy.interval_secs == 0 {
        return false;
    }
    last_gc(store).is_some_and(|last| last <= now && now - last < policy.interval_secs)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn available_bytes(store: &Path) -> Option<u64> {
    let stat = rustix::fs::statvfs(store).ok()?;
    let block = if stat.f_frsize > 0 {
        stat.f_frsize
    } else {
        stat.f_bsize
    };
    Some(stat.f_bavail.saturating_mul(block))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn low_space_goal(
    store: &Path,
    policy: &AutoGcPolicy,
    available_override: Option<u64>,
) -> Option<u64> {
    if policy.min_free == 0 {
        return None;
    }
    available_override
        .or_else(|| available_bytes(store))
        .filter(|&avail| avail < policy.min_free)
        .map(|_| policy.max_free.max(policy.min_free))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Registry {
    /// Opportunistically reclaim unreferenced objects from this registered
    /// store according to `policy`.
    ///
    /// The hot path checks only `store-gc.last` in the store's sidecar state
    /// directory (and `statvfs` when `policy.min_free > 0`). If another
    /// operation holds the store lock, this skips immediately with
    /// [AutoGcReport::skipped_busy] set to `true` without blocking or failing.
    ///
    /// All registered roots (receipts, pins, active leases, applications,
    /// hard-linked prefixes, foreign/unverifiable trees, and unrecorded local
    /// outputs) plus any caller-supplied `external_roots` are preserved.
    pub fn auto_reclaim<'a>(
        &self,
        client: &Client,
        policy: &AutoGcPolicy,
        external_roots: impl FnMut() -> io::Result<Vec<Root<'a>>>,
    ) -> io::Result<AutoGcReport> {
        self.auto_reclaim_with(client, policy, unix_now(), || None, external_roots)
    }

    pub(crate) fn auto_reclaim_with<'a>(
        &self,
        client: &Client,
        policy: &AutoGcPolicy,
        now: u64,
        mut available_override: impl FnMut() -> Option<u64>,
        mut external_roots: impl FnMut() -> io::Result<Vec<Root<'a>>>,
    ) -> io::Result<AutoGcReport> {
        if !policy.enabled {
            return Ok(AutoGcReport {
                skipped_throttled: true,
                ..AutoGcReport::default()
            });
        }
        let low_space_target = low_space_goal(&self.store, policy, available_override());
        if low_space_target.is_none() && is_throttled(&self.store, policy, now) {
            return Ok(AutoGcReport {
                skipped_throttled: true,
                ..AutoGcReport::default()
            });
        }

        let mut report = AutoGcReport {
            triggered_by_low_space: low_space_target.is_some(),
            ..AutoGcReport::default()
        };

        if let Some(target_free) = low_space_target {
            let batch_limit = policy.max_deletions.max(1);
            let mut foreign = BTreeSet::new();
            let mut unverifiable = BTreeSet::new();
            loop {
                if report.deleted > 0
                    && available_override()
                        .or_else(|| available_bytes(&self.store))
                        .is_some_and(|avail| avail >= target_free)
                {
                    break;
                }
                match self.reclaim(client, now, 0, batch_limit, &mut external_roots) {
                    Ok(reclaimed) => {
                        report.deleted += reclaimed.objects;
                        report.freed_bytes = report.freed_bytes.saturating_add(reclaimed.nar_bytes);
                        foreign.extend(reclaimed.foreign);
                        unverifiable.extend(reclaimed.unverifiable);
                        if reclaimed.objects == 0 {
                            break;
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        report.skipped_busy = true;
                        break;
                    }
                    Err(err) => return Err(err),
                }
            }
            report.foreign = foreign.into_iter().collect();
            report.unverifiable = unverifiable.into_iter().collect();
        } else {
            match self.reclaim(
                client,
                now,
                policy.grace_secs,
                policy.max_deletions,
                external_roots,
            ) {
                Ok(reclaimed) => {
                    report.deleted = reclaimed.objects;
                    report.freed_bytes = reclaimed.nar_bytes;
                    report.foreign = reclaimed.foreign;
                    report.unverifiable = reclaimed.unverifiable;
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    report.skipped_busy = true;
                }
                Err(err) => return Err(err),
            }
        }

        if !report.skipped_busy {
            record_last_gc(&self.store, now);
        }
        Ok(report)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn load_ages(store: &Path) -> BTreeMap<String, u64> {
    let Some(path) = auto_gc_dir(store).map(|d| d.join(AGES_FILE)) else {
        return BTreeMap::new();
    };
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let Ok(fd) = open(&path, flags, Mode::empty()) else {
        return BTreeMap::new();
    };
    let file = File::from(fd);
    let Ok(meta) = file.metadata() else {
        return BTreeMap::new();
    };
    if !meta.is_file()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & 0o077 != 0
        || meta.len() > MAX_AGES_BYTES
    {
        return BTreeMap::new();
    }
    let mut text = String::new();
    if file
        .take(MAX_AGES_BYTES + 1)
        .read_to_string(&mut text)
        .is_err()
        || text.len() as u64 > MAX_AGES_BYTES
    {
        return BTreeMap::new();
    }
    let mut ages = BTreeMap::new();
    for line in text.lines() {
        if let Some((name, ts)) = line.split_once('\t')
            && let Ok(since) = ts.parse::<u64>()
        {
            ages.insert(name.to_owned(), since);
        }
    }
    ages
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn save_ages(store: &Path, ages: &BTreeMap<String, u64>) {
    let Ok(dir) = ensure_auto_gc_dir(store) else {
        return;
    };
    let target = dir.join(AGES_FILE);
    if ages.is_empty() {
        let _ = fs::remove_file(&target);
        return;
    }
    let Ok(mut temp) = tempfile::Builder::new().prefix(".ages-").tempfile_in(&dir) else {
        return;
    };
    for (name, since) in ages {
        if writeln!(temp, "{name}\t{since}").is_err() {
            return;
        }
    }
    let _ = temp.as_file().sync_all();
    let _ = temp.persist(&target);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn tree_size(path: &Path) -> u64 {
    let Ok(meta) = path.symlink_metadata() else {
        return 0;
    };
    if meta.is_symlink() || meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let entry_path = entry.path();
            let Ok(meta) = entry_path.symlink_metadata() else {
                continue;
            };
            if meta.is_dir() {
                stack.push(entry_path);
            } else {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn remove_store_object(path: &Path) -> io::Result<()> {
    let meta = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    if meta.is_dir() {
        let mut stack = vec![path.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
            for entry in fs::read_dir(&dir)? {
                let entry_path = entry?.path();
                if entry_path.symlink_metadata()?.is_dir() {
                    stack.push(entry_path);
                }
            }
        }
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn normalize_root_name(entry: &str) -> Option<&str> {
    let name = entry.strip_prefix(metadata::PREFIX).unwrap_or(entry);
    let full = format!("{}{name}", metadata::PREFIX);
    metadata::path_hash(&full)?;
    Some(name)
}

/// Opportunistically reclaim unreferenced objects from a private store
/// directory that is not managed by a [Registry] (such as a verbatim
/// substitution store).
///
/// The hot path checks only `store-gc.last` in the store's sidecar state
/// directory (and `statvfs` when `policy.min_free > 0`). If another process
/// holds the store lock (or if `live_roots` returns [io::ErrorKind::WouldBlock]),
/// this skips immediately with [AutoGcReport::skipped_busy] set to `true`
/// without blocking.
///
/// `live_roots` is called while holding the exclusive store lock and must
/// return every `/nix/store/<hash>-<name>` path (or bare `<hash>-<name>`
/// store entry name) that must be kept. Any non-`WouldBlock` error from
/// `live_roots` fails closed without deleting anything. Active build claims
/// and staging directories are never deleted.
///
/// During `min_free` disk pressure, each lock acquisition deletes at most
/// `policy.max_deletions.max(1)` objects before releasing the store lock and
/// re-acquiring it non-blockingly, so concurrent installers can preempt GC.
///
/// Refuses stores that have a [Registry] initialized (call
/// [Registry::auto_reclaim] instead) and refuses Nix-managed `/nix/store`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn auto_collect_garbage(
    store: &Path,
    policy: &AutoGcPolicy,
    live_roots: impl FnMut() -> io::Result<BTreeSet<String>>,
) -> io::Result<AutoGcReport> {
    auto_collect_garbage_with(store, policy, unix_now(), || None, live_roots)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn auto_collect_garbage_with(
    store: &Path,
    policy: &AutoGcPolicy,
    now: u64,
    mut available_override: impl FnMut() -> Option<u64>,
    mut live_roots: impl FnMut() -> io::Result<BTreeSet<String>>,
) -> io::Result<AutoGcReport> {
    if !policy.enabled {
        return Ok(AutoGcReport {
            skipped_throttled: true,
            ..AutoGcReport::default()
        });
    }
    let store = std::path::absolute(store.components().as_path())?;
    crate::system::guard(&store)?;

    let initial_low_space = low_space_goal(&store, policy, available_override());
    if initial_low_space.is_none() && is_throttled(&store, policy, now) {
        return Ok(AutoGcReport {
            skipped_throttled: true,
            ..AutoGcReport::default()
        });
    }

    let mut report = AutoGcReport {
        triggered_by_low_space: initial_low_space.is_some(),
        ..AutoGcReport::default()
    };
    let mut active_low_space_target: Option<u64> = None;

    loop {
        let dir = match store::open_private(&store) {
            Ok(dir) => dir,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(report);
            }
            Err(err) => return Err(err),
        };
        let _activity = match StoreLock::try_exclusive(dir) {
            Ok(lock) => lock,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                report.skipped_busy = true;
                return Ok(report);
            }
            Err(err) => return Err(err),
        };

        if store.join(".mise-pkg-roots-v1").symlink_metadata().is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "use Registry::auto_reclaim for a registry-managed store",
            ));
        }

        // Re-check disk space and throttle timestamp on the first lock
        // acquisition in case a concurrent process just freed space or ran GC.
        // Once low-space mode is active, keep pursuing `max_free` across
        // subsequent batches even after free space crosses `min_free`.
        let low_space_target = if report.deleted == 0 {
            let target = low_space_goal(&store, policy, available_override());
            active_low_space_target = target;
            report.triggered_by_low_space = target.is_some();
            if target.is_none() && is_throttled(&store, policy, now) {
                report.skipped_throttled = true;
                return Ok(report);
            }
            target
        } else {
            active_low_space_target
        };

        let raw_roots = match live_roots() {
            Ok(roots) => roots,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                report.skipped_busy = true;
                return Ok(report);
            }
            Err(err) => return Err(err),
        };
        let live_names: BTreeSet<&str> = raw_roots
            .iter()
            .filter_map(|entry| normalize_root_name(entry))
            .collect();

        let claimed = store::Claimed::read(&store)?;
        let prev_ages = load_ages(&store);
        let mut unreferenced: Vec<(u64, String)> = Vec::new();
        for entry in fs::read_dir(&store)? {
            let entry = entry?;
            let os_name = entry.file_name();
            if store::is_stage_name(&os_name) {
                // What stays costs only its space.
                let _ = store::clear_swapped(&entry);
                continue;
            }
            let Some(name) = os_name.to_str() else {
                continue;
            };
            let full = format!("{}{name}", metadata::PREFIX);
            if metadata::path_hash(&full).is_none() {
                continue;
            }
            if live_names.contains(name) {
                continue;
            }
            if claimed.refuse(&store, name).is_err() {
                continue;
            }
            let since = prev_ages
                .get(name)
                .copied()
                .filter(|&ts| ts <= now)
                .unwrap_or(now);
            unreferenced.push((since, name.to_owned()));
        }

        // Evict oldest-unreferenced objects first (LRU).
        unreferenced.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        let batch_limit = if low_space_target.is_some() {
            policy.max_deletions.max(1)
        } else {
            policy.max_deletions
        };
        let mut batch_deleted = 0usize;
        let mut remaining_ages = BTreeMap::new();
        let mut space_reached = false;

        for (since, name) in unreferenced {
            let eligible = if let Some(target_free) = low_space_target {
                if batch_deleted >= batch_limit {
                    false
                } else if (report.deleted > 0 || batch_deleted > 0)
                    && available_override()
                        .or_else(|| available_bytes(&store))
                        .is_some_and(|avail| avail >= target_free)
                {
                    space_reached = true;
                    false
                } else {
                    true
                }
            } else {
                batch_deleted < batch_limit && now.saturating_sub(since) >= policy.grace_secs
            };

            if !eligible {
                remaining_ages.insert(name, since);
                continue;
            }

            let path = store.join(&name);
            let size = tree_size(&path);
            match remove_store_object(&path) {
                Ok(()) => {
                    batch_deleted += 1;
                    report.deleted += 1;
                    report.freed_bytes = report.freed_bytes.saturating_add(size);
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }

        save_ages(&store, &remaining_ages);

        let continue_low_space = low_space_target.is_some()
            && batch_deleted > 0
            && !space_reached
            && !remaining_ages.is_empty();
        if !continue_low_space {
            record_last_gc(&store, now);
            return Ok(report);
        }
        // Release `_activity` before attempting the next non-blocking batch so
        // concurrent installers can preempt low-space collection.
    }
}
