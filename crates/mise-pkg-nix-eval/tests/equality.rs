use mise_pkg_nix_eval::{Error, Value, evaluate};

#[test]
fn equality_is_typed_and_binds_after_update_and_addition() {
    for expr in [
        "2 + 3 == 5",
        r#"2 != "2""#,
        "true != 1",
        "null != false",
        "null == null",
        "({ a = 1; } // { b = 2; }) == { b = 2; a = 1; }",
        "{ a = 1; } // { b = 2; } == { a = 1; } // { b = 2; }",
        r#"[ [ true null ] { a = "x"; } ] == [ [ true null ] { a = "x"; } ]"#,
    ] {
        assert_eq!(evaluate(expr), Ok(Value::Bool(true)), "{expr}");
    }
    for expr in ["1 == 1 != false", "true != false != true"] {
        assert!(matches!(evaluate(expr), Err(Error::Syntax { .. })));
    }
}

#[test]
fn compare_only_demanded_values_and_propagate_the_first_error() {
    for expr in [
        r#"[ (throw "unused") ] != [1 2]"#,
        r#"[ 1 (throw "unused") ] != [2 3]"#,
        r#"{ x = throw "unused"; } != {}"#,
        r#"{ a = 1; b = throw "unused"; } != { a = 2; b = 0; }"#,
    ] {
        assert_eq!(evaluate(expr), Ok(Value::Bool(true)), "{expr}");
    }
    for expr in [
        r#"(throw "left") == (throw "right")"#,
        r#"let x = [ (throw "left") ]; in x == x"#,
        r#"let x = throw "left"; in [x] == [x]"#,
    ] {
        assert_eq!(evaluate(expr), Err(Error::Throw("left".into())));
    }
}

#[test]
fn nested_shared_values_have_identity_but_top_level_functions_do_not() {
    for expr in [
        "let f = x: x; in f != f",
        "let f = x: x; in [f] == [f]",
        "with { f = x: x; }; [f] != [f]",
        // Nix 2.35.2 and 2.36.0 keep dynamic references distinct even after
        // demanding the scope. The global map binding has lexical identity.
        "with { f = x: x; }; if f true then [f] != [f] else false",
        "with { f = x: x; }; if f true then { a = f; } != { a = f; } else false",
        "with builtins; if length [] == 0 then [length] != [length] else false",
        "with builtins; [map] == [map]",
        "with { f = x: x; }; let g = f; in [g] == [g]",
        "with { f = x: x; }; let g = f; in [g] != [f]",
        "let f = x: x; in [f] != [(if true then f else f)]",
        "let x = { link = x; }; in x == x",
        "let x = [ x ]; in x == x",
        r#"let x = { bad = throw "unused"; }; in [x] == [x]"#,
        "[(x: x)] != [(x: x)]",
    ] {
        assert_eq!(evaluate(expr), Ok(Value::Bool(true)), "{expr}");
    }
}

#[test]
fn derivation_like_sets_compare_output_paths_when_both_are_present() {
    assert_eq!(
        evaluate(
            r#"let a = { type = "derivation"; outPath = "a"; }; in a == (a // { unused = throw "unused"; })"#
        ),
        Ok(Value::Bool(true))
    );
    assert_eq!(
        evaluate(
            r#"let a = { type = "derivation"; outPath = "a"; }; in a != (a // { outPath = "b"; })"#
        ),
        Ok(Value::Bool(true))
    );
    assert_eq!(
        evaluate(r#"{ type = "derivation"; x = 1; } != { type = "derivation"; x = 2; }"#),
        Ok(Value::Bool(true))
    );
}

#[test]
fn distinct_recursive_structures_and_repeated_comparisons_are_bounded() {
    assert_eq!(
        evaluate("let x = [x]; y = [y]; in x == y"),
        Err(Error::Limit)
    );
    let expr = format!(
        r#"let x = "{}"; y = "{}"; in [{}] == [{}]"#,
        "a".repeat(100_000),
        "a".repeat(100_000),
        "x ".repeat(100),
        "y ".repeat(100)
    );
    assert_eq!(evaluate(&expr), Err(Error::Limit));
}

#[test]
fn set_equality_visits_ordinary_identifiers_in_first_use_order() {
    let comparison = r#"{ zulu = 1; alpha = throw "early"; } == { alpha = 0; zulu = 2; }"#;
    assert_eq!(evaluate(comparison), Ok(Value::Bool(false)));
    assert_eq!(
        evaluate(&format!("let alpha = 0; in {comparison}")),
        Err(Error::Throw("early".into()))
    );
}

#[test]
fn elem_uses_nested_equality_and_stops_at_the_first_match() {
    for expr in [
        r#"builtins.elem "x86_64-linux" [ "aarch64-linux" "x86_64-linux" (throw "later") ]"#,
        r#"let f = x: x; in builtins.elem f [ f ]"#,
        r#"let x = { a = throw "unused"; }; in builtins.elem x [ x ]"#,
        r#"__elem [ 1 ] [ [] [ (builtins.fromJSON "1.0") ] ]"#,
        r#"builtins.isFunction (builtins.elem (throw "lazy"))"#,
        r#"! (builtins.elem (throw "unused") [])"#,
        r#"! (builtins.elem (x: x) [ (x: x) ])"#,
    ] {
        assert_eq!(evaluate(expr), Ok(Value::Bool(true)), "{expr}");
    }
    for expr in [
        r#"builtins.elem (throw "unused") (throw "first")"#,
        r#"builtins.elem (throw "first") [ (throw "unused") ]"#,
        r#"let x = throw "first"; in builtins.elem x [x]"#,
    ] {
        assert_eq!(evaluate(expr), Err(Error::Throw("first".into())), "{expr}");
    }
}

#[test]
fn elem_charges_repeated_comparisons_of_shared_strings() {
    let expr = format!(
        r#"let x = "{}"; in builtins.elem (x + "b") (builtins.genList (_: x) 1024)"#,
        "a".repeat(8192)
    );
    assert_eq!(evaluate(&expr), Err(Error::Limit));
}

#[test]
fn shared_set_equality_preserves_order_and_partial_evaluation() {
    let source = r#"
        let x = { first = 42; z = throw "first error"; a = throw "second error"; };
        in builtins.seq x.first (x == x)
    "#;
    assert_eq!(evaluate(source), Err(Error::Throw("first error".into())));
    for expr in [
        r#"let x = { f = x: x; }; in builtins.seq x.f (x == x)"#,
        r#"let x = { a = throw "deferred"; }; in !(builtins.tryEval (x == x)).success && !(builtins.tryEval (x == x)).success"#,
        r#"let x = { type = "derivation"; outPath = "ok"; a = throw "unused"; }; in x == x"#,
    ] {
        assert_eq!(evaluate(expr), Ok(Value::Bool(true)), "{expr}");
    }
}
