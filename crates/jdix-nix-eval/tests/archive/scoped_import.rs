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
        ("find.nix", "<foo>"),
        ("less.nix", "1 < 2"),
        ("lib.nix", "{ a = y; b = map; }"),
        ("map.nix", "map"),
        ("nested.nix", "import ./x.nix"),
        ("one.nix", "1"),
        ("scoped.nix", "scopedImport { x = 7; } ./x.nix"),
        (
            "shadow.nix",
            "[ x (let x = 2; in x) ((x: x) 3) (({ x }: x) { x = 4; }) (with { x = 5; }; x) ]",
        ),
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
fn scopes_that_change_the_meaning_of_syntax_are_refused() {
    for (scope, file) in [
        ("__lessThan = a: b: false;", "less.nix"),
        ("__findFile = a: b: b;", "find.nix"),
        ("__nixPath = [ ];", "find.nix"),
        ("__sub = a: b: 99;", "one.nix"),
        ("__mul = a: b: 99;", "one.nix"),
        ("__div = a: b: 99;", "one.nix"),
    ] {
        let expr = format!("builtins.tryEval (builtins.scopedImport {{ {scope} }} ./{file})");
        assert!(
            matches!(evaluate(&expr), Err(Error::Unsupported(_))),
            "{expr}"
        );
    }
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
