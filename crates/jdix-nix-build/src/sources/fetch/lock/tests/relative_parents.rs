//! The `parent` of a relative input that comes from a dependency's own lock. It is
//! an input path from the root of the lock that has it, as recorded from Nix 2.36.0
//! with the same flakes.

use super::*;
use jdix_nix_eval::locked_inputs::resolve;
use serde_json::json;

fn flake(inputs: &str) -> String {
    format!("{{ {inputs} outputs = _: {{ }}; }}")
}

fn relative_node(path: &str, parent: &[&str]) -> Value {
    let pin = json!({ "type": "path", "path": path });
    json!({ "original": pin, "locked": pin, "parent": parent })
}

fn lock(nodes: Value) -> String {
    json!({ "nodes": nodes, "root": "root", "version": 7 }).to_string()
}

const SUB: &str = r#"inputs.sub = { type = "path"; path = "./sub"; };"#;

// `dep` has the relative flake `sub`, which has the relative flake `b`.
fn serve_dep(fake: &mut Fake) {
    let mut sub = relative_node("./sub", &[]);
    sub["inputs"] = json!({ "b": "b" });
    let lock = lock(json!({
        "root": { "inputs": { "sub": "sub" } },
        "sub": sub,
        "b": relative_node("../b", &["sub"]),
    }));
    fake.github(
        "o",
        "dep",
        REV_A,
        &[
            ("flake.nix", flake(SUB).as_bytes()),
            ("flake.lock", lock.as_bytes()),
        ],
    );
}

// The entry at an input path, and the entry that evaluation takes as the flake that
// names its relative path.
fn parent(text: &str, path: &str) -> (Value, String) {
    let nodes = &json(text)["nodes"];
    let mut label = "root";
    for name in path.split('/') {
        label = nodes[label]["inputs"][name].as_str().unwrap();
    }
    let graph = resolve(text).unwrap();
    let place = graph.nodes[label].relative.as_ref().unwrap();
    (nodes[label]["parent"].clone(), place.parent.clone())
}

#[test]
fn a_parent_from_a_dependencys_lock_starts_at_the_root() {
    let mut fake = Fake::default();
    serve_dep(&mut fake);
    let url = format!("github:o/dep/{REV_A}");
    // Both inputs have the same source, but not the same flakes above them.
    let root = flake(&format!(
        r#"inputs.one.url = "{url}"; inputs.two.url = "{url}";"#
    ));
    let new = FlakeLocker::new(&root, None)
        .resolve(|request| fake.send(request))
        .unwrap();
    for (path, recorded, label) in [
        ("one/sub", json!(["one"]), "one"),
        ("one/sub/b", json!(["one", "sub"]), "sub"),
        ("two/sub", json!(["two"]), "two"),
        ("two/sub/b", json!(["two", "sub"]), "sub_2"),
    ] {
        assert_eq!(
            parent(new.lock(), path),
            (recorded, label.to_owned()),
            "{path}"
        );
    }
    // A lock that already has them is kept as it is.
    let kept = FlakeLocker::new(&root, Some(new.lock()))
        .resolve(offline)
        .unwrap();
    assert!(!kept.should_write());
}

