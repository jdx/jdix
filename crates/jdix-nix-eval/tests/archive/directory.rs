use super::{Error, LargeSource, Nix2_36, Value, entry, file, link, tokens};

// Independent SHA-256 SRI pins for synthetic NARs.
pub(super) const PIN: &str = "sha256-dNt4LyZvIZtH9z1fPcO0dCG7YkWTGMWRk/SKXLXLq8Y=";

fn root() -> Vec<u8> {
    let mut nar = Vec::new();
    tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
    nar
}

pub(super) fn fixture() -> Vec<u8> {
    let mut nar = root();
    link(&mut nar, "alias", b"lib/version");
    file(&mut nar, "bad", b"\xff");
    link(&mut nar, "dangling", b"absent");
    entry(&mut nar, "empty", b"directory");
    tokens(&mut nar, &[b")", b")"]);
    link(&mut nar, "escape", b"../outside");
    entry(&mut nar, "lib", b"directory");
    file(&mut nar, "version", b"test");
    tokens(&mut nar, &[b")", b")"]);
    link(&mut nar, "loop", b"loop");
    link(&mut nar, "modules", b"lib");
    file(&mut nar, "é", b"x");
    tokens(&mut nar, &[b")"]);
    nar
}

#[test]
fn list_direct_children_without_reading_contents_or_following_child_links() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let expr = r#"
      builtins.readDir ./. == {
        alias = "symlink"; bad = "regular"; dangling = "symlink";
        empty = "directory"; escape = "symlink"; lib = "directory";
        loop = "symlink"; modules = "symlink"; "é" = "regular";
      } && __readDir ./modules == { version = "regular"; }
        && builtins.readDir ./empty == {}
    "#;
    assert_eq!(
        Nix2_36.evaluate_archive(expr, &source),
        Ok(Value::Bool(true))
    );
    for path in ["./bad", "./absent", "./dangling", "./escape", "./loop"] {
        assert!(
            Nix2_36
                .evaluate_archive(&format!("builtins.readDir {path}"), &source)
                .is_err()
        );
    }
}

#[test]
fn file_types_inspect_the_final_entry_in_verified_archives() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    // Nix 2.36.0, pure path flake. Even a dangling or looping link
    // has a type, while a link to an ancestor directory is rejected.
    let expr = r#"
        let inspect = builtins.readFileType;
            root = "${./.}";
        in inspect ./. == "directory"
          && inspect { outPath = root; } == "directory"
          && inspect "${root}/lib/version" == "regular"
          && inspect ./bad == "regular"
          && __readFileType ./empty == "directory"
          && inspect ./alias == "symlink"
          && inspect ./escape == "symlink"
          && inspect ./loop == "symlink"
          && inspect ./dangling == "symlink"
          && !builtins.hasContext (inspect "${root}/lib")
          && inspect (builtins.unsafeDiscardStringContext "${root}/lib/version") == "regular"
    "#;
    assert_eq!(
        Nix2_36.evaluate_archive(expr, &source),
        Ok(Value::Bool(true))
    );
    for path in [
        "./modules/version",
        "./loop/x",
        "./bad/x",
        "./escape/x",
        "./absent",
    ] {
        let expr = format!("builtins.readFileType {path}");
        assert!(Nix2_36.evaluate_archive(&expr, &source).is_err(), "{expr}");
    }
}

#[test]
fn file_types_never_consult_the_host_or_reconstructed_contexts() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    for value in [
        r#""/etc/passwd""#,
        "builtins.appendContext (toString ./.) (builtins.getContext root)",
        r#""${root}/../other""#,
        r#"{ outPath = root; __toString = _: root; }"#,
    ] {
        let expr = format!(r#"let root = "${{./.}}"; in builtins.readFileType ({value})"#);
        assert!(Nix2_36.evaluate_archive(&expr, &source).is_err(), "{value}");
    }
}

#[test]
fn existence_checks_only_follow_confined_intermediate_links() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    for (expected, paths) in [
        (
            true,
            &[
                "./.",
                "./bad",
                "./dangling",
                "./loop",
                "./escape",
                "./modules/version",
            ][..],
        ),
        (
            false,
            &["./missing", "./dangling/x", "./bad/x", "./alias/x"],
        ),
    ] {
        for path in paths {
            let expr = format!("builtins.pathExists {path}");
            assert_eq!(
                Nix2_36.evaluate_archive(&expr, &source),
                Ok(Value::Bool(expected)),
                "{path}"
            );
        }
    }
    for expr in ["__pathExists ./loop/x", "builtins.pathExists ./escape/x"] {
        assert_eq!(
            Nix2_36.evaluate_archive(expr, &source),
            Err(Error::InvalidSourcePath)
        );
    }
}

