use mise_pkg_nix_eval::{Error, Value, evaluate};

#[test]
fn numeric_and_string_ordering_follow_nix_precedence() {
    for expr in [
        "2+1 <= 3 && 10 > 3",
        "true == 2<3",
        "1 < 2 != 3 >= 4",
        r#""10" < "2""#,
        r#""π" >= "ε""#,
        "9007199254740992 < 9007199254740993",
        r#"9007199254740993 <= builtins.fromJSON "9007199254740992.0""#,
        r#"builtins.fromJSON "1.2" > 1"#,
        r#"let enabled = version: builtins.compareVersions "2.18" version <= 0; in enabled "2.36.0""#,
    ] {
        assert_eq!(evaluate(expr), Ok(Value::Bool(true)), "{expr}");
    }
    for expr in ["1 < 2 < 3", "1 <= 2 > 3", "1 < 2 >= 1", "<nixpkgs>"] {
        assert!(evaluate(expr).is_err(), "{expr}");
    }
    for expr in ["false < true", "null <= null", "1 > \"2\"", "{} >= {}"] {
        assert!(matches!(evaluate(expr), Err(Error::Type(_))), "{expr}");
    }
}

#[test]
fn ordering_uses_the_same_operand_order_as_nix() {
    for (op, first) in [
        ("<", "left"),
        ("<=", "right"),
        (">", "right"),
        (">=", "left"),
    ] {
        let expr = format!(r#"(throw "left") {op} (throw "right")"#);
        assert_eq!(evaluate(&expr), Err(Error::Throw(first.into())));
    }
}

#[test]
fn list_ordering_skips_equal_prefixes_and_unused_suffixes() {
    for expr in [
        "[null true {} 1] < [null true {} 2]",
        "[1] < [1 (throw \"unused\")]",
        "[1 (throw \"unused\")] < [2]",
        "[1 []] < [1 [0]]",
        "let f = x: x; in [f] <= [f]",
    ] {
        assert_eq!(evaluate(expr), Ok(Value::Bool(true)), "{expr}");
    }
    assert!(matches!(evaluate("[true] < [false]"), Err(Error::Type(_))));
    assert_eq!(
        evaluate(r#"[0 (throw "stop")] < [0 1]"#),
        Err(Error::Throw("stop".into()))
    );
    let expr = format!(
        r#"let a = "{}"; in builtins.all (_: a <= a) (builtins.genList (x: x) 100)"#,
        "x".repeat(100_000)
    );
    assert_eq!(evaluate(&expr), Err(Error::Limit));
}

#[test]
fn less_than_is_curried_and_forces_only_the_demanded_prefix() {
    for expr in [
        r#"builtins.isFunction (builtins.lessThan (throw "unused"))"#,
        r#"map (builtins.lessThan 2) [1 2 3] == [false false true]"#,
        r#"with builtins; lessThan "ε" "π""#,
        r#"builtins.lessThan [null {} 1 (throw "unused")] [null {} 2]"#,
        r#"builtins.lessThan 1 (builtins.fromJSON "1.5")"#,
    ] {
        assert_eq!(evaluate(expr), Ok(Value::Bool(true)), "{expr}");
    }
    assert_eq!(
        evaluate(r#"builtins.lessThan (throw "first") (throw "second")"#),
        Err(Error::Throw("first".into()))
    );
    for operands in ["true false", "[false] [true]", r#"1 "2""#, "{} {}"] {
        assert!(matches!(
            evaluate(&format!("builtins.lessThan {operands}")),
            Err(Error::Type(_))
        ));
    }
    let expr = format!(
        r#"let a = "{}"; in builtins.all (_: builtins.lessThan a a == false) (builtins.genList (x: x) 100)"#,
        "x".repeat(100_000)
    );
    assert_eq!(evaluate(&expr), Err(Error::Limit));
}

#[test]
fn dynamic_less_than_uses_source_order_for_list_prefix_equality() {
    let expr = r#"builtins.${"less" + "Than"} [{ zulu = 1; alpha = throw "early"; }] [{ alpha = 0; zulu = 2; }]"#;
    // With zulu first, the unequal sets are incomparable before alpha is forced.
    assert!(matches!(evaluate(expr), Err(Error::Type(_))));
    assert_eq!(
        evaluate(&format!("let alpha = 0; in {expr}")),
        Err(Error::Throw("early".into()))
    );
}
