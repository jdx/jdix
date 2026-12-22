//! Lexical bindings of the names behind operators and `<name>`. Expected
//! values come from running Nix 2.36.0 on the same expressions.
use jdix_nix_eval::{Error, Value, evaluate};

/// Every expression must be true.
fn all_true(expressions: &[&str]) {
    for expr in expressions {
        assert_eq!(evaluate(expr), Ok(Value::Bool(true)), "{expr}");
    }
}

#[test]
fn every_lexical_binding_form_replaces_an_operator() {
    all_true(&[
        "(let __sub = a: b: 98; in 3 - 2) == 98",
        "(let __sub = a: b: 98; in let inherit __sub; in 3 - 2) == 98",
        "(let s.__sub = a: b: 98; in let inherit (s) __sub; in 3 - 2) == 98",
        r#"(let "__sub" = a: b: 98; in 3 - 2) == 98"#,
        r#"(let "__s\ub" = a: b: 98; in 3 - 2) == 98"#,
        "rec { __sub = a: b: 98; x = 3 - 2; }.x == 98",
        "rec { x = 3 - 2; __sub = a: b: 98; }.x == 98",
        r#"rec { "__sub" = a: b: 98; x = 3 - 2; }.x == 98"#,
        r#"rec { ${"__sub"} = a: b: 98; x = 3 - 2; }.x == 98"#,
        "(__sub: 3 - 2) (a: b: 98) == 98",
        "({ __sub }: 3 - 2) { __sub = a: b: 98; } == 98",
        "({ __sub ? (a: b: 97), y ? 3 - 2 }: y) { } == 97",
        "({ a ? 3 - 2, __sub }: a) { __sub = a: b: 98; } == 98",
        "({ y, ... }@__sub: 3 - 2) { y = 1; __functor = s: a: b: 96; } == 96",
        "(__sub@{ y, ... }: 3 - 2) { y = 1; __functor = s: a: b: 96; } == 96",
        "(rec { a = rec { x = 3 - 2; }; a.__sub = a: b: 98; }).a.x == 98",
    ]);
}

#[test]
fn only_an_enclosing_scope_of_the_operator_counts() {
    all_true(&[
        "{ __sub = a: b: 98; x = 3 - 2; }.x == 1",
        r#"(let n = "__sub"; in rec { ${n} = a: b: 98; x = 3 - 2; }).x == 1"#,
        "(let x = 3 - 2; in let __sub = a: b: 98; in x) == 1",
        "(let __sub = a: b: 98; in builtins.sub 3 2) == 1",
        "(let sub = a: b: 98; lessThan = sub; in [ (3 - 2) (1 < 2) ]) == [ 1 true ]",
        "(let builtins.sub = a: b: 98; in 3 - 2) == 1",
        // The innermost binding wins.
        "(let __sub = a: b: 98; in let __sub = a: b: 97; in 3 - 2) == 97",
        "(let __sub = a: b: 98; in (__sub: 3 - 2) (a: b: 96)) == 96",
        "(let __sub = a: b: 98; in map (x: x - 1) [ 1 2 ]) == [ 98 98 ]",
        "(let __sub = a: b: 98; in (let x = 3 - 2; in { y.z = x; }.y.z)) == 98",
    ]);
}

#[test]
fn a_with_scope_never_replaces_an_operator() {
    all_true(&[
        "(with { __sub = a: b: 97; }; [ (3 - 2) (-5) ]) == [ 1 (0 - 5) ]",
        "(with { __mul = a: b: 97; __div = a: b: 97; }; [ (3 * 2) (6 / 2) ]) == [ 6 3 ]",
        "(with { __lessThan = a: b: false; }; [ (1 < 2) (1 <= 2) (2 > 1) (2 >= 1) ])
            == [ true true true true ]",
        "(let __sub = a: b: 98; in with { __sub = a: b: 97; }; 3 - 2) == 98",
        "(with { __sub = a: b: 97; }; let __sub = a: b: 98; in 3 - 2) == 98",
        "(let __findFile = a: b: b; in with { __findFile = a: b: 97; }; <foo>) == \"foo\"",
        "!(with { __findFile = a: b: 97; __nixPath = 3; }; builtins.tryEval <foo>).success",
    ]);
}

#[test]
fn each_operator_uses_its_own_name() {
    all_true(&[
        "(let __mul = a: b: [ a b ]; in 3 * 2) == [ 3 2 ]",
        "(let __div = a: b: [ a b ]; in 6 / 2) == [ 6 2 ]",
        "(let __mul = a: b: 50; __div = a: b: 60; in [ (1 * 2 / 3) (1 / 2 * 3) ]) == [ 60 50 ]",
        "(let __sub = a: b: [ a b ]; in -5) == [ 0 5 ]",
        "(let __sub = a: b: [ a b ]; in - (-5)) == [ 0 [ 0 5 ] ]",
        // No binding replaces these operators.
        "(let __add = a: b: 98; in 3 + 2) == 5",
        "(let __eq = a: b: 98; in 3 == 2) == false",
        "(let __update = a: b: 98; in { a = 1; } // { b = 1; }) == { a = 1; b = 1; }",
        "(let __concatLists = a: 98; in [ 3 ] ++ [ 2 ]) == [ 3 2 ]",
    ]);
}

