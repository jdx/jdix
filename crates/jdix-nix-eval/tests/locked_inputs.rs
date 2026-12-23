use jdix_nix_eval::locked_inputs::{Error, Forge, resolve};
use jdix_nix_eval::{Error as PlanError, plan_locked_package};
use serde_json::{Value, json};

const REV: &str = "0123456789abcdef0123456789abcdef01234567";
const NAR_HASH: &str = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

fn pinned(inputs: Value) -> Value {
    json!({
        "original": {"type": "indirect", "id": "demo"},
        "locked": {
            "type": "github", "owner": "demo", "repo": "project",
            "rev": REV, "narHash": NAR_HASH
        },
        "inputs": inputs,
    })
}

fn lock(root: &str, nodes: Value) -> String {
    json!({"version": 7, "root": root, "nodes": nodes}).to_string()
}

#[test]
fn resolves_shared_nodes_and_follows_from_the_named_root() {
    let mut payload = pinned(json!({}));
    payload["flake"] = json!(false);
    payload["locked"]["type"] = json!("gitlab");
    payload["locked"]["lastModified"] = json!(1_234_567_890);
    let input = lock(
        "entry",
        json!({
            "entry": {"inputs": {
                "anchor": "base", "alias": ["anchor"], "nested": "branch",
                "selected": ["nested", "relay"], "shared": "payload",
            }},
            "base": pinned(json!({"raw": "payload"})),
            "branch": pinned(json!({"relay": ["alias", "raw"]})),
            "payload": payload,
        }),
    );
    let graph = resolve(&input).unwrap();
    assert_eq!(graph.root, "entry");
    assert_eq!(graph.nodes.len(), 4);
    let root = &graph.nodes["entry"];
    assert!(root.source.is_none());
    assert_eq!(root.inputs["alias"], "base");
    assert_eq!(root.inputs["selected"], "payload");
    assert_eq!(root.inputs["shared"], graph.nodes["base"].inputs["raw"]);
    assert_eq!(graph.nodes["branch"].inputs["relay"], "payload");
    let base = &graph.nodes["base"];
    assert!(base.flake);
    assert_eq!(base.source.as_ref().unwrap().forge, Forge::Github);
    let payload = &graph.nodes["payload"];
    assert!(!payload.flake);
    let source = payload.source.as_ref().unwrap();
    assert_eq!(source.forge, Forge::Gitlab);
    assert_eq!(source.owner, "demo");
    assert_eq!(source.repo, "project");
    assert_eq!(source.rev, REV);
    assert_eq!(source.nar_hash, NAR_HASH);
    assert_eq!(source.last_modified, Some(1_234_567_890));
}

#[test]
fn rejects_a_missing_node_or_follows_segment() {
    let missing_node = lock("root", json!({"root": {"inputs": {"dep": "absent"}}}));
    assert!(matches!(resolve(&missing_node), Err(Error::MissingNode(node)) if node == "absent"));

    let missing_input = lock(
        "root",
        json!({
            "root": {"inputs": {"dep": "child", "alias": ["dep", "absent"]}},
            "child": pinned(json!({})),
        }),
    );
    assert!(matches!(
        resolve(&missing_input),
        Err(Error::MissingInput { node, input }) if node == "child" && input == "absent"
    ));
}

#[test]
fn rejects_follows_loops_and_direct_cycles() {
    for (description, nodes) in [
        (
            "follows loop",
            json!({"root": {"inputs": {"left": ["right"], "right": ["left"]}}}),
        ),
        (
            "direct cycle",
            json!({
                "root": {"inputs": {"dep": "child"}},
                "child": pinned(json!({"back": "root"})),
            }),
        ),
        (
            "direct cycle below the root",
            json!({
                "root": {"inputs": {"dep": "first"}},
                "first": pinned(json!({"next": "second"})),
                "second": pinned(json!({"back": "first"})),
            }),
        ),
        (
            "follows through itself",
            json!({
                "root": {"inputs": {"dep": "child"}},
                "child": pinned(json!({"back": ["dep", "back"]})),
            }),
        ),
    ] {
        assert!(
            matches!(resolve(&lock("root", nodes)), Err(Error::Cycle)),
            "{description}"
        );
    }
}

