use mise_pkg_nix_eval::{CompatibilityTarget, Error, Value, evaluate};
use std::collections::BTreeMap;

fn outcome(success: bool, value: Value) -> Value {
    Value::Attrs(BTreeMap::from([
        ("success".into(), Value::Bool(success)),
        ("value".into(), value),
    ]))
}

#[test]
fn successful_evaluation_returns_the_value() {
    for (expr, value) in [
        ("builtins.tryEval 1", Value::Int(1)),
        (r#"builtins.tryEval "a""#, Value::String("a".into())),
        ("builtins.tryEval (1 + 2)", Value::Int(3)),
        ("with builtins; tryEval null", Value::Null),
        ("builtins.tryEval false", Value::Bool(false)),
    ] {
        assert_eq!(evaluate(expr), Ok(outcome(true, value)), "{expr}");
    }
}

#[test]
fn throw_assert_and_lookup_paths_are_caught() {
    for expr in [
        r#"builtins.tryEval (throw "stop")"#,
        "builtins.tryEval (assert false; 1)",
        r#"builtins.tryEval (let f = x: assert x > 1; x; in f 1)"#,
        "builtins.tryEval <nixpkgs-overlays>",
        "builtins.tryEval <nixpkgs/lib>",
        "builtins.tryEval (toString <nixpkgs-overlays>)",
        r#"builtins.tryEval ({ a = throw "stop"; }.a)"#,
        r#"builtins.tryEval (builtins.addErrorContext "ctx" (throw "stop"))"#,
        r#"builtins.tryEval (builtins.seq (throw "stop") 1)"#,
        // The left operand is evaluated first, so abort is never reached.
        r#"builtins.tryEval (throw "stop" + abort "later")"#,
    ] {
        assert_eq!(
            evaluate(expr),
            Ok(outcome(false, Value::Bool(false))),
            "{expr}"
        );
    }
}

#[test]
fn evaluation_is_shallow() {
    for expr in [
        r#"(builtins.tryEval { a = throw "stop"; }).success"#,
        r#"(builtins.tryEval [ (throw "stop") ]).success"#,
        r#"(builtins.tryEval (x: throw "stop")).success"#,
    ] {
        assert_eq!(evaluate(expr), Ok(Value::Bool(true)), "{expr}");
    }
    // The value is the original thunk, so a deep error still surfaces later.
    assert_eq!(
        evaluate(r#"(builtins.tryEval { a = throw "stop"; }).value.a"#),
        Err(Error::Throw("stop".into()))
    );
}

#[test]
fn other_errors_propagate() {
    for (expr, expected) in [
        (
            r#"builtins.tryEval (abort "stop")"#,
            Error::Abort("stop".into()),
        ),
        (
            "builtins.tryEval {}.missing",
            Error::Missing("missing".into()),
        ),
        ("let x = x; in builtins.tryEval x", Error::Recursion),
        // Nix resolves <nix/...> from files built into the evaluator.
        ("builtins.tryEval <nix>", Error::Unsupported("search paths")),
        (
            "builtins.tryEval <nix/other.nix>",
            Error::Unsupported("search paths"),
        ),
        (
            "builtins.tryEval <nix/fetchurl.nix>",
            Error::InvalidSourcePath,
        ),
    ] {
        assert_eq!(evaluate(expr), Err(expected), "{expr}");
    }
    for expr in [
        r#"builtins.tryEval (1 + "a")"#,
        "builtins.tryEval (builtins.head [])",
        "builtins.tryEval (if 1 then 2 else 3)",
    ] {
        assert!(matches!(evaluate(expr), Err(Error::Type(_))), "{expr}");
    }
}

#[test]
fn unsupported_features_are_never_reported_as_failures() {
    for expr in [
        "builtins.tryEval (builtins.notABuiltin 1)",
        "builtins.tryEval builtins.currentSystem",
        "builtins.tryEval (builtins.getEnv \"HOME\")",
        "(builtins.tryEval (builtins.notABuiltin 1)).success",
        "with builtins; tryEval (unknownBuiltin 1)",
        "builtins.tryEval (builtins.seq (builtins.notABuiltin 1) (throw \"stop\"))",
        "builtins.tryEval (<a//b>)",
    ] {
        assert!(
            matches!(
                evaluate(expr),
                Err(Error::Unsupported(_) | Error::UnsupportedBuiltin(_))
            ),
            "{expr}: {:?}",
            evaluate(expr)
        );
    }
    let deep = "let f = n: if n == 0 then 0 else 1 + f (n - 1); in builtins.tryEval (f 1000)";
    assert_eq!(evaluate(deep), Err(Error::Limit));
}

#[test]
fn a_caught_error_leaves_thunks_retryable() {
    // Without restoring the thunk, the second demand would report a cycle.
    assert_eq!(
        evaluate(
            r#"let x = throw "boom"; first = builtins.tryEval x; in if first.success then 1 else x"#
        ),
        Err(Error::Throw("boom".into()))
    );
    let source = r#"
      let
        inner = { v = throw "boom"; }.v;
        outer = inner + 1;
        a = builtins.tryEval outer;
        b = builtins.tryEval outer;
        c = builtins.tryEval (builtins.tryEval outer).value;
      in [ a.success b.success c.success (builtins.tryEval inner).success ]
    "#;
    assert_eq!(
        evaluate(source),
        Ok(Value::List(vec![
            Value::Bool(false),
            Value::Bool(false),
            Value::Bool(true),
            Value::Bool(false),
        ]))
    );
    // A thunk that succeeds inside tryEval stays memoized.
    assert_eq!(
        evaluate("let x = 1 + 1; in [ (builtins.tryEval x).value x ]"),
        Ok(Value::List(vec![Value::Int(2), Value::Int(2)]))
    );
}

#[test]
fn optional_overlay_lookup_falls_back_under_pure_evaluation() {
    let source = r#"
      let
        try = x: def: let res = builtins.tryEval x; in if res.success then res.value else def;
      in try (toString <nixpkgs-overlays>) ""
    "#;
    for result in [
        evaluate(source),
        CompatibilityTarget::Nix2_36.evaluate(source),
    ] {
        assert_eq!(result, Ok(Value::String(String::new())));
    }
}
