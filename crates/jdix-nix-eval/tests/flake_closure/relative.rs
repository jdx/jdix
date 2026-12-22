//! Relative `path` inputs, which share the NAR of the flake declaring them.
//! Nix 2.36.0 produced every expected derivation path from the same trees
//! and locks, offline and with lock updates disabled.
use super::{
    Archive, BTreeMap, Error, FlakeClosure, Installable, LargeSource, SYSTEM, Value, archive,
    github, json, lock,
};
use jdix_nix_eval::locked_inputs::{Error as LockError, fetch_pins, resolve};
use jdix_nix_eval::verified::{
    FetchTree, SourceOptions, resolve_installable_at, resolve_installable_at_with_sources,
};

type Files<'a> = BTreeMap<&'a str, String>;

const LOCK: &str = include_str!("../fixtures/flake-closure/relative/flake.lock");

fn files() -> Files<'static> {
    macro_rules! files {
        ($($path:literal),*) => {
            [$(($path, include_str!(concat!("../fixtures/flake-closure/relative/", $path)).into())),*]
        };
    }
    BTreeMap::from(files![
        "data/value",
        "f/hello",
        "f/sub/flake.nix",
        "f/sub/inner/flake.nix",
        "f/sub/module.nix",
        "f/top/value",
        "flake.lock",
        "flake.nix"
    ])
}

fn packed(files: &Files<'_>) -> Archive {
    let files: Vec<_> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
    archive(&files)
}

/// Evaluate the root flake at `dir`, with its lock file in the same tree.
fn evaluate(
    files: &Files<'_>,
    dir: &str,
    inputs: &[(&str, &Archive)],
) -> Result<FlakeClosure, Error> {
    let name = if dir.is_empty() {
        "flake.lock".into()
    } else {
        format!("{dir}/flake.lock")
    };
    let lock = &files[name.as_str()];
    let root = packed(files);
    let root = LargeSource::verify(&root.nar, &root.hash).unwrap();
    let inputs: BTreeMap<_, _> = inputs
        .iter()
        .map(|(label, a)| (*label, LargeSource::verify(&a.nar, &a.hash).unwrap()))
        .collect();
    let map = inputs.iter().map(|(l, s)| ((*l).into(), s)).collect();
    let package = Installable::Package("default");
    Ok(resolve_installable_at(lock, &root, dir, &map, SYSTEM, package)?.closure)
}

fn node(path: &str, parent: Value) -> Value {
    let pin = json!({"type": "path", "path": path});
    json!({"locked": pin, "original": pin, "parent": parent})
}

fn data(path: &str, parent: Value) -> Value {
    let mut node = node(path, parent);
    node["flake"] = json!(false);
    node
}

fn mismatched(err: &Error) -> bool {
    err.to_string()
        .contains("does not match its lock declaration")
}

#[test]
fn relative_inputs_match_nix_2_36() {
    assert!(fetch_pins(LOCK).unwrap().is_empty());
    let graph = resolve(LOCK).unwrap();
    assert!(graph.has_relative_inputs());
    let up = graph.nodes["up"].relative.as_ref().unwrap();
    assert_eq!((up.parent.as_str(), up.path.as_str()), ("sub", "../top"));
    assert_eq!(
        evaluate(&files(), "", &[]).unwrap().drv_path,
        "/nix/store/gkgsr1b8wjm705cb8fm0a8l2sq65z2c3-relative.drv"
    );
}

const SPELLINGS: &str = r#"{
  inputs = {
    lit.url = ./s;
    up = { url = ../top; flake = false; };
    round = { url = ./s/../s/value; flake = false; };
    here = { url = ./.; flake = false; };
    bare = { url = "../f/s/"; flake = false; };
    dot = { url = "."; flake = false; };
    typed = { type = "path"; path = "./s"; flake = false; };
    plain = { url = "path:s"; flake = false; };
  };
  outputs = { self, lit, ... }@inputs: {
    packages.x86_64-linux.default = derivation {
      name = "spellings"; system = "x86_64-linux"; builder = "/bin/sh";
      paths = map (name: inputs.${name}.outPath)
        [ "lit" "up" "round" "here" "bare" "dot" "typed" "plain" ];
      values = map builtins.readFile [
        "${inputs.up}/value" inputs.round "${inputs.here}/s/value"
        "${inputs.bare}/value" "${inputs.dot}/s/value"
        "${inputs.typed}/value" "${inputs.plain}/value"
      ];
      inherit (lit) name';
    };
  };
}
"#;

