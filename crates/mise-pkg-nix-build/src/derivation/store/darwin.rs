//! macOS store-path builds. Without root there is no `/nix/store`, and
//! Seatbelt cannot mount objects anywhere. Instead, copy the closure into a
//! private directory with a name exactly as long as `/nix/store`,
//! keeping each object's `<hash>-<name>`, run the builder there and copy its
//! outputs back with only the store directory changed in their bytes.

use super::{Built, STORE, StorePlan, references, relocation_trees, remove_tree};
use crate::BuildError::{self, Invalid, Unsupported};
use crate::{SandboxError, output, sandbox};
use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The build directory inside the private store directory. It cannot name a
/// store object, and anything a build records about it is restored as
/// `/nix/store/.build`, the same for every build.
const BUILD: &str = ".build";

#[cfg(test)]
mod tests;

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
    /// UUIDs, still produce the same bytes. Another build of the derivation
    /// waits for the lock, and a directory that a stopped build left behind
    /// is emptied. Only this user may own the directory, with mode 0700.
    fn reserve(&self) -> Result<(PathBuf, fs::File), BuildError> {
        let first = self.outputs.values().next();
        let name = first
            .and_then(|name| name.get(..5))
            .ok_or_else(|| Invalid("no outputs".into()))?;
        let store = Path::new("/tmp").join(name);
        // The plan created the build's directory, so it shows this user.
        let uid = fs::metadata(&self.directory)?.uid();
        loop {
            match fs::DirBuilder::new().mode(0o700).create(&store) {
                Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e.into()),
                _ => (),
            }
            let found = match store.symlink_metadata() {
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                found => found?,
            };
            if !found.is_dir() || found.uid() != uid || found.mode() & 0o7777 != 0o700 {
                return Err(Invalid(format!(
                    "{} is not a private directory of this user",
                    store.display()
                )));
            }
            let lock = fs::File::open(&store)?;
            lock.lock()?;
            // A build removes its directory before unlocking it, and a
            // link could have replaced it before it was opened.
            let held = lock.metadata()?;
            match store.symlink_metadata() {
                Ok(now) if (now.dev(), now.ino()) == (held.dev(), held.ino()) => (),
                Ok(_) => continue,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            }
            if (found.dev(), found.ino()) != (held.dev(), held.ino()) {
                continue;
            }
            for entry in fs::read_dir(&store)? {
                let path = entry?.path();
                match path.symlink_metadata()?.is_dir() {
                    true => remove_tree(&path)?,
                    false => fs::remove_file(&path)?,
                }
            }
            return Ok((store, lock));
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

    fn run_in(&self, store: &Path, physical: &Path, host_shell: bool) -> Result<Built, BuildError> {
        let store_text = store
            .to_str()
            .ok_or_else(|| Invalid("non-UTF-8 store directory".into()))?;
        let trees = relocation_trees(self.closure.values());
        mise_pkg_relocate::relocate_store(&trees, store)?;

        let build = physical.join(BUILD);
        fs::DirBuilder::new().mode(0o700).create(&build)?;
        for (file, text) in &self.build_files {
            let path = build.join(file);
            fs::write(&path, self.local(text, store_text)?)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        }
        let top = format!("{store_text}/{BUILD}");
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
            .stderr(writer);
        let mut child = sandboxed.spawn().map_err(SandboxError::Launch)?;
        // Close the parent's write ends so the log ends with the build.
        drop(sandboxed);
        forward(log);
        let status = child.wait().map_err(SandboxError::Launch)?;
        if !status.success() {
            return Err(BuildError::Failed(status));
        }

        // The sandbox lets the builder create only its outputs, but check
        // the directory as Linux does.
        let outputs: BTreeSet<&str> = self.outputs.values().map(String::as_str).collect();
        for entry in fs::read_dir(physical)? {
            let name = entry?.file_name();
            let known = name.to_str().is_some_and(|name| {
                name == BUILD || outputs.contains(name) || self.closure.contains_key(name)
            });
            if !known {
                return Err(BuildError::Output(physical.join(name)));
            }
        }
        for name in &outputs {
            let built = physical.join(name);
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
    /// an output.
    fn local(&self, value: &str, store: &str) -> Result<String, BuildError> {
        let mut result = String::with_capacity(value.len());
        let mut copied = 0;
        for (start, name) in references(value)? {
            if !(self.closure.contains_key(name) || self.outputs.values().any(|o| o == name)) {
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

/// Copy a build log to stderr until every writer has exited. A failed write
/// drops the rest rather than stall the builder.
fn forward(mut log: impl Read) {
    let mut stderr = io::stderr();
    let mut buffer = [0; 8192];
    loop {
        match log.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => {
                let _ = stderr.write_all(&buffer[..n]);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
            Err(_) => break,
        }
    }
}
