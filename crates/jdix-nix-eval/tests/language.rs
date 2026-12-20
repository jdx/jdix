use std::collections::BTreeMap;

use jdix_nix_eval::{Error, Value, evaluate};

fn attrs(entries: impl IntoIterator<Item = (&'static str, Value)>) -> Value {
    Value::Attrs(
        entries
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect::<BTreeMap<_, _>>(),
    )
}

#[test]
fn recursive_let_bindings_are_lazy_and_can_refer_forward() {
    assert_eq!(
        evaluate("let answer = twice 21; twice = n: n + n; unused = throw \"no\"; in answer"),
        Ok(Value::Int(42))
    );
}

#[test]
fn functions_capture_lexical_scope_and_do_not_evaluate_unused_arguments() {
    assert_eq!(
        evaluate("let x = 7; f = y: x + y; in f (throw \"unused\")"),
        Err(Error::Throw("unused".into()))
    );
    assert_eq!(
        evaluate("let x = 7; f = y: x; in f (throw \"unused\")"),
        Ok(Value::Int(7))
    );
}

#[test]
fn recursive_attribute_sets_resolve_nested_and_dotted_attributes() {
    assert_eq!(
        evaluate("rec { base = 20; nested.answer = base + 22; copy = nested.answer; }.copy"),
        Ok(Value::Int(42))
    );
    assert_eq!(
        evaluate("{ a.b = 1; a.c = 2; }.a"),
        Ok(attrs([("b", Value::Int(1)), ("c", Value::Int(2))]))
    );
}

#[test]
fn set_pattern_functions_bind_named_fields() {
    assert_eq!(
        evaluate("({ x, ... }: x + 1) { x = 41; extra = true; }"),
        Ok(Value::Int(42))
    );
}

#[test]
fn quoted_strings_comments_and_basic_values_evaluate() {
    assert_eq!(
        evaluate("# a comment\n{ greeting = \"hello\"; enabled = true; empty = null; }"),
        Ok(attrs([
            ("greeting", Value::String("hello".into())),
            ("enabled", Value::Bool(true)),
            ("empty", Value::Null),
        ]))
    );
}

#[test]
fn demanded_errors_keep_their_names_and_messages() {
    assert!(matches!(
        evaluate("missing"),
        Err(Error::Undefined(name)) if name == "missing"
    ));
    assert!(matches!(
        evaluate("{}.missing"),
        Err(Error::Missing(name)) if name == "missing"
    ));
    assert!(matches!(
        evaluate("throw \"broken\""),
        Err(Error::Throw(message)) if message == "broken"
    ));
}

#[test]
fn lexical_scope_survives_shadowing_and_partial_application() {
    let source = "let n = 8; make = x: y: n + x + y; f = make 3; in let n = 4; in f n";
    assert_eq!(evaluate(source), Ok(Value::Int(15)));
    let source = "let n = 1; in { n = 2; outer = n; }.outer";
    assert_eq!(evaluate(source), Ok(Value::Int(1)));
    let source = "let n = 1; in rec { n = 2; inner = n; }.inner";
    assert_eq!(evaluate(source), Ok(Value::Int(2)));
}

#[test]
fn cycles_and_unselected_branches() {
    assert_eq!(
        evaluate("let r = r; in if false then r else 5"),
        Ok(Value::Int(5))
    );
    assert_eq!(evaluate("let x = y; y = x; in x"), Err(Error::Recursion));
    assert_eq!(evaluate("rec { x = x; }.x"), Err(Error::Recursion));
    assert_eq!(
        evaluate("let x = { next = x; n = 4; }; in x.next.next.n"),
        Ok(Value::Int(4))
    );
    assert_eq!(
        evaluate("if true then 1 else typo"),
        Err(Error::Undefined("typo".into()))
    );
}

#[test]
fn set_patterns_check_shape_without_forcing_field_values() {
    assert_eq!(
        evaluate(r#"({ x }: true) { x = throw "unused"; }"#),
        Ok(Value::Bool(true))
    );
    assert_eq!(evaluate("({ x }: 1) {}"), Err(Error::Missing("x".into())));
    assert_eq!(
        evaluate("({}: 1) { x = 0; }"),
        Err(Error::Unexpected("x".into()))
    );
    assert!(matches!(
        evaluate("({ ... }: 1) false"),
        Err(Error::Type(_))
    ));
}

#[test]
fn syntax_and_errors_are_distinct() {
    for source in ["", "let", "{ a = 1 }", "(2", "1 )", "/*", r#""unclosed"#] {
        assert!(
            matches!(evaluate(source), Err(Error::Syntax { .. })),
            "{source}"
        );
    }
    for source in ["{ x = 0; x = 1; }", "{ a.x = 1; a.x = 2; }", "{ x, x }: x"] {
        assert_eq!(evaluate(source), Err(Error::Duplicate("x".into())));
    }
    for source in ["true false", "1 + false", "if 0 then 1 else 2", "x: x"] {
        assert!(matches!(evaluate(source), Err(Error::Type(_))), "{source}");
    }
    assert_eq!(evaluate("9223372036854775807 + 1"), Err(Error::Overflow));
}

#[test]
fn unsupported_features_do_not_consult_the_host() {
    for source in [
        r#"builtins.getEnv "USER""#,
        "import ./default.nix",
        r#"let key = "x"; ${key} = 1; in key"#,
        "builtins.readFile \"/tmp/example\"",
    ] {
        assert!(
            matches!(
                evaluate(source),
                Err(Error::Unsupported(_) | Error::UnsupportedBuiltin(_))
            ),
            "{source}"
        );
    }
}

#[test]
fn limits_cover_parsing_recursion_and_expanding_shared_data() {
    assert_eq!(evaluate(&"(".repeat(1000)), Err(Error::Limit));
    assert_eq!(
        evaluate("let loop = n: loop n; in loop 1"),
        Err(Error::Limit)
    );
    let source = format!(
        "let dup = x: x + x; in {} \"a\" {}",
        "dup (".repeat(25),
        ")".repeat(25)
    );
    assert_eq!(evaluate(&source), Err(Error::Limit));
}

#[test]
fn shared_bindings_are_evaluated_once() {
    use std::fmt::Write;
    // Without memoization, forcing the last binding exhausts the work budget.
    let mut expr = String::from("let n0 = 1;");
    for i in 0..25 {
        write!(expr, " n{} = n{i} + n{i};", i + 1).unwrap();
    }
    expr.push_str(" in n25");
    assert_eq!(evaluate(&expr), Ok(Value::Int(1 << 25)));
}

#[test]
fn fully_forcing_a_cycle_is_distinct_from_sharing() {
    assert_eq!(
        evaluate("let r = { next = r; }; in r"),
        Err(Error::Recursion)
    );
    let shared = attrs([("n", Value::Int(1))]);
    assert_eq!(
        evaluate("let r = { n = 1; }; in { a = r; b = r; }"),
        Ok(attrs([("a", shared.clone()), ("b", shared)]))
    );
}

#[test]
fn dotted_and_nested_definitions_merge_in_either_order() {
    for expr in [
        "{ pkg.meta.rev = 5; pkg = { meta.name = \"jq\"; }; }.pkg.meta",
        "{ pkg = { meta.name = \"jq\"; }; pkg.meta.rev = 5; }.pkg.meta",
    ] {
        assert_eq!(
            evaluate(expr),
            Ok(attrs([
                ("name", Value::String("jq".into())),
                ("rev", Value::Int(5))
            ]))
        );
    }
    for expr in [
        "{ pkg.meta.rev = 5; pkg = { meta.rev = 6; }; }",
        "{ pkg = { meta.rev = 6; }; pkg.meta.rev = 5; }",
    ] {
        assert_eq!(evaluate(expr), Err(Error::Duplicate("rev".into())));
    }
}

#[test]
fn first_set_definition_determines_recursive_scope() {
    assert_eq!(
        evaluate("let v = 9; in { a = rec { v = 1; }; a.result = v; }.a.result"),
        Ok(Value::Int(1))
    );
    assert_eq!(
        evaluate("let v = 9; in { a.result = v; a = rec { v = 1; }; }.a.result"),
        Ok(Value::Int(9))
    );
}

#[test]
fn distinguish_strings_from_functions_and_interpolation() {
    assert_eq!(evaluate("x:x"), Ok(Value::String("x:x".into())));
    assert_eq!(
        evaluate("github:owner/repo"),
        Ok(Value::String("github:owner/repo".into()))
    );
    assert_eq!(
        evaluate("https://example.invalid/a?b=c&d=e"),
        Ok(Value::String("https://example.invalid/a?b=c&d=e".into()))
    );
    assert_eq!(
        evaluate("git+https://example.invalid/repo"),
        Ok(Value::String("git+https://example.invalid/repo".into()))
    );
    assert_eq!(evaluate("a.b:c"), Ok(Value::String("a.b:c".into())));
    assert_eq!(
        evaluate("git+ssh://example.invalid/repo.git"),
        Ok(Value::String("git+ssh://example.invalid/repo.git".into()))
    );
    assert_eq!(evaluate("let a = 1; b = 2; in a + b"), Ok(Value::Int(3)));
    assert_eq!(evaluate("let a = 1; b = 2; in a+b"), Ok(Value::Int(3)));
    assert_eq!(evaluate("let a = { b = 4; }; in a.b"), Ok(Value::Int(4)));
    assert_eq!(
        evaluate("let f = s: s; in f github:owner/repo"),
        Ok(Value::String("github:owner/repo".into()))
    );
    assert_eq!(
        evaluate("{ url = github:owner/repo; flake = false; }.url"),
        Ok(Value::String("github:owner/repo".into()))
    );
    assert!(matches!(evaluate("(x:x) 0"), Err(Error::Type(_))));
    assert_eq!(evaluate("(x: x) 0"), Ok(Value::Int(0)));
    assert_eq!(evaluate("(_x:_x) 0"), Ok(Value::Int(0)));
    assert_eq!(evaluate("(x'y:x'y) 0"), Ok(Value::Int(0)));
    assert_eq!(
        evaluate("\"a\r\nb\rc\""),
        Ok(Value::String("a\nb\nc".into()))
    );
    assert_eq!(evaluate(r#""$${x}""#), Ok(Value::String("$${x}".into())));
}

#[test]
fn comments_end_at_each_line_break_or_eof() {
    for newline in ["\r", "\n", "\r\n"] {
        let source = format!("7 # pause{newline}+ 4 # done");
        assert_eq!(evaluate(&source), Ok(Value::Int(11)));
    }
}

#[test]
fn repeated_lookups_pay_for_identifier_length() {
    let calls = "read 0 + ".repeat(100);
    let evaluate_with_name =
        |name: &str| evaluate(&format!("let {name} = 1; read = x: {name}; in {calls}0"));
    assert_eq!(evaluate_with_name("short"), Ok(Value::Int(100)));
    assert_eq!(evaluate_with_name(&"v".repeat(100_000)), Err(Error::Limit));
}

#[test]
fn repeated_lookups_count_shared_prefix_comparisons() {
    let prefix = "x".repeat(10_000);
    let bindings = (0..64)
        .map(|i| format!("{prefix}{i} = 1;"))
        .collect::<String>();
    let calls = "read 0 + ".repeat(200);
    let source = format!("let {bindings} read = x: {prefix}63; in {calls}0");
    assert_eq!(evaluate(&source), Err(Error::Limit));
}

#[test]
fn double_quoted_escapes_match_nix_2_36() {
    // Only n, t and r translate to control characters. Nix doesn't
    // interpret digits as octal escapes or u as a Unicode escape.
    for (source, expected) in [
        (r#""\.\/\+\q\u1234\0\é""#, "./+qu12340é"),
        (r#""\\.\n\t\r\"""#, "\\.\n\t\r\""),
        (r#""a\${x}""#, "a${x}"),
        (r#""a\.\+${"x"}\?""#, "a.+x?"),
        ("\"\\\r\nA\\\rB\\\nC\"", "\r\nA\rB\nC"),
    ] {
        assert_eq!(
            evaluate(source),
            Ok(Value::String(expected.into())),
            "{source}"
        );
    }
}

#[test]
fn double_quoted_incomplete_escapes_are_invalid_even_in_unused_values() {
    for source in ["\"trailing\\", r#"let unused = "escaped\"; in 42"#] {
        assert!(
            matches!(evaluate(source), Err(Error::Syntax { .. })),
            "{source}"
        );
    }
}
