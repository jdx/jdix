//! An update of an input below a flake that the lock keeps. That flake's overrides
//! still apply, as recorded from Nix 2.36.0 with the same flakes.

use super::*;
use crate::LocalFlake;
use serde_json::json;

// Local repositories by name, each with one flake. All are the user's own.
pub(super) struct Repos {
    repos: BTreeMap<String, GitRepo>,
    time: u64,
}

impl Repos {
    // `x`, `y` and `z` have no inputs, and `dep` has `x`.
    pub(super) fn new() -> Self {
        let mut repos = Self {
            repos: BTreeMap::new(),
            time: TIME,
        };
        for leaf in ["x", "y", "z"] {
            repos.commit(leaf, "");
        }
        let inputs = repos.input("x", "x");
        repos.commit("dep", &inputs);
        repos
    }

    // Commit a flake with these inputs, always as a new revision.
    pub(super) fn commit(&mut self, name: &str, inputs: &str) -> String {
        self.time += 1;
        let time = self.time.to_string();
        self.repos
            .entry(name.to_owned())
            .or_insert_with(GitRepo::new)
            .commit(
                &[
                    ("flake.nix", flake(inputs).as_bytes()),
                    ("time", time.as_bytes()),
                ],
                self.time,
            )
    }

    pub(super) fn url(&self, name: &str) -> String {
        format!("git+file://{}", self.repos[name].path().display())
    }

    pub(super) fn input(&self, path: &str, repo: &str) -> String {
        let path = path.replace('/', ".inputs.");
        format!(r#"inputs.{path}.url = "{}"; "#, self.url(repo))
    }

    // The flake `mine` with the inputs `dep` and `y`, and a root that has it.
    fn mine(&mut self, more: &str) -> String {
        let inputs = self.input("dep", "dep") + &self.input("y", "y") + more;
        self.commit("mine", &inputs);
        flake(&self.input("mine", "mine"))
    }

    // Each input path, with the repository that its lock entry names or the path
    // that it follows.
    fn view(&self, lock: &str) -> Vec<String> {
        let graph = Graph::parse(lock).unwrap();
        let show = |target: &Flat<'_>| match target {
            Flat::Follows(path) => format!("-> {}", path.join("/")),
            Flat::Locked(locked) => {
                let url = format!("git+{}", locked["url"].as_str().unwrap());
                let mut names = self.repos.keys().filter(|name| self.url(name) == url);
                format!("= {}", names.next().unwrap())
            }
        };
        let flat = graph.flatten().unwrap();
        flat.iter()
            .map(|(path, target)| format!("{} {}", path.join("/"), show(target)))
            .collect()
    }
}

fn flake(inputs: &str) -> String {
    format!("{{ {inputs} outputs = _: {{ }}; }}")
}

fn lock(root: &str) -> LockOutcome {
    FlakeLocker::new(root, None).resolve(offline).unwrap()
}

fn update(root: &str, old: &LockOutcome, input: &str) -> LockOutcome {
    let new = FlakeLocker::new(root, Some(old.lock()))
        .update_inputs([input])
        .resolve(offline)
        .unwrap();
    assert!(new.warnings().is_empty(), "{:?}", new.warnings());
    new
}

fn changed(outcome: &LockOutcome) -> Vec<&str> {
    let changes = outcome.changes().iter();
    changes
        .map(|change| match change {
            LockChange::Updated { input, .. } => input.as_str(),
            other => panic!("{other}"),
        })
        .collect()
}

const FOLLOWS: &str = r#"inputs.dep.inputs.x.follows = "y";"#;

#[test]
fn an_update_keeps_a_follows_of_the_flake_above() {
    let mut repos = Repos::new();
    let root = repos.mine(FOLLOWS);
    let old = lock(&root);
    let inputs = repos.input("x", "x");
    repos.commit("dep", &inputs);
    // The locked revision of `mine` counts, not the newest one.
    repos.mine("");
    let new = update(&root, &old, "mine/dep");
    assert_eq!(changed(&new), ["mine/dep"]);
    assert_eq!(
        repos.view(new.lock()),
        [
            "mine = mine",
            "mine/dep = dep",
            "mine/dep/x -> mine/y",
            "mine/y = y"
        ]
    );
}

#[test]
fn an_update_keeps_a_reference_of_the_flake_above() {
    let mut repos = Repos::new();
    let own = repos.input("dep/x", "z");
    let root = repos.mine(&own);
    let old = lock(&root);
    let inputs = repos.input("x", "x");
    repos.commit("dep", &inputs);
    repos.commit("z", "");
    let new = update(&root, &old, "mine/dep");
    // It is resolved again, like the other inputs of the updated flake.
    assert_eq!(changed(&new), ["mine/dep", "mine/dep/x"]);
    assert!(
        repos
            .view(new.lock())
            .contains(&"mine/dep/x = z".to_owned())
    );
}

