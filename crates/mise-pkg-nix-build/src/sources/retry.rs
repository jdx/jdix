//! One invocation-wide set of independent import and Git budgets.
use super::GitDemands;
use crate::{
    BuildError, EvaluationStep, FetchTree, FetchedSources, FlakeClosure, ImportedOutput,
    Installable, Request, ShallowGitResolution, ShallowGitSources,
};
use mise_pkg_nix_eval::{Error, verified::ImportRequest};
use mise_pkg_store::source::{LargeSource, SourceSnapshot};
use std::{
    collections::BTreeSet,
    io::{self, Read},
};

pub(crate) fn retry<R: Read>(
    installable: Installable<'_>,
    mut git: GitDemands<'_>,
    mut send: impl FnMut(&Request<'_>) -> io::Result<R>,
    mut plan: impl FnMut(&[FetchTree<'_>], &[ImportedOutput<'_>]) -> Result<EvaluationStep, Error>,
    mut realize: impl FnMut(
        &FlakeClosure,
        &ShallowGitSources<'_>,
    ) -> Result<(String, SourceSnapshot), BuildError>,
) -> Result<ShallowGitResolution, BuildError> {
    let mut seen = BTreeSet::new();
    let mut outputs: Vec<(ImportRequest, SourceSnapshot)> = Vec::new();
    let mut remaining = LargeSource::MAX_NAR;
    loop {
        let step = {
            let indexed = outputs
                .iter()
                .map(|(_, output)| output.index())
                .collect::<Result<Vec<_>, _>>()?;
            let imports = outputs
                .iter()
                .zip(&indexed)
                .map(|((request, _), archive)| request.bind_trusted(archive))
                .collect::<Vec<_>>();
            git.with_trees(|trees| plan(trees, &imports))?
        };
        let producer = match step {
            Ok(EvaluationStep::Resolved(found)) => return git.finish(found),
            Ok(EvaluationStep::NeedsOutput { producer, .. }) => producer,
            Err(err) => {
                git.demand(err, installable, &mut send)?;
                continue;
            }
        };
        if outputs.len() >= 8 || remaining == 0 {
            return Err(BuildError::Unsupported(
                "import from derivation limit exceeded".into(),
            ));
        }
        if !seen.insert((producer.drv_path.clone(), producer.output_name.clone())) {
            return Err(BuildError::Invalid(format!(
                "repeated import from {}",
                producer.drv_path
            )));
        }
        let (path, snapshot) = realize(&producer, &git.sources(&producer)?)?;
        let request = ImportRequest::new(&producer, &path)
            .map_err(|err| FetchedSources::selection_error(installable, err))?;
        remaining = remaining
            .checked_sub(snapshot.nar().len())
            .ok_or_else(|| BuildError::Unsupported("generated sources exceed 256 MiB".into()))?;
        outputs.push((request, snapshot));
    }
}
