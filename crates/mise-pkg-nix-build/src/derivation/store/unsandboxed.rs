//! Store-path builds without a sandbox, straight into the user's system
//! store, for hosts where no sandbox can start, such as a container that
//! is itself the isolation. See [crate::ClosurePlan::without_sandbox].

use super::{Built, STORE, StorePlan, remove_tree};
use crate::{BuildError, LocalObject};
use BuildError::{Invalid, Unsupported};
use command_fds::{CommandFdExt, FdMapping};
use mise_pkg_store::system::{Claim, SystemStore};
use rustix::process::{Pid, Signal};
use std::fs;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The first descriptor at which the builder receives the locks: the
/// build directory's, then the output claims'. Input claims stay in this
/// process, so a large closure costs the builder no descriptors.
const LOCK_FDS: i32 = 3;

/// The lock file in a build directory, held by the build and its builder.
const LOCK: &str = ".lock";

impl StorePlan {
    /// Run the builder on the host, without any sandbox, writing its outputs
    /// straight into the system store at `/nix/store`. The builder sees the
    /// host's files, network, users and `/bin/sh`, runs as this user, and can
    /// change anything this user can, the whole system store included. Its
    /// environment is the derivation's alone, with `/build` replaced by a
    /// fresh private build directory, as Nix does with `sandbox = false`.
    ///
    /// Each input the store lacks is claimed through [SystemStore::claim] and
    /// copied from its private path for the build alone, so the build leaves
    /// no input behind in the store; see [claim_inputs]. Each output is
    /// then claimed: its store path must be empty, and until the claim is
    /// released, every installation and import refuses that path.
    ///
    /// The build directory holds a locked `.lock` file. The builder holds
    /// duplicates of that lock and the output claims' locks from descriptor 3
    /// on. Input claims stay with this process: if it dies, the next sweep
    /// may remove an input under a builder that still runs, but that build's
    /// outputs are never imported.
    /// If this process dies, they stay locked only while some process keeps
    /// one of those descriptors open, whether or not it is still in the
    /// builder's process group; a process that closed them is not tracked
    /// and nothing protects what it writes. Once no process holds them, the
    /// next build of the plan removes the build directory and the next
    /// claim's sweep removes what was written in the store.
    ///
    /// When the builder exits, its process group and every process that
    /// shares one of those locks, including one that left the group, are
    /// killed and gone before any claim is released. A process counts only
    /// if its descriptor holds the lock, as `/proc/<pid>/fdinfo` shows, so
    /// a store operation that merely opens a claim's marker is left alone.
    /// If `/proc` doesn't show locks, the build fails before the builder
    /// runs. If something outlives SIGKILL for ten seconds and every such
    /// process shares every lock, this process closes its descriptors
    /// without unlocking them ([Claim::abandon]), so the locks last exactly
    /// as long as those processes. Otherwise, or if `/proc` can't be read,
    /// the claims and the build directory stay locked until this process
    /// exits. So do they, and the build fails, if a process that may be the
    /// builder's started during the build and its descriptors can't be
    /// read, such as a non-dumpable one: it might hold a lock unseen. One
    /// may be the builder's if it is in the builder's group, in this
    /// process's session, which the builder inherits, or below the builder.
    /// Others, such as another login or another user's process, are left
    /// out. A process that left the group and closed the descriptors is not
    /// tracked, nor is one that left the session, can't be read and is no
    /// longer below the builder: with no sandbox, nothing contains it.
    ///
    /// After a successful build, each output moves from the store directory
    /// the claims were taken in, held open since, to the private build
    /// directory, and its claim is released at once, so the store path
    /// stays empty until the audit has passed and the realization imports
    /// the output by its NAR hash.
    pub(crate) fn execute_unsandboxed(self) -> Result<Built, BuildError> {
        self.execute_unsandboxed_in(&|| SystemStore::open().map_err(io::Error::from))
    }

