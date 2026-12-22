use jdix_nix_eval::{Error, Value, evaluate};

#[test]
fn sequencing_is_curried_and_returns_the_second_argument_lazily() {
    for op in ["builtins.seq", "builtins.deepSeq", "__seq", "__deepSeq"] {
        let run = |expr: &str| evaluate(&expr.replace("OP", op));
        assert_eq!(
            run(r#"builtins.isFunction (OP (throw "lazy"))"#),
            Ok(Value::Bool(true))
        );
        assert_eq!(
            run(r#"OP (throw "first") (throw "second")"#),
            Err(Error::Throw("first".into()))
        );
        assert_eq!(
            run(r#"(OP (x: throw "body") { x = 3; y = throw "skip"; }).x"#),
            Ok(Value::Int(3))
        );
        assert_eq!(run("let x = x; in OP x 1"), Err(Error::Recursion));
    }
}

// Checked against Nix 2.36.0, which prints each message to stderr as well.
#[test]
fn trace_evaluates_the_outer_message_and_returns_the_body_lazily() {
    for op in ["builtins.trace", "__trace"] {
        let run = |expr: &str| evaluate(&expr.replace("OP", op));
        for expr in [
            r#"OP "message" 42"#,
            // Unlike `warn`, any value is a message and nested values stay lazy.
            r#"OP { a = throw "lazy"; outPath = throw "lazy"; } 42"#,
            r#"OP [ 1 (throw "lazy") ] 42"#,
            r#"OP { type = "derivation"; drvPath = throw "lazy"; } 42"#,
            "OP (x: x) 42",
            "OP null 42",
            r#"(OP "message" { a = 42; b = throw "later"; }).a"#,
            r#"if builtins.typeOf (OP (throw "partial")) == "lambda" then 42 else 0"#,
            r#"if (builtins.tryEval (OP (throw "caught") 1)).success then 0 else 42"#,
        ] {
            assert_eq!(run(expr), Ok(Value::Int(42)), "{op}: {expr}");
        }
        assert_eq!(
            run(r#"OP (throw "first") (throw "body")"#),
            Err(Error::Throw("first".into()))
        );
        assert_eq!(
            run(r#"OP "message" (throw "body")"#),
            Err(Error::Throw("body".into()))
        );
        assert_eq!(
            run(r#"builtins.tryEval (OP (abort "first") 42)"#),
            Err(Error::Abort("first".into()))
        );
        assert_eq!(run("let x = OP x 1; in x"), Err(Error::Recursion));
    }
}

#[test]
fn deep_seq_demands_fields_in_identifier_order_and_lists_in_order() {
    let fields = r#"{ zulu = throw "Z"; alpha = throw "A"; }"#;
    assert_eq!(
        evaluate(&format!("builtins.seq {fields} 1")),
        Ok(Value::Int(1))
    );
    for (prefix, expected) in [("", "Z"), ("let alpha = 0; in ", "A")] {
        let expr = format!("{prefix}builtins.deepSeq [ {fields} (throw \"later\") ] 1");
        assert_eq!(evaluate(&expr), Err(Error::Throw(expected.into())));
    }
    assert_eq!(
        evaluate(r#"builtins.deepSeq (map (x: throw "mapped") [1]) 2"#),
        Err(Error::Throw("mapped".into()))
    );
}

#[test]
fn deep_seq_tracks_shared_containers_and_does_not_hide_errors_after_cycles() {
    for expr in [
        "let x = [ y ]; y = { back = x; }; in builtins.deepSeq x 1",
        "let x = builtins.foldl' (a: _: [ a a ]) [] (builtins.genList (x: x) 32); in builtins.deepSeq x 1",
    ] {
        assert_eq!(evaluate(expr), Ok(Value::Int(1)), "{expr}");
    }
    assert_eq!(
        evaluate(r#"let x = [ x (throw "later") ]; in builtins.deepSeq x 1"#),
        Err(Error::Throw("later".into()))
    );
    assert_eq!(
        evaluate("builtins.deepSeq (rec { x = x; }) 1"),
        Err(Error::Recursion)
    );
}

#[test]
fn deep_seq_limits_traversal_depth_and_repeated_work() {
    for expr in [
        "builtins.deepSeq (builtins.foldl' (a: _: [ a ]) [] (builtins.genList (x: x) 150)) 1",
        "let xs = builtins.genList (x: x) 1024; in map (_: builtins.deepSeq xs 1) xs",
    ] {
        assert_eq!(evaluate(expr), Err(Error::Limit), "{expr}");
    }
}
