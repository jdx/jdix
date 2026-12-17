use mise_pkg_nix_eval::{Error, PackagePlan, Value, evaluate, plan_locked_package};

#[test]
fn list_classifiers_check_callbacks_before_lists() {
    for op in ["any", "all", "partition", "groupBy"] {
        let partial = format!(r#"builtins.{op} (throw "callback")"#);
        assert_eq!(
            evaluate(&format!("builtins.isFunction ({partial})")),
            Ok(Value::Bool(true))
        );
        for list in ["[]", r#"(throw "list")"#] {
            assert_eq!(
                evaluate(&format!("{partial} {list}")),
                Err(Error::Throw("callback".into()))
            );
            assert!(matches!(
                evaluate(&format!("builtins.{op} 1 {list}")),
                Err(Error::Type(_))
            ));
        }
        assert!(matches!(
            evaluate(&format!("builtins.{op} (x: x) true")),
            Err(Error::Type(_))
        ));
        let invalid = format!(r#"builtins.{op} (x: x) [ 1 (throw "later") ]"#);
        assert!(matches!(evaluate(&invalid), Err(Error::Type(_))));
    }
}

#[test]
fn any_and_all_short_circuit_and_leave_ignored_items_lazy() {
    for (op, decision) in [("any", true), ("all", false)] {
        let empty = format!("builtins.{op} (x: x) []");
        assert_eq!(evaluate(&empty), Ok(Value::Bool(!decision)));
        let lazy = format!(r#"builtins.{op} (_: {decision}) [ (throw "item") ]"#);
        assert_eq!(evaluate(&lazy), Ok(Value::Bool(decision)));
        let short = format!(
            r#"builtins.{op} {{ __functor = _: x: x; }} [ {} {decision} (throw "later") ]"#,
            !decision
        );
        assert_eq!(evaluate(&short), Ok(Value::Bool(decision)));
        let early = format!(r#"builtins.{op} (x: x) [ (throw "first") {decision} ]"#);
        assert_eq!(evaluate(&early), Err(Error::Throw("first".into())));
    }
}

#[test]
fn only_partition_forces_each_item_before_the_callback() {
    let strict = r#"builtins.partition (_: throw "predicate") [ (throw "item") ]"#;
    assert_eq!(evaluate(strict), Err(Error::Throw("item".into())));
    let shallow =
        r#"builtins.length (builtins.partition (_: true) [ { x = throw "field"; } ]).right"#;
    assert_eq!(evaluate(shallow), Ok(Value::Int(1)));
    let lazy = r#"builtins.length (builtins.groupBy (_: "k") [ (throw "item") ]).k"#;
    assert_eq!(evaluate(lazy), Ok(Value::Int(1)));
    for op in ["partition", "groupBy"] {
        let expr = format!(r#"builtins.attrNames (builtins.{op} (x: x) [ (throw "key") ])"#);
        assert_eq!(evaluate(&expr), Err(Error::Throw("key".into())));
    }
}

#[test]
fn partition_and_group_by_keep_order_and_original_values() {
    let split = "builtins.partition (x: x.ok) [ { ok = false; } { ok = true; n = 2; } { ok = true; n = 3; } ]";
    assert_eq!(
        evaluate(split),
        evaluate(
            "{ right = [ { ok = true; n = 2; } { ok = true; n = 3; } ]; wrong = [ { ok = false; } ]; }"
        )
    );
    assert_eq!(
        evaluate("builtins.partition (x: x) []"),
        evaluate("{ right = []; wrong = []; }")
    );
    let grouped = r#"builtins.groupBy (x: x.key) [ { key = "λ"; n = 1; } { key = ""; } { key = "λ"; n = 3; } ]"#;
    assert_eq!(
        evaluate(grouped),
        evaluate(
            r#"{ "" = [ { key = ""; } ]; "λ" = [ { key = "λ"; n = 1; } { key = "λ"; n = 3; } ]; }"#
        )
    );
    let shared = r#"let xs = [ (x: x) ]; in (builtins.groupBy (_: "a") xs).a == (builtins.partition (_: true) xs).right"#;
    assert_eq!(evaluate(shared), Ok(Value::Bool(true)));
}

#[test]
fn traversals_and_long_repeated_keys_consume_the_work_budget() {
    for operation in [
        "any (_: false)",
        "all (_: true)",
        "partition (_: true)",
        "groupBy (_: \"k\")",
    ] {
        let expr = format!(
            "let xs = builtins.genList (x: x) 256;
            in builtins.{operation} (builtins.concatLists (builtins.genList (_: xs) 512))"
        );
        assert_eq!(evaluate(&expr), Err(Error::Limit), "{operation}");
    }
    let keys = format!(
        r#"let key = "{}"; in builtins.attrNames (builtins.groupBy (_: key) (builtins.genList (x: x) 1024))"#,
        "x".repeat(4096)
    );
    assert_eq!(evaluate(&keys), Err(Error::Limit));
}

#[test]
fn capability_matrix_selects_only_supported_packages_per_system() {
    let source = include_str!("fixtures/platform/flake.nix");
    let lock = include_str!("fixtures/locked/flake.lock");
    for (system, feature, extra) in [
        ("x86_64-linux", "sse2", "index"),
        ("aarch64-darwin", "neon", "render"),
    ] {
        for name in ["search", "index", "render", "gpu"] {
            let expected = if name == "search" || name == extra {
                Ok(PackagePlan {
                    name: name.into(),
                    system: system.into(),
                    builder: "/bin/echo".into(),
                    args: vec!["threads".into(), feature.into()],
                })
            } else {
                Err(Error::Missing(name.into()))
            };
            assert_eq!(plan_locked_package(source, lock, system, name), expected);
        }
    }
}
