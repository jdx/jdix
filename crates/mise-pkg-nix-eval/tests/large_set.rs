#![cfg(feature = "verified-sources")]

use mise_pkg_nix_eval::{
    ArchiveProfile, CompatibilityTarget::Nix2_36, Error, verified::flake_closure,
};
use mise_pkg_store::source::{LargeSource, nar_from_files, nar_hash};
use std::collections::BTreeMap;

const LOCK: &str = r#"{"version":7,"root":"root","nodes":{"root":{}}}"#;
const MODULE: usize = 3 << 20;

fn padded(source: &str) -> String {
    format!("{source}{}", " ".repeat(MODULE))
}

fn plan(expression: &str, files: &[(&str, &[u8])]) -> Result<String, Error> {
    let flake = format!(
        r#"{{ outputs = {{self}}: {{ packages.x86_64-linux.default = derivation {{
            name = "large"; system = "x86_64-linux"; builder = "/ignore";
            result = ({expression});
        }}; }}; }}"#
    );
    let entries = [
        ("flake.nix", flake.as_bytes()),
        ("flake.lock", LOCK.as_bytes()),
    ];
    let nar = nar_from_files(
        entries
            .iter()
            .chain(files)
            .map(|&(path, bytes)| (path, bytes, false)),
    )
    .unwrap();
    let root = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
    let graph = flake_closure(LOCK, &root, &BTreeMap::new(), "x86_64-linux", "default")?;
    Ok(graph.derivations[&graph.drv_path].json["env"]["result"]
        .as_str()
        .unwrap()
        .to_owned())
}

fn run(module: &str, expression: &str) -> Result<String, Error> {
    plan(expression, &[("large.nix", padded(module).as_bytes())])
}

#[test]
fn closures_capture_the_right_scope_and_share_no_argument_values() {
    let module = r#"{ prefix, suffix ? "!" }: self: {
        label = prefix + self.name + suffix;
        sibling = builtins.readFile ./sibling;
        unused = throw "unused";
    }"#;
    let result = plan(
        r#"let f = import ./large.nix;
               first = f {prefix="a";} {name="1";};
               second = f {prefix="b"; suffix="?";} {name="2";};
           in first.label + second.label + first.sibling"#,
        &[("large.nix", padded(module).as_bytes()), ("sibling", b"ok")],
    );
    assert_eq!(result, Ok("a1!b2?ok".into()));
    assert_eq!(
        run(
            r#"self: { a = self.b; b = "ok"; }"#,
            "let x = import ./large.nix x; in x.a"
        ),
        Ok("ok".into())
    );
    assert_eq!(
        run(
            "self: { a = self.a; }",
            "let x = import ./large.nix x; in x.a"
        )
        .unwrap_err()
        .root(),
        &Error::Recursion
    );
}

