use super::{APP, HELPERS, LEAF, lock, node, resolve, root, trees};
use mise_pkg_nix_eval::{Error, FlakeInput, PackagePlan, plan_locked_package_graph};
use serde_json::json;

const SYSTEM: &str = "x86_64-linux";

fn recipe(args: &str) -> String {
    format!(
        r#"
        packages.x86_64-linux.default = inputs.self.outputs.packages.x86_64-linux.tool;
        packages.x86_64-linux.tool = derivation {{
            name = "report";
            system = "x86_64-linux";
            builder = "/bin/echo";
            args = [ {args} ];
        }};
    "#
    )
}

fn plan(args: &str, leaf: &str) -> Result<PackagePlan, Error> {
    let lock = lock().to_string();
    let graph = resolve(&lock).unwrap();
    let mut inputs = trees(&graph);
    inputs.get_mut("node_2").unwrap().files = root(leaf);
    let app = root(&APP.replace("value = inputs.direct.value;", &recipe(args)));
    plan_locked_package_graph(&app, &lock, &inputs, SYSTEM, "default")
}

#[test]
fn recursive_child_outputs_capture_the_child_declarations() {
    let leaf = r#"rec {
        description = "leaf";
        outputs = { self }: { value = description; };
    }"#;
    assert_eq!(plan("inputs.direct.value", leaf).unwrap().args, ["leaf"]);
}

#[test]
fn path_equality_respects_graph_aliases_without_guessing_store_identity() {
    let leaf = "{ outputs = { self }: { value = ./f; }; }";
    let same = "(if inputs.direct.value == inputs.helpers.value then 1 else 0)";
    assert_eq!(plan(same, leaf).unwrap().args, ["1"]);
    for expr in [
        "(inputs.direct.value == ./f)",
        "(./f != inputs.direct.value)",
    ] {
        assert_eq!(
            plan(expr, leaf),
            Err(Error::Unsupported("cross-tree path comparison"))
        );
    }
}

#[test]
fn imported_child_function_contributes_to_a_real_package_plan() {
    let lock = json!({"version":7,"root":"app","nodes":{
        "app":{"inputs":{"lib":"helpers_2"}}, "helpers_2":node("library")
    }})
    .to_string();
    let graph = resolve(&lock).unwrap();
    let mut app = root(&format!(
        r#"{{
        inputs.lib.url = "github:sample/library";
        outputs = inputs: {{ {} }};
    }}"#,
        recipe(r#"(import ./name.nix) (inputs.lib.read "via")"#)
    ));
    app.insert("name.nix".into(), r#""root""#.into());

    let mut files = root(
        r#"{
        outputs = { self }: {
            read = import ./read.nix;
            unused = import ./missing.nix;
        };
    }"#,
    );
    files.insert(
        "read.nix".into(),
        r#"prefix: prefix + "-" + (import ./name.nix)"#.into(),
    );
    files.insert("name.nix".into(), r#""library""#.into());
    let lib = FlakeInput {
        source: graph.nodes["helpers_2"].source.as_ref().unwrap(),
        files,
    };
    let mut inputs = [("helpers_2".to_owned(), lib)].into();
    assert_eq!(
        plan_locked_package_graph(&app, &lock, &inputs, SYSTEM, "default").unwrap(),
        PackagePlan {
            name: "report".into(),
            system: SYSTEM.into(),
            builder: "/bin/echo".into(),
            args: vec!["root".into(), "via-library".into()],
        }
    );
    inputs
        .get_mut("helpers_2")
        .unwrap()
        .files
        .remove("name.nix");
    assert_eq!(
        plan_locked_package_graph(&app, &lock, &inputs, SYSTEM, "default"),
        Err(Error::MissingSource("name.nix".into()))
    );
}

#[test]
fn flake_type_is_structural_even_when_a_child_declares_the_same_key() {
    let leaf = r#"{ outputs = { self }: { _type = "declared"; tag = self._type; }; }"#;
    let args = r#"inputs.self._type inputs.direct._type inputs.direct.outputs._type
        inputs.direct.tag (builtins.typeOf inputs.direct)"#;
    assert_eq!(
        plan(args, leaf).unwrap().args,
        ["flake", "flake", "declared", "flake", "set"]
    );
}

