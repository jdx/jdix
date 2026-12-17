use mise_pkg_nix_eval::{Error, Value, evaluate};

#[test]
fn length_counts_bytes_and_accepts_string_coercion() {
    for (arg, n) in [
        (r#""""#, 0),
        (r#""é😀""#, 6),
        (r#"{ outPath = "α"; }"#, 2),
        (r#"{ __toString = _: "abc"; outPath = throw "unused"; }"#, 3),
    ] {
        assert_eq!(
            evaluate(&format!("builtins.stringLength {arg}")),
            Ok(Value::Int(n))
        );
    }
    assert!(matches!(
        evaluate("builtins.stringLength 1"),
        Err(Error::Type(_))
    ));
}

#[test]
fn replacements_use_the_first_match_without_rescanning() {
    for (args, expected) in [
        (r#"["a" "ab"] ["b" "x"] "aba""#, "bbb"),
        (r#"["ab" "a"] ["x" "y"] "aba""#, "xy"),
        (r#"["a" "b"] ["b" "c"] "ab""#, "bc"),
        (r#"["ab" ""] ["x" "-"] "ab""#, "x-"),
        (r#"["" "ab"] ["-" "x"] "ab""#, "-a-b-"),
        (r#"[""] ["x"] """#, "x"),
        (r#"[""] [""] "é""#, "é"),
        (r#"["é"] ["€"] "aéb""#, "a€b"),
        (r#"["a" "a"] ["x" (throw "unused")] "a""#, "x"),
    ] {
        let expr = format!("builtins.replaceStrings {args}");
        assert_eq!(
            evaluate(&expr),
            Ok(Value::String(expected.into())),
            "{expr}"
        );
    }
    assert!(matches!(
        evaluate(r#"builtins.replaceStrings [""] ["-"] "é""#),
        Err(Error::Unsupported(_))
    ));
}

#[test]
fn search_strings_are_strict_and_replacements_are_demanded_in_match_order() {
    assert_eq!(
        evaluate(r#"builtins.isFunction (builtins.replaceStrings (throw "from") (throw "to"))"#),
        Ok(Value::Bool(true))
    );
    for (args, expected) in [
        (r#"[(throw "from")] (throw "to") (throw "input")"#, "to"),
        (r#"["" (throw "from")] ["" ""] (throw "input")"#, "from"),
        (r#"["a" "b"] [(throw "a") (throw "b")] "ba""#, "b"),
    ] {
        assert_eq!(
            evaluate(&format!("builtins.replaceStrings {args}")),
            Err(Error::Throw(expected.into()))
        );
    }
    for args in [
        r#"[(throw "from")] [] (throw "input")"#,
        r#"["a"] [{outPath = "x";}] "a""#,
        r#"[] [] {outPath = "x";}"#,
        r#"[1] ["x"] """#,
    ] {
        assert!(matches!(
            evaluate(&format!("builtins.replaceStrings {args}")),
            Err(Error::Type(_))
        ));
    }
}

#[test]
fn failed_matches_and_output_expansion_consume_the_shared_budget() {
    let input = "x".repeat(8192);
    for expr in [
        format!(
            r#"builtins.replaceStrings ["{}y"] ["z"] "{input}""#,
            "x".repeat(4096)
        ),
        format!(r#"builtins.replaceStrings ["x"] ["{input}"] "{input}""#),
    ] {
        assert_eq!(evaluate(&expr), Err(Error::Limit));
    }
}
