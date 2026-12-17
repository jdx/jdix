use super::{Error, LargeSource, Nix2_36, PIN, Value, entry, file, fixture, link, tokens};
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
        "builtins.path { path = ./lib; filter = _: _: 1; }",
        "builtins.path { path = ./lib/n; filter = null; }",
        "builtins.path { path = /etc/passwd; filter = _: _: true; }",
        "builtins.readFile (builtins.path { path = ./lib; filter = _: _: true; })",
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
fn filtered_paths_match_nix_2_36() {
    let mut nar = Vec::new();
    tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
    link(&mut nar, "alias", b"child");
    entry(&mut nar, "child", b"directory");
    file(&mut nar, "keep", b"three");
    file(&mut nar, "never", b"no");
    tokens(&mut nar, &[b")", b")"]);
    file(&mut nar, "drop", b"two");
    file(&mut nar, "keep", b"one");
    link(&mut nar, "link", b"keep");
    tokens(&mut nar, &[b")"]);
    let source = LargeSource::verify(&nar, &mise_pkg_store::source::nar_hash(&nar)).unwrap();
    assert_eq!(
        source.source_path().unwrap(),
        "/nix/store/8447gjl9k3kyw09rqgj2iciqi249bscp-source"
    );
    assert_eq!(
        Nix2_36.evaluate_archive(r#"
          let
            copy = path: filter: builtins.path { inherit path filter; name = "filtered"; };
            name = builtins.baseNameOf;
            pruned = copy ./. (p: t: if name p == "never" then abort "unvisited" else name p != "drop" && t != "directory");
            nested = copy ./. (p: t: name p == "child" || name p == "keep" || (name p == "link" && t == "symlink"));
            alias = copy ./alias (p: t: t == "regular" && builtins.dirOf p == (toString ./. + "/child"));
            file = copy ./keep (_: _: abort "root does not call the filter");
          in [ pruned (copy ./. (_: t: t == "directory")) nested alias file (builtins.hasContext nested) ]
        "#, &source),
        Ok(Value::List(vec![
            Value::String("/nix/store/30nac3md86g9sxjfprjlyj6sdsbjw2l1-filtered".into()),
            Value::String("/nix/store/q2z1brad8wsh04rk83dr61a0ibc8cf17-filtered".into()),
            Value::String("/nix/store/lxxqqr4bflzx4q744mccy19zlff2v64y-filtered".into()),
            Value::String("/nix/store/329pwrnndini5khgnn35llmd76ia8461-filtered".into()),
            Value::String("/nix/store/nkbgkqih2cv50scqgrzbn2dkcaix08gl-filtered".into()),
            Value::Bool(true),
        ])),
    );
    assert_eq!(
        Nix2_36.evaluate_archive(
            r#"builtins.path { path = ./.; filter = _: _: throw "from filter"; }"#,
            &source
        ),
        Err(Error::Throw("from filter".into())),
    );
}

#[test]
fn retained_file_bytes_share_the_evaluation_work_budget() {
    let mut nar = Vec::new();
    tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
    file(&mut nar, "big", &vec![0; 5 << 20]);
    tokens(&mut nar, &[b")"]);
    let source = LargeSource::verify(&nar, &mise_pkg_store::source::nar_hash(&nar)).unwrap();
    assert_eq!(
        Nix2_36.evaluate_archive(
            "builtins.path { path = ./.; filter = _: _: true; }",
            &source
        ),
        Err(Error::Limit),
    );
    assert!(
        Nix2_36
            .evaluate_archive(
                "builtins.path { path = ./.; filter = _: _: false; }",
                &source
            )
            .is_ok()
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
