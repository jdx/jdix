use jdix_nix_eval::{
    Error, PackagePlan, evaluate, evaluate_output, plan_locked_package, plan_locked_package_bundle,
};
use std::collections::BTreeMap;

#[path = "bundle/paths.rs"]
mod paths;

const SYSTEM: &str = "x86_64-linux";
const LOCK: &str = include_str!("fixtures/locked/flake.lock");
const ROOT: &str = include_str!("fixtures/bundle/flake.nix");
const PACKAGE: &str = include_str!("fixtures/bundle/package.nix");

type Sources = BTreeMap<String, String>;

fn fixture() -> Sources {
    [
        ("flake.nix".into(), ROOT.into()),
        ("package.nix".into(), PACKAGE.into()),
    ]
    .into()
}

fn plan(sources: &Sources) -> Result<PackagePlan, Error> {
    plan_locked_package_bundle(sources, LOCK, SYSTEM, "default")
}

// Test a lazy expression at the point the planner needs the package name.
fn named(expr: &str) -> Sources {
    let source = format!(
        r#"{{
        outputs = {{ self }}: {{
            packages.x86_64-linux.default = builtins.derivation {{
                name = {expr};
                system = "x86_64-linux";
                builder = "/bin/echo";
            }};
        }};
    }}"#
    );
    [("flake.nix".into(), source)].into()
}

#[test]
fn imported_function_builds_a_plan_from_explicit_arguments() {
    let mut files = fixture();
    assert_eq!(
        plan(&files),
        Ok(PackagePlan {
            name: "tiny-1.2.3".into(),
            system: SYSTEM.into(),
            builder: "/bin/echo".into(),
            args: vec!["build tiny-1.2.3".into()],
        })
    );
    files.insert("package.nix".into(), PACKAGE.replace("tiny-", "changed-"));
    assert_eq!(plan(&files).unwrap().name, "changed-1.2.3");
    assert_eq!(
        plan_locked_package_bundle(&files, LOCK, SYSTEM, "other"),
        Err(Error::MissingSource("missing.nix".into()))
    );
    files.insert("missing.nix".into(), "let = ;".into());
    assert!(plan(&files).is_ok());
    assert!(matches!(
        plan_locked_package_bundle(&files, LOCK, SYSTEM, "other"),
        Err(Error::Syntax { .. })
    ));
}

