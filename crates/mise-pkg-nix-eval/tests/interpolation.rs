use mise_pkg_nix_eval::{Error, Value, evaluate, evaluate_output};

#[test]
fn interpolation_obeys_lexical_scope_and_nested_delimiters() {
    let source = r#"let n = "α"; in "pre-${let n = "β"; in { part = "${n}}"; }.part}${n}""#;
    assert_eq!(evaluate(source), Ok(Value::String("pre-β}α".into())));
    let source = r#""${/* } */ if true then "}" else throw "no"}:${# }
        "ok"}""#;
    assert_eq!(evaluate(source), Ok(Value::String("}:ok".into())));
    let source = r#""\${literal} $${literal} ${"ok"}\n""#;
    assert_eq!(
        evaluate(source),
        Ok(Value::String("${literal} $${literal} ok\n".into()))
    );
}

#[test]
fn list_inputs_and_interpolation_use_data_without_reparsing_it() {
    let source =
        r#"{ outputs = { flags }: { selected = [ "${builtins.elemAt flags 1}" ] ++ flags; }; }"#;
    let a = Value::String("a".into());
    let b = Value::String("${notCode}".into());
    let inputs = [("flags".into(), Value::List(vec![a.clone(), b.clone()]))].into();
    assert_eq!(
        evaluate_output(source, &inputs, &["selected"]),
        Ok(Value::List(vec![b.clone(), a, b]))
    );
}

#[test]
fn interpolation_reports_syntax_scope_and_type_errors() {
    for source in [r#""${}""#, r#""${1"#, r#""${"x"}"#, r#""${"x" "y" "#] {
        assert!(
            matches!(evaluate(source), Err(Error::Syntax { .. })),
            "{source}"
        );
    }
    assert_eq!(
        evaluate(r#"let unused = "${unknown}"; in 1"#),
        Err(Error::Undefined("unknown".into()))
    );
    assert!(matches!(evaluate(r#""${2}""#), Err(Error::Type(_))));
    assert!(matches!(
        evaluate(r#""${{ outPath = "value"; }}""#),
        Err(Error::Unsupported(_))
    ));
    assert_eq!(evaluate(r#"let x = "${x}"; in x"#), Err(Error::Recursion));
}

#[test]
fn nested_and_expanding_interpolations_are_bounded() {
    assert_eq!(evaluate(&"\"${".repeat(5_000)), Err(Error::Limit));
    let source = format!(
        r#"let dup = x: "${{x}}${{x}}"; in {} "a" {}"#,
        "dup (".repeat(24),
        ")".repeat(24)
    );
    assert_eq!(evaluate(&source), Err(Error::Limit));
}