// The flake with the relative input is itself only in the lock of a dependency. Nix
// 2.36.0 fails to write this lock, but evaluates it.
#[test]
fn a_parent_two_locks_down_starts_at_the_root() {
    let mut fake = Fake::default();
    let e = json!({ "type": "github", "owner": "o", "repo": "e", "rev": REV_C });
    let mut locked = e.clone();
    locked["narHash"] = format!("sha256-{}=", "A".repeat(43)).into();
    let text = lock(json!({
        "root": { "inputs": { "e": "e" } },
        "e": { "original": e, "locked": locked, "inputs": { "sub": "sub" } },
        "sub": relative_node("./sub", &["e"]),
    }));
    let own = flake(&format!(r#"inputs.e.url = "github:o/e/{REV_C}";"#));
    fake.github(
        "o",
        "dep",
        REV_A,
        &[
            ("flake.nix", own.as_bytes()),
            ("flake.lock", text.as_bytes()),
        ],
    );
    let root = flake(&format!(r#"inputs.dep.url = "github:o/dep/{REV_A}";"#));
    let new = FlakeLocker::new(&root, None)
        .resolve(|request| fake.send(request))
        .unwrap();
    assert_eq!(
        parent(new.lock(), "dep/e/sub"),
        (json!(["dep", "e"]), "e".to_owned())
    );
}

// Earlier releases wrote the path as the dependency has it. An update of the
// dependency repairs such a lock.
#[test]
fn an_update_repairs_a_parent_that_starts_at_the_dependency() {
    let mut fake = Fake::default();
    serve_dep(&mut fake);
    let root = flake(&format!(r#"inputs.dep.url = "github:o/dep/{REV_A}";"#));
    let good = FlakeLocker::new(&root, None)
        .resolve(|request| fake.send(request))
        .unwrap();
    let mut old = json(good.lock());
    old["nodes"]["sub"]["parent"] = json!([]);
    old["nodes"]["b"]["parent"] = json!(["sub"]);
    let new = FlakeLocker::new(&root, Some(&old.to_string()))
        .update_inputs(["dep"])
        .resolve(|request| fake.send(request))
        .unwrap();
    assert!(new.should_write());
    assert_eq!(new.lock(), good.lock());
}

pub(super) fn nested_tarball(files: &[(&str, &str)]) -> (Vec<u8>, String) {
    let mut tar = tar::Builder::new(Vec::new());
    let mut append = |path: &str, kind, data: &[u8]| {
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(kind);
        header.set_mode(0o755);
        header.set_mtime(TIME);
        header.set_size(data.len() as u64);
        tar.append_data(&mut header, format!("top/{path}"), data)
            .unwrap();
    };
    let dirs: BTreeSet<&str> = files
        .iter()
        .flat_map(|(path, _)| path.match_indices('/').map(|(at, _)| &path[..at]))
        .collect();
    append("", tar::EntryType::Directory, b"");
    for dir in dirs {
        append(dir, tar::EntryType::Directory, b"");
    }
    for (path, text) in files {
        append(path, tar::EntryType::Regular, text.as_bytes());
    }
    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(&tar.into_inner().unwrap()).unwrap();
    let tarball = gz.finish().unwrap();
    let limits = TarballLimits {
        nar_bytes: MAX_NAR_BYTES,
        entries: MAX_ENTRIES,
    };
    let hash = jdix_store::source::nar_from_unpinned_tarball(&tarball, limits)
        .unwrap()
        .1;
    (tarball, hash)
}

fn github_node(repo: &str, rev: Option<&str>, hash: &str) -> Value {
    let mut original = json!({ "type": "github", "owner": "o", "repo": repo });
    if let Some(rev) = rev {
        original["rev"] = rev.into();
    }
    let mut locked = original.clone();
    locked["rev"] = REV_A.into();
    locked["narHash"] = hash.into();
    json!({ "original": original, "locked": locked })
}

// A user's flake with the input `far`, whose flake has `sub`, whose flake has `dep`.
// The user has a directory `sub` too. Each `sub` overrides `x` of `dep`.
struct Far {
    fake: Fake,
    dir: tempfile::TempDir,
    root: String,
    old: Value,
}

impl Far {
    fn new(far: &str, more: &str) -> Self {
        let mut fake = Fake::default();
        for leaf in ["x", "theirs", "ours"] {
            fake.github("o", leaf, REV_C, &[("flake.nix", LEAF)]);
        }
        let dep = flake(&format!(r#"inputs.x.url = "github:o/x/{REV_C}";"#));
        fake.github("o", "dep", REV_B, &[("flake.nix", dep.as_bytes())]);
        fake.head("o", "dep", REV_B);
        let sub = |x: &str| {
            flake(&format!(
                r#"inputs.dep.url = "github:o/dep"; inputs.dep.inputs.x.url = "github:o/{x}/{REV_C}";"#
            ))
        };
        let (tarball, hash) = nested_tarball(&[
            ("flake.nix", &flake(far)),
            ("sub/flake.nix", &sub("theirs")),
        ]);
        fake.bodies.insert(
            format!("https://github.com/o/far/archive/{REV_A}.tar.gz"),
            tarball,
        );
        let root = flake(&format!(
            r#"inputs.far.url = "github:o/far/{REV_A}"; {more}"#
        ));
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("flake.nix"), &root).unwrap();
        std::fs::write(dir.path().join("sub/flake.nix"), sub("ours")).unwrap();
        let mut far = github_node("far", Some(REV_A), &hash);
        far["inputs"] = json!({ "sub": "sub" });
        let mut sub = relative_node("./sub", &["far"]);
        sub["inputs"] = json!({ "dep": "dep" });
        let old = json!({ "version": 7, "root": "root", "nodes": {
            "root": { "inputs": { "far": "far" } },
            "far": far,
            "sub": sub,
            "dep": github_node("dep", None, &hash),
        }});
        Self {
            fake,
            dir,
            root,
            old,
        }
    }

    // Update `dep` with this `parent` for `sub`. Return which `x` it has and the new
    // `parent`.
    fn update(&mut self, parent: &[&str]) -> Result<(String, Value), BuildError> {
        self.old["nodes"]["sub"]["parent"] = json!(parent);
        let source = crate::LocalFlake::snapshot(self.dir.path(), |_| true).unwrap();
        let new = FlakeLocker::new(&self.root, Some(&self.old.to_string()))
            .update_inputs(["far/sub/dep"])
            .resolve_with_source(&source, |request| self.fake.send(request))?;
        assert!(new.warnings().is_empty(), "{:?}", new.warnings());
        let nodes = &json(new.lock())["nodes"];
        assert_eq!(nodes["dep"]["locked"]["rev"], REV_B);
        let x = nodes["x"]["original"]["repo"].as_str().unwrap().to_owned();
        Ok((x, nodes["sub"]["parent"].clone()))
    }
}

// An older jdix wrote `[]` here.
#[test]
fn an_update_below_a_relative_flake_corrects_its_wrong_parent() {
    let mut far = Far::new(SUB, "");
    let right = ("theirs".to_owned(), json!(["far"]));
    assert_eq!(far.update(&["far"]).unwrap(), right);
    assert_eq!(far.update(&[]).unwrap(), right);
}

#[test]
fn an_update_reads_a_relative_flake_that_the_root_put_there() {
    let mut far = Far::new(
        SUB,
        r#"inputs.far.inputs.sub = { type = "path"; path = "./sub"; };"#,
    );
    let ours = ("ours".to_owned(), json!([]));
    assert_eq!(far.update(&[]).unwrap(), ours);
}

#[test]
fn an_update_stops_if_no_flake_above_names_the_relative_path() {
    let mut far = Far::new(r#"inputs.sub.url = "github:o/other";"#, "");
    for parent in [&[][..], &["other"]] {
        let err = far.update(parent).unwrap_err().to_string();
        assert!(
            err.contains("input 'far/sub': flake.lock has the wrong 'parent'")
                && err.contains("update 'far'"),
            "{err}"
        );
    }
}

// The wrong path is in the lock of the user's own flake `mine`.
#[test]
fn an_update_corrects_a_wrong_parent_below_a_kept_flake() {
    let mut far = Far::new(SUB, "");
    let mine = far.root.clone();
    let (tarball, hash) = nested_tarball(&[("flake.nix", &mine)]);
    far.fake.bodies.insert(
        format!("https://github.com/o/mine/archive/{REV_A}.tar.gz"),
        tarball,
    );
    let root = flake(&format!(r#"inputs.mine.url = "github:o/mine/{REV_A}";"#));
    let mut old = far.old.clone();
    old["nodes"]["mine"] = github_node("mine", Some(REV_A), &hash);
    old["nodes"]["mine"]["inputs"] = json!({ "far": "far" });
    old["nodes"]["root"] = json!({ "inputs": { "mine": "mine" } });
    for parent in [json!(["mine", "far"]), json!(["mine"]), json!([])] {
        old["nodes"]["sub"]["parent"] = parent;
        let new = FlakeLocker::new(&root, Some(&old.to_string()))
            .update_inputs(["mine/far/sub/dep"])
            .resolve(|request| far.fake.send(request))
            .unwrap();
        let nodes = &json(new.lock())["nodes"];
        assert_eq!(nodes["x"]["original"]["repo"], "theirs");
        assert_eq!(nodes["sub"]["parent"], json!(["mine", "far"]));
    }
}

#[test]
fn an_update_reads_a_source_once_for_all_relative_flakes_in_it() {
    let mut fake = Fake::default();
    fake.github("o", "x", REV_C, &[("flake.nix", LEAF)]);
    let dep = flake(&format!(r#"inputs.x.url = "github:o/x/{REV_C}";"#));
    fake.github("o", "dep", REV_B, &[("flake.nix", dep.as_bytes())]);
    fake.head("o", "dep", REV_B);
    let leaf = flake("");
    let (tarball, hash) = nested_tarball(&[("flake.nix", &leaf), ("sub/flake.nix", &leaf)]);
    let archive = format!("https://github.com/o/far/archive/{REV_A}.tar.gz");
    fake.bodies.insert(archive.clone(), tarball);
    let mut nodes = json!({
        "root": { "inputs": { "far": "far" } },
        "far": github_node("far", Some(REV_A), &hash),
        "dep": github_node("dep", None, &hash),
    });
    let mut path = vec!["far".to_owned()];
    nodes["far"]["inputs"] = json!({ "r0": "r0" });
    for level in 0..8 {
        let parent: Vec<&str> = path.iter().map(String::as_str).collect();
        let mut node = relative_node(if level == 0 { "./sub" } else { "./." }, &parent);
        let below = if level == 7 {
            "dep".to_owned()
        } else {
            format!("r{}", level + 1)
        };
        node["inputs"][&below] = below.clone().into();
        path.push(format!("r{level}"));
        nodes[format!("r{level}")] = node;
    }
    let root = flake(&format!(r#"inputs.far.url = "github:o/far/{REV_A}";"#));
    let new = FlakeLocker::new(&root, Some(&lock(nodes)))
        .update_inputs([path.join("/") + "/dep"])
        .resolve(|request| fake.send(request))
        .unwrap();
    assert!(new.warnings().is_empty(), "{:?}", new.warnings());
    let log = fake.take_log();
    assert_eq!(log.iter().filter(|url| **url == archive).count(), 1);
}

// The update has to read what `sub` names, which finds its directory before the
// overrides are looked up. The entry is corrected all the same.
#[test]
fn an_update_corrects_the_parent_of_a_flake_that_it_has_read() {
    let lib = GitRepo::new();
    lib.commit(&[("flake.nix", LEAF)], TIME);
    let lib_url = format!("git+file://{}", lib.path().display());
    let mut fake = Fake::default();
    let dep = flake(&format!(r#"inputs.lib.url = "github:o/lib/{REV_C}";"#));
    fake.github("o", "dep", REV_A, &[("flake.nix", dep.as_bytes())]);
    let sub = flake(&format!(
        r#"inputs.dep.url = "github:o/dep/{REV_A}"; inputs.dep.inputs.lib.url = "{lib_url}";"#
    ));
    let from_sub = FlakeLocker::new(&sub, None)
        .resolve(|request| fake.send(request))
        .unwrap();
    let mut nodes = json(from_sub.lock())["nodes"].take();
    // `mine` is the user's plain directory with the flake `sub`.
    let dir = tempfile::tempdir().unwrap();
    let mine = dir.path().canonicalize().unwrap();
    std::fs::create_dir(mine.join("sub")).unwrap();
    std::fs::write(mine.join("flake.nix"), flake(SUB)).unwrap();
    std::fs::write(mine.join("sub/flake.nix"), &sub).unwrap();
    let path = json!({ "type": "path", "path": mine });
    let mut locked = path.clone();
    let source = crate::LocalFlake::snapshot(&mine, |_| true).unwrap();
    locked["narHash"] = source.nar_hash().into();
    nodes["mine"] = json!({ "original": path, "locked": locked, "inputs": { "sub": "sub" } });
    nodes["root"] = json!({ "inputs": { "mine": "mine" } });
    // Make `lib` a flake with inputs, so that the overrides above it are looked up.
    let with_input = flake(&format!(r#"inputs.y.url = "github:o/y/{REV_C}";"#));
    lib.commit(&[("flake.nix", with_input.as_bytes())], TIME + 1);
    fake.github("o", "y", REV_C, &[("flake.nix", LEAF)]);
    let root = flake(&format!(r#"inputs.mine.url = "path:{}";"#, mine.display()));
    for parent in [json!(["mine"]), json!([])] {
        let mut nodes = nodes.clone();
        nodes["sub"] = relative_node("./sub", &[]);
        nodes["sub"]["parent"] = parent;
        nodes["sub"]["inputs"] = json!({ "dep": "dep" });
        let new = FlakeLocker::new(&root, Some(&lock(nodes)))
            .update_inputs(["mine/sub/dep/lib"])
            .resolve(|request| fake.send(request))
            .unwrap();
        let nodes = &json(new.lock())["nodes"];
        assert!(nodes["y"].is_object(), "{nodes}");
        assert_eq!(nodes["sub"]["parent"], json!(["mine"]));
    }
}