#[test]
fn comparisons_share_one_name() {
    all_true(&[
        "(let __lessThan = a: b: a == 1;
          in [ (1 < 2) (2 < 1) (1 > 2) (2 > 1) (1 <= 2) (2 <= 1) (1 >= 2) (2 >= 1) ])
            == [ true false false true true false false true ]",
        "(let __lessThan = a: b: [ a b ]; in [ (1 < 2) (1 > 2) ]) == [ [ 1 2 ] [ 2 1 ] ]",
        "(let __lessThan = a: b: true; in builtins.sort (a: b: a < b) [ 2 1 ]) == [ 1 2 ]",
        "(let __lessThan = a: b: true; in builtins.lessThan 2 1) == false",
        "(let __lessThan = a: b: b; in (throw \"l\") < 2) == 2",
        "!(builtins.tryEval (let __lessThan = a: b: b; in (throw \"l\") > 2)).success",
    ]);
    // The other two negate the result, so it must be a boolean.
    for expr in ["1 <= 2", "1 >= 2"] {
        let expr = format!("let __lessThan = a: b: 5; in {expr}");
        assert!(matches!(evaluate(&expr), Err(Error::Type(_))), "{expr}");
    }
}

#[test]
fn operands_are_lazy_and_runs_associate_to_the_left() {
    all_true(&[
        "(let __sub = a: b: [ a b ]; in 9 - 3 - 2) == [ [ 9 3 ] 2 ]",
        "(let __sub = a: b: 100; in 1 + 2 - 3 + 4) == 104",
        "(let __sub = a: b: a; in 1 + 2 - 3 - 4) == 3",
        r#"(let __sub = a: b: 98; in (throw "l") - (throw "r")) == 98"#,
        r#"(let __sub = a: b: 98; in (throw "l") + 1 - 2) == 98"#,
        r#"(let __sub = a: b: b; in (throw "l") - 2) == 2"#,
        "(let __div = a: b: 98; in 2 / 0) == 98",
        "(let __sub = a: b: a + a; in 1 + 2 - 3) == 6",
    ]);
}

#[test]
fn the_replacement_is_applied_like_any_function() {
    all_true(&[
        "(let __sub = { __functor = s: a: b: 95; }; in 3 - 2) == 95",
        "builtins.isFunction (let __sub = a: b: c: 98; in 3 - 2)",
        r#"!(builtins.tryEval (let __sub = throw "x"; in 3 - 2)).success"#,
    ]);
    for expr in [
        "let __sub = 5; in 3 - 2",
        "let __sub = a: 94; in 3 - 2",
        "builtins.tryEval (let __sub = 5; in 3 - 2)",
        "builtins.tryEval (let __findFile = 5; in <foo>)",
    ] {
        let result = evaluate(expr);
        assert!(matches!(result, Err(Error::Type(_))), "{expr}: {result:?}");
    }
    assert_eq!(
        evaluate("let __sub = a: b: a - b; in 3 - 2"),
        Err(Error::Limit)
    );
}

#[test]
fn long_replaced_runs_are_bounded() {
    let run = "x".to_owned() + &" - x".repeat(20_000);
    all_true(&[&format!("(let x = 1; __sub = a: b: b; in {run}) == 1")]);
    assert_eq!(
        evaluate(&format!("let x = 1; __sub = a: b: a; in {run}")),
        Err(Error::Limit)
    );
}

#[test]
fn lookup_paths_call_a_replaced_find_file() {
    all_true(&[
        r#"(let __findFile = a: b: [ a b ]; in <foo/bar.nix>) == [ [ ] "foo/bar.nix" ]"#,
        r#"(let __findFile = a: b: [ a b ]; in [ <nix> <nix/fetchurl.nix> ])
            == [ [ [ ] "nix" ] [ [ ] "nix/fetchurl.nix" ] ]"#,
        r#"(let __findFile = a: b: [ a b ]; __nixPath = 5; in <foo>) == [ 5 "foo" ]"#,
        r#"(let __findFile = a: b: b; __nixPath = throw "np"; in <foo>) == "foo""#,
        r#"rec { __findFile = a: b: b; x = <foo>; }.x == "foo""#,
        r#"({ __findFile, ... }: <foo>) { __findFile = a: b: b; } == "foo""#,
        r#"(let __findFile = a: b: b; in "${<foo>}" + <bar>) == "foobar""#,
        r#"!(builtins.tryEval (let __findFile = throw "f"; in <foo>)).success"#,
        // Unprefixed names and builtins are unrelated.
        "!(let nixPath = 4; findFile = a: b: 5; in builtins.tryEval <foo>).success",
    ]);
}

#[test]
fn a_replaced_search_path_alone_is_refused() {
    // Nix would search this list itself. The refusal is not a failed
    // lookup, so tryEval must not turn it into an answer.
    for expr in ["<foo>", "builtins.tryEval <foo>", "<nix/fetchurl.nix>"] {
        assert_eq!(
            evaluate(&format!("let __nixPath = [ ]; in {expr}")),
            Err(Error::Unsupported("redefined __nixPath")),
            "{expr}"
        );
    }
}

#[test]
fn looking_for_replaced_operators_costs_work() {
    // The first operand fails, so nothing else in the run is evaluated. A
    // binding of an operator name makes every attempt look through the run.
    let sum = |terms: usize, tries: usize| {
        let run = "+1".repeat(terms);
        evaluate(&format!(
            r#"let __sub = a: b: 98;
                try = _: !(builtins.tryEval (throw "x" {run})).success;
            in builtins.all try (builtins.genList (n: n) {tries})"#
        ))
    };
    assert_eq!(sum(4, 1500), Ok(Value::Bool(true)));
    assert_eq!(sum(8000, 100), Ok(Value::Bool(true)));
    assert_eq!(sum(8000, 1500), Err(Error::Limit));
}
