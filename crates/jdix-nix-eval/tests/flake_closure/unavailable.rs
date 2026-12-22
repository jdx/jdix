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
    let source = root("inputs.parent.flake = false;", used);
    stale(&data, &source, "parent");
    let undeclared = root("", used).replace("inputs.parent.url", "inputs.renamed.url");
    stale(&data, &undeclared, "parent");
    // So are those of an available flake, whether or not anything reads it.
    let child = PARENT.replace("example/child", "example/other");
    data.parent = archive(&[("flake.nix", &child)]);
    stale(&data, &root("", used), "lib");
    stale(&data, &root("", r#""unused""#), "child");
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
        (&all[..1], "parent"),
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
