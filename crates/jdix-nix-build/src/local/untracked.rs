//! Say why a Git flake's source lacks a file that its worktree has.
use super::{EMPTY_LOCK, LocalFlake};
use crate::{BuildError, FetchedSources};
use jdix_nix_eval::Error;
use jdix_store::source::{LargeSource, SourceTrace};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

impl LocalFlake {
    /// Name the Git worktree this snapshot was captured from. After a failed
    /// evaluation, and only then, the worktree is searched for the file that
    /// the evaluation missed. If it is there, the error is
    /// [jdix_nix_eval::Error::UntrackedSource], with the command that lets
    /// Git track it. Evaluation still reads the snapshot alone.
    #[must_use]
    pub fn with_checkout(mut self, root: PathBuf) -> Self {
        self.checkout = Some(root);
        self
    }

    /// The Git worktree from [Self::with_checkout].
    pub fn checkout(&self) -> Option<&Path> {
        self.checkout.as_deref()
    }

    /// The snapshot, noting in `trace` what is read if [Self::explain] can
    /// use it.
    pub(super) fn explained_source<'a>(
        &'a self,
        inputs: &FetchedSources,
        trace: &'a SourceTrace,
    ) -> Result<LargeSource<'a>, BuildError> {
        let source = self.bound_source(inputs)?;
        Ok(match self.checkout {
            Some(_) => source.traced(trace),
            None => source,
        })
    }

    /// Replace the error of an evaluation that read this snapshot through
    /// `trace` if it failed because Git does not track a file.
    pub(super) fn explain(&self, trace: &SourceTrace, err: Error) -> Error {
        let Some(checkout) = &self.checkout else {
            return err;
        };
        let path = match err.root() {
            Error::MissingSource(path) => self.missed(checkout, trace, path),
            // Without a lock, the inputs that flake.nix declares match nothing.
            Error::Inputs(_) if !self.lock_override && self.lock == EMPTY_LOCK => {
                let lock = if self.flake_dir.is_empty() {
                    "flake.lock".to_owned()
                } else {
                    format!("{}/flake.lock", self.flake_dir)
                };
                self.absent(&lock)
                    .and_then(|absent| untracked(checkout, &lock, &absent.path))
            }
            _ => None,
        };
        match path {
            Some(path) => at_root(
                err,
                Error::UntrackedSource {
                    path,
                    repository: checkout.clone(),
                },
            ),
            None => err,
        }
    }

    /// The untracked file behind a missing `path`. The error does not say
    /// whose file it is, and an input's source can lack one of the same name,
    /// so the evaluation must have looked for it in this snapshot.
    fn missed(&self, checkout: &Path, trace: &SourceTrace, path: &str) -> Option<String> {
        let absent = self.absent(path)?;
        absent
            .lookups
            .is_subset(&trace.reads().entries)
            .then(|| untracked(checkout, path, &absent.path))?
    }

    /// Look up `path` in the snapshot. None if it is there.
    fn absent(&self, path: &str) -> Option<Absent> {
        let trace = SourceTrace::new();
        let source = self.source().ok()?;
        let err = self.source().ok()?.traced(&trace).resolve(path).err()?;
        if err.kind() != std::io::ErrorKind::NotFound {
            return None;
        }
        let lookups = trace.reads().entries;
        // The lookup ended at the one path that is not there.
        let mut missing = lookups.clone();
        missing.remove(b"".as_slice());
        for (present, _) in source.entries() {
            missing.remove(present);
        }
        let path = String::from_utf8(missing.pop_first()?).ok()?;
        Some(Absent { path, lookups })
    }
}

struct Absent {
    /// The first part of the path that is missing, with links resolved.
    path: String,
    lookups: BTreeSet<Vec<u8>>,
}

fn at_root(err: Error, root: Error) -> Error {
    match err {
        Error::At {
            file,
            line,
            column,
            error,
        } => Error::At {
            file,
            line,
            column,
            error: Box::new(at_root(*error, root)),
        },
        _ => root,
    }
}

/// What to `git add` so that the snapshot of `checkout` gets `path`, of which
/// it lacks `missing`. None if the worktree does not have it either, or if
/// it belongs to another repository, such as a submodule.
fn untracked(checkout: &Path, path: &str, missing: &str) -> Option<String> {
    checkout.join(path).symlink_metadata().ok()?;
    let below = |rest: &str| rest.is_empty() || rest.starts_with('/');
    // Below a tracked link, Git knows the file by the link's target.
    let wanted = if path.strip_prefix(missing).is_some_and(below) {
        path
    } else {
        missing
    };
    if wanted.chars().any(char::is_control) {
        return None;
    }
    let mut host = checkout.to_owned();
    let mut found = String::new();
    for name in wanted.split('/') {
        // A filesystem that ignores case has files under names that Git
        // does not track them by.
        let listed = |dir: &Path| {
            std::fs::read_dir(dir).is_ok_and(|mut dir| {
                dir.any(|e| e.is_ok_and(|e| e.file_name() == OsStr::new(name)))
            })
        };
        if name == ".git" || !listed(&host) {
            return None;
        }
        host.push(name);
        if !found.is_empty() {
            found.push('/');
        }
        found.push_str(name);
        // Git adds a link itself, never what is behind it.
        if host.is_symlink() {
            break;
        }
        if host.join(".git").symlink_metadata().is_ok() {
            return None;
        }
    }
    Some(found)
}
