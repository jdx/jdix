//! Locks whose `original` and `locked` name different sources, as Nix 2.36.1 writes
//! them for `--override-input` and evaluates them later.

use jdix_nix_eval::locked_inputs::{
    Error, FlakeInput, reconcile, reconcile_all, reconcile_all_with, reconcile_all_with_overrides,
    replaced_input_warnings, replaced_inputs, resolve,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;

const A: &str = "a0324d87021b9dc57f400fd569995f67d90212fc";
const B: &str = "b0324d87021b9dc57f400fd569995f67d90212fc";
const HASH: &str = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
const LEAF: &str = "{ outputs = _: { }; }";

fn github(repo: &str, rev: &str) -> Value {
    json!({ "type": "github", "owner": "tools", "repo": repo, "rev": rev, "narHash": HASH })
}

fn git(url: &str, rev: &str) -> Value {
    json!({ "type": "git", "url": url, "rev": rev, "narHash": HASH })
}

fn with(mut attrs: Value, more: Value) -> Value {
    let attrs_map = attrs.as_object_mut().unwrap();
    attrs_map.extend(more.as_object().unwrap().clone());
    attrs
}

fn lock(original: &Value, locked: &Value, flake: bool) -> String {
    json!({ "version": 7, "root": "root", "nodes": {
        "root": { "inputs": { "dep": "dep" } },
        "dep": { "original": original, "locked": locked, "flake": flake },
    }})
    .to_string()
}

fn files(text: &str) -> BTreeMap<String, String> {
    BTreeMap::from([("flake.nix".to_owned(), text.to_owned())])
}

// Check a flake with these inputs against its lock, for a caller that shows them.
fn check(inputs: &str, lock: &str) -> Result<(), Error> {
    let graph = resolve(lock)?;
    let supplied = graph.nodes.iter().filter_map(|(label, node)| {
        let source = node.source.as_ref()?;
        let files = files(LEAF);
        Some((label.clone(), FlakeInput { source, files }))
    });
    let supplied = supplied.collect();
    let root = files(&format!("{{ {inputs} outputs = _: {{ }}; }}"));
    let accepted = reconcile_all_with(&root, lock, &supplied, &[], true).map(drop);
    // Anyone else gets an error that says what is wrong.
    let refused = reconcile_all(&root, lock, &supplied).map(drop);
    let replaced = replaced_inputs(lock)?;
    match refused {
        Err(Error::ReplacedInput(input)) => {
            assert_eq!(replaced.first(), Some(&*input));
            let text = Error::ReplacedInput(input).to_string();
            assert!(text.starts_with(&replaced[0].to_string()), "{text}");
        }
        refused => {
            assert_eq!(refused, accepted);
            assert!(replaced.is_empty() || refused.is_err());
        }
    }
    accepted
}

fn warnings(lock: &str) -> Vec<String> {
    let replaced = replaced_inputs(lock).unwrap();
    let lines = replaced_input_warnings("path:/work", &replaced);
    let of = " of 'path:/work'";
    assert_eq!(
        lines.iter().filter(|line| line.contains(of)).count(),
        lines.len()
    );
    lines.iter().map(|line| line.replace(of, "")).collect()
}

// Each way to declare an input, with its `original` and how a message has it.
fn declarations() -> Vec<(&'static str, Value, String)> {
    let forge = |kind: &str, owner: &str, more: Value| {
        with(
            json!({ "type": kind, "owner": owner, "repo": "helpers" }),
            more,
        )
    };
    let plain = |url: &str| json!({ "type": "tarball", "url": url });
    vec![
        (
            r#"url = "github:tools/helpers";"#,
            forge("github", "tools", json!({})),
            "github:tools/helpers".into(),
        ),
        (
            r#"url = "github:tools/helpers/release/1.0?dir=sub";"#,
            forge(
                "github",
                "tools",
                json!({ "ref": "release/1.0", "dir": "sub" }),
            ),
            "github:tools/helpers/release/1.0?dir=sub".into(),
        ),
        (
            r#"url = "github:tools/helpers/1234567";"#,
            forge("github", "tools", json!({ "ref": "1234567" })),
            "github:tools/helpers/1234567".into(),
        ),
        (
            r#"type = "github"; owner = "tools"; repo = "helpers"; ref = "main";"#,
            forge("github", "tools", json!({ "ref": "main" })),
            "github:tools/helpers/main".into(),
        ),
        (
            r#"url = "github:tools/helpers/a0324d87021b9dc57f400fd569995f67d90212fc";"#,
            forge("github", "tools", json!({ "rev": A })),
            format!("github:tools/helpers/{A}"),
        ),
        (
            r#"url = "gitlab:tools/helpers?host=gitlab.example.org";"#,
            forge("gitlab", "tools", json!({ "host": "gitlab.example.org" })),
            "gitlab:tools/helpers?host=gitlab.example.org".into(),
        ),
        (
            r#"url = "sourcehut:~tools/helpers";"#,
            forge("sourcehut", "~tools", json!({})),
            "sourcehut:~tools/helpers".into(),
        ),
        (
            r#"url = "git+https://example.org/helpers?ref=main&dir=sub";"#,
            json!({ "type": "git", "url": "https://example.org/helpers", "ref": "main", "dir": "sub" }),
            "git+https://example.org/helpers?ref=main&dir=sub".into(),
        ),
        (
            r#"url = "nixpkgs/nixos-unstable";"#,
            json!({ "type": "indirect", "id": "nixpkgs", "ref": "nixos-unstable" }),
            "flake:nixpkgs/nixos-unstable".into(),
        ),
        (
            r#"url = "some-name";"#,
            json!({ "type": "indirect", "id": "some-name" }),
            "flake:some-name".into(),
        ),
        (
            r#"flake = true;"#,
            json!({ "type": "indirect", "id": "dep" }),
            "flake:dep".into(),
        ),
        (
            r#"url = "path:/work/helpers";"#,
            json!({ "type": "path", "path": "/work/helpers" }),
            "path:/work/helpers".into(),
        ),
        (
            r#"url = "https://channels.nixos.org/nixos-unstable/nixexprs.tar.xz";"#,
            plain("https://channels.nixos.org/nixos-unstable/nixexprs.tar.xz"),
            "https://channels.nixos.org/nixos-unstable/nixexprs.tar.xz".into(),
        ),
        (
            r#"url = "https://flakehub.com/f/tools/helpers/0.1";"#,
            plain("https://flakehub.com/f/tools/helpers/0.1"),
            "https://flakehub.com/f/tools/helpers/0.1".into(),
        ),
    ]
}

#[test]
fn a_replaced_source_is_accepted_and_named() {
    for (declaration, original, declared) in declarations() {
        for (locked, url) in [
            (github("other", B), format!("github:tools/other/{B}")),
            (
                with(github("other", B), json!({ "dir": "flakes" })),
                format!("github:tools/other/{B}?dir=flakes"),
            ),
            (
                git("https://example.org/other", B),
                format!("git+https://example.org/other?rev={B}"),
            ),
        ] {
            let lock = lock(&original, &locked, true);
            let inputs = format!("inputs.dep = {{ {declaration} }};");
            check(&inputs, &lock).unwrap_or_else(|err| panic!("{declaration}: {err}"));
            assert_eq!(
                warnings(&lock),
                [format!(
                    "input 'dep' is locked to '{url}', but declared as '{declared}'"
                )]
            );
            // The flake still has to declare what the lock says.
            let other = r#"inputs.dep.url = "github:tools/unrelated";"#;
            assert!(
                matches!(check(other, &lock), Err(Error::AtNode { .. })),
                "{declaration}"
            );
            let alone = reconcile(&format!("{{ {inputs} outputs = _: {{ }}; }}"), &lock);
            assert!(matches!(alone, Err(Error::ReplacedInput(_))));
        }
    }
}

#[test]
fn another_part_of_one_repository_is_another_source() {
    let declared = json!({ "type": "github", "owner": "tools", "repo": "helpers" });
    let original = |more: Value| with(declared.clone(), more);
    let locked = |more: Value| with(github("helpers", B), more);
    // The entry says nothing about these.
    for (original, locked) in [
        (original(json!({})), locked(json!({}))),
        (original(json!({ "ref": "main" })), locked(json!({}))),
        (original(json!({ "rev": B })), locked(json!({}))),
        (original(json!({})), locked(json!({ "owner": "Tools" }))),
        (original(json!({ "ref": &B[..9] })), locked(json!({}))),
    ] {
        assert_eq!(warnings(&lock(&original, &locked, true)), [""; 0]);
    }
    for (original, locked) in [
        (original(json!({ "rev": A })), locked(json!({}))),
        (original(json!({ "ref": &A[..9] })), locked(json!({}))),
        (original(json!({ "dir": "sub" })), locked(json!({}))),
        (original(json!({})), locked(json!({ "dir": "sub" }))),
        (
            original(json!({ "dir": "/sub" })),
            locked(json!({ "dir": "sub" })),
        ),
        // GitLab tells the case of a name apart, and Nix a default host.
        (
            json!({ "type": "gitlab", "owner": "Tools", "repo": "helpers" }),
            locked(json!({ "type": "gitlab" })),
        ),
        (
            json!({ "type": "gitlab", "owner": "tools", "repo": "helpers", "host": "gitlab.com" }),
            locked(json!({ "type": "gitlab" })),
        ),
        // The same commit, with other files.
        (
            json!({ "type": "git", "url": "https://example.org/a", "rev": B, "submodules": true }),
            git("https://example.org/a", B),
        ),
        // One URL, unpacked or not.
        (
            json!({ "type": "file", "url": "https://example.org/a.tar.gz" }),
            json!({ "type": "tarball", "url": "https://example.org/a.tar.gz", "narHash": HASH }),
        ),
    ] {
        let replaced = replaced_inputs(&lock(&original, &locked, false)).unwrap();
        assert_eq!(replaced.len(), 1, "{original} {locked}");
        assert_ne!(replaced[0].declared, replaced[0].locked);
    }
}

// What an entry needs to be used, it needs whatever its `original` is.
#[test]
fn only_a_complete_pin_replaces_a_source() {
    let mut locked = Vec::new();
    for part in ["rev", "narHash", "owner"] {
        let mut attrs = github("other", B);
        attrs.as_object_mut().unwrap().remove(part);
        locked.push(attrs);
    }
    for more in [
        json!({ "narHash": "sha256-x" }),
        json!({ "narHash": "" }),
        json!({ "rev": "main" }),
        json!({ "rev": &B[..12] }),
        json!({ "rev": "0".repeat(40) }),
        json!({ "ref": "main" }),
        json!({ "host": "example.org" }),
        json!({ "dir": "../x" }),
        json!({ "submodules": true }),
    ] {
        locked.push(with(github("other", B), more));
    }
    locked.extend([
        json!({ "type": "path", "path": "/work/other", "narHash": HASH }),
        json!({ "type": "path", "path": "./other" }),
        json!({ "type": "file", "url": "https://example.org/a", "narHash": HASH }),
        json!({ "type": "file", "url": "file:///dev/null", "narHash": HASH }),
        json!({ "type": "indirect", "id": "nixpkgs" }),
        git("http://example.org/other", B),
        git("https://user@example.org/other", B),
        with(git("https://example.org/other", B), json!({ "lfs": true })),
        with(
            git("https://example.org/other", B),
            json!({ "shallow": false }),
        ),
    ]);
    let original = json!({ "type": "github", "owner": "tools", "repo": "helpers" });
    for locked in locked {
        let lock = lock(&original, &locked, true);
        let err = check(r#"inputs.dep.url = "github:tools/helpers";"#, &lock);
        assert!(err.is_err(), "{locked}");
        assert_eq!(replaced_inputs(&lock).unwrap(), [], "{locked}");
    }
}

#[test]
fn some_declarations_cannot_be_replaced() {
    let other = "sha256-BAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    for original in [
        // A relative path comes back without the override.
        json!({ "type": "path", "path": "./sub" }),
        json!({ "type": "path", "path": "/work/../sub?x" }),
        // The flake accepts only these contents.
        json!({ "type": "tarball", "url": "https://example.org/a.tar.gz", "narHash": other }),
        json!({ "type": "tarball", "url": "http://example.org/a.tar.gz" }),
        json!({ "type": "github", "owner": "tools", "repo": "a", "ref": "x", "rev": A }),
        json!({ "type": "github", "owner": "tools", "repo": "a", "narHash": HASH }),
        json!({ "type": "github", "owner": "tools" }),
        json!({ "type": "indirect", "id": "a.b" }),
        json!({ "type": "indirect" }),
        json!({ "type": "mercurial", "url": "https://example.org/a" }),
    ] {
        let lock = lock(&original, &github("other", B), true);
        assert_eq!(replaced_inputs(&lock).unwrap(), [], "{original}");
        let inputs = r#"inputs.dep.url = "github:tools/helpers";"#;
        assert!(check(inputs, &lock).is_err(), "{original}");
    }
}

#[test]
fn nested_inputs_are_named_by_their_path() {
    let original = json!({ "type": "github", "owner": "tools", "repo": "helpers" });
    let node = |repo: &str, inputs: Value| json!({ "original": original, "locked": github(repo, B), "inputs": inputs });
    let lock = json!({ "version": 7, "root": "root", "nodes": {
        "root": { "inputs": { "dep": "a", "same": ["dep"] } },
        "a": node("helpers", json!({ "x": "b", "y": ["dep"] })),
        "b": node("other", json!({ "z": "c" })),
        "c": node("third", json!({})),
    }})
    .to_string();
    let paths: Vec<_> = replaced_inputs(&lock)
        .unwrap()
        .into_iter()
        .map(|replaced| replaced.input.join("/"))
        .collect();
    assert_eq!(paths, ["dep/x", "dep/x/z"]);
}

// A flake chooses the names, their number and what else its lock has.
#[test]
fn a_lock_cannot_hide_a_replaced_input() {
    let original = json!({ "type": "github", "owner": "tools", "repo": "helpers" });
    let mut nodes = serde_json::Map::new();
    let mut inputs = serde_json::Map::new();
    for n in 0..300 {
        let name = format!("a{n:03}");
        // Entries that evaluation refuses are among them.
        let locked = match n % 3 {
            0 => json!({ "type": "mercurial", "url": "x" }),
            _ => github("other", B),
        };
        nodes.insert(
            name.clone(),
            json!({ "original": original, "locked": locked }),
        );
        inputs.insert(name.clone(), name.into());
    }
    nodes.insert("root".into(), json!({ "inputs": inputs }));
    let text = json!({ "version": 7, "root": "root", "nodes": nodes }).to_string();
    let lines = warnings(&text);
    assert_eq!(replaced_inputs(&text).unwrap().len(), 200);
    assert_eq!(lines.len(), 201);
    for n in (0..300).filter(|n| n % 3 != 0) {
        let start = format!("input 'a{n:03}' is locked to 'github:tools/other/");
        assert_eq!(
            lines.iter().filter(|line| line.starts_with(&start)).count(),
            1
        );
    }
    let total = lines.last().unwrap();
    assert_eq!(
        total,
        "200 inputs are locked to other sources than declared"
    );

    // Text that changes how the line looks, and too much of it. A lock with a control
    // character in a name is invalid.
    let name = "dep\u{202e}'";
    let long = "x".repeat(5000);
    let lock = json!({ "version": 7, "root": "root", "nodes": {
        "root": { "inputs": { name: "dep" } },
        "dep": {
            "original": { "type": "git", "url": format!("https://example.org/{}", &long[..4000]) },
            "locked": { "type": "github", "owner": long, "repo": "end", "rev": B, "narHash": HASH },
        },
    }});
    let lines = warnings(&lock.to_string());
    let [line] = lines.as_slice() else {
        panic!("{lines:?}")
    };
    assert!(
        line.chars().all(|c| c.is_ascii_graphic() || c == ' '),
        "{line}"
    );
    assert!(line.len() < 1000, "{line}");
    for part in [
        "github:xxx",
        &format!("/end/{B}'"),
        "more characters",
        "git+https://example.org/",
    ] {
        assert!(line.contains(part), "{part}: {line}");
    }
}

#[test]
fn no_message_has_a_credential() {
    let original =
        json!({ "type": "tarball", "url": "https://example.org/a.tar.gz?token=hunter2" });
    let lock = lock(&original, &github("other", B), true);
    let replaced = replaced_inputs(&lock).unwrap();
    for text in [format!("{replaced:?}"), warnings(&lock).concat()] {
        assert!(!text.contains("hunter2"), "{text}");
    }
}

// The user has just named that source. Only that input is accepted for it.
#[test]
fn an_override_accepts_its_own_input() {
    let original = json!({ "type": "github", "owner": "tools", "repo": "helpers" });
    let node = json!({ "original": original, "locked": github("other", B) });
    let lock = |inputs: Value| {
        let nodes = json!({ "root": { "inputs": inputs }, "a": node, "b": node });
        json!({ "version": 7, "root": "root", "nodes": nodes }).to_string()
    };
    let lock = lock(json!({ "a": "a", "b": "b" }));
    let graph = resolve(&lock).unwrap();
    let input = |label: &str| FlakeInput {
        source: graph.nodes[label].source.as_ref().unwrap(),
        files: files(LEAF),
    };
    let supplied = ["a", "b"]
        .map(|label| (label.to_owned(), input(label)))
        .into();
    let url = r#".url = "github:tools/helpers";"#;
    let root = files(&format!(
        "{{ inputs.a{url} inputs.b{url} outputs = _: {{ }}; }}"
    ));
    let check = |overridden: &[&str]| {
        let overridden: Vec<_> = overridden.iter().map(ToString::to_string).collect();
        reconcile_all_with_overrides(&root, &lock, &supplied, &overridden).map(drop)
    };
    check(&["a", "b"]).unwrap();
    for (overridden, refused) in [(&["a"], "b"), (&["b"], "a"), (&["a/b"], "a")] {
        match check(overridden) {
            Err(Error::ReplacedInput(input)) => assert_eq!(input.input, [refused]),
            other => panic!("{other:?}"),
        }
    }
}