#[test]
fn resolves_empty_follows_and_aliases_through_it_to_the_root() {
    let input = lock(
        "entry",
        json!({
            "entry": { "inputs": { "dep": "child", "alias": ["dep", "back"] } },
            "child": pinned(json!({"back": []})),
        }),
    );
    let graph = resolve(&input).unwrap();
    assert_eq!(graph.nodes["child"].inputs["back"], "entry");
    assert_eq!(graph.nodes["entry"].inputs["alias"], "entry");
}

#[test]
fn keeps_the_self_contained_planner_closed_to_external_inputs() {
    let input = lock(
        "root",
        json!({"root": {"inputs": {"dep": "child"}}, "child": pinned(json!({}))}),
    );
    assert!(resolve(&input).is_ok());
    assert!(matches!(
        plan_locked_package("throw \"never\"", &input, "x86_64-linux", "default"),
        Err(PlanError::InvalidLock)
    ));
}

fn one(child: Value) -> Result<jdix_nix_eval::locked_inputs::Graph, Error> {
    resolve(&lock(
        "top",
        json!({"top":{"inputs":{"dep":"x"}}, "x":child}),
    ))
}

#[test]
fn only_locked_fields_define_the_source() {
    let mut child = pinned(json!({}));
    child["locked"]["dir"] = json!("src/flake");
    child["locked"]["revCount"] = json!(23);
    child["original"] = child["locked"].clone();
    child["original"]["repo"] = json!("unlocked");
    let graph = one(child.clone()).unwrap();
    let source = graph.nodes["x"].source.as_ref().unwrap();
    assert_eq!(source.repo, "project");
    assert_eq!(source.dir.as_deref(), Some("src/flake"));
    assert_eq!(source.rev_count, Some(23));

    for name in ["rev", "narHash"] {
        let mut missing = child.clone();
        missing["locked"].as_object_mut().unwrap().remove(name);
        assert_eq!(one(missing), Err(Error::Unlocked("x".into())));
    }
    child.as_object_mut().unwrap().remove("locked");
    assert_eq!(one(child), Err(Error::Unlocked("x".into())));
}

#[test]
fn only_gitlab_owners_accept_encoded_subgroup_separators() {
    let mut node = pinned(json!({}));
    let owner = "team%2Fsub%2fproject";
    node["locked"]["owner"] = json!(owner);
    assert_eq!(one(node.clone()), Err(Error::InvalidSource("x".into())));
    node["locked"]["type"] = json!("gitlab");
    let graph = one(node.clone()).unwrap();
    assert_eq!(graph.nodes["x"].source.as_ref().unwrap().owner, owner);
    for bad in ["%2Fteam", "team%2F", "a%2F%2Fb", "a%2F..", "a%252Fb", "a/b"] {
        node["locked"]["owner"] = json!(bad);
        assert_eq!(
            one(node.clone()),
            Err(Error::InvalidSource("x".into())),
            "{bad}"
        );
    }
    node["locked"]["owner"] = json!("team");
    node["locked"]["repo"] = json!(owner);
    assert_eq!(one(node), Err(Error::InvalidSource("x".into())));
}

#[test]
fn sourcehut_owners_require_tilde_prefix_and_single_component() {
    let mut node = pinned(json!({}));
    node["locked"]["type"] = json!("sourcehut");
    node["locked"]["owner"] = json!("~alice");
    let graph = one(node.clone()).unwrap();
    let source = graph.nodes["x"].source.as_ref().unwrap();
    assert_eq!(source.forge, Forge::Sourcehut);
    assert_eq!(source.owner, "~alice");
    for bad in ["alice", "~", "~.", "~..", "~a/b", "~a%2Fb", "~~alice"] {
        node["locked"]["owner"] = json!(bad);
        assert_eq!(
            one(node.clone()),
            Err(Error::InvalidSource("x".into())),
            "{bad}"
        );
    }
    node["locked"]["owner"] = json!("~alice");
    node["locked"]["host"] = json!("git.example.org");
    assert_eq!(one(node), Err(Error::UnsupportedSource("x".into())));
}

