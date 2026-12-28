//! Store-path builds without a sandbox, straight into the user's system
//! store, for hosts where no sandbox can start, such as a container that
//! is itself the isolation. See [crate::ClosurePlan::without_sandbox].

use super::{Built, STORE, StorePlan, remove_tree};
use crate::{BuildError, LocalObject};
use BuildError::{Invalid, Unsupported};
use command_fds::{CommandFdExt, FdMapping};
use jdix_store::Object;
use jdix_store::gc::{Lease, Registry, UnrecordedLease};
use jdix_store::system::{Claim, SystemStore};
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
/// plan's ([reserve]), then the output claims'. Input claims stay in this
/// process, so a large closure costs the builder no descriptors.
const LOCK_FDS: i32 = 3;

/// The marker in a build directory whose build hasn't finished. With the
/// plan's lock free ([reserve]), a directory that has it was left by an
/// interrupted build.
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
    /// The plan's lock, on `.<name>.lock` beside the build directory, is
    /// held for the whole build ([reserve]). The builder holds duplicates of
    /// that lock and the output claims' locks from descriptor 3 on. Input claims stay with this process: if it dies, the next sweep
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
    /// read for ten seconds, such as a non-dumpable one: it might hold a
    /// lock unseen. One may be the builder's if it is in the builder's
    /// group, or below the builder or this process with nothing older than
    /// the builder in between. While the build runs this process is a child
    /// subreaper, so what the builder leaves behind is reparented here
    /// rather than to init, and stays below it; this process reaps those it
    /// kills. No other process can have inherited a lock, so others, such
    /// as `sudo` in the same terminal, are left out. One that is exiting is
    /// waited for: its descriptors can't be read once its memory is
    /// released, but close a moment later. A process that left the group and closed the descriptors is
    /// not tracked: with no sandbox, nothing contains it. In a program that
    /// embeds mise-pkg, such a process becomes that program's child when it
    /// outlives the builder, and is not reaped.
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
        mut self,
        open: &dyn Fn() -> io::Result<SystemStore>,
    ) -> Result<Built, BuildError> {
        if self.channel.is_some() {
            // Nothing runs, so there is nothing to hide either.
            return self.execute_built();
        }
        if self.linux32 {
            crate::sandbox::check_linux32()?;
        }
        let system = open()?;
        if !self.kept.is_empty() {
            return Err(Unsupported(
                "an unsandboxed build cannot recreate an output that is already valid".into(),
            ));
        }
        self.render_graphs()?;
        warn(&self);
        // The build directory comes first: another build of this plan in the
        // same builds directory stops here, before it can claim anything.
        let lock = reserve(&self.directory)?;
        let mut keep = Keep::No;
        let result = HeldStore::open(&system).and_then(|store| {
            let (inputs, in_place) = claim_inputs(&system, &store, self.closure.values())?;
            // The inputs used in place are kept from GC until the build ends.
            let registry = match registry(&system) {
                Ok(registry) => registry,
                Err(error) => {
                    release_inputs(inputs)?;
                    return Err(error);
                }
            };
            let mut objects = match kept_inputs(registry.as_ref(), &store, &in_place) {
                Ok(objects) => objects,
                Err(error) => {
                    release_inputs(inputs)?;
                    return Err(error);
                }
            };
            let leases = match lease_inputs(registry.as_ref(), &store, &mut objects) {
                Ok(leases) => leases,
                Err(error) => {
                    release_inputs(inputs)?;
                    return Err(error);
                }
            };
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
            let result = match outputs {
                Ok(outputs) => {
                    self.run_unsandboxed(&store, &lock, outputs, inputs, &mut keep, open)
                }
                Err(error) => {
                    release_inputs(inputs)?;
                    Err(error)
                }
            };
            // Processes the builder started may still read the inputs: keep
            // them until this process exits.
            if !matches!(keep, Keep::No) {
                std::mem::forget(leases);
            }
            result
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
        if !holds_lock(Path::new("/proc/self"), &lock.as_raw_fd().to_string())? {
            return Err(Unsupported(
                "an unsandboxed build needs /proc/<pid>/fdinfo to show file locks, \
                 to find what the builder started"
                    .into(),
            ));
        }
        let mut command = self.host_command(&build, &locks)?;
        let mut capture = super::log::Capture::attach(
            &mut command,
            super::log::display_name(self.outputs.values().map(String::as_str)),
        )?;
        let subreaper = Subreaper::hold()?;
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
            killed: Vec::new(),
            _subreaper: subreaper,
        };
        // Close this process's copies of the builder's descriptors.
        drop(command);
        let status = child
            .wait(capture.as_mut())
            .map_err(|error| self.builder_error("wait for", error));
        // Nothing the builder started may write once a claim is released.
        // If something outlives SIGKILL and holds every lock the builder
        // received, close this process's descriptors without unlocking:
        // the locks then last exactly as long as those processes. If one
        // holds fewer, or the processes can't be listed, keep the claims and
        // the build directory locked until this process exits. Either way,
        // the next build and the next sweep remove what is left after that.
        let settled = child.settle();
        if let Some(capture) = &mut capture {
            let _ = capture.drain_after_exit();
        }
        if let Err(error) = settled {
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
        if let Some(capture) = capture {
            capture.finish();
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
                take_output(&mut claim, &self.directory.join(&name)).map_err(BuildError::from)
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
            crate::output::canonicalize(&self.directory.join(name))?;
        }
        remove_tree(&build)?;
        // The directory now holds only the outputs. With no marker, it is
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
        let mut command = if self.linux32 {
            crate::sandbox::linux32(&self.builder)
        } else {
            Command::new(&self.builder)
        };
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

/// Move the output to `target` through its claim, which first checks that
/// the claim still covers the name, so only this build's output is ever
/// taken. Across file systems the claim copies it instead, with the same
/// checks, under the store lock, and then removes it from the store.
fn take_output(claim: &mut Claim, target: &Path) -> io::Result<()> {
    claim.move_out(target)?;
    // A move and a copy both keep the modes the builder left, such as a directory or file
    // its owner can't read. Canonicalization lists every directory and the
    // audit reads every file, so open them up; canonicalization resets the
    // file modes anyway.
    crate::output::open_up(target)
}

/// The system store's GC registry, if it has one.
fn registry(system: &SystemStore) -> Result<Option<Registry>, BuildError> {
    match Registry::open(&system.path()) {
        Ok(registry) => Ok(Some(registry)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

struct InputLeases<'a> {
    _recorded: Vec<Lease<'a>>,
    _unrecorded: Vec<UnrecordedLease>,
}

enum KeptInput {
    Recorded {
        object: Object,
        refreshed: Option<Object>,
    },
    Unrecorded {
        store_path: String,
        nar_hash: String,
        inode: u64,
        /// Populated only if a concurrent writer records the entry before
        /// `Registry::lease_unrecorded` runs.
        promoted: Option<Object>,
        refreshed: Option<Object>,
    },
}

fn same_identity(a: &Object, b: &Object) -> bool {
    a.store_path == b.store_path
        && a.nar_hash == b.nar_hash
        && a.nar_size == b.nar_size
        && a.references == b.references
}

fn check_nar_hash(store_path: &str, actual: &str, expected: &str) -> Result<(), BuildError> {
    if actual != expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{store_path} in the system store does not have the input's NAR hash {expected}"
            ),
        )
        .into());
    }
    Ok(())
}

fn verify_unrecorded(store: &HeldStore, expected: &LocalObject) -> Result<KeptInput, BuildError> {
    let name = &expected.store_path[STORE.len()..];
    let Some(before) = store.entry(name) else {
        return Err(gone(&expected.store_path));
    };
    let digest = match crate::output::nar_digest::<sha2::Sha256>(&store.path(name)) {
        Ok(digest) => digest,
        Err(_) if store.entry(name).is_none() => return Err(gone(&expected.store_path)),
        Err(error) => return Err(error),
    };
    let Some(after) = store.entry(name) else {
        return Err(gone(&expected.store_path));
    };
    if after.st_ino != before.st_ino {
        return Err(gone(&expected.store_path));
    }
    let actual = super::nix32(&digest.into());
    check_nar_hash(&expected.store_path, &actual, &expected.nar_hash)?;
    Ok(KeptInput::Unrecorded {
        store_path: expected.store_path.clone(),
        nar_hash: expected.nar_hash.clone(),
        inode: after.st_ino,
        promoted: None,
        refreshed: None,
    })
}

/// The objects among the inputs used in place, to lease: recorded local
/// outputs, signed ones (such as cached outputs), and unrecorded entries
/// (which a concurrent warm import or signed install could otherwise record
/// while the builder is still reading them).
fn kept_inputs(
    registry: Option<&Registry>,
    store: &HeldStore,
    in_place: &[&LocalObject],
) -> Result<Vec<KeptInput>, BuildError> {
    let Some(registry) = registry else {
        return Ok(Vec::new());
    };
    let mut objects = Vec::new();
    for expected in in_place {
        if let Some(object) = recorded(registry, &expected.store_path)? {
            check_nar_hash(&expected.store_path, &object.nar_hash, &expected.nar_hash)?;
            objects.push(KeptInput::Recorded {
                object,
                refreshed: None,
            });
        } else {
            objects.push(verify_unrecorded(store, expected)?);
        }
    }
    Ok(objects)
}

/// The object recorded at `path`, preferring a signed proof over a local
/// record the same way [Registry::objects] and root registration do.
fn recorded(registry: &Registry, path: &str) -> io::Result<Option<Object>> {
    match registry.signed(path)? {
        Some(object) => Ok(Some(object)),
        None => registry.local(path),
    }
}

fn lease_recorded<'a>(
    registry: &'a Registry,
    initial: &'a Object,
    refreshed: &'a mut Option<Object>,
) -> Result<Lease<'a>, BuildError> {
    let target = match registry.lease(initial) {
        Ok(lease) => {
            if !recorded(registry, &initial.store_path)?
                .as_ref()
                .is_some_and(|current| same_identity(current, initial))
            {
                return Err(gone(&initial.store_path));
            }
            return Ok(lease);
        }
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            let Some(current) = recorded(registry, &initial.store_path)? else {
                return Err(error.into());
            };
            if same_identity(&current, initial) {
                return Err(error.into());
            }
            check_nar_hash(&initial.store_path, &current.nar_hash, &initial.nar_hash)?;
            refreshed.insert(current)
        }
        Err(error) => return Err(error.into()),
    };
    let lease = registry.lease(target)?;
    if !recorded(registry, &target.store_path)?
        .as_ref()
        .is_some_and(|current| same_identity(current, target))
    {
        return Err(gone(&target.store_path));
    }
    Ok(lease)
}

