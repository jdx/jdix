//! Evaluate using a single verified index for each distinct input.
use super::{FetchedSources, evaluation_text};
use crate::{BuildError, Installable, ResolvedInstallable};
use jdix_nix_eval::Suggestions;
use jdix_nix_eval::locked_inputs::SeparateInputs;
use jdix_nix_eval::verified::{self, AvailableInputs, FlakeClosure, SourceOptions};
use jdix_store::source::LargeSource;
use std::collections::{BTreeMap, btree_map::Entry};

/// The differences between a lock and its flakes that the caller shows the user, as in
/// [AvailableInputs].
#[derive(Clone, Copy, Default)]
pub(crate) struct Accepted<'a> {
    pub replaced: bool,
    pub separate: Option<&'a SeparateInputs>,
    /// Where to add what to say about a name that isn't there.
    pub suggestions: Option<&'a Suggestions>,
}

impl FetchedSources {
    /// Evaluate `packages.<system>.<package>` of the root flake, or
    /// `legacyPackages.<system>.<package>` as `nix build` falls back to,
    /// and return every derivation needed to build it with its `.drv`
    /// path, output paths and version 4 JSON, plus every source path.
    /// [FlakeClosure::to_json] uses the format [crate::BuildGraph::from_json]
    /// reads, but the whole closure is not a valid build graph: that graph
    /// holds only derivations to realize locally, with every other output
    /// bound as an external input. It builds structured-attribute derivations
    /// at their store paths, which pre-relocated builds do not support, and
    /// [crate::BuildGraph::execute_trusted_with_fetcher] realizes fixed-output
    /// derivations of the supported fetchers. Bind any other fixed output from
    /// a binary cache, as [crate::ClosurePlan] does.
    ///
    /// `root_nar` is the root flake directory as an uncompressed NAR, and
    /// `root_nar_hash` an independently trusted SHA-256 SRI of it. The
    /// root's `flake.lock` must equal the fetched lock; only a lock without
    /// inputs may be absent. `dir` only selects an entrypoint, as in Nix:
    /// evaluated code can read any file of each verified archive. Each fetched
    /// archive is indexed here as a [jdix_store::source::LargeSource],
    /// whose limits can reject an archive that [Self::fetch] accepted: in
    /// particular, symlink targets across the whole archive may total at
    /// most 8 MiB, even outside the selected `dir`. An archive that only
    /// inputs below an unavailable one use is not indexed. Evaluation supports GitHub and GitLab
    /// inputs on their default hosts and pinned official stable and unstable
    /// nixexprs archives. A supported pin still needs a verified NAR or a
    /// supported archive decoder. See [verified::flake_closure] for
    /// the evaluation, its limits and errors. The closure is an untrusted
    /// description: it grants no permission to run its builders.
    pub fn closure(
        &self,
        root_nar: &[u8],
        root_nar_hash: &str,
        system: &str,
        package: &str,
    ) -> Result<FlakeClosure, BuildError> {
        self.installable_closure(
            root_nar,
            root_nar_hash,
            system,
            Installable::Package(package),
        )
    }

    /// Evaluate a package, development shell or app offline. Supply the same
    /// independently verified root hash as for [Self::closure]. See
    /// [verified::installable_closure] for selection and verification.
    /// This never runs builders or shell hooks.
    pub fn installable_closure(
        &self,
        root_nar: &[u8],
        root_nar_hash: &str,
        system: &str,
        installable: Installable<'_>,
    ) -> Result<FlakeClosure, BuildError> {
        Ok(self
            .resolve_installable(root_nar, root_nar_hash, system, installable)?
            .closure)
    }

    /// As [Self::installable_closure], also return the untrusted logical
    /// program path for [Installable::App]. This never executes a program.
    pub fn resolve_installable(
        &self,
        root_nar: &[u8],
        root_nar_hash: &str,
        system: &str,
        installable: Installable<'_>,
    ) -> Result<ResolvedInstallable, BuildError> {
        let root = LargeSource::verify(root_nar, root_nar_hash)
            .map_err(|err| BuildError::Invalid(format!("root source: {err}")))?;
        let options = SourceOptions::default();
        self.resolve_installable_at(
            (&root, ""),
            system,
            installable,
            options,
            Accepted::default(),
            |err| err,
        )
    }

