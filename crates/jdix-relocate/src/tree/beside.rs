//! Copies of files beside the walk. Each reads its input, rewrites, writes,
//! syncs and hashes it on one of the threads of [super::sync::Writes], with a
//! [CopyState] of its own. The walk itself goes on, and creates directories
//! and links. What the copies return adds up to what a copy of one file after
//! the other returns, whichever finishes first.
use super::{Copied, CopyState, FileCopy, python_source};
use crate::Report;
use crate::paths::{Paths, Together};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

#[derive(Default)]
pub(super) struct Beside {
    /// The object being copied, for errors.
    object: PathBuf,
    returned: Arc<Mutex<Returned>>,
}

#[derive(Default)]
struct Returned {
    report: Report,
    dangling: Together,
    /// Files cloned and linked, counted for tests.
    #[cfg(test)]
    counts: (usize, usize),
}

fn lock(returned: &Mutex<Returned>) -> MutexGuard<'_, Returned> {
    returned.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Beside {
    pub(super) fn object(&mut self, input: &Path) {
        self.object = input.to_owned();
    }

    /// The object and file, as in every error of a file.
    fn name(&self, input: &Path) -> String {
        format!("{}: {}", self.object.display(), input.display())
    }
}

impl CopyState {
    /// Copy `file` of `len` bytes, at once or on another thread. Whether it
    /// succeeded, [Self::synced] tells.
    pub(super) fn copy_beside(&mut self, file: FileCopy<'_>, len: u64) -> io::Result<Copied> {
        // The copy fails, and [Self::settle] says where.
        if lock(&self.beside.returned).dangling.too_many() {
            return Err(io::Error::other("too many dangling store references"));
        }
        let digest = Arc::new(OnceLock::new());
        let bytes = len.saturating_add(source_len(file.input, file.depth));
        let copy = {
            let (input, output) = (file.input.to_owned(), file.output.to_owned());
            let (depth, executable) = (file.depth, file.executable);
            let source = file.source.to_owned();
            let paths = file.paths.for_file();
            let name = self.beside.name(file.input);
            let returned = Arc::clone(&self.beside.returned);
            let digest = Arc::clone(&digest);
            let mut state = Self {
                roots: Arc::clone(&self.roots),
                no_clone: Arc::clone(&self.no_clone),
                r_work: Arc::clone(&self.r_work),
                link: self.link,
                ..Self::default()
            };
            #[cfg(test)]
            let settings = super::settings();
            move |at, writes| {
                #[cfg(test)]
                let before = {
                    settings();
                    (super::CLONES.get(), super::LINKS.get())
                };
                state.writes = writes;
                let copied = FileCopy {
                    input: &input,
                    output: &output,
                    paths: &paths,
                    source: &source,
                    depth,
                    executable,
                }
                .run(&mut state)
                .and_then(Copied::digest);
                let mut returned = lock(&returned);
                returned.dangling.take(&paths, at, true, &name);
                returned.report.add(&state.report);
                #[cfg(test)]
                {
                    // Moved, not copied: this can be the thread of the walk.
                    returned.counts.0 += super::CLONES.replace(before.0) - before.0;
                    returned.counts.1 += super::LINKS.replace(before.1) - before.1;
                }
                // Set once: only this copy has it.
                let _ = digest.set(copied?);
                Ok(())
            }
        };
        self.writes
            .file(usize::try_from(bytes).unwrap_or(usize::MAX), copy)?;
        Ok(Copied::Later(digest))
    }

    /// Note the dangling references that the walk itself found at `input`,
    /// before it got to file `at`.
    pub(super) fn walked(&mut self, paths: &Paths, at: usize, input: &Path) {
        if self.writes.beside() {
            let name = self.beside.name(input);
            (lock(&self.beside.returned).dangling).take(paths, at, false, &name);
        }
    }

    /// Add what the copies returned to the report and `paths`, once all are
    /// done. `failed` is the first that failed, with its number. Too many
    /// dangling references up to there come before that failure.
    pub(super) fn settle(
        &mut self,
        paths: &Paths,
        failed: Option<(usize, io::Error)>,
    ) -> io::Result<()> {
        let returned = std::mem::take(&mut *lock(&self.beside.returned));
        self.report.add(&returned.report);
        #[cfg(test)]
        if (0, 0) != returned.counts {
            super::CLONES.set(super::CLONES.get() + returned.counts.0);
            super::LINKS.set(super::LINKS.get() + returned.counts.1);
        }
        let last = failed.as_ref().map_or(usize::MAX, |(at, _)| *at);
        returned.dangling.settle(paths, last)?;
        failed.map_or(Ok(()), |(_, error)| Err(error))
    }
}

/// The length of the Python source that the copy of a cache at `input` also
/// reads, if it is one.
fn source_len(input: &Path, depth: usize) -> u64 {
    if input.extension() != Some("pyc".as_ref()) {
        return 0;
    }
    // The copy itself reports why it cannot read it.
    (python_source(input, depth).ok().flatten())
        .and_then(|source| fs::metadata(source).ok())
        .map_or(0, |meta| meta.len())
}
