use jdix_nix_eval::{Error, Value, evaluate};

#[test]
fn updates_replace_whole_subtrees_and_preserve_the_original_bindings() {
    let source = r#"
      let
        base = rec { a = 2; b = a; cfg.old = throw "overwritten"; };
        pkg = base // { a = 3; } // { a = 4; cfg.new = 5; };
      in [ pkg.a pkg.b pkg.cfg.new (pkg.cfg.old or 6) base.a ]
    "#;
    assert_eq!(
        evaluate(source),
        Ok(Value::List([4, 2, 5, 6, 2].map(Value::Int).into()))
    );
    assert_eq!(
        evaluate(r#"({ x = throw "old"; } // { x = 42; y = throw "unused"; }).x"#),
        Ok(Value::Int(42))
    );
}

#[test]
fn update_forces_sets_right_to_left_and_rejects_non_sets() {
    assert_eq!(
        evaluate(r#"(throw "left") // (throw "middle") // (throw "right")"#),
        Err(Error::Throw("right".into()))
    );
    assert_eq!(
        evaluate(r#"(throw "left") // {}"#),
        Err(Error::Throw("left".into()))
    );
    for expr in ["{} // 1", "null // {}", "[] // {}"] {
        assert!(matches!(evaluate(expr), Err(Error::Type(_))), "{expr}");
    }
}

#[test]
fn fallback_stops_at_the_first_untraversable_component() {
    for expr in [
        "{}.missing or 42",
        "{ a = false; }.a.b or 42",
        "null.x or {}.y or 42",
        r#"{}.x.${throw "never"} or 42"#,
        r#"{ x = 42; }.x or (throw "never")"#,
        r#"let key = "x"; in {}.${key} or 42"#,
    ] {
        assert_eq!(evaluate(expr), Ok(Value::Int(42)), "{expr}");
    }
    assert_eq!(evaluate("{ x = null; }.x or 1"), Ok(Value::Null));
    assert!(matches!(evaluate("null.x"), Err(Error::Type(_))));
}

#[test]
fn fallback_does_not_swallow_errors_in_the_set_key_or_field() {
    for expr in [
        r#"(throw "error").x or 1"#,
        r#"null.${throw "error"} or 1"#,
        r#"{ x = throw "error"; }.x.y or 1"#,
    ] {
        assert_eq!(evaluate(expr), Err(Error::Throw("error".into())), "{expr}");
    }
    assert_eq!(
        evaluate("{ x = {}.missing; }.x or 1"),
        Err(Error::Missing("missing".into()))
    );
    assert_eq!(
        evaluate("{ x = 2; }.x or missing"),
        Err(Error::Undefined("missing".into()))
    );
    for expr in ["{ x = 1 + false; }.x or 0", "{}.${null} or 1"] {
        assert!(matches!(evaluate(expr), Err(Error::Type(_))), "{expr}");
    }
    assert!(matches!(
        evaluate("builtins.readFile or 0"),
        Err(Error::Unsupported(_) | Error::UnsupportedBuiltin(_))
    ));
}

#[test]
fn selection_binds_before_application_addition_and_update() {
    for expr in [
        "{ f = x: x; }.f or (x: 1) 42",
        "{ x = 40; }.x or 0 + 2",
        "({ x.a = 0; }.x or {} // { a = 42; }).a",
        "((x: { a = x; }) 42 // {}).a",
    ] {
        assert_eq!(evaluate(expr), Ok(Value::Int(42)), "{expr}");
    }
    // Addition is evaluated before the left operand is checked as a set.
    assert_eq!(
        evaluate(r#"1 + (throw "sum") // {}"#),
        Err(Error::Throw("sum".into()))
    );
    assert!(matches!(
        evaluate("{}.a or if true then 1 else 2"),
        Err(Error::Syntax { .. })
    ));
}

#[test]
fn nesting_and_repeated_updates_remain_bounded() {
    assert_eq!(evaluate(&"{}.x or ".repeat(500)), Err(Error::Limit));
    assert_eq!(evaluate(&"({ x ? ".repeat(500)), Err(Error::Limit));
    let source = format!(
        r#"let s = {{ "{}" = 0; }}; in {} {{}}"#,
        "a".repeat(100_000),
        "s // ".repeat(100)
    );
    assert_eq!(evaluate(&source), Err(Error::Limit));
    let flat = format!("{} {{ a = 42; }}", "{} // ".repeat(1000));
    assert_eq!(evaluate(&format!("({flat}).a")), Ok(Value::Int(42)));
}

#[test]
fn pair_updates_merge_interleaved_keys_lazily_and_prefer_the_right_thunk() {
    let expr = r#"
      let
        f = x: x;
        key = "c";
        a = { a = 1; ${key} = throw "old"; d = 4; g = 7; };
        b = { b = 2; c = f; ${"e"} = throw "unused"; };
        merged = a // b;
      in builtins.attrNames merged == [ "a" "b" "c" "d" "e" "g" ]
        && [ merged.a merged.b merged.d merged.g ] == [ 1 2 4 7 ]
        && builtins.elem f (builtins.attrValues ({ c = throw "old"; } // { c = f; }))
        && merged.c 42 == 42
        && builtins.attrNames (b // a) == builtins.attrNames merged
        && ({} // merged).a == (merged // {}).a
    "#;
    assert_eq!(evaluate(expr), Ok(Value::Bool(true)));
    assert_eq!(
        evaluate(r#"(throw "left") // (throw "right")"#),
        Err(Error::Throw("right".into()))
    );
}

#[test]
fn pair_updates_charge_comparisons_and_owned_key_copies() {
    let source = r#"
      let
        key = "LONG";
        a = { ${key} = 1; };
        b = { ${key + "x"} = 2; };
      in map (_: builtins.seq (a // b) 1) (builtins.genList (x: x) 100)
    "#
    .replace("LONG", &"k".repeat(30_000));
    assert_eq!(evaluate(&source), Err(Error::Limit));
}

#[test]
fn repeated_small_overlays_fit_the_normal_budget() {
    let source = r#"
      let
        field = i: { name = toString i; value = throw "unused"; };
        base = builtins.listToAttrs (builtins.genList field 1024);
        overlay = i: (base // { answer = i; }).answer == i;
      in builtins.all overlay (builtins.genList (i: i) 80)
    "#;
    assert_eq!(evaluate(source), Ok(Value::Bool(true)));
}

#[test]
fn an_overlay_does_not_pay_for_the_fields_it_shares() {
    // 200 copies of the base would take 26 MB of the 8 MiB budget.
    let source = r#"
      let
        field = i: { name = toString i; value = throw "unused"; };
        base = builtins.listToAttrs (builtins.genList field 4096);
        overlay = i: (base // { answer = i; }).answer == i;
      in builtins.all overlay (builtins.genList (i: i) 200)
    "#;
    assert_eq!(evaluate(source), Ok(Value::Bool(true)));
    // An overlay still pays for its own fields.
    let source = r#"
      let
        field = i: { name = toString i; value = i; };
        base = builtins.listToAttrs (builtins.genList field 4096);
        some = builtins.listToAttrs (builtins.genList field 512);
        overlay = _: (base // some) ? "1";
      in builtins.all overlay (builtins.genList (i: i) 200)
    "#;
    assert_eq!(evaluate(source), Err(Error::Limit));
}

#[test]
fn chained_overlays_keep_the_last_thunk_and_fit_the_normal_budget() {
    let source = r#"
      let
        field = i: { name = toString i; value = throw "unused"; };
        base = builtins.listToAttrs (builtins.genList field 1024);
        overlay = i:
          let
            f = x: x + i;
            old.answer = throw "overwritten";
            result = base // old // {} // { answer = f; } // { extra = i; };
          in builtins.elem f (builtins.attrValues (builtins.intersectAttrs old result))
            && result.answer 2 == result.extra + 2;
      in builtins.all overlay (builtins.genList (i: i) 60)
    "#;
    assert_eq!(evaluate(source), Ok(Value::Bool(true)));
}

#[test]
fn sparse_updates_keep_the_rightmost_whole_field_in_both_directions() {
    let source = r#"
      let
        field = i: { name = "k" + toString i; value = throw "unused"; };
        base = builtins.listToAttrs (builtins.genList field 128);
        large = base // { k111.old = 2; "é" = 3; };
        small = { a = 0; k111.new = 7; "é" = 8; "ω" = 9; };
        forward = large // small;
        reverse = small // large;
      in forward.k111 == { new = 7; } && reverse.k111 == { old = 2; }
        && forward."é" == 8 && reverse."é" == 3
        && forward.a == reverse.a && reverse."ω" == 9
        && builtins.length (builtins.attrNames reverse) == 131
        && builtins.attrNames forward == builtins.attrNames reverse
    "#;
    assert_eq!(evaluate(source), Ok(Value::Bool(true)));
}

#[test]
fn sparse_updates_still_charge_bulk_copies_and_key_comparisons() {
    for source in [
        r#"
            let
              field = i: { name = toString i; value = i; };
              large = builtins.listToAttrs (builtins.genList field 1024);
              merge = _: builtins.seq (large // { key = 1; }) 1;
            in map merge (builtins.genList (x: x) COUNT)
        "#
        .to_owned(),
        r#"
            let
              key = "LONG";
              field = i: { name = key + toString i; value = i; };
              large = builtins.listToAttrs (builtins.genList field 16);
              small = { ${key} = 0; };
              merge = _: builtins.seq (small // large) 1;
            in map merge (builtins.genList (x: x) COUNT)
        "#
        .replace("LONG", &"k".repeat(8192)),
    ] {
        assert!(evaluate(&source.replace("COUNT", "1")).is_ok());
        assert_eq!(evaluate(&source.replace("COUNT", "512")), Err(Error::Limit));
    }
}