/// Lease each object, then check it is still the one at its path, as
/// [Registry::local], [Registry::signed] and [Registry::lease_unrecorded] ask:
/// GC may have removed it before the lease, or a concurrent writer may have
/// recorded an unrecorded entry before `lease_unrecorded` took the lock.
fn lease_inputs<'a>(
    registry: Option<&'a Registry>,
    store: &HeldStore,
    objects: &'a mut [KeptInput],
) -> Result<InputLeases<'a>, BuildError> {
    let Some(registry) = registry else {
        return Ok(InputLeases {
            _recorded: Vec::new(),
            _unrecorded: Vec::new(),
        });
    };
    let mut recorded_leases = Vec::new();
    let mut unrecorded_leases = Vec::new();
    for item in objects.iter_mut() {
        let lease = match item {
            KeptInput::Recorded { object, refreshed } => {
                lease_recorded(registry, object, refreshed)?
            }
            KeptInput::Unrecorded {
                store_path,
                nar_hash,
                inode,
                promoted,
                refreshed,
            } => match registry.lease_unrecorded(store_path, nar_hash) {
                Ok(Some(lease)) => {
                    let name = &store_path[STORE.len()..];
                    if store.entry(name).is_none_or(|meta| meta.st_ino != *inode) {
                        return Err(gone(store_path));
                    }
                    unrecorded_leases.push(lease);
                    continue;
                }
                Ok(None) => {
                    let Some(current) = recorded(registry, store_path)? else {
                        return Err(gone(store_path));
                    };
                    check_nar_hash(store_path, &current.nar_hash, nar_hash)?;
                    lease_recorded(registry, promoted.insert(current), refreshed)?
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Err(gone(store_path));
                }
                Err(error) => return Err(error.into()),
            },
        };
        recorded_leases.push(lease);
    }
    Ok(InputLeases {
        _recorded: recorded_leases,
        _unrecorded: unrecorded_leases,
    })
}

