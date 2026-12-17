use super::{Error, FlakeClosure, closure, json, lock};

fn plan(expression: &str) -> Result<FlakeClosure, Error> {
    let flake = r#"{
      outputs = { self }: let
        generated = derivation {
          name = "generated";
          system = "x86_64-linux";
          builder = "/never-run";
          outputs = [ "out" "dev" ];
        };
      in {
        packages.x86_64-linux.default = EXPR;
      };
    }"#
    .replace("EXPR", expression);
    closure(&flake, &lock(json!({}), json!({})), &[], "default")
}

#[test]
fn identifies_the_requested_derivation_and_output_without_building() {
    let drv_path = plan("generated").unwrap().drv_path;
    for (expr, output) in [
        ("import generated", "out"),
        (r#"import "${generated.dev}/default.nix""#, "dev"),
        ("builtins.readFile generated.dev.outPath", "dev"),
    ] {
        let error = plan(expr).expect_err(expr);
        assert_eq!(
            error.root(),
            &Error::UnrealizedOutput {
                drv_path: drv_path.clone(),
                output: output.into()
            }
        );
        assert!(error.to_string().contains(&format!("{drv_path}^{output}")));
    }
}

#[test]
fn ignores_lazy_imports_and_does_not_infer_dependencies_from_text() {
    plan("let ignored = import generated; in generated").unwrap();
    for expr in [
        "import (builtins.unsafeDiscardStringContext generated.outPath)",
        r#"import "${generated}/../default.nix""#,
        r#"import "${generated}/${generated.dev}""#,
        r#"import ("${generated}" + "other")"#,
    ] {
        let error = plan(expr).expect_err(expr);
        assert!(
            matches!(
                error.root(),
                Error::Unsupported("import requires a relative path value")
            ),
            "{expr}: {error}"
        );
    }
}

use super::{LargeSource, SYSTEM, archive};
use mise_pkg_nix_eval::verified::{EvaluationStep, Installable, plan_installable_at};
use std::collections::BTreeMap;

fn step(expression: &str) -> Result<EvaluationStep, Error> {
    let flake = r#"{
      nixConfig.extra-substituters = [ "https://ignored.invalid" ];
      outputs = { self }: let
        mk = name: derivation {
          inherit name;
          system = "x86_64-linux";
          builder = "/never-run";
        };
        generated = derivation {
          name = "generated";
          system = "x86_64-linux";
          builder = mk "dependency";
          src = ./input;
          outputs = [ "out" "dev" ];
        };
      in {
        packages.x86_64-linux.default = EXPR;
      };
    }"#
    .replace("EXPR", expression);
    let lock = lock(json!({}), json!({}));
    let root = archive(&[
        ("flake.nix", &flake),
        ("flake.lock", &lock),
        ("input", "abc"),
    ]);
    let source = LargeSource::verify(&root.nar, &root.hash).unwrap();
    plan_installable_at(
        &lock,
        &source,
        "",
        &BTreeMap::new(),
        SYSTEM,
        Installable::Package(""),
        Default::default(),
    )
}

#[test]
fn plans_only_the_demanded_producer_and_its_inputs() {
    let EvaluationStep::Resolved(direct) = step("generated.dev").unwrap() else {
        panic!("a direct selection needs no intermediate build")
    };
    let EvaluationStep::NeedsOutput {
        producer,
        reason,
        ignored_nix_config,
    } = step(r#"builtins.seq (mk "unrelated").drvPath (import "${generated.dev}/default.nix")"#)
        .unwrap()
    else {
        panic!("the intermediate output must not become the selected package")
    };
    assert_eq!(
        reason.root(),
        &Error::UnrealizedOutput {
            drv_path: direct.closure.drv_path.clone(),
            output: "dev".into(),
        }
    );
    assert_eq!(ignored_nix_config, ["extra-substituters"]);
    assert_eq!(
        producer.attribute,
        format!("{}^dev", direct.closure.drv_path)
    );
    assert_eq!(producer.output_name.as_deref(), Some("dev"));
    assert_eq!(producer.derivations.len(), 2);
    assert_eq!(producer.generated_sources.len(), 1);
    assert_eq!(
        producer,
        FlakeClosure {
            attribute: producer.attribute.clone(),
            ..direct.closure
        }
    );
}

#[test]
fn planning_respects_laziness_and_does_not_promote_unrelated_errors() {
    assert!(matches!(
        step("let unused = import generated; in mk \"ok\""),
        Ok(EvaluationStep::Resolved(_))
    ));
    let err = step("import (builtins.unsafeDiscardStringContext generated.outPath)").unwrap_err();
    assert!(matches!(err.root(), Error::Unsupported(_)), "{err}");
}
