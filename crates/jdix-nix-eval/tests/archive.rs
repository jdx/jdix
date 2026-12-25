#![cfg(feature = "verified-sources")]

use jdix_nix_eval::{CompatibilityTarget::Nix2_36, Error, Value};
use jdix_store::source::LargeSource;

#[path = "archive/context.rs"]
mod context;
#[path = "archive/derivation.rs"]
mod derivation;
#[path = "archive/directory.rs"]
mod directory;
#[path = "archive/fetch_url.rs"]
mod fetch_url;
#[path = "archive/hashing.rs"]
mod hashing;
#[path = "archive/input.rs"]
mod input;
#[path = "archive/interpolation.rs"]
mod interpolation;
#[path = "archive/lexical.rs"]
mod lexical;
#[path = "archive/lexical_reads.rs"]
mod lexical_reads;
#[path = "archive/ordering.rs"]
mod ordering;
#[path = "archive/path.rs"]
mod path;
#[path = "archive/path_interpolation.rs"]
mod path_interpolation;
#[path = "archive/positions.rs"]
mod positions;
#[path = "archive/scoped_import.rs"]
mod scoped_import;
#[path = "archive/toml.rs"]
mod toml;

// Independent SHA-256 SRI for the synthetic tree below.
const PIN: &str = "sha256-XEk3l2ApwdtTQ5NVBUvnBTwOjgtKS5efhDm6SJ/JVRs=";

#[path = "support/nar.rs"]
mod nar;
use nar::{entry, file, link, tokens};

fn fixture() -> Vec<u8> {
    let mut nar = Vec::new();
    tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
    let big = format!("#{}\n1", " ".repeat(530_000));
    link(&mut nar, ".version", b"lib/version");
    link(&mut nar, "alias", b"big");
    file(&mut nar, "bad", b"\xff");
    file(&mut nar, "big", big.as_bytes());
    file(&mut nar, "cycle", b"import ./cycle");
    link(&mut nar, "escape", b"../secret");
    for i in 0..128 {
        file(&mut nar, &format!("f{i:03}"), b"1");
    }
    entry(&mut nar, "lib", b"directory");
    file(
        &mut nar,
        "default.nix",
        b"{ n = import ./n; version = builtins.readFile ./version; }",
    );
    file(&mut nar, "n", b"42");
    file(&mut nar, "version", b"test");
    tokens(&mut nar, &[b")", b")"]);
    file(&mut nar, "more", big.as_bytes());
    file(&mut nar, "unbound", b"ambient");
    tokens(&mut nar, &[b")"]);
    nar
}

#[test]
fn archive_imports_use_the_defining_directory_and_explicit_version() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let expr = "let lib = import ./lib; in [ lib.n lib.version (builtins.readFile ./.version) builtins.nixVersion ]";
    assert_eq!(
        Nix2_36.evaluate_archive(expr, &source),
        Ok(Value::List(vec![
            Value::Int(42),
            Value::String("test".into()),
            Value::String("test".into()),
            Value::String("2.36.0".into()),
        ]))
    );
    assert!(Nix2_36.evaluate(expr).is_err());
    assert_eq!(
        Nix2_36.evaluate_archive("let ambient = 3; in import ./unbound", &source),
        Err(Error::Undefined("ambient".into()))
    );
    assert_eq!(
        Nix2_36.evaluate_archive("import ./cycle", &source),
        Err(Error::Recursion)
    );
}

#[test]
fn reads_require_archive_path_authority() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    for expr in [
        "builtins.readFile ./bad",
        "builtins.readFile ./lib",
        "builtins.readFile ./escape",
        "builtins.readFile /etc/passwd",
        "builtins.readFile ../secret",
        "import ./absent",
        "import \"./big\"",
        "builtins.readFile \"./big\"",
        "derivation {}",
    ] {
        assert!(Nix2_36.evaluate_archive(expr, &source).is_err(), "{expr}");
    }
}

