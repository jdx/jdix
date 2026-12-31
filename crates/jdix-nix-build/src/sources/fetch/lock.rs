//! Create and update a flake's `flake.lock`, as `nix flake lock`,
//! `nix flake update` and `nix flake prefetch` do, through the caller's
//! transport. Behavior follows the published lock file format and recorded
//! black-box output of Nix 2.36.1.

mod declare;
pub(crate) mod downloaded;
mod graph;
mod immutable;
pub(in crate::sources) mod kept;
mod link;
mod origin;
mod own;
pub(super) mod reference;

use super::failure::Failure;
use super::{
    MAX_ENTRIES, MAX_FILE_NAR_BYTES, MAX_NAR_BYTES, Request, descriptor_headroom, download_key,
    forge_archive, get, git, release, transfer_limit,
};
use crate::BuildError;
use declare::Declaration;
use graph::{Edge, Flat, Graph, KeptPath, Node, PathBudget, ROOT};
use jdix_core::printable::printable_text;
use jdix_nix_eval::locked_inputs::{Forge, flake_directory};
use jdix_store::source::{
    Download, LargeSource, PinnedArchive, Spool, SpoolError, TarballLimits, TarballWork,
    UnpackedDownload, canonical_nar_hash, nar_from_directory,
};
use origin::{Entry, Origin};
use own::OwnFlakes;
use reference::Attrs;
use serde_json::Value;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, btree_map};
use std::io::{self, Read};
use std::path::Path;
use std::rc::Rc;
use std::sync::OnceLock;

// Inputs nested deeper than this are rejected rather than followed.
const MAX_INPUT_DEPTH: usize = 32;
const MAX_FLAKE_NIX: usize = 1 << 20;
// The lock of a dependency can be larger than the new one, which leaves out the
// entries that nobody needs.
const MAX_FLAKE_LOCK: usize = 4 << 20;
// A single file input is never unpacked.
const MAX_FILE: usize = 64 << 20;
const MAX_ARCHIVE_ENTRIES: usize = TarballLimits::MAX_ENTRIES;

/// Resolves a flake's inputs into a v7 `flake.lock`.
///
/// Only the root `flake.nix` text and the current lock text are needed. The
/// flake's own source is read only if [Self::resolve_with_source] gets it. Inputs are fetched through the
/// same transport as [crate::FetchedSources::fetch_with], plus the local
/// filesystem for `path:` and `git+file:` inputs.
///
/// * [Self::new] alone is `nix flake lock`: an input whose declaration still
///   matches its locked `original` is kept as it is, with its own inputs,
///   and only missing or changed inputs are resolved.
/// * [Self::update_all] is `nix flake update`: every input is resolved
///   again. A newly fetched input flake's own `flake.lock` still pins that
///   flake's inputs, as upstream does.
/// * [Self::update_inputs] re-resolves only the named input paths, such as
///   `dep` or `dep/nixpkgs`. A name that matches no input is returned as a
///   warning.
/// * [Self::override_input] is `--override-input`: the reference replaces
///   what is locked. The entry's `original` stays what the flake declares, so
///   a later lock without the override keeps it.
///
/// Supported references: `github:` (a branch, tag or `HEAD` is resolved
/// with Git's protocol version 2 `ls-refs`, then the archive of that commit
/// is downloaded), `git+https:`/`git+http:` (smart HTTP protocol version 2),
/// `git+file:` (read with gix; selecting `HEAD` requires a clean worktree),
/// absolute `path:` and `tarball`/`file` URLs. An input at a relative path is read
/// from the source of the flake that names it and cannot leave that. For one that the
/// root names, use [Self::resolve_with_source]. `file:///dev/null` and
/// `file:/dev/null` lock as an empty file that is never opened. Registry references such as
/// a bare `nixpkgs` are unsupported: jdix never fetches the global registry.
/// An input that only the arguments of `outputs` name is one too. It keeps the entry
/// that a lock has for it, also in [Self::update_all]. Without one it is left out, and
/// [LockOutcome::warnings] names it.
/// If the server of a `tarball` sends an immutable link, as the NixOS channels do,
/// the lock records that link and its `rev`, `revCount` and `lastModified`. The
/// transport has to pass it on in [Request]'s `link`.
/// A reused lock entry is never fetched, whatever its type, with two exceptions.
/// Its own entry does not change, but the update fails if the flake cannot be
/// fetched:
///
/// * If an update resolves a local path below a local flake of the user again,
///   that flake is read to see whether it names the path. An override that decides
///   the updated input makes that read unnecessary.
/// * If an update resolves an input that has inputs of its own, the flakes above
///   it are read in their locked revisions, because they can override those
///   inputs. A flake at a relative path is read from the source that it is part
///   of. [LockOutcome::warnings] names a flake that has no such source here.
///
/// Only the user's own flakes can name an absolute local path or repository:
/// the root (unless [Self::downloaded_root] says it was downloaded), a flake
/// that such a flake names by a local path, and [Self::override_input]. A flake
/// at a relative path is part of the flake that names it. To update a local path
/// that one names for an input of a downloaded flake, the locker has to read it,
/// so [Self::resolve] refuses that below the root and
/// [Self::resolve_with_source] does not. An input with a local path that a downloaded flake or its `flake.lock` names
/// is refused before the path is opened. That includes the lock of a
/// [Self::downloaded_root]. An entry that the lock of the user's own root already
/// has is kept. So is nixpkgs as the exact store path that its `narHash` gives, in
/// any lock, since nothing opens that path.
///
/// Each archive is limited to `LargeSource::MAX_NAR` (1 GiB on 64-bit, 512 MiB
/// on 32-bit) of NAR and 1,000,000 entries. A downloaded archive, but no Git or
/// local input, may have `LargeSource::MAX_FILE_NAR` (3 GiB on 64-bit) with
/// [Self::with_spool]. A
/// resolution to 4 GiB and 2,000,000 entries in total. With [Self::with_spool] it
/// has 6 GiB on 64-bit, of which at most 4 GiB in memory. Any transport,
/// unpacking or hash failure stops the resolution; nothing is written.
#[derive(Debug, Clone)]
pub struct FlakeLocker {
    flake_nix: String,
    lock: Option<String>,
    update: Update,
    overrides: Vec<(String, String)>,
    downloaded_root: bool,
    spool: Option<Spool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Update {
    None,
    All,
    Inputs(BTreeSet<Vec<String>>),
}

impl Update {
    fn contains(&self, path: &[String]) -> bool {
        matches!(self, Update::Inputs(inputs) if inputs.contains(path))
    }
}

/// The result of [FlakeLocker::resolve].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockOutcome {
    lock: String,
    // For [LockOutcome::lock_to_evaluate], if it differs.
    evaluated: Option<String>,
    changes: Vec<LockChange>,
    warnings: Vec<String>,
    created: bool,
    write: bool,
}

/// One difference between the old and the new lock, by input path such
/// as `dep` or `dep/nixpkgs`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum LockChange {
    Added {
        input: String,
        to: LockTarget,
    },
    Updated {
        input: String,
        from: LockTarget,
        to: LockTarget,
    },
    Removed {
        input: String,
    },
}

/// What an input path resolves to in a lock.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum LockTarget {
    /// A locked node, as its locked URL and `lastModified`.
    Locked {
        url: String,
        last_modified: Option<u64>,
    },
    /// Another input path, joined with `/`. Empty for the root flake.
    Follows(String),
}

/// The result of [prefetch_flake].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prefetched {
    /// The locked attributes without `narHash`, as `nix flake prefetch
    /// --json` prints them.
    pub locked: Value,
    pub original: Value,
    /// The SHA-256 SRI hash of the source's NAR.
    pub nar_hash: String,
    /// The logical `/nix/store/<hash>-source` path. Nothing is written.
    pub store_path: String,
}

/// The result of [fetch_flake]: a resolved and verified flake snapshot
/// together with its `original` and `locked` reference attributes.
pub struct FetchedFlake {
    pub flake: crate::LocalFlake,
    /// The locked attributes including `narHash`.
    pub locked: Value,
    pub original: Value,
    /// The SHA-256 SRI hash of the source's NAR.
    pub nar_hash: String,
    /// The logical `/nix/store/<hash>-source` path. Nothing is written.
    pub store_path: String,
}

impl FlakeLocker {
    /// Lock the flake whose `flake.nix` is `flake_nix`, keeping what `lock`
    /// (the current `flake.lock` text, if any) already pins.
    pub fn new(flake_nix: &str, lock: Option<&str>) -> Self {
        Self {
            flake_nix: flake_nix.to_owned(),
            lock: lock.map(str::to_owned),
            update: Update::None,
            overrides: Vec::new(),
            downloaded_root: false,
            spool: None,
        }
    }

    /// Keep a large download and what it unpacks to in temporary files there,
    /// not in memory. See [crate::SourceCache::spool].
    pub fn with_spool(mut self, spool: Spool) -> Self {
        self.spool = Some(spool);
        self
    }

    /// The flake itself was downloaded, so neither its inputs nor its lock can
    /// name local paths. Those given to [Self::override_input] still can, each
    /// for its own input. Without this, the root and its lock count as the
    /// user's own.
    pub fn downloaded_root(mut self) -> Self {
        self.downloaded_root = true;
        self
    }

    /// Re-resolve every input, as `nix flake update` without arguments.
    pub fn update_all(mut self) -> Self {
        self.update = Update::All;
        self
    }

    /// Re-resolve only these input paths, each `/`-separated. An empty list
    /// re-resolves every input.
    pub fn update_inputs<I, S>(mut self, inputs: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let inputs: BTreeSet<Vec<String>> = inputs
            .into_iter()
            .map(|input| input_path(input.as_ref()))
            .collect();
        self.update = if inputs.is_empty() {
            Update::All
        } else {
            Update::Inputs(inputs)
        };
        self
    }

    /// Use `reference` for the input at `input` (a `/`-separated path), as
    /// `--override-input` does. Later overrides of the same path win.
    ///
    /// As in Nix 2.36, only `locked` is from `reference`, which is resolved again each
    /// time. `original` stays what the flake that has the input declares for it, or what
    /// the current lock has if that flake is not read. If that is a `follows`, `original`
    /// is `reference`, and the next lock without the override restores the `follows`. A
    /// relative path also comes back then. Everything else stays until an update of the
    /// input, or of a flake above it, or another declaration. To evaluate with the
    /// override and write no lock, use [LockOutcome::lock_to_evaluate].
    ///
    /// Earlier releases wrote `reference` into `original`, too. The next lock without
    /// the override resolves such an input from its declaration, as Nix does.
    pub fn override_input(mut self, input: &str, reference: &str) -> Self {
        self.overrides
            .push((input.to_owned(), reference.to_owned()));
        self
    }

    /// Resolve the inputs and compare the result with the current lock.
    ///
    /// `send` has the contract of [crate::FetchedSources::fetch_with]: send
    /// each request's headers and body unchanged, decode any
    /// `Content-Encoding`, fail on a non-success status, set timeouts and
    /// send no credentials. Return an error to forbid network access.
    pub fn resolve<R: Read>(
        &self,
        send: impl FnMut(&Request<'_>) -> io::Result<R>,
    ) -> Result<LockOutcome, BuildError> {
        self.resolve_in(None, send)
    }

    /// As [Self::resolve], with the source that the root's `flake.nix` comes
    /// from. Inputs at relative paths are then locked from it, and an update can
    /// read the user's flakes there, to see which local paths they name and which
    /// inputs they override. A source whose `flake.nix` is not the text given to
    /// [Self::new] is not used.
    pub fn resolve_with_source<R: Read>(
        &self,
        source: &crate::LocalFlake,
        send: impl FnMut(&Request<'_>) -> io::Result<R>,
    ) -> Result<LockOutcome, BuildError> {
        self.resolve_in(Some((source.source()?, source.flake_dir())), send)
    }

    // Make the new lock. Also return the old one.
    fn compute<'a, R: Read, S: FnMut(&Request<'_>) -> io::Result<R>>(
        &'a self,
        source: Option<&'a (LargeSource<'a>, &str)>,
        send: S,
    ) -> Result<(Resolver<'a, S>, Option<Graph>), BuildError> {
        let root =
            source.and_then(|(source, dir)| own::Place::of_root(source, dir, &self.flake_nix));
        let paths = PathBudget::new();
        // Only an update of single inputs asks what the user's flakes name.
        let own = match &root {
            Some(root) if !self.downloaded_root && matches!(self.update, Update::Inputs(_)) => {
                OwnFlakes::of_root(root, &self.flake_nix, &paths)?
            }
            _ => OwnFlakes::default(),
        };
        let root_dir = root.as_ref().map(|root| root.dir.clone());
        let old = self.lock.as_deref().map(Graph::parse).transpose()?;
        let mut resolver = Resolver {
            send,
            graph: Graph::empty(),
            olds: Vec::new(),
            overrides: BTreeMap::new(),
            paths,
            update: &self.update,
            spool: self.spool.as_ref(),
            copied: HashMap::new(),
            entries: vec![Entry {
                downloaded: self.downloaded_root,
                ..Entry::default()
            }],
            own,
            root,
            open: Vec::new(),
            warnings: Vec::new(),
            replaced: Vec::new(),
            flake_nix: &self.flake_nix,
            parent_bytes: 0,
            fetched: HashMap::new(),
            remaining: Remaining::new(self.spool.is_some()),
        };
        // The command line takes precedence over every declaration. A
        // later override of a path wins, so an earlier one is never parsed.
        for (input, reference) in self.overrides.iter().rev() {
            let path = input_path(input);
            if path.is_empty() || path.iter().any(String::is_empty) {
                return Err(BuildError::Invalid(format!(
                    "invalid input path '{input}' for --override-input"
                )));
            }
            if let btree_map::Entry::Vacant(entry) =
                resolver.overrides.entry(resolver.paths.keep(&path, &[])?)
            {
                entry.insert(Override {
                    reference: Some(reference::parse(reference)?),
                    command_line: true,
                    ..Override::default()
                });
            }
        }
        if let Some(old) = &old {
            resolver.olds.push(OldLock {
                graph: old.clone(),
                prefix: resolver.paths.keep(&[], &[])?,
                downloaded: self.downloaded_root,
            });
        }
        // An update of everything keeps only what jdix cannot resolve again.
        let keeps = old.is_some() && self.update != Update::All;
        let root_old = keeps.then_some((0, ROOT));
        let root_dir = root_dir.unwrap_or_default();
        let declarations = declare::inputs(&self.flake_nix, &root_dir, &resolver.paths)?;
        let wants = resolver.declared(ROOT, &[], declarations)?;
        resolver.compute(ROOT, wants, &[], root_old.as_slice(), true, None)?;
        Ok((resolver, old))
    }

