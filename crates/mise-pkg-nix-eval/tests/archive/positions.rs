use super::{Error, LargeSource, Nix2_36, Value, file, link, tokens};

fn fixture() -> Vec<u8> {
    let mut nar = Vec::new();
    tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
    link(&mut nar, "alias", b"mod.nix");
    file(
        &mut nar,
        "mod.nix",
        r#"let k = "dyn"; in {
  inherit (throw "source") a b;
  nested.x = 1;
  nested.y = throw "body";
  "é" = 0; ${k} = 1;
  record = { name = "x"; value = throw "body"; };
  pattern = { x ? throw "default" }: x;
}
"#
        .as_bytes(),
    );
    tokens(&mut nar, &[b")"]);
    nar
}

const PIN: &str = "sha256-J8MJB7+VfI6bCnX3DE8fpgur5FryyftB3hdw0qrfhqI=";

#[test]
fn positions_follow_bindings_without_forcing_values() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let path = format!("{}/mod.nix", source.source_path().unwrap());
    for (name, set, line, column) in [
        ("b", "m", 2, 30),
        ("nested", "m", 3, 3),
        ("y", "m.nested", 4, 3),
        ("dyn", "m", 5, 13),
        ("x", "({x=0;} // m.nested)", 3, 3),
        ("x", "(builtins.seq m.nested.x m.nested)", 3, 3),
        ("x", "(builtins.intersectAttrs {x=0;} m.nested)", 3, 3),
        ("x", "(builtins.listToAttrs [m.record])", 6, 26),
        ("x", "(builtins.functionArgs m.pattern)", 7, 15),
        ("x", "(derivation m.nested)", 3, 3),
    ] {
        let expr =
            format!(r#"let m = import ./alias; in builtins.unsafeGetAttrPos "{name}" {set}"#);
        assert_eq!(
            Nix2_36.evaluate_archive(&expr, &source),
            Ok(Value::Attrs(
                [
                    ("file".into(), Value::String(path.clone())),
                    ("line".into(), Value::Int(line)),
                    ("column".into(), Value::Int(column))
                ]
                .into()
            )),
            "{expr}"
        );
    }
}

#[test]
fn distinguish_absent_and_unavailable_positions() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let run = |expr| Nix2_36.evaluate_archive(expr, &source);
    for expr in [
        r#"__unsafeGetAttrPos "missing" (import ./alias)"#,
        r#"builtins.unsafeGetAttrPos "x" {x=throw "lazy";}"#,
        r#"__unsafeGetAttrPos "b" (builtins.mapAttrs (k: v: v) (import ./alias))"#,
    ] {
        assert_eq!(run(expr), Ok(Value::Null));
        assert!(Nix2_36.evaluate(expr).is_err());
    }
    for expr in [
        r#"__unsafeGetAttrPos "type" (derivation {})"#,
        r#"__unsafeGetAttrPos "outputName" (derivation {})"#,
        r#"__unsafeGetAttrPos "outputs" (builtins.functionArgs derivation)"#,
    ] {
        assert!(matches!(run(expr), Err(Error::Unsupported(_))));
    }
    assert_eq!(
        run(r#"__unsafeGetAttrPos (throw "name") (throw "set")"#),
        Err(Error::Throw("name".into()))
    );
    assert_eq!(
        run(r#"builtins.isFunction (__unsafeGetAttrPos (throw "lazy"))"#),
        Ok(Value::Bool(true))
    );
}

#[test]
fn current_position_is_lexical_and_grants_no_path_authority() {
    use mise_pkg_store::source::nar_hash;
    // Nix 2.36 uses one-based byte columns. The source file is plain text.
    let mut nar = Vec::new();
    tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
    link(&mut nar, "alias", b"mod.nix");
    file(
        &mut nar,
        "mod.nix",
        "let label = \"é\"; in __curPos".as_bytes(),
    );
    file(
        &mut nar,
        "nested",
        b"let __curPos = 42;\r\nin [ __curPos {inherit __curPos;} ]",
    );
    file(&mut nar, "text", br#""foo ${toString __curPos.column}""#);
    tokens(&mut nar, &[b")"]);
    let source = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
    let eval = |expr: &str| Nix2_36.evaluate_archive(expr, &source);
    let position = |file: &str, line, column| {
        Value::Attrs(
            [
                (
                    "file".into(),
                    Value::String(format!("{}/{file}", source.source_path().unwrap())),
                ),
                ("line".into(), Value::Int(line)),
                ("column".into(), Value::Int(column)),
            ]
            .into(),
        )
    };
    assert_eq!(eval("__curPos"), Ok(Value::Null));
    assert_eq!(eval("import ./alias"), Ok(position("mod.nix", 1, 22)));
    assert_eq!(eval("import ./text"), Ok(Value::String("foo 17".into())));
    assert_eq!(
        eval("import ./nested"),
        Ok(Value::List(vec![
            position("nested", 2, 6),
            Value::Attrs([("__curPos".into(), Value::Int(42))].into()),
        ]))
    );
    assert_eq!(
        eval("builtins.getContext (import ./alias).file"),
        Ok(Value::Attrs(Default::default()))
    );
    assert_eq!(
        eval(r#"builtins.unsafeGetAttrPos "file" (import ./alias)"#),
        Ok(Value::Null)
    );
    assert!(eval("builtins.readFile (import ./alias).file").is_err());
}