#[test]
fn path_literals_allow_adjacent_tokens_and_comments() {
    for expr in [
        "import ./id.nix{}",
        "import/* comment */./id.nix(1)",
        "(import)./id.nix[1]",
        r#"import ./id.nix"argument""#,
        "import ./id.nix''argument''",
        "import ./id.nix# comment\n{}",
        r#"if import ./value.nix=="ok" then "ok" else "bad""#,
        r#"({ x ?./absent }: "ok") {}"#,
        r#"let f = {}:./absent; in "ok""#,
        r#"let f = assert true;./absent; in "ok""#,
        r#"let f = {}//./absent; in "ok""#,
    ] {
        let mut files = named(expr);
        files.insert("id.nix".into(), r#"_: "ok""#.into());
        files.insert("value.nix".into(), r#""ok""#.into());
        assert_eq!(
            plan(&files).map(|result| result.name),
            Ok("ok".into()),
            "{expr}"
        );
    }
}

#[test]
fn nested_imports_are_relative_to_the_defining_file_even_in_returned_functions() {
    let mut files = named(r#"builtins.import ./src "source""#);
    files.insert("src/default.nix".into(), "name: (import ./lib) name".into());
    files.insert(
        "src/lib/default.nix".into(),
        "name: name + (import ../../suffix.nix)".into(),
    );
    files.insert("suffix.nix".into(), r#""-ok""#.into());
    files.insert(
        "lib/default.nix".into(),
        r#"throw "wrong directory""#.into(),
    );
    assert_eq!(plan(&files).unwrap().name, "source-ok");
    files.insert(
        "src/lib/default.nix".into(),
        "name: import ../../../suffix.nix".into(),
    );
    assert_eq!(plan(&files), Err(Error::InvalidSourcePath));
}

#[test]
fn normalize_before_looking_up_files_and_directory_defaults() {
    let mut files = named(
        "(import ./.) + (import ./lib/.) + (import ./lib/deep) + (import ./missing/../suffix.nix/.)",
    );
    files.insert("default.nix".into(), r#""root-""#.into());
    files.insert("lib/default.nix".into(), r#""lib-""#.into());
    files.insert("lib/deep/default.nix".into(), "import ../.".into());
    files.insert("suffix.nix".into(), r#""done""#.into());
    assert_eq!(plan(&files).unwrap().name, "root-lib-lib-done");
    files.insert(
        "lib/deep/default.nix".into(),
        "import ././x/../../../.".into(),
    );
    assert_eq!(plan(&files).unwrap().name, "root-lib-root-done");
    files.insert("default.nix".into(), "import ./lib/..".into());
    assert_eq!(plan(&files), Err(Error::Recursion));
}

#[test]
fn directory_import_requires_its_own_default_file() {
    assert_eq!(
        plan(&named("import ./.")),
        Err(Error::MissingSource("default.nix".into()))
    );
    let mut files = named("import ./lib/./other/..");
    files.insert("lib/other".into(), "null".into());
    files.insert("lib/default.nix/default.nix".into(), r#""wrong""#.into());
    assert_eq!(
        plan(&files),
        Err(Error::MissingSource("lib/default.nix".into()))
    );
}

#[test]
fn imports_cannot_capture_caller_names_or_dynamic_scopes() {
    for expr in [
        r#"let secret = "caller"; in import ./value.nix"#,
        r#"with { secret = "caller"; }; import ./value.nix"#,
    ] {
        let mut files = named(expr);
        files.insert("value.nix".into(), "if false then secret else null".into());
        assert_eq!(plan(&files), Err(Error::Undefined("secret".into())));
        files.insert(
            "value.nix".into(),
            r#"toString (builtins.length [ 1 2 ])"#.into(),
        );
        assert_eq!(plan(&files).unwrap().name, "2");
    }
    let files = named(r#"let import = _: "local"; in import ./absent.nix"#);
    assert_eq!(plan(&files).unwrap().name, "local");
}

#[test]
fn strict_cycles_fail_while_recursive_sets_are_lazy() {
    let mut files = named("import ./a.nix");
    files.insert("a.nix".into(), "import ./dir".into());
    files.insert("dir/default.nix".into(), "import ../a.nix".into());
    assert_eq!(plan(&files), Err(Error::Recursion));
    files.insert("a.nix".into(), "import ./a.nix".into());
    assert_eq!(plan(&files), Err(Error::Recursion));
    let mut files = named("(import ./dir).next.name");
    files.insert(
        "dir/default.nix".into(),
        r#"{ name = "lazy"; next = import ./default.nix; }"#.into(),
    );
    assert_eq!(plan(&files).unwrap().name, "lazy");
}

#[test]
fn single_source_entry_points_never_enable_paths() {
    for expr in [
        "import ./package.nix",
        "builtins.import ./package.nix",
        "import src/package.nix",
        "let p = src/package.nix; in 1",
        "if false then ./missing else 1",
    ] {
        assert!(matches!(evaluate(expr), Err(Error::Unsupported(_))));
    }
    assert!(matches!(
        evaluate_output(ROOT, &BTreeMap::new(), &[]),
        Err(Error::Unsupported(_))
    ));
    assert!(matches!(
        plan_locked_package(ROOT, LOCK, SYSTEM, "default"),
        Err(Error::Unsupported(_))
    ));
}

#[test]
fn refuse_external_paths_and_path_coercion() {
    for source in [
        "import ../outside",
        r#"if false then import ../outside else "safe""#,
        "import ./x/../../outside",
        "import ./dir//file",
        "import ./dir/",
        "import ./..",
        "import ./dir/./../../dir/file",
        r#"if false then import ./x/../../x else "ok""#,
        r#"import ./${"file"}"#,
        r#"import ./a${"file"}"#,
        r#"import ./x\file"#,
        "import <package>",
        "import /outside",
        "import ~/file",
        "import./package.nix",
        r#"import "./package.nix""#,
        "import lib/../../outside",
        r#"import lib/${"/a"}"#,
        r#"import (if true then "./a" else ./b)"#,
        r#"let p = "./"; in import (p + "a")"#,
        r#"import (./. + "/a")"#,
        r#"import { outPath = "./a"; }"#,
        r#""${./a}""#,
        "let file = ./a; in file",
        r#"if ../a == ../a then "yes" else "no""#,
        "toString ./a",
        r#"builtins.readFile "./a""#,
        "builtins.readFile ../a",
        "builtins.readFile ./dir/../../a",
    ] {
        let mut files = named(source);
        files.insert("a".into(), r#""bad""#.into());
        assert!(
            matches!(
                plan(&files),
                Err(Error::InvalidSourcePath | Error::Unsupported(_) | Error::LookupPath(_))
            ),
            "{source}: {:?}",
            plan(&files)
        );
    }
    // This is an actual workspace filename. Only a supplied entry may satisfy it.
    assert_eq!(
        plan(&named("import ./Cargo.toml")),
        Err(Error::MissingSource("Cargo.toml".into()))
    );
}

#[test]
fn reject_ambiguous_names_and_require_a_real_root_file() {
    for key in [
        "",
        ".",
        "..",
        "/root",
        "./alias",
        "../escape",
        "a/../x",
        "a/./x",
        "a//b",
        "a/",
        "x\0y",
        "x\\y",
        "C:/x",
        "https://example",
        "package.nix/nested",
        &"a".repeat(513),
    ] {
        let mut files = fixture();
        files.insert(key.into(), "null".into());
        assert_eq!(plan(&files), Err(Error::InvalidSourcePath), "{key:?}");
    }
    let files = [("flake.nix/default.nix".into(), ROOT.into())].into();
    assert_eq!(plan(&files), Err(Error::MissingSource("flake.nix".into())));
}

#[test]
fn lock_and_package_restrictions_apply_to_every_bundle() {
    assert_eq!(
        plan_locked_package_bundle(&Sources::new(), "{}", SYSTEM, "default"),
        Err(Error::InvalidLock)
    );
    let mut files = fixture();
    files.insert(
        "flake.nix".into(),
        ROOT.replace("{ self }", "{ self, dep }"),
    );
    assert_eq!(
        plan(&files),
        Err(Error::Unsupported("implicit flake inputs"))
    );
    let mut files = fixture();
    files.insert(
        "package.nix".into(),
        PACKAGE.replace("inherit system;", "inherit system; env = {};"),
    );
    assert_eq!(
        plan(&files),
        Err(Error::Unsupported("extra derivation attributes"))
    );
    files.insert(
        "package.nix".into(),
        PACKAGE.replace("/bin/echo", "builtin:fetchurl"),
    );
    assert_eq!(
        plan(&files),
        Err(Error::Unsupported("internal Nix builder"))
    );
}

#[test]
fn bundle_size_and_file_count_include_unused_entries() {
    let mut files = fixture();
    files.insert("unused.nix".into(), " ".repeat(1024 * 1024));
    assert_eq!(plan(&files), Err(Error::Limit));
    let mut files = fixture();
    for n in 0..126 {
        files.insert(format!("extra-{n}"), String::new());
    }
    assert!(plan(&files).is_ok());
    files.insert("extra".into(), String::new());
    assert_eq!(plan(&files), Err(Error::Limit));
}

#[test]
fn demanded_sources_share_the_token_and_nesting_limits() {
    let mut files = named("(import ./a) + (import ./b)");
    let many = format!(r#"let unused = [ {} ]; in "ok""#, "0 ".repeat(66_000));
    files.insert("a".into(), many.clone());
    files.insert("b".into(), r#""ok""#.into());
    assert_eq!(plan(&files).unwrap().name, "okok");
    files.insert("b".into(), many);
    assert_eq!(plan(&files), Err(Error::Limit));

    let mut files = named("import ./0");
    for n in 0..100 {
        files.insert(n.to_string(), format!("import ./{}", n + 1));
    }
    files.insert("100".into(), r#""bottom""#.into());
    assert_eq!(plan(&files), Err(Error::Limit));
}

#[test]
fn import_cache_uses_canonical_file_names_and_a_shared_work_budget() {
    // One evaluation of this sum fits the work limit, two do not.
    let costly = format!(
        r#"let s = "{}"; sum = {}s; in if sum == sum then "x" else "y""#,
        "z".repeat(4096),
        "s + ".repeat(47)
    );
    let mut files = named("(import ./x/../dir/.) + (import ./dir/default.nix)");
    files.insert("dir/default.nix".into(), costly.clone());
    assert_eq!(plan(&files).unwrap().name, "xx");
    let mut files = named("(import ./a) + (import ./b)");
    files.insert("a".into(), costly.clone());
    files.insert("b".into(), costly);
    assert_eq!(plan(&files), Err(Error::Limit));
}

#[test]
fn equality_respects_first_identifier_use_across_demanded_files() {
    for (expr, expected) in [
        (
            r#"let zulu = 0; in if import ./compare then "yes" else "no""#,
            Ok("no".into()),
        ),
        (
            r#"if import ./seed && import ./compare then "yes" else "no""#,
            Ok("no".into()),
        ),
        (
            r#"if import ./compare then "yes" else "no""#,
            Err(Error::Throw("early".into())),
        ),
        (
            r#"if (import ./one) == (import ./two) then "yes" else "no""#,
            Ok("no".into()),
        ),
        (
            r#"if (import ./two) == (import ./one) then "yes" else "no""#,
            Err(Error::Throw("early".into())),
        ),
    ] {
        let mut files = named(expr);
        files.insert("seed".into(), "let zulu = 1; in true".into());
        files.insert(
            "compare".into(),
            r#"{ alpha = throw "early"; zulu = 1; } == { alpha = 0; zulu = 2; }"#.into(),
        );
        files.insert(
            "one".into(),
            r#"{ zulu = 1; alpha = throw "early"; }"#.into(),
        );
        files.insert("two".into(), "{ alpha = 0; zulu = 2; }".into());
        assert_eq!(plan(&files).map(|plan| plan.name), expected, "{expr}");
    }
}

#[test]
fn read_file_uses_exact_supplied_text_in_the_defining_directory() {
    let mut files = named("builtins.readFile (import ./lib/file.nix)");
    files.insert("lib/file.nix".into(), "./version".into());
    files.insert("version".into(), "wrong".into());
    files.insert("lib/version".into(), "tiny-2".into());
    assert_eq!(plan(&files).unwrap().name, "tiny-2");
    files.insert("lib/version".into(), "a\0b".into());
    assert_eq!(plan(&files), Err(Error::Unsupported("NUL in readFile")));
    files.remove("lib/version");
    files.insert("lib/version/default.nix".into(), "wrong".into());
    assert_eq!(
        plan(&files),
        Err(Error::MissingSource("lib/version".into()))
    );
    assert_eq!(
        plan(&named("builtins.readFile ./Cargo.toml")),
        Err(Error::MissingSource("Cargo.toml".into()))
    );
}

#[test]
fn version_manifest_filters_packages_by_major_component() {
    let files = [
        (
            "flake.nix".into(),
            include_str!("fixtures/versions/flake.nix").into(),
        ),
        (
            "versions.json".into(),
            include_str!("fixtures/versions/versions.json").into(),
        ),
    ]
    .into();
    let package = |key| plan_locked_package_bundle(&files, LOCK, SYSTEM, key);
    let search = package("search").unwrap();
    assert_eq!(search.name, "search-2.03.4-pre1");
    assert_eq!(
        search.args,
        ["--major", "2", "--components", "2", "03", "4", "pre", "1"]
    );
    assert_eq!(package("index").unwrap().name, "index-2.1.0");
    assert_eq!(package("disabled"), Err(Error::Missing("disabled".into())));
}

#[test]
fn less_than_uses_shared_identifier_order_and_orders_paths_by_name() {
    let mut files = named(r#"let alpha = 0; in if import ./compare then "yes" else "no""#);
    files.insert(
        "compare".into(),
        r#"builtins.lessThan [{ zulu = 1; alpha = throw "early"; }] [{ zulu = 2; alpha = 0; }]"#
            .into(),
    );
    assert_eq!(plan(&files), Err(Error::Throw("early".into())));
    for (test, name) in [
        ("builtins.lessThan ./a ./b", "yes"),
        ("./b < ./a", "no"),
        ("./a-b < ./a/b", "yes"),
    ] {
        let files = named(&format!(r#"if {test} then "yes" else "no""#));
        assert_eq!(plan(&files).unwrap().name, name, "{test}");
    }
    for test in [r#"./a < "b""#, r#""a" < ./b"#, "./a < 1"] {
        let files = named(&format!(r#"if {test} then "yes" else "no""#));
        assert!(matches!(plan(&files), Err(Error::Type(_))), "{test}");
    }
}

#[test]
fn sequencing_does_not_skip_deferred_recipes_or_claim_complete_flake_data() {
    let expr = r#"builtins.seq (derivation (throw "attrs")) "ignored""#;
    assert_eq!(plan(&named(expr)), Err(Error::Throw("attrs".into())));
    for expr in [
        r#"builtins.deepSeq self "ignored""#,
        r#"builtins.deepSeq [ (derivation {}) ] "ignored""#,
    ] {
        assert!(
            matches!(plan(&named(expr)), Err(Error::Unsupported(_))),
            "{expr}"
        );
    }
}

#[test]
fn membership_checks_recipe_arguments_before_accepting_shared_identity() {
    let make = |items: &str| {
        named(&format!(
            r#"let d = derivation (throw "attrs"); in if builtins.elem d {items} then "yes" else "no""#
        ))
    };
    assert_eq!(plan(&make("[ d ]")), Err(Error::Throw("attrs".into())));
    assert!(plan(&make("[]")).is_ok());
}

#[test]
fn shared_recipes_demand_explicit_output_names_but_leave_other_fields_lazy() {
    for check in [
        "builtins.elem d [ d ]",
        "[ d ] == [ d ]",
        "{ a = d; } == { a = d; }",
        "builtins.lessThan [ d 1 ] [ d 2 ]",
    ] {
        let expr = format!(
            r#"let d = derivation {{ outputs = [ "out" "dev" ]; name = throw "unused"; }};
               in if {check} then "yes" else "no""#
        );
        assert_eq!(plan(&named(&expr)).unwrap().name, "yes", "{check}");
        let bad = expr.replace("\"dev\"", "(throw \"output\")");
        assert_eq!(plan(&named(&bad)), Err(Error::Throw("output".into())));
    }
}

#[test]
fn package_plans_keep_the_normal_evaluation_depth_limit() {
    let name = r#"let f = n: if n == 0 then "name" else f (n - 1); in f 100"#;
    assert_eq!(plan(&named(name)), Err(Error::Limit));
}
