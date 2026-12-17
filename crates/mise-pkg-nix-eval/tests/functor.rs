use mise_pkg_nix_eval::{Error, PackagePlan, Value, evaluate, plan_locked_package_bundle};

// Synthetic cases checked against Nix 2.36 with offline, pure evaluation.
#[test]
fn calling_a_set_supplies_the_updated_receiver_then_the_lazy_argument() {
    let source = r#"let f = {
        prefix = "old";
        unused = throw "unused field";
        __functor = self: x: y: self.prefix + x + y;
    }; in (f // { prefix = "new"; }) "-" "value""#;
    assert_eq!(evaluate(source), Ok(Value::String("new-value".into())));
    assert_eq!(
        evaluate(r#"{ __functor = self: x: 8; } (throw "unused")"#),
        Ok(Value::Int(8))
    );
    assert_eq!(
        evaluate("{ __functor = { base, ... }: { n ? base }: n; base = 6; } {}"),
        Ok(Value::Int(6))
    );
    let nested = "{ __functor = { __functor = nested: outer: x: outer.value + x; }; value = 3; } 2";
    assert_eq!(evaluate(nested), Ok(Value::Int(5)));
    assert_eq!(
        evaluate("{ __functor = self: { __functor = nested: x: x; }; } 1"),
        Ok(Value::Int(1))
    );
}

#[test]
fn inspection_and_callback_validation_only_need_the_outer_set() {
    let source = r#"let f = { __functor = throw "hook"; }; in [
        (builtins.typeOf f) (builtins.isFunction f) (builtins.isAttrs f)
        (builtins.length (map f [ 1 ])) (builtins.genList f 0)
        (builtins.concatMap f []) (builtins.foldl' f 4 [])
        (builtins.attrNames (builtins.zipAttrsWith f [ { a = 1; } ]))
    ]"#;
    assert_eq!(
        evaluate(source),
        evaluate(r#"[ "set" false true 1 [] [] 4 [ "a" ] ]"#)
    );
    assert!(matches!(
        evaluate(r#"builtins.functionArgs { __functor = throw "hook"; }"#),
        Err(Error::Type(_))
    ));
    assert_eq!(
        evaluate("builtins.genList { __functor = 1; } 0"),
        Ok(Value::List(vec![]))
    );
}

#[test]
fn callbacks_can_be_curried_or_return_builtins() {
    let source = r#"let
        add = { __functor = self: x: self.offset + x; offset = 1; };
        step = { __functor = self: x: y: x + y; };
        tag = { __functor = self: key: value: key + value; };
    in [
        (builtins.genList add 3)
        (map (add // { offset = 2; }) [ 1 2 ])
        (builtins.foldl' step 1 [ 2 3 ])
        (builtins.mapAttrs tag { a = "b"; })
        ({ __functor = self: builtins.attrNames; } { x = 1; })
    ]"#;
    assert_eq!(
        evaluate(source),
        evaluate(r#"[ [ 1 2 3 ] [ 3 4 ] 6 { a = "ab"; } [ "x" ] ]"#)
    );
}

#[test]
fn malformed_hooks_fail_before_the_argument_is_forced() {
    for hook in ["null", "1", "self: 1", "self: {}"] {
        let source = format!(r#"{{ __functor = {hook}; }} (throw "unused")"#);
        assert!(matches!(evaluate(&source), Err(Error::Type(_))), "{hook}");
    }
    for hook in [r#"throw "hook""#, r#"self: throw "hook""#] {
        let source = format!(r#"{{ __functor = {hook}; }} (throw "unused")"#);
        assert_eq!(evaluate(&source), Err(Error::Throw("hook".into())));
    }
}

#[test]
fn productive_recursion_is_lazy_and_unbounded_dispatch_hits_limits() {
    let recursive = "let f = { __functor = self: x: { answer = x; next = self x; }; };
        in (f 1).next.answer";
    assert_eq!(evaluate(recursive), Ok(Value::Int(1)));
    let updated = "let f = { __functor = self: x:
        if x then (self // { n = 42; }) false else self.n; }; in f true";
    assert_eq!(evaluate(updated), Ok(Value::Int(42)));
    assert_eq!(
        evaluate("rec { __functor = __functor; } 1"),
        Err(Error::Recursion)
    );
    for hook in ["f", "self: self", "self: x: self x"] {
        let source = format!("let f = {{ __functor = {hook}; }}; in f 1");
        assert_eq!(evaluate(&source), Err(Error::Limit), "{hook}");
    }
}

#[test]
fn imported_builder_uses_its_own_files_and_overridden_settings() {
    let files = [
        ("flake.nix", include_str!("fixtures/functor/flake.nix")),
        (
            "lib/default.nix",
            include_str!("fixtures/functor/lib/default.nix"),
        ),
        (
            "lib/version.nix",
            include_str!("fixtures/functor/lib/version.nix"),
        ),
    ]
    .map(|(name, text)| (name.to_owned(), text.to_owned()))
    .into();
    let lock = include_str!("fixtures/locked/flake.lock");
    let system = "x86_64-linux";
    for (package, name, flag) in [
        ("default", "search-release", "--strip"),
        ("debug", "search-debug", "--symbols"),
    ] {
        assert_eq!(
            plan_locked_package_bundle(&files, lock, system, package),
            Ok(PackagePlan {
                name: name.into(),
                system: system.into(),
                builder: "/bin/echo".into(),
                args: vec!["v1".into(), flag.into()],
            })
        );
    }
}

#[test]
fn repeated_receiver_dispatch_shares_the_evaluation_budget() {
    let fold = |function| {
        evaluate(&format!(
            "builtins.foldl' ({function}) 0 (builtins.genList (x: x) 10000)"
        ))
    };
    assert_eq!(fold("a: b: a"), Ok(Value::Int(0)));
    assert_eq!(fold("{ __functor = self: a: b: a; }"), Err(Error::Limit));
}
