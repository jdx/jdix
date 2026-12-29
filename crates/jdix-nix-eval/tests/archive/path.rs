use super::nar::{Node, tree};
use super::{Error, LargeSource, Nix2_36, PIN, Value, entry, file, fixture, link, tokens};
use jdix_nix_eval::ArchiveProfile;
use jdix_store::source::{SourceTrace, nar_hash};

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
        r#"builtins.path { path = ./lib; sha256 = ""; }"#,
        r#"builtins.path { path = ./lib; name = "../new"; }"#,
        "builtins.path { path = ./lib; name = 42; }",
        "builtins.path { path = ./lib; inherit (builtins) map; }",
        "builtins.path { path = ./missing; }",
        "builtins.path { path = ./escape; }",
        "builtins.path { path = /etc/passwd; }",
        "builtins.path { path = toString ./lib; }",
        "builtins.path { path = toString ./lib; filter = _: _: true; }",
        "builtins.path { path = ./lib; filter = null; }",
        "builtins.path { path = ./lib; filter = { }; }",
        "builtins.path { path = ./lib; filter = _: true; }",
        "builtins.path { path = ./lib; filter = _: _: 1; }",
        "builtins.path { path = ./missing; filter = _: _: true; }",
        "builtins.path { path = ./escape; filter = _: _: true; }",
        r#"builtins.path { path = ./lib; name = "../new"; filter = _: _: true; }"#,
        "builtins.readFile (builtins.path { path = ./lib/n; filter = _: _: true; })",
        "builtins.path { path = builtins.path { path = ./lib; }; }",
        "import (builtins.path { path = ./lib; })",
        "builtins.readFile (builtins.path { path = ./lib/n; })",
    ] {
        assert!(eval(expr).is_err(), "{expr}");
    }
    // Supported attributes are checked first, and nothing reads the source.
    for (attrs, feature) in [
        ("recursive = false;", "flat builtins.path"),
        (r#"sha256 = "";"#, "sha256 for builtins.path"),
        ("sha256 = null;", "sha256 for builtins.path"),
    ] {
        for filter in ["", r#"filter = _: _: throw "called";"#] {
            let expr = format!("builtins.path {{ path = ./missing; {filter} {attrs} }}");
            assert_eq!(eval(&expr), Err(Error::Unsupported(feature)), "{expr}");
        }
    }
    assert!(
        Nix2_36
            .evaluate("builtins.isFunction builtins.path")
            .is_err()
    );
}

fn filtered_fixture() -> Vec<u8> {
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
    nar
}

// Nix 2.36 reads a filtered copy like any store path, as in
// `readFile "${lib.fileset.toSource { ... }}/VERSION"`. Only kept entries
// are visible.
#[test]
fn reads_inside_filtered_copies_see_only_kept_entries() {
    let nar = filtered_fixture();
    let source = LargeSource::verify(&nar, &jdix_store::source::nar_hash(&nar)).unwrap();
    let eval = |expr: &str| {
        let expr = format!(
            r#"
              let
                copy = path: filter: builtins.path {{ inherit path filter; name = "filtered"; }};
                name = builtins.baseNameOf;
                pruned = copy ./. (p: t: name p != "drop" && name p != "child");
                nested = copy ./. (p: t: name p == "child" || name p == "keep" || name p == "link");
                source = builtins.filterSource (p: t: name p != "drop") ./.;
              in {expr}
            "#
        );
        Nix2_36.evaluate_archive(&expr, &source)
    };
    assert_eq!(
        eval(
            r#"[
              (builtins.readFile "${pruned}/keep")
              (builtins.readFile "${pruned}/link")
              (builtins.readFile "${nested}/child/keep")
              (builtins.readFile "${source + "/child"}/keep")
              (builtins.hashFile "sha256" "${nested}/keep")
              (builtins.pathExists "${pruned}/drop")
              (builtins.pathExists "${pruned}/child")
              (builtins.pathExists "${nested}/child/never")
              (builtins.readFileType "${nested}/child")
              (builtins.attrNames (builtins.readDir pruned))
              (builtins.readDir "${nested}/child")
              (builtins.readDir source)
            ]"#
        ),
        Ok(Value::List(vec![
            Value::String("one".into()),
            Value::String("one".into()),
            Value::String("three".into()),
            Value::String("three".into()),
            Value::String(
                "7692c3ad3540bb803c020b3aee66cd8887123234ea0c6e7143c0add73ff431ed".into()
            ),
            Value::Bool(false),
            Value::Bool(false),
            Value::Bool(false),
            Value::String("directory".into()),
            Value::List(vec![
                Value::String("alias".into()),
                Value::String("keep".into()),
                Value::String("link".into()),
            ]),
            Value::Attrs(
                [("keep".to_owned(), Value::String("regular".into()))]
                    .into_iter()
                    .collect()
            ),
            Value::Attrs(
                [
                    ("alias", "symlink"),
                    ("child", "directory"),
                    ("keep", "regular"),
                    ("link", "symlink")
                ]
                .into_iter()
                .map(|(k, v)| (k.to_owned(), Value::String(v.into())))
                .collect()
            ),
        ])),
    );
    for expr in [
        r#"builtins.readFile "${pruned}/drop""#,
        r#"builtins.readFile "${pruned}/alias/keep""#,
        r#"builtins.readFile "${nested}/child/never""#,
        r#"builtins.readFile "${pruned}/../keep""#,
        // The subdirectory has no default.nix.
        r#"import "${nested}/child""#,
    ] {
        assert!(eval(expr).is_err(), "{expr}");
    }
}