fn spellings() -> (Files<'static>, Value) {
    let nodes = json!({
        "lit": node("s", json!([])),
        "up": data("../top", json!([])),
        "round": data("s/value", json!([])),
        "here": data(".", json!([])),
        "bare": data("../f/s/", json!([])),
        "dot": data(".", json!([])),
        "typed": data("./s", json!([])),
        "plain": data("s", json!([])),
    });
    let files = BTreeMap::from([
        ("f/flake.nix", SPELLINGS.into()),
        (
            "f/s/flake.nix",
            "{ outputs = { self }: { name' = \"lit\"; }; }\n".into(),
        ),
        ("f/s/value", "s\n".into()),
        ("top/value", "top\n".into()),
    ]);
    (files, nodes)
}

fn names(nodes: &Value) -> Value {
    let names = nodes.as_object().unwrap().keys();
    names.map(|name| (name.clone(), json!(name))).collect()
}

fn spelled(mut files: Files<'_>, nodes: Value) -> Result<FlakeClosure, Error> {
    let inputs = names(&nodes);
    files.insert("f/flake.lock", lock(nodes, inputs));
    evaluate(&files, "f", &[])
}

#[test]
fn path_literals_and_bare_strings_match_nix_2_36() {
    let (files, nodes) = spellings();
    assert_eq!(
        spelled(files, nodes).unwrap().drv_path,
        "/nix/store/yzq1pcflw7lydpvq3n40zqcvlkrdqfsz-spellings.drv"
    );
}

#[test]
fn the_lock_must_repeat_each_spelling() {
    for (name, path) in [
        ("lit", "./s"),
        ("up", "./../top"),
        ("round", "s/../s/value"),
        ("here", "./."),
        ("bare", "../f/s"),
        ("dot", "./."),
        ("typed", "s"),
        ("plain", "./s"),
    ] {
        let (files, mut nodes) = spellings();
        for side in ["locked", "original"] {
            nodes[name][side]["path"] = json!(path);
        }
        let err = spelled(files, nodes).unwrap_err();
        assert!(mismatched(&err), "{name}: {err}");
    }
}

// Nix collapses a run of slashes as it reads a URL, so its lock never holds
// one. The `path` attribute is locked as written.
#[test]
fn only_a_path_attribute_keeps_repeated_slashes_in_the_lock() {
    for (name, before, after, locked, refused) in [
        ("plain", "path:s\"", "path:s///\"", "s/", "s///"),
        (
            "bare",
            "\"../f/s/\"",
            "\"..//f//s/\"",
            "../f/s/",
            "..//f//s/",
        ),
        ("typed", "\"./s\"", "\".//s\"", ".//s", "./s"),
    ] {
        let check = |path: &str| {
            let (mut files, mut nodes) = spellings();
            let flake = files.get_mut("f/flake.nix").unwrap();
            assert_eq!(flake.matches(before).count(), 1);
            *flake = flake.replace(before, after);
            for side in ["locked", "original"] {
                nodes[name][side]["path"] = json!(path);
            }
            spelled(files, nodes)
        };
        check(locked).unwrap();
        let err = check(refused).unwrap_err();
        assert!(mismatched(&err), "{after} locked as {refused}: {err}");
    }
}

// A literal that leaves the tree names a store path beside it, and Nix fails
// with every lock. It never stands for the entry left after dropping `..`.
#[test]
fn an_escaping_path_literal_matches_no_lock() {
    let flake = |literal: &str| {
        format!(
            r#"{{
              inputs.data = {{ url = {literal}; flake = false; }};
              outputs = {{ self, data }}: {{
                packages.x86_64-linux.default = derivation {{
                  name = "escape"; system = "x86_64-linux"; builder = "/bin/sh";
                  value = builtins.readFile "${{data}}/value";
                }};
              }};
            }}"#
        )
    };
    let check = |dir: &str, literal: &str, path: &str| {
        let at = |name: &str| format!("{dir}{name}");
        let (nix, locked) = (at("flake.nix"), at("flake.lock"));
        let files = BTreeMap::from([
            (nix.as_str(), flake(literal)),
            (
                locked.as_str(),
                lock(
                    json!({"data": data(path, json!([]))}),
                    json!({"data": "data"}),
                ),
            ),
            ("data/value", "data".into()),
            ("f/data/value", "f".into()),
        ]);
        evaluate(&files, dir.trim_end_matches('/'), &[])
    };
    check("", "./data", "data").unwrap();
    check("", "./data/../data", "data").unwrap();
    check("f/", "../data", "../data").unwrap();
    check("f/", "./../f/data", "data").unwrap();
    for (dir, literal) in [
        ("", "../data"),
        ("", "./../data"),
        ("", "../../data"),
        ("", "./data/../../data"),
        ("f/", "../../data"),
        ("f/", "../../../data"),
        ("f/", "../../f/data"),
    ] {
        for path in ["data", "./data", "../data", "../../data", literal] {
            assert!(
                check(dir, literal, path).is_err(),
                "{dir}: {literal} locked as {path}"
            );
        }
    }
}

