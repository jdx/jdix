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
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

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
    /// Every input is published in the system store first. Each output is
    /// then claimed through [SystemStore::claim]: its store path must be
    /// empty, and until the claim is released, every installation and import
    /// refuses that path. The builder holds duplicates of the claims' locks
    /// from descriptor 3 on, so if this process dies, the claims stay live
    /// until every process the builder started has exited, and only then
    /// does the next claim's sweep remove what it wrote. After a successful
    /// build, each output moves to the private build directory and its claim
    /// is released at once, so the store path stays empty until the audit
    /// has passed and the realization imports the output by its NAR hash.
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
        let closure: Vec<LocalObject> = self.closure.values().cloned().collect();
        // Publishing waits on the store lock, so it finishes before any claim.
        crate::closure::publish_in_system_store(closure, &system)?;
        // The build directory comes first: another build of this plan in the
        // same builds directory stops here, before it can claim anything.
        match fs::create_dir(&self.directory) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                return Err(BuildError::Occupied(self.directory));
            }
            result => result?,
        }
        let result = self
            .outputs
            .values()
            .map(|name| Ok((name.clone(), system.claim(&format!("{STORE}{name}"))?)))
            .collect::<Result<Vec<_>, BuildError>>()
            .and_then(|claims| self.run_unsandboxed(claims, open));
        if result.is_err() {
            let _ = remove_tree(&self.directory);
        }
        result
    }

    fn run_unsandboxed(
        &self,
        claims: Vec<(String, Claim)>,
        open: &dyn Fn() -> io::Result<SystemStore>,
    ) -> Result<Built, BuildError> {
        let build = self.directory.join("build");
        fs::DirBuilder::new().mode(0o700).create(&build)?;
        for (file, text) in &self.build_files {
            let path = build.join(file);
            fs::write(&path, text)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        }
        let mut command = self.host_command(&build, &claims)?;
        let mut child = Reap(Some(command.spawn().map_err(SandboxError::Launch)?));
        // Close this process's copies of the builder's descriptors.
        drop(command);
        let status = child.wait()?;
        if !status.success() {
            release(claims)?;
            return Err(BuildError::Failed(status));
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
    /// It receives the claims' locks from [CLAIM_FDS] on and nothing else.
    fn host_command(
        &self,
        build: &Path,
        claims: &[(String, Claim)],
    ) -> Result<Command, BuildError> {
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
            .map(|((_, claim), child_fd)| {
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

/// The builder, owned from its start: on every return its process group
/// is killed, so nothing it started keeps writing to the store, and it is
/// waited for.
struct Reap(Option<std::process::Child>);

impl Reap {
    fn wait(&mut self) -> Result<std::process::ExitStatus, BuildError> {
        let child = self
            .0
            .as_mut()
            .ok_or_else(|| Invalid("builder already waited for".into()))?;
        let status = child.wait().map_err(SandboxError::Launch)?;
        kill_group(child);
        self.0 = None;
        Ok(status)
    }
}

impl Drop for Reap {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            kill_group(&child);
            let _ = child.wait();
        }
    }
}

fn kill_group(child: &std::process::Child) {
    let _ = rustix::process::kill_process_group(Pid::from_child(child), Signal::KILL);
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
    if meta.is_symlink() {
        std::os::unix::fs::symlink(fs::read_link(source)?, target)
    } else if meta.is_dir() {
        fs::DirBuilder::new().mode(0o700).create(target)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            copy_tree(&entry.path(), &target.join(entry.file_name()), depth + 1)?;
        }
        Ok(())
    } else if meta.is_file() {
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