#[test]
fn unused_fields_still_report_errors() {
    let select = "(import ./large.nix).ok";
    assert!(matches!(
        run(r#"{ok="ok"; unused = ;}"#, select).unwrap_err().root(),
        Error::Syntax { .. }
    ));
    assert_eq!(
        run(r#"{ok="ok"; unused = missing;}"#, select)
            .unwrap_err()
            .root(),
        &Error::Undefined("missing".into())
    );
    assert_eq!(
        run(r#"{ok="ok"; ok = 2;}"#, select).unwrap_err().root(),
        &Error::Duplicate("ok".into())
    );
    let nested = "{\n  ok = {\n    bad = throw \"nested\";\n  };\n}";
    let error = run(nested, "(import ./large.nix).ok.bad").unwrap_err();
    assert!(
        matches!(
            error,
            Error::At {
                line: 3,
                column: 5,
                ..
            }
        ),
        "{error:?}"
    );
}

#[test]
fn large_import_is_scoped_to_one_verified_closure_module() {
    let data = padded(r#"{x="x";}"#);
    let files = [("a", data.as_bytes()), ("b", data.as_bytes())];
    assert_eq!(
        plan("(import ./a).x + (import ./a).x", &files),
        Ok("xx".into())
    );
    assert_eq!(
        plan("(import ./a).x + (import ./b).x", &files)
            .unwrap_err()
            .root(),
        &Error::Limit
    );
    let nar = nar_from_files(files.iter().map(|&(path, bytes)| (path, bytes, false))).unwrap();
    let source = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
    assert_eq!(
        Nix2_36.evaluate_archive_with_profile("import ./a", &source, ArchiveProfile::Nixpkgs),
        Err(Error::Limit)
    );
    assert_eq!(
        run("1", "import ./large.nix").unwrap_err().root(),
        &Error::Limit
    );
}

#[test]
fn ordinary_modules_with_dotted_bindings_can_coexist_with_a_compact_set() {
    let mut ordinary = br#"{ item.name = "a"; item.value = "b"; }"#.to_vec();
    ordinary.resize(MODULE, b' ');
    let large = padded(r#"x: { result = x + "c"; }"#);
    let files = [
        ("ordinary", ordinary.as_slice()),
        ("large", large.as_bytes()),
    ];
    // The compact set supports only flat static keys. Both orders must
    // leave its single slot available to the larger module.
    let item = "(import ./ordinary).item.name";
    let result = r#"(import ./large "b").result"#;
    for (left, right, expected) in [(item, result, "abc"), (result, item, "bca")] {
        assert_eq!(
            plan(&format!("{left} + {right}"), &files),
            Ok(expected.into())
        );
    }

    // Keep the standalone Nixpkgs profile's two MiB ceiling.
    ordinary.truncate((2 << 20) + 1);
    let nar = nar_from_files([("ordinary", ordinary.as_slice(), false)]).unwrap();
    let source = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
    assert_eq!(
        Nix2_36.evaluate_archive_with_profile(item, &source, ArchiveProfile::Nixpkgs),
        Err(Error::Limit)
    );
}

#[test]
fn only_verified_closures_decode_large_json_manifests() {
    let expr = "(builtins.fromJSON (builtins.readFile ./manifest.json)).name";
    let mut data = br#"{"name":"ok"}"#.to_vec();
    data.resize(3 << 20, b' ');
    assert_eq!(plan(expr, &[("manifest.json", &data)]), Ok("ok".into()));
    data.push(b' ');
    assert_eq!(
        plan(expr, &[("manifest.json", &data)]).unwrap_err().root(),
        &Error::Limit
    );

    // The Nixpkgs archive profile can read this file, but its JSON
    // decoder still stops at one MiB outside closure planning.
    data.truncate((1 << 20) + 1);
    let nar = nar_from_files([("manifest.json", data.as_slice(), false)]).unwrap();
    let source = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
    assert_eq!(
        Nix2_36.evaluate_archive_with_profile(expr, &source, ArchiveProfile::Nixpkgs),
        Err(Error::Limit)
    );
}

#[test]
fn reading_an_imported_file_still_pays_for_all_text() {
    let large = format!(r#"{{ x = "ok"; }}{}"#, " ".repeat(12 << 20));
    let files = [("x", large.as_bytes())];
    assert_eq!(plan("(import ./x).x", &files), Ok("ok".into()));
    assert_eq!(
        plan("(import ./x).x + builtins.readFile ./x", &files)
            .map(|contents| contents.len())
            .unwrap_err()
            .root(),
        &Error::Limit
    );
}

#[test]
fn malformed_and_oversized_modules_fail_before_evaluation() {
    for (bytes, expected) in [
        (
            vec![0xff; MODULE + 1],
            Error::Unsupported("non-UTF-8 source"),
        ),
        (vec![b' '; (16 << 20) + 1], Error::Limit),
    ] {
        assert_eq!(
            plan("import ./bad", &[("bad", &bytes)]).unwrap_err().root(),
            &expected
        );
    }
    let oversized = format!("{{ok=1; ignored = [{}];}}", "0 ".repeat(8192));
    assert_eq!(
        run(&oversized, "(import ./large.nix).ok")
            .unwrap_err()
            .root(),
        &Error::Limit
    );
}

#[test]
fn forced_fields_share_a_reparse_budget_and_repeated_uses_share_syntax() {
    let body = format!("builtins.length [{}]", "0 ".repeat(7800));
    let fields = (0..17)
        .map(|i| format!("k{i} = {body};"))
        .collect::<String>();
    let source = format!("x: {{ {fields} }}");
    let total = |distinct: bool| {
        let sum = (0..17)
            .map(|i| format!("(f {i}).k{}", if distinct { i } else { 0 }))
            .collect::<Vec<_>>()
            .join(" + ");
        format!("let f = import ./large.nix; in builtins.toString ({sum})")
    };
    assert_eq!(run(&source, &total(false)), Ok("132600".into()));
    assert_eq!(
        run(&source, &total(true)).unwrap_err().root(),
        &Error::Limit
    );
}

#[test]
fn compact_fields_preserve_the_identity_of_forwarded_functions() {
    // Stock Nix compares the function by identity inside the result sets.
    let module = "fn: { forward = fn; }";
    let expr = r#"let wrap = import ./large.nix; ident = x: x; in
        if (wrap ident) == (wrap ident) && (wrap ident) != (wrap (x: x))
        then "shared" else "unexpected""#;
    for source in [module.to_owned(), padded(module)] {
        assert_eq!(
            plan(expr, &[("large.nix", source.as_bytes())]),
            Ok("shared".into())
        );
    }
}