#[test]
fn only_demanded_files_share_the_expression_budget() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let eval = |expr: &str| Nix2_36.evaluate_archive(expr, &source);
    assert_eq!(eval("import ./alias + import ./big"), Ok(Value::Int(2)));
    assert_eq!(eval("import ./big + import ./more"), Err(Error::Limit));
    assert_eq!(
        eval("import ./big + builtins.readFile ./more"),
        Err(Error::Limit)
    );
    let mut imports = (0..127)
        .map(|i| format!("(import ./f{i:03}) "))
        .collect::<String>();
    assert_eq!(
        eval(&format!("[ {imports} ]")),
        Ok(Value::List(vec![Value::Int(1); 127]))
    );
    imports.push_str("(import ./f127)");
    assert_eq!(
        Nix2_36.evaluate_archive_with_profile(
            &format!("[ {imports} ]"),
            &source,
            jdix_nix_eval::ArchiveProfile::Nixpkgs
        ),
        Ok(Value::List(vec![Value::Int(1); 128]))
    );
    assert_eq!(eval(&format!("[ {imports} ]")), Err(Error::Limit));
}

#[test]
fn symlink_and_canonical_imports_share_the_last_available_slot() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    // One slot for the expression and 126 distinct files leave one free.
    let imports = (0..126)
        .map(|i| format!("(import ./f{i:03}) "))
        .collect::<String>();
    for (first, second) in [("big", "alias"), ("alias", "big")] {
        let expr = format!("[ {imports} (import ./{first}) (import ./{second}) ]");
        assert_eq!(
            Nix2_36.evaluate_archive(&expr, &source),
            Ok(Value::List(vec![Value::Int(1); 128]))
        );
    }
}

#[test]
fn symlink_target_is_an_archive_name_not_a_path_literal() {
    let mut nar = Vec::new();
    tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
    link(&mut nar, "alias", b"folder @1/main.nix");
    entry(&mut nar, "folder @1", b"directory");
    file(&mut nar, "main.nix", b"import ./next.nix");
    file(&mut nar, "next.nix", b"42");
    tokens(&mut nar, &[b")", b")", b")"]);
    let pin = "sha256-RjlsUqHHIn5fwO+gyjacfF62hx3GrHj0CB2/AAhEX6c=";
    let source = LargeSource::verify(&nar, pin).unwrap();
    assert_eq!(
        Nix2_36.evaluate_archive("builtins.readFile ./alias", &source),
        Ok(Value::String("import ./next.nix".into()))
    );
    assert_eq!(
        Nix2_36.evaluate_archive("import ./alias", &source),
        Ok(Value::Int(42))
    );
}

#[test]
fn explicit_path_strings_use_the_complete_verified_source() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    // Nix 2.36 fetchTree on the restored fixture, with the default name.
    let root = "/nix/store/p9v9mhmxjzjyq54pvqf4d41182axa4vv-source";
    for (expr, suffix) in [
        ("toString ./.", ""),
        ("toString ./.version", "/.version"),
        ("builtins.toString ./lib/../missing", "/missing"),
        ("toString ./lib/version", "/lib/version"),
    ] {
        assert_eq!(
            Nix2_36.evaluate_archive(expr, &source),
            Ok(Value::String(format!("{root}{suffix}")))
        );
    }
    for expr in [
        "builtins.readFile (toString ./.version)",
        "import (toString ./lib)",
        r#"import "${./lib}""#,
        "toString ../escape",
    ] {
        assert!(Nix2_36.evaluate_archive(expr, &source).is_err(), "{expr}");
    }
}

#[test]
fn archive_evaluation_is_bounded_independently_of_the_callers_stack() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let expr = "let f = n: if n == 0 then 42 else f (n - 1); in f 100";
    assert_eq!(Nix2_36.evaluate(expr), Err(Error::Limit));
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(128 * 1024)
            .spawn_scoped(scope, || {
                assert_eq!(Nix2_36.evaluate_archive(expr, &source), Ok(Value::Int(42)));
                let endless = "let f = x: f x; in f 0";
                assert_eq!(
                    Nix2_36.evaluate_archive(endless, &source),
                    Err(Error::Limit)
                );
                assert_eq!(
                    Nix2_36.evaluate_archive("import ./lib/n", &source),
                    Ok(Value::Int(42))
                );
            })
            .unwrap()
            .join()
            .unwrap();
    });
}

