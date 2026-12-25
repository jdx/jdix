use super::{Installable, LocalFlake, fs, no_network};
use jdix_nix_build::BuildError;
use jdix_store::source::SourceSnapshot;

const SYSTEM: &str = "x86_64-linux";

fn snapshot(name: &str) -> LocalFlake {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("flake.nix"),
        format!(
            r#"{{
        outputs = {{self}}: let
            mk = name: derivation {{ inherit name; system = "{SYSTEM}"; builder = "/never"; }};
        in {{
            packages.{SYSTEM}.default = mk ({name});
            packages.{SYSTEM}.expected = mk "answer";
        }};
    }}"#
        ),
    )
    .unwrap();
    LocalFlake::snapshot(dir.path(), |_| true).unwrap()
}

fn generated(name: &str) -> SourceSnapshot {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("default.nix"), format!(r#""{name}""#)).unwrap();
    SourceSnapshot::capture(dir.path(), |_| true, &Default::default()).unwrap()
}

#[test]
fn resolve_two_imports_without_rereading_the_checkout_or_reusing_permissions() {
    let root = snapshot(r#"import (mk (import (mk "first")))"#);
    let inputs = root.fetch(no_network).unwrap();
    let request = Installable::Package("");
    let mut calls = 0;
    let resolved = root
        .resolve_with_imports_trusted(&inputs, SYSTEM, request, &[], |producer| {
            calls += 1;
            let (expected, value) = match calls {
                1 => ("first", "second"),
                2 => ("second", "answer"),
                _ => panic!("unexpected producer"),
            };
            assert!(producer.drv_path.ends_with(&format!("-{expected}.drv")));
            Ok((producer.outputs()["out"].clone(), generated(value)))
        })
        .unwrap();
    let expected = root.closure(&inputs, SYSTEM, "expected").unwrap();
    assert_eq!(calls, 2);
    assert_eq!(resolved.closure.to_json(), expected.to_json());
    assert!(root.resolve_installable(&inputs, SYSTEM, request).is_err());
    root.resolve_with_imports_trusted(
        &inputs,
        SYSTEM,
        Installable::Package("expected"),
        &[],
        |_| panic!("unrequested import"),
    )
    .unwrap();
}

#[test]
fn refusal_or_incorrect_output_stops_evaluation() {
    let root = snapshot(r#"import (mk "first")"#);
    let inputs = root.fetch(no_network).unwrap();
    let request = Installable::Package("");
    let error = root
        .resolve_with_imports_trusted(&inputs, SYSTEM, request, &[], |_| {
            Err(BuildError::Unsupported("refused".into()))
        })
        .unwrap_err();
    assert!(matches!(error, BuildError::Unsupported(reason) if reason == "refused"));
    let error = root
        .resolve_with_imports_trusted(&inputs, SYSTEM, request, &[], |_| {
            Ok(("/nix/store/wrong".into(), generated("answer")))
        })
        .unwrap_err();
    assert!(error.to_string().contains("incorrect import"), "{error}");
}

// Realize each output in turn as a directory with this default.nix.
fn resolve_with_files(
    expression: &str,
    files: &[Option<&str>],
) -> (Vec<String>, Result<String, BuildError>) {
    let root = snapshot(expression);
    let inputs = root.fetch(no_network).unwrap();
    let mut demanded = vec![];
    let result = root.resolve_with_imports_trusted(
        &inputs,
        SYSTEM,
        Installable::Package(""),
        &[],
        |producer| {
            let (_, name) = producer.drv_path.split_once('-').unwrap();
            demanded.push(name.trim_end_matches(".drv").to_owned());
            let Some(text) = files[demanded.len() - 1] else {
                return Err(BuildError::Unsupported("the build failed".into()));
            };
            let dir = tempfile::tempdir().unwrap();
            fs::write(dir.path().join("default.nix"), text).unwrap();
            let output =
                SourceSnapshot::capture(dir.path(), |_| true, &Default::default()).unwrap();
            Ok((producer.outputs()["out"].clone(), output))
        },
    );
    let drv = result.map(|found| found.closure.drv_path);
    if let Ok(drv) = &drv {
        let expected = root.closure(&inputs, SYSTEM, "expected").unwrap();
        assert_eq!(drv, &expected.drv_path);
    }
    (demanded, drv)
}

#[test]
fn one_evaluation_continues_after_each_import() {
    use jdix_nix_build::{FetchedArchive, LockedFetch, LockedFetcher};
    use std::sync::atomic::{AtomicUsize, Ordering};

    // Each evaluation asks the fetcher for a source it reads once.
    const HASH: &str = "sha256-QMeo4s//veIq3I4siKqBWPU617n+nsMXGUwDX6LNG28=";
    struct File(Vec<u8>, AtomicUsize);
    impl LockedFetcher for File {
        fn fetch(&self, _: &LockedFetch) -> Result<FetchedArchive<'_>, String> {
            self.1.fetch_add(1, Ordering::Relaxed);
            Ok(FetchedArchive {
                nar: &self.0,
                nar_hash: HASH,
                last_modified: 0,
            })
        }
    }
    let file = jdix_store::source::TarballLimits::default()
        .pin_file(br#"{"metadata":{"version":"4.2.0"}}"#, HASH)
        .unwrap();
    let fetcher = File(file.resident_nar().unwrap().to_vec(), AtomicUsize::new(0));
    let root = snapshot(&format!(
        r#"let
          file = builtins.fetchTree {{ type = "file"; url = "https://example.com/a"; narHash = "{HASH}"; }};
          read = builtins.readFile file;
        in builtins.seq read (import (mk (import (mk (import (mk "first"))))))"#
    ));
    let inputs = root.fetch(no_network).unwrap();
    let mut values = ["second", "third", "answer"].into_iter();
    root.resolve_with_imports_trusted_with_fetches(
        &inputs,
        SYSTEM,
        Installable::Package(""),
        (&[], &fetcher),
        |producer| {
            let output = generated(values.next().unwrap());
            Ok((producer.outputs()["out"].clone(), output))
        },
    )
    .unwrap();
    assert_eq!(values.next(), None);
    assert_eq!(fetcher.1.into_inner(), 1);
}

#[test]
fn a_failed_build_after_other_imports_stops_evaluation() {
    let (demanded, result) = resolve_with_files(
        r#"import (mk "one") + import (mk "two") + import (mk "three")"#,
        &[Some(r#""a""#), None],
    );
    assert_eq!(demanded, ["one", "two"]);
    let error = result.unwrap_err();
    assert!(
        matches!(&error, BuildError::Unsupported(reason) if reason == "the build failed"),
        "{error}"
    );
}

#[test]
fn an_imported_file_can_import_another_output() {
    // `inner` is read while `outer` is still being evaluated.
    let (demanded, result) = resolve_with_files(
        r#"(import (mk "outer")) mk + import (mk "last")"#,
        &[
            Some(r#"mk: "an" + import (mk "inner")"#),
            Some(r#""sw""#),
            Some(r#""er""#),
        ],
    );
    result.unwrap();
    assert_eq!(demanded, ["outer", "inner", "last"]);
}

#[test]
fn try_eval_catches_a_throw_in_an_output_but_not_a_failed_build() {
    let expression = r#"let
        tried = builtins.tryEval (import (mk "tried"));
      in if tried.success then "unexpected" else "answer""#;
    let (demanded, result) = resolve_with_files(expression, &[Some(r#"throw "caught""#)]);
    result.unwrap();
    assert_eq!(demanded, ["tried"]);

    for read in [
        "import",
        "builtins.readFile",
        "builtins.readDir",
        "builtins.pathExists",
    ] {
        let expression = expression.replace("import", read);
        let (demanded, result) = resolve_with_files(&expression, &[None]);
        assert_eq!(demanded, ["tried"], "{read}");
        let error = result.unwrap_err().to_string();
        assert!(error.contains("the build failed"), "{read}: {error}");
    }
}

#[test]
fn resolves_more_than_eight_distinct_outputs() {
    let count = 12;
    let expr = format!(
        r#"let go = n: s: if n == 0 then s else go (n - 1) (import (mk s)); in go {count} "start""#
    );
    let root = snapshot(&expr);
    let inputs = root.fetch(no_network).unwrap();
    let mut calls = 0;
    let resolved = root
        .resolve_with_imports_trusted(&inputs, SYSTEM, Installable::Package(""), &[], |producer| {
            calls += 1;
            let value = if calls == count {
                "answer".to_string()
            } else {
                format!("step-{calls}")
            };
            Ok((producer.outputs()["out"].clone(), generated(&value)))
        })
        .unwrap();
    let expected = root.closure(&inputs, SYSTEM, "expected").unwrap();
    assert_eq!(calls, count);
    assert_eq!(resolved.closure.to_json(), expected.to_json());
}

#[test]
fn stops_before_exceeding_the_import_output_limit() {
    let limit = 64;
    let expr = format!(
        r#"let go = n: s: if n == 0 then s else go (n - 1) (import (mk s)); in go {} "start""#,
        limit + 1
    );
    let root = snapshot(&expr);
    let mut calls = 0;
    let error = root
        .resolve_with_imports_trusted(
            &root.fetch(no_network).unwrap(),
            SYSTEM,
            Installable::Package(""),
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
    assert!(error.to_string().contains("limit exceeded"), "{error}");
    assert_eq!(calls, limit);
}

#[test]
fn closure_profile_is_local_and_survives_generated_input_retries() {
    use jdix_nix_build::{ClosureProfile, EvaluationStep};

    // Each pass must cross the default depth limit before seeing the import.
    let deep = "let go = n: if n == 0 then true else go (n - 1); in assert go 1100;";
    let root = snapshot(&format!(r#"{deep} import (mk "first")"#));
    let inputs = root.fetch(no_network).unwrap();
    let select = Installable::Package("default");
    let check_limit = |error: BuildError| {
        assert!(error.to_string().contains("evaluator limits"), "{error}");
    };
    check_limit(
        root.plan_evaluation(&inputs, SYSTEM, select, &[], &[])
            .unwrap_err(),
    );

    let root = root.with_closure_profile(ClosureProfile::Nixpkgs);
    let EvaluationStep::NeedsOutput { producer, .. } = root
        .plan_evaluation(&inputs, SYSTEM, select, &[], &[])
        .unwrap()
    else {
        panic!("expected an import");
    };
    let resolved = root
        .resolve_with_imports_trusted(&inputs, SYSTEM, select, &[], |next| {
            assert_eq!(next.drv_path, producer.drv_path);
            Ok((next.outputs()["out"].clone(), generated("answer")))
        })
        .unwrap();
    assert_eq!(
        resolved.closure.drv_path,
        root.closure(&inputs, SYSTEM, "expected").unwrap().drv_path
    );
    // The larger budget alone cannot read generated outputs.
    assert!(root.resolve_installable(&inputs, SYSTEM, select).is_err());
    let plain = snapshot(&format!(r#"{deep} "answer""#));
    check_limit(plain.closure(&inputs, SYSTEM, "default").unwrap_err());
    let plain = plain.with_closure_profile(ClosureProfile::Nixpkgs);
    assert_eq!(
        plain.closure(&inputs, SYSTEM, "default").unwrap().drv_path,
        resolved.closure.drv_path
    );
    check_limit(
        plain
            .with_closure_profile(ClosureProfile::Standard)
            .closure(&inputs, SYSTEM, "default")
            .unwrap_err(),
    );
}