// The lock and `outPath` keep the spelling, but only the directory decides
// whether a flake is above the root and so can repeat its self options.
#[test]
fn a_flake_above_the_root_can_set_self_options_through_any_spelling() {
    const PLAIN: &str = "outputs = { self }: { v = \"a\"; };";
    let check = |path: &str, target: &str, option: &str| {
        let root = format!(
            r#"{{
              inputs.d.url = "path:{path}";
              outputs = {{ self, d }}: {{
                packages.x86_64-linux.default = derivation {{
                  name = "above"; system = "x86_64-linux"; builder = "/bin/sh";
                  value = assert d.outPath == "${{self.sourceInfo}}/a/sub/{path}"; d.v;
                }};
              }};
            }}"#
        );
        let mut files = Files::from([
            ("a/sub/flake.nix", root),
            (
                "a/sub/flake.lock",
                lock(json!({"d": node(path, json!([]))}), json!({"d": "d"})),
            ),
            ("a/b/value", "b".into()),
        ]);
        files.insert(target, format!("{{ {option} {PLAIN} }}"));
        evaluate(&files, "a/sub", &[])
    };
    let no = "inputs.self.submodules = false;";
    for (path, target) in [
        ("..", "a/flake.nix"),
        ("../../a", "a/flake.nix"),
        ("./../../a/.", "a/flake.nix"),
        ("../b/..", "a/flake.nix"),
        ("../../a/b/..", "a/flake.nix"),
        ("../..", "flake.nix"),
        ("../../a/..", "flake.nix"),
    ] {
        for option in ["", no] {
            let result = check(path, target, option);
            assert!(result.is_ok(), "{path} {option}: {:?}", result.err());
        }
        // The root's tree was collected without submodules.
        let err = check(path, target, "inputs.self.submodules = true;").unwrap_err();
        assert!(mismatched(&err), "{path}: {err}");
    }
    // A flake beside or below the root is not above it.
    for (path, target) in [
        ("../b", "a/b/flake.nix"),
        ("../../a/su", "a/su/flake.nix"),
        ("./s", "a/sub/s/flake.nix"),
    ] {
        check(path, target, "").unwrap();
        let err = check(path, target, no).unwrap_err();
        assert!(mismatched(&err), "{path}: {err}");
    }
}

// Nix 2.36.0 drops a component before `..` to find the input, but spells it
// out in `outPath` and in recipes. It does so even if the component is missing
// or is a file, where a builder cannot open the path.
#[test]
fn a_canceled_component_need_not_exist_and_stays_in_the_out_path() {
    for path in ["../missing/../top", "../file/../top", "../sub/../top"] {
        let root = format!(
            r#"{{
              inputs.d = {{ url = "path:{path}"; flake = false; }};
              outputs = {{ self, d }}: {{
                packages.x86_64-linux.default = derivation {{
                  name = "canceled"; system = "x86_64-linux"; builder = "/bin/sh";
                  value = assert "${{d}}" == "${{self.sourceInfo}}/sub/{path}";
                    assert builtins.readFile (d + "/value") == "top"; "ok";
                }};
              }};
            }}"#
        );
        let files = Files::from([
            ("sub/flake.nix", root),
            (
                "sub/flake.lock",
                lock(json!({"d": data(path, json!([]))}), json!({"d": "d"})),
            ),
            ("file", "x".into()),
            ("top/value", "top".into()),
        ]);
        let result = evaluate(&files, "sub", &[]);
        assert!(result.is_ok(), "{path}: {:?}", result.err());
    }
}

const PINNED: &str = r#"{
  inputs.lib.url = "github:example/lib";
  outputs = { self, lib }: { inherit (lib) packages; };
}
"#;

const OVERRIDE: &str = r#"{
  inputs.lib = {
    url = "github:example/lib";
    inputs.data = { url = "path:./own"; flake = false; };
  };
  outputs = { self, lib }: { inherit (lib) packages; };
}
"#;

const SUBDIR: &str = r#"{
  inputs.lib.url = "github:example/lib?dir=f/sub";
  outputs = { self, lib }: {
    packages.x86_64-linux.default = derivation {
      name = "subdir"; system = "x86_64-linux"; builder = "/bin/sh";
      paths = [ lib.outPath lib.inner.outPath lib.up.outPath ];
      infos = map (i: "${i.sourceInfo.rev} ${i.lastModifiedDate} ${i.narHash}")
        [ lib lib.inner lib.up ];
      value = builtins.readFile "${lib.up}/value";
      inherit (lib.inner) here;
    };
  };
}
"#;

