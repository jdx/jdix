//! One invocation-wide set of independent import and Git budgets.
use super::GitDemands;
use crate::{
    BuildError, EvaluationStep, FetchTree, FetchedSources, FlakeClosure, ImportedOutput,
    Installable, Request, ShallowGitResolution, ShallowGitSources,
};
use jdix_nix_eval::{Error, verified::ImportRequest};
use jdix_store::source::{LargeSource, SourceSnapshot};
use std::{
    collections::BTreeSet,
    io::{self, Read},
};

pub(crate) const MAX_IMPORTED_OUTPUTS: usize = 64;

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
                .map(|((request, snapshot), archive)| {
                    let output = request.bind_trusted(archive);
                    match snapshot.closure() {
                        Some(closure) => output.with_closure(closure),
                        None => Ok(output),
                    }
                })
                .collect::<Result<Vec<_>, _>>()
                .map_err(|err| FetchedSources::selection_error(installable, err))?;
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
        if outputs.len() >= MAX_IMPORTED_OUTPUTS || remaining == 0 {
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
        // Without references the evaluator rejects a readFile that needs them.
        let request = ImportRequest::new(&producer, &path)
            .and_then(|request| match snapshot.references() {
                Some(references) => request.with_references(references),
                None => Ok(request),
            })
            .map_err(|err| FetchedSources::selection_error(installable, err))?;
        remaining = remaining.checked_sub(snapshot.nar().len()).ok_or_else(|| {
            BuildError::Unsupported(format!(
                "generated sources exceed {} MiB",
                LargeSource::MAX_NAR >> 20
            ))
        })?;
        outputs.push((request, snapshot));
    }
}

#[cfg(test)]
mod tests {
    use super::MAX_IMPORTED_OUTPUTS;
    use crate::{BuildError, Installable, LocalFlake};
    use jdix_store::source::SourceSnapshot;
    use std::{fs, io};

    const SYSTEM: &str = "x86_64-linux";

    fn flake_with_chained_imports(count: usize) -> LocalFlake {
        let expr = format!(
            r#"let go = n: s: if n == 0 then s else go (n - 1) (import (mk s)); in go {count} "start""#
        );
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("flake.nix"),
            format!(
                r#"{{
            outputs = {{ self }}: let
                mk = name: derivation {{ inherit name; system = "{SYSTEM}"; builder = "/never"; }};
            in {{
                packages.{SYSTEM}.default = mk ({expr});
                packages.{SYSTEM}.expected = mk "done";
            }};
        }}"#
            ),
        )
        .unwrap();
        LocalFlake::snapshot(dir.path(), |_| true).unwrap()
    }

    fn generated(value: &str) -> SourceSnapshot {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("default.nix"), format!(r#""{value}""#)).unwrap();
        SourceSnapshot::capture(dir.path(), |_| true, &Default::default()).unwrap()
    }

    #[test]
    fn retry_allows_more_than_eight_distinct_ifd_outputs() {
        let count = 12;
        assert!(count > 8 && count <= MAX_IMPORTED_OUTPUTS);
        let root = flake_with_chained_imports(count);
        let inputs = root
            .fetch::<io::Empty>(|_| panic!("unexpected network fetch"))
            .unwrap();
        let mut calls = 0;
        let resolved = root
            .resolve_with_imports_trusted(
                &inputs,
                SYSTEM,
                Installable::Package("default"),
                &[],
                |producer| {
                    calls += 1;
                    let value = if calls == count {
                        "done".to_string()
                    } else {
                        format!("step-{calls}")
                    };
                    Ok((producer.outputs()["out"].clone(), generated(&value)))
                },
            )
            .unwrap();
        let expected = root.closure(&inputs, SYSTEM, "expected").unwrap();
        assert_eq!(calls, count);
        assert_eq!(resolved.closure.drv_path, expected.drv_path);
    }

    #[test]
    fn retry_fails_closed_when_exceeding_ifd_output_limit() {
        let root = flake_with_chained_imports(MAX_IMPORTED_OUTPUTS + 1);
        let inputs = root
            .fetch::<io::Empty>(|_| panic!("unexpected network fetch"))
            .unwrap();
        let mut calls = 0;
        let err = root
            .resolve_with_imports_trusted(
                &inputs,
                SYSTEM,
                Installable::Package("default"),
                &[],
                |producer| {
                    calls += 1;
                    Ok((
                        producer.outputs()["out"].clone(),
                        generated(&format!("step-{calls}")),
                    ))
                },
            )
            .unwrap_err();
        assert!(
            matches!(err, BuildError::Unsupported(ref msg) if msg == "import from derivation limit exceeded"),
            "unexpected error: {err}"
        );
        assert_eq!(calls, MAX_IMPORTED_OUTPUTS);
    }
}
