//! macOS store-path builds. Without root there is no `/nix/store`, and
//! Seatbelt cannot mount objects anywhere. Instead, copy the closure into a
//! private directory with a name exactly as long as `/nix/store`,
//! keeping each object's `<hash>-<name>`, run the builder there and copy its
//! outputs back with only the store directory changed in their bytes.

use super::{Built, STORE, StorePlan, bound_name, references, relocation_trees, remove_tree};
use crate::BuildError::{self, Invalid, Unsupported};
use crate::{SandboxError, output, sandbox};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::process::{Pid, Signal};
use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

/// The build directory inside the private store directory is this and a
/// digest of the first output's name, the same in every build of a
/// derivation. It cannot name a store object, and no reference scan takes
/// it for one, as it is not any object's hash part. Anything a build
/// records about it is restored as `/nix/store/.build-<digest>`. A process
/// that outlived a build of another derivation whose store directory has
/// the same name cannot reach it.
const BUILD: &str = ".build-";

#[cfg(test)]
mod tests;

/// Where the outputs move inside the private store directory once the
/// builder exits. The sandbox cannot write there, so a process the builder
/// left running can no longer change them, even through an open directory:
/// Seatbelt checks each path when it is used.
const DONE: &str = ".done";

/// The extended attribute that marks a private store directory as this
/// executor's. Only a directory carrying it is ever emptied and reused.
const MARKER: &str = "dev.mise-pkg.store";

impl StorePlan {
    pub(super) fn run(&self) -> Result<Built, BuildError> {
        let host_shell = self.host_shell()?;
        let (store, lock) = self.reserve()?;
        let physical = store.canonicalize()?;
        let result = self.run_in(&store, &physical, host_shell);
        // Builders can leave read-only directories behind. Remove the
        // directory before unlocking it, so that a waiting build of the
        // same derivation starts again in a new one.
        let cleanup = remove_tree(&physical);
        drop(lock);
        let built = result?;
        cleanup?;
        Ok(built)
    }

