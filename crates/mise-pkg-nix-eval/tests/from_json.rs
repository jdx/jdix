use mise_pkg_nix_eval::{Error, Value, evaluate, plan_locked_package};

fn decode(json: &str) -> Result<Value, Error> {
    evaluate(&format!("builtins.fromJSON ''{json}''"))
}

#[test]
fn decodes_plain_data_with_owned_names_and_inert_strings() {
    let source = r#"{"x":1,"\u0078":[null,true,false,-7,{},[]],"":"\ud83d\udee0","λ":"\u0024\u007bbuiltins.abort\u007d"}"#;
    assert_eq!(
        decode(source),
        Ok(Value::Attrs(
            [
                ("".into(), Value::String("🛠".into())),
                (
                    "x".into(),
                    Value::List(vec![
                        Value::Null,
                        Value::Bool(true),
                        Value::Bool(false),
                        Value::Int(-7),
                        Value::Attrs(Default::default()),
                        Value::List(vec![])
                    ])
                ),
                ("λ".into(), Value::String("${builtins.abort}".into())),
            ]
            .into()
        ))
    );
    let dynamic = r#"let decode = builtins.fromJSON; in (decode ("{" + "\"k\":2}")).k"#;
    assert_eq!(evaluate(dynamic), Ok(Value::Int(2)));
}

#[test]
fn numbers_must_fit_the_evaluators_integer_model() {
    for number in [i64::MIN, 0, i64::MAX] {
        assert_eq!(decode(&number.to_string()), Ok(Value::Int(number)));
    }
    assert_eq!(decode("9223372036854775808"), Err(Error::Overflow));
    for number in [
        "-0.0",
        "1.25",
        "1e2",
        "-9223372036854775809",
        "18446744073709551616",
    ] {
        assert!(
            matches!(decode(number), Err(Error::Unsupported(_))),
            "{number}"
        );
    }
    assert!(matches!(
        decode(r#"{"$serde_json::private::Number":"3.14"}"#),
        Err(Error::Unsupported(_))
    ));
}

#[test]
fn checks_the_entire_document_even_for_overwritten_and_unused_values() {
    for text in [
        "[1,]",
        "true false",
        "01",
        "{",
        "null trailing",
        r#""\ud800""#,
        r#"{"a":1,"b":invalid}"#,
    ] {
        assert!(matches!(decode(text), Err(Error::Type(_))), "{text}");
    }
    for text in [r#"{"\u0000":0}"#, r#"{"x":"\u0000","x":"ok"}"#] {
        assert!(matches!(decode(text), Err(Error::Unsupported(_))), "{text}");
    }
    assert_eq!(
        decode(r#"{"x":9223372036854775808,"x":1}"#),
        Err(Error::Overflow)
    );
    let unused = r#"(builtins.fromJSON ''{"ok":1,"bad":2.5}'').ok"#;
    assert!(matches!(evaluate(unused), Err(Error::Unsupported(_))));
    assert_eq!(
        evaluate(r#"builtins.fromJSON (throw "input")"#),
        Err(Error::Throw("input".into()))
    );
    assert_eq!(
        evaluate(r#"if false then builtins.fromJSON "?" else 7"#),
        Ok(Value::Int(7))
    );
    assert!(matches!(
        evaluate(r#"builtins.fromJSON { __toString = _: "42"; }"#),
        Err(Error::Type(_))
    ));
}

#[test]
fn enforces_data_depth_and_shared_work_before_retaining_large_trees() {
    let nested = |n| format!("{}1{}", "[".repeat(n), "]".repeat(n));
    assert!(decode(&nested(63)).is_ok());
    for n in [64, 5000] {
        assert_eq!(decode(&nested(n)), Err(Error::Limit));
    }
    let many = format!("[{}1]", "1,".repeat(70_000));
    assert_eq!(decode(&many), Err(Error::Limit));
    let repeated = format!(r#"{{{}"k":1}}"#, r#""k":0,"#.repeat(40_000));
    assert_eq!(decode(&repeated), Err(Error::Limit));
    let source = format!(
        r#"let s = ''[{}1]''; in builtins.all (_: builtins.isList (builtins.fromJSON s)) [ 1 2 3 4 ]"#,
        "1,".repeat(20_000)
    );
    assert_eq!(evaluate(&source), Err(Error::Limit));
    let too_long = format!(
        r#"let s = "{}"; in builtins.fromJSON (s + s + "1")"#,
        " ".repeat(1 << 19)
    );
    assert_eq!(evaluate(&too_long), Err(Error::Limit));
}

#[test]
fn manifest_packages_match_stock_derivations() {
    let source = include_str!("fixtures/manifest/flake.nix");
    let lock = include_str!("fixtures/locked/flake.lock");
    for (system, package, name, args) in [
        ("x86_64-linux", "search", "search-1.2", vec!["--fast"]),
        ("x86_64-linux", "index", "index-2", vec![]),
        ("aarch64-darwin", "search", "search-1.2", vec!["--portable"]),
        (
            "aarch64-darwin",
            "render",
            "render-3",
            vec!["--color", "auto"],
        ),
    ] {
        let plan = plan_locked_package(source, lock, system, package).unwrap();
        assert_eq!(plan.system, system);
        assert_eq!(plan.name, name);
        assert_eq!(plan.args, args);
        assert_eq!(plan.builder, "/bin/echo");
    }
}

#[test]
fn negative_integer_zero_is_distinct_from_strings_floats_and_exponents() {
    assert_eq!(decode("-0"), Ok(Value::Int(0)));
    assert_eq!(decode(" -0 "), Ok(Value::Int(0)));
    assert_eq!(
        decode(r#"{"-0":"-0","λ":[-0,0, -0],"b":-0}"#),
        decode(r#"{"-0":"-0","λ":[0,0,0],"b":0}"#)
    );
    assert_eq!(
        decode(r#"["a\"-0","-0","-0.0","\\",-0]"#),
        Ok(Value::List(vec![
            Value::String("a\"-0".into()),
            Value::String("-0".into()),
            Value::String("-0.0".into()),
            Value::String("\\".into()),
            Value::Int(0)
        ]))
    );
    for number in ["-0.0", "-0e0", "-0E2", "1e-0", "-1e-400"] {
        assert!(
            matches!(decode(number), Err(Error::Unsupported(_))),
            "{number}"
        );
    }
    for invalid in ["1-0", "-01", "--0", "[-0-0]", "[-0,]", "-0 0"] {
        assert!(decode(invalid).is_err(), "{invalid}");
    }
}
