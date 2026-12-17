use mise_pkg_nix_eval::{Error, Value, evaluate};

#[test]
fn literal_split_interleaves_fields_and_capture_lists() {
    for source in [
        r#"builtins.split "-" "x86_64-linux" == ["x86_64" [] "linux"]"#,
        r#"builtins.split "-" "-a--b-" == ["" [] "a" [] "" [] "b" [] ""]"#,
        r#"builtins.split "aa" "aaaaa" == ["" [] "" [] "a"]"#,
        r#"builtins.split "λ" "aλb" == ["a" [] "b"]"#,
        r#"builtins.split "(-)" "a-b" == ["a" ["-"] "b"]"#,
        r#"builtins.split "\\." "a.b" == ["a" [] "b"]"#,
        r#"builtins.split "(\\+)" "a+b" == ["a" ["+"] "b"]"#,
        r#"builtins.split "-" "a" == ["a"]"#,
        r#"builtins.split "-" "" == [""]"#,
        r#"builtins.isFunction (builtins.split (throw "unused"))"#,
    ] {
        assert_eq!(evaluate(source), Ok(Value::Bool(true)), "{source}");
    }
}

#[test]
fn split_checks_pattern_before_text_and_charges_per_match() {
    for re in [
        "", ".*", "(a|ab)", "^x", "x$", "[a-z]", "()", "(x)(y)", "a{1,2}", r"\\-", r"\\d",
    ] {
        assert!(
            matches!(
                evaluate(&format!(r#"builtins.split "{re}" (throw "unused")"#)),
                Err(Error::Unsupported(_))
            ),
            "{re}"
        );
    }
    for source in [
        r#"builtins.split 1 (throw "unused")"#,
        r#"builtins.split "-" 1"#,
    ] {
        assert!(matches!(evaluate(source), Err(Error::Type(_))));
    }
    assert_eq!(
        evaluate(&format!(
            r#"builtins.length (builtins.split "(a)" "{}")"#,
            "a".repeat(35000)
        )),
        Err(Error::Limit)
    );
}
