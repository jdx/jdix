//! Retain the original NARs behind explicit shallow Git fetchTree grants.

use crate::derivation::store::store_name;
use crate::sources::SourceNar;
use crate::{BuildError, LocalFlake};
use jdix_nix_eval::locked_inputs::{FetchPin, Location};
use jdix_nix_eval::verified::{FetchTree, FlakeClosure};
use jdix_store::source::LargeSource;
use std::collections::{BTreeMap, BTreeSet};

const MAX_ENTRIES: usize = jdix_store::source::TarballLimits::MAX_ENTRIES;
const MAX_IDENTITIES: usize = 512 * 1024;

struct Snapshot<'a> {
    pin: &'a FetchPin,
    nar: &'a [u8],
    index: LargeSource<'a>,
}

impl Snapshot<'_> {
    fn tree(&self) -> Result<FetchTree<'_>, BuildError> {
        FetchTree::from_trusted_shallow_git(self.pin, &self.index)
            .map_err(|err| BuildError::Invalid(err.to_string()))
    }
}

/// Caller-authenticated shallow Git archives for a single local evaluation
/// and its build. No lock inputs are replaced and no download is attempted.
pub struct ShallowGitSources<'a> {
    snapshots: Vec<Snapshot<'a>>,
    // Only the demand driver can bind these trees to an evaluated graph.
    pub(crate) binding: Option<[u8; 32]>,
}

impl<'a> ShallowGitSources<'a> {
    /// Bind each pin to the complete uncompressed NAR. Independently
    /// authenticate each URL, full commit, committer time and NAR hash
    /// together as required by [FetchTree::from_trusted_shallow_git].
    /// Neither a project declaration nor a cache hit supplies that authority.
    ///
    /// The set shares a 256 MiB and 100,000 entry budget. At most 511
    /// additional trees fit alongside the root. The evaluator checks its
    /// combined limit again including all locked inputs.
    pub fn from_trusted_pins(inputs: &[(&'a FetchPin, &'a [u8])]) -> Result<Self, BuildError> {
        let limit = || BuildError::Invalid("shallow Git sources exceed input limits".into());
        if inputs.len() > 511 {
            return Err(limit());
        }
        // Count each grant even if several borrow the same bytes. Reject
        // oversized sets before hashing or retaining any indexes.
        inputs
            .iter()
            .try_fold(LargeSource::MAX_NAR, |left, (_, nar)| {
                left.checked_sub(nar.len()).ok_or_else(limit)
            })?;
        let mut entries = MAX_ENTRIES;
        let mut seen = BTreeSet::new();
        let mut snapshots = Vec::with_capacity(inputs.len());
        for &(pin, nar) in inputs {
            let index = LargeSource::verify(nar, &pin.nar_hash)
                .map_err(|err| BuildError::Invalid(format!("shallow Git source: {err}")))?;
            entries = entries
                .checked_sub(index.entries().count())
                .ok_or_else(limit)?;
            let snapshot = Snapshot { pin, nar, index };
            snapshot.tree()?;
            if let Location::Git { url, rev, .. } = &pin.location
                && !seen.insert((url, rev))
            {
                return Err(BuildError::Invalid("duplicate shallow Git pin".into()));
            }
            snapshots.push(snapshot);
        }
        Ok(Self {
            snapshots,
            binding: None,
        })
    }

    /// Whether this view contains no Git trees. In a producer callback,
    /// this is true before the first Git demand. It does not imply that
    /// the caller's original policy contained no grants.
    pub fn is_empty(&self) -> bool {
        self.snapshots.is_empty()
    }

