use mise_pkg_nix_eval::{Error, PackagePlan, Value, evaluate, plan_locked_package_bundle};

#[test]
fn patterns_report_defaults_without_evaluating_them_or_the_body() {
    for expr in [
        r#"args@{ required, optional ? throw "default", ... }: throw "body""#,
        "{ optional ? required, required }@args: args",
        "{ required, optional ? optional }: required",
    ] {
        assert_eq!(
            evaluate(&format!("builtins.functionArgs ({expr})")),
            evaluate("{ required = false; optional = true; }"),
            "{expr}"
        );
    }
    for expr in [
        "(x: throw \"body\")",
        "({ ... }: 1)",
        "map",
        "(map (throw \"callback\"))",
    ] {
        assert_eq!(
            evaluate(&format!("builtins.functionArgs {expr}")),
            Ok(Value::Attrs(Default::default()))
        );
    }
}

#[test]
fn function_args_requires_an_actual_function() {
    for expr in ["null", "{}", "{ __functor = self: x: x; }"] {
        assert!(matches!(
            evaluate(&format!("builtins.functionArgs {expr}")),
            Err(Error::Type(_))
        ));
    }
    assert_eq!(
        evaluate(r#"builtins.functionArgs (throw "function")"#),
        Err(Error::Throw("function".into()))
    );
    assert_eq!(
        evaluate("builtins.functionArgs ({ a ? unknown }: a)"),
        Err(Error::Undefined("unknown".into()))
    );
}

#[test]
fn intersection_keeps_only_the_right_values_lazy_in_both_size_orders() {
    for (left, right) in [
        (
            r#"{ a = throw "left"; }"#,
            r#"{ a = 3; b = throw "extra"; }"#,
        ),
        (r#"{ a = throw "left"; b = throw "extra"; }"#, "{ a = 3; }"),
    ] {
        assert_eq!(
            evaluate(&format!("builtins.intersectAttrs {left} {right}")),
            evaluate("{ a = 3; }")
        );
    }
    let expr = r#"builtins.attrNames (builtins.intersectAttrs { a = 0; } { a = throw "lazy"; })"#;
    assert_eq!(evaluate(expr), evaluate(r#"[ "a" ]"#));
    assert_eq!(
        evaluate(r#"builtins.intersectAttrs (throw "left") (throw "right")"#),
        Err(Error::Throw("left".into()))
    );
    assert_eq!(
        evaluate(r#"builtins.intersectAttrs {} (throw "right")"#),
        Err(Error::Throw("right".into()))
    );
    assert!(matches!(
        evaluate("builtins.intersectAttrs 1 {}"),
        Err(Error::Type(_))
    ));
    assert!(matches!(
        evaluate("builtins.intersectAttrs {} 1"),
        Err(Error::Type(_))
    ));
    assert!(matches!(
        evaluate("builtins.intersectAttrs builtins {}"),
        Err(Error::Unsupported(_))
    ));
}

#[test]
fn defaults_only_fill_absent_arguments() {
    let call = |provided: &str| {
        evaluate(&format!(
            "let f = {{ a, b ? 7 }}: b; in f (builtins.intersectAttrs (builtins.functionArgs f) {provided})"
        ))
    };
    assert_eq!(call("{ a = 1; }"), Ok(Value::Int(7)));
    assert_eq!(call("{ a = 1; b = null; }"), Ok(Value::Null));
    assert_eq!(
        call(r#"{ a = 1; b = throw "supplied"; }"#),
        Err(Error::Throw("supplied".into()))
    );
    assert_eq!(call("{}"), Err(Error::Missing("a".into())));
}

#[test]
fn repeated_argument_inspection_and_intersections_are_bounded() {
    let names = (0..1000)
        .map(|i| format!("p{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    for expr in [
        "builtins.functionArgs f",
        "builtins.intersectAttrs keys keys",
    ] {
        let source = format!(
            "let f = {{ {names} }}: null; keys = builtins.functionArgs f; in map (_: builtins.isAttrs ({expr})) [ {} ]",
            "0 ".repeat(120)
        );
        assert_eq!(evaluate(&source), Err(Error::Limit));
    }
}

#[test]
fn call_package_selects_explicit_inputs_then_applies_overrides() {
    let files = [
        (
            "flake.nix".into(),
            include_str!("fixtures/call-package/flake.nix").into(),
        ),
        (
            "package.nix".into(),
            include_str!("fixtures/call-package/package.nix").into(),
        ),
    ]
    .into();
    let system = "x86_64-linux";
    let plan = |package| {
        plan_locked_package_bundle(
            &files,
            include_str!("fixtures/locked/flake.lock"),
            system,
            package,
        )
    };
    for (package, name) in [("default", "demo-1.0"), ("next", "demo-2.0")] {
        assert_eq!(
            plan(package),
            Ok(PackagePlan {
                name: name.into(),
                system: system.into(),
                builder: "/bin/echo".into(),
                args: vec!["build".into(), name.into()],
            })
        );
    }
    assert_eq!(plan("extra"), Err(Error::Unexpected("typo".into())));
}