    fn resolve_in<R: Read>(
        &self,
        source: Option<(LargeSource<'_>, &str)>,
        send: impl FnMut(&Request<'_>) -> io::Result<R>,
    ) -> Result<LockOutcome, BuildError> {
        let (resolver, old) = self.compute(source.as_ref(), send)?;
        let replaced = resolver.replaced;
        let (mut new, mut warnings) = (resolver.graph, resolver.warnings);
        new.check_follows()?;

        let flat = new.flatten()?;
        if let Update::Inputs(inputs) = &self.update {
            for input in inputs {
                if !new.has_input(input) {
                    warnings.push(format!(
                        "'{}' does not match any input of this flake",
                        input.join("/")
                    ));
                }
            }
        }
        let lock = new.serialize();
        check_lock_limits(&lock)?;
        let empty = Graph::empty();
        let before = old.as_ref().unwrap_or(&empty);
        let write = match &old {
            Some(old) => old.serialize() != lock,
            None => true,
        };
        let changes = if write {
            match before.flatten() {
                Ok(before) => diff(&before, &flat),
                // An entry that this update keeps, as for an input that only the arguments
                // of `outputs` name, is in the new lock, which has the same limit. Only
                // the list needs all of the old one.
                Err(_) if self.update == Update::All => {
                    warnings.push(
                        "cannot list the changes, because the previous lock file is too large"
                            .to_owned(),
                    );
                    Vec::new()
                }
                Err(err) => return Err(err),
            }
        } else {
            Vec::new()
        };
        // Evaluation looks at `original`, and the user has just named this source.
        let evaluated = (!replaced.is_empty()).then(|| {
            for (id, reference) in replaced {
                new.nodes[id].original = reference;
            }
            new.serialize()
        });
        Ok(LockOutcome {
            lock,
            evaluated,
            changes,
            // They quote names and URLs of flakes.
            warnings: warnings.iter().map(|text| printable_text(text)).collect(),
            created: old.is_none(),
            write,
        })
    }
}

fn input_path(input: &str) -> Vec<String> {
    if input.is_empty() {
        return Vec::new();
    }
    input.split('/').map(str::to_owned).collect()
}

impl LockOutcome {
    /// The new lock text, byte for byte as Nix 2.36 writes it.
    pub fn lock(&self) -> &str {
        &self.lock
    }

    /// [Self::lock] for [LocalFlake::set_lock_override](crate::LocalFlake::set_lock_override),
    /// and never for a file. An input of [FlakeLocker::override_input] has its reference
    /// as `original` too, so evaluation accepts it whatever the flake declares.
    pub fn lock_to_evaluate(&self) -> &str {
        self.evaluated.as_deref().unwrap_or(&self.lock)
    }

    /// What changed, in input path order. Empty when nothing did, or when the old lock
    /// is too large to list it, which [Self::warnings] then says.
    pub fn changes(&self) -> &[LockChange] {
        &self.changes
    }

    /// Warnings to print, without the `warning: ` prefix.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Whether there was no lock before.
    pub fn created(&self) -> bool {
        self.created
    }

    /// Whether the lock must be written. When false, leave the file alone.
    pub fn should_write(&self) -> bool {
        self.write
    }

    /// The message upstream prints to stderr before writing the lock at
    /// `lock_path` (an absolute path), including its final newline, or
    /// `None` when nothing is written.
    pub fn message(&self, lock_path: &Path) -> Option<String> {
        if !self.write {
            return None;
        }
        // Upstream formats "creating lock file %s: %s" with the list as
        // the last argument, hence the space before an empty list.
        let mut text = if self.created {
            format!("warning: creating lock file \"{}\": ", lock_path.display())
        } else {
            format!("warning: updating lock file \"{}\":", lock_path.display())
        };
        for change in &self.changes {
            text.push('\n');
            text.push_str(&change.to_string());
        }
        text.push('\n');
        Some(text)
    }
}

impl std::fmt::Display for LockTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LockTarget::Locked { url, last_modified } => {
                write!(f, "'{}'", printable_text(&jdix_core::redact::url(url)))?;
                if let Some(time) = last_modified {
                    write!(f, " ({})", date(*time))?;
                }
                Ok(())
            }
            LockTarget::Follows(path) => write!(f, "follows '{}'", printable_text(path)),
        }
    }
}

impl std::fmt::Display for LockChange {
    /// One entry of the change list, without a trailing newline.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::Added { input, .. } | Self::Updated { input, .. } | Self::Removed { input }) =
            self;
        let input = printable_text(input);
        match self {
            LockChange::Added { to, .. } => write!(f, "• Added input '{input}':\n    {to}"),
            LockChange::Updated { from, to, .. } => {
                write!(f, "• Updated input '{input}':\n    {from}\n  → {to}")
            }
            LockChange::Removed { .. } => write!(f, "• Removed input '{input}'"),
        }
    }
}

/// A `YYYY-MM-DD` UTC date for seconds since the epoch.
fn date(seconds: u64) -> String {
    let days = (seconds / 86_400) as i64;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

fn target(flat: &Flat<'_>) -> LockTarget {
    match flat {
        Flat::Locked(locked) => LockTarget::Locked {
            url: reference::to_url(locked),
            last_modified: locked.get("lastModified").and_then(Value::as_u64),
        },
        Flat::Follows(path) => LockTarget::Follows(path.join("/")),
    }
}

fn diff(
    old: &BTreeMap<Vec<String>, Flat<'_>>,
    new: &BTreeMap<Vec<String>, Flat<'_>>,
) -> Vec<LockChange> {
    let paths: BTreeSet<&Vec<String>> = old.keys().chain(new.keys()).collect();
    let mut changes = Vec::new();
    for path in paths {
        let input = path.join("/");
        match (old.get(path), new.get(path)) {
            (None, Some(to)) => changes.push(LockChange::Added {
                input,
                to: target(to),
            }),
            (Some(_), None) => changes.push(LockChange::Removed { input }),
            (Some(from), Some(to)) if from != to => changes.push(LockChange::Updated {
                input,
                from: target(from),
                to: target(to),
            }),
            _ => {}
        }
    }
    changes
}

/// A lock locked inputs are reused from: the flake's current lock, or a
/// fetched input flake's own lock at `prefix`.
struct OldLock {
    graph: Graph,
    prefix: KeptPath,
    /// The lock came with a downloaded flake: an input, or the root if `prefix`
    /// is empty.
    downloaded: bool,
}

/// An override of a nested input. `follows` is absolute.
#[derive(Debug, Clone, Default)]
struct Override {
    reference: Option<Attrs>,
    unread_options: bool,
    typed: bool,
    ignored: Vec<String>,
    origin: Origin,
    follows: Option<KeptPath>,
    flake: Option<bool>,
    // Why this override cannot be locked, if an input needs it.
    problem: Option<Rc<str>>,
    // It is from [FlakeLocker::override_input], which replaces the source of an input
    // and not what a flake declares.
    command_line: bool,
    // What it replaces is a `follows` that a flake above the input declares.
    replaces_follows: bool,
}

impl Override {
    // An override that a flake declares.
    fn declared(
        declaration: &Declaration,
        origin: &Origin,
        paths: &PathBudget,
    ) -> Result<Self, BuildError> {
        let base = origin.flake.as_deref().unwrap_or_default();
        let follows = declaration.follows.as_ref();
        Ok(Self {
            reference: declaration.reference.clone(),
            unread_options: declaration.unread_options,
            typed: declaration.typed,
            ignored: declaration.ignored.clone(),
            origin: origin.clone(),
            follows: follows
                .map(|follows| paths.keep(base, follows))
                .transpose()?,
            flake: declaration.flake,
            ..Self::default()
        })
    }

    fn apply(&self, want: Want, paths: &PathBudget) -> Result<Want, BuildError> {
        if let Some(follows) = &self.follows {
            return Ok(Want::Follows(paths.join(follows, &[])?));
        }
        let declared = match &want {
            Want::Input(input) => input.flake,
            Want::Follows(_) => true,
        };
        if let Some(reference) = &self.reference {
            let original = match want {
                Want::Input(input) if self.command_line => input.original,
                // A `follows` is not a reference that `original` could have.
                _ => reference.clone(),
            };
            return Ok(Want::Input(WantedInput {
                original,
                replaced_by: self.command_line.then(|| reference.clone()),
                unread_options: self.unread_options,
                typed: self.typed,
                ignored: self.ignored.clone(),
                argument: false,
                origin: self.origin.clone(),
                flake: self.flake.unwrap_or(declared),
            }));
        }
        Ok(match (self.flake, want) {
            (Some(flake), Want::Input(input)) => Want::Input(WantedInput { flake, ..input }),
            (_, want) => want,
        })
    }

    // The first override of a path wins, field by field.
    fn merge(&mut self, other: Override) {
        self.replaces_follows |= self.command_line && other.follows.is_some();
        if self.reference.is_none() && self.follows.is_none() && self.problem.is_none() {
            self.reference = other.reference;
            self.unread_options = other.unread_options;
            self.typed = other.typed;
            self.ignored = other.ignored;
            self.origin = other.origin;
            self.follows = other.follows;
            self.problem = other.problem;
        }
        self.flake = self.flake.or(other.flake);
    }
}

/// What an input should become.
#[derive(Debug, Clone, PartialEq)]
enum Want {
    Follows(Vec<String>),
    Input(WantedInput),
}

#[derive(Debug, Clone, PartialEq)]
struct WantedInput {
    // What the entry records.
    original: Attrs,
    // The reference to lock instead of `original`, from the command line. The fields
    // below are about this one then.
    replaced_by: Option<Attrs>,
    // See [Declaration::unread_options].
    unread_options: bool,
    // See [Declaration::typed].
    typed: bool,
    // See [Declaration::ignored].
    ignored: Vec<String>,
    // See [Declaration::argument].
    argument: bool,
    origin: Origin,
    flake: bool,
}

// Descriptors to leave for requests and temporary files.
const KEPT_HEADROOM: usize = 64;

/// A resolved source and the files of it the resolver reads.
struct Fetched<'a> {
    // Kept only for a flake that names relative paths.
    place: RefCell<Option<own::Place<'a>>>,
    locked: Attrs,
    flake_nix: Option<String>,
    flake_lock: Option<String>,
}

impl<'a> Fetched<'a> {
    fn set_place(
        &self,
        mut source: Source,
        mut held: Held,
        flake: bool,
        remaining: &Remaining,
    ) -> Result<(), BuildError> {
        if flake {
            // Any number of inputs can stay open.
            if !source.archive.is_resident()
                && descriptor_headroom().is_some_and(|free| free < KEPT_HEADROOM)
            {
                remaining.release(&mut source.archive, &mut held)?;
            }
            self.place.replace(own::Place::of_input(source, held));
        }
        Ok(())
    }

    // Where the relative paths of the flake start, if it names any. Otherwise drop its
    // source.
    fn place_for(&self, declarations: &BTreeMap<String, Declaration>) -> Option<own::Place<'a>> {
        if !declarations.values().any(Declaration::names_relative) {
            self.place.take();
        }
        self.place.borrow().clone()
    }
}

fn fetched_dir(fetched: &Fetched<'_>) -> String {
    let dir = optional(&fetched.locked, "dir").unwrap_or_default();
    // The evaluator refuses every other spelling.
    flake_directory(dir).unwrap_or_else(|| dir.to_owned())
}

// Overrides by the input path that each is for.
type Overrides = Vec<(KeptPath, Override)>;

struct OpenFlake<'a> {
    node: usize,
    // Its declarations were read. Otherwise its inputs come from an old lock.
    real: bool,
    // What such a flake overrides, once [Resolver::keep_overrides] read it.
    overrides: Option<Rc<Overrides>>,
    // Where its files are, once [Resolver::place] found that out.
    place: Option<Option<own::Place<'a>>>,
}

struct Resolver<'a, S> {
    send: S,
    graph: Graph,
    olds: Vec<OldLock>,
    overrides: BTreeMap<KeptPath, Override>,
    // Makes every input path that is kept.
    paths: PathBudget,
    update: &'a Update,
    spool: Option<&'a Spool>,
    // Old nodes already copied, so shared nodes stay shared.
    copied: HashMap<(usize, usize), usize>,
    // One for each node of `graph`. See [Resolver::create].
    entries: Vec<Entry>,
    // What flakes of the user name. See [Resolver::read_own_flake].
    own: OwnFlakes<'a>,
    // Where the files of the root are.
    root: Option<own::Place<'a>>,
    // The flakes from the root to the one whose inputs are being filled, by the
    // length of their input paths.
    open: Vec<OpenFlake<'a>>,
    warnings: Vec<String>,
    // The nodes that the command line replaces, each with its reference.
    replaced: Vec<(usize, Attrs)>,
    // The root's `flake.nix`.
    flake_nix: &'a str,
    // The length of what [Resolver::reuse] put before the `parent` of nodes.
    parent_bytes: usize,
    fetched: HashMap<String, Rc<Fetched<'a>>>,
    remaining: Remaining,
}

