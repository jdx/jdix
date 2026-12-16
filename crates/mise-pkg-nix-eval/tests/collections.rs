use mise_pkg_nix_eval::{Error, Value, evaluate};

#[test]
fn filter_checks_predicates_only_when_an_element_exists() {
    assert_eq!(evaluate("builtins.filter 1 [ ]"), Ok(Value::List(vec![])));
    assert_eq!(
        evaluate("builtins.length (builtins.filter (x: true) [ (throw \"unused\") ])"),
        Ok(Value::Int(1))
    );
    assert!(matches!(
        evaluate("builtins.filter (x: 1) [ 2 ]"),
        Err(Error::Type(_))
    ));
}

#[test]
fn concat_strings_sep_checks_separator_and_coerces_elements() {
    assert!(matches!(
        evaluate("builtins.concatStringsSep 1 [ ]"),
        Err(Error::Type(_))
    ));
    assert!(matches!(
        evaluate("builtins.concatStringsSep \",\" [ 1 ]"),
        Err(Error::Type(_))
    ));
    assert_eq!(
        evaluate(
            r#"builtins.concatStringsSep "," [ { outPath = "x"; } { __toString = self: "y"; } ]"#
        ),
        Ok(Value::String("x,y".into()))
    );
}

#[test]
fn attr_names_are_sorted_without_forcing_values() {
    assert_eq!(
        evaluate(r#"builtins.attrNames { z = throw "unused"; a = 1; m = null; }"#),
        Ok(Value::List(
            ["a", "m", "z"].map(|s| Value::String(s.into())).into()
        ))
    );
}

#[test]
fn list_to_attrs_keeps_first_duplicate_and_values_lazy() {
    assert_eq!(
        evaluate(r#"builtins.listToAttrs [ { name = "x"; value = 1; } { name = "x"; } ]"#),
        Ok(Value::Attrs([("x".into(), Value::Int(1))].into()))
    );
    assert_eq!(
        evaluate(
            r#"(builtins.listToAttrs [ { name = "x"; value = throw "unused"; } { name = "y"; value = 2; } ]).y"#
        ),
        Ok(Value::Int(2))
    );
}

#[test]
fn list_to_attrs_reports_missing_fields_and_non_string_keys() {
    for expr in [
        "builtins.listToAttrs [ { value = 1; } ]",
        "builtins.listToAttrs [ { name = \"x\"; } ]",
    ] {
        assert!(matches!(evaluate(expr), Err(Error::Missing(_))), "{expr}");
    }
    assert!(matches!(
        evaluate("builtins.listToAttrs [ { name = 1; value = 2; } ]"),
        Err(Error::Type(_))
    ));
}

#[test]
fn limit_large_separators_and_repeated_table_construction() {
    let expr = format!(
        r#"builtins.concatStringsSep "{}" [{}]"#,
        "s".repeat(100_000),
        "\"\" ".repeat(100)
    );
    assert_eq!(evaluate(&expr), Err(Error::Limit));
    let expr = format!(
        r#"let item = {{ name = "{}"; value = 1; }}; in builtins.listToAttrs [{}]"#,
        "a".repeat(100_000),
        "item ".repeat(100)
    );
    assert_eq!(evaluate(&expr), Err(Error::Limit));
}

#[test]
fn plan_enabled_features_from_a_lazy_package_table() {
    let source = r#"{
        outputs = { self }:
          let
            system = "x86_64-linux";
            enabled = builtins.filter (spec: spec.enabled) [
              { name = "tls"; enabled = true; }
              { name = throw "disabled"; enabled = false; }
              { name = "json"; enabled = true; }
            ];
            flags = builtins.listToAttrs (map (spec: { inherit (spec) name; value = true; }) enabled);
            package = builtins.derivation {
              name = "reader";
              inherit system;
              builder = "/bin/echo";
              args = [ (builtins.concatStringsSep "," (builtins.attrNames flags)) ];
            };
          in { packages.${system}.default = package; };
    }"#;
    let plan = mise_pkg_nix_eval::plan_locked_package(
        source,
        include_str!("fixtures/locked/flake.lock"),
        "x86_64-linux",
        "default",
    )
    .unwrap();
    assert_eq!(plan.args, ["json,tls"]);
}

#[test]
fn list_to_attrs_checks_all_names_before_looking_up_values() {
    for source in [
        r#"builtins.listToAttrs [ { name = "x"; } (throw "later") ]"#,
        r#"builtins.listToAttrs [ { name = "x"; } { name = throw "later"; } ]"#,
    ] {
        assert_eq!(evaluate(source), Err(Error::Throw("later".into())));
    }
    assert_eq!(
        evaluate(r#"builtins.listToAttrs [ { name = "x"; } { name = "x"; value = 1; } ]"#),
        Err(Error::Missing("value".into()))
    );
}
