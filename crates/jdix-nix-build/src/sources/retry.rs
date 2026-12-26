//! One invocation-wide set of independent import and Git budgets.
use super::GitDemands;
use crate::{
    BuildError, EvaluationStep, FetchTree, FetchedSources, FlakeClosure, ImportedOutput,
    Installable, Request, ShallowGitResolution, ShallowGitSources,
};
use jdix_nix_eval::{
    Error,
    verified::{ImportRequest, OutputRealizer},
};
use jdix_store::source::{LargeSource, SourceSnapshot};
use std::{
    cell::{OnceCell, RefCell},
    collections::BTreeSet,
    io::{self, Read},
};

pub(crate) const MAX_IMPORTED_OUTPUTS: usize = 64;

/// The sources of one evaluation: the Git trees and outputs held so far,
/// and the realizer that supplies further outputs while evaluation waits.
pub(crate) struct Sources<'a> {
    pub(crate) trees: &'a [FetchTree<'a>],
    pub(crate) imports: &'a [ImportedOutput<'a>],
    pub(crate) realizer: Option<&'a dyn OutputRealizer<'a>>,
}

/// Use a realizer together with borrows that live less long than its own
/// lifetime, which cannot shrink by itself.
pub(crate) struct Narrow<'r, 'a>(pub(crate) &'r dyn OutputRealizer<'a>);

impl<'b, 'a: 'b> OutputRealizer<'b> for Narrow<'_, 'a> {
    fn realize(&self, producer: &FlakeClosure) -> Option<ImportedOutput<'b>> {
        self.0.realize(producer)
    }
}

