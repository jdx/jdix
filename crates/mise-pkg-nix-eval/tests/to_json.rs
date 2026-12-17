use mise_pkg_nix_eval::{Error, Value, evaluate};

#[test]
fn encodes_compact_json_in_attribute_name_order() {
    // Cross-checked with Nix 2.36.0. Even the evaluation order of values
    // follows the attribute names, independent of source order.
    let expr = r#"builtins.toJSON (let a = { z = true; v = 2; };
        in a // { "Ω" = [ null false (-2) ]; a = "hello"; b = {}; })"#;
    assert_eq!(
        evaluate(expr),
        Ok(Value::String(
            r#"{"a":"hello","b":{},"v":2,"z":true,"Ω":[null,false,-2]}"#.into()
        ))
    );
    assert_eq!(
        evaluate(r#"builtins.toJSON { x = throw "x"; a = throw "a"; }"#),
        Err(Error::Throw("a".into()))
    );
    assert_eq!(
        evaluate(r#"__toJSON [ "a\nb" "\"\\" "λ" [] ]"#),
        Ok(Value::String(r#"["a\nb","\"\\","λ",[]]"#.into()))
    );
}

#[test]
fn hooks_take_precedence_over_typed_out_paths() {
    assert_eq!(
        evaluate(
            r#"builtins.toJSON [
            { __toString = self: { outPath = self.name; }; name = "json"; outPath = throw "unused"; }
            { outPath = { nested = 0; }; unused = throw "unused"; }
        ]"#
        ),
        Ok(Value::String(r#"["json",{"nested":0}]"#.into()))
    );
    for expr in [
        "builtins.toJSON (x: x)",
        "builtins.toJSON { __toString = _: 2; }",
        "builtins.toJSON { __toString = _: [1]; }",
    ] {
        assert!(matches!(evaluate(expr), Err(Error::Type(_))), "{expr}");
    }
    assert_eq!(
        evaluate(r#"builtins.toJSON (builtins.fromJSON "1e23")"#),
        Err(Error::Unsupported("JSON float formatting"))
    );
}

#[test]
fn fixed_decimals_keep_float_spelling_and_signed_zero() {
    let expr = r#"builtins.toJSON {
        a = [ 0.0 (builtins.fromJSON "-0.0") 0.5 0.69 0.75 4.9 52.3 ];
        b = [ 9999999999999.99 (-99999999999999.9) 999999999999999.0 ];
    }"#;
    assert_eq!(
        evaluate(expr),
        Ok(Value::String(
            r#"{"a":[0.0,-0.0,0.5,0.69,0.75,4.9,52.3],"b":[9999999999999.99,-99999999999999.9,999999999999999.0]}"#.into()
        ))
    );
}

#[test]
fn refuses_ambiguous_floats_instead_of_rounding_them_for_json() {
    // For example, Nix 2.36 spells the third value -0.07756299999999999.
    for number in [
        "0.001",
        "0.30000000000000004",
        "-0.077563",
        "10000000000000.01",
        "100000000000000.1",
        "1e15",
        "1e-5",
    ] {
        let expr = format!(r#"__toJSON {{ x = builtins.fromJSON "{number}"; }}"#);
        assert_eq!(
            evaluate(&expr),
            Err(Error::Unsupported("JSON float formatting")),
            "{number}"
        );
    }
}

#[test]
fn encoding_obeys_data_depth_and_work_limits() {
    for expr in [
        "let a = [a]; in builtins.toJSON a",
        "let a = { outPath = a; }; in builtins.toJSON a",
        r#"let s = builtins.concatStringsSep "" (builtins.genList (_: "0123456789") 1000);
           in builtins.toJSON (builtins.genList (_: s) 100)"#,
    ] {
        assert_eq!(evaluate(expr), Err(Error::Limit), "{expr}");
    }
}
