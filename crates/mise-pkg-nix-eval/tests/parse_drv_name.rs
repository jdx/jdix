use mise_pkg_nix_eval::{Error, Value, evaluate};

#[test]
fn splits_at_the_first_hyphen_followed_by_a_non_letter_byte() {
    // Observed with Nix 2.36.0. The version is an opaque suffix.
    for (input, name, version) in [
        ("", "", ""),
        ("foo-", "foo-", ""),
        ("Foo-RC1", "Foo-RC1", ""),
        ("foo-bar-001.2-rc3", "foo-bar", "001.2-rc3"),
        ("-1", "", "1"),
        ("pkg--beta", "pkg", "-beta"),
        ("pkg-.rev", "pkg", ".rev"),
        ("λ-ü-7", "λ", "ü-7"),
        ("pkg-2024.04-nightly.drv", "pkg", "2024.04-nightly.drv"),
    ] {
        let expected = Value::Attrs(
            [
                ("name".into(), Value::String(name.into())),
                ("version".into(), Value::String(version.into())),
            ]
            .into(),
        );
        for builtin in ["builtins.parseDrvName", "__parseDrvName"] {
            let expr = format!(r#"{builtin} "{input}""#);
            assert_eq!(evaluate(&expr), Ok(expected.clone()), "{expr}");
        }
    }
}

#[test]
fn requires_a_string_and_meters_repeated_parsing() {
    assert!(matches!(
        evaluate(r#"builtins.parseDrvName { __toString = _: "pkg-2"; }"#),
        Err(Error::Type(_))
    ));
    assert_eq!(
        evaluate(r#"builtins.parseDrvName (throw "stop")"#),
        Err(Error::Throw("stop".into()))
    );
    let expr = format!(
        r#"let s = "{}-2"; in builtins.all (_: (builtins.parseDrvName s).version == "2")
            (builtins.genList (i: i) 100)"#,
        "a".repeat(100_000)
    );
    assert_eq!(evaluate(&expr), Err(Error::Limit));
}
