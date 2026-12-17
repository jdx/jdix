use mise_pkg_nix_eval::{CompatibilityTarget, Error, Value, evaluate};

#[test]
fn lookup_paths_parse_and_fail_without_a_search_path() {
    for (expr, name) in [
        ("<nixpkgs>", "nixpkgs"),
        ("<nixpkgs-overlays>", "nixpkgs-overlays"),
        ("<nixpkgs/lib>", "nixpkgs/lib"),
        ("<a.b/c_d/e+f/1>", "a.b/c_d/e+f/1"),
        ("toString <x>", "x"),
        ("(x: x) <x>", "x"),
        ("[ <x> ]", "x"),
        ("let p = <x>; in p", "x"),
        ("<x> + 1", "x"),
    ] {
        for result in [evaluate(expr), CompatibilityTarget::Nix2_36.evaluate(expr)] {
            assert_eq!(result, Err(Error::LookupPath(name.into())), "{expr}");
        }
    }
    // An unused lookup path is never evaluated.
    assert_eq!(evaluate("let p = <nixpkgs>; in 1"), Ok(Value::Int(1)));
    assert_eq!(evaluate("if true then 1 else <nixpkgs>"), Ok(Value::Int(1)));
}

#[test]
fn lookup_paths_never_consult_the_environment() {
    // Even a variable that is set in the test process is ignored.
    assert!(std::env::var_os("PATH").is_some());
    for expr in ["<PATH>", "<HOME>", "<nixpkgs>"] {
        assert!(
            matches!(evaluate(expr), Err(Error::LookupPath(_))),
            "{expr}"
        );
    }
}

#[test]
fn comparisons_still_lex_as_operators() {
    for expr in [
        "let a = 1; b = 2; in a<b",
        "let a = 1; b = 2; in a < b && b > a",
        "let a = 1; b = 2; in a<b && b>a",
        "1<2",
        "let a = 1; in a <= 2",
    ] {
        assert_eq!(evaluate(expr), Ok(Value::Bool(true)), "{expr}");
    }
}

#[test]
fn malformed_or_builtin_lookup_paths_stay_unsupported() {
    for expr in ["<a//b>", "</a>", "<nix>", "<nix/other.nix>"] {
        assert_eq!(
            evaluate(expr),
            Err(Error::Unsupported("search paths")),
            "{expr}"
        );
    }
    for expr in ["<a/>", "<>", "< a >"] {
        assert!(evaluate(expr).is_err(), "{expr}");
    }
}