/// Evaluate once, realizing each output at the read that demands it. Only a
/// Git demand starts another evaluation, which holds the earlier outputs.
pub(crate) fn retry<R: Read>(
    installable: Installable<'_>,
    git: GitDemands<'_>,
    send: impl FnMut(&Request<'_>) -> io::Result<R>,
    plan: impl FnMut(Sources<'_>) -> Result<EvaluationStep, Error>,
    realize: impl FnMut(
        &FlakeClosure,
        &ShallowGitSources<'_>,
    ) -> Result<(String, SourceSnapshot), BuildError>,
) -> Result<ShallowGitResolution, BuildError> {
    retry_within(LargeSource::MAX_NAR, installable, git, send, plan, realize)
}

// `max_bytes` bounds the archives of all outputs together.
fn retry_within<R: Read>(
    max_bytes: usize,
    installable: Installable<'_>,
    mut git: GitDemands<'_>,
    mut send: impl FnMut(&Request<'_>) -> io::Result<R>,
    mut plan: impl FnMut(Sources<'_>) -> Result<EvaluationStep, Error>,
    realize: impl FnMut(
        &FlakeClosure,
        &ShallowGitSources<'_>,
    ) -> Result<(String, SourceSnapshot), BuildError>,
) -> Result<ShallowGitResolution, BuildError> {
    // Never moved or dropped while an evaluation borrows them.
    let outputs = [const { OnceCell::new() }; MAX_IMPORTED_OUTPUTS];
    let budget = RefCell::new(Budget {
        seen: BTreeSet::new(),
        remaining: max_bytes,
        realize,
    });
    loop {
        let indexes = [const { OnceCell::new() }; MAX_IMPORTED_OUTPUTS];
        let imports = outputs
            .iter()
            .map_while(OnceCell::get)
            .zip(&indexes)
            .map(|(output, index)| bind(installable, output, index))
            .collect::<Result<Vec<_>, _>>()?;
        let realizer = Realizer {
            installable,
            outputs: &outputs,
            indexes: &indexes,
            git: &git,
            budget: &budget,
            failure: RefCell::new(None),
        };
        let step = git.with_trees(|trees| {
            plan(Sources {
                trees,
                imports: &imports,
                realizer: Some(&realizer),
            })
        })?;
        if let Some(failure) = realizer.failure.take() {
            return Err(failure);
        }
        match step {
            Ok(EvaluationStep::Resolved(found)) => return git.finish(found),
            Ok(EvaluationStep::NeedsOutput { reason, .. }) => {
                return Err(FetchedSources::selection_error(installable, reason));
            }
            Err(err) => git.demand(err, installable, &mut send)?,
        }
    }
}

/// Evaluate once with `evaluate`, whose realizer gets each output from
/// `realize`, under the limits of [retry]. Nothing here fetches Git trees.
pub(crate) fn realizing<T>(
    installable: Installable<'_>,
    mut realize: impl FnMut(&FlakeClosure) -> Result<(String, SourceSnapshot), BuildError>,
    evaluate: impl for<'r> FnOnce(&'r dyn OutputRealizer<'r>) -> Result<T, BuildError>,
) -> Result<T, BuildError> {
    let outputs = [const { OnceCell::new() }; MAX_IMPORTED_OUTPUTS];
    let indexes = [const { OnceCell::new() }; MAX_IMPORTED_OUTPUTS];
    let git = GitDemands::default();
    let budget = RefCell::new(Budget {
        seen: BTreeSet::new(),
        remaining: LargeSource::MAX_NAR,
        realize: |producer: &FlakeClosure, _: &ShallowGitSources<'_>| realize(producer),
    });
    let realizer = Realizer {
        installable,
        outputs: &outputs,
        indexes: &indexes,
        git: &git,
        budget: &budget,
        failure: RefCell::new(None),
    };
    let result = evaluate(&realizer);
    // The evaluator's own error only says that the output was refused.
    match realizer.failure.take() {
        Some(failure) => Err(failure),
        None => result,
    }
}

type Output = (ImportRequest, SourceSnapshot);

struct Budget<F> {
    seen: BTreeSet<(String, Option<String>)>,
    remaining: usize,
    realize: F,
}

struct Realizer<'a, 's, F> {
    installable: Installable<'a>,
    outputs: &'s [OnceCell<Output>],
    indexes: &'a [OnceCell<LargeSource<'s>>],
    git: &'a GitDemands<'a>,
    budget: &'a RefCell<Budget<F>>,
    // The evaluator only learns that the output was refused.
    failure: RefCell<Option<BuildError>>,
}

// Bind a held output to its archive, indexed for one evaluation.
fn bind<'a, 's: 'a>(
    installable: Installable<'_>,
    (request, snapshot): &'s Output,
    index: &'a OnceCell<LargeSource<'s>>,
) -> Result<ImportedOutput<'a>, BuildError> {
    let archive = snapshot.index()?;
    let output = request.bind_trusted(index.get_or_init(|| archive));
    match snapshot.closure() {
        Some(closure) => output
            .with_closure(closure)
            .map_err(|err| FetchedSources::selection_error(installable, err)),
        None => Ok(output),
    }
}

impl<'a, F> OutputRealizer<'a> for Realizer<'a, '_, F>
where
    F: FnMut(&FlakeClosure, &ShallowGitSources<'_>) -> Result<(String, SourceSnapshot), BuildError>,
{
    fn realize(&self, producer: &FlakeClosure) -> Option<ImportedOutput<'a>> {
        self.output(producer)
            .map_err(|err| self.failure.replace(Some(err)))
            .ok()
    }
}

impl<'a, F> Realizer<'a, '_, F>
where
    F: FnMut(&FlakeClosure, &ShallowGitSources<'_>) -> Result<(String, SourceSnapshot), BuildError>,
{
    fn output(&self, producer: &FlakeClosure) -> Result<ImportedOutput<'a>, BuildError> {
        let mut budget = self.budget.borrow_mut();
        let budget = &mut *budget;
        let free = self.outputs.iter().position(|slot| slot.get().is_none());
        let Some(free) = free.filter(|_| budget.remaining > 0) else {
            return Err(BuildError::Unsupported(
                "import from derivation limit exceeded".into(),
            ));
        };
        if !budget
            .seen
            .insert((producer.drv_path.clone(), producer.output_name.clone()))
        {
            return Err(BuildError::Invalid(format!(
                "repeated import from {}",
                producer.drv_path
            )));
        }
        let (path, snapshot) = (budget.realize)(producer, &self.git.sources(producer)?)?;
        // Without references the evaluator rejects a readFile that needs them.
        let request = ImportRequest::new(producer, &path)
            .and_then(|request| match snapshot.references() {
                Some(references) => request.with_references(references),
                None => Ok(request),
            })
            .map_err(|err| FetchedSources::selection_error(self.installable, err))?;
        budget.remaining = budget
            .remaining
            .checked_sub(snapshot.nar().len())
            .ok_or_else(|| {
                BuildError::Unsupported(format!(
                    "generated sources exceed {} MiB",
                    LargeSource::MAX_NAR >> 20
                ))
            })?;
        let output = self.outputs[free].get_or_init(|| (request, snapshot));
        bind(self.installable, output, &self.indexes[free])
    }
}

#[cfg(test)]
mod tests {
    use super::{GitDemands, MAX_IMPORTED_OUTPUTS, retry_within};
    use crate::{BuildError, EvaluationStep, Installable, LocalFlake};
    use jdix_store::source::SourceSnapshot;
    use std::{fs, io};

    const SYSTEM: &str = "x86_64-linux";

    fn flake_with_chained_imports(count: usize) -> LocalFlake {
        flake(&format!(
            r#"let go = n: s: if n == 0 then s else go (n - 1) (import (mk s)); in go {count} "start""#
        ))
    }

    fn flake(expr: &str) -> LocalFlake {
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

    // Ask one realizer for the outputs of `names` in turn, as an evaluation
    // would, and return the number of builds and the final error.
    fn realize_all(max_bytes: usize, names: &[&str]) -> (usize, String) {
        let select = Installable::Package("default");
        let demands = names.iter().map(|name| {
            let root = flake(&format!(r#"import (mk "{name}")"#));
            let inputs = root
                .fetch::<io::Empty>(|_| panic!("unexpected network fetch"))
                .unwrap();
            match root.plan_evaluation(&inputs, SYSTEM, select, &[], &[]) {
                Ok(EvaluationStep::NeedsOutput {
                    producer, reason, ..
                }) => (producer, reason),
                _ => panic!("expected an import"),
            }
        });
        let demands: Vec<_> = demands.collect();
        let mut calls = 0;
        let result = retry_within(
            max_bytes,
            select,
            GitDemands::default(),
            |_| -> io::Result<io::Empty> { panic!("unexpected network fetch") },
            |held| {
                let realizer = held.realizer.unwrap();
                let refused = demands
                    .iter()
                    .find(|(producer, _)| realizer.realize(producer).is_none());
                Err(refused.unwrap_or(&demands[0]).1.clone())
            },
            |producer, _| {
                calls += 1;
                Ok((producer.outputs()["out"].clone(), generated("same")))
            },
        );
        (calls, result.err().unwrap().to_string())
    }

    #[test]
    fn outputs_of_one_evaluation_share_the_size_limit() {
        let size = generated("same").nar().len();
        let (calls, error) = realize_all(2 * size, &["one", "two"]);
        assert_eq!(calls, 2);
        assert!(error.contains("cannot build"), "{error}");
        let (calls, error) = realize_all(2 * size - 1, &["one", "two"]);
        assert_eq!(calls, 2);
        assert!(error.contains("generated sources exceed"), "{error}");
        // Nothing is built once the limit is used up.
        let (calls, error) = realize_all(size, &["one", "two"]);
        assert_eq!(calls, 1);
        assert!(error.contains("limit exceeded"), "{error}");
    }

    #[test]
    fn one_evaluation_cannot_demand_an_output_twice() {
        let (calls, error) = realize_all(usize::MAX, &["one", "two", "one"]);
        assert_eq!(calls, 2);
        assert!(error.contains("repeated import from"), "{error}");
    }
}