    /// [Self::execute_unsandboxed] in the store `open` returns, opened again
    /// to check it after the build.
    pub(super) fn execute_unsandboxed_in(
        self,
        open: &dyn Fn() -> io::Result<SystemStore>,
    ) -> Result<Built, BuildError> {
        let system = open()?;
        if !self.kept.is_empty() {
            return Err(Unsupported(
                "an unsandboxed build cannot recreate an output that is already valid".into(),
            ));
        }
        warn(&self);
        // The build directory comes first: another build of this plan in the
        // same builds directory stops here, before it can claim anything.
        let lock = reserve(&self.directory)?;
        let mut keep = Keep::No;
        let result = HeldStore::open(&system).and_then(|store| {
            let inputs = claim_inputs(&system, &store, self.closure.values())?;
            let outputs = self
                .outputs
                .values()
                .map(|name| Ok((name.clone(), system.claim(&format!("{STORE}{name}"))?)))
                .collect::<Result<Vec<_>, BuildError>>()
                .and_then(|outputs| {
                    // The claims must be in the store held open.
                    store.check(&system)?;
                    Ok(outputs)
                });
            match outputs {
                Ok(outputs) => {
                    self.run_unsandboxed(&store, &lock, outputs, inputs, &mut keep, open)
                }
                Err(error) => {
                    release_inputs(inputs)?;
                    Err(error)
                }
            }
        });
        match keep {
            Keep::No if result.is_err() => {
                let _ = remove_tree(&self.directory);
            }
            Keep::No => {}
            // The survivors' duplicates keep the directory locked as long as
            // they run; the next build of the plan removes it after that.
            Keep::WhileHeld => drop(lock),
            // Processes the builder started may still write here: leave the
            // directory locked until this process exits too.
            Keep::UntilExit => std::mem::forget(lock),
        }
        result
    }

    fn run_unsandboxed(
        &self,
        store: &HeldStore,
        lock: &fs::File,
        claims: Vec<(String, Claim)>,
        inputs: Vec<Claim>,
        keep: &mut Keep,
        open: &dyn Fn() -> io::Result<SystemStore>,
    ) -> Result<Built, BuildError> {
        let build = self.directory.join("build");
        fs::DirBuilder::new().mode(0o700).create(&build)?;
        for (file, text) in &self.build_files {
            let path = build.join(file);
            fs::write(&path, text)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        }
        let locks: Vec<BorrowedFd<'_>> = std::iter::once(lock.as_fd())
            .chain(claims.iter().map(|(_, claim)| claim.as_fd()))
            .collect();
        let markers = locks
            .iter()
            .map(|fd| {
                let stat = rustix::fs::fstat(fd)?;
                Ok((stat.st_dev as u64, stat.st_ino as u64))
            })
            .collect::<io::Result<Vec<_>>>()?;
        // Builder processes are found by the locks their descriptors hold.
        // Refuse before running anything where /proc doesn't show them.
        if !holds_lock(std::process::id(), &lock.as_raw_fd().to_string())? {
            return Err(Unsupported(
                "an unsandboxed build needs /proc/<pid>/fdinfo to show file locks, \
                 to find what the builder started"
                    .into(),
            ));
        }
        let mut command = self.host_command(&build, &locks)?;
        let spawned = command
            .spawn()
            .map_err(|error| self.builder_error("start", error))?;
        let mut child = Reap {
            group: Some(Pid::from_child(&spawned)),
            // Read before the builder can be reaped. If it can't be read,
            // every process whose descriptors can't be read counts.
            since: process_stat(spawned.id()).map_or(0, |stat| stat.start),
            child: Some(spawned),
            markers,
            settled: false,
            survivors_hold_every_lock: false,
        };
        // Close this process's copies of the builder's descriptors.
        drop(command);
        let status = child
            .wait()
            .map_err(|error| self.builder_error("wait for", error));
        // Nothing the builder started may write once a claim is released.
        // If something outlives SIGKILL and holds every lock the builder
        // received, close this process's descriptors without unlocking:
        // the locks then last exactly as long as those processes. If one
        // holds fewer, or the processes can't be listed, keep the claims and
        // the build directory locked until this process exits. Either way,
        // the next build and the next sweep remove what is left after that.
        if let Err(error) = child.settle() {
            if child.survivors_hold_every_lock {
                for (_, claim) in claims {
                    claim.abandon();
                }
                // The builder never received these: they go stale at once,
                // but nothing from this build is ever imported.
                for claim in inputs {
                    claim.abandon();
                }
                *keep = Keep::WhileHeld;
            } else {
                std::mem::forget(claims);
                std::mem::forget(inputs);
                *keep = Keep::UntilExit;
            }
            return Err(error.into());
        }
        // Nothing reads the inputs any more: they leave the store.
        let inputs = release_inputs(inputs);
        let status = status?;
        if !status.success() {
            release(claims)?;
            inputs?;
            return Err(BuildError::Failed(status));
        }
        if let Err(error) = inputs {
            release(claims)?;
            return Err(error);
        }
        // The store must still be this user's system store before its
        // contents are trusted as this build's outputs. Outputs are taken
        // from the store directory held since the claims, never from a
        // store that replaced it.
        if let Err(error) = open()
            .map_err(BuildError::from)
            .and_then(|system| store.check(&system))
        {
            release(claims)?;
            return Err(error);
        }
        let mut claims = claims.into_iter();
        while let Some((name, mut claim)) = claims.next() {
            let moved = if store.entry(&name).is_none() {
                Err(BuildError::Output(claim.path()))
            } else {
                take_output(store, &name, &mut claim, &self.directory.join(&name))
                    .map_err(BuildError::from)
            };
            // Release before anything slower, so a kill from here on leaves no
            // claim that a later sweep could take for this build's. After a
            // move the claim is finished already, and this does nothing.
            claim.release()?;
            if let Err(error) = moved {
                release(claims.collect())?;
                return Err(error);
            }
        }
        for name in self.outputs.values() {
            crate::output::canonicalize(&self.directory.join(name), 0)?;
        }
        remove_tree(&build)?;
        // The directory now holds only the outputs. With no lock file, it is
        // never taken for an interrupted build's.
        fs::remove_file(self.directory.join(LOCK))?;
        self.audit()
    }

