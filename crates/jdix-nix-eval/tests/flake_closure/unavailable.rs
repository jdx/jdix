//! Locked inputs without a verified archive.
use super::*;
use jdix_nix_eval::verified::{SourceOptions, resolve_installable_at_with_sources};

const CHILD: &str = r#"{ outputs = { self }: { name = "child"; }; }"#;
const PARENT: &str = r#"{
  inputs.child.url = "github:example/child";
  outputs = { self, child }: { name = "parent-" + child.name; };
}"#;

struct Fixture {
    parent: Archive,
    child: Archive,
    lib: Archive,
}

impl Fixture {
    fn new() -> Self {
        Self {
            parent: archive(&[("flake.nix", PARENT)]),
            child: archive(&[("flake.nix", CHILD)]),
            lib: archive(&[("flake.nix", r#"{ outputs = { self }: { name = "lib"; }; }"#)]),
        }
    }

    // The root locks "lib" and "parent", which locks "child".
    fn lock(&self, root: Value) -> String {
        let mut parent = github("parent", &self.parent.hash);
        parent["inputs"] = json!({ "child": "child" });
        let nodes = json!({
            "lib": github("lib", &self.lib.hash),
            "parent": parent,
            "child": github("child", &self.child.hash),
        });
        lock(nodes, root)
    }

    fn run(
        &self,
        flake: &str,
        lock: &str,
        inputs: &[(&str, &Archive)],
        unavailable: &[&str],
    ) -> Result<FlakeClosure, Error> {
        let root = archive(&[("flake.nix", flake), ("flake.lock", lock)]);
        let root = LargeSource::verify(&root.nar, &root.hash).unwrap();
        let verified: Vec<_> = inputs
            .iter()
            .map(|(label, a)| (*label, LargeSource::verify(&a.nar, &a.hash).unwrap()))
            .collect();
        let inputs = verified.iter().map(|(l, s)| (l.to_string(), s)).collect();
        let unavailable = unavailable
            .iter()
            .map(|label| (label.to_string(), "host is gone".to_string()))
            .collect();
        let options = SourceOptions {
            unavailable: Some(&unavailable),
            ..Default::default()
        };
        let package = Installable::Package("default");
        resolve_installable_at_with_sources(lock, &root, "", &inputs, SYSTEM, package, options)
            .map(|found| found.closure)
    }
}

fn root(extra: &str, name: &str) -> String {
    format!(
        r#"{{
      inputs.lib.url = "github:example/lib";
      inputs.parent.url = "github:example/parent";
      {extra}
      outputs = inputs: {{
        packages.x86_64-linux.default = derivation {{
          name = {name};
          system = "x86_64-linux";
          builder = "/never";
        }};
      }};
    }}"#
    )
}

fn unavailable(err: Error, expected: &str) -> String {
    match err.root() {
        Error::UnavailableInput { input, reason } => {
            assert_eq!(input, expected);
            reason.clone()
        }
        other => panic!("{other}"),
    }
}

#[test]
fn an_input_that_evaluation_never_reads_can_be_missing() {
    let data = Fixture::new();
    let lock = data.lock(json!({ "lib": "lib", "parent": "parent" }));
    let flake = root(
        "",
        r#"inputs.lib.name + builtins.concatStringsSep "-" (builtins.attrNames inputs)"#,
    );
    let all = [
        ("lib", &data.lib),
        ("parent", &data.parent),
        ("child", &data.child),
    ];
    let complete = data.run(&flake, &lock, &all, &[]).unwrap();
    let without = data
        .run(&flake, &lock, &[all[0], all[2]], &["parent"])
        .unwrap();
    let alone = data
        .run(&flake, &lock, &all[..1], &["parent", "child"])
        .unwrap();
    assert_eq!(complete.drv_path, without.drv_path);
    assert_eq!(complete.drv_path, alone.drv_path);
}

#[test]
fn a_demanded_missing_input_fails_with_its_reason_even_in_try_eval() {
    let data = Fixture::new();
    let lock = data.lock(json!({ "lib": "lib", "parent": "parent" }));
    for name in [
        "inputs.parent.name",
        "(builtins.tryEval inputs.parent.name).value",
        r#"if (builtins.tryEval inputs.parent.name).success then "a" else "b""#,
        r#"if inputs.parent ? name then "a" else "b""#,
        r#""${inputs.parent}""#,
    ] {
        let flake = root("", name);
        let inputs = [("lib", &data.lib), ("child", &data.child)];
        let err = data.run(&flake, &lock, &inputs, &["parent"]).unwrap_err();
        assert_eq!(unavailable(err, "parent"), "host is gone", "{name}");
    }
    // Present, but it needs a missing child.
    let flake = root("", "inputs.parent.name");
    let inputs = [("lib", &data.lib), ("parent", &data.parent)];
    let err = data.run(&flake, &lock, &inputs, &["child"]).unwrap_err();
    assert_eq!(unavailable(err, "child"), "host is gone");
}

#[test]
fn an_input_below_a_missing_flake_is_not_used_unchecked() {
    let data = Fixture::new();
    let lock = data.lock(json!({
        "lib": "lib", "parent": "parent", "short": ["parent", "child"]
    }));
    let flake = root(
        r#"inputs.short.follows = "parent/child";"#,
        "inputs.short.name",
    );
    let all = [
        ("lib", &data.lib),
        ("child", &data.child),
        ("parent", &data.parent),
    ];
    let complete = data.run(&flake, &lock, &all, &[]).unwrap();
    assert_eq!(names(&complete), ["child"]);
    // The archive is here and verified, but only the missing flake could say
    // whether the lock still pins what it declares.
    let err = data.run(&flake, &lock, &all[..2], &["parent"]).unwrap_err();
    let reason = unavailable(err, "child");
    assert!(reason.contains("locked below \"parent\""), "{reason}");
    assert!(reason.contains("host is gone"), "{reason}");
}

#[test]
fn an_input_below_a_missing_flake_has_no_store_path_either() {
    let data = Fixture::new();
    let lock = data.lock(json!({ "lib": "lib", "parent": "parent" }));
    let child = LargeSource::verify(&data.child.nar, &data.child.hash).unwrap();
    let path = child.source_path().unwrap();
    let with_src = |src: &str| {
        let src = format!("src = {src};\n          builder =");
        root("", r#""uses-path""#).replace("builder =", &src)
    };
    let file = format!(r#"builtins.path {{ path = "{path}/flake.nix"; name = "x"; }}"#);
    let all = [
        ("lib", &data.lib),
        ("child", &data.child),
        ("parent", &data.parent),
    ];
    for src in [
        file.clone(),
        format!(r#"builtins.appendContext "{path}" {{ "{path}" = {{ path = true; }}; }}"#),
        format!(r#"builtins.readFile "{path}/flake.nix""#),
    ] {
        let flake = with_src(&src);
        // Reading a file of a plain string is refused either way.
        let complete = data.run(&flake, &lock, &all, &[]);
        assert_eq!(complete.is_ok(), !src.contains("readFile"), "{src}");
        let without = data
            .run(&flake, &lock, &all[..2], &["parent"])
            .err()
            .unwrap_or_else(|| panic!("{src}"));
        // Supplying the archive makes no difference to evaluation.
        let alone = data
            .run(&flake, &lock, &all[..1], &["parent"])
            .err()
            .unwrap_or_else(|| panic!("{src}"));
        assert_eq!(without.to_string(), alone.to_string(), "{src}");
    }
    // The same tree stays readable through a label that was checked.
    let mut parent = github("parent", &data.parent.hash);
    parent["inputs"] = json!({ "child": "child" });
    let nodes = json!({
        "lib": github("lib", &data.child.hash),
        "parent": parent,
        "child": github("child", &data.child.hash),
    });
    let lock = super::lock(nodes, json!({ "lib": "lib", "parent": "parent" }));
    let inputs = [("lib", &data.child), ("child", &data.child)];
    data.run(&with_src(&file), &lock, &inputs, &["parent"])
        .unwrap();
}

#[test]
fn an_archive_below_a_missing_flake_is_optional_but_still_checked() {
    let data = Fixture::new();
    let lock = data.lock(json!({ "lib": "lib", "parent": "parent" }));
    let flake = root("", "inputs.lib.name");
    let given = [("lib", &data.lib), ("child", &data.child)];
    let with = data.run(&flake, &lock, &given, &["parent"]).unwrap();
    let without = data.run(&flake, &lock, &given[..1], &["parent"]).unwrap();
    assert_eq!(with.drv_path, without.drv_path);
    for given in [
        // Not the locked bytes.
        &[("lib", &data.lib), ("child", &data.parent)][..],
        // The checked input is still required.
        &given[1..],
    ] {
        let err = data.run(&flake, &lock, given, &["parent"]).unwrap_err();
        assert!(matches!(err.root(), Error::Inputs(_)), "{err}");
    }
}

#[test]
fn a_missing_input_leaves_every_other_declaration_checked() {
    let mut data = Fixture::new();
    let inputs = json!({ "lib": "lib", "parent": "parent" });
    let stale = |data: &Fixture, flake: &str, missing: &str| {
        let lock = data.lock(inputs.clone());
        let given: Vec<_> = [
            ("lib", &data.lib),
            ("parent", &data.parent),
            ("child", &data.child),
        ]
        .into_iter()
        .filter(|(label, _)| *label != missing)
        .collect();
        let err = data.run(flake, &lock, &given, &[missing]).unwrap_err();
        assert!(matches!(err.root(), Error::Inputs(_)), "{err}");
    };
    let used = r#"inputs.lib.name"#;
    // The root's declaration of the missing input itself is still compared.
    let other = root("", used).replace("example/parent", "example/other");
    stale(&data, &other, "parent");
    let source = other.replace(
        "inputs.parent.url",
        "inputs.parent.flake = false; inputs.parent.url",
    );
    stale(&data, &source, "parent");
    let undeclared = root("", used).replace("inputs.parent.url", "inputs.renamed.url");
    stale(&data, &undeclared, "parent");
    // So are those of an available flake, whether or not anything reads it.
    let child = PARENT.replace("example/child", "example/other");
    data.parent = archive(&[("flake.nix", &child)]);
    stale(&data, &root("", used), "lib");
    stale(&data, &root("", r#""unused""#), "child");
}

// The lock's own `flake` flag decides, whether or not the input is there.
#[test]
fn a_missing_input_keeps_its_locked_flake_flag() {
    let data = Fixture::new();
    let lock = data.lock(json!({ "lib": "lib", "parent": "parent" }));
    let given = [("lib", &data.lib), ("child", &data.child)];
    let run = |flake: &str| data.run(flake, &lock, &given, &["parent"]);
    let flag = "inputs.parent.flake = false;";
    let unused = "inputs.lib.name";
    let plain = run(&root("", unused)).unwrap();
    assert_eq!(run(&root(flag, unused)).unwrap().drv_path, plain.drv_path);
    for used in ["inputs.parent.name", "toString inputs.parent"] {
        let err = run(&root(flag, used)).unwrap_err().to_string();
        let needed = r#"flake input "parent" is needed but unavailable: host is gone"#;
        assert!(err.starts_with(needed), "{err}");
    }
}

// The same holds for a kind of source this crate does not read, which has no
// pin to compare the declaration with.
#[test]
fn an_unsupported_missing_input_keeps_its_locked_flake_flag() {
    let data = Fixture::new();
    let run = |locked_flake: bool, original: Value, declared: &str, name: &str| {
        let mut locked = original.clone();
        locked["rev"] = json!(REV);
        locked["narHash"] = json!(data.parent.hash);
        let mut parent = json!({ "locked": locked, "original": original });
        if !locked_flake {
            parent["flake"] = json!(false);
        }
        let nodes = json!({ "lib": github("lib", &data.lib.hash), "parent": parent });
        let lock = lock(nodes, json!({ "lib": "lib", "parent": "parent" }));
        let flake =
            root("", name).replace(r#"inputs.parent.url = "github:example/parent";"#, declared);
        data.run(&flake, &lock, &[("lib", &data.lib)], &["parent"])
    };
    let hg = json!({ "type": "hg", "url": "https://example.com/repo" });
    for locked in [true, false] {
        for reference in [
            r#"url = "hg+https://example.com/repo";"#,
            r#"type = "hg"; url = "https://example.com/repo";"#,
        ] {
            for flag in ["", "flake = true;", "flake = false;"] {
                let declared = format!("inputs.parent = {{ {reference} {flag} }};");
                let found = run(locked, hg.clone(), &declared, "inputs.lib.name").unwrap();
                assert_eq!(names(&found), ["lib"], "{locked}: {declared}");
                let err = run(locked, hg.clone(), &declared, "toString inputs.parent");
                assert_eq!(unavailable(err.unwrap_err(), "parent"), "host is gone");
            }
            for flag in ["0", r#""false""#, "null", "(1 == 1)", "[ ]"] {
                let declared = format!("inputs.parent = {{ {reference} flake = {flag}; }};");
                let err = run(locked, hg.clone(), &declared, "inputs.lib.name").unwrap_err();
                assert!(matches!(err.root(), Error::Inputs(_)), "{declared}: {err}");
            }
        }
    }
}

// An input's overrides of a missing input's own inputs follow the same rule.
#[test]
fn an_override_below_a_missing_input_keeps_the_locked_flake_flag() {
    let data = Fixture::new();
    let hg = |url: &str| json!({ "type": "hg", "url": url });
    let node = |url: &str| {
        let mut locked = hg(url);
        locked["rev"] = json!(REV);
        locked["narHash"] = json!(data.parent.hash);
        json!({ "locked": locked, "original": hg(url) })
    };
    let run = |locked_flake: bool, flag: &str| {
        let mut parent = node("https://example.com/parent");
        parent["inputs"] = json!({ "child": "child" });
        let mut child = node("https://example.com/child");
        if !locked_flake {
            child["flake"] = json!(false);
        }
        let nodes = json!({
            "lib": github("lib", &data.lib.hash),
            "parent": parent,
            "child": child,
        });
        let lock = lock(nodes, json!({ "lib": "lib", "parent": "parent" }));
        let declared = format!(
            r#"inputs.parent = {{
              url = "hg+https://example.com/parent";
              inputs.child = {{ url = "hg+https://example.com/child"; {flag} }};
            }};"#
        );
        let flake = root("", "inputs.lib.name")
            .replace(r#"inputs.parent.url = "github:example/parent";"#, &declared);
        let missing = ["parent", "child"];
        data.run(&flake, &lock, &[("lib", &data.lib)], &missing)
    };
    for locked in [true, false] {
        for flag in ["", "flake = true;", "flake = false;"] {
            assert_eq!(names(&run(locked, flag).unwrap()), ["lib"], "{flag}");
        }
        let err = run(locked, "flake = 1;").unwrap_err();
        assert!(matches!(err.root(), Error::Inputs(_)), "{err}");
    }
}

// A plain URL that names no archive is a tarball for a flake and a file
// otherwise, so there the declared flag is part of the reference.
#[test]
fn a_missing_plain_url_keeps_the_kind_its_flag_selects() {
    let data = Fixture::new();
    let run = |kind: &str, url: &str, flag: &str| {
        let original = json!({ "type": kind, "url": url });
        let mut locked = original.clone();
        locked["narHash"] = json!(data.parent.hash);
        let nodes = json!({
            "lib": github("lib", &data.lib.hash),
            "parent": { "locked": locked, "original": original, "flake": false },
        });
        let lock = lock(nodes, json!({ "lib": "lib", "parent": "parent" }));
        let flake = root(flag, "inputs.lib.name").replace("github:example/parent", url);
        data.run(&flake, &lock, &[("lib", &data.lib)], &["parent"])
    };
    let source = "inputs.parent.flake = false;";
    let (plain, named) = (
        "https://example.com/data",
        "https://example.com/data.tar.gz",
    );
    for (kind, url, flag) in [
        ("file", plain, source),
        ("tarball", plain, ""),
        ("tarball", named, ""),
        ("tarball", named, source),
        // Only the path can name an archive, not the host.
        ("file", "https://example.zip", source),
        ("file", "http://example.zip", source),
        ("file", "https://example.zip/x", source),
        ("tarball", "http://example.zip", ""),
    ] {
        let found = run(kind, url, flag).unwrap();
        assert_eq!(names(&found), ["lib"], "{kind} {url} {flag}");
    }
    for (kind, url, flag) in [
        ("file", plain, ""),
        ("tarball", plain, source),
        ("tarball", "https://example.zip", source),
        ("tarball", "http://example.zip", source),
    ] {
        let err = run(kind, url, flag).unwrap_err();
        assert!(
            matches!(err.root(), Error::Inputs(_)),
            "{kind} {flag}: {err}"
        );
    }
}

#[test]
fn missing_labels_must_be_lock_nodes_without_an_archive() {
    let data = Fixture::new();
    let lock = data.lock(json!({ "lib": "lib", "parent": "parent" }));
    let flake = root("", "inputs.lib.name");
    let all = [
        ("lib", &data.lib),
        ("parent", &data.parent),
        ("child", &data.child),
    ];
    for (given, missing) in [
        (&all[..], "parent"),
        (&all[..], "unknown"),
        (&all[..2], "unknown"),
        (&all[..], "root"),
        (&all[1..], "child"),
        (&all[2..], "parent"),
    ] {
        let err = data.run(&flake, &lock, given, &[missing]).unwrap_err();
        assert!(matches!(err.root(), Error::Inputs(_)), "{missing}: {err}");
    }
}

#[test]
fn an_input_of_an_unsupported_kind_can_be_missing() {
    let data = Fixture::new();
    let flake = |url: &str, name: &str| root("", name).replace("github:example/parent", url);
    for (url, locked) in [
        (
            "hg+https://example.com/repo",
            json!({ "type": "hg", "url": "https://example.com/repo", "rev": REV }),
        ),
        (
            "git+ssh://git@example.com/repo",
            json!({ "type": "git", "url": "ssh://git@example.com/repo", "rev": REV }),
        ),
    ] {
        let mut original = locked.clone();
        original.as_object_mut().unwrap().remove("rev");
        let mut locked = locked;
        locked["narHash"] = json!(data.parent.hash);
        let nodes = json!({
            "lib": github("lib", &data.lib.hash),
            "parent": { "locked": locked, "original": original },
        });
        let lock = lock(nodes, json!({ "lib": "lib", "parent": "parent" }));
        let found = jdix_nix_eval::locked_inputs::fetch_available_pins(&lock).unwrap();
        assert_eq!(found.pins.keys().collect::<Vec<_>>(), ["lib"]);
        assert_eq!(found.unavailable.keys().collect::<Vec<_>>(), ["parent"]);
        assert!(jdix_nix_eval::locked_inputs::fetch_pins(&lock).is_err());

        let inputs = [("lib", &data.lib)];
        let run = |name| data.run(&flake(url, name), &lock, &inputs, &["parent"]);
        assert_eq!(names(&run("inputs.lib.name").unwrap()), ["lib"]);
        unavailable(run("inputs.parent.name").unwrap_err(), "parent");
    }
}

#[test]
fn a_missing_input_is_declared_with_a_literal_reference() {
    let data = Fixture::new();
    let url = "https://example.com/repo";
    let nodes = json!({
        "lib": github("lib", &data.lib.hash),
        "parent": {
            "locked": { "type": "hg", "url": url, "rev": REV, "narHash": data.parent.hash },
            "original": { "type": "hg", "url": url },
        },
    });
    let lock = lock(nodes, json!({ "lib": "lib", "parent": "parent" }));
    let run = |declared: &str| {
        let flake = root("", "inputs.lib.name")
            .replace(r#"inputs.parent.url = "github:example/parent";"#, declared);
        data.run(&flake, &lock, &[("lib", &data.lib)], &["parent"])
    };
    for declared in [
        r#"inputs.parent.url = "hg+https://example.com/repo";"#,
        r#"inputs.parent = { type = "hg"; url = "https://example.com/repo"; };"#,
        r#"inputs.parent = { type = "hg"; url = "https://example.com/repo"; revCount = 1; };"#,
    ] {
        assert_eq!(names(&run(declared).unwrap()), ["lib"], "{declared}");
    }
    for declared in [
        "inputs.parent.url = 1;",
        "inputs.parent.url = true;",
        "inputs.parent.type = 1;",
        r#"inputs.parent = { type = true; url = "https://example.com/repo"; };"#,
        r#"inputs.parent = { type = "hg"; url = 1; };"#,
    ] {
        let err = run(declared).unwrap_err();
        assert!(matches!(err.root(), Error::Inputs(_)), "{declared}: {err}");
    }
}

#[test]
fn a_node_without_a_hash_is_never_a_source() {
    use jdix_nix_eval::locked_inputs::fetch_available_pins;
    let data = Fixture::new();
    let without = |key: &str| {
        let mut parent = github("parent", &data.parent.hash);
        parent["locked"].as_object_mut().unwrap().remove(key);
        let nodes = json!({ "lib": github("lib", &data.lib.hash), "parent": parent });
        lock(nodes, json!({ "lib": "lib", "parent": "parent" }))
    };
    let lock = without("narHash");
    let found = fetch_available_pins(&lock).unwrap();
    assert_eq!(found.pins.keys().collect::<Vec<_>>(), ["lib"]);
    let reason = found.unavailable["parent"].to_string();
    assert!(
        reason.contains("narHash") && reason.contains("\"parent\""),
        "{reason}"
    );
    // A node without a revision pins nothing at all, which Nix refuses too.
    assert!(fetch_available_pins(&without("rev")).is_err());

    let inputs = [("lib", &data.lib)];
    let run = |flake: &str| data.run(flake, &lock, &inputs, &["parent"]);
    assert_eq!(names(&run(&root("", "inputs.lib.name")).unwrap()), ["lib"]);
    unavailable(run(&root("", "inputs.parent.name")).unwrap_err(), "parent");
    // The declaration is still compared with the lock.
    let stale = root("", "inputs.lib.name").replace("example/parent", "example/other");
    let err = run(&stale).unwrap_err();
    assert!(matches!(err.root(), Error::Inputs(_)), "{err}");
    // Supplying the bytes does not help, as nothing can verify them.
    let given = [("lib", &data.lib), ("parent", &data.parent)];
    let flake = root("", "inputs.parent.name");
    for missing in [&[][..], &["parent"]] {
        let err = data.run(&flake, &lock, &given, missing).unwrap_err();
        assert!(matches!(err.root(), Error::Inputs(_)), "{err}");
    }
}

/// A `parent` flake with a relative input `sub`, which has its own `inner`.
struct Nested {
    parent: Archive,
    nodes: Value,
}

impl Nested {
    fn new(data: &Fixture) -> Self {
        let parent = archive(&[
            (
                "flake.nix",
                r#"{
  inputs.sub.url = "path:./sub";
  outputs = { self, sub }: { name = "parent-" + sub.name; };
}"#,
            ),
            (
                "sub/flake.nix",
                r#"{
  inputs.inner.url = "path:./inner";
  outputs = { self, inner }: { name = "sub-" + inner.name; };
}"#,
            ),
            (
                "sub/inner/flake.nix",
                r#"{ outputs = { self }: { name = "inner"; }; }"#,
            ),
        ]);
        let mut top = github("parent", &parent.hash);
        top["inputs"] = json!({ "sub": "sub" });
        let mut sub = relative::node("./sub", json!(["parent"]));
        sub["inputs"] = json!({ "inner": "inner" });
        let nodes = json!({
            "lib": github("lib", &data.lib.hash),
            "parent": top,
            "sub": sub,
            "inner": relative::node("./inner", json!(["parent", "sub"])),
        });
        Self { parent, nodes }
    }
}

#[test]
fn a_relative_input_inside_a_missing_flake_is_missing_too() {
    let data = Fixture::new();
    let nested = Nested::new(&data);
    let lock = lock(
        nested.nodes.clone(),
        json!({
            "lib": "lib",
            "parent": "parent",
            "one": ["parent", "sub"],
            "two": ["parent", "sub", "inner"],
        }),
    );
    let follows = r#"inputs.one.follows = "parent/sub"; inputs.two.follows = "parent/sub/inner";"#;
    let all = [("lib", &data.lib), ("parent", &nested.parent)];
    for (used, expected, name) in [
        ("inputs.lib.name", None, "lib"),
        (
            r#"inputs.lib.name + (if inputs ? two then "" else "x")"#,
            None,
            "lib",
        ),
        ("inputs.parent.name", Some("parent"), "parent-sub-inner"),
        ("inputs.one.name", Some("sub"), "sub-inner"),
        ("inputs.two.name", Some("inner"), "inner"),
        (
            r#"if (builtins.tryEval inputs.two.name).success then "inner" else "b""#,
            Some("inner"),
            "inner",
        ),
    ] {
        let flake = root(follows, used);
        let complete = data.run(&flake, &lock, &all, &[]).unwrap();
        assert_eq!(names(&complete), [name], "{used}");
        let without = data.run(&flake, &lock, &all[..1], &["parent"]);
        match expected {
            None => assert_eq!(without.unwrap().drv_path, complete.drv_path),
            Some(input) => {
                let reason = unavailable(without.unwrap_err(), input);
                assert!(reason.ends_with("host is gone"), "{reason}");
                assert_eq!(reason.contains("part of \"parent\""), input != "parent");
            }
        }
    }
}

#[test]
fn a_lock_cannot_place_a_relative_input_in_a_missing_flake() {
    let data = Fixture::new();
    let nested = Nested::new(&data);
    // `lib` declares no input, and the root does not declare "sub" either.
    for owner in ["lib", "root"] {
        let mut nodes = nested.nodes.clone();
        nodes["parent"].as_object_mut().unwrap().remove("inputs");
        let mut inputs = json!({ "lib": "lib", "parent": "parent" });
        let edges = json!({ "sub": "sub" });
        if owner == "lib" {
            nodes["lib"]["inputs"] = edges;
        } else {
            inputs["sub"] = json!("sub");
        }
        let lock = lock(nodes, inputs);
        for name in ["inputs.lib.name", "inputs.parent.name"] {
            let err = data
                .run(&root("", name), &lock, &[("lib", &data.lib)], &["parent"])
                .unwrap_err();
            assert!(matches!(err.root(), Error::Inputs(_)), "{owner}: {err}");
        }
    }
}
