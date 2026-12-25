//! Say why a Git flake's source lacks a file that its worktree has.
use super::{EMPTY_LOCK, LocalFlake};
use crate::{BuildError, FetchedSources};
use jdix_nix_eval::Error;
use jdix_store::source::{LargeSource, SourceTrace};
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
        let found = match (err.root(), &err) {
            // The error does not say whose file it is, and an input's source
            // can lack one of the same name.
            (Error::MissingSource(path), _) if trace.missing().as_ref() == Some(path) => self
                .absent(path)
                .and_then(|absent| untracked(checkout, path, &absent)),
            // Without a lock, the inputs that flake.nix declares match nothing.
            // The error is not in an expression, so this is not getFlake's.
            (_, Error::Inputs(inputs))
                if !self.lock_override && self.lock == EMPTY_LOCK && inputs.is_undeclared() =>
            {
                let lock = if self.flake_dir.is_empty() {
                    "flake.lock".to_owned()
                } else {
                    format!("{}/flake.lock", self.flake_dir)
                };
                self.absent(&lock)
                    .and_then(|absent| untracked(checkout, &lock, &absent))
            }
            _ => None,
        };
        match found {
            Some((path, ignored)) => at_root(
                err,
                Error::UntrackedSource {
                    path,
                    repository: checkout.clone(),
                    ignored,
                },
            ),
            None => err,
        }
    }

    /// Look up `path` in the snapshot, for the first part of it that is
    /// missing, with links resolved. None if all of it is there.
    fn absent(&self, path: &str) -> Option<String> {
        let trace = SourceTrace::new();
        let source = self.source().ok()?;
        let err = self.source().ok()?.traced(&trace).resolve(path).err()?;
        if err.kind() != std::io::ErrorKind::NotFound {
            return None;
        }
        // The lookup ended at the one path that is not there.
        let mut missing = trace.reads().entries;
        missing.remove(b"".as_slice());
        for (present, _) in source.entries() {
            missing.remove(present);
        }
        String::from_utf8(missing.pop_first()?).ok()
    }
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
/// it lacks `missing`, and whether Git ignores it. None if the worktree does not have it either, or if
/// it belongs to another repository, such as a submodule.
fn untracked(checkout: &Path, path: &str, missing: &str) -> Option<(String, bool)> {
    checkout.join(path).symlink_metadata().ok()?;
    let below = |rest: &str| rest.is_empty() || rest.starts_with('/');
    // Below a tracked link, Git knows the file by the link's target.
    let wanted = if path.strip_prefix(missing).is_some_and(below) {
        path
    } else {
        missing
    };
    // No command that a shell reads back names such a file.
    if wanted.ends_with('\n') {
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
    let repo = gix::open_opts(checkout, gix::open::Options::isolated()).ok()?;
    let index = repo.index_or_empty().ok()?;
    // A submodule that is not checked out can still hold files.
    let mut parent = found.as_str();
    while let Some((above, _)) = parent.rsplit_once('/') {
        if index.entry_by_path(above.into()).is_some() {
            return None;
        }
        parent = above;
    }
    let source = gix::worktree::stack::state::ignore::Source::WorktreeThenIdMappingIfNotSkipped;
    let mut excludes = repo.excludes(&index, None, source).ok()?;
    let ignored = needs_force(&mut excludes, &host, &found)?;
    Some((found, ignored))
}

/// Whether `git add` needs `-f` to add `path`, which is at `host`. None if it
/// adds nothing either way: Git tracks files, so not an empty directory.
fn needs_force(excludes: &mut gix::AttributeStack<'_>, host: &Path, path: &str) -> Option<bool> {
    use gix::index::entry::Mode;
    let mut any = false;
    let mut left = vec![(host.to_owned(), PathBuf::from(path))];
    while let Some((host, path)) = left.pop() {
        let kind = host.symlink_metadata().ok()?.file_type();
        let mode = if kind.is_dir() { Mode::DIR } else { Mode::FILE };
        let ignored = excludes.at_path(&path, Some(mode)).ok()?.is_excluded();
        // One ignored file is enough to know that `-f` adds something.
        if ignored && any {
            continue;
        }
        if kind.is_file() || kind.is_symlink() {
            if !ignored {
                return Some(false);
            }
            any = true;
        } else if kind.is_dir() && host.join(".git").symlink_metadata().is_err() {
            for entry in std::fs::read_dir(&host).ok()? {
                let name = entry.ok()?.file_name();
                left.push((host.join(&name), path.join(&name)));
            }
        }
    }
    any.then_some(true)
}