    fn builder_error(&self, action: &str, error: io::Error) -> BuildError {
        BuildError::Io(io::Error::new(
            error.kind(),
            format!("could not {action} the builder {}: {error}", self.builder),
        ))
    }

    /// The builder with the derivation's environment only, in its own
    /// process group, reading nothing and writing to the caller's stderr.
    /// It receives `locks` from [LOCK_FDS] on and nothing else.
    fn host_command(&self, build: &Path, locks: &[BorrowedFd<'_>]) -> Result<Command, BuildError> {
        let top = build
            .to_str()
            .ok_or_else(|| Invalid("non-UTF-8 build directory".into()))?;
        let mut command = Command::new(&self.builder);
        command.env_clear().args(&self.args).current_dir(build);
        for (key, value) in &self.env {
            match value.strip_prefix("/build") {
                Some(rest) if self.build_paths.contains(key) => {
                    command.env(key, format!("{top}{rest}"))
                }
                _ => command.env(key, value),
            };
        }
        command
            .stdin(Stdio::null())
            .stdout(io::stderr())
            .stderr(io::stderr())
            .process_group(0);
        agent_bridle_fdguard::deny_inherited_fds(&mut command);
        let mappings = locks
            .iter()
            .zip(LOCK_FDS..)
            .map(|(fd, child_fd)| {
                Ok(FdMapping {
                    parent_fd: fd.try_clone_to_owned()?,
                    child_fd,
                })
            })
            .collect::<io::Result<Vec<_>>>()?;
        command.fd_mappings(mappings).map_err(io::Error::other)?;
        Ok(command)
    }
}

/// Release every claim, removing what the build left at each path.
/// Move the output `name` to `target` through its claim, which first checks
/// that the claim still covers the name, so only this build's output is
/// ever taken. Across file systems the output is copied out under the
/// claim, whose release then removes it from the store.
fn take_output(store: &HeldStore, name: &str, claim: &mut Claim, target: &Path) -> io::Result<()> {
    let moved = match claim.move_out(target) {
        // Moving a directory to another parent rewrites its `..`, which
        // needs write access to it; the builder may have sealed it. The
        // claim covered the name, or this would have failed with
        // InvalidData, so open it up and move it again. Its mode stays
        // open: canonicalization must list it, and resets every mode.
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            let Some(mode) = store.sealed(name) else {
                return Err(error);
            };
            rustix::fs::chmodat(
                &store.dir,
                name,
                rustix::fs::Mode::from_raw_mode(mode | 0o700),
                rustix::fs::AtFlags::empty(),
            )?;
            return claim.move_out(target);
        }
        moved => moved,
    };
    match moved {
        Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {
            copy_tree(&store.path(name), target, 0)
        }
        moved => moved,
    }
}

fn release(claims: Vec<(String, Claim)>) -> io::Result<()> {
    claims
        .into_iter()
        .try_for_each(|(_, claim)| claim.release())
}

