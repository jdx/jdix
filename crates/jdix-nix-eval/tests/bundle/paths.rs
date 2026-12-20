use super::{Error, PACKAGE, fixture, named, plan};

#[test]
fn relative_literals_are_single_tokens() {
    for path in [
        "src/file.nix",
        "1.0/lib",
        ".hidden/foo",
        ".../foo",
        "a+./b",
        "import./file",
    ] {
        let mut files = named(&format!("import {path}"));
        files.insert(path.into(), r#""found""#.into());
        assert_eq!(plan(&files).unwrap().name, "found", "{path}");
    }
    for expr in [
        r#"(x: "ok")++./absent"#,
        r#"let x = { value = "ok"; }; in (x//{}).value"#,
        r#"let x = { value = "ok"; }; in x/* comment */.value"#,
        r#"if "src/file" == "src/file" then "ok" else "bad""#,
    ] {
        assert_eq!(plan(&named(expr)).unwrap().name, "ok", "{expr}");
    }
}

#[test]
fn lazy_paths_keep_the_directory_of_their_literal() {
    for (expr, expected) in [
        ("let p = ./name; in builtins.import p", "root"),
        ("(import lib/read) ./name", "root"),
        ("import (import lib/path)", "lib"),
        (
            "import (if true then lib/name else throw \"unused\")",
            "lib",
        ),
        ("import ({ p = lib/name; }.p or ./missing)", "lib"),
        (
            "builtins.elemAt (map import [ ./absent lib/name ]) 1",
            "lib",
        ),
        ("import ((import lib/defaultArg) {})", "lib"),
    ] {
        let mut files = named(expr);
        files.insert("name".into(), r#""root""#.into());
        files.insert("lib/name".into(), r#""lib""#.into());
        files.insert("lib/read".into(), "p: import p".into());
        files.insert("lib/path".into(), "./name".into());
        files.insert("lib/defaultArg".into(), "{ p ? ./name }: p".into());
        assert_eq!(plan(&files).unwrap().name, expected, "{expr}");
    }
}

#[test]
fn compares_normalized_literals_in_their_defining_directory_without_reading_targets() {
    let mut files = named(
        r#"let child = import ./lib/child.nix; p = ./f; in
        if ./f == ././f && ./f != ./other && dir/f == ./dir/f
            && ./f != "f" && "f" != ./f && [ p ] == [ p ]
            && child.f == ./lib/f && child.f != ./f && child.d == ./lib
            && child.root == ./. && ./missing/../f == p
        then "same" else "wrong""#,
    );
    files.insert(
        "lib/child.nix".into(),
        "{ d = ./.; f = ./f; root = ../.; }".into(),
    );
    assert_eq!(plan(&files).unwrap().name, "same");
}

#[test]
fn path_values_obey_strictness_and_cycle_checks() {
    assert_eq!(
        plan(&named(r#"import (throw "demanded")"#)),
        Err(Error::Throw("demanded".into()))
    );
    assert_eq!(
        plan(&named("let p = p; in import p")),
        Err(Error::Recursion)
    );
    let mut files = named("let p = lib/value; in import p");
    assert_eq!(plan(&files), Err(Error::MissingSource("lib/value".into())));
    files.insert("lib/value".into(), "let p = ./value; in import p".into());
    assert_eq!(plan(&files), Err(Error::Recursion));
    files.insert("lib/value".into(), "let p = ../../escape; in 1".into());
    assert_eq!(plan(&files), Err(Error::InvalidSourcePath));
}

#[test]
fn build_arguments_can_come_from_multiple_imported_lists() {
    let mut files = fixture();
    let source = PACKAGE.replace(
        r#"[ "build ${label}" ]"#,
        "builtins.concatLists (map import [ ./flags.nix args/default.nix ])",
    );
    files.insert("package.nix".into(), source);
    files.insert("flags.nix".into(), r#"[ "--mode" "fast" ]"#.into());
    files.insert("args/default.nix".into(), r#"[ "tiny" 3 ]"#.into());
    assert_eq!(plan(&files).unwrap().args, ["--mode", "fast", "tiny", "3"]);
    files.insert("args/default.nix".into(), "true".into());
    assert!(matches!(plan(&files), Err(Error::Type(_))));
}

#[test]
fn path_guards_need_no_file_or_conversion() {
    let expr = r#"let p = lib/missing.nix; in
        if builtins.isPath p && !builtins.isString p then builtins.typeOf p else "bad""#;
    assert_eq!(plan(&named(expr)).unwrap().name, "path");
    assert_eq!(
        plan(&named("builtins.typeOf (import lib/missing.nix)")),
        Err(Error::MissingSource("lib/missing.nix".into()))
    );
    assert_eq!(
        plan(&named("builtins.typeOf lib/../../outside")),
        Err(Error::InvalidSourcePath)
    );
}

#[test]
fn derivation_guards_demand_the_argument_set_but_leave_fields_lazy() {
    let expr = r#"builtins.typeOf (derivation { name = throw "unused"; })"#;
    assert_eq!(plan(&named(expr)).unwrap().name, "set");
    assert_eq!(
        plan(&named(r#"builtins.typeOf (derivation (throw "demanded"))"#)),
        Err(Error::Throw("demanded".into()))
    );
    assert!(matches!(
        plan(&named("builtins.typeOf (derivation 1)")),
        Err(Error::Type(_))
    ));
    assert!(matches!(
        plan(&named("builtins.typeOf (derivation { outputs = []; })")),
        Err(Error::Unsupported(_))
    ));
}

#[test]
fn nested_derivations_are_sets_only_after_checking_the_inner_argument() {
    for arg in [
        "builtins",
        "derivation {}",
        r#"derivation { name = throw "unused"; }"#,
    ] {
        let expr = format!(r#"if builtins.isAttrs (derivation ({arg})) then "set" else "bad""#);
        assert_eq!(plan(&named(&expr)).unwrap().name, "set", "{arg}");
    }
    let nested = r#"builtins.typeOf (derivation (derivation (throw "inner")))"#;
    assert_eq!(plan(&named(nested)), Err(Error::Throw("inner".into())));
    let cycle = "let a = derivation b; b = derivation a; in builtins.typeOf a";
    assert_eq!(plan(&named(cycle)), Err(Error::Recursion));
    let infinite = "let f = x: derivation (f x); in builtins.typeOf (f 1)";
    assert_eq!(plan(&named(infinite)), Err(Error::Limit));
}

#[test]
fn inspection_distinguishes_the_derivation_function_from_its_result() {
    let expr = r#"if builtins.functionArgs derivation == { outputs = true; }
        && builtins.functionArgs import == {} then "ok" else "bad""#;
    assert_eq!(plan(&named(expr)).unwrap().name, "ok");
    let expr = r#"builtins.functionArgs (derivation (throw "argument"))"#;
    assert_eq!(plan(&named(expr)), Err(Error::Throw("argument".into())));
    assert!(matches!(
        plan(&named("builtins.functionArgs (derivation {})")),
        Err(Error::Type(_))
    ));
}

#[test]
fn path_name_builtins_keep_source_paths_opaque() {
    for op in [
        "baseNameOf",
        "dirOf",
        "builtins.baseNameOf",
        "builtins.dirOf",
    ] {
        for arg in ["./package.nix", "{ outPath = ./package.nix; }"] {
            let expr = format!("{op} {arg}");
            assert!(
                matches!(plan(&named(&expr)), Err(Error::Unsupported(_))),
                "{expr}"
            );
        }
    }
}

#[test]
fn nested_derivations_observe_outputs_replaced_by_a_named_output() {
    let inner = r#"derivation { outputs = [ "out" "outputs" ]; }"#;
    let simple = format!("builtins.typeOf ({inner})");
    assert_eq!(plan(&named(&simple)).unwrap().name, "set");
    for test in [
        "builtins.typeOf d",
        r#"builtins.seq d "bad""#,
        r#"if builtins.elem d [ d ] then "bad" else "no""#,
    ] {
        let nested = format!("let d = derivation ({inner}); in {test}");
        assert!(matches!(plan(&named(&nested)), Err(Error::Type(_))));
        let failed = nested.replace("\"outputs\"", r#""outputs" (throw "later")"#);
        assert_eq!(plan(&named(&failed)), Err(Error::Throw("later".into())));
    }
}

#[test]
fn bundle_plans_still_reject_unused_absolute_literals() {
    let files = named(r#"if true then "ok" else import /package.nix"#);
    assert!(matches!(plan(&files), Err(Error::Unsupported(_))));
}

#[test]
fn file_map_plans_do_not_expose_archive_queries() {
    for op in [
        "builtins.pathExists",
        "builtins.readDir",
        "__readDir",
        "__pathExists",
    ] {
        let expr = format!(r#"builtins.seq ({op} ./.) "ok""#);
        assert!(plan(&named(&expr)).is_err(), "{expr}");
    }
}
