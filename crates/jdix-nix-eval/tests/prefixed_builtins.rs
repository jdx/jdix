//! Checked against Nix 2.36.0, which defines most builtins as globals under a
//! `__` prefix and the rest without one.

use jdix_nix_eval::{Error, Value, evaluate};

fn string(text: &str) -> Result<Value, Error> {
    Ok(Value::String(text.into()))
}

#[test]
fn prefixed_globals_are_the_builtins_of_the_same_name() {
    for (expr, expected) in [
        ("__head (__attrValues { a = 1; b = 2; })", Ok(Value::Int(1))),
        (
            r#"__concatStringsSep "," (__attrNames { b = 1; a = 2; })"#,
            string("a,b"),
        ),
        (
            r#"__replaceStrings [ "." ] [ "_" ] (__toJSON (__fromJSON "1.5"))"#,
            string("1_5"),
        ),
        ("__foldl' (a: b: a + b) 0 [ 1 2 3 ]", Ok(Value::Int(6))),
        (
            "__length (__filter __isInt [ 1 true 2 ])",
            Ok(Value::Int(2)),
        ),
        ("(__tryEval (throw \"x\")).success", Ok(Value::Bool(false))),
        // A `with` cannot replace a global. A binding can.
        (
            "with { __length = _: 7; }; __length [ 1 ]",
            Ok(Value::Int(1)),
        ),
        ("let __length = _: 7; in __length [ 1 ]", Ok(Value::Int(7))),
    ] {
        assert_eq!(evaluate(expr), expected, "{expr}");
    }
}

#[test]
fn each_builtin_has_only_one_global_spelling() {
    for name in [
        "attrValues",
        "__map",
        "__toString",
        "__throw",
        "__fetchGit",
        "__attrValuesX",
        // Pure evaluation has neither.
        "__currentSystem",
        "__currentTime",
    ] {
        assert_eq!(evaluate(name), Err(Error::Undefined(name.into())));
    }
}

#[test]
fn an_unsupported_global_fails_only_when_used() {
    for name in ["__getFlake", "__storePath", "scopedImport", "break"] {
        assert_eq!(
            evaluate(&format!("if true then 1 else {name} 2")),
            Ok(Value::Int(1)),
            "{name}"
        );
        let used = evaluate(&format!("{name} 2"));
        assert_eq!(
            used,
            Err(Error::UnsupportedBuiltin(
                name.trim_start_matches('_').into()
            )),
            "{name}"
        );
    }
}