/// Put each input the builder reads at its store path. One already in the
/// store, such as a cached output, is used in place after its NAR hash is
/// checked. Any other, such as a local output in a private build store, is
/// copied there under a [Claim] and checked. The claim keeps the copy
/// unregistered: until it is released, nothing installs, imports or
/// collects that path, and GC refuses to plan. Releasing it, or the sweep
/// after this process dies, removes the copy, so an unsandboxed build adds
/// no object to the store that reclaim can't account for. An input another
/// build has claimed fails this one.
fn claim_inputs<'a>(
    system: &SystemStore,
    store: &HeldStore,
    closure: impl IntoIterator<Item = &'a LocalObject>,
) -> Result<Vec<Claim>, BuildError> {
    let mut claims = Vec::new();
    for object in closure {
        if object.path.as_os_str() == object.store_path.as_str() {
            continue;
        }
        match claim_input(system, store, object) {
            Ok(Some(claim)) => claims.push(claim),
            Ok(None) => {}
            Err(error) => {
                release_inputs(claims)?;
                return Err(error);
            }
        }
    }
    Ok(claims)
}

fn claim_input(
    system: &SystemStore,
    store: &HeldStore,
    object: &LocalObject,
) -> Result<Option<Claim>, BuildError> {
    let name = object
        .store_path
        .strip_prefix(STORE)
        .ok_or_else(|| Invalid(format!("not a store path: {}", object.store_path)))?;
    // An object GC removes between the claim's refusal and the check below
    // is claimed on the next pass, so the build never imports an input.
    for _ in 0..3 {
        match system.claim(&object.store_path) {
            Ok(claim) => return copy_claimed(system, store, object, name, claim).map(Some),
            // In the store already: used in place once its NAR hash matches.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                if verify_present(store, object, name)? {
                    return Ok(None);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    format!(
                        "input {} is claimed by another build; retry once it finishes",
                        object.store_path
                    ),
                )
                .into());
            }
            Err(error) => return Err(error.into()),
        }
    }
    Err(io::Error::other(format!(
        "input {} kept appearing and disappearing in the store; retry the build",
        object.store_path
    ))
    .into())
}

/// Whether `object` is at `name` in the held store, failing if what is
/// there doesn't have its NAR hash. Nothing is imported or registered.
fn verify_present(store: &HeldStore, object: &LocalObject, name: &str) -> Result<bool, BuildError> {
    if store.entry(name).is_none() {
        return Ok(false);
    }
    let digest = match crate::output::nar_digest::<sha2::Sha256>(&store.path(name)) {
        Ok(digest) => digest,
        // GC removed it while it was read: claim it on the next pass.
        Err(_) if store.entry(name).is_none() => return Ok(false),
        Err(error) => return Err(error),
    };
    if super::nix32(&digest.into()) != object.nar_hash {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} in the system store does not have the input's NAR hash {}",
                object.store_path, object.nar_hash
            ),
        )
        .into());
    }
    Ok(true)
}

/// Copy `object` to its claimed path in the held store and check its NAR
/// hash, releasing the claim on failure.
fn copy_claimed(
    system: &SystemStore,
    store: &HeldStore,
    object: &LocalObject,
    name: &str,
    claim: Claim,
) -> Result<Claim, BuildError> {
    // Write through the held store, the one the claim was taken in.
    let path = store.path(name);
    let copied = store
        .check(system)
        .and_then(|()| copy_input(&object.path, &path, 0).map_err(BuildError::from))
        .and_then(|()| {
            let digest = crate::output::nar_digest::<sha2::Sha256>(&path)?;
            match super::nix32(&digest.into()) == object.nar_hash {
                true => Ok(()),
                false => Err(BuildError::Output(object.path.clone())),
            }
        });
    match copied {
        Ok(()) => Ok(claim),
        Err(error) => {
            claim.release()?;
            Err(error)
        }
    }
}

/// Release the inputs' claims, removing their copies, and try every one.
fn release_inputs(claims: Vec<Claim>) -> Result<(), BuildError> {
    let mut result = Ok(());
    for claim in claims {
        if let Err(error) = claim.release() {
            result = result.and(Err(error.into()));
        }
    }
    result
}

/// Every entry name in `dir`, read before anything else is opened.
fn names(dir: &Path) -> io::Result<Vec<std::ffi::OsString>> {
    fs::read_dir(dir)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect()
}