    /// Lock this derivation's private store directory, `/tmp/` and the
    /// first five characters of its first output's hash: exactly as long as
    /// `/nix/store`. Every build of a derivation sees the same directory, so
    /// tools that hash the paths they see, such as linkers computing Mach-O
    /// UUIDs, still produce the same bytes, even through `realpath`. A new
    /// directory is marked as this executor's and locked before it is moved
    /// into place. Another build that finds it waits for the lock. A build
    /// removes its directory before unlocking it, so one still there once
    /// the lock is free was left by a build that did not finish, whose
    /// processes may still be able to write to it: that fails the build, as
    /// does anything else at the path.
    fn reserve(&self) -> Result<(PathBuf, fs::File), BuildError> {
        let first = self.outputs.values().next();
        let name = first
            .and_then(|name| name.get(..5))
            .ok_or_else(|| Invalid("no outputs".into()))?;
        let store = Path::new("/tmp").join(name);
        // The plan created the build's directory, so it shows this user.
        let uid = fs::metadata(&self.directory)?.uid();
        loop {
            let fresh = tempfile::Builder::new()
                .prefix("mise-pkg-store-")
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir_in("/tmp")?;
            rustix::fs::setxattr(fresh.path(), MARKER, b"1", rustix::fs::XattrFlags::empty())
                .map_err(io::Error::from)?;
            let lock = fs::File::open(fresh.path())?;
            lock.lock()?;
            let cwd = rustix::fs::CWD;
            match rustix::fs::renameat_with(
                cwd,
                fresh.path(),
                cwd,
                &store,
                rustix::fs::RenameFlags::NOREPLACE,
            ) {
                Ok(()) => {
                    // Now at `store`: keep the guard from removing it.
                    let _ = fresh.keep();
                    return Ok((store, lock));
                }
                Err(rustix::io::Errno::EXIST) => drop(lock),
                Err(e) => return Err(io::Error::from(e).into()),
            }
            let found = match store.symlink_metadata() {
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                found => found?,
            };
            // The build holding the directory may remove it at any point.
            let marked = match rustix::fs::lgetxattr_query(&store, MARKER) {
                Ok(_) => true,
                Err(rustix::io::Errno::NOENT) => continue,
                Err(_) => false,
            };
            if !found.is_dir() || found.uid() != uid || found.mode() & 0o7777 != 0o700 || !marked {
                return Err(Invalid(format!(
                    "{} is not a private store directory of this user",
                    store.display()
                )));
            }
            let other = match fs::File::open(&store) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                other => other?,
            };
            other.lock()?;
            match store.symlink_metadata() {
                Ok(now) if (now.dev(), now.ino()) == (found.dev(), found.ino()) => {
                    return Err(Invalid(format!(
                        "{} was left by a build that did not finish. Make sure none of its \
                         processes still run, then remove it.",
                        store.display()
                    )));
                }
                Ok(_) => continue,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Seatbelt cannot place a store object at a sandbox path. Darwin's
    /// stdenv lists the host's `/bin/sh` among its impure host dependencies,
    /// and Nix's own Darwin sandbox allows it, so serve that one from the host.
    fn host_shell(&self) -> Result<bool, BuildError> {
        let mut host_shell = false;
        for (target, _) in &self.sandbox_paths {
            if target != "/bin/sh" {
                return Err(Unsupported(format!(
                    "sandbox path {target} on macOS: only the host /bin/sh is available"
                )));
            }
            host_shell = true;
        }
        Ok(host_shell)
    }

    /// See [BUILD].
    fn build_name(&self) -> Result<String, BuildError> {
        use sha2::{Digest, Sha256};

        let first = self
            .outputs
            .values()
            .next()
            .ok_or_else(|| Invalid("no outputs".into()))?;
        let digest = Sha256::digest(format!("mise-pkg build directory\0{first}"));
        Ok(format!("{BUILD}{}", hex::encode(&digest[..16])))
    }

    fn run_in(&self, store: &Path, physical: &Path, host_shell: bool) -> Result<Built, BuildError> {
        let store_text = store
            .to_str()
            .ok_or_else(|| Invalid("non-UTF-8 store directory".into()))?;
        let trees = relocation_trees(self.closure.values());
        mise_pkg_relocate::relocate_store(&trees, store)?;

        let build_name = self.build_name()?;
        let build = physical.join(&build_name);
        fs::DirBuilder::new().mode(0o700).create(&build)?;
        for (file, text) in &self.build_files {
            let path = build.join(file);
            fs::write(&path, self.local(text, store_text)?)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        }
        let top = format!("{store_text}/{build_name}");
        let mut command = Command::new(self.local(&self.builder, store_text)?);
        command.env_clear();
        for arg in &self.args {
            command.arg(self.local(arg, store_text)?);
        }
        for (key, value) in &self.env {
            let value = match value.strip_prefix("/build") {
                Some(rest) if self.build_paths.contains(key) => format!("{top}{rest}"),
                _ => self.local(value, store_text)?,
            };
            command.env(key, value);
        }
        command.env("NIX_STORE", store);

        let read: Vec<PathBuf> = self
            .closure
            .keys()
            .map(|name| physical.join(name))
            .collect();
        let write: Vec<PathBuf> = self
            .outputs
            .values()
            .map(|name| physical.join(name))
            .chain([build.clone()])
            .collect();
        let mut sandboxed =
            sandbox::isolate_store_command(&read, &write, store, &build, host_shell, &command)?;
        // Like Nix, give the builder a pipe for its output, never this
        // process's stderr: LLVM tools fail when they cannot inspect their
        // output stream, and a log file outside the sandbox hides it.
        let (log, writer) = io::pipe()?;
        sandboxed
            .stdin(Stdio::null())
            .stdout(writer.try_clone()?)
            .stderr(writer)
            .process_group(0);
        let mut child = sandboxed.spawn().map_err(SandboxError::Launch)?;
        // Close the parent's write ends so the log ends with the build.
        drop(sandboxed);
        let (finished, logged) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        // Stop the reader on every return, also an early error while a
        // process that left the group holds the log open.
        let _stop = StopOnDrop(stop.clone());
        let reader = thread::spawn({
            let stop = stop.clone();
            move || {
                forward(log, &stop);
                let _ = finished.send(());
            }
        });
        let status = child.wait().map_err(SandboxError::Launch)?;
        // Stop what the builder left running in its process group, then
        // move the outputs out of reach of anything that left the group
        // before waiting for the rest of the log, which such a process may
        // hold open: stop waiting for it after a moment.
        let _ = rustix::process::kill_process_group(Pid::from_child(&child), Signal::KILL);
        let outputs: BTreeSet<&str> = self.outputs.values().map(String::as_str).collect();
        let done = physical.join(DONE);
        fs::DirBuilder::new().mode(0o700).create(&done)?;
        for name in &outputs {
            match fs::rename(physical.join(name), done.join(name)) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                result => result?,
            }
        }
        // A reader still blocked in a write to the caller's full stderr
        // cannot be interrupted without changing stderr for the whole
        // process: leave it to finish when the caller reads again.
        if logged.recv_timeout(Duration::from_secs(1)).is_err() {
            stop.store(true, Ordering::Relaxed);
            if logged.recv_timeout(Duration::from_secs(1)).is_ok() {
                let _ = reader.join();
            }
        } else {
            let _ = reader.join();
        }
        if !status.success() {
            return Err(BuildError::Failed(status));
        }

        // The sandbox lets the builder create only its outputs, but check
        // the directory as Linux does.
        for entry in fs::read_dir(physical)? {
            let name = entry?.file_name();
            let known = name.to_str().is_some_and(|name| {
                name == build_name
                    || name == DONE
                    || outputs.contains(name)
                    || self.closure.contains_key(name)
            });
            if !known {
                return Err(BuildError::Output(physical.join(name)));
            }
        }
        for name in &outputs {
            let built = done.join(name);
            let target = self.directory.join(name);
            let meta = built
                .symlink_metadata()
                .map_err(|_| BuildError::Output(target.clone()))?;
            if !(meta.is_dir() || meta.is_file()) {
                return Err(BuildError::Output(target));
            }
            mise_pkg_relocate::restore_store(&built, &target, store).map_err(|error| {
                BuildError::Invalid(format!("restoring {STORE}{name}: {error}"))
            })?;
            output::canonicalize(&target, 0)?;
        }
        self.audit()
    }

    /// Point complete store references at the private store directory. The
    /// plan already checked that each one names an object in the closure or
    /// an output, or starts with one and continues with name bytes, as in
    /// `<path>.` ending a sentence. Only the directory changes, so that text
    /// stays as it is.
    fn local(&self, value: &str, store: &str) -> Result<String, BuildError> {
        let known = |name: &str| {
            self.closure.contains_key(name) || self.outputs.values().any(|o| o == name)
        };
        let mut result = String::with_capacity(value.len());
        let mut copied = 0;
        for (start, name) in references(value)? {
            if bound_name(name, known).is_none() {
                return Err(Invalid(format!("unbound {STORE}{name}")));
            }
            result.push_str(&value[copied..start]);
            result.push_str(store);
            result.push('/');
            result.push_str(name);
            copied = start + STORE.len() + name.len();
        }
        result.push_str(&value[copied..]);
        Ok(result)
    }
}

/// Sets its flag when dropped.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Copy a build log to stderr until every writer has exited, or until
/// `stop` once the builder has, when a process that left its group holds
/// the pipe open or the caller's stderr is full. `stop` is checked between
/// writes, not during one. A failed write drops the rest rather than stall
/// the builder.
fn forward(log: io::PipeReader, stop: &AtomicBool) {
    let mut buffer = [0; 8192];
    while wait(&log, PollFlags::IN, stop) {
        let read = match (&log).read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        for chunk in buffer[..read].chunks(512) {
            if !wait(io::stderr(), PollFlags::OUT, stop) || io::stderr().write_all(chunk).is_err() {
                return;
            }
        }
    }
}

/// Wait until `fd` is ready for `events`, checking `stop` every 100 ms.
/// Returns false once `stop` is set or polling fails.
fn wait(fd: impl AsFd, events: PollFlags, stop: &AtomicBool) -> bool {
    let wait = Timespec {
        tv_sec: 0,
        tv_nsec: 100_000_000,
    };
    while !stop.load(Ordering::Relaxed) {
        match poll(&mut [PollFd::new(&fd, events)], Some(&wait)) {
            Ok(0) | Err(rustix::io::Errno::INTR) => continue,
            Ok(_) => return true,
            Err(_) => return false,
        }
    }
    false
}