#[test]
fn each_flake_has_its_own_inputs_and_recursive_outputs() {
    let leaf = r#"{
        outputs = { self }: {
            value = if self ? value then self.outputs.name else throw "missing";
            name = "leaf";
            outputs.name = "inner";
            inputs = "declared";
        };
    }"#;
    let args = r#"
        inputs.direct.value
        inputs.helpers.value
        inputs.self.inputs.helpers.inputs.shared.name
        inputs.helpers.inputs.copy.outputs.outputs.name
        inputs.direct.outputs.inputs
        (inputs.direct.inputs.self or "absent")
        (inputs.shared or "not visible")
    "#;
    assert_eq!(
        plan(args, leaf).unwrap().args,
        [
            "leaf",
            "leaf",
            "leaf",
            "inner",
            "declared",
            "absent",
            "not visible"
        ]
    );
}

#[test]
fn opening_a_child_scope_respects_lexical_bindings_and_outer_fallbacks() {
    let args = r#"
        (with inputs.direct; value)
        (with { fallback = "outer"; }; with inputs.direct; fallback)
        (let value = "local"; in with inputs.direct; value)
    "#;
    assert_eq!(plan(args, LEAF).unwrap().args, ["ok", "outer", "local"]);
}

#[test]
fn declarations_are_checked_eagerly_but_outputs_are_demanded_lazily() {
    let failure = r#"{ outputs = _: throw "child"; }"#;
    assert_eq!(plan(r#""ok""#, failure).unwrap().args, ["ok"]);
    assert_eq!(
        plan(r#"(inputs.direct.bad or "fallback")"#, failure),
        Err(Error::Throw("child".into()))
    );
    let throwing = LEAF.replace(r#""ok""#, r#"throw "selected""#);
    assert_eq!(
        plan(r#"(inputs.direct.absent or "fallback")"#, &throwing)
            .unwrap()
            .args,
        ["fallback"]
    );
    assert_eq!(
        plan(r#"(inputs.direct.value or "fallback")"#, &throwing),
        Err(Error::Throw("selected".into()))
    );
    let undeclared = LEAF.replace("self", "self, extra");
    assert!(matches!(
        plan(r#"(throw "root")"#, &undeclared),
        Err(Error::Inputs(_))
    ));
}

#[test]
fn aliases_share_thunks_and_do_not_reset_the_work_budget() {
    let costly = format!(
        r#"let s = "{}"; sum = {}s; in if sum == sum then "yes" else "no""#,
        "z".repeat(4096),
        "s + ".repeat(47)
    );
    let leaf = LEAF.replace(r#""ok""#, &costly);
    let aliases = "inputs.direct.value inputs.helpers.inputs.shared.value inputs.helpers.value";
    assert_eq!(plan(aliases, &leaf).unwrap().args, ["yes"; 3]);
    assert_eq!(
        plan(&format!("{aliases} ({costly})"), &leaf),
        Err(Error::Limit)
    );
}

#[test]
fn strict_self_cycles_and_unavailable_source_metadata_fail_closed() {
    for bad in [
        "{ outputs = { self }: self.outputs; }",
        "{ outputs = { self }: { value = self.value; }; }",
    ] {
        assert_eq!(plan("inputs.direct.value", bad), Err(Error::Recursion));
    }
    for expr in [
        r#"(inputs.helpers.rev or "unsound")"#,
        r#"(inputs.direct.narHash or "unverified")"#,
        r#"(if inputs.direct ? narHash then "yes" else "no")"#,
        r#"(if inputs.direct ? sourceInfo then "yes" else "no")"#,
        r#"(inputs.self.outPath or "none")"#,
        r#"(toString inputs.direct)"#,
    ] {
        assert!(
            matches!(plan(expr, LEAF), Err(Error::Unsupported(_))),
            "{expr}"
        );
    }
}

#[test]
fn selected_child_derivations_still_pass_through_package_validation() {
    let lock = lock().to_string();
    let graph = resolve(&lock).unwrap();
    let mut inputs = trees(&graph);
    let app = root(&APP.replace(
        "value = inputs.direct.value;",
        "packages.x86_64-linux.default = inputs.helpers.package;",
    ));
    let child = HELPERS.replace(
        "inherit (copy) value;",
        r#"
        package = derivation {
            name = "child";
            system = "x86_64-linux";
            builder = "/bin/echo";
            args = [ copy.value ];
        };
    "#,
    );
    inputs.get_mut("node_1").unwrap().files = root(&child);
    let result = plan_locked_package_graph(&app, &lock, &inputs, SYSTEM, "default").unwrap();
    assert_eq!(result.name, "child");
    assert_eq!(result.args, ["ok"]);
    inputs.get_mut("node_1").unwrap().files = root(&child.replace("/bin/echo", "builtin:fetchurl"));
    assert!(matches!(
        plan_locked_package_graph(&app, &lock, &inputs, SYSTEM, "default"),
        Err(Error::Unsupported(_))
    ));
}

#[test]
fn demanding_a_deep_input_chain_hits_the_evaluation_depth_limit() {
    let mut nodes = json!({"app":{"inputs":{"next":"n0"}}});
    for index in 0..100 {
        let mut dep = node("library");
        if index != 99 {
            dep["inputs"] = json!({"next":format!("n{}", index+1)});
        }
        nodes[format!("n{index}")] = dep;
    }
    let lock = json!({"version":7,"root":"app","nodes":nodes}).to_string();
    let graph = resolve(&lock).unwrap();
    let inputs = graph
        .nodes
        .iter()
        .filter_map(|(label, node)| {
            let source = node.source.as_ref()?;
            let files = if node.inputs.is_empty() {
                root(LEAF)
            } else {
                root(
                    r#"{
                inputs.next.url = "github:sample/library";
                outputs = { self, next }: { value = next.value; };
            }"#,
                )
            };
            Some((label.clone(), FlakeInput { source, files }))
        })
        .collect();
    let app = root(&format!(
        r#"{{
        inputs.next.url = "github:sample/library";
        outputs = inputs: {{ {} }};
    }}"#,
        recipe("inputs.next.value")
    ));
    assert_eq!(
        plan_locked_package_graph(&app, &lock, &inputs, SYSTEM, "default"),
        Err(Error::Limit)
    );
}

#[test]
fn override_uses_the_declaring_flakes_path_and_checks_the_replaced_url() {
    let mut lock = lock();
    lock["nodes"]["node_1"]["inputs"]["consumer"] = json!("node_3");
    lock["nodes"]["node_3"] = node("consumer");
    lock["nodes"]["node_3"]["inputs"]["dep"] = json!(["helpers", "copy"]);
    let lock = lock.to_string();
    let graph = resolve(&lock).unwrap();
    let app = root(&APP.replace(
        "value = inputs.direct.value;",
        &recipe("inputs.helpers.value"),
    ));
    let helpers = HELPERS.replace(
        "outputs = { self, shared, copy }: { inherit (copy) value; };",
        r#"inputs.consumer.url = "github:sample/consumer";
           inputs.consumer.inputs.dep.follows = "copy";
           outputs = { self, shared, copy, consumer }: { inherit (consumer) value; };"#,
    );
    let consumer = r#"{
        inputs.dep.url = "github:sample/original";
        outputs = { self, dep }: { inherit (dep) value; };
    }"#;
    let check = |parent: &str, child: &str| {
        let mut inputs = trees(&graph);
        inputs.get_mut("node_1").unwrap().files = root(parent);
        inputs.insert(
            "node_3".into(),
            FlakeInput {
                source: graph.nodes["node_3"].source.as_ref().unwrap(),
                files: root(child),
            },
        );
        plan_locked_package_graph(&app, &lock, &inputs, SYSTEM, "default")
    };
    for url in [
        "github:sample/original",
        "git+https://github.com/sample/original",
        "git+https://github.com/sample/original.git?shallow=1",
        "git+https://github.com/sample/original?ref=main",
        "git+https://github.com/sample/original?rev=0123456789abcdef0123456789abcdef01234567",
        "github:sample/original/release-26.05?dir=flakes/library",
        "github:sample/original?dir=flakes/library",
        "gitlab:sample/original/0123456789abcdef0123456789abcdef01234567?dir=flakes/library",
    ] {
        let child = consumer.replace("github:sample/original", url);
        assert_eq!(check(&helpers, &child).unwrap().args, ["ok"], "{url}");
    }
    let implicit = r#"{ outputs = { self, dep }: { inherit (dep) value; }; }"#;
    assert_eq!(check(&helpers, implicit).unwrap().args, ["ok"]);
    for child in [
        implicit.replace("self, dep", "self, ..."),
        implicit.replace("self, dep", "self, dep ? null"),
        implicit.replace("{ self, dep }", "args"),
    ] {
        assert!(
            matches!(check(&helpers, &child), Err(Error::Inputs(_))),
            "{child}"
        );
    }
    for parent in [
        helpers.replace("dep.follows = \"copy\"", "dep.follows = \"shared\""),
        helpers.replace("dep.follows", "extra.follows"),
        helpers.replace("dep.follows", "dep.url"),
        helpers.replace("dep.follows", "shared.follows"),
        helpers.replace("inputs.consumer.inputs.dep.follows = \"copy\";", ""),
    ] {
        assert!(matches!(check(&parent, consumer), Err(Error::Inputs(_))));
        assert!(matches!(check(&parent, implicit), Err(Error::Inputs(_))));
    }
    for child in [
        consumer.replace(
            "github:sample/original",
            "git+https://example.org/sample/original",
        ),
        consumer.replace(
            "github:sample/original",
            "git+https://github.com/sample/original?shallow=1&ref=main",
        ),
        consumer.replace("github:sample/original", "path:/outside"),
        consumer.replace(
            "github:sample/original",
            "github:sample/original?dir=../library",
        ),
        consumer.replace(
            "github:sample/original",
            "github:sample/original?dir=lib&host=other",
        ),
        consumer.replace("github:sample/original", "github:sample/original/abcdef"),
        consumer.replace("github:sample/original", "github:sample/original/ref/extra"),
        consumer.replace(
            "github:sample/original",
            "gitlab:sample/original/nixos-26.05",
        ),
        consumer.replace("dep.url", "dep.follows"),
        consumer.replace("outputs =", "inputs.dep.flake = false; outputs ="),
        consumer.replace("\"github:sample/original\"", "(throw \"computed\")"),
    ] {
        assert!(matches!(check(&helpers, &child), Err(Error::Inputs(_))));
    }
}

#[test]
fn follows_to_the_root_reuses_the_lazy_flake_value() {
    let mut library = node("library");
    library["inputs"] = json!({"back":[]});
    let lock = json!({"version":7,"root":"app","nodes":{
        "app":{"inputs":{"lib":"library"}}, "library":library
    }})
    .to_string();
    let graph = resolve(&lock).unwrap();
    let library = FlakeInput {
        source: graph.nodes["library"].source.as_ref().unwrap(),
        files: root(
            r#"{
          inputs.back.url = "github:sample/original";
          outputs = { self, back }: { value = back.marker; };
        }"#,
        ),
    };
    let app = root(&format!(
        r#"{{
          inputs.lib.url = "github:sample/library";
          inputs.lib.inputs.back.follows = "";
          outputs = inputs: {{ marker = "root marker"; {} }};
        }}"#,
        recipe("inputs.lib.value")
    ));
    let result = plan_locked_package_graph(
        &app,
        &lock,
        &[("library".into(), library)].into(),
        SYSTEM,
        "default",
    )
    .unwrap();
    assert_eq!(result.args, ["root marker"]);
}

fn raw(args: &str, files: super::Files) -> Result<PackagePlan, Error> {
    let mut data = node("data");
    data["flake"] = json!(false);
    let lock = json!({"version":7,"root":"top","nodes":{
        "top":{"inputs":{"data":"raw","alias":["data"]}},
        "raw":data
    }})
    .to_string();
    let graph = resolve(&lock).unwrap();
    let mut app = root(&format!(
        r#"{{
        inputs.data = {{ url = "github:sample/data"; flake = false; }};
        inputs.alias.follows = "data";
        outputs = inputs: {{ {} }};
    }}"#,
        recipe(args)
    ));
    app.insert("private".into(), "caller only".into());
    let input = FlakeInput {
        source: graph.nodes["raw"].source.as_ref().unwrap(),
        files,
    };
    plan_locked_package_graph(
        &app,
        &lock,
        &[("raw".into(), input)].into(),
        SYSTEM,
        "default",
    )
}