/// Copy a private store object, keeping each entry's mode. Unlike
/// [copy_tree], it never changes the source: an entry it can't read fails.
fn copy_input(source: &Path, target: &Path, depth: usize) -> io::Result<()> {
    if depth > 256 {
        return Err(io::Error::other("input nested too deeply to copy"));
    }
    let meta = source.symlink_metadata()?;
    if meta.is_symlink() {
        std::os::unix::fs::symlink(fs::read_link(source)?, target)
    } else if meta.is_dir() {
        fs::DirBuilder::new().mode(0o700).create(target)?;
        for name in names(source)? {
            copy_input(&source.join(&name), &target.join(&name), depth + 1)?;
        }
        fs::set_permissions(target, meta.permissions())
    } else if meta.is_file() {
        fs::copy(source, target).map(drop)
    } else {
        Err(io::Error::other(format!(
            "unsupported file type in input: {}",
            source.display()
        )))
    }
}

/// Say on every unsandboxed build what it gives up. A caller asked for it
/// explicitly, but each build should still be visible in its log.
fn warn(plan: &StorePlan) {
    let outputs: Vec<String> = plan
        .outputs
        .values()
        .map(|name| format!("{STORE}{name}"))
        .collect();
    eprintln!(
        "warning: building {} WITHOUT A SANDBOX. The builder runs as this user with \
         the host's files, network and /bin/sh, and can change anything this user \
         can, including /nix/store. Use this only where the container or machine \
         is itself the isolation.",
        outputs.join(", ")
    );
}

/// The builder and what it started, killed when this is dropped.
struct Reap {
    child: Option<std::process::Child>,
    /// The builder's process group, until it has no live member.
    group: Option<Pid>,
    /// The device and inode of each lock the builder holds.
    markers: Vec<(u64, u64)>,
    /// When the builder started, in clock ticks since boot.
    since: u64,
    /// Whether [Self::settle] found nothing left.
    settled: bool,
    /// Whether every process [Self::settle] gave up on holds every lock in
    /// [Self::markers], so that the locks last exactly as long as they do.
    survivors_hold_every_lock: bool,
}

/// What a failed build leaves of its build directory and its lock.
enum Keep {
    /// Nothing: the directory is removed.
    No,
    /// The directory, locked by the surviving builder processes alone.
    WhileHeld,
    /// The directory, locked until this process exits.
    UntilExit,
}

impl Reap {
    /// Wait for the builder itself to exit.
    fn wait(&mut self) -> io::Result<std::process::ExitStatus> {
        let mut child = self
            .child
            .take()
            .ok_or_else(|| io::Error::other("builder already waited for"))?;
        child.wait()
    }

