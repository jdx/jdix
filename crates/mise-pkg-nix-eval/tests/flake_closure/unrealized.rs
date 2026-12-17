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
