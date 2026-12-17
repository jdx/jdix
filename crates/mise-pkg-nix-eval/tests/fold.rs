use mise_pkg_nix_eval::{Error, Value, evaluate, plan_locked_package};

// Synthetic expressions checked against Nix 2.36 with offline, pure evaluation.
#[test]
fn partial_applications_delay_validation_until_the_list_arrives() {
    for partial in [
        r#"builtins.foldl' (throw "function")"#,
        r#"builtins.foldl' (throw "function") (throw "initial")"#,
    ] {
        assert_eq!(
            evaluate(&format!("builtins.isFunction ({partial})")),
            Ok(Value::Bool(true))
        );
    }
    assert_eq!(evaluate("foldl'"), Err(Error::Undefined("foldl'".into())));
    for list in ["[]", r#"(throw "list")"#] {
        let source = format!(r#"builtins.foldl' (throw "function") (throw "initial") {list}"#);
        assert_eq!(evaluate(&source), Err(Error::Throw("function".into())));
        let source = format!("builtins.foldl' 1 0 {list}");
        assert!(matches!(evaluate(&source), Err(Error::Type(_))));
    }
    for source in [
        "builtins.foldl' (x: y: x) 0 1",
        "builtins.foldl' (x: 2) 0 [ 1 ]",
    ] {
        assert!(matches!(evaluate(source), Err(Error::Type(_))));
    }
}

#[test]
fn the_initial_value_and_items_are_lazy_but_every_step_is_strict() {
    for (list, message) in [
        (r#"(throw "list")"#, "list"),
        ("[]", "initial"),
        (r#"[ (throw "early") 1 ]"#, "early"),
    ] {
        let source = format!(r#"builtins.foldl' (x: y: y) (throw "initial") {list}"#);
        assert_eq!(evaluate(&source), Err(Error::Throw(message.into())));
    }
    assert_eq!(
        evaluate(r#"builtins.foldl' (x: y: y) (throw "initial") [ 1 ]"#),
        Ok(Value::Int(1))
    );
    assert_eq!(
        evaluate(r#"builtins.foldl' (x: y: x) 0 [ (throw "item") 1 ]"#),
        Ok(Value::Int(0))
    );
    assert_eq!(
        evaluate(r#"builtins.foldl' (x: y: x + y) "a" [ "b" "c" ]"#),
        Ok(Value::String("abc".into()))
    );
}

#[test]
fn accepts_curried_builtins_and_reusable_partial_applications() {
    assert_eq!(
        evaluate(r#"builtins.foldl' builtins.elemAt [ [ "ok" ] ] [ 0 0 ]"#),
        Ok(Value::String("ok".into()))
    );
    let sum = "let sum = builtins.foldl' (x: y: x + y); in [ (sum 0 [ 1 2 ]) (sum 1 [ 3 4 ]) ]";
    assert_eq!(
        evaluate(sum),
        Ok(Value::List(vec![Value::Int(3), Value::Int(8)]))
    );
    assert_eq!(
        evaluate("builtins.foldl' (x: y: x) 9 []"),
        Ok(Value::Int(9))
    );
}

#[test]
fn merges_package_sets_without_forcing_overridden_fields() {
    let source = r#"{
        outputs = { self }: let
            merge = builtins.foldl' (acc: attrs: acc // attrs) {};
        in {
            packages.x86_64-linux = merge [
                { default = throw "overridden"; }
                { default = derivation {
                    name = "merged";
                    system = "x86_64-linux";
                    builder = "/bin/echo";
                }; }
            ];
        };
    }"#;
    let lock = include_str!("fixtures/locked/flake.lock");
    assert_eq!(
        plan_locked_package(source, lock, "x86_64-linux", "default")
            .unwrap()
            .name,
        "merged"
    );
}

#[test]
fn long_folds_charge_work_without_growing_the_call_stack() {
    let count = "builtins.foldl' (a: b: a + 1) 0 (builtins.genList (x: x) 1024)";
    assert_eq!(evaluate(count), Ok(Value::Int(1024)));
    let repeated = "let xs = builtins.genList (x: x) 100;
        in builtins.foldl' (a: b: a) 0 (builtins.concatLists (builtins.genList (_: xs) 1000))";
    assert_eq!(evaluate(repeated), Err(Error::Limit));
    let cycle = "let x = builtins.foldl' (a: b: b) 0 [ x ]; in x";
    assert_eq!(evaluate(cycle), Err(Error::Recursion));
}
