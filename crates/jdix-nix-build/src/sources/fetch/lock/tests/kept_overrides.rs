//! An update of an input below a flake that the lock keeps. That flake's overrides
//! still apply, as recorded from Nix 2.36.0 with the same flakes.

use super::*;
use crate::LocalFlake;
use serde_json::json;

// Local repositories by name, each with one flake. All are the user's own.
struct Repos {
    repos: BTreeMap<String, GitRepo>,
    time: u64,
}

impl Repos {
    // `x`, `y` and `z` have no inputs, and `dep` has `x`.
    fn new() -> Self {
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
    fn commit(&mut self, name: &str, inputs: &str) -> String {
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

    fn url(&self, name: &str) -> String {
        format!("git+file://{}", self.repos[name].path().display())
    }

    fn input(&self, path: &str, repo: &str) -> String {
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
        let flat = graph.flatten();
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

// Nix would lock the relative path. This locker cannot, so it must not fall back to
// the input's own declaration. That matters only if the input still exists.
#[test]
fn an_override_that_cannot_be_locked_stops_the_update() {
    for relative in [r#""path:./x""#, "./x"] {
        let mut repos = Repos::new();
        let root = repos.mine("");
        let old = lock(&root);
        let mut old: Value = json(old.lock());
        repos.mine(&format!("inputs.dep.inputs.x.url = {relative};"));
        let mine = &repos.repos["mine"];
        let attrs = json!({ "type": "git", "url": format!("file://{}", mine.path().display()) });
        let attrs = attrs.as_object().unwrap().clone();
        let mut request = |_: &Request<'_>| -> io::Result<io::Empty> { unreachable!() };
        let limits = TarballLimits {
            nar_bytes: MAX_NAR_BYTES,
            entries: MAX_ENTRIES,
        };
        let source = resolve_source(&mut request, &attrs, limits, "mine").unwrap();
        old["nodes"]["mine"]["locked"] = Value::Object(source.locked);
        let locker = FlakeLocker::new(&root, Some(&old.to_string())).update_inputs(["mine/dep"]);
        let err = locker.resolve(offline).unwrap_err().to_string();
        assert!(
            err.contains("input 'mine/dep/x': the override in the flake of input 'mine'")
                && err.contains("relative path"),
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
