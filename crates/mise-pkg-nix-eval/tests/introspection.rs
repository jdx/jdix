use mise_pkg_nix_eval::{Error, Value, evaluate};

#[test]
fn type_names_and_predicates_agree_without_coercion() {
    let cases = [
        ("null", "null", "isNull"),
        ("false", "bool", "isBool"),
        ("1", "int", "isInt"),
        (r#""1""#, "string", "isString"),
        ("[ (throw \"item\") ]", "list", "isList"),
        ("{ __functor = throw \"call\"; }", "set", "isAttrs"),
        ("builtins", "set", "isAttrs"),
        ("(x: throw \"body\")", "lambda", "isFunction"),
        ("map", "lambda", "isFunction"),
        ("(map (throw \"callback\"))", "lambda", "isFunction"),
    ];
    let predicates = [
        "isNull",
        "isBool",
        "isInt",
        "isString",
        "isList",
        "isAttrs",
        "isFunction",
        "isPath",
        "isFloat",
    ];
    for (expr, kind, expected) in cases {
        assert_eq!(
            evaluate(&format!("builtins.typeOf {expr}")),
            Ok(Value::String(kind.into())),
            "{expr}"
        );
        for predicate in predicates {
            let source = format!("builtins.{predicate} {expr}");
            assert_eq!(
                evaluate(&source),
                Ok(Value::Bool(predicate == expected)),
                "{source}"
            );
        }
    }
}

#[test]
fn guards_force_the_outer_value_and_propagate_failures() {
    for source in [
        r#"builtins.typeOf (throw "forced")"#,
        r#"builtins.isFloat (throw "forced")"#,
        r#"builtins.isString (throw "forced")"#,
        r#"builtins.isAttrs { ${throw "forced"} = 1; }"#,
    ] {
        assert_eq!(
            evaluate(source),
            Err(Error::Throw("forced".into())),
            "{source}"
        );
    }
    assert_eq!(
        evaluate("let x = x; in builtins.isNull x"),
        Err(Error::Recursion)
    );
    assert_eq!(
        evaluate("let x = [ x ]; in builtins.isList x"),
        Ok(Value::Bool(true))
    );
    assert_eq!(
        evaluate("builtins.isAttrs (rec { x = x; })"),
        Ok(Value::Bool(true))
    );
    assert!(matches!(
        evaluate("builtins.isFloat 1.5"),
        Err(Error::Unsupported(_))
    ));
}

#[test]
fn only_is_null_has_an_unqualified_alias() {
    assert_eq!(evaluate("isNull null"), Ok(Value::Bool(true)));
    let source = "let h = { isNull = _: false; }; in with h; [ (isNull null) (h.isNull null) ]";
    assert_eq!(
        evaluate(source),
        Ok(Value::List(vec![Value::Bool(true), Value::Bool(false)]))
    );
    assert_eq!(
        evaluate("let isNull = _: false; in isNull null"),
        Ok(Value::Bool(false))
    );
    assert_eq!(
        evaluate("with builtins; isString (typeOf false)"),
        Ok(Value::Bool(true))
    );
    for name in ["typeOf", "isString", "isAttrs", "isFunction", "isPath"] {
        assert_eq!(evaluate(name), Err(Error::Undefined(name.into())));
    }
}

#[test]
fn single_source_guards_never_enable_paths() {
    assert!(matches!(
        evaluate("builtins.isPath ./a"),
        Err(Error::Unsupported(_))
    ));
    assert_eq!(evaluate(r#"builtins.isPath "./a""#), Ok(Value::Bool(false)));
}