fn library() -> Archive {
    let mut library = files();
    library.remove("flake.lock");
    packed(&library)
}

fn library_nodes(lib: &Archive) -> Value {
    let mut nodes = json!({
        "data": data("./data/", json!(["lib"])),
        "file": data("f/./hello", json!(["lib"])),
        "inner": node("./inner", json!(["lib", "sub"])),
        "lib": github("lib", &lib.hash),
        "sub": node("./f/sub", json!(["lib"])),
        "up": data("../top", json!(["lib", "sub"])),
    });
    nodes["lib"]["inputs"] = json!({"data": "data", "file": "file", "sub": "sub"});
    nodes["sub"]["inputs"] = json!({"inner": "inner", "up": "up"});
    nodes
}

fn subdir_nodes(lib: &Archive) -> Value {
    let mut nodes = json!({
        "inner": node("./inner", json!(["lib"])),
        "lib": github("lib", &lib.hash),
        "up": data("../top", json!(["lib"])),
    });
    for side in ["locked", "original"] {
        nodes["lib"][side]["dir"] = json!("f/sub");
    }
    nodes["lib"]["inputs"] = json!({"inner": "inner", "up": "up"});
    nodes
}

fn pinned(flake: &str, nodes: Value, lib: &Archive) -> Result<FlakeClosure, Error> {
    let files = BTreeMap::from([
        ("flake.nix", flake.into()),
        ("flake.lock", lock(nodes, json!({"lib": "lib"}))),
        ("own/value", "own\n".into()),
    ]);
    evaluate(&files, "", &[("lib", lib)])
}

#[test]
fn inputs_of_a_pinned_flake_stay_in_its_verified_tree() {
    let lib = library();
    let mut overridden = library_nodes(&lib);
    overridden["data"] = data("./own", json!([]));
    for (flake, nodes, expected) in [
        (
            PINNED,
            library_nodes(&lib),
            "mp9j1k7gr90a368adyxxx60vy2wbzk6y-relative.drv",
        ),
        (
            OVERRIDE,
            overridden.clone(),
            "35vh7bi9yihp850h60ii834k9yk6sal2-relative.drv",
        ),
        (
            SUBDIR,
            subdir_nodes(&lib),
            "ww0br6yc6qy2a7nc5w3g9yv7slng9xrx-subdir.drv",
        ),
    ] {
        let text = lock(nodes.clone(), json!({"lib": "lib"}));
        assert_eq!(fetch_pins(&text).unwrap().len(), 1);
        let found = pinned(flake, nodes, &lib).unwrap();
        assert_eq!(found.drv_path, format!("/nix/store/{expected}"));
    }
    // Each flake owns the inputs it declares. The other tree has no say.
    for (flake, nodes) in [(PINNED, overridden), (OVERRIDE, library_nodes(&lib))] {
        assert!(pinned(flake, nodes, &lib).is_err());
    }
    for name in ["data", "file", "inner", "sub", "up"] {
        let mut nodes = library_nodes(&lib);
        nodes[name]["parent"] = json!([]);
        assert!(pinned(PINNED, nodes, &lib).is_err(), "{name}");
    }
}

// The fixture with one input changed in both the declaration and the lock.
fn moved(from: &str, to: &str) -> Result<FlakeClosure, Error> {
    let mut files = files();
    for file in ["flake.nix", "flake.lock"] {
        let text = files.get_mut(file).unwrap();
        assert!(text.contains(from));
        *text = text.replace(from, to);
    }
    evaluate(&files, "", &[])
}

#[test]
fn a_relative_path_cannot_leave_its_source_tree() {
    for path in [
        "/etc",
        "//etc",
        "..",
        "../data",
        "./../data",
        "./data/../../data",
        "./f/sub/../../..",
        "%2e%2e/data",
        "./%2e%2e/data",
        "./data?dir=x",
        "./data#x",
        "~/data",
        "./da ta",
    ] {
        let err = moved("./data/", path).unwrap_err();
        assert!(matches!(err.root(), Error::Inputs(_)), "{path}: {err}");
    }
    // Nix leaves a missing source-only path to fail when it is read.
    assert!(moved("./data/", "./none").is_err());
    // A flake must be a real directory with its own flake.nix.
    for path in ["./f/none", "./f/hello", "./f"] {
        assert!(moved("./f/sub", path).is_err(), "{path}");
    }
}