#[test]
fn an_update_deeper_down_keeps_the_overrides_of_every_flake_above() {
    let mut repos = Repos::new();
    // `mine` overrides an input two flakes down, and `mid` one below that.
    let inputs = repos.input("x", "x") + &repos.input("w", "x");
    repos.commit("dep", &inputs);
    let inputs = repos.input("dep", "dep")
        + &repos.input("y", "y")
        + r#"inputs.dep.inputs.x.follows = "y"; inputs.dep.inputs.w.follows = "y";"#;
    repos.commit("mid", &inputs);
    let inputs = repos.input("mid", "mid") + &repos.input("mid/dep/x", "z");
    repos.commit("mine", &inputs);
    let root = flake(&repos.input("mine", "mine"));
    let old = lock(&root);
    let inputs = repos.input("x", "x") + &repos.input("w", "x");
    repos.commit("dep", &inputs);
    let new = update(&root, &old, "mine/mid/dep");
    assert_eq!(changed(&new), ["mine/mid/dep"]);
    let view = repos.view(new.lock());
    // The outer flake wins where both override an input.
    for line in ["mine/mid/dep/x = z", "mine/mid/dep/w -> mine/mid/y"] {
        assert!(view.contains(&line.to_owned()), "{view:?}");
    }
}

// Nix reads the declarations only of a flake with an updated input below it.
#[test]
fn a_replaced_flake_has_the_overrides_above_it_only_with_an_update() {
    let mut repos = Repos::new();
    let root = repos.mine(FOLLOWS);
    let old = lock(&root);
    let inputs = repos.input("x", "x");
    repos.commit("dep2", &inputs);
    let locker =
        FlakeLocker::new(&root, Some(old.lock())).override_input("mine/dep", &repos.url("dep2"));
    let alone = locker.resolve(offline).unwrap();
    let updated = locker.update_inputs(["mine/y"]).resolve(offline).unwrap();
    for (outcome, x) in [(alone, "mine/dep/x = x"), (updated, "mine/dep/x -> mine/y")] {
        let view = repos.view(outcome.lock());
        assert!(view.contains(&"mine/dep = dep2".to_owned()), "{view:?}");
        assert!(view.contains(&x.to_owned()), "{view:?}");
    }
}

#[test]
fn an_option_wins_over_the_flake_above() {
    let mut repos = Repos::new();
    let root = repos.mine(FOLLOWS);
    let old = lock(&root);
    let new = FlakeLocker::new(&root, Some(old.lock()))
        .update_inputs(["mine/dep"])
        .override_input("mine/dep/x", &repos.url("z"))
        .resolve(offline)
        .unwrap();
    let view = repos.view(new.lock());
    assert!(view.contains(&"mine/dep/x = z".to_owned()), "{view:?}");
}

