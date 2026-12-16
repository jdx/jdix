use mise_pkg_nix_eval::{Error, Value, evaluate};

#[test]
fn optional_defaults_apply_only_to_missing_fields() {
    assert_eq!(evaluate("({ value ? 42 }: value) {}"), Ok(Value::Int(42)));
    assert_eq!(
        evaluate("({ value ? 42 }: value) { value = 7; }"),
        Ok(Value::Int(7))
    );
    assert_eq!(
        evaluate("({ value ? 42 }: value) { value = null; }"),
        Ok(Value::Null)
    );
}

#[test]
fn unused_defaults_are_lazy_but_still_require_bound_variables() {
    assert_eq!(
        evaluate(r#"({ value ? throw "unused default" }: 1) {}"#),
        Ok(Value::Int(1))
    );
    assert_eq!(
        evaluate("({ value ? missing }: 1) { value = 2; }"),
        Err(Error::Undefined("missing".into()))
    );
    assert_eq!(
        evaluate(r#"({ value ? throw "unused default" }: value) { value = 7; }"#),
        Ok(Value::Int(7))
    );
}

#[test]
fn defaults_capture_lexical_scope_and_can_reference_later_siblings() {
    assert_eq!(
        evaluate(
            "let outer = 40; in ({ first ? second, second ? outer + 2 }: [ first second ]) {}"
        ),
        Ok(Value::List(vec![Value::Int(42), Value::Int(42)]))
    );
}

#[test]
fn argument_bindings_shadow_outer_names() {
    assert_eq!(
        evaluate("let x = 1; in ({ x ? x }: x) {}"),
        Err(Error::Recursion)
    );
    assert_eq!(
        evaluate("let x = 1; in ({ x, y ? x }: y) { x = 42; }"),
        Ok(Value::Int(42))
    );
    assert_eq!(
        evaluate("let value = 1; in ({ value ? 2 }: value) { value = 3; }"),
        Ok(Value::Int(3))
    );
}

#[test]
fn closed_patterns_reject_unknown_keys_even_when_counts_match() {
    assert_eq!(
        evaluate("({ required, optional ? 0 }: required) { required = 1; extra = 2; }"),
        Err(Error::Unexpected("extra".into()))
    );
    assert_eq!(
        evaluate("({ required, optional ? 0, ... }: required) { required = 1; extra = 2; }"),
        Ok(Value::Int(1))
    );
}

#[test]
fn reject_missing_required_fields_wrong_argument_types_and_duplicates() {
    assert_eq!(
        evaluate("({ required }: required) {}"),
        Err(Error::Missing("required".into()))
    );
    assert!(matches!(
        evaluate("({ value ? 1 }: value) null"),
        Err(Error::Type(_))
    ));
    assert_eq!(
        evaluate("({ x ? 1, x }: x) {}"),
        Err(Error::Duplicate("x".into()))
    );
}

#[test]
fn cyclic_sibling_defaults_report_recursion_when_forced() {
    assert_eq!(
        evaluate("({ first ? second, second ? first }: first) {}"),
        Err(Error::Recursion)
    );
}
