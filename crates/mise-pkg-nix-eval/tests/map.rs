use mise_pkg_nix_eval::{Error, Value, evaluate};

#[test]
fn map_supports_partial_application_captures_and_preserves_order() {
    assert_eq!(
        evaluate("let add = x: y: x + y; plus = builtins.map (add 10); in plus [ 1 2 3 ]"),
        Ok(Value::List([11, 12, 13].map(Value::Int).into()))
    );
}

#[test]
fn map_keeps_inputs_and_mapper_results_lazy() {
    assert_eq!(
        evaluate(r#"builtins.length (builtins.map (x: throw "body") [ (throw "item") 2 ])"#),
        Ok(Value::Int(2))
    );
    assert_eq!(
        evaluate(r#"builtins.elemAt (builtins.map (x: x) [ (throw "unselected") 7 ]) 1"#),
        Ok(Value::Int(7))
    );
    assert_eq!(
        evaluate(r#"builtins.elemAt (builtins.map (x: throw "mapped") [ 1 ]) 0"#),
        Err(Error::Throw("mapped".into()))
    );
}

#[test]
fn map_checks_mapper_for_nonempty_lists_but_skips_it_for_empty_lists() {
    assert!(matches!(
        evaluate("builtins.length (builtins.map 1 [ (throw \"unused\") ])"),
        Err(Error::Type(_))
    ));
    assert_eq!(
        evaluate(r#"builtins.length (builtins.map (throw "unused") [ ])"#),
        Ok(Value::Int(0))
    );
}

#[test]
fn map_checks_the_list_before_the_mapper_and_propagates_list_failures() {
    assert_eq!(
        evaluate(r#"builtins.map (throw "mapper") (throw "list")"#),
        Err(Error::Throw("list".into()))
    );
    assert_eq!(
        evaluate(r#"builtins.elemAt (map (x: 1) [ (throw "input") ]) 0"#),
        Ok(Value::Int(1))
    );
}

#[test]
fn map_accepts_callable_sets_and_rejects_plain_sets() {
    assert!(matches!(evaluate("map (x: x) null"), Err(Error::Type(_))));
    assert!(matches!(evaluate("map {} [1]"), Err(Error::Type(_))));
    assert_eq!(
        evaluate("map { __functor = self: x: x; } [1]"),
        Ok(Value::List(vec![Value::Int(1)]))
    );
    assert_eq!(
        evaluate("map (builtins.elemAt [2 3]) [1 0]"),
        Ok(Value::List(vec![Value::Int(3), Value::Int(2)]))
    );
    assert_eq!(evaluate("let map = x: x; in map 42"), Ok(Value::Int(42)));
}

#[test]
fn mapped_thunks_are_memoized_and_bounded() {
    assert_eq!(
        evaluate("let xs = map (x: builtins.elemAt xs 0) [1]; in xs"),
        Err(Error::Recursion)
    );
    let source = format!(
        r#"let xs = map (x: builtins.length [{}]) [0]; in {}0"#,
        "1 ".repeat(1000),
        "builtins.elemAt xs 0 + ".repeat(100)
    );
    assert_eq!(evaluate(&source), Ok(Value::Int(100_000)));
    let source = format!(
        "let xs = [{}]; in {}0",
        "1 ".repeat(1000),
        "builtins.length (map (x: x) xs) + ".repeat(100)
    );
    assert_eq!(evaluate(&source), Err(Error::Limit));
}
