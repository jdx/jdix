#![cfg(feature = "verified-sources")]

#[path = "large_set/manifest.rs"]
mod manifest;

use jdix_nix_eval::{ArchiveProfile, CompatibilityTarget::Nix2_36, Error, verified::flake_closure};
use jdix_store::source::{LargeSource, nar_from_files, nar_hash};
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

#[test]
fn a_wrapped_set_keeps_the_callers_scope_and_module_positions() {
    let module = r#"{ prefix, suffix ? "!" }:
      let
        scope = f: let self = f self; in self;
        label = name: prefix + name + suffix;
      in scope (self: {
        item = { name = "entry"; };
        result = label "${self.item.name}:${{ key = "ok"; }.key}";
        sibling = builtins.readFile ./${self.item.name};
        unused = throw "unused";
      })"#;
    let select = r#"let f = import ./generated.nix;
                        a = f {prefix="a";};
                        b = f {prefix="b"; suffix="?";};
                    in a.result + b.result + a.sibling"#;
    for source in [module.to_string(), padded(module)] {
        let files = [("generated.nix", source.as_bytes()), ("entry", b"data")];
        assert_eq!(plan(select, &files), Ok("aentry:ok!bentry:ok?data".into()));
        let err = plan(r#"(import ./generated.nix { prefix=""; }).unused"#, &files).unwrap_err();
        assert!(
            matches!(
                err,
                Error::At {
                    line: 9,
                    column: 9,
                    ..
                }
            ),
            "{err:?}"
        );
    }
}

#[test]
fn wrapped_fields_are_checked_eagerly_but_forced_on_demand() {
    let select = "(import ./large.nix).result";
    let fields = (0..2500)
        .map(|i| format!("entry{i} = throw \"lazy\";"))
        .collect::<String>();
    let module = |extra: &str| {
        format!(
            "let apply = arg: f: f arg; in apply \"done\" (value: {{ {fields} result = value; {extra} }})"
        )
    };
    assert_eq!(run(&module(""), select), Ok("done".into()));
    assert_eq!(
        run(&module("unused = missing;"), select)
            .unwrap_err()
            .root(),
        &Error::Undefined("missing".into())
    );
    assert_eq!(
        run(&module("entry1 = 1;"), select).unwrap_err().root(),
        &Error::Duplicate("entry1".into())
    );
    assert!(matches!(
        run(&module("broken = ;"), select).unwrap_err().root(),
        Error::Syntax { .. }
    ));
}

#[test]
fn wrapped_set_budgets_the_whole_wrapper_and_each_field() {
    let select = "(import ./large.nix).result";
    let module = |count| {
        format!(
            r#"let pad = [ {} ]; in ({{ result = "ok"; }})"#,
            "0 ".repeat(count)
        )
    };
    assert_eq!(run(&module(8192 - 10), select), Ok("ok".into()));
    assert_eq!(
        run(&module(8192 - 9), select).unwrap_err().root(),
        &Error::Limit
    );
    let field = format!(
        "(x: x) ({{ result = 1; unused = [ {} ]; }})",
        "0 ".repeat(8192)
    );
    assert_eq!(run(&field, select).unwrap_err().root(), &Error::Limit);
    for bad in [
        "(x: x) ({ result = 1; }",
        "(x: x) ({ result = 1; }))",
        "let x = ; in { result = 1; }",
    ] {
        assert!(run(bad, select).is_err());
    }
}

// The shape node2nix generates: packages share a let-bound set of sources.
fn generated(shared: &str, packages: &str) -> String {
    let fill = (0..2500)
        .map(|i| format!("\"@scope/dep-{i}\" = throw \"lazy\";\n"))
        .collect::<String>();
    format!(
        "{{ prefix, suffix ? \"!\" }}:\nlet\n  label = name: prefix + name + suffix;\n  \
         sources = {{\n{shared}\n{fill}}};\nin\n{{\n{packages}\n}}"
    )
}

#[test]
fn a_large_let_bound_set_is_shared_by_the_trailing_set() {
    let module = generated(
        r#""@scope/a-1.0" = { name = label "a"; };
           b = { name = label "b"; file = builtins.readFile ./sibling; };"#,
        r#"one = sources."@scope/a-1.0".name + sources.b.name;
           two = (sources.b // { name = "two"; }).name + sources.b.file;
           count = builtins.toString (builtins.length (builtins.attrNames sources));
           unused = sources."@scope/dep-1";"#,
    );
    let select = r#"let f = import ./large.nix;
                        a = f { prefix = "1"; };
                        b = f { prefix = "2"; suffix = "?"; };
                    in a.one + b.one + a.two + a.count"#;
    for source in [module.clone(), padded(&module)] {
        let files = [("large.nix", source.as_bytes()), ("sibling", b"ok")];
        assert_eq!(plan(select, &files), Ok("1a!1b!2a?2b?twook2502".into()));
        // The filler starts on line 7, after the module's own two lines.
        let err = plan(
            r#"(import ./large.nix { prefix = ""; }).unused"#,
            &[("large.nix", source.as_bytes()), ("sibling", b"ok")],
        )
        .unwrap_err();
        assert!(
            matches!(
                err,
                Error::At {
                    line: 8,
                    column: 1,
                    ..
                }
            ),
            "{err:?}"
        );
    }
}

#[test]
fn a_large_let_bound_set_is_checked_eagerly() {
    let select = r#"(import ./large.nix { prefix = ""; }).ok"#;
    let packages = r#"ok = "ok";"#;
    assert_eq!(run(&generated("", packages), select), Ok("ok".into()));
    for (shared, expected) in [
        ("x = missing;", Error::Undefined("missing".into())),
        ("x = 1; x = 2;", Error::Duplicate("x".into())),
    ] {
        let err = run(&generated(shared, packages), select).unwrap_err();
        assert_eq!(err.root(), &expected, "{shared}");
    }
    // Only flat static names keep their source.
    for shared in ["x = ;", "x.y = 1;", "inherit prefix;"] {
        let err = run(&generated(shared, packages), select).unwrap_err();
        assert!(matches!(err.root(), Error::Syntax { .. }), "{err:?}");
    }
}

#[test]
fn all_large_sets_of_a_module_share_one_budget() {
    // Two sets of 9 fields each hold less than 131,072 tokens, but not
    // together. Forcing fields of one set leaves less for the other.
    let body = format!("builtins.length [{}]", "0 ".repeat(7800));
    let fields = (0..9)
        .map(|i| format!("k{i} = {body};"))
        .collect::<String>();
    let source = format!("let shared = {{ {fields} }}; in {{ inherited = shared; {fields} }}");
    let select = |own: usize, shared: usize| {
        let own = (0..own).map(|i| format!("m.k{i}"));
        let shared = (0..shared).map(|i| format!("m.inherited.k{i}"));
        let sum = own.chain(shared).collect::<Vec<_>>().join(" + ");
        format!("let m = import ./large.nix; in builtins.toString ({sum})")
    };
    assert_eq!(run(&source, &select(8, 8)), Ok("124800".into()));
    assert_eq!(
        run(&source, &select(9, 8)).unwrap_err().root(),
        &Error::Limit
    );
    // Fields are counted across both sets too.
    let many = |count: usize| (0..count).map(|i| format!("k{i}=1;")).collect::<String>();
    let source = |count| {
        format!(
            "let shared = {{ {} }}; in {{ ok = \"ok\"; {} }}",
            many(16_384),
            many(count)
        )
    };
    let ok = "(import ./large.nix).ok";
    assert_eq!(run(&source(16_383), ok), Ok("ok".into()));
    assert_eq!(run(&source(16_384), ok).unwrap_err().root(), &Error::Limit);
}

#[test]
fn a_let_bound_set_of_any_size_fits_beside_the_wrapper() {
    // The set has 14 tokens besides the zeros, and the wrapper has 10.
    let set = |tokens: usize| {
        let zeros = "0 ".repeat(tokens - 14);
        format!("{{ a = [{zeros}]; b = 7; c = 0; }}")
    };
    let select = "toString (import ./large.nix).ok";
    for tokens in [8181, 8182, 8183, 8184, 8191, 8192, 8193, 8194, 8195] {
        let set = set(tokens);
        let source = format!("let s = {set}; t = 1; in {{ ok = s.b + t; }}");
        assert_eq!(run(&source, select), Ok("8".into()), "{tokens}");
    }
    // Several sets that fit alone but not together.
    let names = ["r", "s", "t", "u"];
    let sets = names
        .map(|name| format!("{name} = {};", set(4000)))
        .concat();
    let source = format!("let {sets} in {{ ok = r.b + s.b + t.b + u.b; }}");
    assert_eq!(run(&source, select), Ok("28".into()));
    // A smaller set that isn't flat stays in the wrapper.
    let sets = format!("s = {}; n = {{ x.y = 1; }};", set(8180));
    let source = format!("let {sets} in {{ ok = s.b + n.x.y; }}");
    assert_eq!(run(&source, select), Ok("8".into()));
}
