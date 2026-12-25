//! Which local paths an update accepts from flakes at relative paths. Nix writes
//! such locks; the locker only keeps their relative entries.

use super::*;
use crate::LocalFlake;
use serde_json::json;

const REFUSED: &str = "cannot update the local path";

fn write(root: &Path, files: &[(&str, &str)]) {
    for (name, text) in files {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

fn flake(inputs: &str) -> String {
    format!("{{ {inputs} outputs = _: {{ }}; }}")
}

fn relative(name: &str, path: &str) -> String {
    format!(r#"inputs.{name} = {{ type = "path"; path = "{path}"; }};"#)
}

fn relative_node(path: &str, parent: &[&str]) -> Value {
    let pin = json!({ "type": "path", "path": path });
    json!({ "original": pin, "locked": pin, "parent": parent })
}

// `dep` is a downloaded flake with the input `lib`, for which some flake names
// the local repository `lib`.
struct Setup {
    lib: GitRepo,
    dep: String,
    fake: Fake,
    // The nodes of `dep` and `lib`.
    nodes: Value,
    next: String,
}

impl Setup {
    fn new() -> Self {
        let lib = GitRepo::new();
        lib.commit(&[("flake.nix", LEAF)], TIME);
        let dep = format!("github:o/dep/{REV_A}");
        let mut fake = Fake::default();
        let own = flake(&format!(r#"inputs.lib.url = "github:o/lib/{REV_C}";"#));
        fake.github("o", "dep", REV_A, &[("flake.nix", own.as_bytes())]);
        let mut setup = Self {
            lib,
            dep,
            fake,
            nodes: Value::Null,
            next: String::new(),
        };
        let old = FlakeLocker::new(&setup.naming(), None)
            .resolve(|request| setup.fake.send(request))
            .unwrap();
        let mut lock: Value = serde_json::from_str(old.lock()).unwrap();
        setup.nodes = lock["nodes"].take();
        setup.nodes.as_object_mut().unwrap().remove("root");
        setup.next = setup
            .lib
            .commit(&[("flake.nix", LEAF), ("n", b"")], TIME + 1);
        setup
    }

    fn lib_url(&self) -> String {
        format!("git+file://{}", self.lib.path().display())
    }

    // A flake that has `dep`, and names `lib` for it.
    fn naming(&self) -> String {
        self.plain(&format!(
            r#"inputs.dep.inputs.lib.url = "{}";"#,
            self.lib_url()
        ))
    }

    fn plain(&self, more: &str) -> String {
        flake(&format!(r#"inputs.dep.url = "{}"; {more}"#, self.dep))
    }

    // A lock with `dep` and `lib` beside `nodes`. Each edge is a node, an input
    // name and the node that it leads to.
    fn lock(&self, nodes: Value, edges: &[(&str, &str, &str)]) -> String {
        let mut all = self.nodes.clone();
        all["root"] = json!({});
        for (name, node) in nodes.as_object().unwrap() {
            all[name] = node.clone();
        }
        for (from, name, to) in edges {
            all[*from]["inputs"][*name] = (*to).into();
        }
        json!({ "nodes": all, "root": "root", "version": 7 }).to_string()
    }

    fn update(
        &self,
        root: &LocalFlake,
        lock: &str,
        input: &str,
    ) -> Result<LockOutcome, BuildError> {
        self.locker(root, lock, input)
            .resolve_with_source(root, |request| self.fake.send(request))
    }

    fn locker(&self, root: &LocalFlake, lock: &str, input: &str) -> FlakeLocker {
        let source = root.source().unwrap();
        let file = match root.flake_dir() {
            "" => "flake.nix".to_owned(),
            dir => format!("{dir}/flake.nix"),
        };
        let text = std::str::from_utf8(source.file(&file).unwrap()).unwrap();
        FlakeLocker::new(text, Some(lock)).update_inputs([input])
    }

    // The update succeeds and changes nothing but `lib`.
    fn assert_updates(&self, root: &LocalFlake, lock: &str, input: &str) {
        let new = self
            .update(root, lock, input)
            .unwrap_or_else(|err| panic!("{input}: {err}"));
        let changed: Vec<_> = new
            .changes()
            .iter()
            .map(|change| match change {
                LockChange::Updated { input, .. } => input.as_str(),
                other => panic!("{other}"),
            })
            .collect();
        assert_eq!(changed, [input]);
        assert!(new.lock().contains(&self.next), "{}", new.lock());
    }

    fn assert_fails(&self, root: &LocalFlake, lock: &str, input: &str, reason: &str) {
        let err = self.update(root, lock, input).unwrap_err().to_string();
        assert!(err.contains(reason), "{err}");
    }

    fn assert_refused(&self, root: &LocalFlake, lock: &str, input: &str) {
        let err = self.update(root, lock, input).unwrap_err().to_string();
        assert!(
            err.contains(&format!("input '{input}': {REFUSED}")),
            "{err}"
        );
    }
}

fn snapshot(root: &Path) -> LocalFlake {
    LocalFlake::snapshot(root, |_| true).unwrap()
}

// The user's root flake with the relative flake `sub`, which names `lib`.
fn sub_layout(setup: &Setup) -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        &[
            ("flake.nix", &flake(&relative("sub", "./sub"))),
            ("sub/flake.nix", &setup.naming()),
        ],
    );
    let lock = setup.lock(
        json!({ "sub": relative_node("./sub", &[]) }),
        &[("root", "sub", "sub"), ("sub", "dep", "dep")],
    );
    (dir, lock)
}

#[test]
fn an_update_accepts_what_a_relative_flake_of_the_user_names() {
    let setup = Setup::new();
    let (dir, lock) = sub_layout(&setup);
    let root = snapshot(dir.path());
    setup.assert_updates(&root, &lock, "sub/dep/lib");

    // Without the source, the locker cannot know. Other updates do not need it.
    let locker = setup.locker(&root, &lock, "sub/dep/lib");
    let err = locker.resolve(offline).unwrap_err().to_string();
    assert!(err.contains(REFUSED), "{err}");
    let kept = setup.update(&root, &lock, "none").unwrap();
    assert!(kept.changes().is_empty());

    // The option and the root's own override decide alone, whatever `sub` names.
    write(dir.path(), &[("sub/flake.nix", &setup.plain(""))]);
    let root = snapshot(dir.path());
    setup.assert_refused(&root, &lock, "sub/dep/lib");
    let new = setup
        .locker(&root, &lock, "sub/dep/lib")
        .override_input("sub/dep/lib", &setup.lib_url())
        .resolve_with_source(&root, offline)
        .unwrap();
    assert!(new.lock().contains(&setup.next));
    let more = format!(
        r#"{} inputs.sub.inputs.dep.inputs.lib.url = "{}";"#,
        relative("sub", "./sub"),
        setup.lib_url()
    );
    write(dir.path(), &[("flake.nix", &flake(&more))]);
    setup.assert_updates(&snapshot(dir.path()), &lock, "sub/dep/lib");
}

#[test]
fn an_update_reads_relative_flakes_in_relative_flakes() {
    let setup = Setup::new();
    // Each spelling, and the path that Nix records for it.
    for (declared, recorded) in [
        (r#"inputs.b.url = "path:./b";"#, "./b"),
        (r#"inputs.b.url = "path:b";"#, "b"),
        (r#"inputs.b.url = "./b//";"#, "./b/"),
        (r#"inputs.b.url = "../a/b";"#, "../a/b"),
        (r#"inputs.b = { type = "path"; path = "./b"; };"#, "./b"),
        ("inputs.b.url = ./b;", "b"),
        ("inputs.b.url = ./x/../b;", "b"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            &[
                ("flake.nix", &flake(&relative("a", "./a"))),
                ("a/flake.nix", &flake(declared)),
                ("a/b/flake.nix", &setup.naming()),
            ],
        );
        let lock = setup.lock(
            json!({ "a": relative_node("./a", &[]), "b": relative_node(recorded, &["a"]) }),
            &[("root", "a", "a"), ("a", "b", "b"), ("b", "dep", "dep")],
        );
        setup.assert_updates(&snapshot(dir.path()), &lock, "a/b/dep/lib");
    }
}

// A literal that starts above the flake that has it.
#[test]
fn an_update_reads_a_relative_flake_that_a_climbing_literal_names() {
    let setup = Setup::new();
    let dir = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink("b", dir.path().join("link")).unwrap();
    for (literal, recorded, parent, updates) in [
        ("../b", "../b", &["a"][..], true),
        ("../a/../b", "../b", &["a"], true),
        // The declaration says which flake it is, whatever the lock has.
        ("../b", "../b", &[], true),
        ("../b", "../b", &["b"], true),
        // No such directory, a link and out of the source.
        ("../none", "../none", &["a"], false),
        ("../link", "../link", &["a"], false),
        ("../../b", "../../b", &["a"], false),
    ] {
        write(
            dir.path(),
            &[
                ("flake.nix", &flake(&relative("a", "./a"))),
                ("a/flake.nix", &flake(&format!("inputs.b.url = {literal};"))),
                ("b/flake.nix", &setup.naming()),
                ("c/flake.nix", &setup.naming()),
            ],
        );
        let lock = setup.lock(
            json!({ "a": relative_node("./a", &[]), "b": relative_node(recorded, parent) }),
            &[("root", "a", "a"), ("a", "b", "b"), ("b", "dep", "dep")],
        );
        let root = snapshot(dir.path());
        if updates {
            setup.assert_updates(&root, &lock, "a/b/dep/lib");
        } else {
            setup.assert_fails(&root, &lock, "a/b/dep/lib", "input 'a");
        }
    }
    // The same in a downloaded flake.
    let mut dep = setup.nodes["dep"].clone();
    dep["inputs"] = json!({ "a": "a" });
    for parent in [&["dep"][..], &[]] {
        let below: Vec<_> = parent.iter().copied().chain(["a"]).collect();
        let lock = setup.lock(
            json!({
                "mid": dep,
                "a": relative_node("./a", parent),
                "b": relative_node("../b", &below),
            }),
            &[("root", "dep", "mid"), ("a", "b", "b"), ("b", "dep", "dep")],
        );
        write(
            dir.path(),
            &[
                ("flake.nix", &setup.plain("")),
                ("a/flake.nix", &flake("inputs.b.url = ../b;")),
            ],
        );
        setup.assert_refused(&snapshot(dir.path()), &lock, "dep/a/b/dep/lib");
    }
}

// A downloaded flake overrides an input of the user's relative flake `s`, so only
// what `s` names tells whose the input is.
#[test]
fn a_path_literal_names_only_its_own_path() {
    let setup = Setup::new();
    let dir = tempfile::tempdir().unwrap();
    let top = setup.plain(r#"inputs.dep.inputs.s = { type = "path"; path = "./s"; };"#);
    write(
        dir.path(),
        &[
            ("flake.nix", &top),
            ("s/b/flake.nix", &setup.naming()),
            ("s/c/flake.nix", &setup.naming()),
        ],
    );
    let mut mid = setup.nodes["dep"].clone();
    mid["inputs"] = json!({ "s": "s" });
    let lock = |path| {
        setup.lock(
            json!({
                "mid": mid,
                "s": relative_node("./s", &[]),
                "b": relative_node(path, &["dep", "s"]),
            }),
            &[("root", "dep", "mid"), ("s", "b", "b"), ("b", "dep", "dep")],
        )
    };
    for declared in ["inputs.b.url = ./b;", "inputs.b.url = ../s/b;"] {
        write(dir.path(), &[("s/flake.nix", &flake(declared))]);
        setup.assert_updates(&snapshot(dir.path()), &lock("b"), "dep/s/b/dep/lib");
    }
    // The user's flake decides, so an entry that it doesn't name is replaced.
    for (declared, path, name) in [
        ("inputs.b.url = ./b;", "c", "b"),
        ("inputs.c.url = ./b;", "b", "c"),
    ] {
        write(dir.path(), &[("s/flake.nix", &flake(declared))]);
        let root = snapshot(dir.path());
        let new = setup.update(&root, &lock(path), "dep/s/b/dep/lib").unwrap();
        let nodes = &json(new.lock())["nodes"];
        let inputs = nodes["s"]["inputs"].as_object().unwrap();
        assert_eq!(inputs.keys().collect::<Vec<_>>(), [name], "{declared}");
        let node = &nodes[inputs[name].as_str().unwrap()];
        assert_eq!(node["original"]["path"], "b");
        assert_eq!(node["parent"], json!(["dep", "s"]));
    }
}

#[test]
fn an_update_reads_relative_flakes_beside_a_flake_in_a_subdirectory() {
    let setup = Setup::new();
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        &[
            ("flakes/top/flake.nix", &flake(&relative("sub", "../sub"))),
            ("flakes/sub/flake.nix", &setup.naming()),
        ],
    );
    let lock = setup.lock(
        json!({ "sub": relative_node("../sub", &[]) }),
        &[("root", "sub", "sub"), ("sub", "dep", "dep")],
    );
    let root = LocalFlake::snapshot_at(dir.path(), "flakes/top", |_| true).unwrap();
    setup.assert_updates(&root, &lock, "sub/dep/lib");
}

// The user's root names `mine` by an absolute path, and `mine` has `sub`.
#[test]
fn an_update_reads_relative_flakes_in_another_local_flake() {
    let setup = Setup::new();
    for in_dir in [false, true] {
        let (top, sub) = if in_dir {
            ("top/flake.nix", "../sub")
        } else {
            ("flake.nix", "./sub")
        };
        let files = [
            (top, flake(&relative("sub", sub))),
            ("sub/flake.nix", setup.naming()),
        ];
        let files: Vec<_> = files.iter().map(|(n, t)| (*n, t.as_str())).collect();
        let repo = GitRepo::new();
        let bytes: Vec<_> = files.iter().map(|(n, t)| (*n, t.as_bytes())).collect();
        let rev = repo.commit(&bytes, TIME);
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &files);
        let query = if in_dir { "?dir=top" } else { "" };
        let urls = [
            format!("git+file://{}{query}", repo.path().display()),
            format!(
                "path:{}{query}",
                dir.path().canonicalize().unwrap().display()
            ),
        ];
        for url in urls {
            let text = flake(&format!(r#"inputs.mine.url = "{url}";"#));
            // Lock `mine` alone, as if it had no inputs.
            let original = reference::parse(&url).unwrap();
            let limits = TarballLimits {
                nar_bytes: 1 << 20,
                entries: 100,
            };
            let source = resolve_source(
                &mut |r: &Request<'_>| offline(r),
                &original,
                limits,
                None,
                "mine",
            )
            .unwrap();
            let mine = json!({ "original": original, "locked": source.locked });
            let root = tempfile::tempdir().unwrap();
            write(root.path(), &[("flake.nix", &text)]);
            let root = snapshot(root.path());
            // Nix records `mine`. The locker copies the lock of `mine` as it is.
            for parent in [&["mine"][..], &[]] {
                let lock = setup.lock(
                    json!({ "mine": mine, "sub": relative_node(sub, parent) }),
                    &[
                        ("root", "mine", "mine"),
                        ("mine", "sub", "sub"),
                        ("sub", "dep", "dep"),
                    ],
                );
                setup.assert_updates(&root, &lock, "mine/sub/dep/lib");
                // The locker reads `mine` itself, so it does not need the root.
                setup
                    .locker(&root, &lock, "mine/sub/dep/lib")
                    .resolve(offline)
                    .unwrap();
            }
            let lock = setup.lock(
                json!({ "mine": mine, "sub": relative_node(sub, &["mine"]) }),
                &[
                    ("root", "mine", "mine"),
                    ("mine", "sub", "sub"),
                    ("sub", "dep", "dep"),
                ],
            );
            // The contents must match the lock.
            if url.starts_with("git") {
                let mut lock: Value = serde_json::from_str(&lock).unwrap();
                lock["nodes"]["mine"]["locked"]["narHash"] =
                    format!("sha256-{}=", "A".repeat(43)).into();
                let err = setup
                    .update(&root, &lock.to_string(), "mine/sub/dep/lib")
                    .unwrap_err()
                    .to_string();
                assert!(err.contains("hash mismatch"), "{err}");
            }
        }
        // The locked commit counts, not the current one.
        let url = format!("git+file://{}{query}", repo.path().display());
        let emptied: Vec<_> = files.iter().map(|(n, _)| (*n, LEAF)).collect();
        repo.commit(&emptied, TIME + 1);
        let limits = TarballLimits {
            nar_bytes: 1 << 20,
            entries: 100,
        };
        let mut original = reference::parse(&url).unwrap();
        let locked = |original: &Attrs| {
            resolve_source(
                &mut |r: &Request<'_>| offline(r),
                original,
                limits,
                None,
                "mine",
            )
            .unwrap()
            .locked
        };
        let new = locked(&original);
        original.insert("rev".into(), rev.into());
        let old = locked(&original);
        original.remove("rev");
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            &[(
                "flake.nix",
                &flake(&format!(r#"inputs.mine.url = "{url}";"#)),
            )],
        );
        for (locked, updates) in [(old, true), (new, false)] {
            let lock = setup.lock(
                json!({
                    "mine": { "original": original, "locked": locked },
                    "sub": relative_node(sub, &["mine"]),
                }),
                &[
                    ("root", "mine", "mine"),
                    ("mine", "sub", "sub"),
                    ("sub", "dep", "dep"),
                ],
            );
            let root = snapshot(dir.path());
            if updates {
                setup.assert_updates(&root, &lock, "mine/sub/dep/lib");
            } else {
                setup.assert_refused(&root, &lock, "mine/sub/dep/lib");
            }
        }
    }
}

// The root gives a downloaded flake a relative flake of its own as an input.
#[test]
fn an_update_reads_a_relative_flake_that_overrides_a_downloaded_one() {
    let mut setup = Setup::new();
    let dir = tempfile::tempdir().unwrap();
    let top = flake(&format!(
        r#"inputs.mid.url = "github:o/mid/{REV_B}";
           inputs.mid.inputs.s = {{ type = "path"; path = "./s"; }};"#
    ));
    write(
        dir.path(),
        &[("flake.nix", &top), ("s/flake.nix", &setup.naming())],
    );
    // The same files as `dep`.
    let dep = format!("https://github.com/o/dep/archive/{REV_A}.tar.gz");
    let files = setup.fake.bodies[&dep].clone();
    let url = format!("https://github.com/o/mid/archive/{REV_B}.tar.gz");
    setup.fake.bodies.insert(url, files);
    let mut mid = setup.nodes["dep"].clone();
    for part in ["original", "locked"] {
        mid[part]["repo"] = "mid".into();
        mid[part]["rev"] = REV_B.into();
    }
    mid["inputs"] = json!({ "s": "s" });
    let lock = |parent: &[&str]| {
        setup.lock(
            json!({ "mid": mid, "s": relative_node("./s", parent) }),
            &[("root", "mid", "mid"), ("s", "dep", "dep")],
        )
    };
    setup.assert_updates(&snapshot(dir.path()), &lock(&[]), "mid/s/dep/lib");
    // The lock says that `s` is part of `mid`, but the root names it.
    let new = setup
        .update(&snapshot(dir.path()), &lock(&["mid"]), "mid/s/dep/lib")
        .unwrap();
    assert_eq!(json(new.lock())["nodes"]["s"], {
        let mut s = relative_node("./s", &[]);
        s["inputs"] = json!({ "dep": "dep" });
        s
    });
    // Only `mid` can have named `s`, although the user has such a directory.
    let top = flake(&format!(r#"inputs.mid.url = "github:o/mid/{REV_B}";"#));
    write(dir.path(), &[("flake.nix", &top)]);
    for parent in [&[][..], &["mid"]] {
        setup.assert_refused(&snapshot(dir.path()), &lock(parent), "mid/s/dep/lib");
    }
}

// Only the flake at the place that the reference names is the user's own.
#[test]
fn an_update_does_not_take_names_from_another_place_than_the_reference_names() {
    let setup = Setup::new();
    let repo = |text: &str| {
        let repo = GitRepo::new();
        repo.commit(&[("flake.nix", text.as_bytes())], TIME);
        let url = format!("git+file://{}", repo.path().display());
        let root = flake(&format!(r#"inputs.mine.url = "{url}";"#));
        let lock = FlakeLocker::new(&root, None)
            .resolve(|request| setup.fake.send(request))
            .unwrap();
        let mine = json(lock.lock())["nodes"]["mine"].take();
        (repo, root, mine)
    };
    let (_named, root, named) = repo(&flake(""));
    let (_other, _, other) = repo(&setup.naming());
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), &[("flake.nix", &root)]);
    let mut mine = other;
    mine["original"] = named["original"].clone();
    let lock = setup.lock(
        json!({ "mine": mine }),
        &[("root", "mine", "mine"), ("mine", "dep", "dep")],
    );
    setup.assert_refused(&snapshot(dir.path()), &lock, "mine/dep/lib");
}

#[test]
fn an_update_refuses_what_no_relative_flake_of_the_user_names() {
    let setup = Setup::new();
    let (dir, lock) = sub_layout(&setup);
    let other = GitRepo::new();
    other.commit(&[("flake.nix", LEAF)], TIME);
    let other = format!("git+file://{}", other.path().display());
    let url = setup.lib_url();
    for sub in [
        setup.plain(""),
        // The same path for another input.
        setup.plain(&format!(
            r#"inputs.dep.inputs.x.url = "{url}"; inputs.lib.url = "{url}";"#
        )),
    ] {
        write(dir.path(), &[("sub/flake.nix", &sub)]);
        setup.assert_refused(&snapshot(dir.path()), &lock, "sub/dep/lib");
    }
    // A path that it names for its own input, which `dep` follows.
    let own = format!(r#"inputs.lib.url = "{url}"; inputs.dep.inputs.lib.follows = "lib";"#);
    write(dir.path(), &[("sub/flake.nix", &setup.plain(&own))]);
    let new = setup
        .update(&snapshot(dir.path()), &lock, "sub/dep/lib")
        .unwrap();
    let nodes = &json(new.lock())["nodes"];
    assert_eq!(nodes["dep"]["inputs"]["lib"], json!(["sub", "lib"]));
    // Another path is the new one.
    let own = format!(r#"inputs.dep.inputs.lib.url = "{other}";"#);
    write(dir.path(), &[("sub/flake.nix", &setup.plain(&own))]);
    let new = setup
        .update(&snapshot(dir.path()), &lock, "sub/dep/lib")
        .unwrap();
    let lib = &json(new.lock())["nodes"]["lib"]["original"]["url"];
    assert_eq!(*lib, other["git+".len()..]);
    // Too large to read, and gone.
    let sub = format!("{}#{}", setup.naming(), "x".repeat(MAX_FLAKE_NIX));
    write(dir.path(), &[("sub/flake.nix", &sub)]);
    let root = snapshot(dir.path());
    setup.assert_fails(&root, &lock, "sub/dep/lib", "input 'sub': ");
    std::fs::remove_dir_all(dir.path().join("sub")).unwrap();
    let root = snapshot(dir.path());
    setup.assert_fails(&root, &lock, "sub/dep/lib", "input 'sub': ");
}

#[test]
fn a_relative_flake_cannot_leave_the_source_or_go_through_a_link() {
    let setup = Setup::new();
    let base = tempfile::tempdir().unwrap();
    write(
        base.path(),
        &[
            ("outside/flake.nix", &setup.naming()),
            ("root/real/flake.nix", &setup.naming()),
            ("root/real/in/flake.nix", &setup.naming()),
        ],
    );
    let root = base.path().join("root");
    std::os::unix::fs::symlink(base.path().join("outside"), root.join("absolute")).unwrap();
    std::os::unix::fs::symlink("../outside", root.join("climbing")).unwrap();
    std::os::unix::fs::symlink("real", root.join("link")).unwrap();
    std::fs::create_dir(root.join("file")).unwrap();
    std::os::unix::fs::symlink("../../outside/flake.nix", root.join("file/flake.nix")).unwrap();
    for (path, updates) in [
        ("./real", true),
        ("./real/in/..", true),
        ("../outside", false),
        ("./real/../../root/real", false),
        ("./absolute", false),
        ("./climbing", false),
        ("./link", false),
        ("./link/in", false),
        ("./file", false),
        ("./none", false),
    ] {
        write(&root, &[("flake.nix", &flake(&relative("sub", path)))]);
        let lock = setup.lock(
            json!({ "sub": relative_node(path, &[]) }),
            &[("root", "sub", "sub"), ("sub", "dep", "dep")],
        );
        if updates {
            setup.assert_updates(&snapshot(&root), &lock, "sub/dep/lib");
        } else {
            let root = snapshot(&root);
            setup.assert_fails(&root, &lock, "sub/dep/lib", "input 'sub': ");
        }
    }
}

#[test]
fn an_update_corrects_a_relative_entry_that_evaluation_refuses() {
    let setup = Setup::new();
    let (dir, lock) = sub_layout(&setup);
    let root = snapshot(dir.path());
    let lock: Value = serde_json::from_str(&lock).unwrap();
    let cases: [fn(&mut Value); 5] = [
        |sub| drop(sub.as_object_mut().unwrap().remove("parent")),
        |sub| sub["parent"] = Value::Null,
        |sub| sub["parent"] = json!([1]),
        |sub| sub["locked"]["path"] = "./other".into(),
        |sub| sub["locked"]["narHash"] = "sha256-x".into(),
    ];
    for change in cases {
        let mut lock = lock.clone();
        change(&mut lock["nodes"]["sub"]);
        let new = setup
            .update(&root, &lock.to_string(), "sub/dep/lib")
            .unwrap();
        let sub = &json(new.lock())["nodes"]["sub"];
        assert_eq!(sub["locked"], sub["original"]);
        assert_eq!(sub["parent"], json!([]));
        assert!(new.lock().contains(&setup.next));
    }
}

#[test]
fn a_relative_flake_in_a_downloaded_flake_is_downloaded() {
    let setup = Setup::new();
    // The root itself, with and without its source.
    let (dir, lock) = sub_layout(&setup);
    let root = snapshot(dir.path());
    let locker = setup.locker(&root, &lock, "sub/dep/lib").downloaded_root();
    for result in [
        locker.resolve(offline),
        locker.resolve_with_source(&root, offline),
    ] {
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("input 'sub/dep/lib': the local path")
                && err.contains("from the flake.lock of the downloaded flake itself"),
            "{err}"
        );
    }

    // `dep` is below the user's `sub` and has `r`, which has `r2`, which names
    // `lib`. The user has the same directories with the same files.
    let dir = tempfile::tempdir().unwrap();
    let leaf = flake(&format!(r#"inputs.lib.url = "{}";"#, setup.lib_url()));
    let r = flake(r#"inputs.r2.url = "path:./r2";"#);
    let dep = flake(r#"inputs.r.url = "path:./r";"#);
    write(
        dir.path(),
        &[
            ("flake.nix", &flake(&relative("sub", "./sub"))),
            ("r/flake.nix", &r),
            ("r/r2/flake.nix", &leaf),
            ("sub/flake.nix", &setup.plain("")),
            ("sub/r/flake.nix", &r),
            ("sub/r/r2/flake.nix", &leaf),
        ],
    );
    let root = snapshot(dir.path());
    let mut fake = Fake::default();
    fake.github(
        "o",
        "dep",
        REV_A,
        &[
            ("flake.nix", dep.as_bytes()),
            ("r/flake.nix", r.as_bytes()),
            ("r/r2/flake.nix", leaf.as_bytes()),
        ],
    );
    let mut node = setup.nodes["dep"].clone();
    node["inputs"] = json!({ "r": "r" });
    // As Nix records them, and as the locker copies them from the lock of `dep`
    // or of a flake above it.
    for (r, r2) in [
        (&["sub", "dep"][..], &["sub", "dep", "r"][..]),
        (&[], &["r"]),
        (&["dep"], &["dep", "r"]),
        (&["sub"], &["sub", "r"]),
    ] {
        let lock = setup.lock(
            json!({
                "sub": relative_node("./sub", &[]),
                "dep": node,
                "r": relative_node("./r", r),
                "r2": relative_node("./r2", r2),
            }),
            &[
                ("root", "sub", "sub"),
                ("sub", "dep", "dep"),
                ("r", "r2", "r2"),
                ("r2", "lib", "lib"),
            ],
        );
        setup.assert_refused(&root, &lock, "sub/dep/r/r2/lib");
        // Nor when `dep` is resolved again.
        let result = setup
            .locker(&root, &lock, "sub/dep")
            .resolve_with_source(&root, |request| fake.send(request));
        assert!(result.is_err());
    }
}

// `sub` is the user's and has `dep`, which names `lib` in each way it can: for an
// input, as an override, and as the target of a `follows`.
#[test]
fn a_relative_flake_does_not_vouch_for_a_downloaded_one() {
    let setup = Setup::new();
    let dir = tempfile::tempdir().unwrap();
    let url = setup.lib_url();
    let q = format!(r#"inputs.q.url = "github:o/q/{REV_B}";"#);
    let mut q_node = setup.nodes["dep"].clone();
    for part in ["original", "locked"] {
        q_node[part]["repo"] = "q".into();
        q_node[part]["rev"] = REV_B.into();
    }
    q_node["inputs"] = json!({});
    // `sub` names the same path elsewhere, and `q` as a relative flake.
    let sub = setup.plain(&format!(
        r#"inputs.lib.url = "{url}"; inputs.dep.inputs.q.url = "path:./q";"#
    ));
    write(
        dir.path(),
        &[
            ("flake.nix", &flake(&relative("sub", "./sub"))),
            ("sub/flake.nix", &sub),
            ("sub/q/flake.nix", LEAF_TEXT),
        ],
    );
    let root = snapshot(dir.path());
    let mut q_leaf = Fake::default();
    let q_flake = flake(&format!(r#"inputs.x.url = "github:o/x/{REV_C}";"#));
    q_leaf.github("o", "q", REV_B, &[("flake.nix", q_flake.as_bytes())]);
    for (names, input, edges) in [
        (
            format!(r#"inputs.lib.url = "{url}";"#),
            "sub/dep/lib",
            vec![],
        ),
        (
            format!(r#"{q} inputs.q.inputs.x.url = "{url}";"#),
            "sub/dep/q/x",
            vec![("dep", "q", "q"), ("q", "x", "lib")],
        ),
        (
            format!(r#"inputs.z.url = "{url}"; inputs.a.follows = "z";"#),
            "sub/dep/z",
            vec![("dep", "z", "lib")],
        ),
    ] {
        let mut fake = Fake {
            bodies: q_leaf.bodies.clone(),
            ..Fake::default()
        };
        fake.github(
            "o",
            "dep",
            REV_A,
            &[("flake.nix", flake(&names).as_bytes())],
        );
        for relative_q in [false, true] {
            let mut nodes = json!({ "sub": relative_node("./sub", &[]) });
            nodes["q"] = if relative_q {
                relative_node("./q", &["sub"])
            } else {
                q_node.clone()
            };
            let mut all = vec![("root", "sub", "sub"), ("sub", "dep", "dep")];
            all.extend(edges.iter().copied());
            let mut lock: Value = serde_json::from_str(&setup.lock(nodes, &all)).unwrap();
            if names.contains("follows") {
                lock["nodes"]["dep"]["inputs"]["a"] = json!(["sub", "dep", "z"]);
            }
            let lock = lock.to_string();
            // An update of `dep` itself uses its own declarations and what `sub`
            // overrides.
            let result = setup
                .locker(&root, &lock, "sub/dep")
                .resolve_with_source(&root, |request| fake.send(request));
            // `sub` replaces `q` with a flake that has no inputs.
            if input == "sub/dep/q/x" {
                let q = &json(result.unwrap().lock())["nodes"]["q"];
                assert_eq!(*q, relative_node("./q", &["sub"]));
                continue;
            }
            setup.assert_refused(&root, &lock, input);
            let err = result.unwrap_err().to_string();
            assert!(err.contains("downloaded flake of input 'sub/dep'"), "{err}");
        }
    }
}

const LEAF_TEXT: &str = "{ outputs = { self }: { }; }\n";

// An override is the user's own word, so it needs no flake above the input.
#[test]
fn an_override_needs_no_flake_above_the_input() {
    let setup = Setup::new();
    let mine = GitRepo::new();
    mine.commit(&[("flake.nix", setup.naming().as_bytes())], TIME);
    let url = setup_url(&mine);
    let mine_input = format!(r#"inputs.mine.url = "{url}";"#);
    let top = flake(&mine_input);
    let old = FlakeLocker::new(&top, None)
        .resolve(|request| setup.fake.send(request))
        .unwrap();
    let old = old.lock().replace(&setup.next, REV_D);
    // The commit in the lock is gone.
    std::fs::remove_dir_all(mine.path().join(".git/objects")).unwrap();
    std::fs::create_dir(mine.path().join(".git/objects")).unwrap();
    let update = |top: &str, input: &str| FlakeLocker::new(top, Some(&old)).update_inputs([input]);
    let own = flake(&format!(
        r#"{mine_input} inputs.mine.inputs.dep.inputs.lib.url = "{}";"#,
        setup.lib_url()
    ));
    for locker in [
        update(&top, "mine/dep/lib").override_input("mine/dep/lib", &setup.lib_url()),
        update(&own, "mine/dep/lib"),
    ] {
        let new = locker.resolve(offline).unwrap();
        assert!(new.lock().contains(&setup.next));
    }
    // Another flake in place of `dep`.
    let new = update(&top, "mine/dep/lib")
        .override_input("mine/dep", &setup.lib_url())
        .resolve(offline)
        .unwrap();
    let dep = &json(new.lock())["nodes"]["dep"];
    assert_eq!(dep["locked"]["rev"], *setup.next);
    assert_eq!(dep["original"]["type"], "github");
    // Without one, `mine` has to say who named the path.
    update(&top, "mine/dep/lib").resolve(offline).unwrap_err();
    // Also not if the override is the same flake again.
    update(&top, "mine/dep/lib")
        .override_input("mine/dep", &setup.dep)
        .resolve(|request| setup.fake.send(request))
        .unwrap_err();
}

// `dep` names `x`, so an update of an input of `x` does not open it.
#[test]
fn an_update_does_not_open_a_local_flake_that_a_downloaded_one_names() {
    let setup = Setup::new();
    let missing = json!({ "type": "path", "path": "/work/missing" });
    let mut dep = setup.nodes["dep"].clone();
    dep["inputs"] = json!({ "x": "x" });
    let lock = setup.lock(
        json!({ "dep": dep, "x": { "original": missing, "locked": missing } }),
        &[("root", "dep", "dep"), ("x", "lib", "lib")],
    );
    let err = FlakeLocker::new(&setup.plain(""), Some(&lock))
        .update_inputs(["dep/x/lib"])
        .resolve(offline)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains(&format!("input 'dep/x/lib': {REFUSED}")),
        "{err}"
    );
}

#[test]
fn a_source_with_another_flake_is_not_used() {
    let setup = Setup::new();
    let (dir, lock) = sub_layout(&setup);
    let root = snapshot(dir.path());
    let text = format!("{}\n", flake(&relative("sub", "./sub")));
    let err = FlakeLocker::new(&text, Some(&lock))
        .update_inputs(["sub/dep/lib"])
        .resolve_with_source(&root, offline)
        .unwrap_err()
        .to_string();
    assert!(err.contains(REFUSED), "{err}");
}

// Whether or not the locker has the source, a lock with nothing to resolve in it is
// the same.
#[test]
fn a_source_changes_no_other_result() {
    let setup = Setup::new();
    let (dir, lock) = sub_layout(&setup);
    let root = snapshot(dir.path());
    let locker = |lock| FlakeLocker::new(&flake(&relative("sub", "./sub")), lock);
    let mut fake = setup.fake;
    fake.github("o", "lib", REV_C, &[("flake.nix", LEAF)]);
    for locker in [
        locker(Some(&lock)),
        locker(Some(&lock)).override_input("sub/dep/lib", &setup_url(&setup.lib)),
    ] {
        let without = locker.resolve(|request| fake.send(request));
        let with = locker.resolve_with_source(&root, |request| fake.send(request));
        match (without, with) {
            (Ok(without), Ok(with)) => assert_eq!(without, with),
            (Err(without), Err(with)) => assert_eq!(without.to_string(), with.to_string()),
            (without, with) => panic!("{without:?} {with:?}"),
        }
    }
    for locker in [
        locker(Some(&lock)).update_all(),
        locker(None),
        locker(Some(&lock)).update_inputs(["sub"]),
    ] {
        let err = locker.resolve(offline).unwrap_err().to_string();
        assert!(
            err.contains("input 'sub'") && err.contains("cannot be read here"),
            "{err}"
        );
        locker
            .resolve_with_source(&root, |request| fake.send(request))
            .unwrap();
    }
}

fn setup_url(repo: &GitRepo) -> String {
    format!("git+file://{}", repo.path().display())
}