/// The limits of one source.
#[derive(Clone, Copy)]
struct Limits {
    one: TarballLimits,
    // The limit for all inputs that an error names if a source in memory is over `one`.
    all: usize,
}

impl From<TarballLimits> for Limits {
    fn from(one: TarballLimits) -> Self {
        Self {
            one,
            all: MAX_NAR_BYTES,
        }
    }
}

/// What the sources of one resolution may still use together.
struct Remaining {
    limits: TarballLimits,
    // The NAR bytes of `limits` at the start.
    all: usize,
    // The NAR bytes that sources in memory may still have. [Held] gives them back.
    in_memory: Rc<Cell<usize>>,
}

/// What a source takes of [Remaining::in_memory]. Keep it as long as the source.
struct Held {
    bytes: usize,
    left: Rc<Cell<usize>>,
}

impl Drop for Held {
    fn drop(&mut self) {
        self.left.set(self.left.get() + self.bytes);
    }
}

impl Remaining {
    fn new(spooled: bool) -> Self {
        let all = if spooled {
            MAX_FILE_NAR_BYTES
        } else {
            MAX_NAR_BYTES
        };
        Self {
            limits: TarballLimits {
                nar_bytes: all,
                entries: MAX_ENTRIES,
            },
            all,
            in_memory: Rc::new(Cell::new(most_in_memory())),
        }
    }

    /// The limits of the next source, by its type.
    fn limits(&self, attrs: &Attrs) -> Limits {
        let most = match optional(attrs, "type") {
            Some("git" | "path" | "file") => self.in_memory.get(),
            _ => LargeSource::MAX_FILE_NAR,
        };
        let one = TarballLimits {
            nar_bytes: self.limits.nar_bytes.min(most),
            entries: self.limits.entries.min(MAX_ARCHIVE_ENTRIES),
        };
        let all = if self.limits.nar_bytes > self.in_memory.get() {
            MAX_NAR_BYTES
        } else {
            self.all
        };
        Limits { one, all }
    }

    // Take `bytes` for a source in memory, if that many are left.
    fn hold(&self, bytes: usize) -> Option<Held> {
        self.in_memory.set(self.in_memory.get().checked_sub(bytes)?);
        Some(Held {
            bytes,
            left: self.in_memory.clone(),
        })
    }

    fn charge(&mut self, archive: &PinnedArchive, label: &str) -> Result<Held, BuildError> {
        let limits = &mut self.limits;
        limits.nar_bytes = limits.nar_bytes.saturating_sub(archive.nar_size());
        limits.entries = limits.entries.saturating_sub(archive.entries());
        self.hold(super::in_memory(archive)).ok_or_else(|| {
            let text = format!("input '{label}': too much beside the other inputs in memory");
            let err = Failure::limit(BuildError::Invalid(text));
            err.naming_limits("one input", LargeSource::MAX_NAR, MAX_NAR_BYTES)
                .into()
        })
    }

    /// Read `archive` into memory if there is room for it.
    fn release(&self, archive: &mut PinnedArchive, held: &mut Held) -> Result<(), BuildError> {
        if !archive.is_resident()
            && let Some(room) = self.hold(archive.nar_size())
        {
            release(archive)?;
            if archive.is_resident() {
                *held = room;
            }
        }
        Ok(())
    }
}

fn most_in_memory() -> usize {
    #[cfg(test)]
    if let Some(most) = tests::MOST_IN_MEMORY.get() {
        return most;
    }
    MAX_NAR_BYTES
}