#[test]
fn path_exists_with_trailing_dot_or_slash_requires_a_directory() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let expr = r#"
      let root = "${./.}";
      in [
        (builtins.pathExists "${root}/.")
        (builtins.pathExists "${root}/")
        (builtins.pathExists "${root}/lib/.")
        (builtins.pathExists "${root}/lib/")
        (builtins.pathExists "${root}/modules/.")
        (builtins.pathExists "${root}/modules/")
        (builtins.pathExists "${root}/bad/.")
        (builtins.pathExists "${root}/bad/")
        (builtins.pathExists "${root}/alias/.")
        (builtins.pathExists "${root}/alias/")
        (builtins.pathExists "${root}/dangling/.")
        (builtins.pathExists "${root}/dangling/")
        (builtins.pathExists "${root}/missing/.")
        (builtins.pathExists { outPath = "${root}/modules/."; })
        (builtins.pathExists { outPath = "${root}/bad/."; })
        (builtins.pathExists { outPath = "${root}/alias/."; })
      ]
    "#;
    assert_eq!(
        Nix2_36.evaluate_archive(expr, &source),
        Ok(Value::List(vec![
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(false),
            Value::Bool(false),
            Value::Bool(false),
            Value::Bool(false),
            Value::Bool(false),
            Value::Bool(false),
            Value::Bool(false),
            Value::Bool(true),
            Value::Bool(false),
            Value::Bool(false),
        ])),
    );
}

#[test]
fn queries_do_not_upgrade_strings_or_absolute_paths_to_file_authority() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    for op in [
        "builtins.readDir",
        "builtins.readFileType",
        "__readFileType",
        "builtins.pathExists",
        "__readDir",
        "__pathExists",
    ] {
        for arg in [r#""./lib""#, "(toString ./lib)", "/lib", "../lib"] {
            let expr = format!("{op} {arg}");
            let result = Nix2_36.evaluate_archive(&expr, &source);
            // Pure evaluation answers false outside the store.
            if op.ends_with("athExists") && arg == "/lib" {
                assert_eq!(result, Ok(Value::Bool(false)), "{expr}");
            } else {
                assert!(result.is_err(), "{expr}");
            }
        }
        let expr = format!(r#"{op} "/lib""#);
        assert!(Nix2_36.evaluate(&expr).is_err());
        assert!(jdix_nix_eval::evaluate(&expr).is_err());
    }
}

#[test]
fn listing_rejects_non_utf8_keys_and_bounds_large_directories() {
    let mut nar = root();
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
            b"",
            b")",
            b")",
            b")",
        ],
    );
    let source =
        LargeSource::verify(&nar, "sha256-BYTelESzfAY8dGJkBas443R8J7I9j4A4JtuLQTP8DXw=").unwrap();
    assert!(matches!(
        Nix2_36.evaluate_archive("builtins.readDir ./.", &source),
        Err(Error::Unsupported(_))
    ));

    let mut nar = root();
    for n in 0..40_000 {
        file(&mut nar, &format!("{n:064}"), b"");
    }
    tokens(&mut nar, &[b")"]);
    let source =
        LargeSource::verify(&nar, "sha256-vyyP0no1hJBH/mZwnNH7l15Zk98t0qWW16L3sTI2Foc=").unwrap();
    assert_eq!(
        Nix2_36.evaluate_archive("builtins.seq (builtins.readDir ./.) 1", &source),
        Err(Error::Limit)
    );
}

