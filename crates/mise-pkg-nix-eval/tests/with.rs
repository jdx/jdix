use mise_pkg_nix_eval::{Error, Value, evaluate};

#[test]
fn unused_with_scopes_are_never_evaluated() {
    assert_eq!(evaluate("with (throw \"unused\"); 1"), Ok(Value::Int(1)));
    assert_eq!(evaluate("with 1; 2"), Ok(Value::Int(2)));
    assert_eq!(
        evaluate("with {}; if false then absent else 3"),
        Ok(Value::Int(3))
    );
}

#[test]
fn lexical_bindings_and_global_literals_precede_with_bindings() {
    assert_eq!(
        evaluate("let x = 8; in with { x = 9; }; x"),
        Ok(Value::Int(8))
    );
    assert_eq!(
        evaluate("with { true = false; null = 1; }; [ true null ]"),
        Ok(Value::List(vec![Value::Bool(true), Value::Null]))
    );
}

#[test]
fn with_names_fall_through_lazily_to_outer_scopes() {
    assert_eq!(
        evaluate("with { x = 1; unused = throw \"unused\"; }; with { y = 2; }; [ x y ]"),
        Ok(Value::List(vec![Value::Int(1), Value::Int(2)]))
    );
    assert_eq!(
        evaluate("with { x = 1; }; with { x = 2; }; x"),
        Ok(Value::Int(2))
    );
    assert_eq!(evaluate("with { x = 7; }; (n: x + n) 1"), Ok(Value::Int(8)));
}

#[test]
fn with_reports_errors_only_when_the_scope_or_name_is_forced() {
    assert_eq!(
        evaluate("with missing; 1"),
        Err(Error::Undefined("missing".into()))
    );
    assert!(matches!(evaluate("with 1; absent"), Err(Error::Type(_))));
    assert_eq!(
        evaluate("with {}; absent"),
        Err(Error::Undefined("absent".into()))
    );
}

#[test]
fn builtins_can_be_used_as_a_with_scope() {
    assert_eq!(
        evaluate("with builtins; length [ 1 2 3 ]"),
        Ok(Value::Int(3))
    );
}

#[test]
fn nested_sources_and_closures_capture_the_definition_site() {
    assert_eq!(
        evaluate("with { x = 1; }; with { x = x + 1; }; { inherit x; }.x"),
        Ok(Value::Int(2))
    );
    assert_eq!(
        evaluate("let f = with { x = 1; }; y: x + y; in with { x = 9; }; f 1"),
        Ok(Value::Int(2))
    );
    assert_eq!(
        evaluate(r#"let x = 2; in with (throw "unused"); x"#),
        Ok(Value::Int(2))
    );
    assert_eq!(
        evaluate("with { x = 1; }; let x = x; in x"),
        Err(Error::Recursion)
    );
}

#[test]
fn plan_package_flags_from_scoped_settings() {
    let source = r#"{
        outputs = { self }:
          let
            settings = { mode = "release"; target = "x86_64-linux"; };
            flags = with settings; if mode == "release" then [ "--strip" ] else [ "-g" ];
          in {
            packages.${settings.target}.default = builtins.derivation {
              name = "scoped";
              system = settings.target;
              builder = "/bin/echo";
              args = flags;
            };
          };
    }"#;
    let plan = mise_pkg_nix_eval::plan_locked_package(
        source,
        include_str!("fixtures/locked/flake.lock"),
        "x86_64-linux",
        "default",
    )
    .unwrap();
    assert_eq!(plan.args, ["--strip"]);
}

#[test]
fn dynamic_lookup_in_defaults_and_inheritance_respects_static_names() {
    assert_eq!(
        evaluate("with { y = 42; }; ({ x ? y, ... }: x) { y = 0; }"),
        Ok(Value::Int(42))
    );
    assert_eq!(
        evaluate("with { n = 2; }; rec { inherit n; result = n; }.result"),
        Ok(Value::Int(2))
    );
    assert_eq!(
        evaluate(r#"with { x = 1; }; with { x = throw "bad"; }; x"#),
        Err(Error::Throw("bad".into()))
    );
    assert!(matches!(
        evaluate(r#"with builtins; readFile "data""#),
        Err(Error::Unsupported(_) | Error::UnsupportedBuiltin(_))
    ));
}
