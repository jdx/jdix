use mise_pkg_nix_eval::{Error, Value, evaluate};

#[test]
fn define_and_select_computed_components_in_dotted_paths() {
    assert_eq!(
        evaluate(
            r#"let key = "linux"; pkgs.${key}."app-${key}" = 42; in pkgs."${key}".${"app-" + key}"#
        ),
        Ok(Value::Int(42))
    );
    assert_eq!(
        evaluate(r#"let k = "a"; in "${{ ${k} = "ok"; }.${k}}!""#),
        Ok(Value::String("ok!".into()))
    );
    assert_eq!(
        evaluate(r#"let k = "x"; in ({ x }: x) { ${k} = 1; }"#),
        Ok(Value::Int(1))
    );
}

#[test]
fn recursive_names_use_the_static_scope_without_extending_it() {
    assert_eq!(
        evaluate(r#"rec { key = "val"; ${key} = key; }.val"#),
        Ok(Value::String("val".into()))
    );
    assert_eq!(
        evaluate(r#"rec { key = "x"; ${key} = 2; y = x; }.y"#),
        Err(Error::Undefined("x".into()))
    );
    // Literal string expressions are static even inside ${...}.
    assert_eq!(
        evaluate(r#"rec { ${"x"} = 2; y = x; }.y"#),
        Ok(Value::Int(2))
    );
    assert_eq!(
        evaluate(r#"let x = 1; k = "x"; in rec { ${k} = 2; y = x; }.y"#),
        Ok(Value::Int(1))
    );
}

#[test]
fn force_names_but_leave_values_lazy_and_omit_null_keys() {
    assert_eq!(
        evaluate(r#"let k = "z"; in { a = 3; ${k} = throw "unused"; }.a"#),
        Ok(Value::Int(3))
    );
    assert_eq!(
        evaluate(r#"{ ${null} = throw "unused"; }"#),
        Ok(Value::Attrs(Default::default()))
    );
    assert_eq!(
        evaluate(r#"{ ${throw "key"} = 1; a = 2; }.a"#),
        Err(Error::Throw("key".into()))
    );
    for expr in ["{ ${1} = 2; }", "{}.${null}", "{}.${false}"] {
        assert!(matches!(evaluate(expr), Err(Error::Type(_))), "{expr}");
    }
}

#[test]
fn reject_conflicting_names_and_statically_unbound_keys() {
    for expr in [
        r#"let k = "a"; in { ${k} = 1; a = 2; }"#,
        r#"let k = "a"; in { ${k}.b = 1; "${k}".c = 2; }"#,
        r#"let a = 1; k = "a"; in { inherit a; ${k} = 2; }"#,
    ] {
        assert_eq!(evaluate(expr), Err(Error::Duplicate("a".into())), "{expr}");
    }
    for expr in ["if true then 0 else {}.${k}", "let x.${k} = 0; in 1"] {
        assert_eq!(evaluate(expr), Err(Error::Undefined("k".into())));
    }
}

#[test]
fn bound_nested_and_repeated_computed_names() {
    assert_eq!(evaluate(&"{}.${".repeat(1000)), Err(Error::Limit));
    assert_eq!(
        evaluate("let f = x: { ${f x} = x; }; in f 0"),
        Err(Error::Limit)
    );
    // Each evaluation copies the same shared string into a fresh set.
    let expr = format!(
        r#"let k = "{}"; f = x: {{ ${{k}} = x; }}.${{k}}; in [{}]"#,
        "a".repeat(100_000),
        "(f 0) ".repeat(100)
    );
    assert_eq!(evaluate(&expr), Err(Error::Limit));
}
