use jdix_nix_eval::{CompatibilityTarget, Error, Value, evaluate, plan_locked_package};

#[test]
fn substring_counts_bytes_and_clamps_to_the_end() {
    for (source, result) in [
        (r#"builtins.substring 1 2 "aλb""#, "λ"),
        (r#"__substring 2 1 "λb""#, "b"),
        (r#"builtins.substring 1 0 "λ""#, ""),
        (r#"builtins.substring 1 (-5) "abc""#, "bc"),
        (r#"builtins.substring 4294967296 1 "abc""#, ""),
        (r#"builtins.substring 1 9223372036854775807 "abc""#, "bc"),
        (r#"builtins.substring 1 2 { outPath = "abc"; }"#, "bc"),
        (r#"builtins.substring 1 2 { __toString = _: "abc"; }"#, "bc"),
    ] {
        assert_eq!(
            evaluate(source),
            Ok(Value::String(result.into())),
            "{source}"
        );
    }
    for source in [
        r#"builtins.substring 0 1 "λ""#,
        r#"builtins.substring 1 2 "λb""#,
        r#"builtins.toJSON (builtins.substring 0 1 "é")"#,
        r#"builtins.toJSON { __toString = _: builtins.substring 0 1 "é"; }"#,
        r#"builtins.toXML (builtins.substring 0 1 "é")"#,
    ] {
        assert_eq!(
            evaluate(source),
            Err(Error::Unsupported("non-UTF-8 string")),
            "{source}"
        );
    }
    let lock = r#"{"nodes":{"root":{}},"root":"root","version":7}"#;
    for body in [
        r#"bad = builtins.substring 0 1 "é";"#,
        r#"args = [ (builtins.substring 0 1 "é") ];"#,
    ] {
        let flake = format!(
            r#"{{ outputs = {{ self }}: {{ packages.x86_64-linux.default = derivation {{
                name = "x"; system = "x86_64-linux"; builder = "/sh"; {body}
            }}; }}; }}"#
        );
        assert!(
            matches!(
                plan_locked_package(&flake, lock, "x86_64-linux", "default"),
                Err(Error::Unsupported("non-UTF-8 string") | Error::At { .. })
            ),
            "{body}"
        );
    }
}

#[test]
fn byte_cuts_through_multibyte_characters_measure_compare_hash_and_rejoin() {
    assert_eq!(
        evaluate(
            r#"let s = "é"; in
            [ (builtins.stringLength (builtins.substring 0 1 s))
              (builtins.substring 0 1 s + builtins.substring 1 1 s == s) ]"#
        ),
        Ok(Value::List(vec![Value::Int(1), Value::Bool(true)]))
    );
    let expr = r#"
        let
          s = "é";
          a = builtins.substring 0 1 s;
          b = builtins.substring 1 1 s;
          g = "‹name›";
          removeSlash = x:
            if builtins.substring 0 1 x == "/"
            then builtins.substring 1 (builtins.stringLength x - 1) x
            else x;
          bytes = str:
            builtins.genList (i: builtins.substring i 1 str) (builtins.stringLength str);
        in {
          rejoined_plus = a + b;
          rejoined_interp = "${a}${b}";
          rejoined_join = builtins.concatStringsSep "" (bytes g);
          rejoined_sep = builtins.concatStringsSep b [ a "" ];
          sliced_ascii = builtins.substring 1 4 (builtins.substring 2 6 g);
          removed = removeSlash g;
          kind = builtins.typeOf a;
          is_str = builtins.isString a;
          ordered = "z" < a && "/" < builtins.substring 0 1 g && b < a;
          equal = a == builtins.substring 0 1 "ê" && a != "x" && a != b;
          sha256 = builtins.hashString "sha256" a;
          json_after_rejoin = builtins.toJSON (a + b);
        }
    "#;
    assert_eq!(
        evaluate(expr),
        Ok(Value::Attrs(
            [
                ("equal".into(), Value::Bool(true)),
                ("is_str".into(), Value::Bool(true)),
                ("json_after_rejoin".into(), Value::String("\"é\"".into())),
                ("kind".into(), Value::String("string".into())),
                ("ordered".into(), Value::Bool(true)),
                ("rejoined_interp".into(), Value::String("é".into())),
                ("rejoined_join".into(), Value::String("‹name›".into())),
                ("rejoined_plus".into(), Value::String("é".into())),
                ("rejoined_sep".into(), Value::String("é".into())),
                ("removed".into(), Value::String("‹name›".into())),
                (
                    "sha256".into(),
                    Value::String(
                        "ae3f4619b0413d70d3004b9131c3752153074e45725be13b9a148978895e359e".into()
                    )
                ),
                ("sliced_ascii".into(), Value::String("name".into())),
            ]
            .into()
        ))
    );
}

#[test]
fn substring_delays_arguments_then_checks_them_in_order() {
    assert_eq!(
        evaluate(r#"builtins.isFunction (builtins.substring (throw "start") (throw "length"))"#),
        Ok(Value::Bool(true))
    );
    for source in [
        r#"builtins.substring (-1) (throw "length") (throw "text")"#,
        r#"builtins.substring false 1 "abc""#,
        r#"builtins.substring 0 null (throw "text")"#,
        r#"builtins.substring 0 0 2"#,
    ] {
        assert!(matches!(evaluate(source), Err(Error::Type(_))), "{source}");
    }
    for source in [
        r#"builtins.substring (throw "first") (throw "length") (throw "text")"#,
        r#"builtins.substring 1 (throw "first") (throw "text")"#,
        r#"builtins.substring 1 0 (throw "first")"#,
    ] {
        assert_eq!(
            evaluate(source),
            Err(Error::Throw("first".into())),
            "{source}"
        );
    }
}

#[test]
fn byte_strings_work_as_attribute_names_and_in_throw_abort_warn_and_getenv() {
    let expr = r#"
        let
          a = builtins.substring 0 1 "é";
          b = builtins.substring 1 1 "é";
          set = { ${a} = 10; ok = 20; };
          mapped = builtins.mapAttrs (k: v: if k == a then k + b else "plain") set;
          from_list = builtins.listToAttrs [ { name = a; value = 7; } { name = "x"; value = 8; } ];
          grouped = builtins.groupBy (n: if n == 1 then a else "even") [ 1 2 ];
        in {
          observe_sibling = set.ok;
          select_byte = set.${a};
          has_present = set ? ${a} && builtins.hasAttr a set;
          has_absent = !({ ok = 1; } ? ${a}) && !(builtins.hasAttr a { ok = 1; });
          fallback_absent = ({ ok = 1; }).${a} or 99;
          removed_noop = builtins.removeAttrs { ok = 1; } [ a ];
          removed_present = builtins.removeAttrs set [ a ];
          cat_absent = builtins.catAttrs a [ { ok = 1; } { ok = 2; } ];
          cat_present = builtins.catAttrs a [ set { ok = 2; } ];
          names_rejoin = builtins.head (builtins.tail (builtins.attrNames set)) + b;
          mapped_rejoin = mapped.${a};
          list_lookup = builtins.getAttr a from_list;
          grouped_lookup = grouped.${a};
          try_throw = (builtins.tryEval (throw a)).success;
        }
    "#;
    assert_eq!(
        evaluate(expr),
        Ok(Value::Attrs(
            [
                ("cat_absent".into(), Value::List(vec![])),
                ("cat_present".into(), Value::List(vec![Value::Int(10)])),
                ("fallback_absent".into(), Value::Int(99)),
                ("grouped_lookup".into(), Value::List(vec![Value::Int(1)]),),
                ("has_absent".into(), Value::Bool(true)),
                ("has_present".into(), Value::Bool(true)),
                ("list_lookup".into(), Value::Int(7)),
                ("mapped_rejoin".into(), Value::String("é".into())),
                ("names_rejoin".into(), Value::String("é".into())),
                ("observe_sibling".into(), Value::Int(20)),
                (
                    "removed_noop".into(),
                    Value::Attrs([("ok".into(), Value::Int(1))].into()),
                ),
                (
                    "removed_present".into(),
                    Value::Attrs([("ok".into(), Value::Int(20))].into()),
                ),
                ("select_byte".into(), Value::Int(10)),
                ("try_throw".into(), Value::Bool(false)),
            ]
            .into()
        ))
    );

    assert!(matches!(
        evaluate(r#"throw (builtins.substring 0 1 "é")"#),
        Err(Error::Throw(_))
    ));
    assert!(matches!(
        evaluate(r#"abort (builtins.substring 0 1 "é")"#),
        Err(Error::Abort(_))
    ));
    assert!(matches!(
        evaluate(r#"abort { __toString = _: builtins.substring 0 1 "é"; }"#),
        Err(Error::Abort(_))
    ));
    assert!(matches!(
        evaluate(r#"({ ok = 1; }).${builtins.substring 0 1 "é"}"#),
        Err(Error::Missing(_))
    ));
    assert_eq!(
        evaluate(r#"{ ${builtins.substring 0 1 "é"} = 1; }"#),
        Err(Error::Unsupported("non-UTF-8 string"))
    );
    assert_eq!(
        evaluate(r#"builtins.toJSON { ${builtins.substring 0 1 "é"} = 1; }"#),
        Err(Error::Unsupported("non-UTF-8 string"))
    );
    assert_eq!(
        evaluate(r#"builtins.toXML { ${builtins.substring 0 1 "é"} = 1; }"#),
        Err(Error::Unsupported("non-UTF-8 string"))
    );

    assert_eq!(
        CompatibilityTarget::Nix2_36.evaluate(r#"builtins.getEnv (builtins.substring 0 1 "é")"#),
        Ok(Value::String(String::new()))
    );
}