impl<'a, S, R> Resolver<'a, S>
where
    S: FnMut(&Request<'_>) -> io::Result<R>,
    R: Read,
{
    // Turn the declarations of the flake `id` at `prefix` into wants and record its
    // overrides of nested inputs.
    fn declared(
        &mut self,
        id: usize,
        prefix: &[String],
        declarations: BTreeMap<String, Declaration>,
    ) -> Result<BTreeMap<String, Want>, BuildError> {
        let mut wants = BTreeMap::new();
        let downloaded = self.entries[id].downloaded;
        let origin = Origin::declared(self.paths.keep(prefix, &[])?, downloaded);
        for (name, declaration) in declarations {
            let path = [prefix, std::slice::from_ref(&name)].concat();
            self.collect_overrides(&path, &declaration.inputs, &origin)?;
            let want = match declaration.follows {
                Some(follows) => Want::Follows(self.paths.join(prefix, &follows)?),
                None => Want::Input(WantedInput {
                    original: declaration.reference.unwrap_or_else(|| indirect(&name)),
                    replaced_by: None,
                    unread_options: declaration.unread_options,
                    typed: declaration.typed,
                    ignored: declaration.ignored,
                    argument: declaration.argument,
                    origin: origin.clone(),
                    flake: declaration.flake.unwrap_or(true),
                }),
            };
            wants.insert(name, want);
        }
        Ok(wants)
    }

    fn collect_overrides(
        &mut self,
        path: &[String],
        nested: &BTreeMap<String, Declaration>,
        origin: &Origin,
    ) -> Result<(), BuildError> {
        for (name, declaration) in nested {
            let path = self.paths.keep(path, std::slice::from_ref(name))?;
            let incoming = Override::declared(declaration, origin, &self.paths)?;
            self.overrides
                .entry(path.clone())
                .or_default()
                .merge(incoming);
            self.collect_overrides(&path, &declaration.inputs, origin)?;
        }
        Ok(())
    }

    /// Fill the inputs of node `id` at `prefix`. `old` lists the matching
    /// nodes of old locks, the first match wins. `real` tells whether
    /// `wants` came from the flake's own declarations rather than from an
    /// old lock. `place` is where the files of a flake that was just read are.
    fn compute(
        &mut self,
        id: usize,
        wants: BTreeMap<String, Want>,
        prefix: &[String],
        old: &[(usize, usize)],
        real: bool,
        place: Option<own::Place<'a>>,
    ) -> Result<(), BuildError> {
        if prefix.len() >= MAX_INPUT_DEPTH {
            return Err(BuildError::Invalid(format!(
                "input '{}' is nested more than {MAX_INPUT_DEPTH} levels deep",
                prefix.join("/")
            )));
        }
        self.open.truncate(prefix.len());
        self.open.push(OpenFlake {
            node: id,
            real,
            overrides: None,
            place: place.map(Some),
        });
        for (name, want) in wants {
            let path = [prefix, std::slice::from_ref(&name)].concat();
            if let Some(rule) = self.overrides.get(path.as_slice())
                && let Some(problem) = &rule.problem
            {
                let flake = rule.origin.flake.as_deref().unwrap_or_default();
                return Err(BuildError::Unsupported(format!(
                    "input '{}': the override in the flake of input '{}' cannot be locked: \
                     {problem}",
                    path.join("/"),
                    flake.join("/")
                )));
            }
            let want = match self.overrides.get(path.as_slice()) {
                Some(rule) => rule.apply(want, &self.paths)?,
                None => want,
            };
            let edge = match want {
                Want::Follows(target) => Edge::Follows(target),
                Want::Input(input) => {
                    let previous = old.iter().find_map(|&(lock, node)| {
                        match self.olds[lock].graph.nodes[node].inputs.get(&name) {
                            Some(Edge::Node(child)) => Some((lock, *child)),
                            _ => None,
                        }
                    });
                    // An old entry with the same meaning would lock, but
                    // evaluation still refuses this declaration.
                    if input.unread_options {
                        return Err(BuildError::Invalid(format!(
                            "input '{}': evaluation reads Git URL options only as 'ref', 'rev', \
                             'dir' and 'shallow=1' without percent-encoding or empty options",
                            path.join("/")
                        )));
                    }
                    if input.argument && !self.update.contains(&path) {
                        match self.argument(&path, input, previous, real)? {
                            Some(id) => Edge::Node(id),
                            None => continue,
                        }
                    } else {
                        Edge::Node(self.input(&path, input, previous, real)?)
                    }
                }
            };
            self.graph.nodes[id].inputs.insert(name, edge);
        }
        Ok(())
    }

    // Warnings quote input paths, so they count as those do.
    fn warn(&mut self, text: String) -> Result<(), BuildError> {
        let text = printable_text(&text);
        self.paths.count(&text)?;
        self.warnings.push(text);
        Ok(())
    }

    // An input that only the arguments of `outputs` name. Nix looks the name up in a
    // registry, which jdix does not do, so only an entry of a lock can give its source.
    fn argument(
        &mut self,
        path: &[String],
        wanted: WantedInput,
        previous: Option<(usize, usize)>,
        parent_real: bool,
    ) -> Result<Option<usize>, BuildError> {
        let same = |node: &Node| node.original == wanted.original && node.flake == wanted.flake;
        if let Some((lock, node)) = previous
            && same(&self.olds[lock].graph.nodes[node])
        {
            return self
                .reuse(path, lock, node, wanted.origin, parent_real)
                .map(Some);
        }
        let label = path.join("/");
        let name = reference::shown_url(&wanted.original);
        if let Some(node) = self.current_entry(path)
            && same(&self.olds[0].graph.nodes[node])
        {
            self.warn(format!(
                "input '{label}' keeps its locked revision, because jdix does not look up \
                 '{name}' in a flake registry"
            ))?;
            return self
                .reuse(path, 0, node, wanted.origin, parent_real)
                .map(Some);
        }
        self.warn(format!(
            "input '{label}' is not locked: only the arguments of 'outputs' name it, and jdix does \
             not look up '{name}' in a flake registry"
        ))?;
        Ok(None)
    }

    fn input(
        &mut self,
        path: &[String],
        wanted: WantedInput,
        previous: Option<(usize, usize)>,
        parent_real: bool,
    ) -> Result<usize, BuildError> {
        let WantedInput {
            original,
            replaced_by,
            typed,
            ignored,
            origin,
            flake,
            ..
        } = wanted;
        // Everything here that opens or judges a source goes by the reference that is
        // locked, never by an `original` that it replaces.
        let replaced = replaced_by.is_some();
        let reference = replaced_by.unwrap_or_else(|| original.clone());
        if optional(&reference, "type") == Some("git") {
            check_git_directory(&reference, &path.join("/"))?;
        }
        // As in Nix, an override is resolved each time. jdix cannot do that for a registry
        // name, so an entry with the same one is as good.
        if let Some((lock, node)) = previous
            && (!replaced || optional(&reference, "type") == Some("indirect"))
            && !self.update.contains(path)
        {
            let old = &self.olds[lock].graph.nodes[node];
            // A pin that the old entry does not have is checked again.
            let pinned = reference::pins(&old.original).is_ok_and(|pins| {
                pins.iter().all(|pin| {
                    optional(&old.locked, "narHash")
                        .is_some_and(|locked| same_nar_hash(pin, locked))
                })
            });
            if same_declaration(&old.original, &reference, typed)
                && old.flake == flake
                && pinned
                && !loses_relative_path(old)
                && self.same_place(lock, old, &origin)
                // The user's own reference is resolved here, whatever a
                // downloaded lock says about it.
                && (origin.downloaded || self.refused_path(lock, old).is_none())
            {
                if self.changes_live(path, old, &origin) {
                    return self.relative(path, reference, origin, flake, previous, true);
                }
                return self.reuse(path, lock, node, origin, parent_real);
            }
        }
        if origin.downloaded && names_local_path(&reference) {
            let flake = origin.flake.as_deref().unwrap_or_default();
            // An update that takes the reference from the current lock.
            let recorded = previous.filter(|&(lock, node)| {
                !parent_real
                    && same_declaration(
                        &self.olds[lock].graph.nodes[node].original,
                        &reference,
                        typed,
                    )
            });
            return Err(match recorded {
                Some((lock, _)) if self.olds[lock].downloaded => {
                    self.refuse_entry(path, &reference, lock, flake)
                }
                Some(_) => self
                    .refuse_replaced_above(path)
                    .unwrap_or_else(|| refuse_recorded(path, &reference)),
                None => self.refuse_local(path, &reference, flake),
            });
        }
        if own::is_relative(&reference) {
            return self.relative(path, reference, origin, flake, previous, false);
        }
        if let Some(node) = self.kept_name(path, &reference, flake) {
            self.warn(format!(
                "input '{}' keeps its locked revision, because jdix does not look up '{}' in a \
                 flake registry",
                path.join("/"),
                reference::shown_url(&reference)
            ))?;
            return self.reuse(path, 0, node, origin, parent_real);
        }
        let fetched = self.fetch(path, &reference, flake)?;
        if !ignored.is_empty() {
            self.warn(format!(
                "input '{}': like Nix, jdix ignores {} in its URL",
                path.join("/"),
                ignored.join(", ")
            ))?;
        }
        let unread = reference::unread_parameters(&reference);
        if !unread.is_empty() {
            self.warn(format!(
                "input '{}': jdix sends '{}' in its URL to the server and does not use it otherwise; evaluation fails if it needs this input",
                path.join("/"),
                unread.join("', '")
            ))?;
        }
        // Nix locks a Git input with the contents that its own flake asks for.
        if fetched.locked.get("type").and_then(Value::as_str) == Some("git")
            && let Some(flake_nix) = &fetched.flake_nix
            && let Some(option) = declare::self_request(flake_nix, &fetched_dir(&fetched))
                .map_err(|err| in_input(path, err))?
        {
            return Err(BuildError::Unsupported(format!(
                "input '{}': its flake sets inputs.self.{option} = true",
                path.join("/")
            )));
        }
        let node = Node {
            locked: fetched.locked.clone(),
            original,
            flake,
            ..Node::default()
        };
        let id = self.create(node, &reference, origin)?;
        if replaced {
            self.replaced.push((id, reference));
        }
        if flake {
            let flake_nix = fetched.flake_nix.as_deref().unwrap_or_default();
            let declarations = declare::inputs(flake_nix, &fetched_dir(&fetched), &self.paths)
                .map_err(|err| in_input(path, err))?;
            let old = self.own_lock(id, path, fetched.flake_lock.as_deref())?;
            if !declarations.is_empty() {
                self.keep_overrides(path)?;
            }
            let place = fetched.place_for(&declarations);
            let wants = self
                .declared(id, path, declarations)
                .map_err(|err| in_input(path, err))?;
            self.compute(id, wants, path, old.as_slice(), true, place)?;
        }
        Ok(id)
    }

    // Add an entry. This alone decides whether the flake there is the user's own.
    // `reference` is what `node` is locked from: its `original`, unless the command line
    // replaces that.
    fn create(
        &mut self,
        node: Node,
        reference: &Attrs,
        origin: Origin,
    ) -> Result<usize, BuildError> {
        // A user's registry can resolve a name to a local path. In the store that
        // is a copy of some other flake.
        let named = optional(reference, "type") == Some("indirect");
        let copied = named
            && optional(&node.locked, "path").is_some_and(|path| path.starts_with("/nix/store/"));
        // Any other reference says itself what it is locked to.
        let local = if named {
            is_local(&node.locked)
        } else {
            is_local(reference) && locked_as_named(reference, &node.locked)
        };
        self.entries.push(Entry {
            downloaded: origin.downloaded || !local || copied,
            origin,
        });
        self.graph.add(node)
    }

    // Whether an old entry with the same reference is for the same place. A relative
    // path starts at the flake that names it. If there is no source to resolve the
    // input again, keep what may be the same: an entry of a lock from an older jdix can
    // have a `parent` that starts further down, and Nix 2.36.0 keeps an entry of a
    // dependency's lock if its `parent` is the same as it is there.
    fn same_place(&self, lock: usize, old: &Node, origin: &Origin) -> bool {
        if !origin.declared || !own::is_relative(&old.original) {
            return true;
        }
        let (Some(flake), prefix) = (&origin.flake, &self.olds[lock].prefix) else {
            return false;
        };
        own::parent(old).is_none_or(|parent| {
            **flake == *[prefix, &parent[..]].concat()
                || self.root.is_none()
                    && (**flake == *parent || prefix.is_empty() && flake.ends_with(&parent))
        })
    }

    // The entry that the current lock has for an input whose override is a registry
    // name. An update of the flake above it resolves it again, which only Nix can do.
    fn kept_name(&self, path: &[String], original: &Attrs, flake: bool) -> Option<usize> {
        if optional(original, "type") != Some("indirect")
            || *self.update == Update::All
            || self.update.contains(path)
            || self.overrides.get(path)?.reference.is_none()
        {
            return None;
        }
        let id = self.current_entry(path)?;
        let node = &self.olds[0].graph.nodes[id];
        (same_declaration(&node.original, original, false) && node.flake == flake).then_some(id)
    }

    // The entry at `path` in the current lock, which is the first of the old ones.
    fn current_entry(&self, path: &[String]) -> Option<usize> {
        let old = self.olds.first().filter(|old| old.prefix.is_empty())?;
        path.iter().try_fold(ROOT, |id, name| {
            match old.graph.nodes[id].inputs.get(name)? {
                Edge::Node(child) => Some(*child),
                Edge::Follows(_) => None,
            }
        })
    }

    // The local path in a node of an old lock, if that lock may not have one.
    fn refused_path<'n>(&self, lock: usize, node: &'n Node) -> Option<&'n Attrs> {
        let downloaded = self.olds[lock].downloaded;
        downloaded.then(|| downloaded::local_path(node)).flatten()
    }

    // Keep an old node as it is. Every entry that comes from an old lock goes through
    // here, so this checks it first. Its inputs come from the old lock unless
    // an override or update below it changes them.
    fn reuse(
        &mut self,
        path: &[String],
        lock: usize,
        node: usize,
        origin: Origin,
        parent_real: bool,
    ) -> Result<usize, BuildError> {
        let old = &self.olds[lock].graph.nodes[node];
        let flake = origin.flake.as_deref();
        let flake = flake.unwrap_or(&self.olds[lock].prefix);
        if let Some(attrs) = self.refused_path(lock, old) {
            return Err(self.refuse_entry(path, attrs, lock, flake));
        }
        let recorded = self.recorded_parent(lock, old);
        let parent = match &recorded {
            // The declarations say it for sure.
            _ if origin.declared && own::is_relative(&old.locked) => Some(flake.to_vec()),
            // Older versions of Nix wrote none. Nix 2.36.0 adds the flake above.
            None if own::is_relative(&old.locked) => Some(path[..path.len() - 1].to_vec()),
            _ => recorded.clone(),
        };
        // A node shared by several paths stays shared unless an update or
        // override below this path may resolve it differently here.
        let shared = !self.changes_below(path) && parent == recorded;
        if shared && let Some(&id) = self.copied.get(&(lock, node)) {
            self.entries[id].downloaded |= origin.downloaded;
            self.entries[id].origin.downloaded |= origin.downloaded;
            return Ok(id);
        }
        let mut old = self.olds[lock].graph.nodes[node].clone();
        let prefix = self.olds[lock].prefix.clone();
        if let Some(parent) = parent {
            old.extra.insert("parent".into(), self.parent(&parent)?);
        }
        let node_without_inputs = Node {
            inputs: BTreeMap::new(),
            ..old.clone()
        };
        let id = self.create(node_without_inputs, &old.original, origin.clone())?;
        if shared {
            self.copied.insert((lock, node), id);
        }
        self.read_own_flake(id, path, lock, node)?;
        let mut wants = BTreeMap::new();
        let mut stale = false;
        let updates_below = self.updates_below(path);
        for (name, edge) in &old.inputs {
            let child_path = [path, std::slice::from_ref(name)].concat();
            let want = match edge {
                Edge::Node(child) => {
                    let child = &self.olds[lock].graph.nodes[*child];
                    // As for a follows edge below. An update further down finds out itself
                    // which flake names the path.
                    let outside = own::is_relative(&child.locked)
                        && self
                            .recorded_parent(lock, child)
                            .is_some_and(|parent| !parent.starts_with(path));
                    let declared = self
                        .overrides
                        .get(child_path.as_slice())
                        .is_some_and(|rule| rule.reference.is_some());
                    stale |= parent_real && outside && !declared && !updates_below;
                    Want::Input(WantedInput {
                        original: child.original.clone(),
                        replaced_by: None,
                        unread_options: false,
                        typed: false,
                        ignored: Vec::new(),
                        argument: false,
                        origin: self.recorded_origin(id, &child_path, lock, child)?,
                        flake: child.flake,
                    })
                }
                Edge::Follows(target) => {
                    let target = self
                        .paths
                        .join(&prefix, target)
                        .map_err(|_| graph::too_deep())?;
                    // A follows edge pointing outside this input came from
                    // an override by its parent. If the parent no longer
                    // declares it, the input's own declaration applies.
                    let declared = self
                        .overrides
                        .get(child_path.as_slice())
                        .is_some_and(|rule| rule.follows.is_some() || rule.replaces_follows);
                    stale |= parent_real && !target.starts_with(path) && !declared;
                    Want::Follows(target)
                }
            };
            wants.insert(name.clone(), want);
        }
        if stale {
            // Of a downloaded lock, only a store path gets here.
            if names_local_path(&old.locked) {
                if origin.downloaded {
                    let flake = origin.flake.as_deref().unwrap_or_default();
                    return Err(self.refuse_entry(path, &old.locked, lock, flake));
                }
                if self.olds[lock].downloaded {
                    let flake = self.olds[lock].prefix.clone();
                    return Err(self.refuse_entry(path, &old.locked, lock, &flake));
                }
                if replaces_with_local(&old) {
                    return Err(refuse_replaced(path, path, &old));
                }
            }
            // Inputs the old lock lacks come from the input's own lock.
            if own::is_relative(&old.original) {
                let previous = Some((lock, node));
                let id = self.relative(path, old.original, origin, old.flake, previous, true)?;
                if shared {
                    self.copied.insert((lock, node), id);
                }
                return Ok(id);
            }
            let fetched = self.fetch_locked(path, &old.locked, old.flake)?;
            let flake_nix = fetched.flake_nix.as_deref().unwrap_or_default();
            let declarations = declare::inputs(flake_nix, &fetched_dir(&fetched), &self.paths)
                .map_err(|err| in_input(path, err))?;
            let mut olds = vec![(lock, node)];
            olds.extend(self.own_lock(id, path, fetched.flake_lock.as_deref())?);
            let place = fetched.place_for(&declarations);
            let wants = self
                .declared(id, path, declarations)
                .map_err(|err| in_input(path, err))?;
            self.compute(id, wants, path, &olds, true, place)?;
        } else {
            self.compute(id, wants, path, &[(lock, node)], false, None)?;
        }
        Ok(id)
    }

    // Whether the kept entry at `path` is a flake in the root's own source that has an
    // updated input. It can have changed since it was locked, so read its inputs again.
    fn changes_live(&self, path: &[String], old: &Node, origin: &Origin) -> bool {
        let Some(mut above) = origin.flake.as_ref().map(|flake| flake.len()) else {
            return false;
        };
        if !origin.declared
            || !old.flake
            || self.root.is_none()
            || !self.updates_below(path)
            || !own::is_relative(&old.original)
        {
            return false;
        }
        // The flake that names a relative path is always closer to the root.
        while above > 0 {
            let id = self.open[above].node;
            if !own::is_relative(&self.graph.nodes[id].locked) {
                return false;
            }
            match &self.entries[id].origin.flake {
                Some(flake) if flake.len() < above => above = flake.len(),
                _ => return false,
            }
        }
        true
    }

    // The length of the input path of the nearest flake above `path` that has a source
    // of its own.
    fn own_source(&self, path: &[String]) -> usize {
        (0..path.len())
            .rev()
            .find(|&len| !own::is_relative(&self.graph.nodes[self.open[len].node].locked))
            .unwrap_or(0)
    }

    // Lock an input at a relative path, which is part of the source of the flake that
    // names it. Nothing outside that source is read, also not through a link. The entry
    // is made from the reference alone, never from the `locked` of an old one. With
    // `keep`, its inputs stay as the entry `previous` has them.
    fn relative(
        &mut self,
        path: &[String],
        original: Attrs,
        mut origin: Origin,
        flake: bool,
        previous: Option<(usize, usize)>,
        keep: bool,
    ) -> Result<usize, BuildError> {
        let label = path.join("/");
        // An old lock can have a reference that no declaration could.
        declare::check_relative(&label, &original)?;
        let relative = text(&original, "path", &label)?;
        let above = match &origin.flake {
            Some(flake) if origin.declared => Some(flake.len()),
            flake => {
                let recorded = flake.as_deref().unwrap_or_default();
                self.naming_flake(path, recorded, &original)?
            }
        };
        let base = above.map(|len| self.place(&path[..len])).transpose()?;
        let (Some(above), Some(base)) = (above, base.flatten()) else {
            if let Some(err) = self.refuse_replaced_above(path) {
                return Err(err);
            }
            return Err(BuildError::Unsupported(format!(
                "input '{label}': the relative path '{relative}' is in the source of the flake \
                 that names it, which cannot be read here"
            )));
        };
        let place = base.join(relative).ok_or_else(|| {
            BuildError::Invalid(format!(
                "input '{label}': the relative path '{relative}' leaves the source of the flake \
                 that names it"
            ))
        })?;
        if !flake {
            place.check_link(&label)?;
        }
        let files = flake.then(|| place.read(&label)).transpose()?;
        let parent = self.parent(&path[..above])?;
        origin.flake = Some(self.paths.keep(&path[..above], &[])?);
        origin.downloaded |= self.entries[self.open[above].node].downloaded;
        let node = Node {
            locked: original.clone(),
            original: original.clone(),
            flake,
            extra: [("parent".to_owned(), parent)].into_iter().collect(),
            ..Node::default()
        };
        let id = self.create(node, &original, origin)?;
        if let Some(files) = files {
            let flake_nix = files.flake_nix.unwrap_or_default();
            let declarations = declare::inputs(&flake_nix, &place.dir, &self.paths)
                .map_err(|err| in_input(path, err))?;
            let mut olds: Vec<_> = previous.filter(|_| keep).into_iter().collect();
            olds.extend(self.own_lock(id, path, files.flake_lock.as_deref())?);
            if !declarations.is_empty() {
                self.keep_overrides(path)?;
            }
            let wants = self
                .declared(id, path, declarations)
                .map_err(|err| in_input(path, err))?;
            self.compute(id, wants, path, &olds, true, Some(place))?;
        }
        Ok(id)
    }

    // Who named the reference of an entry that only an old lock names, for the input at
    // `path` of the flake `id`. The lock does not say, so it is the user only if the
    // text of one of their flakes has it or if nothing above it was downloaded.
    fn recorded_origin(
        &self,
        id: usize,
        path: &[String],
        lock: usize,
        node: &Node,
    ) -> Result<Origin, BuildError> {
        let recorded = own::is_relative(&node.locked)
            .then(|| self.recorded_parent(lock, node))
            .flatten();
        if let Some(flake) = self.own.names(path, &node.original, recorded.as_deref()) {
            return Ok(Origin::declared(flake, false));
        }
        let above = self.nearest_download(id, &path[..path.len() - 1]);
        let flake = recorded.as_deref().or(above);
        Ok(Origin {
            downloaded: above.is_some(),
            flake: flake
                .map(|flake| self.paths.keep(flake, &[]))
                .transpose()
                .map_err(|_| graph::too_deep())?,
            declared: false,
        })
    }

    // The input path from the root that an old node has as its `parent`. In its own
    // lock the path starts at the root of that.
    fn recorded_parent(&self, lock: usize, node: &Node) -> Option<Vec<String>> {
        let parent = own::parent(node)?;
        Some([&*self.olds[lock].prefix, &parent].concat())
    }

    // An input path as the `parent` of an entry.
    fn parent(&mut self, flake: &[String]) -> Result<Value, BuildError> {
        // All of it goes into the new lock.
        self.parent_bytes += flake.iter().map(String::len).sum::<usize>();
        crate::sources::check_lock_size(self.parent_bytes)?;
        Ok(flake.iter().cloned().map(Value::String).collect())
    }

    // Refuse a local path that an old lock has for the input at `path`, which the
    // downloaded `flake` names.
    fn refuse_entry(
        &self,
        path: &[String],
        attrs: &Attrs,
        lock: usize,
        flake: &[String],
    ) -> BuildError {
        let lock = &self.olds[lock];
        if lock.downloaded && lock.prefix.is_empty() {
            downloaded::refuse(&path.iter().map(String::as_str).collect::<Vec<_>>(), attrs)
        } else {
            self.refuse_local(path, attrs, flake)
        }
    }

    fn refuse_local(&self, path: &[String], attrs: &Attrs, flake: &[String]) -> BuildError {
        let input = path.join("/");
        let named_by = match flake {
            [] => "the downloaded flake itself".to_owned(),
            path => format!("the downloaded flake of input '{}'", path.join("/")),
        };
        let option = format!("pass --override-input {input} REFERENCE");
        // The user cannot edit a flake.nix that was downloaded.
        let instead = if flake.is_empty() {
            format!("{option} or open the flake from a local checkout")
        } else if self.entries[ROOT].downloaded {
            option
        } else {
            format!(
                "set {} in your flake.nix or {option}",
                override_option(&input)
            )
        };
        BuildError::Invalid(format!(
            "input '{input}': the local path '{}' comes from {named_by}, and only your own \
             flakes can name local paths; to use it anyway, {instead}",
            reference::shown_url(attrs)
        ))
    }

    // The error for an input at `path` that needs the files or the declarations of a flake
    // of the user, if flake.lock has that one in place of another source. Anybody can
    // have written that, so such a flake counts as downloaded until the command line
    // names it again.
    fn refuse_replaced_above(&self, path: &[String]) -> Option<BuildError> {
        let replaced = self.replaced_flake(&path[..path.len() - 1])?;
        let node = &self.graph.nodes[self.open[replaced.len()].node];
        Some(refuse_replaced(path, replaced, node))
    }

    // The input that brings the flake at `path` from such a place: that flake, or one
    // above it if all between them are local.
    fn replaced_flake<'p>(&self, path: &'p [String]) -> Option<&'p [String]> {
        for len in (1..=path.len()).rev() {
            let node = &self.graph.nodes[self.open[len].node];
            if replaces_with_local(node) {
                return Some(&path[..len]);
            }
            // What a flake from elsewhere names would still be refused.
            if !is_local(&node.locked) {
                return None;
            }
        }
        None
    }

    // The closest downloaded flake among `id`, which is at `path`, and those above it.
    fn nearest_download<'p>(&self, id: usize, path: &'p [String]) -> Option<&'p [String]> {
        if self.entries[id].downloaded {
            return Some(path);
        }
        (0..path.len())
            .rev()
            .find(|&len| self.entries[self.open[len].node].downloaded)
            .map(|len| &path[..len])
    }

    // Record the references that the user's own flake at `path` names, for its
    // inputs and as overrides below them. Read the flake only when an update
    // needs that, and in the revision that the lock keeps.
    fn read_own_flake(
        &mut self,
        id: usize,
        path: &[String],
        lock: usize,
        node: usize,
    ) -> Result<(), BuildError> {
        if self.entries[id].downloaded || !self.updates_unclear_path(id, path, lock, node) {
            return Ok(());
        }
        let old = self.olds[lock].graph.nodes[node].clone();
        let live =
            optional(&old.original, "type") == Some("path") && names_local_path(&old.original);
        if !live && !names_local_path(&old.locked) {
            // It has a relative path, in a source that was read before. If it
            // was not, the update is refused.
            let origin = &self.entries[id].origin;
            if let Some(flake) = origin.flake.as_ref().filter(|_| origin.declared) {
                self.own.read_relative(path, flake, &old, &self.paths)?;
            }
            return Ok(());
        }
        let label = path.join("/");
        let source = self.locked_source(&old.original, &old.locked, &label)?;
        let (fetched, held) = self.finish(&source, old.flake, &label)?;
        if live {
            self.fetched
                .insert(fetch_key(&old.original, old.flake), fetched.clone());
        }
        let flake_nix = fetched.flake_nix.as_deref().unwrap_or_default();
        self.own
            .read_absolute(path, (source, held), flake_nix, &self.paths)
            .map_err(|err| in_input(path, err))
    }

    // Record what the flakes above the one at `path` override below it. That flake
    // was resolved again, but an old lock gave the inputs of some flakes above it,
    // so their declarations are not known yet. Nix 2.36.0 reads those that have an
    // updated input below them, in the revision that the lock keeps. It does not
    // read the others, whose overrides then no longer apply.
    fn keep_overrides(&mut self, path: &[String]) -> Result<(), BuildError> {
        for depth in 0..path.len() {
            let above = &path[..depth];
            let open = &self.open[depth];
            if open.real || !self.graph.nodes[open.node].flake || !self.updates_below(above) {
                continue;
            }
            let rules = match &self.open[depth].overrides {
                Some(rules) => rules.clone(),
                None => {
                    let rules = Rc::new(self.read_overrides(above, path)?);
                    self.open[depth].overrides = Some(rules.clone());
                    rules
                }
            };
            // The flakes closer to the root take precedence.
            for (input, rule) in rules.iter() {
                if is_below(input, path) {
                    self.overrides
                        .entry(input.clone())
                        .or_default()
                        .merge(rule.clone());
                }
            }
        }
        Ok(())
    }

    fn read_overrides(
        &mut self,
        flake: &[String],
        updated: &[String],
    ) -> Result<Overrides, BuildError> {
        let place = self.place(flake)?;
        let Some((flake_nix, dir)) = place.and_then(|place| Some((place.flake_nix()?, place.dir)))
        else {
            let again = self.replaced_flake(flake).map(|replaced| {
                let replaced = replaced.join("/");
                format!(
                    "; flake.lock does not record who chose the local path of '{replaced}', so \
                     if it was you, pass --override-input {replaced} REFERENCE again"
                )
            });
            let (flake, updated) = (flake.join("/"), updated.join("/"));
            self.warn(format!(
                "the flake of input '{flake}' cannot be read here, so inputs that it overrides \
                 below '{updated}' are locked without its overrides{}",
                again.unwrap_or_default()
            ))?;
            return Ok(Vec::new());
        };
        let downloaded = self.entries[self.open[flake.len()].node].downloaded;
        self.rules(flake, &flake_nix, &dir, downloaded)
            .map_err(|err| in_input(flake, err))
    }

    // The overrides that the text of the flake at `flake` declares.
    fn rules(
        &self,
        flake: &[String],
        flake_nix: &str,
        dir: &str,
        downloaded: bool,
    ) -> Result<Overrides, BuildError> {
        let origin = Origin::declared(self.paths.keep(flake, &[])?, downloaded);
        let mut rules = Vec::new();
        for (input, declaration) in declare::overrides(flake_nix, dir, &self.paths)? {
            let rule = match declaration {
                Ok(declaration) => Override::declared(&declaration, &origin, &self.paths)?,
                Err(problem) => Override {
                    problem: Some(problem),
                    origin: origin.clone(),
                    ..Override::default()
                },
            };
            rules.push((self.paths.keep(flake, &input)?, rule));
        }
        Ok(rules)
    }

    // Where the files of the flake at `path` are, which is the updated input's
    // parent or above that. `None` if this locker has no access to them.
    fn place(&mut self, path: &[String]) -> Result<Option<own::Place<'a>>, BuildError> {
        if path.is_empty() {
            return Ok(self.root.clone());
        }
        if let Some(place) = &self.open[path.len()].place {
            return Ok(place.clone());
        }
        let place = self.find_place(path)?;
        self.open[path.len()].place = Some(place.clone());
        Ok(place)
    }

    fn find_place(&mut self, path: &[String]) -> Result<Option<own::Place<'a>>, BuildError> {
        let id = self.open[path.len()].node;
        let node = &self.graph.nodes[id];
        if own::is_relative(&node.locked) {
            let Some((parent, relative)) = own::relative_place(node) else {
                return Ok(None);
            };
            let original = node.original.clone();
            let above = if self.entries[id].origin.declared {
                parent.len()
            } else {
                let Some(above) = self.naming_flake(path, &parent, &original)? else {
                    return Ok(None);
                };
                above
            };
            if above != parent.len() {
                let parent = self.parent(&path[..above])?;
                self.graph.nodes[id].extra.insert("parent".into(), parent);
                self.entries[id].origin.flake = Some(self.paths.keep(&path[..above], &[])?);
            }
            let downloaded = self.entries[self.open[above].node].downloaded;
            self.entries[id].downloaded |= downloaded;
            self.entries[id].origin.downloaded |= downloaded;
            let place = self.place(&path[..above])?;
            return Ok(place.and_then(|place| place.join(&relative)));
        }
        let (original, locked) = (node.original.clone(), node.locked.clone());
        // An entry that a downloaded flake names can be in the user's lock, but
        // nothing here opens it.
        if self.entries[id].downloaded && names_local_path(&locked) {
            return Ok(None);
        }
        let place = match self.own.place(path) {
            Some(place) => Some(place),
            None => {
                let source = self.locked_source(&original, &locked, &path.join("/"))?;
                let held = self.remaining.charge(&source.archive, &path.join("/"))?;
                own::Place::of_input(source, held)
            }
        };
        // A directory is read as it is now. What it says is only for this entry if
        // it is still what the entry has.
        if let (Some(place), Some(pinned)) = (&place, optional(&locked, "narHash"))
            && place
                .nar_hash()
                .is_some_and(|hash| !same_nar_hash(&hash, pinned))
        {
            let input = path.join("/");
            return Err(BuildError::Invalid(format!(
                "input '{input}': '{}' is not what flake.lock has for it (NAR hash mismatch), so \
                 the inputs below it cannot be locked; update '{input}' itself",
                reference::shown_url(&original)
            )));
        }
        Ok(place)
    }

    // The length of the input path of the flake that names the relative path at
    // `path`. The lock records it as `parent`, but a lock from an older jdix can
    // have a wrong one, which starts at a flake below the root of the lock. Then the
    // flakes above show what it should be. `None` if one of them cannot be read here.
    fn naming_flake(
        &mut self,
        path: &[String],
        parent: &[String],
        original: &Attrs,
    ) -> Result<Option<usize>, BuildError> {
        // The nearest flake above that has a source of its own. Usually it, or one
        // between it and the input, names the path.
        let nearest = self.own_source(path);
        let recorded = path.starts_with(parent).then_some(parent.len());
        let mut possible = BTreeSet::new();
        for start in (0..=parent.len()).filter(|&len| path.starts_with(&parent[..len])) {
            for at in start..=nearest {
                let candidate = [&path[..at], &parent[start..]].concat();
                if is_below(path, &candidate) {
                    possible.insert(candidate.len());
                }
            }
        }
        let recorded = recorded.filter(|len| possible.contains(len));
        let near = recorded.filter(|&len| len >= nearest);
        if near.is_some() && possible.range(nearest..).count() == 1 {
            return Ok(near);
        }
        if let Some(len) = recorded
            && self.names_relative(path, len, original)? == Some(true)
        {
            return Ok(Some(len));
        }
        let mut named = Vec::new();
        for len in possible.into_iter().filter(|len| Some(*len) != recorded) {
            match self.names_relative(path, len, original)? {
                Some(true) => named.push(len),
                Some(false) => {}
                None => return Ok(None),
            }
        }
        match named.as_slice() {
            [found] => Ok(Some(*found)),
            [] if near.is_some() => Ok(near),
            _ => Err(BuildError::Invalid(format!(
                "input '{}': flake.lock has the wrong 'parent' for its relative path; \
                 update '{}' to correct that",
                path.join("/"),
                path[..nearest.max(1)].join("/")
            ))),
        }
    }

    // Whether the flake at the first `above` names of `path` declares the relative
    // path that the input at `path` has. `None` if it cannot be read here.
    fn names_relative(
        &mut self,
        path: &[String],
        above: usize,
        original: &Attrs,
    ) -> Result<Option<bool>, BuildError> {
        let place = self.place(&path[..above])?;
        let (flake_nix, dir) = if above == 0 {
            (
                self.flake_nix.to_owned(),
                place.map(|place| place.dir).unwrap_or_default(),
            )
        } else {
            match place.and_then(|place| Some((place.flake_nix()?, place.dir))) {
                Some(flake) => flake,
                None => return Ok(None),
            }
        };
        own::names_input(&flake_nix, &dir, &path[above..], original)
            .map(Some)
            .map_err(|err| in_input(&path[..above], err))
    }

    // The source of an old entry. A directory has no older revision to read.
    fn locked_source(
        &mut self,
        original: &Attrs,
        locked: &Attrs,
        label: &str,
    ) -> Result<Source, BuildError> {
        let limits = self.remaining.limits(locked);
        // An override can have replaced the local path that `original` names.
        if optional(original, "type") == Some("path")
            && names_local_path(original)
            && locked_as_named(original, locked)
        {
            resolve_source(&mut self.send, original, limits, self.spool, label)
        } else {
            fetch_locked_source(&mut self.send, locked, limits, self.spool, label)
        }
    }

    // Whether an update resolves a local path below the old node at `path`
    // again, and a downloaded flake above that input could have named it.
    fn updates_unclear_path(&self, id: usize, path: &[String], lock: usize, node: usize) -> bool {
        let Update::Inputs(inputs) = self.update else {
            return false;
        };
        let nodes = &self.olds[lock].graph.nodes;
        let below_download = self.nearest_download(id, path).is_some();
        inputs
            .iter()
            .filter_map(|input| input.strip_prefix(path))
            .any(|names| {
                let mut unclear = below_download;
                let mut current = &nodes[node];
                for (depth, name) in names.iter().enumerate() {
                    unclear |=
                        depth > 0 && !(is_local(&current.original) || is_local(&current.locked));
                    let Some(Edge::Node(child)) = current.inputs.get(name) else {
                        return false;
                    };
                    current = &nodes[*child];
                    // An override decides without the flakes above it, for the
                    // updated input and for one that it replaces above that.
                    let last = depth + 1 == names.len();
                    let input = [path, &names[..=depth]].concat();
                    if self.overrides.get(input.as_slice()).is_some_and(|rule| {
                        rule.follows.is_some()
                            || rule.command_line
                            || rule.reference.as_ref().is_some_and(|reference| {
                                last || !same_declaration(&current.original, reference, rule.typed)
                            })
                    }) {
                        return false;
                    }
                }
                unclear && !names.is_empty() && is_local(&current.original)
            })
    }

    // Whether an update or override names an input below `path`.
    fn changes_below(&self, path: &[String]) -> bool {
        self.updates_below(path) || self.overrides.keys().any(|other| is_below(other, path))
    }

    fn updates_below(&self, path: &[String]) -> bool {
        matches!(self.update, Update::Inputs(inputs)
            if inputs.iter().any(|other| is_below(other, path)))
    }

    // Register a fetched flake's own lock, if it has one.
    fn own_lock(
        &mut self,
        id: usize,
        path: &[String],
        flake_lock: Option<&str>,
    ) -> Result<Option<(usize, usize)>, BuildError> {
        let Some(text) = flake_lock else {
            return Ok(None);
        };
        let graph = Graph::parse(text).map_err(|err| in_lock_of(path, err))?;
        self.olds.push(OldLock {
            graph,
            prefix: self.paths.keep(path, &[])?,
            downloaded: self.entries[id].downloaded,
        });
        Ok(Some((self.olds.len() - 1, ROOT)))
    }

    fn fetch(
        &mut self,
        path: &[String],
        original: &Attrs,
        flake: bool,
    ) -> Result<Rc<Fetched<'a>>, BuildError> {
        let key = fetch_key(original, flake);
        if let Some(fetched) = self.fetched.get(&key) {
            return Ok(fetched.clone());
        }
        let label = path.join("/");
        let limits = self.remaining.limits(original);
        let source = resolve_source(&mut self.send, original, limits, self.spool, &label)?;
        if let Some(warning) = &source.warning {
            self.warn(warning.clone())?;
        }
        let (fetched, held) = self.finish(&source, flake, &label)?;
        fetched.set_place(source, held, flake, &self.remaining)?;
        self.fetched.insert(key, fetched.clone());
        Ok(fetched)
    }

    fn fetch_locked(
        &mut self,
        path: &[String],
        locked: &Attrs,
        flake: bool,
    ) -> Result<Rc<Fetched<'a>>, BuildError> {
        let label = path.join("/");
        let limits = self.remaining.limits(locked);
        let source = fetch_locked_source(&mut self.send, locked, limits, self.spool, &label)?;
        let (fetched, held) = self.finish(&source, flake, &label)?;
        fetched.set_place(source, held, flake, &self.remaining)?;
        Ok(fetched)
    }

    fn finish(
        &mut self,
        source: &Source,
        flake: bool,
        label: &str,
    ) -> Result<(Rc<Fetched<'a>>, Held), BuildError> {
        let held = self.remaining.charge(&source.archive, label)?;
        let files = read_flake(source, flake, label)?;
        let fetched = Rc::new(Fetched {
            place: RefCell::default(),
            locked: source.locked.clone(),
            flake_nix: files.flake_nix,
            flake_lock: files.flake_lock,
        });
        Ok((fetched, held))
    }
}