#[test]
fn a_relative_lock_node_holds_only_its_declaration_and_parent() {
    let edit = |change: &dyn Fn(&mut Value)| {
        let mut lock: Value = serde_json::from_str(LOCK).unwrap();
        change(&mut lock["nodes"]);
        let mut files = files();
        files.insert("flake.lock", lock.to_string());
        evaluate(&files, "", &[])
    };
    edit(&|_| ()).unwrap();
    let hash = packed(&files()).hash;
    let cases: &[&dyn Fn(&mut Value)] = &[
        &|n| n["data"]["locked"]["path"] = json!("./f/top"),
        &|n| n["data"]["original"]["path"] = json!("./f/top"),
        &|n| n["data"]["locked"]["narHash"] = json!(hash),
        &|n| n["data"]["locked"]["type"] = json!("file"),
        &|n| n["data"]["parent"] = Value::Null,
        &|n| drop(n["data"].as_object_mut().unwrap().remove("parent")),
        &|n| n["data"]["parent"] = json!(["sub"]),
        &|n| n["data"]["parent"] = json!(["missing"]),
        &|n| n["data"]["parent"] = json!(["file"]),
        &|n| n["data"]["parent"] = json!([".."]),
        &|n| n["data"]["parent"] = json!(vec!["sub"; 65]),
        &|n| n["up"]["parent"] = json!([]),
        &|n| n["root"]["parent"] = json!([]),
        // An alias has the same tree here, but Nix records the real path.
        &|n| {
            n["root"]["inputs"]["alias"] = json!(["sub"]);
            n["up"]["parent"] = json!(["alias"]);
        },
    ];
    for (i, change) in cases.iter().enumerate() {
        let err = edit(change).unwrap_err();
        assert!(matches!(err.root(), Error::Inputs(_)), "{i}: {err}");
    }
    let mut lock: Value = serde_json::from_str(LOCK).unwrap();
    lock["nodes"]["sub"]["parent"] = json!(["sub"]);
    assert_eq!(resolve(&lock.to_string()), Err(LockError::Cycle));
    lock["nodes"]["sub"]["parent"] = json!(["sub", "inner"]);
    assert_eq!(resolve(&lock.to_string()), Err(LockError::Cycle));
}

fn with_sources(files: &Files<'_>, options: SourceOptions<'_>) -> Result<FlakeClosure, Error> {
    let root = packed(files);
    let root = LargeSource::verify(&root.nar, &root.hash).unwrap();
    let package = Installable::Package("default");
    let inputs = BTreeMap::new();
    let lock = &files["flake.lock"];
    Ok(
        resolve_installable_at_with_sources(lock, &root, "", &inputs, SYSTEM, package, options)?
            .closure,
    )
}

#[test]
fn a_command_line_override_cannot_supply_a_relative_node() {
    for name in ["sub", "data", "sub/inner", "sub/up"] {
        let options = SourceOptions {
            overridden_inputs: &[name.into()],
            ..Default::default()
        };
        let err = with_sources(&files(), options).unwrap_err();
        assert!(mismatched(&err), "{name}: {err}");
    }
}

#[test]
fn relative_inputs_do_not_shift_extra_source_trees() {
    let extra = archive(&[("value", "extra")]);
    let extra_source = LargeSource::verify(&extra.nar, &extra.hash).unwrap();
    let node = github("extra", &extra.hash);
    let graph = resolve(&lock(json!({"x": node}), json!({"x": "x"}))).unwrap();
    let pin = graph.nodes["x"].source.as_ref().unwrap();
    let flake = r#"{
      inputs.a = { url = "path:./a"; flake = false; };
      outputs = { self, a }: {
        packages.x86_64-linux.default = let
          src = builtins.fetchTree { type = "github"; owner = "example"; repo = "extra"; rev = "REV"; };
        in assert builtins.readFile "${a}/value" == "a"; derivation {
          name = builtins.readFile "${src}/value"; system = "x86_64-linux"; builder = "/bin/sh";
          rev = src.rev; nested = "${src + "/value"}";
        };
      };
    }"#
    .replace("REV", super::REV);
    let files = BTreeMap::from([
        ("flake.nix", flake),
        ("flake.lock", spelled_lock()),
        ("a/value", "a".into()),
    ]);
    let options = SourceOptions {
        fetch_trees: &[FetchTree::from_trusted_pin(pin, &extra_source).unwrap()],
        ..Default::default()
    };
    let found = with_sources(&files, options).unwrap();
    assert!(found.drv_path.ends_with("-extra.drv"));
}

fn spelled_lock() -> String {
    lock(json!({"a": data("./a", json!([]))}), json!({"a": "a"}))
}
