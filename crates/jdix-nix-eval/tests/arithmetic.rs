use jdix_nix_eval::{Error, Value, evaluate};

#[test]
fn arithmetic_obeys_precedence_and_left_association() {
    for (source, result) in [
        ("2+3*4+5", 19),
        ("(2+3)*4", 20),
        ("1-2", -1),
        ("2 - -4", 6),
        ("-7 / 2", -3),
        ("7 / -2", -3),
        ("10 * 3 / 4 * 2", 14),
        ("7/ (1+2)", 2),
        ("1 /* comment */ * 2", 2),
        ("let f = n: n + 2; in 2 * f 3", 10),
        ("let x = 8; in x - 2 * 3", 2),
        ("let a = 23; b = 7; in a - b * (a / b)", 2),
        ("if 3 * 2 - 1 < 6 then 1 else 0", 1),
    ] {
        assert_eq!(evaluate(source), Ok(Value::Int(result)), "{source}");
    }
    assert_eq!(evaluate("let x-2 = 9; in x-2"), Ok(Value::Int(9)));
    for path in ["7/2", "7/-2", "7 /2", "(7)/2", "7 /etc/passwd"] {
        assert!(
            matches!(evaluate(path), Err(Error::Unsupported(_))),
            "{path}"
        );
    }
}

