//! `or` after a simple expression, where it is an argument instead of a
//! fallback. Expected results come from running Nix 2.36.0 on the same
//! expressions.
use jdix_nix_eval::{Error, Value, evaluate};

fn all_true(expressions: &[&str]) {
    for expr in expressions {
        assert_eq!(evaluate(expr), Ok(Value::Bool(true)), "{expr}");
    }
}

#[test]
fn or_after_a_simple_expression_is_its_argument() {
    all_true(&[
        // As in lib/attrsets.nix of nixpkgs b860b106.
        "let inherit (rec { or = x: y: x || y; }) or;
            fold = op: nul: list: if list == [ ] then nul
              else op (builtins.head list) (fold op nul (builtins.tail list));
          in fold or false (map (x: x) [ false true ])",
        r#"(let or = "O"; f = a: b: [ a b ]; in f or "x") == [ "O" "x" ]"#,
        r#"(let or = "O"; in (x: x) or) == "O""#,
        r#"(with { or = "O"; }; (x: x) or) == "O""#,
        "(let or = 1; f = x: x + 1; in f or + 1) == 3",
        "(let or = 1; f = x: { a = x; }; in f or ? a)",
    ]);
}

#[test]
fn or_binds_tighter_than_other_arguments() {
    all_true(&[
        r#"(let or = "O"; g = a: "g${a}"; h = a: b: [ a b ]; in h g or "x") == [ "gO" "x" ]"#,
        r#"(let or = "O"; g = a: "g${a}"; h = a: b: [ a b ]; in h "x" g or) == [ "x" "gO" ]"#,
        r#"(let or = "O"; g = a: "g${a}"; in [ g or g or ]) == [ "gO" "gO" ]"#,
    ]);
}

#[test]
fn or_after_an_attribute_path_is_a_fallback() {
    all_true(&[
        r#"(let or = "O"; g = a: "g${a}"; in { }.a or g or) == "gO""#,
        r#"(let or = "O"; g = a: "g${a}"; in { a = "A"; }.a or g or) == "A""#,
        r#"(let or = "O"; g = a: b: a + b; in { a = x: "A${x}"; }.a or g or "x") == "Ax""#,
        "({ }.a or { b = 2; }.b or 3) == 2",
        "({ or = 1; }.or or 2) == 1",
        "({ }.or or 2) == 2",
    ]);
}

#[test]
fn refuse_or_where_nix_does() {
    for expr in [
        "or",
        "(or)",
        "or 1",
        "f or or",
        "f or or x",
        "f g or or x",
        "f (or)",
        "f or.a",
        "f or x: 1",
        "[ a or or ]",
        "[ a.b or ]",
        "f.a or",
        "f.a or or",
        "f.a or b or or",
        "or: 1",
        "{ or }: 1",
    ] {
        let source = format!("let f = x: x; g = f; a = f; b = f; x = 1; or = 1; in {expr}");
        assert!(
            matches!(evaluate(&source), Err(Error::Syntax { .. })),
            "{expr}: {:?}",
            evaluate(&source)
        );
    }
}
