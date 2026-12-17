use mise_pkg_nix_eval::{Error, Value, evaluate};

#[test]
fn full_matches_and_greedy_captures() {
    // Cross-checked with Nix 2.36.0, including the nixpkgs ABI probe.
    for source in [
        r#"builtins.match "(.*)e?abi.*" "linux" == null"#,
        r#"builtins.match "(.*)e?abi.*" "gnueabihf" == ["gnue"]"#,
        r#"builtins.match "(.*)e?abi.*" "abi" == [""]"#,
        r#"builtins.match "(.*)e?abi.*" "abiabix" == ["abi"]"#,
        r#"builtins.match "(a*)(a*)" "aa" == ["aa" ""]"#,
        r#"builtins.match "(.*)(a+)" "aaa" == ["aa" "a"]"#,
        r#"builtins.match "(a?)(.)" "b" == ["" "b"]"#,
        r#"builtins.match "(a*)a(a*)" "aaaa" == ["aaa" ""]"#,
        r#"builtins.match "a+b" "xaba" == null"#,
        r#"builtins.match "a+" "" == null"#,
        r#"builtins.match "a?" "" == []"#,
        r#"builtins.match "" "" == []"#,
        r#"builtins.match "" "x" == null"#,
        r#"__match "()a" "a" == [""]"#,
        r#"builtins.match "x\\.y" "x.y" == []"#,
        r#"builtins.match "x\\.y" "xay" == null"#,
        r#"builtins.match "(.+)" "\n" == ["\n"]"#,
        r#"builtins.match "(.)" "λ" == null"#,
        r#"builtins.match "(..)" "λ" == ["λ"]"#,
        r#"builtins.isFunction (builtins.match (throw "unused"))"#,
    ] {
        assert_eq!(evaluate(source), Ok(Value::Bool(true)), "{source}");
    }
}

#[test]
fn match_rejects_unsupported_patterns_before_forcing_text() {
    for pattern in [
        "a|ab", "[ab]", "a{2}", "a**", "^a$", "((a))", "(ab)+", "a*?", "?", "(ab", "ab)", "λ",
        r"\\d",
    ] {
        assert!(
            matches!(
                evaluate(&format!(r#"builtins.match "{pattern}" (throw "unused")"#)),
                Err(Error::Unsupported(_))
            ),
            "{pattern}"
        );
    }
    for source in [
        r#"builtins.match 1 (throw "unused")"#,
        r#"builtins.match "a" { outPath = "a"; }"#,
    ] {
        assert!(matches!(evaluate(source), Err(Error::Type(_))));
    }
    assert_eq!(
        evaluate(r#"builtins.match "(.)." "λ""#),
        Err(Error::Unsupported("non-UTF-8 match capture"))
    );
}

#[test]
fn match_charges_the_entire_table_before_allocating() {
    let pattern = "a*".repeat(200);
    let input = "a".repeat(300);
    assert_eq!(
        evaluate(&format!(r#"builtins.match "{pattern}b" "{input}""#)),
        Ok(Value::Null)
    );
    let input = "a".repeat(8000);
    assert_eq!(
        evaluate(&format!(r#"builtins.match "{pattern}" "{input}""#)),
        Err(Error::Limit)
    );
    assert_eq!(
        evaluate(&format!(r#"builtins.match "{}" "a""#, "a".repeat(1025))),
        Err(Error::Limit)
    );
}
