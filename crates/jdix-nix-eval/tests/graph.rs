use jdix_nix_eval::locked_inputs::{Error, Graph, reconcile_all, resolve};
use jdix_nix_eval::{Error as EvalError, FlakeInput};
use serde_json::{Value, json};
use std::collections::BTreeMap;

type Files = BTreeMap<String, String>;

fn root(text: &str) -> Files {
    [("flake.nix".into(), text.into())].into()
}

const APP: &str = r#"{
    inputs.helpers.url = "github:sample/helpers";
    inputs.direct.follows = "helpers/copy";
    outputs = inputs: { value = inputs.direct.value; };
}"#;
const HELPERS: &str = r#"{
    inputs.shared.url = "github:sample/library";
    inputs.copy.follows = "shared";
    outputs = { self, shared, copy }: { inherit (copy) value; };
}"#;
const LEAF: &str = r#"{ outputs = { self }: { value = "ok"; }; }"#;

fn node(repo: &str) -> Value {
    json!({
        "original":{"type":"github","owner":"sample","repo":repo},
        "locked":{
            "type":"github","owner":"sample","repo":repo,
            "rev":"aa420a5fffa14ade99c775fcc3df845ecee22afc",
            "narHash":"sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
        }
    })
}

fn lock() -> Value {
    let mut helpers = node("helpers");
    helpers["inputs"] = json!({"shared":"node_2","copy":["helpers","shared"]});
    json!({"version":7,"root":"top","nodes":{
        "top":{"inputs":{"helpers":"node_1","direct":["helpers","copy"]}},
        "node_1":helpers,
        "node_2":node("library")
    }})
}

fn trees(graph: &Graph) -> BTreeMap<String, FlakeInput<'_>> {
    [("node_1", HELPERS), ("node_2", LEAF)]
        .map(|(label, text)| {
            (
                label.into(),
                FlakeInput {
                    source: graph.nodes[label].source.as_ref().unwrap(),
                    files: root(text),
                },
            )
        })
        .into()
}

#[test]
fn child_follows_uses_its_direct_input_path_not_labels_or_resolved_targets() {
    let mut lock = lock();
    let graph = resolve(&lock.to_string()).unwrap();
    let inputs = trees(&graph);
    let check = |lock: &Value| reconcile_all(&root(APP), &lock.to_string(), &inputs);
    assert_eq!(check(&lock).unwrap(), graph);
    // The same selected node through an alternative alias still needs a lock update.
    lock["nodes"]["top"]["inputs"]["direct"] = json!(["helpers", "shared"]);
    assert_eq!(resolve(&lock.to_string()).unwrap(), graph);
    assert!(matches!(check(&lock), Err(Error::AtNode { node, .. }) if node == "top"));
    lock["nodes"]["top"]["inputs"]["direct"] = json!(["helpers", "copy"]);
    lock["nodes"]["top"]["inputs"]["alias"] = json!(["helpers"]);
    lock["nodes"]["node_1"]["inputs"]["copy"] = json!(["alias", "shared"]);
    let app = APP.replace(
        "outputs =",
        r#"inputs.alias.follows = "helpers"; outputs ="#,
    );
    assert!(
        matches!(reconcile_all(&root(&app), &lock.to_string(), &inputs),
        Err(Error::AtNode { node, .. }) if node == "node_1")
    );
}