#[test]
fn pure_existence_checks_report_strings_outside_the_store_as_missing() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    // These exist on most hosts, but pure evaluation never looks.
    for path in [
        "/.config/nixpkgs/overlays.nix",
        "/.config/nixpkgs/overlays/.",
        "/tmp",
        "/etc/passwd",
        "/lib",
        "/nixos",
        "/nix/var",
        "/nix/storex",
        "/nix/store/../var",
        "//tmp/",
    ] {
        for op in ["builtins.pathExists", "__pathExists"] {
            let expr = format!(r#"{op} "{path}""#);
            assert_eq!(
                Nix2_36.evaluate_archive(&expr, &source),
                Ok(Value::Bool(false)),
                "{expr}"
            );
        }
    }
    // Pure evaluation in Nix 2.36 reports the root and the store directory
    // but nothing else outside the store, as strings or as paths.
    for (path, exists) in [
        ("/", true),
        ("/nix", false),
        ("/nix/", false),
        ("/nix/store", true),
        ("/nix/store/", true),
        ("/nix/./store", true),
        ("//nix//store", true),
        ("/nix/store/.git", false),
        ("/nix/store/x-source/lib", false),
        ("/tmp/../nix/store/x", false),
        ("/../../nix", false),
    ] {
        for expr in [
            format!(r#"builtins.pathExists "{path}""#),
            format!(r#"builtins.pathExists (/. + "{path}")"#),
        ] {
            assert_eq!(
                Nix2_36.evaluate_archive(&expr, &source),
                Ok(Value::Bool(exists)),
                "{expr}"
            );
        }
    }
    // Another store path may or may not exist on this machine.
    for path in [
        "/nix/store/00000000000000000000000000000000-x",
        "/nix/store/00000000000000000000000000000000-x/lib",
    ] {
        for expr in [
            format!(r#"builtins.pathExists "{path}""#),
            format!("builtins.pathExists {path}"),
        ] {
            assert_eq!(
                Nix2_36.evaluate_archive(&expr, &source),
                Err(Error::Unsupported("pathExists on a store path string")),
                "{expr}"
            );
        }
    }
    // poetry2nix walks dirOf up to / looking for .gitignore files.
    assert_eq!(
        Nix2_36.evaluate_archive(
            r#"let up = builtins.dirOf; in map builtins.pathExists [
              (up ./.) (up ./. + "/.git") (up (up ./.)) (up (up (up ./.)))
            ]"#,
            &source
        ),
        Ok(Value::List(vec![
            Value::Bool(true),
            Value::Bool(false),
            Value::Bool(false),
            Value::Bool(true)
        ]))
    );
    // A coerced archive path is a store path string with context.
    for expr in [
        "builtins.pathExists (toString ./lib)",
        r#"builtins.pathExists "${./lib}""#,
        r#"builtins.readDir "/tmp""#,
    ] {
        assert!(Nix2_36.evaluate_archive(expr, &source).is_err(), "{expr}");
    }
}

#[test]
fn impure_overlay_discovery_finds_nothing_under_pure_evaluation() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    // A synthetic version of how package sets look for user overlays.
    let expr = r#"
      let
        try = x: def: let res = builtins.tryEval x; in if res.success then res.value else def;
        home = builtins.getEnv "HOME";
        isDir = path: builtins.pathExists (path + "/.");
        fromPath = try (toString <nixpkgs-overlays>) "";
        file = home + "/.config/nixpkgs/overlays.nix";
        dir = home + "/.config/nixpkgs/overlays";
        load = path: if isDir path then throw "directory" else import path;
      in
      if fromPath != "" && builtins.pathExists fromPath then load fromPath
      else if builtins.pathExists file && builtins.pathExists dir then throw "both"
      else if builtins.pathExists file then load file
      else if builtins.pathExists dir then load dir
      else [ ]
    "#;
    assert_eq!(
        Nix2_36.evaluate_archive(expr, &source),
        Ok(Value::List(Vec::new()))
    );
}

// Stock Nix 2.36.0 gives these answers in pure evaluation, even if the store
// directory really has an entry named `url`.
#[test]
fn path_exists_answers_for_store_names_beside_a_generated_file() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let eval = |expr: &str| {
        let expr = format!(
            r#"let
              file = builtins.toFile "opam" "opam-version: \"2.0\"";
              store = builtins.dirOf file;
              copy = "${{./.}}";
              empty = builtins.substring 0 0;
              drv = derivation {{ name = "d"; system = "test"; builder = "/x"; }};
            in {expr}"#
        );
        Nix2_36.evaluate_archive(&expr, &source)
    };
    for (path, exists) in [
        ("${store}/url", false),
        ("${store}/url/sub", false),
        ("${store}/.links", false),
        ("${store}/${empty copy}url", false),
        ("${file}/../url", false),
        ("${dirOf copy}/url", false),
        ("${copy}/../url", false),
        ("${copy}-other", false),
        ("${store}", true),
        ("${store}/", true),
        ("${store}/..", false),
        ("${store}/../..", true),
        ("${store}/../../etc", false),
        ("${empty file}/etc/passwd", false),
        (
            "${dirOf (builtins.unsafeDiscardOutputDependency drv.drvPath)}/url",
            false,
        ),
    ] {
        assert_eq!(
            eval(&format!(r#"builtins.pathExists "{path}""#)),
            Ok(Value::Bool(exists)),
            "{path}"
        );
    }
    // The shape of opam-nix's lookup of a package's separate url file.
    assert_eq!(
        eval(
            r#"let url = "${dirOf file}/url"; in
            if builtins.pathExists url then builtins.readFile url else "none""#
        ),
        Ok(Value::String("none".into()))
    );

    // Nix's answer for a name with a store hash depends on what the
    // evaluation has produced so far.
    for path in [
        "${file}",
        "${file}/url",
        "${store}/00000000000000000000000000000000-x",
        "${copy}/../00000000000000000000000000000000-x",
    ] {
        assert_eq!(
            eval(&format!(r#"builtins.pathExists "{path}""#)),
            Err(Error::Unsupported("pathExists on a store path string")),
            "{path}"
        );
    }
    // Nix builds a derivation output before it looks at the path.
    for path in ["${dirOf drv}/url", "${store}/url${empty drv.outPath}"] {
        assert_eq!(
            eval(&format!(r#"builtins.pathExists "{path}""#)),
            Err(Error::Unsupported(
                "pathExists on a string that depends on a derivation"
            )),
            "{path}"
        );
    }
    // Only pathExists has an answer for a missing entry.
    for expr in [
        r#"builtins.readDir "${store}/url""#,
        r#"builtins.readFileType "${store}/url""#,
        r#"builtins.readFile "${store}/url""#,
        r#"import "${store}/url""#,
        r#"builtins.readDir store"#,
        r#"builtins.pathExists "${empty file}url""#,
        r#"builtins.pathExists "${empty file}""#,
    ] {
        assert!(eval(expr).is_err(), "{expr}");
    }
}