fn is_below(path: &[String], above: &[String]) -> bool {
    path.len() > above.len() && path.starts_with(above)
}

fn fetch_key(original: &Attrs, flake: bool) -> String {
    format!("{flake}{}", sorted(original.clone()))
}

/// The attributes as JSON with sorted keys, also if serde_json's `preserve_order` is on.
fn sorted(attrs: Attrs) -> Value {
    let mut value = Value::Object(attrs);
    value.sort_all_objects();
    value
}

/// Whether a reference reads an absolute path of this machine. The null device
/// is never opened. A relative path stays inside the source that names it.
fn names_local_path(attrs: &Attrs) -> bool {
    if optional(attrs, "type") == Some("path") {
        return optional(attrs, "path").is_some_and(|path| path.starts_with('/'));
    }
    let Some(url) = optional(attrs, "url") else {
        return false;
    };
    if optional(attrs, "type") == Some("file") && reference::is_null_device(url) {
        return false;
    }
    match url.split_once(':') {
        // Such as `file` or `git+file`, in any case.
        Some((scheme, _)) if !scheme.contains('/') => {
            scheme.rsplit('+').next().is_some_and(|scheme| {
                ["file", "path"]
                    .iter()
                    .any(|s| scheme.eq_ignore_ascii_case(s))
            })
        }
        _ => url.starts_with(['/', '.', '~']),
    }
}

