use super::{Installable, LocalFlake, fs, no_network};
use mise_pkg_nix_build::BuildError;
use mise_pkg_store::source::SourceSnapshot;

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

#[test]
fn stops_before_requesting_a_ninth_output() {
    let expr = (0..9).fold(r#""start""#.to_string(), |s, _| {
        format!("import (mk ({s}))")
    });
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
    assert_eq!(calls, 8);
}

#[test]
fn closure_profile_is_local_and_survives_generated_input_retries() {
    use mise_pkg_nix_build::{ClosureProfile, EvaluationStep};

    // Each pass must cross the default depth limit before seeing the import.
    let deep = "let go = n: if n == 0 then true else go (n - 1); in assert go 560;";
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
