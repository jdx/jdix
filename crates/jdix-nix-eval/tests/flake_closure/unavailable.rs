//! Locked inputs without a verified archive.
use super::*;
use jdix_nix_eval::locked_inputs::SeparateInputs;
use jdix_nix_eval::verified::{
    AvailableInputs, FetchedArchive, LockedFetch, LockedFetcher, SourceOptions,
    resolve_installable_with_available,
};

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
        let options = SourceOptions::default();
        let inputs = AvailableInputs::new(&inputs, &unavailable);
        let package = Installable::Package("default");
        resolve_installable_with_available(lock, &root, "", inputs, SYSTEM, package, options)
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

/// Answers every request with one tree, as a server with other contents would.
struct Server<'a> {
    tree: &'a Archive,
    calls: std::sync::Mutex<Vec<LockedFetch>>,
}

impl LockedFetcher for Server<'_> {
    fn fetch(&self, request: &LockedFetch) -> Result<FetchedArchive<'_>, String> {
        self.calls.lock().unwrap().push(request.clone());
        Ok(FetchedArchive {
            nar: &self.tree.nar,
            nar_hash: &self.tree.hash,
            last_modified: 1_700_000_000,
        })
    }
}

/// Evaluate `name` with `parent` locked as given and unavailable, and with a
/// fetcher that serves `tree`. Also return the requests it got.
fn request(
    locked: Value,
    tree: &Archive,
    name: &str,
) -> (Result<FlakeClosure, Error>, Vec<LockedFetch>) {
    // An override can lock an input of any kind, whatever flake.nix declares.
    let mut original = locked.clone();
    for key in ["narHash", "rev", "lastModified"] {
        original.as_object_mut().unwrap().remove(key);
    }
    let nodes = json!({ "parent": { "locked": locked, "original": original } });
    let lock = lock(nodes, json!({ "parent": "parent" }));
    let flake = format!(
        r#"{{ inputs.parent.url = "github:example/parent";
        outputs = inputs: {{ packages.x86_64-linux.default = derivation {{
            name = {name}; system = "x86_64-linux"; builder = "/never";
        }}; }}; }}"#
    );
    let root = archive(&[("flake.nix", &flake), ("flake.lock", &lock)]);
    let root = LargeSource::verify(&root.nar, &root.hash).unwrap();
    let server = Server {
        tree,
        calls: Default::default(),
    };
    let missing = [("parent".to_owned(), "host is gone".to_owned())].into();
    let overridden = ["parent".to_owned()];
    let options = SourceOptions {
        fetcher: Some(&server),
        overridden_inputs: &overridden,
        ..Default::default()
    };
    let package = Installable::Package("default");
    let none = BTreeMap::new();
    let inputs = AvailableInputs::new(&none, &missing);
    let found =
        resolve_installable_with_available(&lock, &root, "", inputs, SYSTEM, package, options)
            .map(|found| found.closure);
    (found, server.calls.into_inner().unwrap())
}