/// Whether a flake that the user names this way is their own. That includes a
/// relative path, which is part of the flake that names it.
fn is_local(attrs: &Attrs) -> bool {
    optional(attrs, "type") == Some("path") || names_local_path(attrs)
}

// Whether a node is locked to a local path that its reference does not name. Only a
// registry name can stand for another place.
fn replaces_with_local(node: &Node) -> bool {
    names_local_path(&node.locked)
        && optional(&node.original, "type") != Some("indirect")
        && !locked_as_named(&node.original, &node.locked)
}

// The input at `path` needs the flake at `replaced`, which is that input or above it.
fn refuse_replaced(path: &[String], replaced: &[String], node: &Node) -> BuildError {
    let replaced = replaced.join("/");
    BuildError::Invalid(format!(
        "input '{}': flake.lock has the local path '{}' for the input '{replaced}', which \
         is declared as '{}', and does not record who chose it; if it was you, pass \
         --override-input {replaced} REFERENCE again with this command, or else update \
         '{replaced}' to go back to what is declared",
        path.join("/"),
        reference::shown_url(&node.locked),
        reference::shown_url(&node.original)
    ))
}

// The user may have named this path with an override on the command line.
fn refuse_recorded(path: &[String], attrs: &Attrs) -> BuildError {
    let input = path.join("/");
    let url = reference::shown_url(attrs);
    BuildError::Invalid(format!(
        "input '{input}': cannot update the local path '{url}' from flake.lock, which does not \
         record whether you or a downloaded flake named it; to use it, set {} in your flake.nix \
         or pass --override-input {input} REFERENCE again",
        override_option(&input)
    ))
}

// `inputs.dep.inputs.lib.url` for the input `dep/lib`.
fn override_option(input: &str) -> String {
    format!("inputs.{}.url", input.replace('/', ".inputs."))
}

// The root is no input, so an error about it stays as it is.
fn in_input(path: &[String], err: BuildError) -> BuildError {
    if path.is_empty() {
        return err;
    }
    let context = |message: String| format!("input '{}': {message}", path.join("/"));
    match err {
        BuildError::Invalid(message) => BuildError::Invalid(context(message)),
        BuildError::Unsupported(message) => BuildError::Unsupported(context(message)),
        other => other,
    }
}

// An error of [Graph::parse] starts with the name of the file.
fn in_lock_of(path: &[String], err: BuildError) -> BuildError {
    let context = |message: String| match message.strip_prefix("flake.lock") {
        Some(rest) => format!("flake.lock of input '{}'{rest}", path.join("/")),
        None => format!("flake.lock of input '{}': {message}", path.join("/")),
    };
    match err {
        BuildError::Invalid(message) => BuildError::Invalid(context(message)),
        BuildError::Unsupported(message) => BuildError::Unsupported(context(message)),
        other => other,
    }
}

// What is refused before the first request for a Git input.
fn check_git(original: &Attrs, label: &str) -> Result<(), BuildError> {
    only(original, &GIT, label)?;
    if flag(original, "submodules") {
        return Err(BuildError::Unsupported(format!(
            "input '{label}': Git submodules"
        )));
    }
    check_git_directory(original, label)
}

// The evaluator reads no other directory of a Git input, so do not record or
// keep one.
fn check_git_directory(original: &Attrs, label: &str) -> Result<(), BuildError> {
    match original.get("dir") {
        Some(dir)
            if !dir
                .as_str()
                .is_some_and(|dir| flake_directory(dir).is_some()) =>
        {
            Err(BuildError::Invalid(format!(
                "input '{label}': invalid 'dir' {}",
                match dir.as_str() {
                    Some(name) if !jdix_core::redact::shows_parameter("dir", name) => {
                        "***".to_owned()
                    }
                    _ => dir.to_string(),
                }
            )))
        }
        _ => Ok(()),
    }
}

// Older Nix releases repeat the directory of a Git input in its URL, as in
// `"dir": "sub", "url": "https://example.org/r?dir=sub"`. Return the URL without
// it, or `None` if the URL names a directory that the attribute does not.
fn without_directory(attrs: &Attrs) -> Option<&str> {
    let url = optional(attrs, "url")?;
    match url.split_once("?dir=") {
        None => Some(url),
        Some((base, named)) => (Some(named) == optional(attrs, "dir")).then_some(base),
    }
}

// Whether a lock entry records this declaration. Nix 2.36.0 keeps an entry whose
// URL repeats the directory, in its old spelling, when it locks again.
fn same_declaration(recorded: &Attrs, declared: &Attrs, typed: bool) -> bool {
    if recorded == declared {
        return true;
    }
    if let kind @ Some("tarball" | "file") = optional(recorded, "type") {
        // Nix and older jdix releases write the same URL in different ways.
        let (Some(old), Some(new)) = (optional(recorded, "url"), optional(declared, "url")) else {
            return false;
        };
        let mut recorded = recorded.clone();
        recorded.insert("url".into(), new.into());
        let same = if typed {
            jdix_nix_eval::locked_inputs::same_typed_url
        } else {
            jdix_nix_eval::locked_inputs::same_download_url
        };
        return kind == optional(declared, "type") && recorded == *declared && same(old, new);
    }
    if optional(recorded, "type") != Some("git") {
        return false;
    }
    let Some(url) = without_directory(recorded) else {
        return false;
    };
    let mut recorded = recorded.clone();
    recorded.insert("url".into(), url.into());
    recorded == *declared
}

// Whether an override replaced the relative path of an entry. As in Nix, it lasts only
// for the call that has it.
fn loses_relative_path(node: &Node) -> bool {
    own::is_relative(&node.original) && !own::is_relative(&node.locked)
}

// Whether an entry with a local reference is locked to the place that it names. Nix
// 2.18 to 2.36 and jdix write the same path or URL in both records, but one of the URLs
// can repeat the directory.
fn locked_as_named(original: &Attrs, locked: &Attrs) -> bool {
    let kind = optional(original, "type");
    if kind != optional(locked, "type") {
        return false;
    }
    let key = if kind == Some("path") { "path" } else { "url" };
    original.get(key) == locked.get(key)
        || kind == Some("git")
            && without_directory(original).is_some_and(|url| without_directory(locked) == Some(url))
}

fn indirect(id: &str) -> Attrs {
    let mut attrs = Attrs::new();
    attrs.insert("id".into(), id.into());
    attrs.insert("type".into(), "indirect".into());
    attrs
}

