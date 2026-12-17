use mise_pkg_nix_eval::{Error, Value, evaluate, plan_locked_package_bundle};

fn decode(doc: &str) -> Result<Value, Error> {
    evaluate(&format!("builtins.fromTOML ''{doc}''"))
}

#[test]
fn a_supplied_cargo_manifest_can_drive_a_plan() {
    let source = r#"{
        outputs = { self }: let
            manifest = builtins.fromTOML (builtins.readFile ./Cargo.toml);
        in { packages.x86_64-linux.default = builtins.derivation {
            name = manifest.package.name + "-" + manifest.package.version;
            builder = "/bin/echo";
            system = "x86_64-linux";
            args = [ manifest.dependencies.demo.version ] ++ manifest.features.default;
        }; };
    }"#;
    let manifest = r#"
        [package]
        name = 'synthetic'
        version = "0.3.1"
        [features]
        default = ["cli", # comment
                   "json",]
        [dependencies]
        demo = { version = "1", optional = true }
    "#;
    let files = [
        ("flake.nix".into(), source.into()),
        ("Cargo.toml".into(), manifest.into()),
    ]
    .into();
    let plan = plan_locked_package_bundle(
        &files,
        include_str!("fixtures/locked/flake.lock"),
        "x86_64-linux",
        "default",
    )
    .unwrap();
    assert_eq!(plan.name, "synthetic-0.3.1");
    assert_eq!(plan.args, ["1", "cli", "json"]);
    assert!(evaluate("builtins.fromTOML (builtins.readFile ./Cargo.toml)").is_err());
}

#[test]
fn converts_quoted_keys_dotted_paths_and_arrays_of_tables() {
    let source = r#"let f = builtins.fromTOML; doc = f ''
        [workspace.package]
        "key.with.dot" = "\u0024{throw \"inert\"}"
        edition.workspace = true
        [[bin]]
        name = 'one'
        [[bin]]
        name = 'two'
    ''; in [ doc.workspace.package."key.with.dot" doc.workspace.package.edition.workspace
        (builtins.map (b: b.name) doc.bin) ]"#;
    assert_eq!(
        evaluate(source),
        Ok(Value::List(vec![
            Value::String("${throw \"inert\"}".into()),
            Value::Bool(true),
            Value::List(vec![
                Value::String("one".into()),
                Value::String("two".into())
            ])
        ]))
    );
    assert_eq!(decode(""), Ok(Value::Attrs(Default::default())));
    assert_eq!(
        evaluate(r#"(builtins.fromTOML "x = {a = [1,\n 2]}").x.a"#),
        Ok(Value::List(vec![Value::Int(1), Value::Int(2)]))
    );
}

#[test]
fn numbers_follow_the_evaluator_limits() {
    assert_eq!(
        evaluate(
            r#"(builtins.fromTOML "x = [-9223372036854775808, 9223372036854775807, 0xff, 1_234]").x"#
        ),
        Ok(Value::List(
            [i64::MIN, i64::MAX, 255, 1234]
                .into_iter()
                .map(Value::Int)
                .collect()
        ))
    );
    assert_eq!(decode("x = 9223372036854775808"), Err(Error::Overflow));
    assert_eq!(
        evaluate(r#"builtins.toString (builtins.fromTOML "x = 1.25").x"#),
        Ok(Value::String("1.250000".into()))
    );
    assert!(matches!(decode("x = 1.25"), Err(Error::Unsupported(_))));
}

#[test]
fn rejects_invalid_or_unsupported_fields_even_if_unselected() {
    for bad in [
        "x=2020-01-01",
        "x=12:34:56",
        "x=1979-05-27T07:32:00Z",
        "x=nan",
        "x=-inf",
        "x=1e999",
        "x=01",
        "x=1\nx=2",
        "[x]\n[x]",
        "x = { k = 1, }",
        "x = { k = 1, # trailing comma\n}",
        "x = { k = 1, # trailing comma\r\n}",
        "x = { a=1,\nb=2 }",
        r#"x="\e""#,
        r#"x="\x41""#,
        r#"x="\u0000""#,
        r#""\u0000"=1"#,
        "x = 1 trailing",
        "x = [}",
        "x=null",
    ] {
        let source = format!("(builtins.fromTOML ''ok = 1\n{bad}'').ok");
        assert!(evaluate(&source).is_err(), "{bad}");
    }
    assert_eq!(
        evaluate(r#"builtins.fromTOML (throw "doc")"#),
        Err(Error::Throw("doc".into()))
    );
    assert!(matches!(
        evaluate("builtins.fromTOML true"),
        Err(Error::Type(_))
    ));
    assert_eq!(
        evaluate(r#"if false then builtins.fromTOML "bad" else 2"#),
        Ok(Value::Int(2))
    );
}

#[test]
fn bounds_the_parser_before_building_a_tree_and_charges_repeated_decodes() {
    let array = |n| format!("x={}1{}", "[".repeat(n), "]".repeat(n));
    assert!(decode(&array(24)).is_ok());
    let inline = format!("x={}1{}", "{a=".repeat(24), "}".repeat(24));
    assert!(decode(&inline).is_ok());
    let hidden = format!("x='{}' # {}", "[{.".repeat(50), ".}".repeat(50));
    assert!(decode(&hidden).is_ok());
    for doc in [
        array(25),
        array(10000),
        format!("{}k = 1", "a.".repeat(10000)),
        format!("x={}1{}", "{a=".repeat(10000), "}".repeat(10000)),
        "#".repeat(65537),
    ] {
        assert_eq!(decode(&doc), Err(Error::Limit));
    }
    assert!(decode(&"#".repeat(65536)).is_ok());
    let repeated = format!(
        r#"let text = "{}"; in builtins.all (_: builtins.isAttrs (builtins.fromTOML text)) [ 1 2 3 4 5 6 7 8 ]"#,
        " ".repeat(65536)
    );
    assert_eq!(evaluate(&repeated), Err(Error::Limit));
    let deep = format!("[{}a]\n{}b = 1", "a.".repeat(32), "b.".repeat(32));
    assert_eq!(decode(&deep), Err(Error::Limit));
}

#[test]
fn bounds_nested_dotted_keys_without_accumulating_sibling_entries() {
    let entries = "{ a.b = 1 }, # another entry\n".repeat(40);
    let source = format!("builtins.length (builtins.fromTOML ''x = [\n{entries}]'').x");
    assert_eq!(evaluate(&source), Ok(Value::Int(40)));

    // A newline within an array must preserve the implicit outer tables.
    let outer = "a.".repeat(17);
    let inner = "b.".repeat(16);
    let nested = format!("{outer}x = [\n{{ {inner}y = 1 }}\n]");
    assert_eq!(decode(&nested), Err(Error::Limit));
}

#[test]
fn global_toml_decoder_is_lexical_and_can_be_shadowed() {
    assert_eq!(
        evaluate(r#"with { fromTOML = throw "unused"; }; (fromTOML "v=0x2a").v"#),
        Ok(Value::Int(42))
    );
    assert_eq!(
        evaluate(r#"let fromTOML = _: 7; in fromTOML "bad""#),
        Ok(Value::Int(7))
    );
    for name in ["fromJSON", "readFile"] {
        assert_eq!(
            evaluate(&format!("let unused = {name}; in 1")),
            Err(Error::Undefined(name.into()))
        );
    }
}