#[test]
fn rejects_unimplemented_fetchers_options_and_malformed_pins() {
    let relative = json!({
        "parent": [], "locked": {"type":"path","path":"./child","narHash":NAR_HASH},
        "original":{"type":"path","path":"./child"}
    });
    assert_eq!(one(relative), Err(Error::UnsupportedSource("x".into())));
    for (key, value) in [
        ("type", json!("path")),
        ("type", json!("indirect")),
        ("type", json!("git")),
        ("submodules", json!(true)),
        ("host", json!("example.org")),
    ] {
        let mut node = pinned(json!({}));
        node["locked"][key] = value;
        assert_eq!(one(node), Err(Error::UnsupportedSource("x".into())));
    }
    for (key, value) in [
        ("owner", ".."),
        ("repo", "nested/name"),
        ("repo", ""),
        ("rev", "main"),
        ("rev", &"z".repeat(40)),
        ("narHash", "sha256-AAAA"),
        ("narHash", &NAR_HASH.replace("A=", "B=")),
        ("narHash", &NAR_HASH.replace('A', "-")),
        ("dir", ""),
        ("dir", ".."),
        ("dir", "/.."),
        ("dir", "../source"),
        ("dir", "/../source"),
        ("dir", "a/../b"),
        ("dir", "a/.."),
        ("dir", "/a b"),
    ] {
        let mut node = pinned(json!({}));
        node["locked"][key] = json!(value);
        assert_eq!(one(node), Err(Error::InvalidSource("x".into())), "{key}");
    }
}

