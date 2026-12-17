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
fn plain_numeric_results_must_be_signed_integers() {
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
    assert_eq!(evaluate(unused), Ok(Value::Int(1)));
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

#[test]
fn float_equality_promotes_only_mixed_pairs() {
    let expr = r#"let a = 9007199254740993; b = 9007199254740992;
        f = builtins.fromJSON "9007199254740993.0";
        in a != b && a == f && f == b && [ f ] == [ a ]
           && builtins.isFloat f && !(builtins.isInt f)
           && builtins.typeOf f == "float"
           && toString f == "9007199254740992.000000""#;
    assert_eq!(evaluate(expr), Ok(Value::Bool(true)));
}

#[test]
fn floating_sums_and_coercion_are_bounded() {
    let expr = r#"let z = builtins.fromJSON "-0.0"; n = builtins.fromJSON "1.25";
        in toString [ z (z + z) (n + 2) (1 + n) ]"#;
    assert_eq!(
        evaluate(expr),
        Ok(Value::String("-0.000000 0.000000 3.250000 2.250000".into()))
    );
    for expr in [
        r#"builtins.concatStringsSep "," [ (builtins.fromJSON "1.25") ]"#,
        r#"builtins.elemAt [ 0 ] (builtins.fromJSON "0.0")"#,
    ] {
        assert!(matches!(evaluate(expr), Err(Error::Type(_))));
    }
    assert_eq!(
        evaluate(r#"let n = builtins.fromJSON "1e308"; in toString (n + n)"#),
        Err(Error::Unsupported("non-finite sum"))
    );
    assert_eq!(
        evaluate(r#"toString (builtins.fromJSON "-1e-400")"#),
        Ok(Value::String("-0.000000".into()))
    );
}

#[test]
fn only_recipe_argument_lists_coerce_floats() {
    let source = r#"{
        outputs = { self }: {
            packages.x86_64-linux.default = builtins.derivation {
                name = "finite";
                builder = "/bin/echo";
                system = "x86_64-linux";
                args = builtins.fromJSON "[0.0,-0.0,[1.25,1e2],2.3456785]";
            };
        };
    }"#;
    let lock = include_str!("fixtures/locked/flake.lock");
    let plan = |text: &str| plan_locked_package(text, lock, "x86_64-linux", "default");
    assert_eq!(
        plan(source).unwrap().args,
        ["0.000000", "-0.000000", "1.250000 100.000000", "2.345678"]
    );
    for text in [
        r#""finite""#,
        r#""/bin/echo""#,
        r#""x86_64-linux""#,
        r#"builtins.fromJSON "[0.0,-0.0,[1.25,1e2],2.3456785]""#,
    ] {
        assert!(plan(&source.replace(text, r#"builtins.fromJSON "1.5""#)).is_err());
    }
    assert!(decode(r#"{"args":[1.25]}"#).is_err());
}

#[test]
fn rounds_manifest_settings_without_saturating_or_losing_integer_precision() {
    let source = r#"let config = builtins.fromJSON ''{"jobs":2.75,"memory":255.4,"offset":-1.25}'';
        in toString [ (builtins.floor config.jobs) (builtins.ceil config.memory)
            (builtins.ceil config.offset) (builtins.floor config.offset) ]"#;
    assert_eq!(evaluate(source), Ok(Value::String("2 256 -1 -2".into())));
    for op in ["floor", "ceil"] {
        let round = |n: &str| evaluate(&format!(r#"builtins.{op} (builtins.fromJSON "{n}")"#));
        for n in [i64::MIN, 9007199254740994, 9223372036854774784] {
            assert_eq!(round(&n.to_string()), Ok(Value::Int(n)));
        }
        for n in [i64::MAX, i64::MIN + 1, 9007199254740993] {
            assert!(matches!(round(&n.to_string()), Err(Error::Unsupported(_))));
        }
        assert_eq!(round("-9223372036854775808.0"), Ok(Value::Int(i64::MIN)));
        for n in ["9223372036854775808.0", "1e99", "-1e99"] {
            assert_eq!(round(n), Err(Error::Overflow));
        }
        assert!(matches!(round("null"), Err(Error::Type(_))));
    }
}

#[test]
fn accepts_one_initial_bom_and_counts_it_towards_the_document_limit() {
    const BOM: char = '\u{feff}';
    assert_eq!(decode(&format!("{BOM}123")), Ok(Value::Int(123)));
    assert_eq!(decode(&format!("{BOM}-0")), Ok(Value::Int(0)));
    assert_eq!(
        decode(&format!(r#""{BOM}""#)),
        Ok(Value::String(BOM.into()))
    );
    // Use double quotes so Nix indented strings cannot strip leading spaces.
    for doc in [
        format!(" {BOM}1"),
        format!("{BOM}{BOM}1"),
        format!("[{BOM}1]"),
        format!("1{BOM}"),
        BOM.to_string(),
    ] {
        assert!(matches!(
            evaluate(&format!(r#"builtins.fromJSON "{doc}""#)),
            Err(Error::Type(_))
        ));
    }
    let padding = " ".repeat((1 << 19) - 1);
    let padded = |prefix: &str| {
        evaluate(&format!(
            r#"let s = "{padding}"; in builtins.fromJSON ("{prefix}" + s + s + "1")"#
        ))
    };
    assert_eq!(padded(""), Ok(Value::Int(1)));
    assert_eq!(padded(&BOM.to_string()), Err(Error::Limit));
}