#[test]
fn validates_unused_children_and_rejects_overrides_before_any_evaluation() {
    let lock = lock().to_string();
    let graph = resolve(&lock).unwrap();
    let app = root(&APP.replace("inputs.direct.value", r#"throw "never""#));
    let mut inputs = trees(&graph);
    assert_eq!(reconcile_all(&app, &lock, &inputs).unwrap(), graph);
    // Nix 2.36.0 ignores a stale override through any input of the same flake,
    // even through one that follows the overridden child.
    let stale = HELPERS.replace(
        "outputs =",
        r#"inputs.shared.inputs.dep.follows = "copy"; outputs ="#,
    );
    inputs.get_mut("node_1").unwrap().files = root(&stale);
    assert_eq!(reconcile_all(&app, &lock, &inputs).unwrap(), graph);
    for wrong in [
        HELPERS.replace("sample/library", "sample/unpinned"),
        HELPERS.replace("shared\";", "missing\";"),
        HELPERS.replace(
            "outputs =",
            r#"inputs.shared.inputs.dep.follows = "absent"; outputs ="#,
        ),
        HELPERS.replace("shared, copy", "shared, copy, implicit"),
    ] {
        inputs.get_mut("node_1").unwrap().files = root(&wrong);
        assert!(
            matches!(reconcile_all(&app, &lock, &inputs),
            Err(Error::AtNode { node, .. }) if node == "node_1"),
            "{wrong}"
        );
    }
    inputs.get_mut("node_1").unwrap().files = root(HELPERS);
    inputs.get_mut("node_2").unwrap().files.clear();
    assert!(matches!(reconcile_all(&app, &lock, &inputs),
        Err(Error::AtNode { node, .. }) if node == "node_2"));
}

#[test]
fn only_a_locked_input_may_have_other_top_level_attributes() {
    let lock = lock().to_string();
    let graph = resolve(&lock).unwrap();
    for extra in [
        "edition = 201909;",
        "epoch = 201909;",
        r#"name = "helpers";"#,
        "description = 1;",
        r#"unused = throw "never";"#,
    ] {
        let with = |text: &str| root(&text.replacen('{', &format!("{{ {extra}"), 1));
        let mut inputs = trees(&graph);
        for (label, text) in [("node_1", HELPERS), ("node_2", LEAF)] {
            inputs.get_mut(label).unwrap().files = with(text);
        }
        assert_eq!(
            reconcile_all(&root(APP), &lock, &inputs).expect(extra),
            graph
        );
        assert!(
            matches!(
                reconcile_all(&with(APP), &lock, &trees(&graph)),
                Err(Error::AtNode { node, .. }) if node == "top"
            ),
            "{extra}"
        );
        // The input's own declarations must still match the lock.
        let wrong = HELPERS.replace("sample/library", "sample/unpinned");
        inputs.get_mut("node_1").unwrap().files = with(&wrong);
        assert!(reconcile_all(&root(APP), &lock, &inputs).is_err());
        let missing = LEAF.replace("outputs", "other");
        inputs.get_mut("node_1").unwrap().files = root(HELPERS);
        inputs.get_mut("node_2").unwrap().files = with(&missing);
        assert!(reconcile_all(&root(APP), &lock, &inputs).is_err());
    }
}

#[test]
fn registry_names_need_a_replacement_or_a_matching_original() {
    let mut lock = lock();
    lock["nodes"]["node_2"]["inputs"]["dep"] = json!("node_3");
    lock["nodes"]["node_3"] = node("original");
    let check = |lock: &Value, parent: &str, url: &str| {
        let lock = lock.to_string();
        let graph = resolve(&lock).unwrap();
        let mut inputs = trees(&graph);
        inputs.get_mut("node_1").unwrap().files = root(parent);
        inputs.get_mut("node_2").unwrap().files = root(&format!(
            r#"{{ inputs.dep.url = "{url}"; outputs = {{ self, dep }}: {{ value = "ok"; }}; }}"#
        ));
        if graph.nodes.contains_key("node_3") {
            inputs.insert(
                "node_3".into(),
                FlakeInput {
                    source: graph.nodes["node_3"].source.as_ref().unwrap(),
                    files: root(LEAF),
                },
            );
        }
        reconcile_all(&root(APP), &lock, &inputs)
    };
    let names = ["nixpkgs", "nixpkgs/some-branch", "flake:nixpkgs"];
    assert!(check(&lock, HELPERS, "github:sample/original").is_ok());
    for name in names {
        assert!(
            matches!(check(&lock, HELPERS, name), Err(Error::AtNode { node, .. }) if node == "node_2"),
            "{name}"
        );
    }
    // The same names pass once the parent replaces the input.
    lock["nodes"].as_object_mut().unwrap().remove("node_3");
    lock["nodes"]["node_2"]["inputs"]["dep"] = json!(["helpers"]);
    let parent = HELPERS.replace(
        "outputs =",
        r#"inputs.shared.inputs.dep.follows = ""; outputs ="#,
    );
    for name in names {
        assert!(check(&lock, &parent, name).is_ok(), "{name}");
        assert!(check(&lock, HELPERS, name).is_err(), "{name}");
    }
}

#[test]
fn requires_exact_labels_and_the_full_source_descriptor() {
    let lock = lock().to_string();
    let graph = resolve(&lock).unwrap();
    let mut inputs = trees(&graph);
    let check = |inputs: &_| reconcile_all(&root(APP), &lock, inputs);
    let leaf = inputs.remove("node_2").unwrap();
    assert_eq!(check(&inputs), Err(Error::SourceSet));
    inputs.insert("shared".into(), leaf);
    assert_eq!(check(&inputs), Err(Error::SourceSet));
    let mut leaf = inputs.remove("shared").unwrap();
    let mut other = leaf.source.clone();
    other.nar_hash = "sha256-BAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into();
    leaf.source = &other;
    inputs.insert("node_2".into(), leaf);
    assert_eq!(check(&inputs), Err(Error::InvalidSource("node_2".into())));
}

#[test]
fn checks_the_source_only_flag_and_charges_all_flakes_to_one_parser() {
    let mut lock = lock();
    lock["nodes"]["node_2"]["flake"] = json!(false);
    let graph = resolve(&lock.to_string()).unwrap();
    let mut inputs = trees(&graph);
    // The lock's flag wins over the child's declaration, so this tree is
    // data and its flake.nix is never parsed.
    inputs.get_mut("node_2").unwrap().files = root("not a flake {");
    let checked = reconcile_all(&root(APP), &lock.to_string(), &inputs).unwrap();
    assert!(!checked.nodes["node_2"].flake);
    inputs.get_mut("node_2").unwrap().files = root(LEAF);
    lock["nodes"]["node_2"]
        .as_object_mut()
        .unwrap()
        .remove("flake");
    let list = format!("[{}]", "1 ".repeat(66_000));
    let app = root(&APP.replace("inputs.direct.value", &list));
    assert!(reconcile_all(&app, &lock.to_string(), &inputs).is_ok());
    inputs.get_mut("node_2").unwrap().files = root(&LEAF.replace(r#""ok""#, &list));
    assert!(matches!(reconcile_all(&app, &lock.to_string(), &inputs),
        Err(Error::AtNode { node, error }) if node == "node_2" && *error == Error::Flake(EvalError::Limit)));
}

#[test]
fn each_label_needs_its_own_checked_tree_even_for_equal_pins() {
    let mut lock = lock();
    lock["nodes"]["top"]["inputs"]["other"] = json!("node_3");
    lock["nodes"]["node_3"] = node("library");
    let lock = lock.to_string();
    let graph = resolve(&lock).unwrap();
    let mut inputs = trees(&graph);
    let app = root(&APP.replace(
        "outputs =",
        r#"inputs.other.url = "github:sample/library"; outputs ="#,
    ));
    assert_eq!(reconcile_all(&app, &lock, &inputs), Err(Error::SourceSet));
    inputs.insert(
        "node_3".into(),
        FlakeInput {
            source: graph.nodes["node_3"].source.as_ref().unwrap(),
            files: root(LEAF),
        },
    );
    assert_eq!(reconcile_all(&app, &lock, &inputs).unwrap(), graph);
    inputs.get_mut("node_3").unwrap().files = root("{ outputs = { self, extra }: {}; }");
    assert!(matches!(reconcile_all(&app, &lock, &inputs),
        Err(Error::AtNode { node, .. }) if node == "node_3"));
}

#[test]
fn malformed_paths_in_unused_input_fields_still_fail_during_parsing() {
    let mut lock = lock();
    for field in ["original", "locked"] {
        lock["nodes"]["node_1"][field]["dir"] = json!("pkgs");
    }
    let lock = lock.to_string();
    let graph = resolve(&lock).unwrap();
    let app = root(&APP.replace("sample/helpers", "sample/helpers?dir=pkgs"));
    let mut inputs = trees(&graph);
    assert_eq!(reconcile_all(&app, &lock, &inputs).unwrap(), graph);
    let outside =
        root(&app["flake.nix"].replace("value =", "unused = import ../name.nix; value ="));
    assert!(matches!(reconcile_all(&outside, &lock, &inputs),
        Err(Error::AtNode { node, error }) if node == "top" && *error == Error::Flake(EvalError::InvalidSourcePath)));
    for path in [
        "../bad//name".into(),
        "../bad/".into(),
        format!("../{}", "x".repeat(513)),
    ] {
        let invalid = HELPERS.replace(
            "inherit (copy)",
            &format!("unused = import {path}; inherit (copy)"),
        );
        inputs.get_mut("node_1").unwrap().files = root(&invalid);
        assert!(
            matches!(reconcile_all(&app, &lock, &inputs),
            Err(Error::AtNode { node, error }) if node == "node_1" && *error == Error::Flake(EvalError::InvalidSourcePath)),
            "{path}"
        );
    }
}

#[path = "graph/plan.rs"]
mod plan;