#[test]
fn rejects_ambiguous_or_invalid_json_and_disconnected_nodes() {
    let root = include_str!("fixtures/locked/flake.lock");
    assert!(resolve(root).is_ok());
    assert_eq!(
        resolve(&root.replace('7', "8")),
        Err(Error::UnsupportedVersion(8))
    );
    for bad in [
        r#"[7,"root",{"root":{}}]"#,
        r#"{"root":"x","version":7,"nodes":{"x":[]}}"#,
        r#"{"root":"x","version":7,"nodes":{"x":{},"\u0078":{}}}"#,
        r#"{"root":"x","version":7,"nodes":{"x":{"inputs":{"a":"x","a":"y"}}}}"#,
        r#"{"root":"x","version":7,"nodes":{"x":{"inputs":null}}}"#,
        r#"{"root":"x","version":7,"nodes":{"x":{"locked":null}}}"#,
        r#"{"root":"x","version":7,"nodes":{"x":{"inputs":{"self":"x"}}}}"#,
        r#"{"root":"x","version":7,"nodes":{"x":{"inputs":{"a/b":"x"}}}}"#,
    ] {
        assert_eq!(resolve(bad), Err(Error::InvalidLock), "{bad}");
    }
    let mut node = pinned(json!({"child":"top"}));
    node["flake"] = json!(false);
    assert_eq!(one(node), Err(Error::InvalidLock));
    let input = lock("top", json!({"top":{},"extra":pinned(json!({}))}));
    assert_eq!(resolve(&input), Err(Error::Unreachable));
    let duplicate = input.replace(r#""rev":"#, r#""rev":"other","rev":"#);
    assert_eq!(resolve(&duplicate), Err(Error::InvalidLock));
}

#[test]
fn bounded_work_on_long_alias_chains_and_large_inputs() {
    let mut inputs = json!({"edge4095":"child"});
    for i in 0..4095 {
        inputs[format!("edge{i}")] = json!([format!("edge{}", i + 1)]);
    }
    let chain = |inputs: &Value| {
        lock(
            "top",
            json!({"top":{"inputs":inputs},"child":pinned(json!({}))}),
        )
    };
    let graph = resolve(&chain(&inputs)).unwrap();
    assert_eq!(graph.nodes["top"].inputs["edge0"], "child");
    inputs["extra"] = json!("child");
    assert_eq!(resolve(&chain(&inputs)), Err(Error::Limit));
    assert_eq!(resolve(&" ".repeat(256 * 1024 + 1)), Err(Error::Limit));
    assert_eq!(
        resolve(&chain(&json!({"name":vec!["step";65]}))),
        Err(Error::Limit)
    );
    assert_eq!(
        resolve(&chain(&json!({"name":"x".repeat(257)}))),
        Err(Error::Limit)
    );
    let mut nodes = json!({"top":{}});
    for i in 0..512 {
        nodes[i.to_string()] = json!({});
    }
    assert_eq!(resolve(&lock("top", nodes)), Err(Error::Limit));
}

#[test]
fn nested_follows_can_reuse_an_enclosing_flake_but_must_resolve() {
    let mut nodes = json!({
        "root":{"inputs":{"devenv":"parent","alias":["devenv","cachix","back"]}},
        "parent":pinned(json!({"cachix":"child","lib":"lib"})),
        "child":pinned(json!({"back":["devenv"],"nested":"nested","lib":["devenv","lib"]})),
        "nested":pinned(json!({"back":["devenv"]})),
        "lib":pinned(json!({})),
    });
    let graph = resolve(&lock("root", nodes.clone())).unwrap();
    assert_eq!(graph.nodes["root"].inputs["alias"], "parent");
    assert_eq!(graph.nodes["child"].inputs["back"], "parent");
    assert_eq!(graph.nodes["nested"].inputs["back"], "parent");
    assert_eq!(graph.nodes["child"].inputs["lib"], "lib");
    // Graph inspection permits distinct input names sharing a label.
    let mut shared = nodes.clone();
    shared["parent"]["inputs"]["also"] = json!("child");
    let graph = resolve(&lock("root", shared)).unwrap();
    assert_eq!(graph.nodes["child"].inputs["back"], "parent");

    let mut shared = nodes.clone();
    shared["root"]["inputs"]["other"] = json!("child");
    let graph = resolve(&lock("root", shared)).unwrap();
    assert_eq!(graph.nodes["child"].inputs["back"], "parent");

    for edge in [json!(["devenv", "cachix", "back"]), json!("parent")] {
        nodes["child"]["inputs"]["back"] = edge;
        assert_eq!(resolve(&lock("root", nodes.clone())), Err(Error::Cycle));
    }
}

/// Flakes that follow each other or themselves, as devenv and cachix do, are
/// lazy values that refer to each other.
#[test]
fn flakes_may_follow_each_other_and_themselves() {
    let nodes = json!({
        "root": {"inputs": {"devenv": "devenv", "cachix": "cachix"}},
        "devenv": pinned(json!({"cachix": ["cachix"], "own": ["devenv"], "nix": "nix"})),
        "cachix": pinned(json!({"devenv": ["devenv"]})),
        "nix": pinned(json!({"unused": ["cachix", "devenv", "own"]})),
    });
    let graph = resolve(&lock("root", nodes.clone())).unwrap();
    assert_eq!(graph.nodes["devenv"].inputs["cachix"], "cachix");
    assert_eq!(graph.nodes["devenv"].inputs["own"], "devenv");
    assert_eq!(graph.nodes["cachix"].inputs["devenv"], "devenv");
    assert_eq!(graph.nodes["nix"].inputs["unused"], "devenv");

    // A node that no chain of direct inputs reaches is still refused.
    let mut lost = nodes;
    lost["lost"] = pinned(json!({"cachix": ["cachix"]}));
    assert_eq!(resolve(&lock("root", lost)), Err(Error::Unreachable));
}
