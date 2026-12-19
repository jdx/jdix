use mise_pkg_nix_eval::{Error, Value, evaluate, plan_locked_package};

#[test]
fn guards_follow_nix_precedence_and_implication_associates_right() {
    for (source, expected) in [
        ("! false && false", false),
        ("!(false || true) || true", true),
        ("! {} ? present", true),
        ("!!true", true),
        ("true || false && false", true),
        ("false && false == false", false),
        ("true || false -> false", false),
        ("false -> true && false", true),
        ("false -> false -> false", true),
        ("(false -> false) -> false", false),
        ("true -> true -> false", false),
        ("false!=true&&true", true),
    ] {
        assert_eq!(evaluate(source), Ok(Value::Bool(expected)), "{source}");
    }
}

#[test]
fn only_demand_boolean_operands_that_decide_the_result() {
    for (source, expected) in [
        (r#"false && (throw "unused")"#, false),
        (r#"true || (throw "unused")"#, true),
        (r#"false -> (throw "unused")"#, true),
        ("true -> false -> (assert false; true)", true),
        ("true || 1", true),
        ("false && 1", false),
        ("false -> 1", true),
    ] {
        assert_eq!(evaluate(source), Ok(Value::Bool(expected)), "{source}");
    }
    for source in [
        "true && 1",
        "false || 1",
        "true -> 1",
        "!!1",
        "0 || true",
        "null && false",
        "[] -> true",
        "assert 1; 2",
    ] {
        assert!(matches!(evaluate(source), Err(Error::Type(_))), "{source}");
    }
    for source in [
        "false && missing",
        "true || missing",
        "false -> missing",
        "assert false; missing",
    ] {
        assert_eq!(
            evaluate(source),
            Err(Error::Undefined("missing".into())),
            "{source}"
        );
    }
}

#[test]
fn assertions_check_the_condition_before_returning_a_lazy_body() {
    assert_eq!(
        evaluate(r#"assert false; throw "unused""#),
        Err(Error::AssertionFailed)
    );
    assert_eq!(
        evaluate(r#"assert throw "test"; 0"#),
        Err(Error::Throw("test".into()))
    );
    assert_eq!(
        evaluate("let x = assert false; 42; in 1"),
        Ok(Value::Int(1))
    );
    assert_eq!(evaluate("(assert true; x: x) 2"), Ok(Value::Int(2)));
    assert_eq!(
        evaluate("if assert false || true; true then 1 else 0"),
        Ok(Value::Int(1))
    );
    for source in [
        "assert true 0",
        "assert ; 0",
        "true || assert true; false",
        "true &&",
        "!",
        "false ->",
    ] {
        assert!(
            matches!(evaluate(source), Err(Error::Syntax { .. })),
            "{source}"
        );
    }
}

#[test]
fn long_binary_chains_stay_flat_and_nesting_is_bounded() {
    for op in ["&&", "||", "->"] {
        let source = format!("{}true", format!("true {op} ").repeat(10_000));
        assert_eq!(evaluate(&source), Ok(Value::Bool(true)));
    }
    for prefix in ["!", "assert true; "] {
        assert_eq!(
            evaluate(&format!("{}true", prefix.repeat(1_000))),
            Err(Error::Limit)
        );
    }
}

#[test]
fn select_applicable_features_and_reject_conflicting_build_modes() {
    let plan = |name| {
        plan_locked_package(
            include_str!("fixtures/guards/flake.nix"),
            include_str!("fixtures/locked/flake.lock"),
            "x86_64-linux",
            name,
        )
    };
    let default = plan("default").unwrap();
    assert_eq!(default.name, "editor");
    assert_eq!(
        default.args,
        ["--enable-history", "--enable-linux", "--strip"]
    );
    assert_eq!(plan("invalid"), Err(Error::AssertionFailed));
}

#[test]
fn error_context_preserves_lazy_results_and_primary_errors() {
    for expr in [
        r#"__addErrorContext (abort "unused") 42"#,
        r#"let x = x; in (builtins.addErrorContext x { n = 42; ignored = throw "later"; }).n"#,
        r#"let wrap = builtins.addErrorContext (throw "unused"); in (wrap (x: x)) 42"#,
        // Nix 2.36 prints nothing and never forces the message unless
        // trace-verbose is set, as in nixpkgs' module system.
        r#"builtins.traceVerbose (throw "unused") 42"#,
        r#"if builtins.typeOf (builtins.traceVerbose 1) == "lambda" then 42 else 0"#,
    ] {
        assert_eq!(evaluate(expr), Ok(Value::Int(42)), "{expr}");
    }
    for (expr, expected) in [
        (
            r#"builtins.addErrorContext (abort "context") (throw "body")"#,
            Error::Throw("body".into()),
        ),
        (
            r#"builtins.addErrorContext 1 (abort "body")"#,
            Error::Abort("body".into()),
        ),
        (
            r#"builtins.addErrorContext "outer" (builtins.addErrorContext "inner" (1 / 0))"#,
            Error::DivisionByZero,
        ),
        (
            r#"(builtins.addErrorContext "outer" { x = throw "field"; }).x"#,
            Error::Throw("field".into()),
        ),
        (
            r#"builtins.addErrorContext "outer" (builtins.genList (x: x) 1000000)"#,
            Error::Limit,
        ),
    ] {
        assert_eq!(evaluate(expr), Err(expected), "{expr}");
    }
}
