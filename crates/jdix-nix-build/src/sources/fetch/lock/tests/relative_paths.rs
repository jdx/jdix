//! New entries for relative paths, as Nix 2.36.0 records them, and what is refused.

use super::kept_overrides::Repos;
use super::*;
use crate::LocalFlake;
use jdix_nix_eval::locked_inputs;
use serde_json::json;

const SUB: &str = r#"inputs.sub.url = "path:./sub";"#;

fn flake(inputs: &str) -> String {
    format!("{{ {inputs} outputs = _: {{ }}; }}")
}

fn write(root: &Path, files: &[(&str, &str)]) {
    for (name, text) in files {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

fn link(target: &str, path: std::path::PathBuf) {
    std::os::unix::fs::symlink(target, path).unwrap();
}

// Lock the flake in `dir` of `root`.
fn lock_at(
    root: &Path,
    dir: &str,
    old: Option<&str>,
    set: impl FnOnce(FlakeLocker) -> FlakeLocker,
    fake: &Fake,
) -> Result<Value, BuildError> {
    let source = LocalFlake::snapshot_at(root, dir, |_| true).unwrap();
    let text = std::fs::read_to_string(root.join(dir).join("flake.nix")).unwrap();
    let new = set(FlakeLocker::new(&text, old))
        .resolve_with_source(&source, |request| fake.send(request))?;
    // Evaluation accepts every lock that is written.
    locked_inputs::resolve(new.lock()).unwrap();
    Ok(json(new.lock()))
}

fn lock(root: &Path) -> Result<Value, BuildError> {
    lock_at(root, "", None, |locker| locker, &Fake::default())
}

fn entry<'a>(lock: &'a Value, path: &str) -> &'a Value {
    let nodes = &lock["nodes"];
    path.split('/').fold(&nodes["root"], |node, name| {
        &nodes[node["inputs"][name].as_str().unwrap()]
    })
}

fn assert_relative(lock: &Value, input: &str, path: &str, parent: &[&str]) {
    let node = entry(lock, input);
    let pin = json!({ "type": "path", "path": path });
    assert_eq!(node["original"], pin, "{input}");
    assert_eq!(node["locked"], pin, "{input}");
    assert_eq!(node["parent"], json!(parent), "{input}");
}

