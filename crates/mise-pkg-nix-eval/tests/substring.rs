use mise_pkg_nix_eval::{Error, Value, evaluate};

#[test]
fn substring_counts_bytes_and_clamps_to_the_end() {
    for (source, result) in [
        (r#"builtins.substring 1 2 "aλb""#, "λ"),
        (r#"__substring 2 1 "λb""#, "b"),
        (r#"builtins.substring 1 0 "λ""#, ""),
        (r#"builtins.substring 1 (-5) "abc""#, "bc"),
        (r#"builtins.substring 4294967296 1 "abc""#, ""),
        (r#"builtins.substring 1 9223372036854775807 "abc""#, "bc"),
        (r#"builtins.substring 1 2 { outPath = "abc"; }"#, "bc"),
        (r#"builtins.substring 1 2 { __toString = _: "abc"; }"#, "bc"),
    ] {
        assert_eq!(
            evaluate(source),
            Ok(Value::String(result.into())),
            "{source}"
        );
    }
    for source in [
        r#"builtins.substring 0 1 "λ""#,
        r#"builtins.substring 1 2 "λb""#,
    ] {
        assert_eq!(
            evaluate(source),
            Err(Error::Unsupported("non-UTF-8 substring"))
        );
    }
}

#[test]
fn substring_delays_arguments_then_checks_them_in_order() {
    assert_eq!(
        evaluate(r#"builtins.isFunction (builtins.substring (throw "start") (throw "length"))"#),
        Ok(Value::Bool(true))
    );
    for source in [
        r#"builtins.substring (-1) (throw "length") (throw "text")"#,
        r#"builtins.substring false 1 "abc""#,
        r#"builtins.substring 0 null (throw "text")"#,
        r#"builtins.substring 0 0 2"#,
    ] {
        assert!(matches!(evaluate(source), Err(Error::Type(_))), "{source}");
    }
    for source in [
        r#"builtins.substring (throw "first") (throw "length") (throw "text")"#,
        r#"builtins.substring 1 (throw "first") (throw "text")"#,
        r#"builtins.substring 1 0 (throw "first")"#,
    ] {
        assert_eq!(
            evaluate(source),
            Err(Error::Throw("first".into())),
            "{source}"
        );
    }
}