    /// Supply these grants as [jdix_nix_eval::verified::SourceOptions::fetch_trees].
    /// All evaluated code can read each complete tree through an exact request.
    pub fn fetch_trees(&self) -> Result<Vec<FetchTree<'_>>, BuildError> {
        self.snapshots.iter().map(Snapshot::tree).collect()
    }

    /// Assemble source NARs for [crate::ClosureOptions::with_sources] from
    /// the same trusted local snapshot and unchanged closure evaluated with
    /// [Self::fetch_trees]. Include only referenced whole Git trees alongside
    /// the local root and generated sources. The planner rechecks every
    /// staged identity and still requires signed cache dependencies.
    ///
    /// Whole-tree copies may have different store names. Limit the search
    /// to 524,288 candidate identities. Charge each referenced Git path,
    /// including aliases, to a shared 256 MiB and 100,000 entry budget.
    pub fn plan_sources<'s>(
        &'s self,
        root: &'s LocalFlake,
        closure: &'s FlakeClosure,
    ) -> Result<BTreeMap<String, &'s [u8]>, BuildError> {
        let mut sources = root.plan_sources(closure)?;
        for (path, nar) in self.copies(&closure.sources)? {
            if sources
                .insert(path, nar)
                .is_some_and(|previous| previous != nar)
            {
                return Err(conflict());
            }
        }
        Ok(sources)
    }

    pub(crate) fn add_copies<'s>(
        &'s self,
        sources: &mut BTreeMap<String, SourceNar<'s>>,
        paths: &BTreeSet<String>,
    ) -> Result<(), BuildError> {
        for (path, nar) in self.copies(paths)? {
            if let Some(previous) = sources.insert(path, nar.into())
                && !previous.is(nar)
            {
                return Err(conflict());
            }
        }
        Ok(())
    }

    fn copies<'s>(
        &'s self,
        paths: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, &'s [u8]>, BuildError> {
        let mut copies = BTreeMap::new();
        if self.snapshots.is_empty() {
            return Ok(copies);
        }
        // A copy keeps the NAR digest, but its name changes the store
        // identity. Bound the cross product before computing any hashes.
        let limit = || BuildError::Invalid("shallow Git copies exceed planning limits".into());
        if paths.len() > MAX_IDENTITIES / self.snapshots.len() {
            return Err(limit());
        }
        let mut bytes = LargeSource::MAX_NAR;
        let mut entries = MAX_ENTRIES;
        for path in paths {
            // store_name validates the 32-byte hash and separating dash.
            let name = &store_name(path)?[33..];
            for snapshot in &self.snapshots {
                let candidate = snapshot.index.named_path_metered("", name, |_| Ok(()))?;
                if candidate != *path {
                    continue;
                }
                bytes = bytes.checked_sub(snapshot.nar.len()).ok_or_else(limit)?;
                entries = entries
                    .checked_sub(snapshot.index.entries().count())
                    .ok_or_else(limit)?;
                copies.insert(candidate, snapshot.nar);
                break;
            }
        }
        Ok(copies)
    }
}

fn conflict() -> BuildError {
    BuildError::Invalid("conflicting local source NARs".into())
}

impl ShallowGitSources<'_> {
    pub(in crate::sources) fn bound(mut self, binding: Option<[u8; 32]>) -> Self {
        self.binding = binding;
        self
    }

    /// Namespace private host receipts by the evaluated graph and the exact
    /// Git inputs used, including each URL, revision, timestamp and NAR hash.
    /// This is a lookup key only. Recheck the current approvals and the
    /// independent receipt pin before replay, even after a key match.
    pub fn selection_key(&self) -> Result<[u8; 32], BuildError> {
        self.binding.ok_or_else(|| {
            BuildError::Invalid(
                "expected exactly the shallow Git grants demanded by this selection".into(),
            )
        })
    }

    pub(crate) fn verify_selection(
        &self,
        root: &LocalFlake,
        closure: &FlakeClosure,
        producer: bool,
    ) -> Result<[u8; 32], BuildError> {
        let expected = self.selection_key()?;
        let current = Self::identity(
            root.nar_hash(),
            closure,
            producer,
            self.snapshots.iter().map(|s| s.pin),
        )?;
        if current != expected {
            return Err(BuildError::Invalid("changed shallow Git selection".into()));
        }
        Ok(expected)
    }

    // FlakeClosure has public mutable fields. Bind them while still in the
    // driver. Stream the graph and hash raw generated bytes without copying
    // them into a second representation. Never persist the URLs or packs.
    pub(in crate::sources) fn identity<'p>(
        root: &str,
        graph: &FlakeClosure,
        producer: bool,
        pins: impl Iterator<Item = &'p FetchPin>,
    ) -> Result<[u8; 32], BuildError> {
        use sha2::{Digest, Sha256};
        let mut digest = Sha256::new();
        let mut grants = Vec::new();
        for pin in pins {
            let key = pin
                .shallow_git_tree()
                .ok_or_else(|| BuildError::Invalid("invalid shallow Git pin".into()))?;
            grants.push((key, &pin.nar_hash));
        }
        grants.sort_unstable();
        serde_json::to_writer(
            HashWriter(&mut digest),
            &(
                "shallow-git-build-v1",
                root,
                producer,
                grants,
                &graph.attribute,
                &graph.drv_path,
                &graph.output_name,
                &graph.sources,
                &graph.imported_outputs,
            ),
        )?;
        for (path, nar) in &graph.generated_sources {
            serde_json::to_writer(
                HashWriter(&mut digest),
                &("source", path, hex::encode(Sha256::digest(nar))),
            )?;
        }
        for (path, text) in &graph.generated_texts {
            serde_json::to_writer(
                HashWriter(&mut digest),
                &(
                    "generated-text",
                    path,
                    hex::encode(Sha256::digest(&text.contents)),
                    &text.references,
                ),
            )?;
        }
        for (path, aterm) in &graph.source_derivations {
            serde_json::to_writer(
                HashWriter(&mut digest),
                &(
                    "source-drv",
                    path,
                    hex::encode(Sha256::digest(aterm.as_bytes())),
                ),
            )?;
        }
        for (path, drv) in &graph.derivations {
            serde_json::to_writer(
                HashWriter(&mut digest),
                &("drv", path, &drv.outputs, &drv.json),
            )?;
        }
        Ok(digest.finalize().into())
    }
}

struct HashWriter<'a>(&'a mut sha2::Sha256);

impl std::io::Write for HashWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        use sha2::Digest;
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