/// Fetch one flake reference, as `nix flake prefetch` does. The reference
/// is resolved as an input would be (see [FlakeLocker]), and nothing is
/// written to a store.
pub fn prefetch_flake<R: Read>(
    reference: &str,
    mut send: impl FnMut(&Request<'_>) -> io::Result<R>,
) -> Result<Prefetched, BuildError> {
    let original = reference::parse(reference)?;
    let limits = TarballLimits {
        nar_bytes: LargeSource::MAX_NAR,
        entries: MAX_ARCHIVE_ENTRIES,
    };
    let label = printable_text(&jdix_core::redact::url(reference));
    let source = resolve_source(&mut send, &original, limits, None, &label)?;
    let store_path = source
        .archive
        .index()
        .map_err(|err| BuildError::Invalid(format!("flake reference '{label}': {err}")))?
        .source_path()?;
    let mut locked = source.locked;
    locked.remove("narHash");
    Ok(Prefetched {
        locked: sorted(locked),
        original: sorted(original),
        nar_hash: source.nar_hash,
        store_path,
    })
}

/// Resolve and fetch one remote flake reference into a [crate::LocalFlake]
/// ready for evaluation and metadata inspection. The snapshot receives the
/// remote source's metadata (`rev`, `shortRev`, `lastModified`, `lastModifiedDate`,
/// `narHash`, `outPath`) on `self`, as a locked input does.
pub fn fetch_flake<R: Read>(
    reference: &str,
    mut send: impl FnMut(&Request<'_>) -> io::Result<R>,
) -> Result<FetchedFlake, BuildError> {
    let original = reference::parse(reference)?;
    let limits = TarballLimits {
        nar_bytes: LargeSource::MAX_NAR,
        entries: MAX_ARCHIVE_ENTRIES,
    };
    let label = printable_text(&jdix_core::redact::url(reference));
    let source = resolve_source(&mut send, &original, limits, None, &label)?;
    fetched(source, original, &label, crate::LocalFlake::from_archive)
}

// The snapshot of a verified source, which `open` makes from the archive and the
// directory of the flake.
fn fetched(
    source: Source,
    original: Attrs,
    label: &str,
    open: fn(PinnedArchive, &str) -> Result<crate::LocalFlake, BuildError>,
) -> Result<FetchedFlake, BuildError> {
    let store_path = source
        .archive
        .index()
        .map_err(|err| BuildError::Invalid(format!("flake reference '{label}': {err}")))?
        .source_path()?;
    let dir = optional(&source.locked, "dir").unwrap_or_default();
    let flake_dir = flake_directory(dir).unwrap_or_else(|| dir.to_owned());
    let flake_nix = match &*flake_dir {
        "" => "flake.nix".to_owned(),
        dir => format!("{dir}/flake.nix"),
    };
    let missing = |err: &io::Error| err.kind() == io::ErrorKind::NotFound;
    if let Ok(tree) = source.archive.index()
        && tree
            .file_contents(&flake_nix)
            .is_err_and(|err| missing(&err))
    {
        return Err(BuildError::Invalid(format!(
            "'{}' does not contain a '{}'",
            label,
            printable_text(&shown_file(&flake_dir, "flake.nix"))
        )));
    }
    let mut flake = open(source.archive, &flake_dir)?;
    let last_modified = source.locked.get("lastModified").and_then(Value::as_u64);
    if let Some(rev) = source.locked.get("rev").and_then(Value::as_str) {
        let rev_count = source.locked.get("revCount").and_then(Value::as_u64);
        flake = flake.with_git_revision(rev, last_modified.unwrap_or(0), rev_count)?;
    } else if let Some(time) = last_modified {
        flake = flake.with_last_modified(time);
    }
    if source.locked.get("type").and_then(Value::as_str) != Some("git") {
        flake = flake.with_archive_source();
    }
    Ok(FetchedFlake {
        flake,
        locked: sorted(source.locked),
        original: sorted(original),
        nar_hash: source.nar_hash,
        store_path,
    })
}

impl Prefetched {
    /// The locked reference as a URL, without `narHash`.
    pub fn locked_url(&self) -> String {
        self.locked
            .as_object()
            .map(reference::to_url)
            .unwrap_or_default()
    }

    /// The line upstream prints to stderr, without a newline.
    pub fn message(&self) -> String {
        format!(
            "Downloaded '{}' to '{}' (hash '{}').",
            printable_text(
                &self
                    .locked
                    .as_object()
                    .map(reference::shown_url)
                    .unwrap_or_default()
            ),
            printable_text(&self.store_path),
            printable_text(&self.nar_hash)
        )
    }

    /// The `--json` document, compact with sorted keys, without a newline.
    pub fn json(&self) -> String {
        let mut document = serde_json::json!({
            "hash": self.nar_hash,
            "locked": self.locked,
            "original": self.original,
            "storePath": self.store_path,
        });
        // Its fields are public, so a caller can have changed them.
        document.sort_all_objects();
        document.to_string()
    }
}

/// Render locked attributes as the URL lock messages show.
pub fn locked_flake_url(locked: &Value) -> String {
    locked
        .as_object()
        .map(reference::to_url)
        .unwrap_or_default()
}

/// A fetched source: its locked attributes, including `narHash`, and the
/// verified archive.
struct Source {
    locked: Attrs,
    archive: PinnedArchive,
    nar_hash: String,
    warning: Option<String>,
}

struct FlakeFiles {
    flake_nix: Option<String>,
    flake_lock: Option<String>,
}

fn read_flake(source: &Source, flake: bool, label: &str) -> Result<FlakeFiles, BuildError> {
    if !flake {
        return Ok(FlakeFiles {
            flake_nix: None,
            flake_lock: None,
        });
    }
    let tree = source
        .archive
        .index()
        .map_err(|err| BuildError::Invalid(format!("input '{label}': {err}")))?;
    let dir = optional(&source.locked, "dir").unwrap_or_default();
    // The evaluator refuses every other spelling.
    let dir = flake_directory(dir).unwrap_or_else(|| dir.to_owned());
    read_flake_in(&tree, &dir, label)
}

// A file of a flake for a message, without a value that is in the name of its directory.
fn shown_file(dir: &str, name: &str) -> String {
    match jdix_core::redact::directory(dir) {
        "" => name.to_owned(),
        dir => format!("{dir}/{name}"),
    }
}

fn read_flake_in(tree: &LargeSource<'_>, dir: &str, label: &str) -> Result<FlakeFiles, BuildError> {
    let path = |name: &str| {
        if dir.is_empty() {
            name.to_owned()
        } else {
            format!("{dir}/{name}")
        }
    };
    let read = |name: &str, max: usize| -> Result<Option<String>, BuildError> {
        let file = path(name);
        let found = tree.file_contents(&file);
        let file = shown_file(dir, name);
        // Before the file is read.
        if found.as_ref().is_ok_and(|contents| contents.len() > max) {
            return Err(BuildError::Invalid(format!(
                "input '{label}': '{file}' is too large"
            )));
        }
        match found.and_then(|contents| contents.bytes()) {
            Ok(bytes) => String::from_utf8(bytes.to_vec()).map(Some).map_err(|_| {
                BuildError::Invalid(format!("input '{label}': '{file}' is not UTF-8"))
            }),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(BuildError::Invalid(format!(
                "input '{label}': reading '{file}': {err}"
            ))),
        }
    };
    let flake_nix = read("flake.nix", MAX_FLAKE_NIX)?.ok_or_else(|| {
        BuildError::Invalid(format!(
            "input '{label}': source tree does not contain a '{}' file",
            shown_file(dir, "flake.nix")
        ))
    })?;
    Ok(FlakeFiles {
        flake_nix: Some(flake_nix),
        flake_lock: read("flake.lock", MAX_FLAKE_LOCK)?,
    })
}

fn text<'a>(attrs: &'a Attrs, key: &str, label: &str) -> Result<&'a str, BuildError> {
    attrs
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| BuildError::Invalid(format!("input '{label}': missing '{key}'")))
}

fn optional<'a>(attrs: &'a Attrs, key: &str) -> Option<&'a str> {
    attrs.get(key).and_then(Value::as_str)
}

fn flag(attrs: &Attrs, key: &str) -> bool {
    attrs.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn only(attrs: &Attrs, allowed: &[&str], label: &str) -> Result<(), BuildError> {
    let others = attrs.keys().filter(|key| !allowed.contains(&key.as_str()));
    match others.min() {
        Some(key) => Err(BuildError::Unsupported(format!(
            "input '{label}': attribute '{key}' of a {} input",
            optional(attrs, "type").unwrap_or("typeless")
        ))),
        None => Ok(()),
    }
}

fn copy(from: &Attrs, to: &mut Attrs, keys: &[&str]) {
    for key in keys {
        if let Some(value) = from.get(*key) {
            to.insert((*key).to_owned(), value.clone());
        }
    }
}

// Whether two hashes have the same digest. One without a digest equals none.
fn same_nar_hash(a: &str, b: &str) -> bool {
    canonical_nar_hash(a).is_some_and(|a| canonical_nar_hash(b) == Some(a))
}

fn check_pin(original: &Attrs, nar_hash: &str, label: &str) -> Result<(), BuildError> {
    match reference::pins(original)?
        .iter()
        .find(|pinned| !same_nar_hash(pinned, nar_hash))
    {
        Some(pinned) => Err(BuildError::Invalid(format!(
            "input '{label}': NAR hash mismatch: expected {}, got {nar_hash}",
            printable_text(pinned)
        ))),
        None => Ok(()),
    }
}

// The attributes of a GitHub and of a Git input.
const GITHUB: [&str; 8] = [
    "type", "owner", "repo", "ref", "rev", "dir", "host", "narHash",
];
const GIT: [&str; 8] = [
    "type",
    "url",
    "ref",
    "rev",
    "dir",
    "shallow",
    "submodules",
    "narHash",
];

// The attributes of a tarball or file input, and those that the lock repeats.
const DOWNLOAD: [&str; 7] = [
    "type",
    "url",
    "narHash",
    "dir",
    "rev",
    "revCount",
    "lastModified",
];
const DOWNLOAD_NAMED: [&str; 4] = ["dir", "rev", "revCount", "lastModified"];

// Evaluation reads no larger lock, so do not write one.
fn check_lock_limits(lock: &str) -> Result<(), BuildError> {
    use jdix_nix_eval::locked_inputs::{Error, MAX_INPUTS, MAX_NODES, resolve};
    crate::sources::check_lock_size(lock.len())?;
    let value: Value = serde_json::from_str(lock).map_err(|err| {
        BuildError::Invalid(format!("the new flake.lock is not valid JSON: {err}"))
    })?;
    let nodes = value["nodes"].as_object();
    let count = nodes.map_or(0, Attrs::len);
    let inputs: usize = nodes
        .into_iter()
        .flat_map(Attrs::values)
        .filter_map(|node| node["inputs"].as_object())
        .map(Attrs::len)
        .sum();
    // Evaluation can refuse the lock for another reason before it counts.
    Err(BuildError::Invalid(if count > MAX_NODES {
        format!("the new flake.lock has {count} nodes, but jdix evaluates at most {MAX_NODES}")
    } else if inputs > MAX_INPUTS {
        format!("the new flake.lock has {inputs} inputs, but jdix evaluates at most {MAX_INPUTS}")
    } else if matches!(resolve(lock), Err(Error::Limit)) {
        format!("the new flake.lock cannot be evaluated: {}", Error::Limit)
    } else {
        // What evaluation does not support in an input is no reason to stop here.
        return Ok(());
    }))
}

// The limits of a source that is in memory as a whole.
fn in_memory(limits: TarballLimits) -> TarballLimits {
    TarballLimits {
        nar_bytes: limits.nar_bytes.min(LargeSource::MAX_NAR),
        ..limits
    }
}

// The limits of an archive that goes through `spool`, if there is one.
fn archive_limits(limits: TarballLimits, spool: Option<&Spool>) -> TarballLimits {
    match spool {
        Some(_) => limits,
        None => in_memory(limits),
    }
}

fn git_failure(err: Failure, all: usize) -> BuildError {
    err.naming_limits("a Git input", LargeSource::MAX_NAR, all)
        .into()
}

// Resolve an unlocked reference to a locked source.
fn resolve_source<R: Read>(
    send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
    original: &Attrs,
    limits: impl Into<Limits>,
    spool: Option<&Spool>,
    label: &str,
) -> Result<Source, BuildError> {
    let Limits { one: limits, all } = limits.into();
    let source = match optional(original, "type").unwrap_or_default() {
        "github" => github(send, original, limits, spool, label)?,
        "git" => git_source(send, original, in_memory(limits), all, label)?,
        "path" => path_source(original, in_memory(limits), label)?,
        "tarball" => {
            only(original, &DOWNLOAD, label)?;
            let url = text(original, "url", label)?;
            let link = OnceLock::new();
            let archive = download(send, url, Some(&link), limits, spool, label)?;
            check_link(optional(original, "rev"), link.get(), label)?;
            let (archive, nar_hash, last_modified) =
                unpack(archive, optional(original, "narHash"), label)?;
            let mut locked = Attrs::new();
            if last_modified > 0 {
                locked.insert("lastModified".into(), last_modified.into());
            }
            // As in Nix, a declared time replaces that of the archive.
            copy(original, &mut locked, &DOWNLOAD_NAMED);
            locked.insert("narHash".into(), nar_hash.clone().into());
            locked.insert("type".into(), "tarball".into());
            locked.insert("url".into(), url.into());
            let warning = immutable::apply(original, &mut locked, link.get(), label)?;
            Source {
                locked,
                archive,
                nar_hash,
                warning,
            }
        }
        "file" => {
            only(original, &DOWNLOAD, label)?;
            let url = text(original, "url", label)?;
            let bytes = if reference::is_null_device(url) {
                Vec::new()
            } else {
                download_file(send, url, limits, label)?
            };
            let nar_hash = jdix_store::source::nar_hash(&file_nar(&bytes));
            check_pin(original, &nar_hash, label)?;
            let archive = limits
                .pin_file(&bytes, &nar_hash)
                .map_err(|err| BuildError::Invalid(format!("input '{label}': {err}")))?;
            let mut locked = Attrs::new();
            copy(original, &mut locked, &DOWNLOAD_NAMED);
            locked.insert("narHash".into(), nar_hash.clone().into());
            locked.insert("type".into(), "file".into());
            locked.insert("url".into(), url.into());
            Source {
                locked,
                archive,
                nar_hash,
                warning: None,
            }
        }
        "indirect" => {
            return Err(BuildError::Unsupported(format!(
                "input '{label}': flake registry lookups ('{}'); jdix never fetches the \
                 global registry, so use an explicit URL such as \
                 'github:NixOS/nixpkgs/nixos-unstable'",
                reference::shown_url(original)
            )));
        }
        other => {
            return Err(BuildError::Unsupported(format!(
                "input '{label}': resolving '{other}' inputs"
            )));
        }
    };
    check_pin(original, &source.nar_hash, label)?;
    Ok(source)
}

fn github<R: Read>(
    send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
    original: &Attrs,
    limits: TarballLimits,
    spool: Option<&Spool>,
    label: &str,
) -> Result<Source, BuildError> {
    only(original, &GITHUB, label)?;
    let owner = text(original, "owner", label)?;
    let repo = text(original, "repo", label)?;
    let host = optional(original, "host");
    let rev = match optional(original, "rev") {
        Some(rev) => rev.to_owned(),
        None => {
            let base = github_repository(host, owner, repo);
            resolve_ref(send, &base, optional(original, "ref"), label)?.0
        }
    };
    let url = forge_archive(Forge::Github, host, owner, repo, &rev);
    let archive = download(send, &url, None, limits, spool, label)?;
    let (archive, nar_hash, last_modified) = unpack(archive, optional(original, "narHash"), label)?;
    let mut locked = Attrs::new();
    copy(original, &mut locked, &["dir", "host", "owner", "repo"]);
    locked.insert("lastModified".into(), last_modified.into());
    locked.insert("narHash".into(), nar_hash.clone().into());
    locked.insert("rev".into(), rev.into());
    locked.insert("type".into(), "github".into());
    Ok(Source {
        locked,
        archive,
        nar_hash,
        warning: None,
    })
}

fn github_repository(host: Option<&str>, owner: &str, repo: &str) -> String {
    format!(
        "https://{}/{owner}/{repo}.git",
        host.unwrap_or("github.com")
    )
}

/// Resolve a branch, tag, full reference name or `HEAD` (when `name` is
/// `None`) to a commit. Returns the commit and the full reference name.
fn resolve_ref<R: Read>(
    send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
    base: &str,
    name: Option<&str>,
    label: &str,
) -> Result<(String, Option<String>), BuildError> {
    let candidates = match name {
        None | Some("HEAD") => vec!["HEAD".to_owned()],
        Some(name) if name.starts_with("refs/") => vec![name.to_owned()],
        Some(name) => vec![format!("refs/heads/{name}"), format!("refs/tags/{name}")],
    };
    let refs = git::ls_refs(send, base, &candidates, label)?;
    for candidate in &candidates {
        let Some(found) = refs.iter().find(|r| &r.name == candidate) else {
            continue;
        };
        if found.id.is_empty() {
            return Err(BuildError::Invalid(format!(
                "input '{label}': '{}' has no commits",
                jdix_core::redact::url(base)
            )));
        }
        let rev = found.peeled.clone().unwrap_or_else(|| found.id.clone());
        let full = if candidate == "HEAD" {
            found.symref_target.clone()
        } else {
            Some(candidate.clone())
        };
        return Ok((rev, full));
    }
    Err(BuildError::Invalid(format!(
        "input '{label}': cannot find Git revision '{}' in '{}'",
        reference::shown_name(name.unwrap_or("HEAD")),
        jdix_core::redact::url(base)
    )))
}

fn git_source<R: Read>(
    send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
    original: &Attrs,
    limits: TarballLimits,
    all: usize,
    label: &str,
) -> Result<Source, BuildError> {
    check_git(original, label)?;
    let url = text(original, "url", label)?;
    let shallow = flag(original, "shallow");
    let named = optional(original, "ref");
    let mut locked = Attrs::new();
    copy(original, &mut locked, &["dir", "ref"]);
    let (archive, nar_hash) = if let Some(path) = url.strip_prefix("file://") {
        if !path.starts_with('/') {
            return Err(BuildError::Unsupported(format!(
                "input '{label}': relative 'git+file' paths"
            )));
        }
        let selector = match (optional(original, "rev"), named) {
            (Some(rev), _) => git::local::Selector::Rev(rev),
            (None, Some(name)) => git::local::Selector::Reference(name),
            (None, None) => git::local::Selector::Head,
        };
        let commit = git::local::read(Path::new(path), selector, !shallow, limits, label)
            .map_err(|err| git_failure(err, all))?;
        if named.is_none()
            && let Some(reference) = commit.reference
        {
            locked.insert("ref".into(), reference.into());
        }
        locked.insert("lastModified".into(), commit.last_modified.into());
        locked.insert("rev".into(), commit.rev.into());
        if let Some(count) = commit.rev_count {
            locked.insert("revCount".into(), count.into());
        }
        (commit.archive, commit.nar_hash)
    } else if url.starts_with("https://") || url.starts_with("http://") {
        let rev = match optional(original, "rev") {
            Some(rev) => rev.to_owned(),
            None => {
                let (rev, full) = resolve_ref(send, url, named, label)?;
                if named.is_none()
                    && let Some(full) = full
                {
                    locked.insert("ref".into(), full.into());
                }
                rev
            }
        };
        let resolved = git::resolve(send, url, &rev, shallow, limits, label)
            .map_err(|err| git_failure(err, all))?;
        locked.insert("lastModified".into(), resolved.last_modified.into());
        locked.insert("rev".into(), rev.into());
        if let Some(count) = resolved.rev_count {
            locked.insert("revCount".into(), count.into());
        }
        (resolved.archive, resolved.nar_hash)
    } else {
        return Err(BuildError::Unsupported(format!(
            "input '{label}': Git URL '{}'; only https and file URLs are supported",
            jdix_core::redact::url(url)
        )));
    };
    if shallow {
        locked.insert("shallow".into(), true.into());
    }
    locked.insert("narHash".into(), nar_hash.clone().into());
    locked.insert("type".into(), "git".into());
    locked.insert("url".into(), url.into());
    Ok(Source {
        locked,
        archive,
        nar_hash,
        warning: None,
    })
}

fn path_source(original: &Attrs, limits: TarballLimits, label: &str) -> Result<Source, BuildError> {
    only(
        original,
        &["type", "path", "narHash", "lastModified", "dir"],
        label,
    )?;
    let path = text(original, "path", label)?;
    if !path.starts_with('/') {
        return Err(BuildError::Unsupported(format!(
            "input '{label}': the relative path '{path}' has no flake to start from"
        )));
    }
    let root = Path::new(path);
    let nar = nar_from_directory(root, |_| true).map_err(|err| BuildError::Fetch {
        url: format!("path:{path}"),
        source: err,
    })?;
    let nar_hash = jdix_store::source::nar_hash(&nar);
    let archive = limits
        .verify_nar(nar, &nar_hash)
        .map_err(|err| BuildError::Invalid(format!("input '{label}': {err}")))?;
    let mut locked = Attrs::new();
    locked.insert("lastModified".into(), newest_mtime(root).into());
    // Nix takes a given time as it is.
    copy(original, &mut locked, &["dir", "lastModified"]);
    locked.insert("narHash".into(), nar_hash.clone().into());
    locked.insert("path".into(), path.into());
    locked.insert("type".into(), "path".into());
    Ok(Source {
        locked,
        archive,
        nar_hash,
        warning: None,
    })
}

// The newest modification time below `root`, as upstream reports a path
// input's lastModified.
fn newest_mtime(root: &Path) -> u64 {
    let mut newest = 0;
    let mut stack = vec![(root.to_owned(), 0)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.path().symlink_metadata() else {
                continue;
            };
            if let Ok(modified) = meta.modified()
                && let Ok(since) = modified.duration_since(std::time::UNIX_EPOCH)
            {
                newest = newest.max(since.as_secs());
            }
            if meta.is_dir() && depth < 256 {
                stack.push((entry.path(), depth + 1));
            }
        }
    }
    newest
}