    /// Kill what the builder started until none of it is left: every live
    /// member of its process group, and every other process whose
    /// descriptor shares one of the build's locks, such as one that left
    /// the group with setsid. Zombies don't count: they can't write, and in
    /// a container whose init doesn't reap, they never go away. A process
    /// that left the group and closed the descriptors is not found. Fails
    /// if /proc can't be listed. Once it succeeds, it does nothing again.
    fn settle(&mut self) -> io::Result<()> {
        if self.settled {
            return Ok(());
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let (left, unreadable) = match builder_processes(self.group, &self.markers, self.since)
            {
                Ok(scan) => scan,
                Err(error) => {
                    // Nothing else can be found, but the group can still be
                    // stopped.
                    if let Some(group) = self.group {
                        let _ = rustix::process::kill_process_group(group, Signal::KILL);
                    }
                    return Err(error);
                }
            };
            // Once the group has no live member, stop signalling it: its ID
            // could then be reused.
            if !left.iter().any(|found| found.member) {
                self.group = None;
            }
            if left.is_empty() {
                // Everything found is gone. One whose descriptors can't be
                // read may still hold a lock, so the claims stay.
                if let Some(error) = unreadable {
                    return Err(error);
                }
                self.settled = true;
                return Ok(());
            }
            if let Some(group) = self.group {
                let _ = rustix::process::kill_process_group(group, Signal::KILL);
            }
            for found in &left {
                kill(found.pid, self.group, &self.markers, self.since);
            }
            if Instant::now() > deadline {
                self.survivors_hold_every_lock =
                    unreadable.is_none() && left.iter().all(|found| found.holds_every_lock);
                return Err(io::Error::other(format!(
                    "processes the builder started are still running after SIGKILL \
                     ({:?}); their outputs stay claimed until they exit",
                    left.iter()
                        .map(|found| found.pid.as_raw_nonzero())
                        .collect::<Vec<_>>()
                )));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Reap {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            // The unreaped builder keeps its group's ID in use.
            if let Some(group) = self.group {
                let _ = rustix::process::kill_process_group(group, Signal::KILL);
            }
            let _ = child.wait();
        }
        let _ = self.settle();
    }
}

/// One of the builder's processes, found in /proc.
struct Found {
    pid: Pid,
    /// Whether it is a live member of the builder's process group.
    member: bool,
    /// Whether its descriptors share every one of the build's locks.
    holds_every_lock: bool,
}

/// This user's other processes that are live members of `group` or whose
/// descriptor shares one of the locks in `markers`, and the error for a
/// process that may be the builder's but whose descriptors can't be read
/// ([classify]), if any. That one is listed too if it is in `group`, so the
/// group is still signalled. Fails if /proc can't be read, rather than find
/// nothing.
fn builder_processes(
    group: Option<Pid>,
    markers: &[(u64, u64)],
    since: u64,
) -> io::Result<(Vec<Found>, Option<io::Error>)> {
    let me = std::process::id();
    fs::read_dir("/proc/self/fd")?;
    let group = group.map(|group| group.as_raw_nonzero().to_string());
    let mut found = Vec::new();
    let mut unreadable = None;
    for entry in fs::read_dir("/proc")? {
        let Some(pid) = entry?
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == me {
            continue;
        }
        let Some(id) = Pid::from_raw(pid as i32) else {
            continue;
        };
        match classify(pid, group.as_deref(), markers, since) {
            Ok(Some((member, held))) => found.push(Found {
                pid: id,
                member,
                holds_every_lock: held == markers.len(),
            }),
            Ok(None) => {}
            Err(error) => {
                if process_stat(pid).is_some_and(|stat| Some(&stat.group) == group.as_ref()) {
                    found.push(Found {
                        pid: id,
                        member: true,
                        holds_every_lock: false,
                    });
                }
                unreadable.get_or_insert(error);
            }
        }
    }
    Ok((found, unreadable))
}

/// Whether `pid` is one of the builder's processes, and if so whether it is
/// a live member of `group` and how many of the locks in `markers` it
/// shares. A descriptor for a lock's file counts only if it shares the
/// lock: another process that opens the file on its own, such as a store
/// operation checking a claim, holds no lock through it. Fails for a
/// process that started at or after `since`, may be the builder's
/// ([ProcessStat::may_be_builders]) and whose descriptors can't be read,
/// such as a non-dumpable one: it may hold a lock unseen.
fn classify(
    pid: u32,
    group: Option<&str>,
    markers: &[(u64, u64)],
    since: u64,
) -> io::Result<Option<(bool, usize)>> {
    let proc = Path::new("/proc").join(pid.to_string());
    // Zombies don't count: they can't write, and in a container whose init
    // doesn't reap, they never go away.
    let Some(stat) = process_stat(pid).filter(|stat| !stat.dead) else {
        return Ok(None);
    };
    let member = group.is_some_and(|group| stat.group == group);
    let fds = match fs::read_dir(proc.join("fd")) {
        Ok(fds) => fds,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) if stat.start < since || !stat.may_be_builders(group) => {
            // Older than the builder, or unrelated to it: not one of its
            // processes.
            let _ = error;
            return Ok(member.then_some((true, 0)));
        }
        Err(error) => {
            return Err(io::Error::new(
                error.kind(),
                format!(
                    "process {pid} started during the build and its descriptors can't be \
                     read ({error}), so it may hold the build's locks"
                ),
            ));
        }
    };
    let mut held = vec![false; markers.len()];
    for fd in fds.flatten() {
        let Ok(meta) = fs::metadata(fd.path()) else {
            continue;
        };
        if let Some(index) = markers
            .iter()
            .position(|marker| *marker == (meta.dev(), meta.ino()))
            && holds_lock(pid, &fd.file_name().to_string_lossy()).unwrap_or(false)
        {
            held[index] = true;
        }
    }
    let held = held.into_iter().filter(|held| *held).count();
    Ok((member || held > 0).then_some((member, held)))
}

/// What /proc/<pid>/stat says of a process.
struct ProcessStat {
    /// A zombie or dead process.
    dead: bool,
    parent: u32,
    group: String,
    session: String,
    /// Clock ticks since boot.
    start: u64,
}

impl ProcessStat {
    /// Whether the process may be one the builder started: in its process
    /// `group` (the builder's own ID), in this process's session, which the
    /// builder inherits, or below the builder. Another login, a system
    /// service or another user's process is none of these. True if this
    /// process's session can't be read.
    fn may_be_builders(&self, group: Option<&str>) -> bool {
        if group.is_some_and(|group| self.group == group) {
            return true;
        }
        match rustix::process::getsid(None) {
            Ok(session) if self.session != session.as_raw_nonzero().to_string() => {}
            _ => return true,
        }
        let Some(builder) = group.and_then(|group| group.parse::<u32>().ok()) else {
            return false;
        };
        let mut parent = self.parent;
        for _ in 0..128 {
            if parent == builder {
                return true;
            }
            match process_stat(parent) {
                Some(stat) if parent > 1 => parent = stat.parent,
                _ => return false,
            }
        }
        false
    }
}

fn process_stat(pid: u32) -> Option<ProcessStat> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The fields after the command's closing parenthesis, from the state.
    let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    Some(ProcessStat {
        dead: matches!(*fields.first()?, "Z" | "X"),
        parent: fields.get(1)?.parse().ok()?,
        group: fields.get(2)?.to_string(),
        session: fields.get(3)?.to_string(),
        start: fields.get(19)?.parse().ok()?,
    })
}

