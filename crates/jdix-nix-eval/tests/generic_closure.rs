use jdix_nix_eval::{Error, Value, evaluate};

#[test]
fn breadth_first_traversal_keeps_the_first_item_and_its_identity() {
    let expr = r#"
      let
        root = { key = 2; name = "root"; hidden = throw "unused"; };
        other = { key = 1; name = "other"; };
        child = { key = 3; name = "child"; };
        graph = builtins.genericClosure {
          startSet = [ root other ];
          operator = x: if x.key == 2 then [ child root ]
                        else if x.key == 1 then [ { key = 3; name = throw "duplicate"; } ]
                        else [ other ];
        };
      in graph == [ root other child ]
         && map (x: x.name) graph == [ "root" "other" "child" ]
    "#;
    assert_eq!(evaluate(expr), Ok(Value::Bool(true)));
}

#[test]
fn empty_start_is_lazy_and_nonempty_start_checks_the_operator_first() {
    for fields in [
        "startSet = [];",
        "startSet = []; operator = throw \"unused\";",
    ] {
        assert_eq!(
            evaluate(&format!("__genericClosure {{ {fields} }}")),
            Ok(Value::List(vec![]))
        );
    }
    // Nix 2.36 checks callability before demanding the first item or key.
    for item in [r#"(throw "item")"#, r#"{ key = throw "key"; }"#] {
        let expr = format!("builtins.genericClosure {{ startSet = [ {item} ]; operator = 1; }}");
        assert!(matches!(evaluate(&expr), Err(Error::Type(_))), "{expr}");
    }
    for (items, op, expected) in [
        (r#"(throw "item")"#, r#"throw "op""#, "op"),
        (r#"{ key = throw "key"; }"#, r#"_: throw "op""#, "key"),
        (
            r#"{ key = 1; } (throw "next")"#,
            r#"_: [ (throw "child") ]"#,
            "child",
        ),
        (
            r#"{ key = 1; } (throw "next")"#,
            r#"_: [ { key = throw "late"; } ]"#,
            "next",
        ),
        (r#"{ key = 1; }"#, r#"_: throw "op""#, "op"),
    ] {
        let expr = format!(
            "builtins.head (builtins.genericClosure {{ startSet = [ {items} ]; operator = {op}; }})"
        );
        assert_eq!(
            evaluate(&expr),
            Err(Error::Throw(expected.into())),
            "{expr}"
        );
    }
}

#[test]
fn only_comparison_requires_orderable_keys() {
    for (items, count) in [
        ("{key=true;}", 1),
        (r#"{key=1;} {key=builtins.fromJSON "1.0";}"#, 1),
        (r#"{key=[true 2];} {key=[true 1];} {key=[true 2];}"#, 2),
        (r#"{key=[1 (throw "unused")];} {key=[2];}"#, 2),
    ] {
        let expr = format!(
            "builtins.length (builtins.genericClosure {{ startSet = [ {items} ]; operator = {{ __functor = _: _: []; }}; }})"
        );
        assert_eq!(evaluate(&expr), Ok(Value::Int(count)), "{expr}");
    }
    for fields in [
        "startSet = 1;",
        "startSet = [1]; operator = _: [];",
        "startSet = [{key=1;}]; operator = _: 1;",
        "startSet = [{key=1;}]; operator = 1;",
        "startSet = [{key=true;} {key=true;}]; operator = _: [];",
        r#"startSet = [{key=1;} {key="1";}]; operator = _: [];"#,
        r#"startSet = [{key="1";} {key=1;}]; operator = _: [];"#,
        r#"startSet = [{key="1";} {key=["1"];}]; operator = _: [];"#,
        r#"startSet = [{key=["1"];} {key="1";}]; operator = _: [];"#,
        r#"startSet = [{key="1";} {key=null;}]; operator = _: [];"#,
    ] {
        let expr = format!("builtins.genericClosure {{ {fields} }}");
        assert!(matches!(evaluate(&expr), Err(Error::Type(_))), "{expr}");
    }
}

#[test]
fn unbounded_growth_and_duplicate_heavy_queues_consume_the_work_budget() {
    for expr in [
        "builtins.genericClosure { startSet = [{ key = 0; }]; operator = x: [{ key = x.key + 1; }]; }",
        "let xs = builtins.genList (key: { inherit key; }) 1024; in builtins.genericClosure { startSet = xs; operator = _: xs; }",
    ] {
        assert_eq!(evaluate(expr), Err(Error::Limit), "{expr}");
    }
}

#[test]
fn missing_fields_follow_demand_order() {
    for (fields, name) in [
        (r#"operator = throw "unused";"#, "startSet"),
        (r#"startSet = [(throw "unused")];"#, "operator"),
        ("startSet = [{}]; operator = _: [];", "key"),
    ] {
        let expr = format!("builtins.genericClosure {{ {fields} }}");
        assert_eq!(evaluate(&expr), Err(Error::Missing(name.into())), "{expr}");
    }
}

#[test]
fn string_keys_are_equal_when_their_bytes_are() {
    // Half of "é" is not text, but it is a key like any other.
    let expr = r#"
      let
        half = builtins.substring 0 1 "é";
        item = key: { inherit key; };
        keys = [ "b" "a" "" half "b" "ab" half "" "é" "a" ];
        graph = builtins.genericClosure {
          startSet = map item keys;
          operator = x: if x.key == "ab" then [ (item "c") (item "a") ] else [ ];
        };
      in map (x: x.key) graph == [ "b" "a" "" half "ab" "é" "c" ]
    "#;
    assert_eq!(evaluate(expr), Ok(Value::Bool(true)));
}

#[test]
fn a_string_key_does_not_pay_for_the_keys_before_it() {
    // Each key sorts before all the others. Moving those aside for every
    // insertion would take 16 MB of the 8 MiB budget.
    let expr = r#"
      let graph = builtins.genericClosure {
        startSet = builtins.genList (i: { key = toString (9999 - i); }) 2000;
        operator = _: [ ];
      };
      in builtins.length graph == 2000 && (builtins.elemAt graph 1999).key == "8000"
    "#;
    assert_eq!(evaluate(expr), Ok(Value::Bool(true)));
}
