use mise_pkg_nix_eval::{Error, Value, evaluate};

#[test]
fn splits_runs_without_parsing_or_rewriting_them() {
    for (version, expected) in [
        ("..-.-", vec![]),
        (
            "v2.03-rc4+build.00",
            vec!["v", "2", "03", "rc", "4", "+build", "00"],
        ),
        ("π３-1_2..3 ", vec!["π３", "1", "_", "2", "3", " "]),
        ("1.0\n", vec!["1", "0", "\n"]),
    ] {
        assert_eq!(
            evaluate(&format!(r#"builtins.splitVersion "{version}""#)),
            Ok(Value::List(
                expected
                    .into_iter()
                    .map(|s| Value::String(s.to_owned()))
                    .collect()
            ))
        );
    }
}

#[test]
fn requires_a_string_and_charges_even_when_only_length_is_demanded() {
    assert!(matches!(
        evaluate(r#"builtins.splitVersion { __toString = _: "v1"; }"#),
        Err(Error::Type(_))
    ));
    assert_eq!(
        evaluate(r#"builtins.splitVersion (throw "stop")"#),
        Err(Error::Throw("stop".into()))
    );
    let source = format!(
        r#"builtins.length (builtins.splitVersion "{}")"#,
        "a1".repeat(33_000)
    );
    assert_eq!(evaluate(&source), Err(Error::Limit));
}
