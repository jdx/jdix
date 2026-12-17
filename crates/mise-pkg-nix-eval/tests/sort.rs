use mise_pkg_nix_eval::{Error, Value, evaluate};

// Compared with Nix 2.36.0 using nix eval --json --expr.
#[test]
fn sort_matches_nix_2_36() {
    for expr in [
        r#"builtins.sort builtins.lessThan [ 3 1 4 1 5 9 2 ] == [ 1 1 2 3 4 5 9 ]"#,
        r#"builtins.sort (a: b: b < a) [ "a" "c" "b" ] == [ "c" "b" "a" ]"#,
        r#"let byKey = builtins.sort (a: b: a.key < b.key); in
           map (x: x.id) (byKey [
             { key = 2; id = "a"; } { key = 1; id = "b"; }
             { key = 2; id = "c"; } { key = 1; id = "d"; }
             { key = 2; id = "e"; }
           ]) == [ "b" "d" "a" "c" "e" ]"#,
        r#"builtins.sort { __functor = self: builtins.lessThan; } [ 2 1 ] == [ 1 2 ]"#,
        r#"builtins.sort (throw "unused") [] == []"#,
        r#"builtins.sort { __functor = throw "unused"; } [1] == [1]"#,
        r#"builtins.isFunction (builtins.sort (throw "unused"))"#,
        r#"builtins.length (builtins.sort (a: b: false) [{ bad = throw "unused"; } 2]) == 2"#,
        r#"builtins.sort (a: b: false) [ "a" "b" "c" ] == [ "a" "b" "c" ]"#,
        r#"builtins.sort (a: b: if a == 1 then true else throw "order") [2 1] == [1 2]"#,
    ] {
        assert_eq!(evaluate(expr), Ok(Value::Bool(true)), "{expr}");
    }
}

#[test]
fn sort_demands_list_then_function_then_elements_before_comparing() {
    for (expr, message) in [
        (r#"builtins.sort (throw "cmp") (throw "list")"#, "list"),
        (r#"builtins.sort (throw "cmp") [(throw "item")]"#, "cmp"),
        (
            r#"builtins.length (builtins.sort (a: b: false) [(throw "item")])"#,
            "item",
        ),
        (
            r#"builtins.sort (a: b: throw "cmp") [ 1 0 (throw "first") (throw "last") ]"#,
            "first",
        ),
        (r#"builtins.sort (a: b: throw "cmp") [1 0]"#, "cmp"),
    ] {
        assert_eq!(evaluate(expr), Err(Error::Throw(message.into())), "{expr}");
    }
    for expr in [
        "builtins.sort 1 [ 1 ]",
        "builtins.sort builtins.lessThan 1",
        "builtins.sort (x: y: 1) [ 1 2 ]",
        "builtins.sort (x: 1) [ 1 2 ]",
        r#"builtins.sort builtins.lessThan [ 1 "x" ]"#,
    ] {
        assert!(matches!(evaluate(expr), Err(Error::Type(_))), "{expr}");
    }
}

#[test]
fn sort_handles_inconsistent_comparators_and_bounds_comparisons() {
    // The order is unspecified. Even a contradictory comparator must terminate.
    assert_eq!(
        evaluate("builtins.length (builtins.sort (a: b: true) (builtins.genList (i: i) 51))"),
        Ok(Value::Int(51))
    );
    let items = "(builtins.genList (i: i) 12000)";
    assert_eq!(
        evaluate(&format!("builtins.length {items}")),
        Ok(Value::Int(12000))
    );
    assert_eq!(
        evaluate(&format!(
            "builtins.length (builtins.sort builtins.lessThan {items})"
        )),
        Err(Error::Limit)
    );
}