// A module inside a filtered copy can read through a string made from its
// own root, as `"${./.}/keep"`, outside closure evaluation too.
#[test]
fn modules_in_filtered_copies_read_through_their_own_root() {
    let mut nar = Vec::new();
    tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
    file(&mut nar, "drop", b"two");
    file(&mut nar, "keep", b"one");
    file(&mut nar, "mod.nix", br#"builtins.readFile "${./.}/keep""#);
    tokens(&mut nar, &[b")"]);
    let source = LargeSource::verify(&nar, &jdix_store::source::nar_hash(&nar)).unwrap();
    assert_eq!(
        Nix2_36.evaluate_archive(
            r#"import "${builtins.path {
              path = ./.;
              name = "filtered";
              filter = p: t: builtins.baseNameOf p != "drop";
            }}/mod.nix""#,
            &source,
        ),
        Ok(Value::String("one".into())),
    );
}

// Stock Nix 2.36.0. `/. + text` names the root of a filtered copy when the
// text was issued for it. Interpolating that root keeps its whole name.
#[test]
fn the_text_of_a_filtered_copy_names_its_root() {
    let nar = filtered_fixture();
    let source = LargeSource::verify(&nar, &jdix_store::source::nar_hash(&nar)).unwrap();
    let eval = |expr: &str| {
        let expr = format!(
            r#"
              let
                view = builtins.path {{
                  path = ./.;
                  name = "filtered";
                  filter = p: t: baseNameOf p != "drop";
                }};
                text = builtins.unsafeDiscardStringContext view;
                root = /. + text;
              in {expr}
            "#
        );
        Nix2_36.evaluate_archive(&expr, &source)
    };
    assert_eq!(
        eval(
            r#"builtins.isPath root && toString root == text
              && builtins.readFile (root + "/keep") == "one"
              && builtins.readDir root == builtins.readDir view
              && !(builtins.pathExists (root + "/drop"))
              && "${root}" == builtins.path { path = root; name = baseNameOf text; }"#
        ),
        Ok(Value::Bool(true))
    );
    for expr in [
        r#"builtins.readFile (root + "/drop")"#,
        r#"builtins.readFile (root + "/../keep")"#,
        r#"builtins.readDir (/. + (text + "-other"))"#,
        // An archive root's copy can lack the hash that Nix keeps in its name.
        r#""${/. + toString ./.}""#,
    ] {
        assert!(eval(expr).is_err(), "{expr}");
    }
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

#[test]
fn filter_source_matches_nix_2_36() {
    let nar = filtered_fixture();
    let source = LargeSource::verify(&nar, &jdix_store::source::nar_hash(&nar)).unwrap();
    let expr = r#"
      let
        copy = builtins.filterSource;
        name = builtins.baseNameOf;
        all = _: _: true;
        pruned = copy (p: t: if name p == "never" then abort "unvisited" else t != "directory" && name p != "drop") ./.;
        nested = copy (p: t: name p == "keep" || name p == "child" || (name p == "link" && t == "symlink")) ./.;
        alias = copy (p: t: t == "regular" && builtins.dirOf p == (toString ./. + "/child")) ./alias;
        child = copy { __functor = _: all; } { outPath = "${./.}/child"; };
      in
        pruned == "/nix/store/r4haq2rrmmsq2cz4yr4v1l8dxvbj3y92-8447gjl9k3kyw09rqgj2iciqi249bscp-source"
        && nested == "/nix/store/8bcchj56zsk1l0hagar01s63kk3mg509-8447gjl9k3kyw09rqgj2iciqi249bscp-source"
        && alias == "/nix/store/kd2mbn9ggqz93dc41jwxaln8gmdy6l44-alias"
        && copy all ./link == "/nix/store/njbbb7adx45z8scs7w72anhdwhhx7kcj-link"
        && copy (_: _: abort "root") ./keep == "/nix/store/a8g36psvknbjsii8mmwg3kv6fzvx9wl2-keep"
        && child == __filterSource (p: t: builtins.isString p && !(builtins.hasContext p) && t == "regular") ./child
        && builtins.isString child
        && builtins.getContext child == { "/nix/store/c7w7r5pa1s5v4n8q8wmz5nyw9vbngzhi-child" = { path = true; }; }
    "#;
    assert_eq!(
        Nix2_36.evaluate_archive(expr, &source),
        Ok(Value::Bool(true))
    );
}

#[test]
fn filter_source_forces_the_path_first_and_keeps_archive_authority() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let eval = |expr: &str| Nix2_36.evaluate_archive(expr, &source);
    assert_eq!(
        eval(r#"builtins.isFunction (builtins.filterSource (throw "lazy"))"#),
        Ok(Value::Bool(true))
    );
    assert_eq!(
        eval(r#"builtins.filterSource (throw "predicate") (throw "path")"#),
        Err(Error::Throw("path".into()))
    );
    assert_eq!(
        eval(r#"builtins.filterSource (throw "predicate") ./missing"#),
        Err(Error::Throw("predicate".into()))
    );
    for expr in [
        "builtins.filterSource null ./lib/n",
        "builtins.filterSource (_: _: 1) ./lib",
        "builtins.filterSource (_: _: true) ./escape",
        "builtins.filterSource (_: _: true) /outside",
        "builtins.filterSource (_: _: true) (toString ./lib)",
        "builtins.readFile (builtins.filterSource (_: _: true) ./lib/n)",
    ] {
        assert!(eval(expr).is_err(), "{expr}");
    }
    assert!(
        Nix2_36
            .evaluate("builtins.isFunction builtins.filterSource")
            .is_err()
    );
}

#[test]
fn closure_hashes_lexical_patch_names_without_authorizing_new_reads() {
    use jdix_nix_eval::verified::flake_closure;
    use std::collections::BTreeMap;

    // The same names and derivation were measured with offline Nix 2.36.0.
    let flake = r#"{
  outputs = { self }: {
    packages.x86_64-linux.default = let
      dir = toString ./patches;
      file = "example.patch";
    in derivation {
      name = "patch";
      system = "x86_64-linux";
      builder = "/never";
      src = builtins.path { name = baseNameOf file; path = "${dir}/${file}"; };
      renamed = builtins.path { name = "renamed"; path = dir + "/" + file; };
    };
  };
}
"#;
    let plan = |text: &str| {
        let mut nar = Vec::new();
        tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
        link(&mut nar, "alias", b"patches");
        file(&mut nar, "flake.nix", text.as_bytes());
        link(&mut nar, "link", b"patches/example.patch");
        entry(&mut nar, "patches", b"directory");
        file(&mut nar, "example.patch", b"example");
        tokens(&mut nar, &[b")", b")", b")"]);
        let root = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
        let lock = r#"{"version":7,"root":"root","nodes":{"root":{}}}"#;
        flake_closure(lock, &root, &BTreeMap::new(), "x86_64-linux", "default")
    };
    let closure = plan(flake).unwrap();
    assert_eq!(
        closure.drv_path,
        "/nix/store/a6hjzialp9dphmgqz9ay9xbgnv6551bx-patch.drv"
    );
    let env = &closure.derivations[&closure.drv_path].json["env"];
    assert_eq!(
        env["src"],
        "/nix/store/jlxqpznn87pbs20bm26gz7pg11lm8mhn-example.patch"
    );
    assert_eq!(
        env["renamed"],
        "/nix/store/4q4ck4rhz7p7fhn6wq99g8bqj0b2wij1-renamed"
    );
    let src = env["src"].as_str().unwrap();
    let renamed = env["renamed"].as_str().unwrap();
    assert_eq!(
        closure
            .generated_sources
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        [renamed, src]
    );
    let mut patch = Vec::new();
    tokens(
        &mut patch,
        &[
            b"nix-archive-1",
            b"(",
            b"type",
            b"regular",
            b"contents",
            b"example",
            b")",
        ],
    );
    assert_eq!(closure.generated_sources[src], patch);
    assert_eq!(closure.generated_sources[renamed], patch);

    for expr in [
        "dir",
        "toString ./link",
        "toString ./alias/example.patch",
        r#"dir + "/../flake.nix""#,
        r#""/etc/passwd""#,
        r#"toString ./flake.nix; filter = _: _: true"#,
    ] {
        assert!(
            plan(&flake.replace(r#""${dir}/${file}""#, expr)).is_err(),
            "{expr}"
        );
    }
    for op in [
        "import",
        "builtins.readFile",
        "builtins.filterSource (_: _: true)",
    ] {
        for value in [
            "(toString ./flake.nix)",
            "(builtins.path { path = toString ./flake.nix; })",
        ] {
            // Only an issued lexical string permits file access. Hashing a
            // patch never extends that permission to the resulting path.
            let input = flake.replace(
                "dir + \"/\" + file",
                &format!("builtins.seq ({op} {value}) ./flake.nix"),
            );
            let lexical_read =
                matches!(op, "builtins.readFile" | "import") && value == "(toString ./flake.nix)";
            assert_eq!(plan(&input).is_ok(), lexical_read, "{op} {value}");
        }
    }
}

// nixpkgs 25.11 and 26.05 name LLVM's patches so, and nixpkgs is evaluated directly for a tool.
#[test]
fn direct_evaluation_hashes_lexical_patch_names_too() {
    let mut nar = Vec::new();
    tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
    link(&mut nar, "alias", b"patches");
    file(&mut nar, "flake.nix", b"1");
    link(&mut nar, "link", b"patches/example.patch");
    entry(&mut nar, "patches", b"directory");
    file(&mut nar, "example.patch", b"example");
    tokens(&mut nar, &[b")", b")", b")"]);
    let source = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
    let eval = |expr: &str| Nix2_36.evaluate_archive(expr, &source);
    // The names that Nix 2.36.0 gave in the test above.
    let expr = r#"let
      dir = toString ./patches;
      file = "example.patch";
      src = builtins.path { name = baseNameOf file; path = "${dir}/${file}"; };
    in src == "/nix/store/jlxqpznn87pbs20bm26gz7pg11lm8mhn-example.patch"
      && src == "${./patches/example.patch}"
      && builtins.getContext src == builtins.getContext "${./patches/example.patch}"
      && builtins.path { name = "renamed"; path = dir + "/" + file; }
        == "/nix/store/4q4ck4rhz7p7fhn6wq99g8bqj0b2wij1-renamed""#;
    assert_eq!(eval(expr), Ok(Value::Bool(true)));
    for path in [
        "toString ./.",
        "toString ./patches",
        "toString ./link",
        "toString ./alias/example.patch",
        "toString ./patches/missing",
        r#"toString ./patches + "/../flake.nix""#,
        r#"toString ./. + "-other/flake.nix""#,
        r#""flake.nix""#,
        r#""/etc/passwd""#,
        r#""/nix/store/jlxqpznn87pbs20bm26gz7pg11lm8mhn-example.patch""#,
        "toString ./flake.nix; filter = _: _: true",
    ] {
        assert!(
            eval(&format!("builtins.path {{ path = {path}; }}")).is_err(),
            "{path}"
        );
    }
    // Hashing a file does not let anything read it by that name.
    for op in ["import", "builtins.readFile", "builtins.readDir"] {
        for path in [
            "toString ./flake.nix",
            "builtins.path { path = toString ./flake.nix; }",
        ] {
            assert!(eval(&format!("{op} ({path})")).is_err(), "{op} {path}");
        }
    }
}

#[test]
fn filter_callbacks_can_query_archive_paths_and_keep_confinement() {
    let mut nar = Vec::new();
    tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
    entry(&mut nar, "child", b"directory");
    file(&mut nar, "keep", b"ok");
    tokens(&mut nar, &[b")", b")"]);
    link(&mut nar, "dangling", b"absent");
    link(&mut nar, "dirlink", b"child");
    entry(&mut nar, "empty", b"directory");
    tokens(&mut nar, &[b")", b")"]);
    link(&mut nar, "filelink", b"regular");
    file(&mut nar, "regular", b"data");
    tokens(&mut nar, &[b")"]);
    let hash = nar_hash(&nar);
    let source = LargeSource::verify(&nar, &hash).unwrap();

    // PostgREST / gitignore.nix pattern: filterSource calls readDir on directories.
    let read_dir_filter = r#"
      let
        filtered = builtins.filterSource (path: type:
          type != "directory" || (builtins.readDir path) ? keep
        ) ./.;
      in builtins.attrNames (builtins.readDir filtered)
    "#;
    assert_eq!(
        Nix2_36.evaluate_archive(read_dir_filter, &source),
        Ok(Value::List(vec![
            Value::String("child".into()),
            Value::String("dangling".into()),
            Value::String("dirlink".into()),
            Value::String("filelink".into()),
            Value::String("regular".into()),
        ])),
    );

    // NixOS/nix pattern: exclude directory symlinks via pathExists "${path}/."
    // while keeping regular files, directories, file symlinks, and dangling symlinks.
    let dir_symlink_filter = r#"
      let
        filtered = builtins.path {
          name = "filtered";
          path = ./.;
          filter = path: type:
            type != "symlink" || !builtins.pathExists "${path}/.";
        };
      in builtins.attrNames (builtins.readDir filtered)
    "#;
    assert_eq!(
        Nix2_36.evaluate_archive(dir_symlink_filter, &source),
        Ok(Value::List(vec![
            Value::String("child".into()),
            Value::String("dangling".into()),
            Value::String("empty".into()),
            Value::String("filelink".into()),
            Value::String("regular".into()),
        ])),
    );

    // Confinement inside filter callbacks: escapes and host/unissued store paths fail closed.
    for expr in [
        r#"builtins.filterSource (path: _: builtins.seq (builtins.readDir (path + "/../../outside")) true) ./."#,
        r#"builtins.filterSource (path: _: builtins.seq (builtins.pathExists (path + "/../../outside")) true) ./."#,
        r#"builtins.filterSource (_: _: builtins.seq (builtins.readDir "/etc") true) ./."#,
        r#"builtins.filterSource (_: _: builtins.seq (builtins.pathExists "/nix/store/00000000000000000000000000000000-x") true) ./."#,
    ] {
        assert!(Nix2_36.evaluate_archive(expr, &source).is_err(), "{expr}");
    }

    // baseNameOf path inside a filter still avoids recording traced tree identity.
    let trace = SourceTrace::new();
    let traced = LargeSource::verify(&nar, &hash).unwrap().traced(&trace);
    assert!(
        Nix2_36
            .evaluate_archive(
                r#"builtins.path { name = "filtered"; path = ./.; filter = p: _: builtins.baseNameOf p != "empty"; }"#,
                &traced,
            )
            .is_ok()
    );
    assert!(!trace.reads().identity);
}

// Evaluate one copy, with `./` as the root of the tree.
fn evaluate(nar: &[u8], expr: &str) -> Result<Value, Error> {
    let source = LargeSource::verify(nar, &nar_hash(nar)).unwrap();
    Nix2_36.evaluate_archive(expr, &source)
}

fn text(value: &str) -> Result<Value, Error> {
    Ok(Value::String(value.into()))
}

// The evaluator prints no trace, so observe the order of the calls through
// errors. For each expected call, evaluate once with a filter that throws at
// that call and every later one. Only the earliest of them can surface.
// `FILTER` in `copy` stands for that filter, which returns `keep` before.
fn assert_calls(nar: &[u8], copy: &str, keep: &str, calls: &[&str], result: &str) {
    let source = LargeSource::verify(nar, &nar_hash(nar)).unwrap();
    let root = source.source_path().unwrap();
    let calls: Vec<_> = calls
        .iter()
        .map(|call| {
            let (kind, path) = call.split_once(' ').unwrap();
            format!("{kind} {root}/{path}")
        })
        .collect();
    let list = |calls: &[String]| {
        calls
            .iter()
            .map(|c| format!("\"{c}\" "))
            .collect::<String>()
    };
    for at in 0..=calls.len() {
        let filter = format!(
            r#"(p: t: let call = "${{t}} ${{p}}"; in
              if builtins.hasContext call then abort "context"
              else if builtins.elem call [ {} ] then {keep}
              else if builtins.elem call [ {} ] then throw call
              else abort "unexpected ${{call}}")"#,
            list(&calls[..at]),
            list(&calls[at..]),
        );
        let expected = match calls.get(at) {
            Some(call) => Err(Error::Throw(call.clone())),
            None => text(result),
        };
        let expr = copy.replace("FILTER", &filter);
        assert_eq!(Nix2_36.evaluate_archive(&expr, &source), expected, "{copy}");
    }
}

// The store paths, calls and arguments in the tests below were observed
// with Nix 2.36.0 on the same trees.
#[test]
fn filters_are_called_depth_first_in_name_order() {
    use Node::{Directory, File, Link};
    const PROJ: &str = "builtins.path { path = ./proj; filter = FILTER; }";
    let nested = tree(&[
        ("proj", Directory),
        ("proj/a", Directory),
        ("proj/a/x", File("")),
        ("proj/a/y", Directory),
        ("proj/a/y/q", File("")),
        ("proj/a/z", File("")),
        ("proj/b", File("")),
        ("proj/c", Directory),
        ("proj/c/x", File("")),
        ("proj/d", File("")),
    ]);
    assert_calls(
        &nested,
        PROJ,
        "true",
        &[
            "directory proj/a",
            "regular proj/a/x",
            "directory proj/a/y",
            "regular proj/a/y/q",
            "regular proj/a/z",
            "regular proj/b",
            "directory proj/c",
            "regular proj/c/x",
            "regular proj/d",
        ],
        "/nix/store/anj86c5c8sv452p0m1hrwv8rpy6ycq7j-proj",
    );
    let siblings = tree(&[
        ("proj", Directory),
        ("proj/foo", Directory),
        ("proj/foo/sub", File("")),
        ("proj/foo-bar", File("")),
        ("proj/foo.z", File("")),
        ("proj/foo0", File("")),
        ("proj/fo", File("")),
        ("proj/foo bar", File("")),
    ]);
    assert_calls(
        &siblings,
        PROJ,
        "true",
        &[
            "regular proj/fo",
            "directory proj/foo",
            "regular proj/foo/sub",
            "regular proj/foo bar",
            "regular proj/foo-bar",
            "regular proj/foo.z",
            "regular proj/foo0",
        ],
        "/nix/store/cr8bmfy0bs6ajwhzn6g831cbcy1bvxzr-proj",
    );
    let unicode = tree(&[
        ("proj", Directory),
        ("proj/z", File("")),
        ("proj/\u{e9}", File("")),
        ("proj/e\u{301}", File("")),
        ("proj/e", File("")),
        ("proj/\u{c9}", File("")),
        ("proj/\u{ff61}", File("")),
        ("proj/\u{10000}", File("")),
        ("proj/日本", File("")),
        ("proj/ß", File("")),
        ("proj/f", File("")),
    ]);
    assert_calls(
        &unicode,
        PROJ,
        "true",
        &[
            "regular proj/e",
            "regular proj/e\u{301}",
            "regular proj/f",
            "regular proj/z",
            "regular proj/\u{c9}",
            "regular proj/ß",
            "regular proj/\u{e9}",
            "regular proj/日本",
            "regular proj/\u{ff61}",
            "regular proj/\u{10000}",
        ],
        "/nix/store/8m6a0rf9b8xssh7p7nq65l4sipyxl4wn-proj",
    );
    // A link is one entry, whatever its target.
    let links = tree(&[
        ("proj", Directory),
        ("proj/d", Directory),
        ("proj/d/x", File("")),
        ("proj/ld", Link("d")),
        ("proj/lo", Link("../out")),
        ("proj/loop", Link("loop")),
        ("out", Directory),
        ("out/y", File("")),
    ]);
    assert_calls(
        &links,
        PROJ,
        "true",
        &[
            "directory proj/d",
            "regular proj/d/x",
            "symlink proj/ld",
            "symlink proj/lo",
            "symlink proj/loop",
        ],
        "/nix/store/5rw2simla0a800nac321zx0f8g8ljlxg-proj",
    );
}

fn prunable() -> Vec<u8> {
    use Node::{Directory, File, Link};
    tree(&[
        ("proj", Directory),
        ("proj/a", File("A")),
        ("proj/b", Directory),
        ("proj/b/c", File("C")),
        ("proj/b/d", Directory),
        ("proj/b/d/e", File("E")),
        ("proj/z", Link("b")),
    ])
}

#[test]
fn rejected_directories_are_not_entered_and_emptied_ones_are_kept() {
    let nar = prunable();
    let copy = "builtins.path { path = ./proj; filter = FILTER; }";
    assert_calls(
        &nar,
        copy,
        r#"(baseNameOf p != "b")"#,
        &["regular proj/a", "directory proj/b", "symlink proj/z"],
        "/nix/store/29jag0gz0sdviaj5h52ahblrbncb7zy2-proj",
    );
    for (keep, path) in [
        (
            "t == \"directory\"",
            "/nix/store/rdgzccsxn89xhwyhcmq9kbqrkrs17yvs-proj",
        ),
        ("false", "/nix/store/3jsnr6bz61ppnvbgm91lybl0a0kgmsym-proj"),
    ] {
        for expr in [
            format!("builtins.path {{ path = ./proj; filter = p: t: {keep}; }}"),
            format!("builtins.filterSource (p: t: {keep}) ./proj"),
        ] {
            assert_eq!(evaluate(&nar, &expr), text(path), "{expr}");
        }
    }
}

#[test]
fn copied_links_keep_their_targets_and_files_their_executable_flag() {
    use Node::{Directory, Executable, File, Link};
    let copy = "builtins.path { path = ./proj; filter = _: _: true; }";
    let links = tree(&[
        ("proj", Directory),
        ("proj/rel", Link("d/a")),
        ("proj/d", Directory),
        ("proj/d/a", File("A")),
        ("proj/abs", Link("/etc/passwd")),
        ("proj/dang", Link("nowhere")),
        ("proj/out", Link("../../x")),
        ("proj/loop", Link("loop")),
        ("proj/slash", Link("d//a/")),
        ("proj/utf", Link("é")),
    ]);
    let expected = "/nix/store/5dnrd9n7nxj86h772zc8a2115fd8cbql-proj";
    assert_eq!(evaluate(&links, copy), text(expected));
    let target = tree(&[
        ("proj", Directory),
        ("proj/t", File("")),
        ("proj/l", Link("t")),
    ]);
    assert_eq!(
        evaluate(
            &target,
            r#"builtins.path { path = ./proj; filter = p: t: baseNameOf p != "t"; }"#
        ),
        text("/nix/store/8arkwradskfq5ss7pbmi0lm5wfms3wpi-proj")
    );
    let modes = tree(&[
        ("proj", Directory),
        ("proj/m0644", File("x")),
        ("proj/m0755", Executable("x")),
        ("proj/m0744", Executable("x")),
        ("proj/m0654", File("x")),
        ("proj/m0645", File("x")),
        ("proj/m0444", File("x")),
        ("proj/m0555", Executable("x")),
        ("proj/m0500", Executable("x")),
        ("proj/m0600", File("x")),
        ("proj/m4755", Executable("x")),
        ("proj/m0700", Executable("x")),
    ]);
    let expected = "/nix/store/d56lywkrqjdkxw8c514n6292ilwynngl-proj";
    assert_eq!(evaluate(&modes, copy), text(expected));
}

#[test]
fn linked_roots_are_followed_and_keep_the_name_of_the_link() {
    use Node::{Directory, File, Link};
    let nar = tree(&[
        ("file", File("F\n")),
        ("dir", Directory),
        ("dir/a", File("A")),
        ("dir/in", Link("a")),
        ("lfile", Link("file")),
        ("ldir", Link("dir")),
        ("ll", Link("ldir")),
        ("lf2", Link("lfile")),
        ("dang", Link("nope")),
        ("loop", Link("loop")),
        ("par", Directory),
        ("par/child", Directory),
        ("par/child/a", File("A")),
        ("lpar", Link("par")),
        ("par/lchild", Link("child")),
    ]);
    let dir = ["regular dir/a", "symlink dir/in"];
    let child = ["regular par/child/a"];
    // Every argument names the resolved root. A file root has no calls.
    for (root, calls, path) in [
        ("lfile", &[][..], "ihwqkrsjg6gckaqr2hvgpmq52sjjc8s2-lfile"),
        ("lf2", &[], "ky89mqv772c8z5w9s3zspy7i9s363042-lf2"),
        ("ldir", &dir, "25bnqhb2cxydnczh4bi7l3fwph8ddbl3-ldir"),
        ("ll", &dir, "jbjkjaj3lzj6gyal7kf1l0har2x0krax-ll"),
        ("ldir/in", &[], "rlzz2509zs4zlbw2x991p2bara3rp71p-in"),
        (
            "lpar/child",
            &child,
            "8mkkq4rpzfvzk4nhgyab3fxdy5bgly2a-child",
        ),
        (
            "lpar/lchild",
            &child,
            "dk4m6b8hl88hh19msskjmhn40ldz44pq-lchild",
        ),
    ] {
        let path = format!("/nix/store/{path}");
        for copy in [
            format!("builtins.path {{ path = ./{root}; filter = FILTER; }}"),
            format!("builtins.filterSource FILTER ./{root}"),
            // An issued string names the same root. Its context reaches
            // neither the filter nor the result.
            format!(r#"builtins.filterSource FILTER "${{./.}}/{root}""#),
        ] {
            assert_calls(&nar, &copy, "true", calls, &path);
        }
        assert_eq!(
            evaluate(&nar, &format!("builtins.path {{ path = ./{root}; }}")),
            text(&path)
        );
    }
    assert_eq!(
        evaluate(&nar, "builtins.filterSource (_: _: true) ./dang"),
        Err(Error::MissingSource("dang".into()))
    );
    assert_eq!(
        evaluate(&nar, "builtins.filterSource (_: _: true) ./loop"),
        Err(Error::InvalidSourcePath)
    );
}

fn callable_fixture() -> Vec<u8> {
    use Node::{Directory, File};
    tree(&[
        ("proj", Directory),
        ("proj/a", File("A")),
        ("proj/s", Directory),
        ("proj/s/b", File("B")),
        ("fn.nix", File("p: t: t == \"directory\"")),
        ("empty", Directory),
    ])
}

#[test]
fn filters_can_be_any_callable_value() {
    let nar = callable_fixture();
    let all = "/nix/store/p7p2bv1ghdylq2v8gr4q0mhm1979z3j2-proj";
    let files = "/nix/store/53my5hhlvzn0gdjanz3am2jmdzplngg3-proj";
    let directories = "/nix/store/q201r1288d29235c15hvfp11wvwb099r-proj";
    for (filter, path) in [
        ("builtins.lessThan", all),
        (r#"((x: p: t: t == x) "regular")"#, files),
        (
            r#"{ __functor = self: p: t: t == self.kind; kind = "regular"; }"#,
            files,
        ),
        (
            r#"{ __functor = _: { __functor = _: p: t: t == "regular"; }; }"#,
            files,
        ),
        (r#"(p: { __functor = _: t: t == "regular"; })"#, files),
        ("(import ./fn.nix)", directories),
    ] {
        for expr in [
            format!("builtins.path {{ path = ./proj; filter = {filter}; }}"),
            format!("builtins.filterSource {filter} ./proj"),
        ] {
            assert_eq!(evaluate(&nar, &expr), text(path), "{expr}");
        }
    }
}

#[test]
fn filters_are_checked_even_if_they_are_never_called() {
    let nar = callable_fixture();
    for root in ["./fn.nix", "./empty", "./proj"] {
        for filter in ["null", "1", r#""f""#, "{ }", "./fn.nix", "true"] {
            for expr in [
                format!("builtins.path {{ path = {root}; filter = {filter}; }}"),
                format!("builtins.filterSource {filter} {root}"),
            ] {
                assert_eq!(
                    evaluate(&nar, &expr),
                    Err(Error::Type("function to filter a source path")),
                    "{expr}"
                );
            }
        }
    }
    // The hook and the result are only used by a call.
    for filter in ["{ __functor = 1; }", "(_: _: null)", "(_: true)"] {
        let copy = |root: &str| evaluate(&nar, &format!("builtins.filterSource {filter} {root}"));
        assert!(copy("./fn.nix").is_ok() && copy("./empty").is_ok());
        assert!(matches!(copy("./proj"), Err(Error::Type(_))), "{filter}");
    }
    for result in ["null", "1", r#""true""#, "{ }", "[ ]", "(_: true)", "p"] {
        assert_eq!(
            evaluate(
                &nar,
                &format!("builtins.filterSource (p: t: {result}) ./proj")
            ),
            Err(Error::Type("boolean source filter result")),
            "{result}"
        );
    }
}

#[test]
fn filter_errors_reach_the_caller_unchanged() {
    let nar = callable_fixture();
    let copy = |filter: &str| format!("builtins.filterSource ({filter}) ./proj");
    let eval = |filter: &str| evaluate(&nar, &copy(filter));
    assert_eq!(
        eval(r#"p: t: throw "boom ${t}""#),
        Err(Error::Throw("boom regular".into()))
    );
    assert_eq!(
        eval(r#"p: t: abort "boom""#),
        Err(Error::Abort("boom".into()))
    );
    assert_eq!(
        eval("p: t: assert false; true"),
        Err(Error::AssertionFailed)
    );
    assert_eq!(
        eval("p: t: builtins.seq (import ./missing) true"),
        Err(Error::MissingSource("missing".into()))
    );
    // One nested copy reports the inner filter's error.
    assert_eq!(
        eval(r#"p: t: builtins.filterSource (_: _: throw "inner") ./proj == """#),
        Err(Error::Throw("inner".into()))
    );
    assert_eq!(
        eval("p: t: let f = n: f (n + 1); in f 0"),
        Err(Error::Limit)
    );
    let caught = |filter: &str| {
        evaluate(
            &nar,
            &format!("(builtins.tryEval ({})).success", copy(filter)),
        )
    };
    assert_eq!(caught(r#"_: _: throw "x""#), Ok(Value::Bool(false)));
    assert_eq!(caught("_: _: assert false; true"), Ok(Value::Bool(false)));
    assert_eq!(caught(r#"_: _: abort "x""#), Err(Error::Abort("x".into())));
    // Nothing happens until the copy is demanded.
    assert_eq!(
        evaluate(
            &nar,
            &format!("builtins.length [ ({}) ]", copy(r#"_: _: throw "x""#))
        ),
        Ok(Value::Int(1))
    );
}

#[test]
fn attributes_are_processed_in_order_before_the_source_is_read() {
    let nar = callable_fixture();
    let throws = |expr: &str, message: &str| {
        assert_eq!(
            evaluate(&nar, expr),
            Err(Error::Throw(message.into())),
            "{expr}"
        );
    };
    let all = r#"recursive = throw "recursive"; filter = throw "filter"; path = throw "path";"#;
    throws(
        &format!(r#"builtins.path {{ {all} name = throw "name"; }}"#),
        "name",
    );
    throws(&format!("builtins.path {{ {all} }}"), "path");
    throws(
        r#"builtins.path { recursive = throw "recursive"; filter = throw "filter"; path = ./missing; }"#,
        "filter",
    );
    throws(
        r#"builtins.path { recursive = throw "recursive"; filter = _: _: true; path = ./missing; }"#,
        "recursive",
    );
    // An absent path is reported after every attribute that is present.
    throws(
        r#"builtins.path { recursive = throw "recursive"; }"#,
        "recursive",
    );
    assert_eq!(
        evaluate(&nar, r#"builtins.path { filter = _: _: true; }"#),
        Err(Error::Missing("path".into()))
    );
    assert_eq!(
        evaluate(&nar, r#"builtins.path { path = ./proj; foo = throw "x"; }"#),
        Err(Error::Unexpected("foo".into()))
    );
    // The name is checked last, once the filter has run.
    throws(
        r#"builtins.path { path = ./proj; name = "a b"; filter = _: _: throw "called"; }"#,
        "called",
    );
    assert_eq!(
        evaluate(
            &nar,
            r#"builtins.path { path = ./proj; name = "a b"; filter = _: _: true; }"#
        ),
        Err(Error::InvalidSourcePath)
    );
    assert!(matches!(
        evaluate(
            &nar,
            r#"builtins.path { path = ./proj; name = "x" + builtins.substring 0 0 "${./proj}"; }"#
        ),
        Err(Error::Type(_))
    ));
}

#[test]
fn filters_can_read_the_entry_they_are_asked_about() {
    use Node::{Directory, Executable, File, Link};
    let nar = tree(&[
        ("proj", Directory),
        ("proj/reg", File("r")),
        ("proj/exe", Executable("r")),
        ("proj/dir", Directory),
        ("proj/dir/in", File("r")),
        ("proj/lnfile", Link("reg")),
        ("proj/lndir", Link("dir")),
        ("proj/dang", Link("nope")),
        ("secret", File("s")),
    ]);
    let copy = |filter: &str| evaluate(&nar, &format!("builtins.filterSource ({filter}) ./proj"));
    let all = "/nix/store/qhqphxz1ia1sb46dvkr4r36w1j8jgij5-proj";
    for filter in [
        r#"p: t: t != "regular" || builtins.readFile p == "r""#,
        "p: t: builtins.readFileType p == t",
        r#"p: t: builtins.isString p && p == toString ./proj + "/" + baseNameOf p || dirOf p == toString ./proj/dir"#,
    ] {
        assert_eq!(copy(filter), text(all), "{filter}");
    }
    // Text that spells the same path grants nothing.
    assert!(copy(r#"p: t: builtins.readFile (toString ./proj + "/reg") == "r""#).is_err());
    assert!(copy(r#"p: t: builtins.readFile (p + "/../../../secret") == "s""#).is_err());
}

#[test]
fn names_a_filter_cannot_receive_are_unsupported() {
    let mut nar = Vec::new();
    tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
    file(&mut nar, "a:b", b"1");
    entry(&mut nar, "d", b"directory");
    // `entry` takes a string, so write the raw name here.
    tokens(
        &mut nar,
        &[
            b"entry",
            b"(",
            b"name",
            b"\xff",
            b"node",
            b"(",
            b"type",
            b"regular",
            b"contents",
            b"2",
            b")",
            b")",
            b")",
            b")",
            b")",
        ],
    );
    let copy = |filter: &str| {
        evaluate(
            &nar,
            &format!(r#"builtins.path {{ path = ./.; name = "x"; filter = {filter}; }}"#),
        )
    };
    assert_eq!(
        copy("_: _: true"),
        Err(Error::Unsupported("non-UTF-8 name in a filtered source"))
    );
    // It is never reached inside a rejected directory.
    assert!(copy(r#"_: t: t != "directory""#).is_ok());
    // jdix cannot open this name by path, but a filter can still test it.
    assert_eq!(
        copy(r#"p: _: baseNameOf p == "a:b""#),
        copy(r#"_: t: t != "directory""#)
    );
    assert!(copy(r#"p: t: t == "regular" && builtins.readFile p == "1""#).is_err());
}

#[test]
fn filtered_copies_are_charged_for_calls_and_accepted_contents_only() {
    use Node::{Directory, File};
    let big = "x".repeat(9 << 20);
    let nar = tree(&[("d", Directory), ("d/big", File(&big)), ("d/s", File("1"))]);
    let copy = |filter: &str| evaluate(&nar, &format!("builtins.filterSource ({filter}) ./d"));
    // The file alone exceeds the whole allowance.
    assert!(copy(r#"p: _: baseNameOf p != "big""#).is_ok());
    assert_eq!(copy("_: _: true"), Err(Error::Limit));
    // A later call finds nothing left, so the contents were paid first.
    assert_eq!(
        copy(r#"p: _: if baseNameOf p == "s" then throw "late" else true"#),
        Err(Error::Limit)
    );
    // A regular root pays for its contents without any call.
    assert_eq!(
        evaluate(&nar, "builtins.filterSource (_: _: true) ./d/big"),
        Err(Error::Limit)
    );
    // Contents and then the archive of the directory.
    let half = "x".repeat(5 << 20);
    let nar = tree(&[("d", Directory), ("d/half", File(&half))]);
    assert!(evaluate(&nar, "builtins.filterSource (_: _: true) ./d/half").is_ok());
    assert_eq!(
        evaluate(&nar, "builtins.filterSource (_: _: true) ./d"),
        Err(Error::Limit)
    );

    // Each call costs at least its path, even if the filter ignores it.
    let count = 9000;
    let run = |directory: &str| {
        let names: Vec<_> = (0..count).map(|i| format!("{directory}/{i:04}")).collect();
        let mut entries = vec![(directory, Directory)];
        entries.extend(names.iter().map(|name| (name.as_str(), File(""))));
        evaluate(
            &tree(&entries),
            &format!("builtins.filterSource (_: _: false) ./{directory}"),
        )
    };
    assert!(run("d").is_ok());
    assert_eq!(run(&"d".repeat(200)), Err(Error::Limit));
}

#[test]
fn filters_record_the_tree_identity_only_when_they_use_the_path() {
    let nar = prunable();
    let reads = |expr: &str| {
        let trace = SourceTrace::new();
        let source = LargeSource::verify(&nar, &nar_hash(&nar))
            .unwrap()
            .traced(&trace);
        Nix2_36.evaluate_archive(expr, &source).unwrap();
        trace.reads()
    };
    for filter in [
        r#"_: t: t != "directory""#,
        r#"p: _: baseNameOf p != "b""#,
        // Naming the argument does not read it.
        r#"p: t: let unused = p + "/x"; in t != "directory""#,
    ] {
        for expr in [
            format!("builtins.filterSource ({filter}) ./proj"),
            format!(r#"builtins.path {{ path = ./proj; name = "x"; filter = {filter}; }}"#),
        ] {
            let reads = reads(&expr);
            assert!(!reads.identity && reads.subtrees.is_empty(), "{expr}");
            // Only the walked directory and the accepted leaves matter.
            assert_eq!(reads.listings, [b"proj".to_vec()].into(), "{expr}");
            assert_eq!(
                reads.entries,
                [b"proj".to_vec(), b"proj/a".to_vec(), b"proj/z".to_vec()].into(),
                "{expr}"
            );
        }
    }
    for filter in [
        r#"p: _: p != """#,
        "p: _: builtins.seq p true",
        "p: _: builtins.pathExists p",
    ] {
        let expr = format!("builtins.filterSource ({filter}) ./proj");
        assert!(reads(&expr).identity, "{expr}");
    }
    // No call reads its path, and a given name hides the root's own.
    let whole = |name: &str| {
        reads(&format!(
            "builtins.path {{ path = ./.; {name} filter = _: _: false; }}"
        ))
        .identity
    };
    assert!(!whole(r#"name = "x";"#));
    assert!(whole(""));
}
