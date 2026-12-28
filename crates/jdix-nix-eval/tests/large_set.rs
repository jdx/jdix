#![cfg(feature = "verified-sources")]

#[path = "large_set/manifest.rs"]
mod manifest;

use jdix_nix_eval::{ArchiveProfile, CompatibilityTarget::Nix2_36, Error, verified::flake_closure};
use jdix_store::source::{LargeSource, TarballLimits, nar_from_files, nar_hash};
use std::collections::BTreeMap;

const LOCK: &str = r#"{"version":7,"root":"root","nodes":{"root":{}}}"#;
const MODULE: usize = 3 << 20;

fn padded(source: &str) -> String {
    format!("{source}{}", " ".repeat(MODULE))
}

fn flake_nar(expression: &str, files: &[(&str, &[u8])]) -> Vec<u8> {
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
    nar_from_files(
        entries
            .iter()
            .chain(files)
            .map(|&(path, bytes)| (path, bytes, false)),
    )
    .unwrap()
}

fn plan(expression: &str, files: &[(&str, &[u8])]) -> Result<String, Error> {
    let nar = flake_nar(expression, files);
    plan_source(&LargeSource::verify(&nar, &nar_hash(&nar)).unwrap())
}

fn plan_source(root: &LargeSource<'_>) -> Result<String, Error> {
    let graph = flake_closure(LOCK, root, &BTreeMap::new(), "x86_64-linux", "default")?;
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
fn a_field_can_replace_an_operator_for_itself_only() {
    let module = r#"{
        replaced = rec { "__sub" = a: b: "replaced"; x = 3 - 2; }.x;
        plain = toString (3 - 2);
    }"#;
    for (expression, expected) in [
        ("(import ./large.nix).replaced", "replaced"),
        ("(import ./large.nix).plain", "1"),
        // The importing file's bindings do not reach the module.
        (
            r#"let __sub = a: b: "outer"; in (import ./large.nix).plain + (3 - 2)"#,
            "1outer",
        ),
    ] {
        assert_eq!(run(module, expression).as_deref(), Ok(expected));
    }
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
fn large_imports_are_scoped_to_two_verified_closure_modules() {
    // Trailing bytes keep the three modules distinct.
    let data = ["", " ", "  "].map(|end| padded(&format!(r#"{{x="x";}}{end}"#)));
    let files = [("a", &data[0]), ("b", &data[1]), ("c", &data[2])]
        .map(|(path, data)| (path, data.as_bytes()));
    assert_eq!(
        plan("(import ./a).x + (import ./b).x + (import ./a).x", &files),
        Ok("xxx".into())
    );
    assert_eq!(
        plan("(import ./a).x + (import ./b).x + (import ./c).x", &files)
            .unwrap_err()
            .root(),
        &Error::Limit
    );
    // Reading a file as text first does not avoid the count.
    let text = "builtins.substring 0 6 (builtins.readFile ./c)";
    let two = "(import ./a).x + (import ./b).x";
    assert_eq!(
        plan(&format!("{text} + {two}"), &files),
        Ok(r#"{x="x"xx"#.into())
    );
    assert_eq!(
        plan(&format!("{text} + {two} + (import ./c).x"), &files)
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
fn each_large_import_pays_for_its_own_text() {
    // Twelve MiB of ordinary source fit one of the two files as text, not both.
    let large = format!(r#"{{ x = "ok"; }}{}"#, " ".repeat(7 << 20));
    let files = ["x", "y"].map(|path| (path, large.as_bytes()));
    let import = "(import ./x).x + (import ./y).x";
    let read = |path| format!("builtins.substring 0 1 (builtins.readFile ./{path})");
    assert_eq!(
        plan(&format!("{import} + {}", read("y")), &files),
        Ok("okok{".into())
    );
    assert_eq!(
        plan(&format!("{import} + {} + {}", read("y"), read("x")), &files)
            .unwrap_err()
            .root(),
        &Error::Limit
    );
}

#[test]
fn files_with_equal_bytes_share_one_allowance_in_any_order() {
    let [a, b, c] = ["a", "b", "c"].map(|x| padded(&format!(r#"{{x="{x}";}}"#)));
    let files = [("a", &a), ("a2", &a), ("a3", &a), ("b", &b), ("c", &c)]
        .map(|(path, data)| (path, data.as_bytes()));
    let import = |names: &[&str]| {
        let fields = names.iter().map(|name| format!("(import ./{name}).x"));
        plan(&fields.collect::<Vec<_>>().join(" + "), &files)
    };
    for (names, expected) in [
        (["a", "a2", "b"], "aab"),
        (["a", "b", "a2"], "aba"),
        (["b", "a", "a2"], "baa"),
    ] {
        assert_eq!(import(&names), Ok(expected.into()));
    }
    // A copy pays for its text, here from the twelve MiB of ordinary source.
    assert_eq!(import(&["a", "b", "a2", "a3"]), Ok("abaa".into()));
    let ordinary = format!("1{}", " ".repeat((3 << 20) - 1));
    let files = files
        .into_iter()
        .chain([("o", ordinary.as_bytes()), ("p", ordinary.as_bytes())])
        .collect::<Vec<_>>();
    let used = "builtins.substring 0 1 (toString (import ./o + import ./p))";
    for (names, expected) in [
        (vec!["a", "b", "a2"], Ok("aba2".into())),
        (vec!["a", "a2", "b"], Ok("aab2".into())),
        (vec!["a", "b", "a2", "a3"], Err(Error::Limit)),
        (vec!["a", "a2", "a3", "b"], Err(Error::Limit)),
        // The third distinct module still fails, with or without copies.
        (vec!["a", "b", "c"], Err(Error::Limit)),
        (vec!["a", "a2", "b", "c"], Err(Error::Limit)),
    ] {
        let fields = names.iter().map(|name| format!("(import ./{name}).x"));
        let sum = fields.collect::<Vec<_>>().join(" + ");
        let result = plan(&format!("{sum} + {used}"), &files);
        assert_eq!(result.map_err(|e| e.root().clone()), expected, "{names:?}");
    }
}

#[test]
fn reads_of_equal_files_cost_the_same_in_any_order() {
    // Twelve MiB of ordinary source pay for one of these files, not for two.
    let [a, b] = ["a", "b"].map(|x| format!(r#"{{x="{x}";}}{}"#, " ".repeat(7 << 20)));
    let files = [("a", &a), ("a2", &a), ("b", &b)].map(|(path, data)| (path, data.as_bytes()));
    let sum = |uses: &[&str]| {
        let uses = uses.iter().map(|name| match name.strip_prefix("read ") {
            Some(name) => format!("builtins.substring 0 1 (builtins.readFile ./{name})"),
            None => format!("(import ./{name}).x"),
        });
        plan(&uses.collect::<Vec<_>>().join(" + "), &files)
    };
    for (uses, expected) in [
        (["a", "a2", "read a", "b"], "aa{b"),
        (["a2", "a", "read a", "b"], "aa{b"),
        (["a", "read a", "b", "a2"], "a{ba"),
        (["read a", "a", "b", "a2"], "{aba"),
        (["a", "b", "a2", "read a"], "aba{"),
        (["a2", "b", "a", "read a"], "aba{"),
    ] {
        assert_eq!(sum(&uses), Ok(expected.into()), "{uses:?}");
    }
    for uses in [
        ["a", "a2", "read a", "read a2"],
        ["a", "read a", "a2", "read a2"],
        ["read a2", "read a", "a", "a2"],
    ] {
        let error = sum(&uses).unwrap_err();
        assert_eq!(error.root(), &Error::Limit, "{uses:?}");
    }
}

#[test]
fn files_with_equal_bytes_keep_their_own_paths_positions_and_errors() {
    let module = padded(
        r#"{ prefix, header ? __curPos }:
let near = ./near; in
{
  name = prefix + builtins.readFile ./near + builtins.readFile near;
  pos = { a = __curPos; };
    header = header;
  fail = {
    bad = throw "nested";
  };
}"#,
    );
    let files = [
        ("x/large.nix", module.as_bytes()),
        ("x/near", b"1"),
        ("y/large.nix", module.as_bytes()),
        ("y/near", b"2"),
        ("z/large.nix", module.as_bytes()),
        ("z/near", b"3"),
        ("other", &[module.as_bytes(), b" "].concat()),
    ];
    let show = r#"
        load = dir: import (./. + "/${dir}/large.nix") { prefix = dir; };
        tail = file: builtins.substring 51 99 file;
        at = pos: "${tail pos.file}:${toString pos.line}:${toString pos.column}";
        show = dir: let m = load dir; in builtins.concatStringsSep " " [
            m.name (at m.pos.a) (at m.header)
            (at (builtins.unsafeGetAttrPos "name" m)) (at (builtins.unsafeGetAttrPos "header" m))
        ];
    "#;
    let all = r#"builtins.concatStringsSep "|" (map show [ "x" "y" "z" ])"#;
    let other = "(import ./other { prefix = null; }).fail != null";
    let expected = [("x", "1"), ("y", "2"), ("z", "3")].map(|(dir, near)| {
        let file = format!("{dir}/large.nix");
        format!("{dir}{near}{near} {file}:5:15 {file}:1:20 {file}:4:3 {file}:6:5")
    });
    assert_eq!(
        plan(
            &format!("let {show} in if {other} then {all} else null"),
            &files
        ),
        Ok(expected.join("|"))
    );
    for dir in ["x", "y", "z"] {
        let error = plan(
            &format!(r#"let {show} in {all} + (load "{dir}").fail.bad"#),
            &files,
        );
        let Err(Error::At {
            file,
            line: 8,
            column: 5,
            error,
        }) = error
        else {
            panic!("{error:?}");
        };
        assert!(
            file.ends_with(&format!("-source/{dir}/large.nix")),
            "{file}"
        );
        assert_eq!(*error, Error::Throw("nested".into()));
    }
}

/// nixpkgs' Hackage package set passed 16 MiB at dc6ea027. Everything written in
/// Haskell needs it.
#[test]
fn a_module_can_be_larger_than_the_package_set_of_hackage() {
    const LIMIT: usize = 20 << 20;
    let module = |len: usize| {
        let body = "x".repeat((1 << 20) - 64);
        let fields = (0..19).map(|i| format!("k{i} = \"{body}\";\n"));
        let set = format!("{{ {} last = \"ok\"; }}", fields.collect::<String>());
        format!("{set}{}", " ".repeat(len - set.len()))
    };
    let run = |module: &str| {
        let files = [("large.nix", module.as_bytes())];
        plan("(import ./large.nix).last", &files)
    };
    assert_eq!(run(&module(LIMIT)), Ok("ok".into()));
    let err = run(&module(LIMIT + 1)).unwrap_err();
    assert_eq!(err.root(), &Error::Limit);
}

#[test]
fn malformed_and_oversized_modules_fail_before_evaluation() {
    for (bytes, expected) in [
        (
            vec![0xff; MODULE + 1],
            Error::Unsupported("non-UTF-8 source"),
        ),
        (vec![b' '; (20 << 20) + 1], Error::Limit),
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

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_third_large_module_is_refused_before_it_is_read() {
    use std::fs::File;
    use std::os::unix::fs::FileExt;

    let [a, b, c] = ["a", "bb", "ccc"].map(|x| padded(&format!(r#"{{x="{x}";}}"#)));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nar");
    // A body that changed on disk since its archive was verified fails when
    // it is read, and only then.
    let plan = |expression: &str, third: &str| {
        let files = [("a", &a), ("b", &b), ("c", &c), ("same", &a)]
            .map(|(path, data)| (path, data.as_bytes()));
        let nar = flake_nar(expression, &files);
        std::fs::write(&path, &nar).unwrap();
        let archive = TarballLimits::default()
            .read_nar_file(File::open(&path).unwrap(), &nar_hash(&nar))
            .unwrap();
        let name = [
            b"name\0\0\0\0",
            &(third.len() as u64).to_le_bytes()[..],
            third.as_bytes(),
        ];
        let name = name.concat();
        let entry = nar.windows(name.len()).position(|at| at == name).unwrap();
        // The middle of the padding after the module's text.
        let file = File::options().write(true).open(&path).unwrap();
        file.write_all_at(b"x", (entry + MODULE / 2) as u64)
            .unwrap();
        let error = plan_source(&archive.index().unwrap()).unwrap_err();
        error.root().clone()
    };
    let two = "(import ./a).x + (import ./b).x";
    let three = format!("{two} + (import ./c).x");
    assert_eq!(plan(&three, "c"), Error::Limit);
    // Within the count, or as a possible copy, the module has to be read.
    let one = "(import ./a).x + (import ./c).x";
    assert!(matches!(plan(one, "c"), Error::SourceRead(_)));
    let copy = format!("{two} + (import ./same).x");
    assert!(matches!(plan(&copy, "same"), Error::SourceRead(_)));
    // A copy has to read it as well.
    for copy in [
        r#"builtins.stringLength "${./c}""#,
        r#"builtins.stringLength (builtins.path { path = ./.; name = "n"; filter = _: _: true; })"#,
    ] {
        let err = plan(copy, "c");
        assert!(
            matches!(&err, Error::SourceRead(reason) if reason.contains("changed")),
            "{copy}: {err}"
        );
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
    let err = run(&generated("x = ;", packages), select).unwrap_err();
    assert!(matches!(err.root(), Error::Syntax { .. }), "{err:?}");
    // Only flat static names keep their source. The wrapper has no room for
    // a set of this size.
    for shared in ["x.y = 1;", "inherit prefix;"] {
        let err = run(&generated(shared, packages), select).unwrap_err();
        assert_eq!(err.root(), &Error::Limit, "{shared}");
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

#[test]
fn only_sets_with_flat_names_are_taken_out_of_the_wrapper() {
    let zeros = |count: usize| "0 ".repeat(count);
    let select = "toString (import ./large.nix).ok";
    // The larger set needs the ordinary grammar, and fits in the wrapper.
    for (entry, path) in [
        ("x.y =", "x.y"),
        ("inherit (t) k; x =", "x"),
        ("inherit t; x =", "x"),
        ("${t.k} =", "name"),
        ("\"${t.k}\" =", "name"),
    ] {
        let source = format!(
            "let t = {{ k = \"name\"; }}; s = {{ a = [{}]; b = 7; }}; \
             n = {{ {entry} [{}]; }}; in {{ ok = s.b + builtins.length n.{path}; }}",
            zeros(4000),
            zeros(5000)
        );
        assert_eq!(run(&source, select), Ok("5007".into()), "{entry}");
    }
    // Neither does the last set have to be flat, if another one is.
    let shared = format!("{{ a = [{0}]; b = 7; c = [{0}]; }}", zeros(5000));
    for last in [
        "{ inherit (s) b; ok = s.b; }",
        "{ x.y = s.b; ok = s.b; }",
        "rec { ok = b; b = s.b; }",
    ] {
        for shared in [&shared, "{ b = 7; }"] {
            let source = format!("let s = {shared}; in {last}");
            assert_eq!(run(&source, select), Ok("7".into()), "{last}");
        }
        assert_eq!(
            run(
                &last.replace("s.b", "7").replace("(s)", "({ b = 7; })"),
                select
            )
            .unwrap_err()
            .root(),
            &Error::Limit,
            "{last}"
        );
    }
    // Semicolons, dots and inherit inside a value belong to that value.
    let value = format!(
        "let c.d = 1; inherit (t) k; e = with t; k; in with t; assert c.d == 1; \
         assert let f = with t; k; in f == e; [{}]",
        zeros(5000)
    );
    let source = format!(
        "let t = {{ k = 1; }}; n = {{ x = {value}; or = {value}; \"z\" = {value}; \
         ${{\"w\"}} = 1; }}; in {{ ok = builtins.length n.x + n.w; }}"
    );
    assert_eq!(run(&source, select), Ok("5001".into()));
    // Every spelling of a string without interpolation is a static name.
    for name in [
        r#""k""#,
        r#"("k")"#,
        r#"(("k"))"#,
        "''k''",
        "(''k'')",
        "x:k",
        "(x:k)",
    ] {
        let source = format!("{{ ${{{name}}} = 7; ok = 1; }}");
        let select = format!("toString (import ./large.nix).${{{name}}}");
        assert_eq!(run(&source, &select), Ok("7".into()), "{name}");
    }
    // These are dynamic, dotted or malformed.
    for entry in [
        r#"${("k" + "")} = 7;"#,
        r#"${"${"k"}"} = 7;"#,
        r#"${("k")}.x = 7;"#,
        r#"${(("k")} = 7;"#,
        r#"${("k"))} = 7;"#,
    ] {
        let source = format!("{{ {entry} ok = 1; }}");
        assert!(run(&source, select).is_err(), "{entry}");
    }
}

#[test]
fn dotted_bindings_extend_the_fields_of_a_large_set() {
    let fill = (0..2500).map(|i| format!("f{i} = 0;")).collect::<String>();
    let module = |fields: &str, more: &str, ok: &str| {
        let set = format!("s = {{ {fields} {fill} }};");
        [
            format!("let {set} {more} in {{ ok = {ok}; }}"),
            format!("let {more} {set} in {{ ok = {ok}; }}"),
        ]
    };
    let select = "toString (import ./large.nix).ok";
    for (fields, more, ok, expected) in [
        ("a = { x = 1; };", "s.a.y = 2;", "s.a.y * 10 + s.a.x", "21"),
        (
            "a = { x.p = 1; };",
            "s.a.x.q = 2;",
            "s.a.x.p + s.a.x.q",
            "3",
        ),
        ("a = { x = 1; };", "s.a = { y = 2; };", "s.a.y + s.a.x", "3"),
        ("a = { x = 1; }; a = { y = 2; };", "", "s.a.y + s.a.x", "3"),
        ("a = { x = 1; };", "s.b.y = 2;", "s.a.x + s.b.y", "3"),
        ("a = { x = b; };", "s.a.y = 2; b = 3;", "s.a.x + s.a.y", "5"),
    ] {
        for source in module(fields, more, ok) {
            assert_eq!(run(&source, select), Ok(expected.into()), "{fields} {more}");
        }
    }
    for (fields, more, name) in [
        ("a = { x = 1; };", "s.a.x = 2;", "x"),
        ("a = 1;", "s.a.x = 2;", "a"),
        ("a = { x = 1; };", "s.a = 2;", "a"),
        ("a = { x }: x;", "s.a.x = 2;", "a"),
        ("a = { x = 1; } // { };", "s.a.y = 2;", "a"),
    ] {
        for source in module(fields, more, "1") {
            assert_eq!(
                run(&source, select).unwrap_err().root(),
                &Error::Duplicate(name.into()),
                "{fields} {more}"
            );
        }
    }
    // The first declaration decides whether the merged set is recursive.
    let [first, last] = module("a = rec { x = y; y = 1; };", "s.a.z = 2;", "s.a.x");
    assert_eq!(run(&first, select), Ok("1".into()));
    assert_eq!(
        run(&last, select).unwrap_err().root(),
        &Error::Undefined("y".into())
    );
    // A merged field keeps its position.
    let [source, _] = module("\n a = { x =\n  throw \"x\"; };", "s.a.y = 2;", "s.a.x");
    let error = run(&source, select).unwrap_err();
    assert!(
        matches!(
            error,
            Error::At {
                line: 2,
                column: 8,
                ..
            }
        ),
        "{error:?}"
    );
}

#[test]
fn merged_fields_spend_the_forced_token_budget() {
    // Each field has 7,804 tokens, so 16 of them fit in 131,072.
    let field = format!("{{ x = [{}]; }}", "0 ".repeat(7797));
    let source = |merged: usize| {
        let fields = (0..17)
            .map(|i| format!("k{i} = {field};"))
            .collect::<String>();
        let more = (0..merged)
            .map(|i| format!("s.k{i}.y = 1;"))
            .collect::<String>();
        format!("let s = {{ {fields} }}; {more} in {{ ok = \"ok\"; }}")
    };
    let ok = "(import ./large.nix).ok";
    assert_eq!(run(&source(16), ok), Ok("ok".into()));
    assert_eq!(run(&source(17), ok).unwrap_err().root(), &Error::Limit);
    // Two sets can't merge once the budget is spent, but a name bound twice is
    // still reported when either value can't be a set.
    for (fields, more, expected) in [
        ("a = { x = 1; };", "s.a.y = 1;", Error::Limit),
        ("a = 1; a = 2;", "", Error::Duplicate("a".into())),
        ("a = 1;", "s.a.y = 1;", Error::Duplicate("a".into())),
        ("a = { x = 1; };", "s.a = 1;", Error::Duplicate("a".into())),
        (
            "a = { x = 1; } // { };",
            "s.a.y = 1;",
            Error::Duplicate("a".into()),
        ),
    ] {
        // 16 merged fields leave 6,208 tokens, and k16 takes all but 2.
        let last = format!("k16 = {{ x = [{}]; }};", "0 ".repeat(6199));
        let fill = (0..16).map(|i| format!("k{i} = {field};"));
        let merge = (0..17).map(|i| format!("s.k{i}.y = 1;"));
        let source = format!(
            "let {} s = {{ {} {last} {fields} }}; {more} in {{ ok = \"ok\"; }}",
            merge.collect::<String>(),
            fill.collect::<String>(),
        );
        assert_eq!(
            run(&source, ok).unwrap_err().root(),
            &expected,
            "{fields} {more}"
        );
    }
}

#[test]
fn function_fields_print_the_name_of_their_binding() {
    use jdix_nix_eval::verified::{Attribute, AttributeRequest, SourceOptions, evaluate_attribute};
    let module = generated(
        r#"f = x: (y: { a }: x); "a b" = { a }: a; g = (x: x) (y: y);"#,
        r#"shared = { inherit (sources) f "a b" g; inner = sources.f 1; };
           h = x: y: x;"#,
    );
    let flake = r#"{ outputs = {self}: { lib = let
        large = import ./large.nix { prefix = ""; };
    in large.shared // { inherit (large) h; last = large.shared.inner 2; other = large.h 1; }; }; }"#;
    // Nix 2.36.0 prints the same names for a set of any size.
    for source in [module.clone(), padded(&module)] {
        let files = [("flake.nix", flake), ("large.nix", &source)];
        let nar = nar_from_files(files.map(|(path, text)| (path, text.as_bytes(), false))).unwrap();
        let root = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
        let printed = evaluate_attribute(
            LOCK,
            &root,
            "",
            &BTreeMap::new(),
            "x86_64-linux",
            AttributeRequest::new(Attribute::Fragment("lib")),
            SourceOptions::default(),
        )
        .unwrap()
        .value
        .to_string();
        let names: Vec<_> = printed
            .split('»')
            .filter_map(|part| Some(part.split_once("«")?.1.split_once(" @ ")?.0))
            .collect();
        assert_eq!(
            names,
            [
                r#"lambda "a b""#,
                "lambda f",
                "lambda",
                "lambda h",
                "lambda f",
                "lambda f",
                "lambda h"
            ],
            "{printed}"
        );
    }
}
