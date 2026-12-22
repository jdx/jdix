use super::{Error, LargeSource, Nix2_36, Value};
use jdix_store::source::{nar_from_files, nar_hash};

// The expected values come from the same expressions in Nix 2.36.0.
fn evaluate(expr: &str) -> Result<Value, Error> {
    let big = format!("#{}\nx", " ".repeat(500_000));
    let files = [
        ("big.nix", big.as_str()),
        ("builtins.nix", "builtins ? add"),
        ("closure.nix", "a: map (b: a + b + x) [ 1 2 ]"),
        ("dir/default.nix", "{ d = x; }"),
        ("divide.nix", "6 / 2"),
        ("find.nix", "<foo>"),
        ("less.nix", "1 < 2"),
        ("lib.nix", "{ a = y; b = map; }"),
        ("map.nix", "map"),
        ("minus.nix", "3 - 2"),
        ("negate.nix", "-x"),
        ("nested.nix", "import ./x.nix"),
        ("nested-minus.nix", "[ (import ./minus.nix) (3 - 2) ]"),
        ("one.nix", "1"),
        ("order.nix", "[ (2 <= 1) (2 > 1) (2 >= 1) ]"),
        ("scoped.nix", "scopedImport { x = 7; } ./x.nix"),
        (
            "shadow.nix",
            "[ x (let x = 2; in x) ((x: x) 3) (({ x }: x) { x = 4; }) (with { x = 5; }; x) ]",
        ),
        ("times.nix", "3 * 2"),
        ("undefined.nix", "if false then z else 1"),
        ("with.nix", "with s; [ x y ]"),
        ("x.nix", "x"),
    ];
    let nar = nar_from_files(files.map(|(name, text)| (name, text.as_bytes(), false))).unwrap();
    let source = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
    Nix2_36.evaluate_archive(expr, &source)
}

fn check(cases: &[(&str, &str)]) {
    for (expr, expected) in cases {
        let expected = evaluate(expected).unwrap();
        assert_eq!(evaluate(expr), Ok(expected), "{expr}");
    }
}

#[test]
fn a_scope_adds_lexical_names_over_the_globals() {
    check(&[
        ("scopedImport { x = 1; } ./x.nix", "1"),
        ("builtins.scopedImport { x = 1; } ./x.nix", "1"),
        ("builtins.scopedImport { map = 1; } ./map.nix", "1"),
        ("builtins.scopedImport { } ./builtins.nix", "true"),
        (
            "builtins.scopedImport { builtins = { }; } ./builtins.nix",
            "false",
        ),
        // Bindings in the file win over the scope, and the scope over `with`.
        (
            "builtins.scopedImport { x = 1; } ./shadow.nix",
            "[ 1 2 3 4 1 ]",
        ),
        (
            "builtins.scopedImport { s = { x = 5; y = 6; }; x = 7; } ./with.nix",
            "[ 7 6 ]",
        ),
        (
            "builtins.scopedImport { x = 10; } ./closure.nix 5",
            "[ 16 17 ]",
        ),
        ("builtins.scopedImport { z = 1; } ./undefined.nix", "1"),
        (
            "let s = { lib = builtins.scopedImport s ./lib.nix; y = 8; }; in s.lib.a",
            "8",
        ),
    ]);
    assert_eq!(
        evaluate("builtins.scopedImport { x = 1; } ./undefined.nix"),
        Err(Error::Undefined("z".into()))
    );
    assert_eq!(
        evaluate("let x = 1; in builtins.scopedImport { } ./x.nix"),
        Err(Error::Undefined("x".into()))
    );
}

#[test]
fn nested_imports_see_the_globals_alone() {
    assert_eq!(
        evaluate("builtins.scopedImport { x = 1; } ./nested.nix"),
        Err(Error::Undefined("x".into()))
    );
    check(&[
        ("builtins.scopedImport { x = 1; } ./scoped.nix", "7"),
        (
            "builtins.scopedImport { import = builtins.scopedImport { x = 2; }; } ./nested.nix",
            "2",
        ),
    ]);
}

// All these calls share the syntax of a file, including its cached variable
// addresses, but none of them shares a scope.
#[test]
fn imports_of_one_file_never_share_names() {
    check(&[
        (
            "let f = s: builtins.scopedImport s ./x.nix; in [ (f { x = 1; }) (f { a = 0; x = 2; }) (f { x = 3; z = 0; }) ]",
            "[ 1 2 3 ]",
        ),
        (
            "let g = import ./map.nix (a: a) [ 1 ]; s = builtins.scopedImport { map = 2; } ./map.nix; in builtins.seq g [ g s ]",
            "[ [ 1 ] 2 ]",
        ),
        (
            "let g = import ./map.nix (a: a) [ 1 ]; s = builtins.scopedImport { map = 2; } ./map.nix; in builtins.seq s [ g s ]",
            "[ [ 1 ] 2 ]",
        ),
        (
            "let f = s: builtins.scopedImport s ./map.nix; e = f { } (a: a) [ 1 ]; in builtins.seq e [ e (f { map = 2; }) (f { a = 1; map = 3; }) ]",
            "[ [ 1 ] 2 3 ]",
        ),
        (
            "let f = x: builtins.scopedImport { inherit x; } ./closure.nix 0; in [ (f 1) (f 2) ]",
            "[ [ 2 3 ] [ 3 4 ] ]",
        ),
    ]);
}

