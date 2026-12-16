use mise_pkg_nix_eval::{Error, Value, evaluate};

#[test]
fn plain_inherit_reads_the_enclosing_scope_in_let_and_rec_sets() {
    assert_eq!(
        evaluate("let answer = 42; in let inherit answer; in answer"),
        Ok(Value::Int(42))
    );
    assert_eq!(
        evaluate("let answer = 42; in rec { inherit answer; copied = answer; }.copied"),
        Ok(Value::Int(42))
    );
    assert_eq!(
        evaluate("let inherit missing; in missing"),
        Err(Error::Undefined("missing".into()))
    );
    assert_eq!(
        evaluate("let value = throw \"demanded\"; in let inherit value; in value"),
        Err(Error::Throw("demanded".into()))
    );
}

#[test]
fn inherit_from_a_set_copies_multiple_lazy_fields() {
    assert_eq!(
        evaluate(
            "let source = { first = 20; second = 22; unused = throw \"unused\"; }; in let inherit (source) first second; in first + second"
        ),
        Ok(Value::Int(42))
    );
    assert_eq!(
        evaluate(
            "let source = { first = throw \"demanded\"; second = 42; }; in let inherit (source) first second; in second"
        ),
        Ok(Value::Int(42))
    );
    assert_eq!(
        evaluate(
            "let source = { first = throw \"demanded\"; }; in let inherit (source) first; in first"
        ),
        Err(Error::Throw("demanded".into()))
    );
}

#[test]
fn inherited_sources_can_use_recursive_siblings() {
    assert_eq!(
        evaluate(
            "rec { sibling = 41; source = { value = sibling + 1; }; inherit (source) value; }.value"
        ),
        Ok(Value::Int(42))
    );
}

#[test]
fn duplicate_inherited_names_and_missing_fields_are_typed_errors() {
    assert_eq!(
        evaluate("let value = 1; in let inherit value; value = 2; in value"),
        Err(Error::Duplicate("value".into()))
    );
    assert_eq!(
        evaluate("let source = {}; in let inherit (source) missing; in missing"),
        Err(Error::Missing("missing".into()))
    );
    assert_eq!(
        evaluate("{ a = 1; inherit a; }"),
        Err(Error::Duplicate("a".into()))
    );
    assert!(matches!(
        evaluate("{ inherit (1) a; }"),
        Err(Error::Type(_))
    ));
    assert!(matches!(
        evaluate(r#"let key = "x"; in { inherit ${key}; }"#),
        Err(Error::Unsupported(_))
    ));
}

#[test]
fn merged_subtrees_keep_their_own_inheritance_sources() {
    let expr = r#"{
        a = { inherit ({ x = 20; }) x; };
        a = { inherit ({ y = 22; }) y; };
        a.unused = throw "unused";
    }.a"#;
    assert_eq!(
        evaluate(&format!("let a = {expr}; in a.x + a.y")),
        Ok(Value::Int(42))
    );
}

#[test]
fn inheritance_checks_scope_but_forces_sources_only_on_demand() {
    assert_eq!(
        evaluate("let inherit (src) a; src = { a = 2; }; in a"),
        Ok(Value::Int(2))
    );
    assert_eq!(
        evaluate(r#"let x = 2; in { inherit (throw "unused") y; inherit "x"; }.x"#),
        Ok(Value::Int(2))
    );
    assert_eq!(
        evaluate("let inherit (missing); in 42"),
        Err(Error::Undefined("missing".into()))
    );
    assert_eq!(evaluate("let inherit (x) x; in x"), Err(Error::Recursion));
}

#[test]
fn one_inherit_group_only_evaluates_its_source_once() {
    // Rebuilding the source for every field would exhaust the work budget.
    let names = (0..300).map(|i| format!("x{i}")).collect::<Vec<_>>();
    let fields: String = names.iter().map(|name| format!("{name} = 1; ")).collect();
    let expr = format!(
        "let inherit ({{ {fields} }}) {}; in {}",
        names.join(" "),
        names.join(" + ")
    );
    assert_eq!(evaluate(&expr), Ok(Value::Int(300)));
}
