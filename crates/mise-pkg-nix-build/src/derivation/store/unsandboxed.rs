//! Store-path builds without a sandbox, straight into the user's system
//! store, for hosts where no sandbox can start, such as a container that
//! is itself the isolation. See [crate::ClosurePlan::without_sandbox].

use super::{Built, STORE, StorePlan, remove_tree};
use crate::{BuildError, LocalObject, SandboxError};
use BuildError::{Invalid, Unsupported};
use mise_pkg_store::system::SystemStore;
use rustix::process::{Pid, Signal};
use std::collections::BTreeMap;
use std::fs::{self, File, TryLockError};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Markers of outputs an unsandboxed build is creating in the system
/// store, in the private builds directory, one locked file per output.
const CLAIMS: &str = ".mise-pkg-unsandboxed";

impl StorePlan {
    /// Run the builder on the host, without any sandbox, writing its outputs
    /// straight into the system store at `/nix/store`. The builder sees the
    /// host's files, network, users and `/bin/sh`, runs as this user, and can
    /// change anything this user can, the whole system store included. Its
    /// environment is the derivation's alone, with `/build` replaced by a
    /// fresh private build directory, as Nix does with `sandbox = false`.
    ///
    /// Every input is published in the system store first. Each output is
    /// claimed before the builder starts: its store path must not exist, and
    /// a locked marker in the builds directory records that this build may
    /// create it. A failed or interrupted build removes what it created, and
    /// the next unsandboxed build removes what a killed one left. After a
    /// successful build, the outputs move to the private build directory and
    /// the marker goes, so the store path stays absent until the audit has
    /// passed and the realization imports the output by its NAR hash.
    pub(crate) fn execute_unsandboxed(self) -> Result<Built, BuildError> {
        self.execute_unsandboxed_in(Path::new(STORE), &|| {
            SystemStore::open().map(drop).map_err(io::Error::from)
        })
    }

    pub(super) fn execute_unsandboxed_in(
        self,
        store: &Path,
        check: &dyn Fn() -> io::Result<()>,
    ) -> Result<Built, BuildError> {
        check()?;
        if !self.kept.is_empty() {
            return Err(Unsupported(
                "an unsandboxed build cannot recreate an output that is already valid".into(),
            ));
        }
        warn(&self);
        let builds = self
            .directory
            .parent()
            .ok_or_else(|| Invalid("expected a private build directory".into()))?;
        let closure: Vec<LocalObject> = self.closure.values().cloned().collect();
        crate::closure::publish_in_system_store(closure)?;
        let claims = Claims::take(builds, store, &self.outputs)?;
        match fs::create_dir(&self.directory) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                return Err(BuildError::Occupied(self.directory));
            }
            result => result?,
        }
        let result = self.run_unsandboxed(store, check);
        if result.is_err() {
            let _ = remove_tree(&self.directory);
        }
        // Remove whatever is still in the store, then the markers.
        claims.release()?;
        result
    }

    fn run_unsandboxed(
        &self,
        store: &Path,
        check: &dyn Fn() -> io::Result<()>,
    ) -> Result<Built, BuildError> {
        let build = self.directory.join("build");
        fs::DirBuilder::new().mode(0o700).create(&build)?;
        for (file, text) in &self.build_files {
            let path = build.join(file);
            fs::write(&path, text)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        }
        let mut command = self.host_command(&build)?;
        let mut child = Reap(Some(command.spawn().map_err(SandboxError::Launch)?));
        drop(command);
        let status = child.wait()?;
        if !status.success() {
            return Err(BuildError::Failed(status));
        }
        // The store must still be this user's system store before its
        // contents are trusted as this build's outputs.
        check()?;
        for name in self.outputs.values() {
            let source = store.join(name);
            let target = self.directory.join(name);
            if source.symlink_metadata().is_err() {
                return Err(BuildError::Output(source));
            }
            move_tree(&source, &target)?;
            crate::output::canonicalize(&target, 0)?;
        }
        remove_tree(&build)?;
        self.audit()
    }

    /// The builder with the derivation's environment only, in its own
    /// process group, reading nothing and writing to the caller's stderr.
    fn host_command(&self, build: &Path) -> Result<Command, BuildError> {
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
        Ok(command)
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

/// The outputs one build may create in the store, each held through a
/// locked marker. Created store paths are removed on [Claims::release] or
/// drop, unless the build moved them out.
pub(super) struct Claims {
    store: PathBuf,
    markers: PathBuf,
    held: Vec<(String, File)>,
}

impl Claims {
    /// Clear what killed builds left, then claim each output. A store path
    /// that already exists, or that another live build claims, refuses the
    /// build and leaves that path alone.
    pub(super) fn take(
        builds: &Path,
        store: &Path,
        outputs: &BTreeMap<String, String>,
    ) -> Result<Self, BuildError> {
        let markers = builds.join(CLAIMS);
        match fs::DirBuilder::new().mode(0o700).create(&markers) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            result => result?,
        }
        sweep(&markers, store)?;
        let mut claims = Self {
            store: store.to_owned(),
            markers,
            held: Vec::new(),
        };
        for name in outputs.values() {
            super::store_name(&format!("{STORE}{name}"))?;
            let marker = claims.markers.join(name);
            let file = match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&marker)
            {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    return Err(Invalid(format!(
                        "another unsandboxed build is creating {STORE}{name}"
                    )));
                }
                result => result?,
            };
            match file.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => {
                    return Err(Invalid(format!(
                        "another unsandboxed build is creating {STORE}{name}"
                    )));
                }
                Err(TryLockError::Error(e)) => return Err(e.into()),
            }
            // A sweep may have taken the new marker for a dead build's
            // between its creation and the lock, and removed it.
            let (held, now) = (file.metadata()?, marker.symlink_metadata()?);
            if (held.dev(), held.ino()) != (now.dev(), now.ino()) {
                return Err(Invalid(format!(
                    "the claim on {STORE}{name} was removed while it was taken"
                )));
            }
            if store.join(name).symlink_metadata().is_ok() {
                // Not this build's: never remove it.
                fs::remove_file(&marker)?;
                return Err(Invalid(format!(
                    "{STORE}{name} already exists; an unsandboxed build never replaces a \
                     store object"
                )));
            }
            claims.held.push((name.clone(), file));
        }
        Ok(claims)
    }

    /// Remove each claimed store path that is still there, then its marker.
    pub(super) fn release(mut self) -> io::Result<()> {
        self.release_all()
    }

    fn release_all(&mut self) -> io::Result<()> {
        while let Some((name, file)) = self.held.pop() {
            remove_tree(&self.store.join(&name))?;
            fs::remove_file(self.markers.join(&name))?;
            drop(file);
        }
        Ok(())
    }
}

impl Drop for Claims {
    fn drop(&mut self) {
        let _ = self.release_all();
    }
}

/// Remove the store paths of claims no live build holds, and their markers.
/// A marker exists only while its store path was this tool's partial output.
fn sweep(markers: &Path, store: &Path) -> io::Result<()> {
    for entry in fs::read_dir(markers)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if super::store_name(&format!("{STORE}{name}")).is_err() {
            continue;
        }
        let file = File::open(entry.path())?;
        match file.try_lock() {
            Ok(()) => {
                remove_tree(&store.join(name))?;
                fs::remove_file(entry.path())?;
            }
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(e)) => return Err(e),
        }
    }
    Ok(())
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