#[test]
fn the_file_is_resolved_like_an_import() {
    check(&[
        ("builtins.scopedImport { x = 1; } ./dir", "{ d = 1; }"),
        (r#"builtins.scopedImport { x = 1; } "${./.}/x.nix""#, "1"),
        (
            "map (builtins.scopedImport { x = 2; }) [ ./x.nix ./dir ]",
            "[ 2 { d = 2; } ]",
        ),
    ]);
    for path in [
        "./missing.nix",
        r#""x.nix""#,
        "/etc/hostname",
        r#""/etc/hostname""#,
        "<nix/fetchurl.nix>",
        "5",
    ] {
        let expr = format!("builtins.scopedImport {{ x = 1; }} {path}");
        assert!(evaluate(&expr).is_err(), "{expr}");
    }
}

#[test]
fn the_scope_is_demanded_after_the_path_and_its_fields_stay_lazy() {
    let throw = |text: &str| Err(Error::Throw(text.into()));
    assert_eq!(
        evaluate(r#"builtins.scopedImport (throw "scope") (throw "path")"#),
        throw("path")
    );
    for file in ["./one.nix", "./missing.nix"] {
        assert_eq!(
            evaluate(&format!(r#"builtins.scopedImport (throw "scope") {file}"#)),
            throw("scope")
        );
    }
    assert!(matches!(
        evaluate("builtins.scopedImport 5 ./one.nix"),
        Err(Error::Type(_))
    ));
    check(&[
        (
            r#"builtins.scopedImport { x = throw "unused"; } ./one.nix"#,
            "1",
        ),
        (
            r#"builtins.isFunction (builtins.scopedImport (throw "scope"))"#,
            "true",
        ),
        ("builtins.functionArgs builtins.scopedImport", "{ }"),
    ]);
}

// Nix takes these names from the scope for operators and `<name>`.
#[test]
fn a_scope_can_replace_operators_and_lookup_paths() {
    check(&[
        (
            "builtins.scopedImport { __lessThan = a: b: [ a b ]; } ./less.nix",
            "[ 1 2 ]",
        ),
        (
            "builtins.scopedImport { __findFile = a: b: [ a b ]; } ./find.nix",
            r#"[ [ ] "foo" ]"#,
        ),
        (
            "builtins.scopedImport { __findFile = a: b: [ a b ]; __nixPath = 3; } ./find.nix",
            r#"[ 3 "foo" ]"#,
        ),
        (
            "let n = \"__\" + \"sub\"; in [
              (builtins.scopedImport { ${n} = a: b: [ a b ]; } ./minus.nix)
              (import ./minus.nix)
            ]",
            "[ [ 3 2 ] 1 ]",
        ),
        (
            "builtins.scopedImport { __mul = a: b: [ a b ]; } ./times.nix",
            "[ 3 2 ]",
        ),
        (
            "builtins.scopedImport { __div = a: b: [ a b ]; } ./divide.nix",
            "[ 6 2 ]",
        ),
        (
            "builtins.scopedImport { x = 5; __sub = a: b: [ a b ]; } ./negate.nix",
            "[ 0 5 ]",
        ),
        (
            "builtins.scopedImport { __lessThan = a: b: true; } ./order.nix",
            "[ false true false ]",
        ),
        // A file imported from there sees the globals alone.
        (
            "builtins.scopedImport { __sub = a: b: [ a b ]; } ./nested-minus.nix",
            "[ 1 [ 3 2 ] ]",
        ),
    ]);
    // Nix would search the list, which this evaluator cannot do.
    let expr = "builtins.tryEval (builtins.scopedImport { __nixPath = [ ]; } ./find.nix)";
    assert_eq!(
        evaluate(expr),
        Err(Error::Unsupported("redefined __nixPath"))
    );
}

#[test]
fn repeated_calls_spend_the_shared_work_budget() {
    let calls = |count: usize| {
        evaluate(&format!(
            "builtins.foldl' (a: x: a + builtins.scopedImport {{ inherit x; }} ./big.nix) 0 (builtins.genList (x: x) {count})"
        ))
    };
    assert_eq!(calls(3), Ok(Value::Int(3)));
    assert_eq!(calls(10_000), Err(Error::Limit));
}
