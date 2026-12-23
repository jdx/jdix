//! What a source and its modules may cost to vendor. The limits on the size of
//! each file do not bound that: a few bytes of a file can become a hundred in
//! memory, and one file can be read for any number of modules.

use super::Stop;
use super::gomod::Version;
use std::cell::Cell;

/// The names that are kept for one output, each counted before it is stored:
/// directives of `go.mod` files, import paths, directories and files.
const MAX_KEPT: usize = 256 << 20;
/// What one of them takes besides its text.
pub(super) const ITEM: usize = 128;
/// The work for one output, for the most part in bytes that are read. The search
/// for embedded files has a limit of its own too.
const MAX_STEPS: u64 = 1 << 33;
/// The least for a small thing, such as an import or an entry of a directory.
pub(super) const STEP: u64 = 64;
/// The longest path of a package, a module or a directory, and the longest
/// version. The proxy and the system have the same limit for a path.
pub(super) const MAX_PATH: usize = 4096;

/// What is left for an output.
pub(super) struct Budget {
    kept: Cell<usize>,
    steps: Cell<u64>,
}

impl Budget {
    pub(super) fn new() -> Self {
        Self {
            kept: Cell::new(MAX_KEPT),
            steps: Cell::new(MAX_STEPS),
        }
    }

    /// Count `items` with `text` bytes in all before they are stored.
    pub(super) fn keep(&self, items: usize, text: usize) -> Result<(), Stop> {
        let size = items.saturating_mul(ITEM).saturating_add(text);
        let left = self.kept.get().checked_sub(size).ok_or_else(|| {
            Stop::Limit(format!(
                "needs over {} MiB for the names of modules, packages and files",
                MAX_KEPT >> 20
            ))
        })?;
        self.kept.set(left);
        Ok(())
    }

    /// Count `copies` of a version before they are stored.
    pub(super) fn keep_version(&self, version: &Version, copies: usize) -> Result<(), Stop> {
        let text = version.path.len() + version.version.len();
        self.keep(copies, copies * text)
    }

    /// Count work before it is done, or right after a small part of it.
    pub(super) fn step(&self, steps: u64) -> Result<(), Stop> {
        let left = self.steps.get().checked_sub(steps);
        let left = left.ok_or_else(|| {
            Stop::Limit("takes too much work to find the needed packages".to_owned())
        })?;
        self.steps.set(left);
        Ok(())
    }

    /// Count a lookup of a path with `depth` names. To resolve it, the system
    /// looks up each of its parents from the root again.
    pub(super) fn look_up(&self, depth: usize) -> Result<(), Stop> {
        let depth = depth as u64;
        self.step(8 * STEP + 8 * depth * depth)
    }
}

/// Refuse a path or version before it is stored for each thing that has it.
pub(super) fn check_length(path: &str) -> Result<(), Stop> {
    if path.len() > MAX_PATH {
        let start: String = path.chars().take(64).collect();
        let reason = format!("has a name of over {MAX_PATH} bytes: {start:?}...");
        return Err(Stop::Limit(reason));
    }
    Ok(())
}

#[cfg(test)]
impl Budget {
    /// One with this left, instead of what an output may cost.
    pub(super) fn with(kept: usize, steps: u64) -> Self {
        Self {
            kept: Cell::new(kept),
            steps: Cell::new(steps),
        }
    }

    pub(super) fn left(&self) -> (usize, u64) {
        (self.kept.get(), self.steps.get())
    }
}