    /// `root_dir` is the directory of the flake in `root`.
    pub(crate) fn resolve_installable_at(
        &self,
        (root, root_dir): (&LargeSource<'_>, &str),
        system: &str,
        installable: Installable<'_>,
        options: SourceOptions<'_>,
        accepted: Accepted<'_>,
        explain: impl FnOnce(jdix_nix_eval::Error) -> jdix_nix_eval::Error,
    ) -> Result<ResolvedInstallable, BuildError> {
        self.with_sources(|sources| {
            verified::resolve_installable_with_available(
                &self.lock,
                root,
                root_dir,
                AvailableInputs::new(sources, &self.unavailable)
                    .accept_replaced(accepted.replaced)
                    .accept_separate(accepted.separate)
                    .suggest(accepted.suggestions),
                system,
                installable,
                options,
            )
            .map_err(|err| Self::selection_error(installable, explain(err)))
        })
    }

    pub(crate) fn evaluate_attribute_at(
        &self,
        root: &LargeSource<'_>,
        root_dir: &str,
        system: &str,
        request: verified::AttributeRequest<'_>,
        options: SourceOptions<'_>,
        accepted: Accepted<'_>,
    ) -> Result<verified::EvaluatedAttribute, BuildError> {
        self.with_sources(|sources| {
            verified::evaluate_attribute_with_available(
                &self.lock,
                root,
                root_dir,
                AvailableInputs::new(sources, &self.unavailable)
                    .accept_replaced(accepted.replaced)
                    .accept_separate(accepted.separate)
                    .suggest(accepted.suggestions),
                system,
                request,
                options,
            )
            .map_err(BuildError::Eval)
        })
    }

    pub(crate) fn with_sources<T>(
        &self,
        f: impl FnOnce(&BTreeMap<String, &LargeSource<'_>>) -> Result<T, BuildError>,
    ) -> Result<T, BuildError> {
        let usable = self.usable()?;
        let mut verified = BTreeMap::new();
        for &index in usable.values() {
            if let Entry::Vacant(slot) = verified.entry(index) {
                slot.insert(
                    self.nars[index]
                        .index()
                        .map_err(|err| BuildError::Invalid(format!("source: {err}")))?,
                );
            }
        }
        let sources = usable
            .iter()
            .map(|(label, index)| ((*label).to_owned(), &verified[index]))
            .collect();
        f(&sources)
    }
}

impl FetchedSources {
    pub(crate) fn selection_error(
        installable: Installable<'_>,
        err: jdix_nix_eval::Error,
    ) -> BuildError {
        let kind = match installable {
            Installable::Package(_) => "package",
            Installable::DevShell(_) => "dev shell",
            Installable::App(_) => "app",
            _ => "installable",
        };
        // A caller can say more about these, such as how to repair the lock.
        if matches!(err, jdix_nix_eval::Error::MissingAttribute(_))
            || matches!(err.root(), jdix_nix_eval::Error::UntrackedSource { .. })
            || mismatched_input(&err)
        {
            return BuildError::Eval(err);
        }
        let text = evaluation_text(&err);
        // flake.lock does not fit the flakes, whatever was to be built. The type says so:
        // the text of another error can come from the flake. In an expression, the error
        // is about the lock of a flake that `builtins.getFlake` loads, and names it.
        if matches!(err, jdix_nix_eval::Error::Inputs(_)) {
            return BuildError::Invalid(format!("flake.lock: {text}"));
        }
        BuildError::Invalid(format!("flake {kind}: {text}"))
    }
}

/// Whether the flake's lock has another input than a flake.nix declares. In an
/// expression, the error is about the lock of another flake.
fn mismatched_input(err: &jdix_nix_eval::Error) -> bool {
    use jdix_nix_eval::locked_inputs::Error;
    let jdix_nix_eval::Error::Inputs(err) = err else {
        return false;
    };
    matches!(&**err, Error::AtNode { error, .. } if matches!(**error, Error::InputMismatch(_)))
}