// Fetch a locked source again and check it against its narHash.
fn fetch_locked_source<R: Read>(
    send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
    locked: &Attrs,
    limits: impl Into<Limits>,
    spool: Option<&Spool>,
    label: &str,
) -> Result<Source, BuildError> {
    let Limits { one: limits, all } = limits.into();
    let nar_hash = text(locked, "narHash", label)?;
    let kind = optional(locked, "type").unwrap_or_default();
    // Evaluation does not read a directory from a lock. Request nothing for any other
    // entry that it refuses.
    let pin = match kind {
        "path" => None,
        _ => Some(downloaded::fetch_pin(label, locked)?),
    };
    let archive = match kind {
        "github" | "gitlab" | "sourcehut" | "tarball" => {
            let url = pin.map(|pin| download_key(label, &pin)).transpose()?;
            let url = url.flatten().ok_or_else(|| {
                BuildError::Invalid(format!("input '{label}': no archive to download"))
            })?;
            let archive = download(send, &url, None, limits, spool, label)?;
            unpack(archive, Some(nar_hash), label)?.0
        }
        "git" => {
            text(locked, "url", label)?;
            let url = without_directory(locked).ok_or_else(|| {
                BuildError::Invalid(format!(
                    "input '{label}': the locked URL names a directory other than 'dir'"
                ))
            })?;
            let rev = text(locked, "rev", label)?;
            let submodules = locked
                .get("submodules")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if let Some(path) = url.strip_prefix("file://") {
                if submodules {
                    return Err(BuildError::Unsupported(format!(
                        "source node {label:?}: git+file submodules are unsupported"
                    )));
                }
                // The lock already records revCount.
                let commit = git::local::read(
                    Path::new(path),
                    git::local::Selector::Rev(rev),
                    false,
                    in_memory(limits),
                    label,
                )
                .map_err(|err| git_failure(err, all))?;
                check_pin(locked, &commit.nar_hash, label)?;
                commit.archive
            } else {
                git::download(
                    send,
                    &git::Pin {
                        url,
                        rev,
                        submodules,
                        last_modified: locked.get("lastModified").and_then(Value::as_u64),
                        rev_count: locked.get("revCount").and_then(Value::as_u64),
                    },
                    nar_hash,
                    in_memory(limits),
                    label,
                )
                .map_err(|err| git_failure(err, all))?
                .0
            }
        }
        "path" => {
            let source = path_source(
                &[
                    ("type".to_owned(), Value::from("path")),
                    ("path".to_owned(), Value::from(text(locked, "path", label)?)),
                ]
                .into_iter()
                .collect(),
                in_memory(limits),
                label,
            )?;
            check_pin(locked, &source.nar_hash, label)?;
            source.archive
        }
        other => {
            return Err(BuildError::Unsupported(format!(
                "input '{label}': fetching locked '{other}' inputs"
            )));
        }
    };
    Ok(Source {
        locked: locked.clone(),
        archive,
        nar_hash: nar_hash.to_owned(),
        warning: None,
    })
}

fn download<R: Read>(
    send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
    url: &str,
    link: Option<&OnceLock<String>>,
    limits: TarballLimits,
    spool: Option<&Spool>,
    label: &str,
) -> Result<UnpackedDownload, BuildError> {
    let max = transfer_limit(archive_limits(limits, spool).nar_bytes);
    let archive = send(&Request { link, ..get(url) })
        .and_then(|response| {
            // As in [unpack], locking only charges the archives that it uses.
            Download::read_unpacking(response, max, spool, limits, &mut TarballWork::default())
        })
        .map_err(|source| {
            if SpoolError::is_in(&source) {
                return source.into();
            }
            BuildError::Fetch {
                url: jdix_core::redact::url(url),
                source,
            }
        })?;
    if archive.len() > max {
        return Err(too_large(label));
    }
    Ok(archive)
}

// A plain file input is small, so it stays in memory.
fn download_file<R: Read>(
    send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
    url: &str,
    limits: TarballLimits,
    label: &str,
) -> Result<Vec<u8>, BuildError> {
    let max = limits.nar_bytes.min(MAX_FILE);
    let mut bytes = Vec::new();
    send(&get(url))
        .and_then(|response| response.take(max as u64 + 1).read_to_end(&mut bytes))
        .map_err(|source| BuildError::Fetch {
            url: jdix_core::redact::url(url),
            source,
        })?;
    if bytes.len() > max {
        return Err(too_large(label));
    }
    Ok(bytes)
}

fn too_large(label: &str) -> BuildError {
    BuildError::Invalid(format!("input '{label}': download exceeds the size limit"))
}

// If the server names an immutable link of an archive, Nix takes the commit from
// that link and refuses it if the flake declares another one. Without such a link
// it records the declared commit. Nix compares no other parameter.
fn check_link(
    declared: Option<&str>,
    links: Option<&String>,
    label: &str,
) -> Result<(), BuildError> {
    let (Some(declared), Some(links)) = (declared, links) else {
        return Ok(());
    };
    // Nix reads only this form of the header, and the last one of several.
    let exact = link::recorded(links);
    // In another form, a different commit is still a reason to stop. That is a link
    // beside others in one header, or one with other parameters.
    let other = || {
        let mut links = links.lines().flat_map(link::immutable);
        links.next_back()
    };
    let named = match exact {
        Some(url) => reference::link_commit(url),
        None => match other().and_then(reference::link_commit) {
            None => return Ok(()),
            named => named,
        },
    };
    if named.as_deref() == Some(declared) {
        return Ok(());
    }
    // Any other text in the link can be a secret.
    let named = match named {
        Some(rev) if rev.len() == 40 && rev.bytes().all(|b| b.is_ascii_hexdigit()) => rev,
        Some(_) => "no valid commit".to_owned(),
        None => "no commit".to_owned(),
    };
    Err(BuildError::Invalid(format!(
        "input '{label}': the flake declares the commit {declared}, but the server's immutable \
         link names {named}"
    )))
}

// Check an unpacked archive. With a pinned hash the NAR must match it.
fn unpack(
    archive: UnpackedDownload,
    pinned: Option<&str>,
    label: &str,
) -> Result<(PinnedArchive, String, u64), BuildError> {
    let spooled = archive.is_spooled();
    // Without a digest, the text matches no source.
    let hash = pinned.map(|hash| canonical_nar_hash(hash).unwrap_or_else(|| hash.to_owned()));
    let tarball = archive
        .finish(hash.as_deref(), &mut TarballWork::default())
        .map_err(|err| {
            let (most, all) = match spooled {
                true => (LargeSource::MAX_FILE_NAR, MAX_FILE_NAR_BYTES),
                false => (LargeSource::MAX_NAR, MAX_NAR_BYTES),
            };
            let err = Failure::archive(&err, format!("input '{label}': {err}"));
            BuildError::from(err.naming_limits("one input", most, all))
        })?;
    let hash = hash.unwrap_or_else(|| tarball.archive.nar_hash());
    Ok((tarball.archive, hash, tarball.last_modified))
}

// The NAR of one non-executable regular file.
fn file_nar(contents: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(contents.len() + 128);
    for token in [
        b"nix-archive-1".as_slice(),
        b"(",
        b"type",
        b"regular",
        b"contents",
        contents,
        b")",
    ] {
        out.extend_from_slice(&(token.len() as u64).to_le_bytes());
        out.extend_from_slice(token);
        out.resize(out.len().next_multiple_of(8), 0);
    }
    out
}

#[cfg(test)]
mod tests;
