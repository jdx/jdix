use mise_pkg_nix_eval::{Error, Value, evaluate};

#[test]
fn hashes_string_bytes_using_nix_algorithm_names() {
    for (algorithm, expected) in [
        ("md5", "900150983cd24fb0d6963f7d28e17f72"),
        ("sha1", "a9993e364706816aba3e25717850c26c9cd0d89d"),
        (
            "sha256",
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        ),
        (
            "sha512",
            concat!(
                "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a",
                "2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
            ),
        ),
    ] {
        let expr = format!(r#"builtins.hashString "{algorithm}" "abc""#);
        assert_eq!(evaluate(&expr), Ok(Value::String(expected.into())));
    }
    assert_eq!(
        evaluate(r#"__hashString "md5" """#),
        Ok(Value::String("d41d8cd98f00b204e9800998ecf8427e".into()))
    );
}

#[test]
fn hash_string_checks_the_algorithm_before_the_input_and_does_not_coerce() {
    assert_eq!(
        evaluate(r#"builtins.isFunction (builtins.hashString (throw "unused"))"#),
        Ok(Value::Bool(true))
    );
    for algo in ["SHA256", "blake3", "sha224", "unknown"] {
        let expr = format!(r#"builtins.hashString "{algo}" (throw "unused")"#);
        assert!(matches!(evaluate(&expr), Err(Error::Unsupported(_))));
    }
    for expr in [
        r#"builtins.hashString 1 "a""#,
        r#"builtins.hashString "sha256" { __toString = _: "abc"; }"#,
    ] {
        assert!(matches!(evaluate(expr), Err(Error::Type(_))));
    }
}
