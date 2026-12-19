//! Store-path builds without a sandbox, straight into the user's system
//! store, for hosts where no sandbox can start, such as a container that
//! is itself the isolation. See [crate::ClosurePlan::without_sandbox].

use super::{Built, STORE, StorePlan, remove_tree};
use crate::{BuildError, LocalObject, SandboxError};
use BuildError::{Invalid, Unsupported};
use command_fds::{CommandFdExt, FdMapping};
use mise_pkg_store::system::{Claim, SystemStore};
use rustix::process::{Pid, Signal};
use std::fs;
use std::io;
use std::os::fd::AsFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The first descriptor at which the builder receives the claims' locks.
const CLAIM_FDS: i32 = 3;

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
    /// released, every installation and import refuses that path. The
    /// builder holds duplicates of the claims' locks
    /// from descriptor 3 on, so if this process dies, the claims stay live
    /// while any process that kept that descriptor runs, and only then does
    /// the next claim's sweep remove what it wrote. When the builder exits,
    /// its process group and every process still holding a claim's
    /// descriptor, including one that left the group, are killed and gone
    /// before any claim is released. A process that both leaves the group
    /// and closes the descriptor is not tracked: with no sandbox, nothing
    /// contains it. After a successful build, each output moves to the
    /// private build directory and its claim is released at once, so the
    /// store path stays empty until the audit has passed and the realization
    /// imports the output by its NAR hash.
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
        match fs::create_dir(&self.directory) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                return Err(BuildError::Occupied(self.directory));
            }
            result => result?,
        }
        let result = claim_inputs(&system, self.closure.values()).and_then(|inputs| {
            let outputs = self
                .outputs
                .values()
                .map(|name| Ok((name.clone(), system.claim(&format!("{STORE}{name}"))?)))
                .collect::<Result<Vec<_>, BuildError>>();
            match outputs {
                Ok(outputs) => self.run_unsandboxed(outputs, inputs, open),
                Err(error) => {
                    release_inputs(inputs)?;
                    Err(error)
                }
            }
        });
        if result.is_err() {
            let _ = remove_tree(&self.directory);
        }
        result
    }

    fn run_unsandboxed(
        &self,
        claims: Vec<(String, Claim)>,
        inputs: Vec<Claim>,
        open: &dyn Fn() -> io::Result<SystemStore>,
    ) -> Result<Built, BuildError> {
        let build = self.directory.join("build");
        fs::DirBuilder::new().mode(0o700).create(&build)?;
        for (file, text) in &self.build_files {
            let path = build.join(file);
            fs::write(&path, text)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        }
        let locks: Vec<&Claim> = claims
            .iter()
            .map(|(_, claim)| claim)
            .chain(&inputs)
            .collect();
        let markers = locks
            .iter()
            .map(|claim| {
                let stat = rustix::fs::fstat(claim)?;
                Ok((stat.st_dev as u64, stat.st_ino as u64))
            })
            .collect::<io::Result<Vec<_>>>()?;
        let mut command = self.host_command(&build, &locks)?;
        let spawned = command.spawn().map_err(SandboxError::Launch)?;
        let mut child = Reap {
            group: Pid::from_child(&spawned),
            child: Some(spawned),
            markers,
        };
        // Close this process's copies of the builder's descriptors.
        drop(command);
        let status = child.wait();
        // Nothing the builder started may write once a claim is released.
        // If something outlives SIGKILL, keep the claims locked until this
        // process exits; the sweep after that one exits removes the output.
        if let Err(error) = child.settle() {
            std::mem::forget(claims);
            std::mem::forget(inputs);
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
        // contents are trusted as this build's outputs.
        if let Err(error) = open() {
            release(claims)?;
            return Err(error.into());
        }
        let mut claims = claims.into_iter();
        while let Some((name, claim)) = claims.next() {
            let source = claim.path();
            let moved = if source.symlink_metadata().is_err() {
                Err(BuildError::Output(source))
            } else {
                move_tree(&source, &self.directory.join(&name)).map_err(BuildError::from)
            };
            // Release before anything slower, so a kill from here on leaves no
            // claim that a later sweep could take for this build's.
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
        self.audit()
    }

    /// The builder with the derivation's environment only, in its own
    /// process group, reading nothing and writing to the caller's stderr.
    /// It receives the claims' locks, outputs' then inputs', from
    /// [CLAIM_FDS] on and nothing else.
    fn host_command(&self, build: &Path, claims: &[&Claim]) -> Result<Command, BuildError> {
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
        let mappings = claims
            .iter()
            .zip(CLAIM_FDS..)
            .map(|(claim, child_fd)| {
                Ok(FdMapping {
                    parent_fd: claim.as_fd().try_clone_to_owned()?,
                    child_fd,
                })
            })
            .collect::<io::Result<Vec<_>>>()?;
        command.fd_mappings(mappings).map_err(io::Error::other)?;
        Ok(command)
    }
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
fn claim_inputs<'a>(
    system: &SystemStore,
    closure: impl IntoIterator<Item = &'a LocalObject>,
) -> Result<Vec<Claim>, BuildError> {
    let mut claims = Vec::new();
    for object in closure {
        if object.path.as_os_str() == object.store_path.as_str() {
            continue;
        }
        match claim_input(system, object) {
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

fn claim_input(system: &SystemStore, object: &LocalObject) -> Result<Option<Claim>, BuildError> {
    let claim = match system.claim(&object.store_path) {
        Ok(claim) => claim,
        // In the store already: the import checks it has this NAR hash and
        // leaves it in place.
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            crate::closure::publish_in_system_store(vec![object.clone()], system)?;
            return Ok(None);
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
    };
    let path = claim.path();
    let copied = copy_input(&object.path, &path, 0)
        .map_err(BuildError::from)
        .and_then(|()| {
            let digest = crate::output::nar_digest::<sha2::Sha256>(&path)?;
            match super::nix32(&digest.into()) == object.nar_hash {
                true => Ok(()),
                false => Err(BuildError::Output(object.path.clone())),
            }
        });
    match copied {
        Ok(()) => Ok(Some(claim)),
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
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            copy_input(&entry.path(), &target.join(entry.file_name()), depth + 1)?;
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

/// The builder, owned from its start. On every return its process group,
/// and any process holding one of the claims' lock files open, is killed.
struct Reap {
    child: Option<std::process::Child>,
    group: Pid,
    /// The device and inode of each claim's marker.
    markers: Vec<(u64, u64)>,
}

impl Reap {
    /// Wait for the builder itself to exit.
    fn wait(&mut self) -> Result<std::process::ExitStatus, BuildError> {
        let mut child = self
            .child
            .take()
            .ok_or_else(|| Invalid("builder already waited for".into()))?;
        Ok(child.wait().map_err(SandboxError::Launch)?)
    }

    /// Kill what the builder started until none of it is left: every live
    /// member of its process group, and every other process holding a
    /// claim's marker open, such as one that left the group with setsid.
    /// Zombies don't count: they can't write, and in a container whose init
    /// doesn't reap, they never go away. A process that left the group and
    /// closed the descriptor is not found.
    fn settle(&self) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(10);
        // Once the group has no live member, stop signalling it: its ID
        // could then be reused.
        let mut group = Some(self.group);
        loop {
            if let Some(group) = group {
                let _ = rustix::process::kill_process_group(group, Signal::KILL);
            }
            let left = builder_processes(group, &self.markers);
            if !left.iter().any(|(_, member)| *member) {
                group = None;
            }
            if left.is_empty() {
                return Ok(());
            }
            for (pid, _) in &left {
                let _ = rustix::process::kill_process(*pid, Signal::KILL);
            }
            if Instant::now() > deadline {
                return Err(io::Error::other(format!(
                    "processes the builder started are still running after SIGKILL \
                     ({:?}); their outputs stay claimed until they exit",
                    left.iter()
                        .map(|(pid, _)| pid.as_raw_nonzero())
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
            let _ = rustix::process::kill_process_group(self.group, Signal::KILL);
            let _ = child.wait();
        }
        let _ = self.settle();
    }
}

/// This user's other processes that are live members of `group` or hold
/// one of `markers` open, from /proc, each with whether it is a member.
fn builder_processes(group: Option<Pid>, markers: &[(u64, u64)]) -> Vec<(Pid, bool)> {
    let me = std::process::id();
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let group = group.map(|group| group.as_raw_nonzero().to_string());
    entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        .filter(|&pid| pid != me)
        .filter_map(|pid| {
            let proc = Path::new("/proc").join(pid.to_string());
            // The state and process group follow the command's closing
            // parenthesis.
            let member = fs::read_to_string(proc.join("stat")).is_ok_and(|stat| {
                let mut fields = stat
                    .rsplit_once(')')
                    .map_or("", |(_, rest)| rest)
                    .split_whitespace();
                let state = fields.next();
                let pgrp = fields.nth(1);
                !matches!(state, None | Some("Z" | "X"))
                    && pgrp.is_some()
                    && pgrp == group.as_deref()
            });
            let holder = fs::read_dir(proc.join("fd")).is_ok_and(|fds| {
                fds.flatten().any(|fd| {
                    fs::metadata(fd.path())
                        .is_ok_and(|meta| markers.contains(&(meta.dev(), meta.ino())))
                })
            });
            (member || holder).then(|| Some((Pid::from_raw(pid as i32)?, member)))?
        })
        .collect()
}

/// Move an output out of the store: a rename, or a copy and removal when
/// the build directory is on another file system.
fn move_tree(source: &Path, target: &Path) -> io::Result<()> {
    const EXDEV: i32 = 18;
    match fs::rename(source, target) {
        Err(e) if e.raw_os_error() == Some(EXDEV) => {
            copy_tree(source, target, 0)?;
            remove_tree(source)
        }
        result => result,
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
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            copy_tree(&entry.path(), &target.join(entry.file_name()), depth + 1)?;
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