#[test]
fn the_hash_of_a_missing_input_binds_every_request_for_its_source() {
    let good = archive(&[("flake.nix", CHILD), ("name", "good")]);
    let evil = archive(&[("flake.nix", CHILD), ("name", "evil")]);
    let hash = good.hash.as_str();
    let github = |owner: &str, hash: &str| {
        format!(
            r#"fetchTree {{ type = "github"; owner = "{owner}"; repo = "parent"; rev = "{REV}"; {hash} }}"#
        )
    };
    let flake = |hash: &str| {
        format!(r#"(builtins.getFlake "github:example/parent/{REV}{hash}").sourceInfo"#)
    };
    let git = |url: &str, hash: &str| {
        format!(
            r#"fetchTree {{ type = "git"; url = "https://{url}"; rev = "{REV}"; ref = "HEAD"; shallow = true; {hash} }}"#
        )
    };
    let fetch_git = |options: &str| {
        format!(
            r#"builtins.fetchGit {{ url = "https://github.com/example/parent"; rev = "{REV}"; {options} }}"#
        )
    };
    let archives = [github("example", ""), github("Example", ""), flake("")];
    let commits = [
        git("github.com/example/parent", ""),
        git("github.com/example/parent.git", ""),
        git("gitlab.com/example/mirror", ""),
        fetch_git(""),
        fetch_git(r#"name = "other";"#),
    ];
    let with_submodules = [fetch_git("submodules = true;")];
    let locked = |fields: Value| {
        let mut locked = json!({ "rev": REV, "narHash": hash });
        let fields = fields.as_object().unwrap().clone();
        locked.as_object_mut().unwrap().extend(fields);
        locked
    };
    let hub = |fields: Value| {
        let mut locked = locked(json!({ "type": "github", "owner": "example", "repo": "parent" }));
        let fields = fields.as_object().unwrap().clone();
        locked.as_object_mut().unwrap().extend(fields);
        locked
    };
    let repository = "https://github.com/example/parent";
    let tarball = format!("{repository}/archive/{REV}.tar.gz");
    for (locked, requests) in [
        (hub(json!({ "lastModified": 1 })), &archives[..]),
        // These nodes are not supported, but they name the same archive.
        (hub(json!({ "host": "github.com" })), &archives),
        (hub(json!({ "treeHash": "x" })), &archives),
        (
            json!({ "type": "tarball", "url": tarball, "narHash": hash }),
            &archives,
        ),
        (
            locked(json!({ "type": "git", "url": repository })),
            &commits,
        ),
        (
            locked(json!({ "type": "git", "url": "ssh://git@github.com/example/parent" })),
            &commits,
        ),
        (
            locked(json!({ "type": "git", "url": repository, "submodules": true })),
            &with_submodules,
        ),
    ] {
        for source in requests {
            let name = format!(r#"builtins.readFile "${{{source}}}/name""#);
            let (found, calls) = request(locked.clone(), &evil, &name);
            let err = found.unwrap_err().to_string();
            assert!(
                err.contains("NAR hash mismatch"),
                "{locked} {source}: {err}"
            );
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].nar_hash(), Some(hash), "{locked} {source}");
            // The locked contents are still accepted.
            let (found, _) = request(locked.clone(), &good, &name);
            assert_eq!(names(&found.unwrap()), ["good"], "{locked} {source}");
        }
    }

    // A request with another hash is refused before it is sent.
    let other = format!(r#"narHash = "{}";"#, evil.hash);
    let query = format!("?narHash={}", evil.hash.replace('+', "%2B"));
    for (kind, source) in [
        ("github", github("example", &other)),
        ("github", flake(&query)),
        ("git", git("github.com/example/parent", &other)),
        ("git", fetch_git(&other)),
    ] {
        let locked = match kind {
            "git" => locked(json!({ "type": "git", "url": repository })),
            _ => hub(json!({})),
        };
        let name = format!(r#"builtins.readFile "${{{source}}}/name""#);
        let (found, calls) = request(locked, &evil, &name);
        let err = found.unwrap_err().to_string();
        assert!(err.contains("narHash mismatch"), "{source}: {err}");
        assert!(calls.is_empty(), "{source}");
    }

    // Another commit, repository or host is another source.
    for (locked, source) in [
        (hub(json!({ "repo": "other" })), &archives[0]),
        (hub(json!({ "rev": "1".repeat(40) })), &archives[0]),
        (hub(json!({ "host": "github.example.com" })), &archives[0]),
        (hub(json!({})), &commits[0]),
        (
            locked(json!({ "type": "git", "url": repository, "rev": "1".repeat(40) })),
            &commits[0],
        ),
        (
            locked(json!({ "type": "git", "url": repository, "submodules": true })),
            &commits[0],
        ),
    ] {
        let name = format!(r#"builtins.readFile "${{{source}}}/name""#);
        let (found, calls) = request(locked.clone(), &evil, &name);
        assert_eq!(names(&found.unwrap()), ["evil"], "{locked} {source}");
        assert_eq!(calls[0].nar_hash(), None, "{locked} {source}");
    }
}

#[test]
fn an_input_below_a_missing_flake_keeps_its_hash_too() {
    let data = Fixture::new();
    let lock = data.lock(json!({ "lib": "lib", "parent": "parent" }));
    let fetch = format!(
        r#"(fetchTree {{ type = "github"; owner = "example"; repo = "child"; rev = "{REV}"; }}).rev"#
    );
    let run = |lock: &str| {
        let inputs = [("lib", &data.lib)];
        data.run(&root("", &fetch), lock, &inputs, &["parent"])
    };
    // Without a fetcher, the refused request is reported.
    let err = run(&lock).unwrap_err();
    assert!(matches!(err.root(), Error::FetchUnavailable(_)), "{err}");

    // A present input cannot serve the source under another hash.
    let mut same: Value = serde_json::from_str(&lock).unwrap();
    same["nodes"]["lib"]["locked"]["repo"] = json!("child");
    same["nodes"]["lib"]["original"]["repo"] = json!("child");
    let flake = root("", &fetch).replace("example/lib", "example/child");
    let run = |lock: &Value| {
        let inputs = [("lib", &data.lib)];
        data.run(&flake, &lock.to_string(), &inputs, &["parent"])
    };
    let err = run(&same).unwrap_err().to_string();
    assert!(err.contains("narHash mismatch"), "{err}");
    same["nodes"]["child"]["locked"]["narHash"] = json!(data.lib.hash);
    assert_eq!(names(&run(&same).unwrap()), [REV]);
}

/// `mid` has the `lib` of `parent` follow its own, but the lock pins one.
#[test]
fn a_separate_pin_needs_the_declaration_of_the_flake_that_has_the_input() {
    let named = |name: &str| {
        archive(&[(
            "flake.nix",
            &*format!("{{ outputs = _: {{ name = \"{name}\"; }}; }}"),
        )])
    };
    let [old, new] = ["old", "new"].map(named);
    let parent = archive(&[(
        "flake.nix",
        r#"{ inputs.lib.url = "github:example/old"; outputs = { self, lib }: { inherit (lib) name; }; }"#,
    )]);
    let mid = archive(&[(
        "flake.nix",
        r#"{
          inputs.lib.url = "github:example/new";
          inputs.parent = { url = "github:example/parent"; inputs.lib.follows = "lib"; };
          outputs = { self, lib, parent }: { inherit lib parent; };
        }"#,
    )]);
    let with = |mut node: Value, inputs: Value| {
        node["inputs"] = inputs;
        node
    };
    let lock = lock(
        json!({
            "old": github("old", &old.hash),
            "new": github("new", &new.hash),
            "parent": with(github("parent", &parent.hash), json!({ "lib": "old" })),
            "mid": with(github("mid", &mid.hash), json!({ "lib": "new", "parent": "parent" })),
        }),
        json!({ "mid": "mid" }),
    );
    let all = [
        ("old", &old),
        ("new", &new),
        ("parent", &parent),
        ("mid", &mid),
    ];
    // What evaluation of `name` returns without one of the inputs, and what it lists.
    let run = |name: &str, missing: &[&str], accept: bool| {
        let flake = format!(
            r#"{{ inputs.mid.url = "github:example/mid"; outputs = {{ self, mid }}: {{
              packages.x86_64-linux.default = derivation {{
                name = {name}; system = "x86_64-linux"; builder = "/never";
              }}; }}; }}"#
        );
        let root = archive(&[("flake.nix", &flake), ("flake.lock", &lock)]);
        let root = LargeSource::verify(&root.nar, &root.hash).unwrap();
        let there = all.iter().filter(|(label, _)| !missing.contains(label));
        let verified: Vec<_> = there
            .map(|(label, a)| (*label, LargeSource::verify(&a.nar, &a.hash).unwrap()))
            .collect();
        let inputs = verified.iter().map(|(l, s)| (l.to_string(), s)).collect();
        let gone = missing.iter();
        let gone = gone.map(|label| (label.to_string(), "host is gone".into()));
        let gone = gone.collect();
        let found = SeparateInputs::default();
        let inputs = AvailableInputs::new(&inputs, &gone).accept_separate(accept.then_some(&found));
        let result = resolve_installable_with_available(
            &lock,
            &root,
            "",
            inputs,
            SYSTEM,
            Installable::Package("default"),
            SourceOptions::default(),
        );
        let result = result.map(|found| found.closure.drv_path);
        let lines: Vec<_> = found.list().iter().map(|input| input.to_string()).collect();
        (result, lines)
    };
    let rev = REV;
    let line = format!(
        "input 'mid/parent/lib' is locked to 'github:example/old/{rev}', but the flake.nix of 'mid' has it follow 'mid/lib'"
    );
    let refused = |result: Result<String, Error>| {
        let text = result.unwrap_err().to_string();
        let says = "the flake.nix of \"mid\" has follows \"mid/lib\", but flake.lock has \"github:example/old\"";
        assert!(text.contains(says), "{text}");
    };

    let (result, lines) = run("mid.parent.name", &[], true);
    assert!(result.unwrap().ends_with("-old.drv"));
    assert_eq!(lines, std::slice::from_ref(&line));
    let (result, lines) = run("mid.parent.name", &[], false);
    refused(result);
    assert!(lines.is_empty());

    // Also if the evaluation fails, or never needs the pin.
    let (result, lines) = run("throw \"x\"", &[], true);
    assert!(result.is_err());
    assert_eq!(lines, std::slice::from_ref(&line));
    let (result, lines) = run("mid.lib.name", &["old"], true);
    assert!(result.unwrap().ends_with("-new.drv"));
    assert_eq!(lines, [line]);

    // Without `parent`, nothing says what it declares.
    for missing in [&["parent"][..], &["parent", "old"]] {
        let (result, lines) = run("mid.lib.name", missing, true);
        refused(result);
        assert!(lines.is_empty());
    }
}