#[test]
fn a_relative_path_is_locked_in_the_spelling_of_nix() {
    let dir = tempfile::tempdir().unwrap();
    let leaf = flake("");
    write(
        dir.path(),
        &[
            ("sub/flake.nix", &leaf),
            ("sub/v.nix", "1"),
            ("a/flake.nix", &leaf),
        ],
    );
    for (declared, recorded) in [
        (r#".url = "path:./sub""#, "./sub"),
        (r#".url = "./sub""#, "./sub"),
        (r#".url = "path:sub""#, "sub"),
        (r#".url = "path:./sub//""#, "./sub/"),
        (r#".url = ".//sub""#, "./sub"),
        (r#".url = "./a/../sub""#, "./a/../sub"),
        (r#".url = "./sub/.""#, "./sub/."),
        (r#" = { type = "path"; path = "./sub"; }"#, "./sub"),
        (r#" = { type = "path"; path = "./sub//"; }"#, "./sub//"),
        (".url = ./sub", "sub"),
        (".url = ./a/../sub", "sub"),
        (
            r#" = { url = "path:./sub/v.nix"; flake = false; }"#,
            "./sub/v.nix",
        ),
        (
            r#" = { url = "path:./missing"; flake = false; }"#,
            "./missing",
        ),
    ] {
        write(
            dir.path(),
            &[("flake.nix", &flake(&format!("inputs.sub{declared};")))],
        );
        let new = lock(dir.path()).unwrap_or_else(|err| panic!("{declared}: {err}"));
        assert_relative(&new, "sub", recorded, &[]);
        assert_eq!(
            entry(&new, "sub").get("flake"),
            declared.contains("flake").then_some(&json!(false))
        );
    }
}

#[test]
fn a_relative_path_never_leaves_its_source() {
    let dir = tempfile::tempdir().unwrap();
    let leaf = flake("");
    let root = dir.path().join("root");
    write(
        dir.path(),
        &[
            ("out/flake.nix", &leaf),
            ("root/real/flake.nix", &leaf),
            ("root/real/d/flake.nix", &leaf),
            ("root/plain/file", ""),
            ("root/linked/file", ""),
        ],
    );
    link("../out", root.join("link-out"));
    link("real", root.join("link-in"));
    link("../../out/flake.nix", root.join("linked/flake.nix"));
    for (declared, reason) in [
        (r#".url = "path:../out""#, "leaves the source"),
        // Also not to come back.
        (r#".url = "path:../root/real""#, "leaves the source"),
        (r#".url = "path:./real/../../out""#, "leaves the source"),
        (
            r#" = { type = "path"; path = "../out"; }"#,
            "leaves the source",
        ),
        (".url = ../out", "invalid virtual source path"),
        (".url = /out", "leads out of the source"),
        (r#".url = "path:./link-out""#, "leads out of the source"),
        (r#".url = "path:./link-in""#, "is a link or below one"),
        (r#".url = "path:./link-in/d""#, "is a link or below one"),
        (r#".url = "path:./linked""#, "input 'sub'"),
        (r#".url = "path:./missing""#, "does not exist"),
        (r#".url = "path:./plain/file""#, "is not a directory"),
        (r#".url = "path:./plain""#, "input 'sub'"),
        (
            r#" = { url = "path:../out"; flake = false; }"#,
            "leaves the source",
        ),
        (
            r#" = { url = "path:./link-out"; flake = false; }"#,
            "leads out of the source",
        ),
        (
            r#" = { url = "path:./link-out/flake.nix"; flake = false; }"#,
            "leads out of the source",
        ),
        // Evaluation reads no such path from a lock.
        (r#".url = "path:./real?dir=d""#, "relative path"),
        (
            r#" = { type = "path"; path = "./real"; dir = "d"; }"#,
            "relative path",
        ),
        (r#" = { url = "path:./real"; dir = "d"; }"#, "relative path"),
    ] {
        write(
            &root,
            &[("flake.nix", &flake(&format!("inputs.sub{declared};")))],
        );
        let err = lock(&root)
            .map(|new| panic!("{declared}: {new}"))
            .unwrap_err()
            .to_string();
        assert!(err.contains(reason), "{declared}: {err}");
    }
}

// An old lock can have a reference that leaves the source. An update does not follow it.
#[test]
fn an_update_checks_the_path_that_a_lock_has() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    let sub = flake(r#"inputs.x.url = "path:../x";"#);
    write(
        dir.path(),
        &[
            ("out/flake.nix", &flake("")),
            ("root/flake.nix", &flake(SUB)),
            ("root/sub/flake.nix", &sub),
            ("root/x/flake.nix", &flake("")),
        ],
    );
    let good = lock(&root).unwrap();
    assert_relative(&good, "sub/x", "../x", &["sub"]);
    for record in ["locked", "original"] {
        let mut old = good.clone();
        old["nodes"]["x"][record]["path"] = "../../out".into();
        let new = lock_at(
            &root,
            "",
            Some(&old.to_string()),
            |locker| locker.update_inputs(["sub"]),
            &Fake::default(),
        )
        .unwrap();
        assert_eq!(new, good, "{record}");
    }
}

#[test]
fn a_flake_in_a_subdirectory_names_paths_beside_it() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        &[
            (
                "a/b/flake.nix",
                &flake(r#"inputs.l.url = "path:../../lib"; inputs.m.url = ../m;"#),
            ),
            ("lib/flake.nix", &flake(r#"inputs.m.url = "path:../a/m";"#)),
            ("a/m/flake.nix", &flake("")),
        ],
    );
    let new = lock_at(dir.path(), "a/b", None, |locker| locker, &Fake::default()).unwrap();
    assert_relative(&new, "l", "../../lib", &[]);
    assert_relative(&new, "l/m", "../a/m", &["l"]);
    assert_relative(&new, "m", "../m", &[]);
}

// `dep` has its own `sub`, and `sub` has `b`.
fn serve_dep(fake: &mut Fake, files: &[(&str, &str)]) {
    let files: Vec<_> = files.iter().map(|(name, text)| (*name, *text)).collect();
    let (tarball, _) = relative_parents::nested_tarball(&files);
    let url = format!("https://github.com/o/dep/archive/{REV_A}.tar.gz");
    fake.bodies.insert(url, tarball);
}

fn dep() -> String {
    format!(r#"inputs.dep.url = "github:o/dep/{REV_A}";"#)
}

#[test]
fn the_parent_is_the_flake_that_names_the_path() {
    let mut fake = Fake::default();
    let sub = flake(r#"inputs.b.url = "path:../b"; inputs.x.url = "path:../b";"#);
    serve_dep(
        &mut fake,
        &[
            ("flake.nix", &flake(SUB)),
            ("sub/flake.nix", &sub),
            ("b/flake.nix", &flake("")),
        ],
    );
    let dir = tempfile::tempdir().unwrap();
    // The root's own `own` replaces an input of the downloaded `dep/sub`.
    let more = format!(
        r#"{} inputs.dep.inputs.sub.inputs.x.url = "path:./own";"#,
        dep()
    );
    write(
        dir.path(),
        &[
            ("flake.nix", &flake(&more)),
            ("own/flake.nix", &flake(r#"inputs.c.url = "path:./c";"#)),
            ("own/c/flake.nix", &flake("")),
        ],
    );
    let new = lock_at(dir.path(), "", None, |locker| locker, &fake).unwrap();
    assert_relative(&new, "dep/sub", "./sub", &["dep"]);
    assert_relative(&new, "dep/sub/b", "../b", &["dep", "sub"]);
    assert_relative(&new, "dep/sub/x", "./own", &[]);
    assert_relative(&new, "dep/sub/x/c", "./c", &["dep", "sub", "x"]);
}

#[test]
fn a_downloaded_flake_names_only_paths_in_its_own_source() {
    let dir = tempfile::tempdir().unwrap();
    let local = GitRepo::new();
    local.commit(&[("flake.nix", LEAF)], TIME);
    let names_local = flake(&format!(
        r#"inputs.l.url = "git+file://{}";"#,
        local.path().display()
    ));
    write(
        dir.path(),
        &[
            ("flake.nix", &flake(&dep())),
            ("sub/flake.nix", &flake("")),
            ("out/flake.nix", &flake("")),
        ],
    );
    let own = "only your own flakes can name local paths";
    for (inputs, sub, reason) in [
        (
            r#"inputs.sub.url = "path:../out";"#,
            "",
            "leaves the source",
        ),
        (
            r#"inputs.sub = { url = "path:../out"; flake = false; };"#,
            "",
            "leaves the source",
        ),
        (
            "inputs.sub.url = ../out;",
            "",
            "invalid virtual source path",
        ),
        // The root has this directory, but `dep` does not.
        (r#"inputs.sub.url = "path:./out";"#, "", "does not exist"),
        (SUB, names_local.as_str(), own),
    ] {
        let mut fake = Fake::default();
        let sub = if sub.is_empty() {
            flake("")
        } else {
            sub.to_owned()
        };
        serve_dep(
            &mut fake,
            &[("flake.nix", &flake(inputs)), ("sub/flake.nix", &sub)],
        );
        let err = lock_at(dir.path(), "", None, |locker| locker, &fake)
            .map(|new| panic!("{inputs}: {new}"))
            .unwrap_err()
            .to_string();
        assert!(err.contains(reason), "{inputs}: {err}");
    }
    // The same for a root that was downloaded.
    write(
        dir.path(),
        &[("flake.nix", &flake(SUB)), ("sub/flake.nix", &names_local)],
    );
    let set = |locker: FlakeLocker| locker.downloaded_root();
    let err = lock_at(dir.path(), "", None, set, &Fake::default()).unwrap_err();
    assert!(err.to_string().contains(own), "{err}");
    let user = lock(dir.path()).unwrap();
    assert_eq!(entry(&user, "sub/l")["locked"]["type"], "git");
}

#[test]
fn an_update_below_a_relative_flake_reads_it_again() {
    let mut repos = Repos::new();
    let (x, y) = (repos.input("x", "x"), repos.input("y", "y"));
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        &[("flake.nix", &flake(SUB)), ("sub/flake.nix", &flake(&x))],
    );
    let first = lock(dir.path()).unwrap();
    let pin = entry(&first, "sub/x")["locked"].clone();
    repos.commit("x", "");
    write(dir.path(), &[("sub/flake.nix", &flake(&(x + &y)))]);
    let old = first.to_string();
    let run = |set: fn(FlakeLocker) -> FlakeLocker| {
        lock_at(dir.path(), "", Some(&old), set, &Fake::default()).unwrap()
    };
    // As in Nix, a plain lock does not look into an unchanged input.
    assert_eq!(run(|locker| locker), first);
    // The new input is added, and the other one keeps its pin.
    let new = run(|locker| locker.update_inputs(["sub/y"]));
    assert_eq!(entry(&new, "sub/x")["locked"], pin);
    assert_eq!(entry(&new, "sub/y")["locked"]["type"], "git");
    let new = run(|locker| locker.update_inputs(["sub/x"]));
    assert_ne!(entry(&new, "sub/x")["locked"], pin);
    let new = run(|locker| locker.update_inputs(["sub"]));
    assert_ne!(entry(&new, "sub/x")["locked"], pin);
}

/// A flake at an absolute path keeps its hash until it is updated itself, so nothing
/// below it may come from files that changed since. Nix 2.36.0 reads the copy in its
/// store, and refuses as well if it has none.
#[test]
fn a_changed_local_flake_is_updated_before_what_is_below_it() {
    let (dir, local) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let at = |name: &str| {
        let path = local.path().canonicalize().unwrap().join(name);
        format!("path:{}", path.display())
    };
    let input = |name: &str, to: &str| flake(&format!(r#"inputs.{name}.url = "{}";"#, at(to)));
    let files = [
        ("l/flake.nix", flake(SUB)),
        ("l/sub/flake.nix", input("x", "x")),
        ("x/flake.nix", flake("")),
        ("z/flake.nix", flake("")),
    ];
    write(local.path(), &files.each_ref().map(|(a, b)| (*a, &**b)));
    write(dir.path(), &[("flake.nix", &input("l", "l"))]);
    let update = |old: Option<&Value>, name: &str| {
        let old = old.map(Value::to_string);
        let source = LocalFlake::snapshot(dir.path(), |_| true).unwrap();
        let mut locker = FlakeLocker::new(&input("l", "l"), old.as_deref());
        if !name.is_empty() {
            locker = locker.update_inputs([name]);
        }
        let new = locker.resolve_with_source(&source, |request| Fake::default().send(request))?;
        Ok::<_, BuildError>(json(new.lock()))
    };
    let old = update(None, "").unwrap();
    for name in ["l", "l/sub", "l/sub/x"] {
        assert_eq!(update(Some(&old), name).unwrap(), old, "{name}");
    }
    // Another spelling of the hash is the same hash.
    let mut spelled = old.clone();
    let hash = &mut spelled["nodes"]["l"]["locked"]["narHash"];
    *hash = hash.as_str().unwrap().trim_end_matches('=').into();
    let new = update(Some(&spelled), "l/sub").unwrap();
    assert_eq!(entry(&new, "l/sub/x"), entry(&old, "l/sub/x"));

    let changes = [
        input("x", "z"),
        flake(""),
        flake(&format!(
            r#"inputs.x.url = "{}"; inputs.y.url = "{}";"#,
            at("x"),
            at("z")
        )),
    ];
    for changed in changes {
        write(local.path(), &[("l/sub/flake.nix", &changed)]);
        // The recorded reference is enough to update the last one.
        assert_eq!(update(Some(&old), "l/sub/x").unwrap(), old);
        let error = update(Some(&old), "l/sub").unwrap_err().to_string();
        assert!(error.contains("input 'l': 'path:/"), "{error}");
        assert!(error.contains("NAR hash mismatch"), "{error}");
        assert!(error.ends_with("update 'l' itself"), "{error}");
        let new = update(Some(&old), "l").unwrap();
        assert_ne!(entry(&new, "l")["locked"], entry(&old, "l")["locked"]);
        assert_eq!(new, update(None, "").unwrap());
        assert_eq!(new, update(Some(&new), "l/sub").unwrap());
    }
}

#[test]
fn a_missing_parent_is_added() {
    let mut repos = Repos::new();
    let dir = tempfile::tempdir().unwrap();
    let x = repos.input("x", "x");
    write(
        dir.path(),
        &[("flake.nix", &flake(SUB)), ("sub/flake.nix", &flake(&x))],
    );
    let good = lock(dir.path()).unwrap();
    let mut old = good.clone();
    old["nodes"]["sub"]
        .as_object_mut()
        .unwrap()
        .remove("parent");
    repos.commit("x", "");
    let new = lock_at(
        dir.path(),
        "",
        Some(&old.to_string()),
        |locker| locker,
        &Fake::default(),
    );
    assert_eq!(new.unwrap(), good);
}

// Nix 2.36.0 adds each of them too.
#[test]
fn a_missing_parent_is_added_below_a_kept_flake() {
    let mut fake = Fake::default();
    serve_dep(
        &mut fake,
        &[
            ("flake.nix", &flake(SUB)),
            ("sub/flake.nix", &flake(r#"inputs.b.url = "path:../b";"#)),
            ("b/flake.nix", &flake("")),
        ],
    );
    let dir = tempfile::tempdir().unwrap();
    // Both paths to `dep` can lead to one entry.
    let more = format!(
        r#"{SUB} {} inputs.two.url = "github:o/dep/{REV_A}";"#,
        dep()
    );
    write(
        dir.path(),
        &[
            ("flake.nix", &flake(&more)),
            ("sub/flake.nix", &flake(r#"inputs.l.url = "path:../l";"#)),
            ("l/flake.nix", &flake("")),
        ],
    );
    let good = lock_at(dir.path(), "", None, |locker| locker, &fake).unwrap();
    let mut old = good.clone();
    for (_, node) in old["nodes"].as_object_mut().unwrap() {
        node.as_object_mut().unwrap().remove("parent");
    }
    let new = lock_at(
        dir.path(),
        "",
        Some(&old.to_string()),
        |locker| locker,
        &Fake::default(),
    )
    .unwrap();
    assert_eq!(new, good);
    assert_relative(&new, "sub/l", "../l", &["sub"]);
    assert_relative(&new, "dep/sub/b", "../b", &["dep", "sub"]);
    assert_relative(&new, "two/sub/b", "../b", &["two", "sub"]);
}

// An entry whose reference is not local is not read from a local path.
#[test]
fn a_local_path_that_the_reference_does_not_name_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let local = GitRepo::new();
    local.commit(&[("flake.nix", LEAF)], TIME);
    let named = format!("git+file://{}", local.path().display());
    let root = format!(
        r#"{} inputs.l.url = "{named}"; inputs.y.url = "github:o/y/{REV_B}";"#,
        dep()
    );
    write(dir.path(), &[("flake.nix", &flake(&root))]);
    let mut fake = Fake::default();
    let x = flake(&format!(r#"inputs.x.url = "github:o/y/{REV_B}";"#));
    serve_dep(&mut fake, &[("flake.nix", &x)]);
    fake.github("o", "y", REV_B, &[("flake.nix", LEAF)]);
    let mut old = lock_at(dir.path(), "", None, |locker| locker, &fake).unwrap();
    old["nodes"]["dep"]["locked"] = old["nodes"]["l"]["locked"].clone();
    old["nodes"]["sub"] = json!({
        "original": { "type": "path", "path": "./sub" },
        "locked": { "type": "path", "path": "./sub" },
        "parent": [],
    });
    // Both lead out of `dep`, whose flake then has to be read.
    for edge in [json!(["y"]), json!("sub")] {
        old["nodes"]["dep"]["inputs"]["x"] = edge;
        let run = |set: fn(FlakeLocker) -> FlakeLocker| {
            lock_at(dir.path(), "", Some(&old.to_string()), set, &fake)
        };
        let err = run(|locker| locker).unwrap_err().to_string();
        assert!(
            err.contains("input 'dep': flake.lock has the local path")
                && err.contains("update 'dep'")
                && err.contains("--override-input dep REFERENCE"),
            "{err}"
        );
        let new = run(|locker| locker.update_inputs(["dep"])).unwrap();
        assert_eq!(entry(&new, "dep")["locked"]["type"], "github");
        // The other way out that the error names.
        let new = lock_at(
            dir.path(),
            "",
            Some(&old.to_string()),
            |locker| locker.override_input("dep", &named),
            &fake,
        )
        .unwrap();
        assert_eq!(entry(&new, "dep")["locked"], old["nodes"]["l"]["locked"]);
    }
}

// The lock of `dep` has an entry with the same path and `parent` for its own `sub`.
// Nix 2.36.0 takes the inputs of that one for the root's `sub`.
#[test]
fn an_entry_for_another_place_is_not_used() {
    let repos = Repos::new();
    let (x, y) = (repos.input("x", "x"), repos.input("y", "y"));
    let mut fake = Fake::default();
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        &[("flake.nix", &flake(SUB)), ("sub/flake.nix", &flake(&x))],
    );
    let own = lock(dir.path()).unwrap().to_string();
    serve_dep(
        &mut fake,
        &[
            ("flake.nix", &flake(SUB)),
            ("sub/flake.nix", &flake(&x)),
            ("flake.lock", &own),
        ],
    );
    let more = format!(r#"{} inputs.dep.inputs.sub.url = "path:./sub";"#, dep());
    write(
        dir.path(),
        &[("flake.nix", &flake(&more)), ("sub/flake.nix", &flake(&y))],
    );
    let new = lock_at(dir.path(), "", None, |locker| locker, &fake).unwrap();
    assert_relative(&new, "dep/sub", "./sub", &[]);
    let inputs = entry(&new, "dep/sub")["inputs"].as_object().unwrap();
    assert_eq!(inputs.keys().collect::<Vec<_>>(), ["y"]);
}

#[test]
fn a_new_relative_path_needs_the_source_of_its_flake() {
    let err = FlakeLocker::new(&flake(SUB), None).resolve(offline);
    let err = err.unwrap_err().to_string();
    assert!(err.contains("which cannot be read here"), "{err}");
}