// Nix ignores the option. This locker does not read such a path, so it must not fall
// back to the input's own declaration. That matters only if the input still exists.
#[test]
fn an_override_that_cannot_be_locked_stops_the_update() {
    for (rule, reason) in [
        (r#".url = "path:./x?dir=a""#, "relative path"),
        (r#".url = "path:./x%2fa""#, "relative path"),
        (r#" = "y""#, "it is not an attribute set"),
        (".inputs = 1", "its 'inputs' is not an attribute set"),
    ] {
        let mut repos = Repos::new();
        let root = repos.mine("");
        let old = lock(&root);
        let mut old: Value = json(old.lock());
        repos.mine(&format!("inputs.dep.inputs.x{rule};"));
        let mine = &repos.repos["mine"];
        let attrs = json!({ "type": "git", "url": format!("file://{}", mine.path().display()) });
        let attrs = attrs.as_object().unwrap().clone();
        let mut request = |_: &Request<'_>| -> io::Result<io::Empty> { unreachable!() };
        let limits = TarballLimits {
            nar_bytes: MAX_NAR_BYTES,
            entries: MAX_ENTRIES,
        };
        let source = resolve_source(&mut request, &attrs, limits, None, "mine").unwrap();
        old["nodes"]["mine"]["locked"] = Value::Object(source.locked);
        let locker = FlakeLocker::new(&root, Some(&old.to_string())).update_inputs(["mine/dep"]);
        let err = locker.resolve(offline).unwrap_err().to_string();
        assert!(
            err.contains("input 'mine/dep/x': the override in the flake of input 'mine'")
                && err.contains(reason),
            "{err}"
        );
        repos.commit("dep", "");
        let new = locker.resolve(offline).unwrap();
        assert_eq!(
            repos.view(new.lock()),
            ["mine = mine", "mine/dep = dep", "mine/y = y"]
        );
    }
}

#[test]
fn an_update_keeps_the_overrides_of_a_relative_flake() {
    let mut repos = Repos::new();
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("mine")).unwrap();
    let root = flake(r#"inputs.mine = { type = "path"; path = "./mine"; };"#);
    std::fs::write(dir.path().join("flake.nix"), &root).unwrap();
    let mine = flake(&(repos.input("dep", "dep") + &repos.input("y", "y") + FOLLOWS));
    std::fs::write(dir.path().join("mine/flake.nix"), &mine).unwrap();
    let mut old = json(lock(&mine).lock());
    let inputs = old["nodes"]["root"]["inputs"].take();
    let pin = json!({ "type": "path", "path": "./mine" });
    old["nodes"]["mine"] =
        json!({ "original": pin, "locked": pin, "parent": [], "inputs": inputs });
    old["nodes"]["root"] = json!({ "inputs": { "mine": "mine" } });
    // The path that `x` follows starts at the root.
    old["nodes"]["dep"]["inputs"]["x"] = json!(["mine", "y"]);
    let inputs = repos.input("x", "x");
    repos.commit("dep", &inputs);

    let locker = FlakeLocker::new(&root, Some(&old.to_string())).update_inputs(["mine/dep"]);
    let source = LocalFlake::snapshot(dir.path(), |_| true).unwrap();
    let new = locker.resolve_with_source(&source, offline).unwrap();
    assert!(new.warnings().is_empty(), "{:?}", new.warnings());
    let new = json(new.lock());
    assert_eq!(new["nodes"]["dep"]["inputs"]["x"], json!(["mine", "y"]));
    // Without the source, the caller learns that something is missing.
    let blind = locker.resolve(offline).unwrap();
    assert_eq!(blind.warnings().len(), 1, "{:?}", blind.warnings());
    assert!(
        blind.warnings()[0].contains("the flake of input 'mine' cannot be read here"),
        "{:?}",
        blind.warnings()
    );
}

#[test]
fn an_update_reads_a_downloaded_flake_only_if_it_could_override_something() {
    let mut fake = Fake::default();
    for leaf in ["x", "y"] {
        fake.github("o", leaf, REV_C, &[("flake.nix", LEAF)]);
    }
    let dep = flake(&format!(r#"inputs.x.url = "github:o/x/{REV_C}";"#));
    fake.github("o", "dep", REV_B, &[("flake.nix", dep.as_bytes())]);
    fake.head("o", "dep", REV_B);
    let mine = flake(&format!(
        r#"inputs.dep.url = "github:o/dep"; inputs.y.url = "github:o/y/{REV_C}"; {FOLLOWS}"#
    ));
    fake.github("o", "mine", REV_A, &[("flake.nix", mine.as_bytes())]);
    let root = flake(&format!(r#"inputs.mine.url = "github:o/mine/{REV_A}";"#));
    let old = FlakeLocker::new(&root, None)
        .resolve(|request| fake.send(request))
        .unwrap();
    fake.github("o", "dep", REV_D, &[("flake.nix", dep.as_bytes())]);
    fake.head("o", "dep", REV_D);
    let archive = format!("https://github.com/o/mine/archive/{REV_A}.tar.gz");
    let update = |fake: &Fake, input: &str| {
        fake.take_log();
        let new = FlakeLocker::new(&root, Some(old.lock()))
            .update_inputs([input])
            .resolve(|request| fake.send(request));
        let read = fake.take_log().contains(&archive);
        new.map(|new| (json(new.lock()), read))
    };
    // `y` has no inputs.
    assert!(!update(&fake, "mine/y").unwrap().1);
    let (new, read) = update(&fake, "mine/dep").unwrap();
    assert!(read);
    assert_eq!(new["nodes"]["dep"]["locked"]["rev"], REV_D);
    assert_eq!(new["nodes"]["dep"]["inputs"]["x"], json!(["mine", "y"]));
    // Its locked revision must still have the locked contents.
    fake.github("o", "mine", REV_A, &[("flake.nix", LEAF)]);
    assert!(update(&fake, "mine/dep").is_err());
    fake.bodies.remove(&archive);
    assert!(update(&fake, "mine/dep").is_err());
}

// The user's lock can have a local path that a downloaded flake named. An update
// below it does not make that path readable.
#[test]
fn an_update_does_not_open_a_kept_local_flake_of_a_downloaded_one() {
    let mut fake = Fake::default();
    fake.github("o", "x", REV_C, &[("flake.nix", LEAF)]);
    let dep = flake(&format!(r#"inputs.x.url = "github:o/x/{REV_C}";"#));
    fake.github("o", "dep", REV_B, &[("flake.nix", dep.as_bytes())]);
    fake.head("o", "dep", REV_B);
    let github = |repo: &str, rev: &str| {
        json!({ "type": "github", "owner": "o", "repo": repo, "rev": rev,
                "lastModified": 1, "narHash": format!("sha256-{}=", "A".repeat(43)) })
    };
    let missing = json!({ "type": "path", "path": "/missing/jdix-test" });
    let mut locked = missing.clone();
    locked["narHash"] = github("", "")["narHash"].clone();
    let far = flake("");
    fake.github("o", "far", REV_A, &[("flake.nix", far.as_bytes())]);
    let mut far_locked = github("far", REV_A);
    far_locked["narHash"] = sri(&flat_nar(&[("flake.nix", far.as_bytes())])).into();
    let old = json!({ "version": 7, "root": "root", "nodes": {
        "root": { "inputs": { "far": "far" } },
        "far": {
            "original": { "type": "github", "owner": "o", "repo": "far", "rev": REV_A },
            "locked": far_locked,
            "inputs": { "near": "near" },
        },
        "near": { "original": missing, "locked": locked, "inputs": { "dep": "dep" } },
        "dep": {
            "original": { "type": "github", "owner": "o", "repo": "dep" },
            "locked": github("dep", REV_A),
        },
    }});
    let root = flake(&format!(r#"inputs.far.url = "github:o/far/{REV_A}";"#));
    let new = FlakeLocker::new(&root, Some(&old.to_string()))
        .update_inputs(["far/near/dep"])
        .resolve(|request| fake.send(request))
        .unwrap();
    assert_eq!(json(new.lock())["nodes"]["dep"]["locked"]["rev"], REV_B);
    assert_eq!(new.warnings().len(), 1, "{:?}", new.warnings());
    assert!(new.warnings()[0].contains("input 'far/near' cannot be read here"));
}

// An entry can be the user's own flake only if it is locked to what its reference names.
// Another directory is not read, although the flake there overrides `x`.
#[test]
fn an_update_does_not_open_another_place_than_the_reference_names() {
    let mut fake = Fake::default();
    serve_new_dep(&mut fake);
    fake.github("o", "z", REV_C, &[("flake.nix", LEAF)]);
    let mine = flake(&format!(
        r#"inputs.dep.url = "github:o/dep"; inputs.dep.inputs.x.url = "github:o/z/{REV_C}";"#
    ));
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("flake.nix"), &mine).unwrap();
    let repo = GitRepo::new();
    repo.commit(&[("flake.nix", mine.as_bytes())], TIME);
    let path = format!("path:{}", dir.path().canonicalize().unwrap().display());
    let git = format!("git+file://{}", repo.path().display());
    let remote = json!({ "type": "github", "owner": "o", "repo": "mine" });
    let relative = json!({ "type": "path", "path": "./mine" });
    let other = json!({ "type": "git", "url": "file:///missing/jdix-test" });
    for (reference, url) in [
        (&remote, &path),
        (&remote, &git),
        (&relative, &path),
        (&relative, &git),
        (&other, &path),
        (&other, &git),
    ] {
        let field = |name: &str| reference[name].as_str().unwrap_or_default();
        let attrs = match field("type") {
            "git" => format!(r#"inputs.mine.url = "git+{}";"#, field("url")),
            "path" => format!(
                r#"inputs.mine = {{ type = "path"; path = "{}"; }};"#,
                field("path")
            ),
            _ => r#"inputs.mine.url = "github:o/mine";"#.to_owned(),
        };
        let root = flake(&attrs);
        let alone = flake(&format!(r#"inputs.mine.url = "{url}";"#));
        let alone = FlakeLocker::new(&alone, None)
            .resolve(|request| fake.send(request))
            .unwrap();
        let mut old = json(alone.lock());
        old["nodes"]["mine"]["original"] = reference.clone();
        old["nodes"]["dep"] = old_dep();
        let new = FlakeLocker::new(&root, Some(&old.to_string()))
            .update_inputs(["mine/dep"])
            .resolve(|request| fake.send(request));
        if reference == &relative {
            // Nothing keeps the other place of a relative path.
            let err = new.unwrap_err().to_string();
            assert!(err.contains("the relative path './mine' is in"), "{err}");
            continue;
        }
        let new = new.unwrap();
        assert_eq!(json(new.lock())["nodes"]["x"]["original"]["repo"], "x");
        assert!(
            new.warnings()[0].contains("input 'mine' cannot be read here"),
            "{:?}",
            new.warnings()
        );
    }
}

// Nix before 2.28 repeats the directory in the URL. Either URL of an entry can have it.
#[test]
fn an_update_keeps_the_overrides_of_a_flake_in_a_subdirectory() {
    let mut repos = Repos::new();
    let inputs = repos.input("dep", "dep") + &repos.input("y", "y") + FOLLOWS;
    let mine = GitRepo::new();
    mine.commit(&[("sub/flake.nix", flake(&inputs).as_bytes())], TIME);
    let url = format!("file://{}", mine.path().display());
    let root = flake(&format!(r#"inputs.mine.url = "git+{url}?dir=sub";"#));
    let old = json(lock(&root).lock());
    repos.commit("dep", &(repos.input("x", "x") + &repos.input("z", "z")));
    for repeated in [&[][..], &["original"], &["locked"], &["original", "locked"]] {
        let mut old = old.clone();
        for record in repeated {
            old["nodes"]["mine"][record]["url"] = format!("{url}?dir=sub").into();
        }
        let new = FlakeLocker::new(&root, Some(&old.to_string()))
            .update_inputs(["mine/dep"])
            .resolve(offline)
            .unwrap();
        assert!(
            new.warnings().is_empty(),
            "{repeated:?}: {:?}",
            new.warnings()
        );
        let dep = &json(new.lock())["nodes"]["dep"];
        assert_eq!(dep["inputs"]["x"], json!(["mine", "y"]), "{repeated:?}");
        assert!(dep["inputs"]["z"].is_string(), "{repeated:?}");
    }
}

// What CodeRabbit found on #901: the updated flake names a local path itself, but
// the user's flake decides that input.
#[test]
fn an_updated_flake_can_have_a_local_path_that_the_users_flake_replaces() {
    let mut repos = Repos::new();
    let mut fake = Fake::default();
    let dep = |text: String| flake(&format!("inputs.x.url = \"{text}\";"));
    let first = dep(format!("github:o/x/{REV_C}"));
    fake.github("o", "dep", REV_A, &[("flake.nix", first.as_bytes())]);
    fake.head("o", "dep", REV_A);
    let inputs = r#"inputs.dep.url = "github:o/dep"; "#.to_owned() + &repos.input("dep/x", "z");
    repos.commit("mine", &inputs);
    let root = flake(&repos.input("mine", "mine"));
    let old = FlakeLocker::new(&root, None)
        .resolve(|request| fake.send(request))
        .unwrap();
    let next = dep("path:/missing/jdix-test".into());
    fake.github("o", "dep", REV_B, &[("flake.nix", next.as_bytes())]);
    fake.head("o", "dep", REV_B);
    let new = FlakeLocker::new(&root, Some(old.lock()))
        .update_inputs(["mine/dep"])
        .resolve(|request| fake.send(request))
        .unwrap();
    let nodes = &json(new.lock())["nodes"];
    assert_eq!(nodes["dep"]["locked"]["rev"], REV_B);
    let z = repos.url("z");
    assert_eq!(nodes["x"]["original"]["url"], z["git+".len()..]);
    // Without the override, it is refused as before.
    let inputs = r#"inputs.dep.url = "github:o/dep";"#;
    repos.commit("mine", inputs);
    let err = FlakeLocker::new(&root, Some(old.lock()))
        .update_inputs(["mine", "mine/dep"])
        .resolve(|request| fake.send(request))
        .unwrap_err()
        .to_string();
    assert!(err.contains("only your own flakes"), "{err}");
}

fn no_hash() -> String {
    format!("sha256-{}=", "A".repeat(43))
}

// `dep` in a newer revision than the lock has, with the input `x`.
fn serve_new_dep(fake: &mut Fake) {
    fake.github("o", "x", REV_C, &[("flake.nix", LEAF)]);
    let dep = flake(&format!(r#"inputs.x.url = "github:o/x/{REV_C}";"#));
    fake.github("o", "dep", REV_B, &[("flake.nix", dep.as_bytes())]);
    fake.head("o", "dep", REV_B);
}

fn old_dep() -> Value {
    json!({
        "original": { "type": "github", "owner": "o", "repo": "dep" },
        "locked": { "type": "github", "owner": "o", "repo": "dep", "rev": REV_A,
                    "lastModified": 1, "narHash": no_hash() },
    })
}

fn leaf_y() -> Value {
    let pin = json!({ "type": "github", "owner": "o", "repo": "y", "rev": REV_C });
    let mut locked = pin.clone();
    locked["narHash"] = no_hash().into();
    json!({ "original": pin, "locked": locked })
}

// Every kind of source that evaluation reads from a lock can be the kept flake.
#[test]
fn an_update_reads_a_kept_flake_from_every_kind_of_source() {
    let mine = flake(&format!(
        r#"inputs.dep.url = "github:o/dep"; inputs.y.url = "github:o/y/{REV_C}"; {FOLLOWS}"#
    ));
    let files = [("flake.nix", mine.as_bytes())];
    let forge = |kind: &str, owner: &str| json!({ "type": kind, "owner": owner, "repo": "mine" });
    let with = |mut attrs: Value, key: &str, value: &str| {
        attrs[key] = value.into();
        attrs
    };
    let archive = "https://example.org/mine.tar.gz";
    for (original, url) in [
        (
            forge("gitlab", "o"),
            format!(
                "https://gitlab.com/api/v4/projects/o%2Fmine/repository/archive.tar.gz?sha={REV_A}"
            ),
        ),
        (
            with(forge("gitlab", "a%2Fb"), "host", "git.example.org"),
            format!(
                "https://git.example.org/api/v4/projects/a%2Fb%2Fmine/repository/\
                 archive.tar.gz?sha={REV_A}"
            ),
        ),
        (
            forge("sourcehut", "~o"),
            format!("https://git.sr.ht/~o/mine/archive/{REV_A}.tar.gz"),
        ),
        (
            with(forge("sourcehut", "~o"), "host", "git.example.org"),
            format!("https://git.example.org/~o/mine/archive/{REV_A}.tar.gz"),
        ),
        (
            with(forge("github", "o"), "host", "github.com"),
            format!("https://github.com/o/mine/archive/{REV_A}.tar.gz"),
        ),
        (
            with(forge("github", "o"), "host", "ghe.example.org"),
            format!("https://ghe.example.org/api/v3/repos/o/mine/tarball/{REV_A}"),
        ),
        (
            json!({ "type": "tarball", "url": archive }),
            archive.to_owned(),
        ),
    ] {
        let mut fake = Fake::default();
        serve_new_dep(&mut fake);
        fake.bodies
            .insert(url.clone(), github_tarball(REV_A, &files, TIME));
        let mut locked = with(original.clone(), "narHash", &sri(&flat_nar(&files)));
        if original["type"] != "tarball" {
            locked["rev"] = REV_A.into();
        }
        let old = json!({ "version": 7, "root": "root", "nodes": {
            "root": { "inputs": { "mine": "mine" } },
            "mine": { "original": original, "locked": locked,
                      "inputs": { "dep": "dep", "y": "y" } },
            "dep": old_dep(),
            "y": leaf_y(),
        }});
        jdix_nix_eval::locked_inputs::fetch_pins(&old.to_string()).unwrap();
        let attrs: String = original
            .as_object()
            .unwrap()
            .iter()
            .map(|(key, value)| format!("inputs.mine.{key} = {value}; "))
            .collect();
        let root = flake(&attrs);
        let update = |fake: &Fake| {
            FlakeLocker::new(&root, Some(&old.to_string()))
                .update_inputs(["mine/dep"])
                .resolve(|request| fake.send(request))
        };
        let new = update(&fake).unwrap_or_else(|err| panic!("{original}: {err}"));
        assert!(new.warnings().is_empty(), "{:?}", new.warnings());
        let new = json(new.lock());
        assert_eq!(new["nodes"]["dep"]["inputs"]["x"], json!(["mine", "y"]));
        // The locked hash decides whether it is the same flake.
        fake.bodies
            .insert(url, github_tarball(REV_A, &[("flake.nix", LEAF)], TIME));
        assert!(update(&fake).is_err(), "{original}");
    }
}

// Evaluation takes this source from the store. The locker has no store.
#[test]
fn an_update_below_a_flake_in_the_store_goes_on_with_a_warning() {
    let mut fake = Fake::default();
    serve_new_dep(&mut fake);
    let hash = no_hash();
    let path = "/nix/store/00000000000000000000000000000000-source";
    let old = json!({ "version": 7, "root": "root", "nodes": {
        "root": { "inputs": { "nixpkgs": "nixpkgs" } },
        "nixpkgs": {
            "original": { "type": "indirect", "id": "nixpkgs" },
            "locked": { "type": "path", "path": path, "narHash": hash, "lastModified": 1 },
            "inputs": { "dep": "dep" },
        },
        "dep": old_dep(),
    }});
    let new = FlakeLocker::new(&flake(""), Some(&old.to_string()))
        .update_inputs(["nixpkgs/dep"])
        .resolve(|request| fake.send(request));
    // The root no longer names it, so nothing is read.
    assert!(new.unwrap().lock().len() < 200);
    let root = flake(r#"inputs.nixpkgs.url = "nixpkgs";"#);
    let new = FlakeLocker::new(&root, Some(&old.to_string()))
        .update_inputs(["nixpkgs/dep"])
        .resolve(|request| fake.send(request))
        .unwrap();
    assert_eq!(json(new.lock())["nodes"]["dep"]["locked"]["rev"], REV_B);
    assert!(new.warnings()[0].contains("input 'nixpkgs' cannot be read here"));
}

#[test]
fn an_update_keeps_an_override_as_deep_as_a_lock_can_have() {
    let mut repos = Repos::new();
    let depth = 16;
    // `n16` is the input of `n15`, and so on up to `dep`.
    repos.commit("n16", "");
    for level in (1..depth).rev() {
        let below = format!("n{}", level + 1);
        let inputs = repos.input(&below, &below);
        repos.commit(&format!("n{level}"), &inputs);
    }
    let inputs = repos.input("n1", "n1");
    repos.commit("dep", &inputs);
    let names: String = (1..=depth)
        .map(|level| format!(".inputs.n{level}"))
        .collect();
    let root = repos.mine(&format!(r#"inputs.dep{names}.follows = "y";"#));
    let old = lock(&root);
    repos.commit("dep", &inputs);
    let new = update(&root, &old, "mine/dep");
    let deepest = repos.view(new.lock());
    assert!(
        deepest.iter().any(|line| line.ends_with("/n16 -> mine/y")),
        "{deepest:?}"
    );
}

// Nix 2.36.0 looks the name up again. This locker has no registry.
#[test]
fn an_update_keeps_the_entry_of_an_override_with_a_registry_name() {
    let mut repos = Repos::new();
    let root = repos.mine(r#"inputs.dep.inputs.x.url = "zed";"#);
    let locked = |repo: &GitRepo| {
        let url = format!("file://{}", repo.path().display());
        json!({ "type": "git", "url": url })
    };
    let mut nodes = json!({});
    for name in ["mine", "dep", "y", "z"] {
        let attrs = locked(&repos.repos[name]).as_object().unwrap().clone();
        let mut request = |_: &Request<'_>| -> io::Result<io::Empty> { unreachable!() };
        let limits = TarballLimits {
            nar_bytes: MAX_NAR_BYTES,
            entries: MAX_ENTRIES,
        };
        let source = resolve_source(&mut request, &attrs, limits, None, name).unwrap();
        nodes[name] = json!({ "original": attrs, "locked": source.locked });
    }
    nodes["root"] = json!({ "inputs": { "mine": "mine" } });
    nodes["mine"]["inputs"] = json!({ "dep": "dep", "y": "y" });
    nodes["dep"]["inputs"] = json!({ "x": "z" });
    nodes["z"]["original"] = json!({ "type": "indirect", "id": "zed" });
    let old = json!({ "nodes": nodes, "root": "root", "version": 7 });
    let inputs = repos.input("x", "x");
    let rev = repos.commit("dep", &inputs);
    let update = |old: &Value| {
        FlakeLocker::new(&root, Some(&old.to_string()))
            .update_inputs(["mine/dep"])
            .resolve(offline)
    };
    let new = update(&old).unwrap();
    assert_eq!(new.warnings().len(), 1, "{:?}", new.warnings());
    assert!(new.warnings()[0].contains("input 'mine/dep/x' keeps its locked revision"));
    let nodes = &json(new.lock())["nodes"];
    assert_eq!(nodes["dep"]["locked"]["rev"], rev);
    assert_eq!(nodes["x"], old["nodes"]["z"]);
    // Without such an entry there is nothing to keep.
    let mut other = old;
    other["nodes"]["z"]["original"] = other["nodes"]["z"]["locked"].clone();
    let err = update(&other).unwrap_err().to_string();
    assert!(
        err.contains("input 'mine/dep/x': flake registry lookups"),
        "{err}"
    );
}

// Entries of a downloaded lock are checked here too: as they are, through a registry
// name, and below a flake that is read again.
#[test]
fn every_entry_of_a_downloaded_lock_is_checked() {
    let lib = GitRepo::new();
    let rev = lib.commit(&[("flake.nix", LEAF)], TIME);
    let url = format!("file://{}", lib.path().display());
    let local = json!({ "type": "git", "url": url, "rev": rev, "narHash": no_hash() });
    let named = json!({ "type": "indirect", "id": "zed" });
    let mut fake = Fake::default();
    serve_new_dep(&mut fake);
    let dep = format!("github:o/dep/{REV_B}");
    let inputs = r#"inputs.dep.url = "github:o/dep"; inputs.dep.inputs.x.url = "zed";"#;
    let mut old_dep = old_dep();
    old_dep["inputs"] = json!({ "x": "x" });
    let mut nodes = json!({
        "root": { "inputs": { "dep": "dep" } },
        "dep": old_dep,
        "x": { "original": named, "locked": local },
    });
    let locker = |root: &str, nodes: &Value| {
        let old = json!({ "version": 7, "root": "root", "nodes": nodes }).to_string();
        FlakeLocker::new(&flake(root), Some(&old))
    };
    let kept = locker(inputs, &nodes);
    let same_name = locker(r#"inputs.dep.url = "github:o/dep";"#, &nodes);
    let mut cases = vec![
        ("dep/x", kept.clone()),
        ("dep/x", kept.clone().override_input("dep", &dep)),
        ("dep/x", kept.clone().update_inputs(["dep"])),
        (
            "dep/x",
            same_name
                .override_input("dep", &dep)
                .override_input("dep/x", "zed"),
        ),
    ];
    // The same one flake further down.
    let mine = flake(inputs);
    let mine = [("flake.nix", mine.as_bytes())];
    fake.github("o", "mine", REV_A, &mine);
    let attrs = json!({ "type": "github", "owner": "o", "repo": "mine", "rev": REV_A });
    let mut locked = attrs.clone();
    locked["narHash"] = sri(&flat_nar(&mine)).into();
    nodes["root"] = json!({ "inputs": { "mine": "mine" } });
    nodes["mine"] = json!({ "original": attrs, "locked": locked, "inputs": { "dep": "dep" } });
    let root = format!(r#"inputs.mine.url = "github:o/mine/{REV_A}";"#);
    let below = locker(&root, &nodes);
    cases.push(("mine/dep/x", below.update_inputs(["mine/dep"])));
    for (input, locker) in cases {
        let err = locker
            .clone()
            .downloaded_root()
            .resolve(|request| fake.send(request))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(&format!("input '{input}': the local path 'git+{url}")),
            "{input}: {err}"
        );
    }
    // The lock of the user's own root can have such an entry.
    let own = kept.update_inputs(["dep"]);
    let own = own.resolve(|request| fake.send(request)).unwrap();
    assert_eq!(json(own.lock())["nodes"]["x"]["locked"], local);
}

// Evaluation would refuse the lock, so nothing is requested for the kept flake.
#[test]
fn an_update_requests_nothing_for_an_entry_that_evaluation_refuses() {
    let entry = |kind: &str, key: &str, value: &str| {
        let owner = if kind == "sourcehut" { "~o" } else { "o" };
        let mut attrs = json!({ "type": kind, "owner": owner, "repo": "mine", "rev": REV_A,
                                "narHash": no_hash() });
        attrs[key] = value.into();
        attrs
    };
    let url = |kind: &str, url: &str| json!({ "type": kind, "url": url, "rev": REV_A, "narHash": no_hash() });
    for locked in [
        entry("gitlab", "host", "example.org:8443"),
        entry("gitlab", "host", "a@example.org"),
        entry("gitlab", "owner", "../../x?"),
        entry("gitlab", "rev", "main&x=1"),
        entry("sourcehut", "owner", "o"),
        entry("sourcehut", "repo", "../x"),
        entry("github", "host", "example.org/x"),
        entry("github", "rev", "main"),
        entry("github", "submodules", "1"),
        url("tarball", "http://example.org/mine.tar.gz"),
        url("git", "http://example.org/mine"),
        url("git", "https://user@example.org/mine"),
    ] {
        let mut original = locked.clone();
        for key in ["rev", "narHash"] {
            original.as_object_mut().unwrap().remove(key);
        }
        let mut fake = Fake::default();
        serve_new_dep(&mut fake);
        // `far` itself is not read, because it is no flake.
        let old = json!({ "version": 7, "root": "root", "nodes": {
            "root": { "inputs": { "far": "far" } },
            "far": { "original": old_dep()["original"], "locked": old_dep()["locked"],
                     "flake": false, "inputs": { "mine": "mine" } },
            "mine": { "original": original, "locked": locked, "inputs": { "dep": "dep" } },
            "dep": old_dep(),
        }});
        let root = flake(r#"inputs.far = { url = "github:o/dep"; flake = false; };"#);
        FlakeLocker::new(&root, Some(&old.to_string()))
            .update_inputs(["far/mine/dep"])
            .resolve(|request| fake.send(request))
            .unwrap_err();
        let asked = fake.take_log();
        assert!(
            !asked
                .iter()
                .any(|url| url.contains("mine") || url.contains("example.org")),
            "{locked}: {asked:?}"
        );
    }
}
