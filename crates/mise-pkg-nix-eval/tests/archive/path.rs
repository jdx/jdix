use super::{Error, LargeSource, Nix2_36, PIN, Value, file, fixture, tokens};
use mise_pkg_nix_eval::ArchiveProfile;

#[test]
fn recursive_source_names_and_context_match_nix_2_36() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let expr = r#"
        let
          copy = path: builtins.path { inherit path; recursive = true; name = "renamed"; };
          dir = copy ./lib;
        in
          dir == "/nix/store/3390qdjbg3cr1kvznjfv8n59klbrk05m-renamed"
          && builtins.getContext dir == { "/nix/store/3390qdjbg3cr1kvznjfv8n59klbrk05m-renamed" = { path = true; }; }
          && builtins.isString dir
          && copy ./lib/n == "/nix/store/lvb5wbs5c27f9xhzscwqqqqy7wss4g2l-renamed"
          && copy ./. == "/nix/store/gcj48dkl1qpzr33sb53ny09pb97xh3c2-renamed"
          && copy ./alias == "/nix/store/pd5gx65rh104fklg15mq7hllz88a68cz-renamed"
          && builtins.path {path = ./alias;} == "/nix/store/h18r5kqkiaj0s7ljvwdskdcwgjqn009i-alias"
          && builtins.path {path = ./alias;} != "${./alias}"
          && __path { path = ./lib; } == "${./lib}"
          && builtins.path { path = ./lib; name = ""; } == "${./lib}"
          && builtins.path { path = ./.; } ==
            "/nix/store/r8ncfngfb4bjl4x70n1mjjvgnlrmrhg0-p9v9mhmxjzjyq54pvqf4d41182axa4vv-source"
    "#;
    assert_eq!(
        Nix2_36.evaluate_archive(expr, &source),
        Ok(Value::Bool(true))
    );
}

#[test]
fn copies_reject_unsupported_options_and_cannot_open_files() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let eval = |expr: &str| Nix2_36.evaluate_archive(expr, &source);
    for expr in [
        "builtins.path ./lib",
        "builtins.path {}",
        "builtins.path { path = ./lib; recursive = false; }",
        "builtins.path { path = ./lib; recursive = 1; }",
        "builtins.path { path = ./lib; filter = _: _: true; }",
        r#"builtins.path { path = ./lib; sha256 = ""; }"#,
        r#"builtins.path { path = ./lib; name = "../new"; }"#,
        "builtins.path { path = ./lib; name = 42; }",
        "builtins.path { path = ./lib; inherit (builtins) map; }",
        "builtins.path { path = ./missing; }",
        "builtins.path { path = ./escape; }",
        "builtins.path { path = /etc/passwd; }",
        "builtins.path { path = toString ./lib; }",
        "builtins.path { path = builtins.path { path = ./lib; }; }",
        "import (builtins.path { path = ./lib; })",
        "builtins.readFile (builtins.path { path = ./lib/n; })",
    ] {
        assert!(eval(expr).is_err(), "{expr}");
    }
    assert!(
        Nix2_36
            .evaluate("builtins.isFunction builtins.path")
            .is_err()
    );
}

#[test]
fn only_imported_nixpkgs_modules_can_use_two_mib() {
    let mut nar = Vec::new();
    tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
    file(
        &mut nar,
        "ok",
        format!("{}3", " ".repeat((2 << 20) - 1)).as_bytes(),
    );
    file(
        &mut nar,
        "over",
        format!("{}4", " ".repeat(2 << 20)).as_bytes(),
    );
    tokens(&mut nar, &[b")"]);
    let source =
        LargeSource::verify(&nar, "sha256-zlfICuzBPlCBIwOaCDmdwCWjUe7STp7Uq2f8UUaeun8=").unwrap();
    let large =
        |expr: &str| Nix2_36.evaluate_archive_with_profile(expr, &source, ArchiveProfile::Nixpkgs);
    assert_eq!(large("import ./ok"), Ok(Value::Int(3)));
    assert_eq!(large("import ./over"), Err(Error::Limit));
    assert_eq!(
        Nix2_36.evaluate_archive("import ./ok", &source),
        Err(Error::Limit)
    );
}