fn gone(path: &str) -> BuildError {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!("input {path} left the system store during the build; retry it"),
    )
    .into()
}

/// Release every claim, removing what the build left at each path.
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
/// Returns the claims and the inputs used in place.
fn claim_inputs<'a>(
    system: &SystemStore,
    store: &HeldStore,
    closure: impl IntoIterator<Item = &'a LocalObject>,
) -> Result<(Vec<Claim>, Vec<&'a LocalObject>), BuildError> {
    let mut claims = Vec::new();
    let mut in_place = Vec::new();
    for object in closure {
        if object.path.as_os_str() == object.store_path.as_str() {
            in_place.push(object);
            continue;
        }
        match claim_input(system, store, object) {
            Ok(Some(claim)) => claims.push(claim),
            Ok(None) => in_place.push(object),
            Err(error) => {
                release_inputs(claims)?;
                return Err(error);
            }
        }
    }
    Ok((claims, in_place))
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

/// Copy a private store object, keeping each entry's mode. It never
/// changes the source: an entry it can't read fails.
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
    let _paused = jdix_core::progress::pause();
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
    /// Whether [Self::settle] is done: nothing is left, or nothing but
    /// processes whose descriptors it could not read in time.
    settled: bool,
    /// Whether every process [Self::settle] gave up on holds every lock in
    /// [Self::markers], so that the locks last exactly as long as they do.
    survivors_hold_every_lock: bool,
    /// Pidfds of processes killed and not yet reaped, one per pid.
    killed: Vec<(u32, rustix::fd::OwnedFd)>,
    /// Held until the builder's processes are settled, after the fields
    /// above.
    _subreaper: Subreaper,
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
    /// Wait for the builder itself to exit, draining its captured output when
    /// progress is enabled.
    fn wait(
        &mut self,
        capture: Option<&mut super::log::Capture>,
    ) -> io::Result<std::process::ExitStatus> {
        let mut child = self
            .child
            .take()
            .ok_or_else(|| io::Error::other("builder already waited for"))?;
        match capture {
            Some(capture) => capture.wait_running(&mut child),
            None => child.wait(),
        }
    }

    /// Kill what the builder started until none of it is left: every live
    /// member of its process group, and every other process whose
    /// descriptor shares one of the build's locks, such as one that left
    /// the group with setsid. Zombies don't count: they can't write, and in
    /// a container whose init doesn't reap, they never go away. A process
    /// whose main thread alone has exited is no zombie and counts. A process
    /// that left the group and closed the descriptors is not found. Fails
    /// if /proc can't be listed. Once it succeeds, it does nothing again.
    fn settle(&mut self) -> io::Result<()> {
        if self.settled {
            return Ok(());
        }
        // The first search always runs to its end, however busy the machine
        // is. Only looking again is limited.
        let mut limit = None;
        loop {
            let (left, unreadable) =
                match builder_processes(self.group, &self.markers, self.since, limit) {
                    Ok(scan) => scan,
                    Err(error) => {
                        // Not everything was looked at, but the group can still
                        // be stopped.
                        if let Some(group) = self.group {
                            let _ = rustix::process::kill_process_group(group, Signal::KILL);
                        }
                        return Err(error);
                    }
                };
            let deadline = *limit.get_or_insert_with(|| Instant::now() + Duration::from_secs(10));
            // Once the group has no live member, stop signalling it: its ID
            // could then be reused.
            if !left.iter().any(|found| found.member) {
                self.group = None;
            }
            if left.is_empty() {
                // Everything found is gone. One whose descriptors can't be
                // read may still hold a lock, so the claims stay. It may be
                // about to end or to become readable, so look again until
                // the deadline.
                reap(&mut self.killed);
                let Some(error) = unreadable else {
                    self.settled = true;
                    return Ok(());
                };
                if Instant::now() > deadline {
                    self.settled = true;
                    return Err(error);
                }
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            if let Some(group) = self.group {
                let _ = rustix::process::kill_process_group(group, Signal::KILL);
            }
            for found in &left {
                if let Some(pidfd) = kill(found.pid, self.group, &self.markers, self.since, limit) {
                    track(
                        &mut self.killed,
                        found.pid.as_raw_nonzero().get() as u32,
                        pidfd,
                    );
                }
            }
            reap(&mut self.killed);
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
/// group is still signalled. Fails if /proc can't be read or the `deadline`
/// passes, rather than find nothing.
fn builder_processes(
    group: Option<Pid>,
    markers: &[(u64, u64)],
    since: u64,
    deadline: Option<Instant>,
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
        let process = classify(pid, group.as_deref(), markers, since, deadline);
        in_time(deadline)?;
        match process {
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
/// process that may be the builder's ([may_be_builders]) and whose
/// descriptors can't be read, such as a non-dumpable one: it may hold a
/// lock unseen.
fn classify(
    pid: u32,
    group: Option<&str>,
    markers: &[(u64, u64)],
    since: u64,
    deadline: Option<Instant>,
) -> io::Result<Option<(bool, usize)>> {
    // Zombies don't count: they can't write, and in a container whose init
    // doesn't reap, they never go away.
    let Some(mut stat) = process_stat(pid).filter(|stat| !stat.dead) else {
        return Ok(None);
    };
    let member = group.is_some_and(|group| stat.group == group);
    let main = Path::new("/proc").join(pid.to_string());
    let mut held = vec![false; markers.len()];
    if !stat.main_exited {
        match read_locks(&main, markers, &mut held) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            // Older than the builder, or unrelated to it: not one of its
            // processes.
            Err(_) if !may_be_builders(pid, group, since) => {}
            // Exiting: found, so settling waits until it is gone.
            Err(_) if process_stat(pid).is_some_and(|stat| stat.exiting) => {
                return Ok(Some((member, count(&held))));
            }
            Err(error) => return Err(stat.unreadable(pid, &error)),
        }
        // The main thread may have exited meanwhile, or been replaced by
        // another one that called exec.
        let threads = stat.threads;
        match process_stat(pid).filter(|stat| !stat.dead) {
            Some(now) => stat = now,
            None => return Ok(None),
        }
        stat.threads = stat.threads.max(threads);
    }
    // The main thread's descriptors are the process's, unless it has exited
    // or another thread has made its own copy of them.
    if stat.main_exited || (stat.threads > 1 && may_be_builders(pid, group, since)) {
        match read_threads(pid, &main, markers, &mut held, deadline) {
            Ok(()) => {}
            Err(_) if !may_be_builders(pid, group, since) => {}
            Err(error) => return Err(stat.unreadable(pid, &error)),
        }
    }
    let held = count(&held);
    Ok((member || held > 0).then_some((member, held)))
}

/// Fails once `deadline`, if there is one, has passed.
fn in_time(deadline: Option<Instant>) -> io::Result<()> {
    if deadline.is_some_and(|deadline| Instant::now() > deadline) {
        return Err(io::Error::other(
            "looking for the processes the builder started took too long; \
             the outputs stay claimed until this process exits",
        ));
    }
    Ok(())
}

fn count(held: &[bool]) -> usize {
    held.iter().filter(|held| **held).count()
}

/// Set in `held` each lock in `markers` that a descriptor of any thread of
/// `pid` shares. Fails if a thread's descriptors can't be read, or if
/// threads keep ending while they are read: one may have started another
/// that was not seen.
fn read_threads(
    pid: u32,
    process: &Path,
    markers: &[(u64, u64)],
    held: &mut [bool],
    deadline: Option<Instant>,
) -> io::Result<()> {
    'again: for _ in 0..16 {
        let mut alone = true;
        let threads = match fs::read_dir(process.join("task")) {
            Ok(threads) => threads,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        for thread in threads {
            let Ok(thread) = thread else {
                continue 'again;
            };
            // The main thread stays listed after it has exited, without
            // descriptors.
            if thread.file_name().to_str() == Some(pid.to_string().as_str()) {
                continue;
            }
            alone = false;
            in_time(deadline)?;
            let read = read_locks(&thread.path(), markers, held);
            // Once it is exiting, its descriptors may be gone already.
            if stat_file(&thread.path()).is_none_or(|stat| stat.exiting || stat.dead) {
                if process_stat(pid).is_none_or(|stat| stat.dead) {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(1));
                continue 'again;
            }
            read?;
        }
        if alone {
            // A thread that calls exec becomes the main thread, and brings
            // its descriptors.
            let read = read_locks(process, markers, held);
            match process_stat(pid) {
                Some(stat) if stat.main_exited => continue 'again,
                Some(stat) if !stat.dead => read?,
                _ => {}
            }
        }
        return Ok(());
    }
    Err(io::Error::other("its threads keep changing"))
}

/// Set in `held` each lock in `markers` that a descriptor shares of the
/// process or thread whose directory in /proc is `task`. NotFound if it is
/// gone. Any other error means that a lock may have been missed: the
/// process may turn non-dumpable while its descriptors are read, and then
/// each read fails as the directory would have. A descriptor closed
/// meanwhile holds nothing.
fn read_locks(task: &Path, markers: &[(u64, u64)], held: &mut [bool]) -> io::Result<()> {
    let mut failed = None;
    let mut unreadable = |error: io::Error| {
        if error.kind() != io::ErrorKind::NotFound {
            failed.get_or_insert(error);
        }
    };
    for fd in fs::read_dir(task.join("fd"))? {
        let fd = match fd {
            Ok(fd) => fd,
            Err(error) => {
                unreadable(error);
                continue;
            }
        };
        let meta = match fs::metadata(fd.path()) {
            Ok(meta) => meta,
            Err(error) => {
                unreadable(error);
                continue;
            }
        };
        let Some(index) = markers
            .iter()
            .position(|marker| *marker == (meta.dev(), meta.ino()))
        else {
            continue;
        };
        match holds_lock(task, &fd.file_name().to_string_lossy()) {
            Ok(true) => held[index] = true,
            Ok(false) => {}
            Err(error) => unreadable(error),
        }
    }
    failed.map_or(Ok(()), Err)
}

/// What /proc/<pid>/stat says of a process.
#[derive(Clone)]
struct ProcessStat {
    /// The command's name, which the process chooses itself.
    command: String,
    /// A zombie or dead process: its main thread has exited and no other
    /// thread is left.
    dead: bool,
    /// Its main thread has exited, but another one is left. The kernel shows
    /// the state of the main thread, so it looks like a zombie.
    main_exited: bool,
    /// Its only thread, or for a thread's directory that thread, is exiting
    /// (PF_EXITING): it runs no more code, and its descriptors close
    /// shortly, but once its memory is released they can't be read.
    exiting: bool,
    /// How many threads the process has, with an exited main thread.
    threads: u32,
    parent: u32,
    group: String,
    /// Clock ticks since boot.
    start: u64,
}

impl ProcessStat {
    /// The error for a process that may be the builder's and whose
    /// descriptors can't be read.
    fn unreadable(&self, pid: u32, error: &io::Error) -> io::Error {
        io::Error::new(
            error.kind(),
            format!(
                "process {pid} ({}) started during the build, may come from the builder, and \
                 its descriptors can't be read ({error}), so it may hold the build's locks; \
                 the outputs stay claimed until this process exits",
                self.command.escape_debug()
            ),
        )
    }
}

/// Whether `pid` may be a process the builder started, and so may have
/// inherited its locks: if it is in the builder's process `group` (the
/// builder's own ID), or [below](may_descend) the builder or this process.
///
/// While the build runs this process is a child subreaper ([Subreaper]), so
/// what the builder leaves behind is reparented here rather than to init,
/// and is still found below it. If something in this program ended that,
/// any process may be the builder's.
fn may_be_builders(pid: u32, group: Option<&str>, since: u64) -> bool {
    if let Some(stat) = process_stat(pid) {
        if stat.start < since {
            return false;
        }
        if Some(stat.group.as_str()) == group {
            return true;
        }
    }
    if !matches!(rustix::process::child_subreaper(), Ok(Some(_))) {
        return true;
    }
    let builder = group.and_then(|group| group.parse().ok());
    may_descend(pid, std::process::id(), builder, since, &mut process_stat)
}

/// Whether `pid` may descend from the builder: whether its parents lead to
/// `builder` or to `me`, which adopts what the builder leaves behind,
/// through processes that started at or after `since`, when the builder
/// did. Whatever descends from the builder is younger than it, and so is
/// every process between it and `me`. False only if `read` shows that it
/// doesn't descend from the builder; true if that can't be told.
fn may_descend(
    pid: u32,
    me: u32,
    builder: Option<u32>,
    since: u64,
    read: &mut dyn FnMut(u32) -> Option<ProcessStat>,
) -> bool {
    // Start again whenever a parent exits on the way: its children have
    // another one then.
    'again: for _ in 0..16 {
        let mut child = pid;
        let Some(mut stat) = read(child) else {
            continue;
        };
        for _ in 0..1024 {
            if stat.start < since {
                return false;
            }
            let parent = stat.parent;
            if parent == me || Some(parent) == builder {
                return true;
            }
            // The first process, a kernel thread, or one whose parent is
            // outside this PID namespace. This process is inside.
            if parent == 0 {
                return false;
            }
            let Some(next) = read(parent) else {
                continue 'again;
            };
            // A process gets another parent before its parent's ID can be
            // used again. If it still has this one, `next` describes it.
            if !read(child).is_some_and(|now| now.parent == parent && now.start == stat.start) {
                continue 'again;
            }
            child = parent;
            stat = next;
        }
        return true;
    }
    true
}

fn process_stat(pid: u32) -> Option<ProcessStat> {
    let task = Path::new("/proc").join(pid.to_string());
    let mut stat = stat_file(&task)?;
    // Zero if the main thread was replaced after its state was read, by
    // another one that called exec, or if the process is gone.
    for _ in 0..16 {
        if stat.threads > 0 {
            break;
        }
        stat = stat_file(&task)?;
    }
    // The state is read before the count: if the main thread has exited and
    // is the only one, nothing runs.
    let exited = stat.dead;
    stat.dead = exited && stat.threads == 1;
    stat.main_exited = exited && !stat.dead;
    stat.exiting &= stat.threads == 1;
    Some(stat)
}

/// What the stat file in `task`, the directory in /proc of a process or of
/// one thread, says. `dead` and `exiting` are that thread's own here, and
/// for a process its main thread's.
fn stat_file(task: &Path) -> Option<ProcessStat> {
    // The command's name need not be UTF-8.
    let stat = fs::read(task.join("stat")).ok()?;
    let stat = String::from_utf8_lossy(&stat);
    // The fields after the command's closing parenthesis, from the state.
    let (command, fields) = stat.rsplit_once(')')?;
    let fields: Vec<&str> = fields.split_whitespace().collect();
    Some(ProcessStat {
        command: command.split_once('(')?.1.to_owned(),
        dead: matches!(*fields.first()?, "Z" | "X"),
        main_exited: false,
        exiting: fields.get(6)?.parse::<u32>().ok()? & 0x4 != 0,
        threads: fields.get(17)?.parse().ok()?,
        parent: fields.get(1)?.parse().ok()?,
        group: fields.get(2)?.to_string(),
        start: fields.get(19)?.parse().ok()?,
    })
}

/// Whether descriptor `fd` of the process or thread whose directory in
/// /proc is `task` holds a flock, from its fdinfo, which lists only the
/// locks of that descriptor's open file description.
fn holds_lock(task: &Path, fd: &str) -> io::Result<bool> {
    let info = fs::read_to_string(task.join("fdinfo").join(fd))?;
    Ok(info
        .lines()
        .any(|line| line.starts_with("lock:") && line.contains(" FLOCK ")))
}

/// SIGKILL `pid` through a pidfd, once the process it names is checked to
/// be one of the builder's, so a reused pid is never hit. Returns the pidfd
/// of a process it signalled, through which [reap] reaps exactly that
/// process if it became this process's child.
fn kill(
    pid: Pid,
    group: Option<Pid>,
    markers: &[(u64, u64)],
    since: u64,
    deadline: Option<Instant>,
) -> Option<rustix::fd::OwnedFd> {
    let group = group.map(|group| group.as_raw_nonzero().to_string());
    match rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()) {
        Ok(pidfd) => {
            let pid = pid.as_raw_nonzero().get() as u32;
            if let Ok(Some(_)) = classify(pid, group.as_deref(), markers, since, deadline) {
                let _ = rustix::process::pidfd_send_signal(&pidfd, Signal::KILL);
                return Some(pidfd);
            }
            None
        }
        // Linux before 5.3 has no pidfds.
        Err(rustix::io::Errno::NOSYS) => {
            let _ = rustix::process::kill_process(pid, Signal::KILL);
            None
        }
        Err(_) => None,
    }
}

/// Track the pidfd of a killed process, replacing any earlier one for the
/// same pid, so a process that survives many rounds of settling holds one
/// descriptor. A pid is reused only once its process was reaped, so an
/// earlier pidfd for it never names a process still to reap.
fn track(killed: &mut Vec<(u32, rustix::fd::OwnedFd)>, pid: u32, pidfd: rustix::fd::OwnedFd) {
    killed.retain(|(tracked, _)| *tracked != pid);
    killed.push((pid, pidfd));
}

/// Reap each killed process that has exited and is this process's child,
/// adopted as [Subreaper], keeping the others. One whose parent still runs
/// is not this process's child yet (ECHILD); it is kept, since once that
/// parent exits it is adopted here. A pidfd names one process, so another
/// child, such as one another thread waits for, is never reaped.
fn reap(killed: &mut Vec<(u32, rustix::fd::OwnedFd)>) {
    use rustix::process::{WaitId, WaitIdOptions, waitid};
    killed.retain(|(_, pidfd)| {
        loop {
            match waitid(
                WaitId::PidFd(pidfd.as_fd()),
                WaitIdOptions::EXITED | WaitIdOptions::NOHANG,
            ) {
                Ok(None) | Err(rustix::io::Errno::CHILD) => return true,
                Err(rustix::io::Errno::INTR) => {}
                Ok(Some(_)) | Err(_) => return false,
            }
        }
    });
}

/// Keeps this process a child subreaper while any unsandboxed build runs,
/// so a process the builder leaves behind is reparented here rather than
/// to init, and is still found below this process. A subreaper set before
/// the first build is left as it is.
struct Subreaper;

/// How many builds hold [Subreaper], and whether the first one set it.
static SUBREAPERS: std::sync::Mutex<(usize, bool)> = std::sync::Mutex::new((0, false));

impl Subreaper {
    fn hold() -> io::Result<Self> {
        let mut state = SUBREAPERS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.0 == 0 {
            state.1 = rustix::process::child_subreaper()?.is_none();
            if state.1 {
                rustix::process::set_child_subreaper(Some(rustix::process::getpid()))?;
            }
        }
        state.0 += 1;
        Ok(Self)
    }
}

impl Drop for Subreaper {
    fn drop(&mut self) {
        let mut state = SUBREAPERS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.0 -= 1;
        if state.0 == 0 && state.1 {
            let _ = rustix::process::set_child_subreaper(None);
        }
    }
}

/// Take the plan's build directory, returning the lock that holds it: an
/// exclusive lock on `.<name>.lock` beside it, a file never removed, so the
/// lock alone decides which build owns the name. Another build holding it
/// is Occupied. Holding it, every reservation left unpublished is
/// abandoned and removed, and a directory with the [LOCK] marker is an
/// interrupted build's and is removed too. A directory without one holds a
/// finished build's outputs and is Occupied. The new directory is made with
/// its marker under a temporary name, then renamed into place.
fn reserve(directory: &Path) -> Result<fs::File, BuildError> {
    let (Some(parent), Some(base)) = (
        directory.parent(),
        directory.file_name().and_then(|name| name.to_str()),
    ) else {
        let shown = directory.display();
        return Err(Invalid(format!("invalid build directory {shown}")));
    };
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(parent.join(format!(".{base}.lock")))?;
    // A child another thread forks shares this process's descriptors until
    // it execs, so a lock a build of this plan just dropped can stay held
    // for a moment. Another build holds it far longer.
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(fs::TryLockError::WouldBlock) => {
                return Err(BuildError::Occupied(directory.to_owned()));
            }
            Err(fs::TryLockError::Error(error)) => return Err(error.into()),
        }
    }
    let prefix = format!(".{base}.reserve-");
    for name in names(parent)? {
        if name.to_str().is_some_and(|name| name.starts_with(&prefix)) {
            remove_tree(&parent.join(name))?;
        }
    }
    match fs::symlink_metadata(directory) {
        Ok(meta) if meta.is_dir() => match fs::symlink_metadata(directory.join(LOCK)) {
            Ok(_) => remove_tree(directory)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(BuildError::Occupied(directory.to_owned()));
            }
            Err(error) => return Err(error.into()),
        },
        Ok(_) => return Err(BuildError::Occupied(directory.to_owned())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let staged = tempfile::Builder::new()
        .prefix(&prefix)
        .tempdir_in(parent)?;
    fs::write(staged.path().join(LOCK), "")?;
    match publish_dir(staged.path(), directory) {
        Ok(()) => {
            // Renamed: nothing is left at the temporary path to remove.
            let _ = staged.keep();
            Ok(lock)
        }
        // Not another build, which would hold the lock.
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            Err(BuildError::Occupied(directory.to_owned()))
        }
        Err(error) => Err(error.into()),
    }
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
}

#[cfg(test)]
mod tests;
