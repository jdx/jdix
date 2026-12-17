use mise_pkg_nix_eval::{Error, PackagePlan, Value, evaluate, plan_locked_package};

#[test]
fn gen_list_evaluates_the_length_then_the_function_even_for_zero() {
    assert_eq!(
        evaluate(r#"builtins.genList (throw "callback") (throw "length")"#),
        Err(Error::Throw("length".into()))
    );
    for invalid in ["true", "(-1)", r#""3""#] {
        let source = format!(r#"builtins.genList (throw "callback") {invalid}"#);
        assert!(matches!(evaluate(&source), Err(Error::Type(_))), "{source}");
    }
    assert!(matches!(
        evaluate("builtins.genList 1 0"),
        Err(Error::Type(_))
    ));
    assert_eq!(
        evaluate(r#"builtins.genList (throw "callback") 0"#),
        Err(Error::Throw("callback".into()))
    );
    assert_eq!(
        evaluate(r#"builtins.genList (_: throw "unused") 0"#),
        Ok(Value::List(vec![]))
    );
}

#[test]
fn generated_items_are_lazy_zero_based_and_memoized() {
    assert_eq!(
        evaluate("builtins.genList toString 3"),
        evaluate(r#"[ "0" "1" "2" ]"#)
    );
    let source = r#"let xs = builtins.genList (i: if i == 0 then throw "first" else i) 3;
        in [ (builtins.length xs) (builtins.elemAt xs 2) ]"#;
    assert_eq!(evaluate(source), evaluate("[ 3 2 ]"));
    let productive = "let xs = builtins.genList (_: builtins.length xs) 2; in xs";
    assert_eq!(evaluate(productive), evaluate("[ 2 2 ]"));
    let strict = "let xs = builtins.genList (_: builtins.elemAt xs 0) 1; in builtins.elemAt xs 0";
    assert_eq!(evaluate(strict), Err(Error::Recursion));

    // Evaluating the same expensive item twice would exceed the shared budget.
    let repeated = format!(
        r#"let s = "{}"; xs = builtins.genList (_: {}s) 1;
            in builtins.elemAt xs 0 == builtins.elemAt xs 0"#,
        "a".repeat(4096),
        "s + ".repeat(47)
    );
    assert_eq!(evaluate(&repeated), Ok(Value::Bool(true)));
}

#[test]
fn concat_map_validates_the_function_before_the_list() {
    for list in ["[]", r#"(throw "list")"#] {
        let source = format!(r#"builtins.concatMap (throw "callback") {list}"#);
        assert_eq!(evaluate(&source), Err(Error::Throw("callback".into())));
        assert!(matches!(
            evaluate(&format!("builtins.concatMap 1 {list}")),
            Err(Error::Type(_))
        ));
    }
    assert!(matches!(
        evaluate("builtins.concatMap (x: []) 1"),
        Err(Error::Type(_))
    ));
    assert_eq!(
        evaluate("builtins.concatMap (x: [ x ]) []"),
        Ok(Value::List(vec![]))
    );
    for name in ["genList", "concatMap"] {
        let partial = format!(r#"builtins.isFunction (builtins.{name} (throw "deferred"))"#);
        assert_eq!(evaluate(&partial), Ok(Value::Bool(true)));
        assert_eq!(evaluate(name), Err(Error::Undefined(name.into())));
    }
}

#[test]
fn concat_map_demands_each_result_list_in_order_but_no_elements() {
    assert_eq!(
        evaluate("builtins.concatMap (n: [ n [ n ] ]) [ 1 2 ]"),
        evaluate("[ 1 [ 1 ] 2 [ 2 ] ]")
    );
    let source =
        r#"builtins.length (builtins.concatMap (x: [ x (throw "item") ]) [ (throw "arg") ])"#;
    assert_eq!(evaluate(source), Ok(Value::Int(2)));
    let later = r#"builtins.elemAt (builtins.concatMap (x: x) [ [ 1 ] (throw "later") ]) 0"#;
    assert_eq!(evaluate(later), Err(Error::Throw("later".into())));
    let invalid = r#"builtins.concatMap (x: x) [ 1 (throw "later") ]"#;
    assert!(matches!(evaluate(invalid), Err(Error::Type(_))));
    let shared = "let xs = [ (x: x) ]; in builtins.concatMap (_: xs) [ 0 1 ] == xs ++ xs";
    assert_eq!(evaluate(shared), Ok(Value::Bool(true)));
    let cycle = "let xs = builtins.concatMap (_: xs) [ 0 ]; in builtins.length xs";
    assert_eq!(evaluate(cycle), Err(Error::Recursion));
}

#[test]
fn generation_and_flattening_charge_work_before_allocating_or_copying() {
    for size in [1_000_000, 1_i64 << 56, i64::MAX] {
        let source = format!("builtins.length (builtins.genList (x: x) {size})");
        assert_eq!(evaluate(&source), Err(Error::Limit), "{size}");
    }
    // Small shared lists fit individually, but copying their product does not.
    let repeated =
        "let xs = builtins.genList (x: x) 2048; in builtins.length (builtins.concatMap (_: xs) xs)";
    assert_eq!(evaluate(repeated), Err(Error::Limit));
    let empty = "let xs = builtins.genList (x: x) 512;
        many = builtins.concatLists (builtins.genList (_: xs) 256);
        in builtins.length (builtins.concatMap (_: []) many)";
    assert_eq!(evaluate(empty), Err(Error::Limit));
}

#[test]
fn package_flags_preserve_generated_order() {
    let source = include_str!("fixtures/list-generation/flake.nix");
    let lock = include_str!("fixtures/locked/flake.lock");
    assert_eq!(
        plan_locked_package(source, lock, "x86_64-linux", "default"),
        Ok(PackagePlan {
            name: "sharded-job".into(),
            system: "x86_64-linux".into(),
            builder: "/bin/echo".into(),
            args: ["build", "--shard", "1", "--shard", "2", "--shard", "3"]
                .map(String::from)
                .into(),
        })
    );
}