#[test]
fn arithmetic_checks_types_overflow_and_force_order() {
    for expr in [
        "9223372036854775807 * 2",
        "-9223372036854775807 - 2",
        r#"(builtins.fromJSON "-9223372036854775808") / -1"#,
    ] {
        assert_eq!(evaluate(expr), Err(Error::Overflow), "{expr}");
    }
    for expr in ["1 / 0", "false / 0", r#"1 / (builtins.fromJSON "-0.0")"#] {
        assert_eq!(evaluate(expr), Err(Error::DivisionByZero), "{expr}");
    }
    for op in ["-", "*", "/"] {
        assert!(matches!(
            evaluate(&format!("true {op} 1")),
            Err(Error::Type(_))
        ));
        assert_eq!(
            evaluate(&format!(r#"(throw "left") {op} (throw "right")"#)),
            Err(Error::Throw("left".into()))
        );
        assert_eq!(
            evaluate(&format!("if true then 1 else 0 {op} missing")),
            Err(Error::Undefined("missing".into()))
        );
    }
    assert_eq!(evaluate("if true then 1 else 1 / 0"), Ok(Value::Int(1)));
}

#[test]
fn arithmetic_promotes_mixed_operands_and_rejects_non_finite_results() {
    for expr in [
        r#"(builtins.fromJSON "1.25") * 4 == 5"#,
        r#"((builtins.fromJSON "1.25") - 0) / 2 == builtins.fromJSON "0.625""#,
        r#"builtins.floor (2 * (builtins.fromJSON "1.75")) == 3"#,
        r#"builtins.toString (0 * (builtins.fromJSON "-1.25")) == "-0.000000""#,
    ] {
        assert_eq!(evaluate(expr), Ok(Value::Bool(true)), "{expr}");
    }
    assert!(matches!(
        evaluate(r#"builtins.fromJSON "1e308" * 2"#),
        Err(Error::Unsupported("non-finite arithmetic result"))
    ));
}

#[test]
fn long_mixed_chains_stay_flat() {
    assert_eq!(
        evaluate(&format!("1{}", " * 2 / 2".repeat(4096))),
        Ok(Value::Int(1))
    );
    assert_eq!(
        evaluate(&format!("1{}", " - 1 + 1".repeat(4096))),
        Ok(Value::Int(1))
    );
}

#[test]
fn unary_minus_binds_to_applications_and_selections() {
    for (source, result) in [
        ("--2", 2),
        ("- - (3+4)", 7),
        ("let f = n: n+1; in -f 3 * 2 + 1", -7),
        ("let s = { x = 3; }; in -s.x", -3),
        ("-{}.missing or 4", -4),
        ("let n = 4; in 2 - -n", 6),
        (r#"if true then 1 else -throw "unused""#, 1),
    ] {
        assert_eq!(evaluate(source), Ok(Value::Int(result)), "{source}");
    }
    for source in ["-{} ? x", "-!false", "-3 4"] {
        assert!(matches!(evaluate(source), Err(Error::Type(_))), "{source}");
    }
    assert_eq!(
        evaluate(r#"-throw "fail""#),
        Err(Error::Throw("fail".into()))
    );
}

#[test]
fn unary_minus_uses_bounded_checked_subtraction() {
    for source in [
        "-9223372036854775808",
        r#"-(builtins.fromJSON "-9223372036854775808")"#,
    ] {
        assert_eq!(evaluate(source), Err(Error::Overflow), "{source}");
    }
    for (number, result) in [
        ("0.0", "0.000000"),
        ("-0.0", "0.000000"),
        ("1.25", "-1.250000"),
    ] {
        let source = format!(r#"builtins.toString (- (builtins.fromJSON "{number}"))"#);
        assert_eq!(evaluate(&source), Ok(Value::String(result.into())));
    }
    assert_eq!(
        evaluate(&format!("{}1", "-".repeat(4096))),
        Err(Error::Limit)
    );
}

#[test]
fn curried_division_matches_checked_division() {
    for (a, b, expected) in [
        ("7", "-3", Ok(Value::Int(-2))),
        ("-1", "3", Ok(Value::Int(0))),
        ("false", "0", Err(Error::DivisionByZero)),
        (
            "1",
            r#"builtins.fromJSON "-0.0""#,
            Err(Error::DivisionByZero),
        ),
        (
            r#"builtins.fromJSON "-9223372036854775808""#,
            "-1",
            Err(Error::Overflow),
        ),
        (
            r#"throw "left""#,
            r#"throw "right""#,
            Err(Error::Throw("left".into())),
        ),
        (
            "true",
            r#"throw "right""#,
            Err(Error::Throw("right".into())),
        ),
    ] {
        for expr in [
            format!("builtins.div ({a}) ({b})"),
            format!("({a}) / ({b})"),
        ] {
            assert_eq!(evaluate(&expr), expected, "{expr}");
        }
    }
    assert!(matches!(
        evaluate("builtins.div 1 null"),
        Err(Error::Type(_))
    ));
    for expr in [
        r#"builtins.isFunction (builtins.div (throw "unused"))"#,
        r#"map (builtins.div (-7)) [2 3] == [(-3) (-2)]"#,
        r#"builtins.div (builtins.fromJSON "2.5") 2 == builtins.fromJSON "1.25""#,
        r#"__div 1 (builtins.fromJSON "0.25") == 4"#,
    ] {
        assert_eq!(evaluate(expr), Ok(Value::Bool(true)), "{expr}");
    }
}

#[test]
fn decimal_literals_follow_nix_2_36_token_boundaries() {
    for (number, expected) in [
        (".1", "0.100000"),
        ("1.", "1.000000"),
        ("0.0", "0.000000"),
        ("1.e2", "100.000000"),
        (".5e1", "5.000000"),
        ("1.5E-03", "0.001500"),
        ("1.2e+4", "12000.000000"),
        ("2.2250738585072014e-308", "0.000000"),
        ("0.0e500", "0.000000"),
        ("-0.0", "0.000000"),
        ("1.0 / 2.0", "0.500000"),
    ] {
        assert_eq!(
            evaluate(&format!("toString ({number})")),
            Ok(Value::String(expected.into())),
            "{number}"
        );
    }
    for expr in [
        "builtins.isFloat .7",
        "builtins.length [ 01.1 ] == 2",
        "builtins.length [ 00.0 ] == 2",
        "1.0 == 1",
        "(0.5 + 1.25) * 4 == 7",
        "if true then true else 0.0",
    ] {
        assert_eq!(evaluate(expr), Ok(Value::Bool(true)), "{expr}");
    }
    for invalid in ["0.", "1e2", "1.2e", "1.2E+", "0.e2", "1.0/2.0"] {
        assert!(
            evaluate(&format!("toString ({invalid})")).is_err(),
            "{invalid}"
        );
    }
}

#[test]
fn decimal_limits_apply_during_parsing_even_for_lazy_fields() {
    for number in ["1.23e400", "1.23e-400", "0.1e-320"] {
        assert_eq!(
            evaluate(&format!("let unused = {number}; in 1")),
            Err(Error::Unsupported("out-of-range floating-point literal")),
            "{number}"
        );
    }
    let zeros = "0".repeat(1022);
    assert_eq!(
        evaluate(&format!("builtins.isFloat 1.{zeros}")),
        Ok(Value::Bool(true))
    );
    assert_eq!(
        evaluate(&format!("builtins.isFloat 1.{zeros}0")),
        Err(Error::Limit)
    );
    assert_eq!(
        evaluate("0.5"),
        Err(Error::Unsupported("float in plain data"))
    );
}

#[test]
fn numeric_builtins_are_curried_and_never_concatenate() {
    for source in [
        r#"builtins.foldl' builtins.add 0 [1 2 3] == 6"#,
        r#"map (builtins.sub 10) [2 3] == [8 7]"#,
        r#"builtins.mul (builtins.fromJSON "2.5") 2 == 5"#,
        r#"__add 1 (__sub 5 (__mul 2 3)) == 0"#,
        r#"builtins.isFunction (builtins.add (throw "unused"))"#,
    ] {
        assert_eq!(evaluate(source), Ok(Value::Bool(true)), "{source}");
    }
    assert!(matches!(
        evaluate(r#"builtins.add "x" "y""#),
        Err(Error::Type(_))
    ));
    assert_eq!(
        evaluate(r#"builtins.add null (throw "right")"#),
        Err(Error::Throw("right".into()))
    );
    for expr in [
        "builtins.add 9223372036854775807 1",
        "builtins.sub (-9223372036854775807 - 1) 1",
        "builtins.mul 9223372036854775807 2",
    ] {
        assert_eq!(evaluate(expr), Err(Error::Overflow), "{expr}");
    }
}

#[test]
fn bitwise_builtins_are_curried_two_complement_integer_operations() {
    for source in [
        "builtins.bitAnd 12 10 == 8",
        "builtins.bitOr 12 10 == 14",
        "builtins.bitXor 5 3 == 6",
        "builtins.bitXor (-1) 5 == -6",
        "builtins.bitAnd (-9223372036854775807 - 1) (-1) == -9223372036854775807 - 1",
        "builtins.bitOr (-9223372036854775807 - 1) 9223372036854775807 == -1",
        "builtins.foldl' builtins.bitXor 0 [1 2 4] == 7",
        "map (builtins.bitAnd 6) [3 5] == [2 4]",
        "__bitXor 1 3 == 2",
        r#"builtins.isFunction (builtins.bitAnd (throw "unused"))"#,
    ] {
        assert_eq!(evaluate(source), Ok(Value::Bool(true)), "{source}");
    }
    assert_eq!(
        evaluate(r#"builtins.bitOr (throw "left") (throw "right")"#),
        Err(Error::Throw("left".into()))
    );
    for expr in [
        "builtins.bitAnd 1.0 1",
        "builtins.bitOr 1 1.0",
        r#"builtins.bitXor "1" 1"#,
        r#"builtins.bitAnd null (throw "right")"#,
    ] {
        assert!(matches!(evaluate(expr), Err(Error::Type(_))), "{expr}");
    }
}

#[test]
fn builtin_add_preserves_negative_zero_while_infix_add_starts_at_positive_zero() {
    // Unary minus subtracts from positive zero, while multiplication,
    // division, subtraction of +0.0, and builtins.add preserve -0.0 in JSON.
    let source = r#"let z = builtins.fromJSON "-0.0"; in
        builtins.toJSON (builtins.add z z) == "-0.0"
        && builtins.toJSON (__add z z) == "-0.0"
        && builtins.toJSON (builtins.add z 0) == "0.0"
        && builtins.toJSON (z + z) == "0.0"
        && builtins.toJSON (-0.0) == "0.0"
        && builtins.toJSON (-z) == "0.0"
        && builtins.toJSON (0 * (-1.25)) == "-0.0"
        && builtins.toJSON (z * 1.0) == "-0.0"
        && builtins.toJSON (0.0 / (-2.0)) == "-0.0"
        && builtins.toJSON (z - 0.0) == "-0.0""#;
    assert_eq!(evaluate(source), Ok(Value::Bool(true)));
}