#[test]
fn raw_trees_ignore_flake_files_and_preserve_file_contents() {
    let mut files = super::Files::from([
        ("default.nix".into(), "import ./lib".into()),
        ("lib/default.nix".into(), r#""raw""#.into()),
        ("version".into(), "v1\n".into()),
    ]);
    let args = r#"(import inputs.data)
        (import (inputs.alias.outPath + "/lib"))
        (builtins.readFile (inputs.data + "/version"))
        (inputs.data.outputs or "absent")"#;
    assert_eq!(
        raw(args, files.clone()).unwrap().args,
        ["raw", "raw", "v1\n", "absent"]
    );
    files.insert("flake.nix".into(), "not valid Nix {".into());
    assert_eq!(
        raw(args, files).unwrap().args,
        ["raw", "raw", "v1\n", "absent"]
    );
}

#[test]
fn raw_paths_cannot_be_forged_exported_or_used_to_leave_the_tree() {
    let files = super::Files::from([
        ("lib/default.nix".into(), "import ../../private".into()),
        ("nul".into(), "a\0b".into()),
        ("path.nix".into(), "./private".into()),
    ]);
    for expr in [
        r#"builtins.readFile "/etc/passwd""#,
        r#"builtins.readFile (import (inputs.data + "/path.nix"))"#,
        r#"builtins.readFile (inputs.data + "/private")"#,
        r#"builtins.readFile (inputs.data + "/lib")"#,
        r#"builtins.readFile (inputs.data + "/nul")"#,
        r#"import (inputs.data + "/lib")"#,
        r#"inputs.data.outPath"#,
        r#"if inputs.data.outPath == inputs.data.outPath then "yes" else "no""#,
        r#"if [ inputs.data ] == [ inputs.data ] then "yes" else "no""#,
        r#"inputs.data + "/lib""#,
        r#"toString inputs.data.outPath"#,
        r#"inputs.data.rev or "invented""#,
        r#"inputs.data.narHash or "unverified""#,
        r#"inputs.data.outputs"#,
    ] {
        assert!(raw(&format!("({expr})"), files.clone()).is_err(), "{expr}");
    }
    for suffix in [
        "/../private",
        "//a",
        "/./a",
        "relative",
        "/a/",
        &format!("/{}", "a".repeat(513)),
    ] {
        let expr = format!(r#"(import (inputs.data + "{suffix}"))"#);
        assert_eq!(raw(&expr, files.clone()), Err(Error::InvalidSourcePath));
    }
}

#[test]
fn raw_reads_and_unused_files_count_against_shared_limits() {
    let oversized = super::Files::from([("big".into(), "a".repeat(1 << 20))]);
    assert!(matches!(raw("", oversized), Err(Error::Inputs(_))));
    let large = super::Files::from([("big".into(), "a".repeat(800_000))]);
    let repeated = r#"(builtins.readFile (inputs.data + "/big")) "#.repeat(12);
    assert_eq!(raw(&repeated, large), Err(Error::Limit));
}

#[test]
fn unused_parent_imports_do_not_block_local_outputs_in_a_selected_directory() {
    let mut lock = lock();
    for field in ["original", "locked"] {
        lock["nodes"]["node_2"][field]["dir"] = json!("sub");
    }
    let lock = lock.to_string();
    let graph = resolve(&lock).unwrap();
    let mut inputs = trees(&graph);
    inputs.get_mut("node_1").unwrap().files =
        root(&HELPERS.replace("sample/library", "sample/library?dir=sub"));
    let mut files = root(
        r#"{
        outputs = { self }: {
            value = import ./name.nix;
            parent = import ../name.nix;
            outside = import ../../outside.nix;
            reentry = import ./temp/../../sub/name.nix;
            path = ../name.nix;
            text = ./version;
            escaped = builtins.readFile ../version;
        };
    }"#,
    );
    files.insert("name.nix".into(), r#""sub""#.into());
    files.insert("version".into(), "child".into());
    inputs.get_mut("node_2").unwrap().files = files;
    let check = |expr: &str| {
        let mut app = root(&APP.replace("value = inputs.direct.value;", &recipe(expr)));
        app.insert("version".into(), "root".into());
        app.insert("name.nix".into(), r#""root""#.into());
        plan_locked_package_graph(&app, &lock, &inputs, SYSTEM, "default")
    };
    assert_eq!(check("inputs.direct.value").unwrap().args, ["sub"]);
    assert_eq!(
        check("(builtins.readFile inputs.direct.text) (builtins.readFile ./version)")
            .unwrap()
            .args,
        ["child", "root"]
    );
    for expr in [
        "inputs.direct.escaped",
        "inputs.direct.parent",
        "inputs.direct.outside",
        "inputs.direct.reentry",
        "(builtins.typeOf inputs.direct.path)",
        "(inputs.direct.path == inputs.direct.path)",
        r#"(inputs.direct.parent or "fallback")"#,
    ] {
        assert_eq!(check(expr), Err(Error::InvalidSourcePath), "{expr}");
    }
}