#[test]
fn absolute_literals_are_inert_until_demanded() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let eval = |expr: &str| Nix2_36.evaluate_archive(expr, &source);
    for expr in [
        r#"let convert = x: /. + builtins.unsafeDiscardStringContext x; in 42"#,
        "if true then 42 else import /lib/n",
        "(x: 42) /pkg-1.0+test/path",
        "let x = /../lib/n; in 42",
    ] {
        assert_eq!(eval(expr), Ok(Value::Int(42)), "{expr}");
        assert!(Nix2_36.evaluate(expr).is_err(), "{expr}");
    }
    // Reading one is demanding it: pure Nix forbids that outside the store,
    // and here no absolute literal names the archive.
    let store_path = format!("import {}/lib/n", source.source_path().unwrap());
    for expr in [
        "import /lib/n",
        "builtins.readFile /lib/version",
        r#""${/lib/n}""#,
        "builtins.path { path = /lib/n; }",
        &store_path,
    ] {
        assert!(eval(expr).is_err(), "{expr}");
    }
    // Text, type checks and path arithmetic are not, as in Nix 2.36.
    // nixpkgs builds patch paths as ./patches + /dir/fix.patch (godot3).
    assert_eq!(eval("toString /nix"), Ok(Value::String("/nix".into())));
    assert_eq!(
        eval("toString /a/./b/c/../d"),
        Ok(Value::String("/a/b/d".into()))
    );
    assert_eq!(eval("builtins.isPath /lib/n"), Ok(Value::Bool(true)));
    assert_eq!(eval("/lib/n == /lib/./n"), Ok(Value::Bool(true)));
    assert_eq!(eval("import (./lib + /n)"), Ok(Value::Int(42)));
    assert_eq!(eval("import (./. + /lib/n)"), Ok(Value::Int(42)));
    assert_eq!(eval("import (./lib/n + /.)"), Ok(Value::Int(42)));
    assert_eq!(eval("./lib + /n == ./lib/n"), Ok(Value::Bool(true)));
    // With an absolute literal on the left, Nix 2.36 joins the text. The
    // result is just as inert, unless it is exactly an archive path.
    for (expr, text) in [
        (r#"/nix + "pkgs""#, "/nixpkgs"),
        ("/a + /b", "/a/b"),
        ("/a + /.", "/a"),
        ("/. + /nix", "/nix"),
        (r#"dirOf /a/b + "/c""#, "/a/c"),
        (r#"/a + "/../b""#, "/b"),
        (r#"/a + "/.." + "/b""#, "/b"),
        (r#"/. + "x""#, "/x"),
    ] {
        assert_eq!(
            eval(&format!("toString ({expr})")),
            Ok(Value::String(text.into())),
            "{expr}"
        );
    }
    assert_eq!(eval(r#"builtins.isPath (/a + "b")"#), Ok(Value::Bool(true)));
    assert_eq!(eval(r#"/a + "/b" == /a/b"#), Ok(Value::Bool(true)));
    assert_eq!(
        eval(r#"toString (/tmp + ./lib/n) == "/tmp" + toString ./lib/n"#),
        Ok(Value::Bool(true))
    );
    assert_eq!(eval("import (/. + ./lib/n)"), Ok(Value::Int(42)));
    for expr in [
        "import (/tmp + ./lib/n)",
        r#"builtins.readFile (/nix + "/store")"#,
    ] {
        assert!(eval(expr).is_err(), "{expr}");
    }
    assert_eq!(eval("import ./lib/n"), Ok(Value::Int(42)));
}

#[test]
fn appended_names_over_255_bytes_stay_lexical_as_in_nix_2_36() {
    // Nix 2.36.0 joins path + text lexically and checks names only when it
    // reads, so a 300-byte component still gives a path value.
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let eval = |body: &str| {
        Nix2_36.evaluate_archive(
            &format!(
                r#"let l = builtins.concatStringsSep "" (builtins.genList (_: "a") 300);
                    long = ./. + "/${{l}}"; in {body}"#
            ),
            &source,
        )
    };
    assert_eq!(
        eval(
            r#"builtins.isPath long
            && builtins.stringLength (toString long) - builtins.stringLength (toString ./.) == 301
            && builtins.stringLength (baseNameOf long) == 300
            && dirOf long == ./.
            && builtins.stringLength (toString (long + "/b")) - builtins.stringLength (toString ./.) == 303
            && toString (./lib + (/. + "/${l}")) == toString ./lib + "/" + l
            && builtins.isPath (./lib + ("/x" + l))
            && ./lib + "/${l}/../n" == ./lib/n
            && toString (./lib + "/./${l}") == toString ./lib + "/" + l"#
        ),
        Ok(Value::Bool(true))
    );
    // A parent component that leaves the tree gives the store directory.
    assert_eq!(
        eval(r#"./. + "/${l}/../.." == dirOf ./."#),
        Ok(Value::Bool(true))
    );
    // A short suffix can extend the base's own name past 255 bytes.
    assert_eq!(
        eval(
            r#"let short = builtins.substring 0 254 l; in
            builtins.stringLength (baseNameOf (./lib + short)) == 257"#
        ),
        Ok(Value::Bool(true))
    );
    // /. + text is limited by its canonical result, not by its input.
    assert_eq!(
        eval(
            r#"builtins.stringLength (toString (/. + ("/" + l + "/" + builtins.substring 0 210 l))) == 512"#
        ),
        Ok(Value::Bool(true))
    );
    // Raw input longer than 2 * MAX_PATH succeeds when `..` cancels it.
    assert_eq!(
        eval(
            r#"let many = builtins.concatStringsSep "" (builtins.genList (_: "a/../") 250);
            in /. + ("/" + many + "ok") == /ok
                && ./lib + ("/" + many + "n") == ./lib/n
                && ./lib + (l + "/../n") == ./n"#
        ),
        Ok(Value::Bool(true))
    );
    // The long-name fallback bounds the relative path, not `{root}/{joined}`.
    assert_eq!(
        eval(
            r#"let rel = l + "/" + builtins.substring 0 211 l;
            in builtins.stringLength (toString (./. + ("/" + rel))) - builtins.stringLength (toString ./.) == 513"#
        ),
        Ok(Value::Bool(true))
    );
    for read in [
        "builtins.readFile long",
        "import long",
        "builtins.readDir long",
        r#""${long}""#,
    ] {
        assert!(eval(read).is_err(), "{read}");
    }
}

#[test]
fn absolute_path_tokens_are_distinct_from_division_and_updates() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let eval = |expr: &str| Nix2_36.evaluate_archive(expr, &source);
    for path in [
        "/",
        "/foo/",
        "/x//y",
        "/foo/*comment*/",
        r#"/${"y"}/"#,
        r#"/${"y"}$bad"#,
    ] {
        assert!(
            eval(&format!("if true then 42 else {path}")).is_err(),
            "{path}"
        );
    }
    let long = format!("if true then 42 else /{}", "x".repeat(512));
    assert_eq!(eval(&long), Err(Error::InvalidSourcePath));
    for expr in ["7 / 2", "7/ 2", "7 / /* ignored */ 2", "({x=1;}//{x=3;}).x"] {
        assert_eq!(eval(expr), Ok(Value::Int(3)), "{expr}");
    }
    assert_eq!(eval("builtins.length [ 7 /2 ]"), Ok(Value::Int(2)));
    assert_eq!(eval("builtins.length [ 7/2 ]"), Ok(Value::Int(1)));
    assert!(eval("7 /2").is_err());
}

#[test]
fn nixpkgs_profile_expands_only_the_selected_call() {
    use jdix_nix_eval::ArchiveProfile;
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let large =
        |expr: &str| Nix2_36.evaluate_archive_with_profile(expr, &source, ArchiveProfile::Nixpkgs);
    let deep = "let f = n: if n == 0 then 2 else f (n - 1); in f 400";
    for expr in [deep, "import ./big + import ./more"] {
        assert_eq!(Nix2_36.evaluate_archive(expr, &source), Err(Error::Limit));
        assert_eq!(large(expr), Ok(Value::Int(2)));
        assert_eq!(Nix2_36.evaluate_archive(expr, &source), Err(Error::Limit));
    }
    assert_eq!(large("let f = n: f n; in f 0"), Err(Error::Limit));
    assert_eq!(large(&" ".repeat((1 << 20) + 1)), Err(Error::Limit));
    assert_eq!(large("import ./escape"), Err(Error::InvalidSourcePath));
    assert!(large("builtins.readFile /etc/passwd").is_err());
}

#[test]
fn joins_remain_paths_inside_the_verified_tree() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let eval = |expr: &str| Nix2_36.evaluate_archive(expr, &source);
    assert_eq!(
        eval(r#"let child = "n"; in import (./. + "/lib" + ("/" + child))"#),
        Ok(Value::Int(42))
    );
    assert_eq!(
        eval(r#"(./lib + "/version") == ./lib/version"#),
        Ok(Value::Bool(true))
    );
    assert_eq!(
        eval(r#"builtins.readFile (./. + "/lib/version")"#),
        Ok(Value::String("test".into()))
    );
    // Nix 2.36 resolves `.`, `..` and empty components lexically.
    for suffix in ["/./n", "/../lib/n", "//n", "/./../lib/./n"] {
        assert_eq!(
            eval(&format!(r#"import (./lib + "{suffix}")"#)),
            Ok(Value::Int(42)),
            "{suffix}"
        );
    }
    // A trailing slash is dropped, so this is ./lib itself.
    assert_eq!(eval(r#"import (./lib + "/")"#), eval("import ./lib"));
    for suffix in ["/../secret", "/../..", "/escape", "/../../lib/n"] {
        assert!(
            eval(&format!(r#"import (./lib + "{suffix}")"#)).is_err(),
            "{suffix}"
        );
    }
    let long = "x".repeat(510);
    assert_eq!(
        eval(&format!(r#"toString (./lib + "/{long}")"#)),
        Err(Error::InvalidSourcePath)
    );
    assert!(eval(r#"builtins.readFile (./. + "/escape")"#).is_err());
}

#[test]
fn lexical_names_do_not_use_the_copied_path_hash() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let expr = r#"
      builtins.storeDir == "/nix/store"
        && ./lib != null && {} != ./lib
        && baseNameOf ./lib == "lib"
        && baseNameOf { outPath = ./lib; } == "lib"
        && !(builtins.hasContext (baseNameOf ./lib))
        && dirOf ./lib/version == ./lib
        && builtins.typeOf (dirOf ./lib/version) == "path"
        && builtins.stringLength ./lib == 47
    "#;
    assert_eq!(
        Nix2_36.evaluate_archive(expr, &source),
        Ok(Value::Bool(true))
    );
}

#[test]
fn archive_ancestors_are_lexical_paths_up_to_the_filesystem_root() {
    // Nix 2.36.0 compares /. with the result of three dirOf calls
    // above a flake root. This equality is used by lib.path.hasStorePathPrefix.
    assert!(Nix2_36.evaluate("toString /.").is_err());
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let expr = r#"
      let
        store = dirOf ./.;
        nix = builtins.dirOf store;
        root = dirOf nix;
        ascend = p: if p == dirOf p then [] else [ (baseNameOf p) ] ++ ascend (dirOf p);
      in builtins.isPath store && builtins.typeOf root == "path"
        && !builtins.isString store && store != builtins.storeDir
        && toString store == builtins.storeDir && toString nix == "/nix"
        && toString root == "/" && dirOf root == root && root != nix
        && root == /. && builtins.isPath /. && dirOf /. == /.
        && toString /. == "/" && baseNameOf /. == ""
        && !(builtins.hasContext (toString /.))
        && !(builtins.hasContext (toString store))
        && dirOf (dirOf ./lib) == store && store != ./.
        && ascend ./lib == [ "lib" (baseNameOf ./.) "store" "nix" ]
    "#;
    assert_eq!(
        Nix2_36.evaluate_archive(expr, &source),
        Ok(Value::Bool(true))
    );
}

#[test]
fn parent_joins_above_the_archive_root_match_dir_of() {
    // Nix 2.36.0 on a flake source with a .gitignore in its root and lib.
    const PIN: &str = "sha256-+FCMtDHKxkzDmERBkTaMwNujPQ4TJ4InZ16/oYdUG4U=";
    let mut nar = Vec::new();
    tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
    file(&mut nar, ".gitignore", b"result\n");
    entry(&mut nar, "lib", b"directory");
    file(&mut nar, ".gitignore", b"target\n");
    file(&mut nar, "n", b"42");
    tokens(&mut nar, &[b")", b")", b")"]);
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let eval = |expr: &str| Nix2_36.evaluate_archive(expr, &source);
    let expr = r#"
      let
        up = n: p: if n == 0 then p else up (n - 1) (p + "/..");
        # As poetry2nix's findGitIgnores collects them.
        walk = path:
          (if builtins.pathExists path && toString path != "/"
              && !(builtins.pathExists (path + "/.git"))
            then walk (path + "/..") else [ ])
          ++ (if builtins.pathExists (path + "/.gitignore")
            then [ (path + "/.gitignore") ] else [ ]);
      in map (n: toString (up n ./lib)) [ 2 3 4 5 ] == [ "/nix/store" "/nix" "/" "/" ]
        && map (n: builtins.pathExists (up n ./lib)) [ 0 1 2 3 4 5 ]
          == [ true true true false true true ]
        && builtins.isPath (up 2 ./lib)
        && !(builtins.hasContext (toString (up 2 ./lib)))
        && ./. + "/.." == dirOf ./.
        && ./. + "/../.." == dirOf (dirOf ./.)
        && toString (./lib + "/../../x") == "/nix/store/x"
        && !(builtins.pathExists (./lib + "/../../../../etc/passwd"))
        && walk ./lib == [ ./.gitignore ./lib/.gitignore ]
    "#;
    assert_eq!(eval(expr), Ok(Value::Bool(true)));
    // The result cannot open a file, copy one or test another store path.
    for expr in [
        r#"import (./. + "/../../../etc/passwd")"#,
        r#"builtins.readFile (./lib + "/../../../../etc/passwd")"#,
        r#"builtins.readDir (./. + "/..")"#,
        r#""${./. + "/.."}""#,
        r#"builtins.path { path = ./. + "/.."; }"#,
        r#"builtins.pathExists (./. + "/../00000000000000000000000000000000-other")"#,
    ] {
        assert!(eval(expr).is_err(), "{expr}");
    }
}

#[test]
fn archive_ancestors_cannot_grant_source_access() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    for op in [
        "import p",
        "builtins.readFile p",
        "builtins.readDir p",
        r#"builtins.readFile (p + "lib/n")"#,
        r#"import (p + toString ./.)"#,
        r#"import (p + ("/" + baseNameOf ./.) + "/lib/n")"#,
        "builtins.path { path = p; }",
        r#""${p}""#,
        r#"builtins.readFile (toString p + "/" + baseNameOf ./. + "/lib/version")"#,
    ] {
        for parent in ["dirOf ./.", "/."] {
            let expr = format!("let p = {parent}; in {op}");
            assert!(Nix2_36.evaluate_archive(&expr, &source).is_err(), "{expr}");
        }
    }
    // Nix 2.36 reports that the store directory and the root exist. The
    // answer grants nothing.
    for parent in ["dirOf ./.", "/."] {
        let expr = format!("builtins.pathExists ({parent})");
        assert_eq!(
            Nix2_36.evaluate_archive(&expr, &source),
            Ok(Value::Bool(true)),
            "{expr}"
        );
    }
    // Joining text to an ancestor is lexical in Nix 2.36 and yields the same
    // inert text that toString ./. already gives, never a readable path.
    for expr in [
        r#"toString (dirOf ./. + "lib/n") == "/nix/storelib/n""#,
        r#"toString (dirOf ./. + ("/" + baseNameOf ./.)) == toString ./."#,
    ] {
        assert_eq!(
            Nix2_36.evaluate_archive(expr, &source),
            Ok(Value::Bool(true)),
            "{expr}"
        );
    }
}
