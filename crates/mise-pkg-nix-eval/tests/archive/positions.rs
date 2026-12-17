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