/// Whether descriptor `fd` of `pid` holds a flock, from its fdinfo, which
/// lists only the locks of that descriptor's open file description.
fn holds_lock(pid: u32, fd: &str) -> io::Result<bool> {
    let info = fs::read_to_string(format!("/proc/{pid}/fdinfo/{fd}"))?;
    Ok(info
        .lines()
        .any(|line| line.starts_with("lock:") && line.contains(" FLOCK ")))
}

/// SIGKILL `pid` through a pidfd, once the process it names is checked to
/// be one of the builder's, so a reused pid is never hit.
fn kill(pid: Pid, group: Option<Pid>, markers: &[(u64, u64)], since: u64) {
    let group = group.map(|group| group.as_raw_nonzero().to_string());
    match rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()) {
        Ok(pidfd) => {
            let pid = pid.as_raw_nonzero().get() as u32;
            if let Ok(Some(_)) = classify(pid, group.as_deref(), markers, since) {
                let _ = rustix::process::pidfd_send_signal(&pidfd, Signal::KILL);
            }
        }
        // Linux before 5.3 has no pidfds.
        Err(rustix::io::Errno::NOSYS) => {
            let _ = rustix::process::kill_process(pid, Signal::KILL);
        }
        Err(_) => {}
    }
}

/// Create the plan's build directory with its locked [LOCK] file. The
/// directory is made and locked under a temporary name beside it, then
/// renamed into place, so no other build sees it unlocked. A directory
/// already there is taken over only if it has a lock file that no process
/// holds: an interrupted build left it, and nothing that build started can
/// still write there. Otherwise it is occupied.
fn reserve(directory: &Path) -> Result<fs::File, BuildError> {
    let (Some(parent), Some(base)) = (
        directory.parent(),
        directory.file_name().and_then(|name| name.to_str()),
    ) else {
        let shown = directory.display();
        return Err(Invalid(format!("invalid build directory {shown}")));
    };
    let prefix = format!(".{base}.reserve-");
    // A reservation this process or another left before publishing it.
    for name in names(parent)? {
        if name.to_str().is_some_and(|name| name.starts_with(&prefix)) {
            abandoned(&parent.join(name))?;
        }
    }
    let staged = tempfile::Builder::new()
        .prefix(&prefix)
        .tempdir_in(parent)?;
    let lock = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(staged.path().join(LOCK))?;
    lock.try_lock().map_err(io::Error::from)?;
    for _ in 0..2 {
        match publish_dir(staged.path(), directory) {
            Ok(()) => {
                // Renamed: nothing is left at the temporary path to remove.
                let _ = staged.keep();
                return Ok(lock);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                if !abandoned(directory)? {
                    break;
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
    Err(BuildError::Occupied(directory.to_owned()))
}

/// Rename the directory `from` to `to` unless something is there already,
/// which is AlreadyExists.
fn publish_dir(from: &Path, to: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
        Ok(()) => Ok(()),
        Err(rustix::io::Errno::EXIST | rustix::io::Errno::NOTEMPTY) => {
            Err(io::ErrorKind::AlreadyExists.into())
        }
        // No RENAME_NOREPLACE here: a plain rename still refuses a
        // non-empty directory, and replaces only an empty one.
        Err(rustix::io::Errno::INVAL | rustix::io::Errno::NOSYS) => {
            match fs::symlink_metadata(to) {
                Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    match rustix::fs::rename(from, to) {
                        Err(rustix::io::Errno::EXIST | rustix::io::Errno::NOTEMPTY) => {
                            Err(io::ErrorKind::AlreadyExists.into())
                        }
                        result => result.map_err(io::Error::from),
                    }
                }
                Err(error) => Err(error),
            }
        }
        Err(error) => Err(error.into()),
    }
}

/// Remove `directory` if an interrupted build left it: its lock file is
/// there, still in place, and no process holds its lock. Says whether it
/// did. The lock stays held while the directory is removed.
fn abandoned(directory: &Path) -> io::Result<bool> {
    use rustix::fs::{Mode, OFlags};
    let path = directory.join(LOCK);
    let lock = match rustix::fs::open(
        &path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fs::File::from(fd),
        Err(rustix::io::Errno::NOENT | rustix::io::Errno::LOOP) => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    match lock.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Ok(false),
        Err(fs::TryLockError::Error(error)) => return Err(error),
    }
    let held = lock.metadata()?;
    let now = fs::symlink_metadata(&path)?;
    if (held.dev(), held.ino()) != (now.dev(), now.ino()) {
        return Ok(false);
    }
    remove_tree(directory)?;
    Ok(true)
}

/// The store directory the claims are taken in, held open: inputs are
/// written and outputs taken only through it, never through a store that
/// replaced it at the same path.
struct HeldStore {
    dir: rustix::fd::OwnedFd,
    id: (u64, u64),
}

impl HeldStore {
    fn open(system: &SystemStore) -> Result<Self, BuildError> {
        use rustix::fs::{Mode, OFlags};
        let dir = rustix::fs::open(
            system.path(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io::Error::from)?;
        let stat = rustix::fs::fstat(&dir).map_err(io::Error::from)?;
        Ok(Self {
            dir,
            id: (stat.st_dev as u64, stat.st_ino as u64),
        })
    }

    /// Fail unless `system`'s store path still names the held directory.
    fn check(&self, system: &SystemStore) -> Result<(), BuildError> {
        let meta = fs::symlink_metadata(system.path())?;
        if (meta.dev(), meta.ino()) != self.id {
            return Err(Invalid(
                "the system store was replaced during the build".into(),
            ));
        }
        Ok(())
    }

    /// `name` in the held directory, through the descriptor rather than the
    /// store's path.
    fn path(&self, name: &str) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}/{name}", self.dir.as_raw_fd()))
    }

    /// Whether anything is at `name` in the held directory.
    fn entry(&self, name: &str) -> Option<rustix::fs::Stat> {
        rustix::fs::statat(&self.dir, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW).ok()
    }

    /// The mode of `name` if it is a directory its owner can't write to.
    fn sealed(&self, name: &str) -> Option<u32> {
        let stat = self.entry(name)?;
        let directory =
            rustix::fs::FileType::from_raw_mode(stat.st_mode) == rustix::fs::FileType::Directory;
        (directory && stat.st_mode & 0o700 != 0o700).then_some(stat.st_mode)
    }
}

fn copy_tree(source: &Path, target: &Path, depth: usize) -> io::Result<()> {
    if depth > 256 {
        return Err(io::Error::other("output nested too deeply to copy"));
    }
    let meta = source.symlink_metadata()?;
    // The builder may have left files or directories this user can't read,
    // such as mode 0111. Canonicalization resets every mode afterwards, so
    // grant the owner access first.
    let owner = |access: u32| {
        let mode = meta.permissions().mode();
        match mode & access == access {
            true => Ok(()),
            false => fs::set_permissions(source, fs::Permissions::from_mode(mode | access)),
        }
    };
    if meta.is_symlink() {
        std::os::unix::fs::symlink(fs::read_link(source)?, target)
    } else if meta.is_dir() {
        owner(0o700)?;
        fs::DirBuilder::new().mode(0o700).create(target)?;
        // Close each listing before descending, so a deep tree doesn't hold
        // a descriptor per level.
        for name in names(source)? {
            copy_tree(&source.join(&name), &target.join(&name), depth + 1)?;
        }
        Ok(())
    } else if meta.is_file() {
        owner(0o400)?;
        fs::copy(source, target).map(drop)
    } else {
        Err(io::Error::other(format!(
            "unsupported file type in output: {}",
            source.display()
        )))
    }
}

#[cfg(test)]
mod tests;
