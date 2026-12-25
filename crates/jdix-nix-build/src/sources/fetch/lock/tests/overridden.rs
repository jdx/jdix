//! What a lock says about an input that [FlakeLocker::override_input] replaces, as
//! recorded from Nix 2.36.1 with the same flakes: `original` is what the flake of the
//! input declares, and only `locked` is the override.

use super::kept_overrides::Repos;
use super::*;
use serde_json::json;

fn flake(inputs: &str) -> String {
    format!("{{ {inputs} outputs = _: {{ }}; }}")
}

struct Case {
    repos: Repos,
    flake: String,
    lock: Option<String>,
}

impl Case {
    fn new(inputs: impl FnOnce(&Repos) -> String) -> Self {
        let repos = Repos::new();
        let flake = flake(&inputs(&repos));
        Self {
            repos,
            flake,
            lock: None,
        }
    }

    // Start with the lock of the flake as it is.
    fn locked(mut self) -> Self {
        self.lock(&[]);
        self
    }

    fn lock(&mut self, overrides: &[(&str, &str)]) {
        self.lock_with(|locker| {
            overrides.iter().fold(locker, |locker, (input, url)| {
                locker.override_input(input, url)
            })
        });
    }

    fn update(&mut self, inputs: &[&str]) {
        self.lock_with(|locker| locker.update_inputs(inputs));
    }

    fn lock_with(&mut self, set: impl FnOnce(FlakeLocker) -> FlakeLocker) {
        let new = set(FlakeLocker::new(&self.flake, self.lock.as_deref()))
            .resolve(offline)
            .unwrap();
        self.lock = Some(new.lock().to_owned());
    }

    fn url(&self, name: &str) -> String {
        self.repos.url(name)
    }

    fn entry(&self, input: &str) -> Value {
        let lock = json(self.lock.as_deref().unwrap());
        let mut node = &lock["nodes"]["root"];
        for name in input.split('/') {
            let label = node["inputs"][name].as_str();
            node = &lock["nodes"][label.unwrap_or_else(|| panic!("{input} in {lock}"))];
        }
        node.clone()
    }

    // The repositories in the entry of an input.
    #[track_caller]
    fn assert(&self, input: &str, original: &str, locked: &str) {
        let node = self.entry(input);
        for (record, repo) in [("original", original), ("locked", locked)] {
            let url = self.url(repo);
            assert_eq!(node[record]["url"], url["git+".len()..], "{record}: {node}");
        }
    }

    #[track_caller]
    fn assert_follows(&self, target: Value) {
        assert_eq!(self.entry("dep")["inputs"]["x"], target);
    }
}

#[test]
fn an_override_keeps_the_declaration() {
    for locked in [false, true] {
        let mut case = Case::new(|repos| repos.input("a", "x") + &repos.input("b", "y"));
        if locked {
            case = case.locked();
        }
        let z = case.url("z");
        case.lock(&[("a", &z)]);
        case.assert("a", "x", "z");
        // It lasts until the input itself is updated or declared in another way.
        let lock = case.lock.clone();
        case.lock(&[]);
        assert_eq!(case.lock, lock);
        case.update(&["b"]);
        assert_eq!(case.lock, lock);
        case.update(&["a"]);
        case.assert("a", "x", "x");
        case.lock = lock;
        case.flake = flake(&(case.repos.input("a", "y") + &case.repos.input("b", "y")));
        case.lock(&[]);
        case.assert("a", "y", "y");
    }
}

#[test]
fn a_nested_override_keeps_the_declaration_of_that_flake() {
    for locked in [false, true] {
        let mut case = Case::new(|repos| repos.input("dep", "dep"));
        if locked {
            case = case.locked();
        }
        let y = case.url("y");
        case.lock(&[("dep/x", &y)]);
        case.assert("dep/x", "x", "y");
        let lock = case.lock.clone();
        case.lock(&[]);
        assert_eq!(case.lock, lock);
        case.update(&["dep"]);
        case.assert("dep/x", "x", "x");
        // Two at once. The other `dep` declares `z`.
        let inputs = case.repos.input("x", "z");
        case.repos.commit("dep2", &inputs);
        case.lock = lock;
        let dep2 = case.url("dep2");
        case.lock(&[("dep", &dep2), ("dep/x", &y)]);
        case.assert("dep", "dep", "dep2");
        case.assert("dep/x", "z", "y");
    }
}

// `original` cannot be a `follows`. The next lock restores it.
#[test]
fn an_override_of_a_follows_names_itself() {
    let inputs = |repos: &Repos| {
        repos.input("dep", "dep") + &repos.input("y", "y") + r#"inputs.dep.inputs.x.follows = "y";"#
    };
    // The flake of `dep` is read here, and declares `x`.
    let mut case = Case::new(inputs);
    let z = case.url("z");
    case.lock(&[("dep/x", &z)]);
    case.assert("dep/x", "x", "z");
    case.lock(&[]);
    case.assert_follows(json!(["y"]));
    // From here on, it is not read.
    case.lock(&[("dep/x", &z)]);
    case.assert("dep/x", "z", "z");
    case.lock(&[]);
    case.assert_follows(json!(["y"]));

    let mut case = Case::new(|repos| repos.input("y", "y") + r#"inputs.a.follows = "y";"#);
    let z = case.url("z");
    case.lock(&[("a", &z)]);
    case.assert("a", "z", "z");
    case.lock(&[]);
    assert_eq!(
        json(&case.lock.unwrap())["nodes"]["root"]["inputs"]["a"],
        json!(["y"])
    );
}

#[test]
fn an_override_keeps_the_url_of_a_parent_only_from_a_lock() {
    for (locked, original) in [(false, "x"), (true, "y")] {
        let mut case = Case::new(|repos| repos.input("dep", "dep") + &repos.input("dep/x", "y"));
        if locked {
            case = case.locked();
            case.assert("dep/x", "y", "y");
        }
        let z = case.url("z");
        case.lock(&[("dep/x", &z)]);
        case.assert("dep/x", original, "z");
        case.lock(&[]);
        case.assert("dep/x", "y", if locked { "z" } else { "y" });
    }
}

#[test]
fn an_override_is_resolved_each_time() {
    let mut case = Case::new(|repos| repos.input("a", "x"));
    let z = case.url("z");
    case.lock(&[("a", &z)]);
    let rev = case.repos.commit("z", "");
    case.lock(&[]);
    assert_ne!(case.entry("a")["locked"]["rev"], *rev);
    case.lock(&[("a", &z)]);
    assert_eq!(case.entry("a")["locked"]["rev"], *rev);
    case.assert("a", "x", "z");
}

#[test]
fn an_override_replaces_only_the_source() {
    let mut fake = Fake::default();
    let sub = [("flake.nix", LEAF), ("sub/flake.nix", LEAF)];
    fake.github("o", "a", REV_A, &sub);
    fake.github("o", "a", REV_B, &sub);
    fake.github("o", "b", REV_C, &sub);
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("flake.nix"), LEAF).unwrap();
    let local = dir.path().canonicalize().unwrap().display().to_string();
    let github = |rev: &str| json!({ "type": "github", "owner": "o", "repo": "a", "rev": rev });
    let with = |mut attrs: Value, dir: &str| {
        attrs["dir"] = dir.into();
        attrs
    };
    let a = github(REV_A);
    for (declared, original, flake_flag) in [
        (
            format!(r#"url = "github:o/a/{REV_A}";"#),
            a.clone(),
            Value::Null,
        ),
        (
            format!(r#"url = "github:o/a/{REV_A}"; flake = false;"#),
            a.clone(),
            json!(false),
        ),
        (
            format!(r#"url = "github:o/a/{REV_A}?dir=sub";"#),
            with(a, "sub"),
            Value::Null,
        ),
        (
            r#"url = "nixpkgs";"#.to_owned(),
            json!({ "type": "indirect", "id": "nixpkgs" }),
            Value::Null,
        ),
    ] {
        for (reference, locked) in [
            // Another revision of the same repository, another one and a directory.
            (format!("github:o/a/{REV_B}"), github(REV_B)),
            (
                format!("github:o/b/{REV_C}?dir=sub"),
                json!({ "type": "github", "owner": "o", "repo": "b", "rev": REV_C, "dir": "sub" }),
            ),
            (
                format!("path:{local}"),
                json!({ "type": "path", "path": local }),
            ),
        ] {
            let root = flake(&format!("inputs.a = {{ {declared} }};"));
            let new = FlakeLocker::new(&root, None)
                .override_input("a", &reference)
                .resolve(|request| fake.send(request))
                .unwrap();
            let node = &json(new.lock())["nodes"]["a"];
            assert_eq!(node["original"], original, "{declared}");
            assert_eq!(node["flake"], flake_flag, "{declared}");
            for (name, value) in locked.as_object().unwrap() {
                assert_eq!(node["locked"][name], *value, "{declared} {reference}");
            }
            assert_eq!(node["locked"].get("dir"), locked.get("dir"), "{declared}");
            let kept = FlakeLocker::new(&root, Some(new.lock()))
                .resolve(offline)
                .unwrap();
            assert!(!kept.should_write(), "{declared} {reference}");
        }
    }
}

// The entry of a relative path has no source of its own to keep.
#[test]
fn a_relative_path_comes_back_without_the_override() {
    let repos = Repos::new();
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("sub")).unwrap();
    let root = flake(r#"inputs.a.url = "path:./sub";"#);
    std::fs::write(dir.path().join("flake.nix"), &root).unwrap();
    std::fs::write(dir.path().join("sub/flake.nix"), LEAF).unwrap();
    let source = crate::LocalFlake::snapshot(dir.path(), |_| true).unwrap();
    let plain = FlakeLocker::new(&root, None)
        .resolve_with_source(&source, offline)
        .unwrap();
    let over = FlakeLocker::new(&root, Some(plain.lock()))
        .override_input("a", &repos.url("x"))
        .resolve_with_source(&source, offline)
        .unwrap();
    let node = &json(over.lock())["nodes"]["a"];
    assert_eq!(node["original"], json!({ "type": "path", "path": "./sub" }));
    assert_eq!(node["locked"]["type"], "git");
    let back = FlakeLocker::new(&root, Some(over.lock()))
        .resolve_with_source(&source, offline)
        .unwrap();
    assert_eq!(back.lock(), plain.lock());
}

// Earlier releases wrote the override into `original`, too. To Nix and to jdix that is
// another declaration.
#[test]
fn an_old_lock_goes_back_to_the_declaration() {
    let mut case = Case::new(|repos| repos.input("a", "z"));
    case.lock(&[]);
    case.flake = flake(&case.repos.input("a", "x"));
    case.lock(&[]);
    case.assert("a", "x", "x");
}

// Neither record of an entry gives a downloaded flake a local path, nor does one that
// an override replaced.
#[test]
fn a_replaced_reference_is_never_opened() {
    let repos = Repos::new();
    let x = repos.url("x");
    let mut fake = Fake::default();
    // Reading this path fails.
    let dep = flake(r#"inputs.x.url = "path:/work/missing";"#);
    fake.github("o", "dep", REV_A, &[("flake.nix", dep.as_bytes())]);
    let inner = flake(&format!(r#"inputs.y.url = "github:o/leaf/{REV_C}";"#));
    fake.github("o", "inner", REV_B, &[("flake.nix", inner.as_bytes())]);
    fake.github("o", "leaf", REV_C, &[("flake.nix", LEAF)]);
    let root = flake(&format!(r#"inputs.dep.url = "github:o/dep/{REV_A}";"#));
    let over = FlakeLocker::new(&root, None)
        .override_input("dep/x", &format!("github:o/inner/{REV_B}"))
        .resolve(|request| fake.send(request))
        .unwrap();
    let node = &json(over.lock())["nodes"]["x"];
    assert_eq!(
        node["original"],
        json!({ "type": "path", "path": "/work/missing" })
    );
    assert_eq!(node["locked"]["repo"], "inner");
    // An update below it reads what is locked.
    for locker in [
        FlakeLocker::new(&root, Some(over.lock())),
        FlakeLocker::new(&root, Some(over.lock())).update_inputs(["dep/x/y"]),
    ] {
        let kept = locker.resolve(|request| fake.send(request)).unwrap();
        assert_eq!(kept.lock(), over.lock());
        assert_eq!(kept.warnings(), [""; 0]);
    }
    // Neither form can come with a downloaded flake.
    let mut other = json(over.lock());
    other["nodes"]["x"]["original"] =
        json!({ "type": "github", "owner": "o", "repo": "inner", "rev": REV_B });
    other["nodes"]["x"]["locked"] = json!({ "type": "git", "url": &x["git+".len()..] });
    for lock in [over.lock(), &other.to_string()] {
        assert!(downloaded::check_lock(lock).is_err());
        let err = FlakeLocker::new(&root, Some(lock))
            .downloaded_root()
            .resolve(offline)
            .unwrap_err();
        assert!(err.to_string().contains("local path"), "{err}");
        // Nor with the flake of an input.
        fake.github(
            "o",
            "top",
            REV_D,
            &[
                ("flake.nix", root.as_bytes()),
                ("flake.lock", lock.as_bytes()),
            ],
        );
        let top = flake(&format!(r#"inputs.top.url = "github:o/top/{REV_D}";"#));
        let err = FlakeLocker::new(&top, None)
            .resolve(|request| fake.send(request))
            .unwrap_err();
        assert!(err.to_string().contains("local path"), "{err}");
    }
}

// Evaluation in the same command needs no lock that differs from what is declared.
#[test]
fn a_lock_to_evaluate_names_only_the_override() {
    let mut repos = Repos::new();
    repos.commit("dep2", &repos.input("x", "z"));
    let flake = flake(&repos.input("dep", "dep"));
    let resolve = |old: Option<&str>, overrides: &[(&str, String)]| {
        let locker = FlakeLocker::new(&flake, old);
        let set =
            |locker: FlakeLocker, (input, url): &(&str, String)| locker.override_input(input, url);
        let locker = overrides.iter().fold(locker, set);
        locker.resolve(offline).unwrap()
    };
    let plain = resolve(None, &[]);
    assert_eq!(plain.lock_to_evaluate(), plain.lock());
    let overrides = [("dep", repos.url("dep2")), ("dep/x", repos.url("y"))];
    let outcome = resolve(Some(plain.lock()), &overrides);
    let (written, evaluated) = (json(outcome.lock()), json(outcome.lock_to_evaluate()));
    for (label, declared, url) in [("dep", "dep", "dep2"), ("x", "z", "y")] {
        let file = |name: &str| json!(repos.url(name).trim_start_matches("git+"));
        assert_eq!(written["nodes"][label]["original"]["url"], file(declared));
        assert_eq!(evaluated["nodes"][label]["original"]["url"], file(url));
        assert_eq!(
            evaluated["nodes"][label]["locked"],
            written["nodes"][label]["locked"]
        );
    }
}

/// A lock doesn't say who replaced a source with a local one: the user, or whoever wrote
/// the file. So nothing below it is resolved until the command line names it again.
#[test]
fn a_kept_local_override_has_to_be_named_again_to_update_below_it() {
    let mut repos = Repos::new();
    let repo = |time| {
        let repo = GitRepo::new();
        let sub = flake(&repos.input("q", "x"));
        let dep = flake(&(repos.input("x", "x") + r#"inputs.s.url = "path:./s"; "#));
        repo.commit(
            &[
                ("flake.nix", dep.as_bytes()),
                ("s/flake.nix", sub.as_bytes()),
            ],
            time,
        );
        repo
    };
    let dep = repo(TIME);
    let git = format!("git+file://{}", dep.path().display());
    let path = git.replace("git+file://", "path:");
    let mid = flake(&format!(r#"inputs.dep.url = "github:o/dep/{REV_A}";"#));
    let mid_repo = GitRepo::new();
    mid_repo.commit(&[("flake.nix", mid.as_bytes())], TIME);
    let mid_url = format!("git+file://{}", mid_repo.path().display());

    let remote = format!("github:o/dep/{REV_A}");
    let other = repos.url("z");
    let plain = |url: &str| flake(&format!(r#"inputs.dep.url = "{url}";"#));
    // Of one of the user's flakes that is in the lock as declared.
    let nested = plain(&mid_url);
    let mut cases = Vec::new();
    for reference in [&git, &path] {
        cases.extend([
            (plain(&remote), "dep", reference),
            (plain(&other), "dep", reference),
            (nested.clone(), "dep/dep", reference),
        ]);
    }
    let locks: Vec<_> = cases
        .iter()
        .map(|(root, input, reference)| {
            let locker = FlakeLocker::new(root, None).override_input(input, reference);
            locker.resolve(offline).unwrap().lock().to_owned()
        })
        .collect();
    let old = json(&locks[0])["nodes"]["x"]["locked"]["rev"].clone();
    let new = repos.commit("x", "");
    assert_ne!(old, new);
    for ((root, input, reference), lock) in cases.iter().zip(&locks) {
        // Without an update, all stays as it is.
        let kept = FlakeLocker::new(root, Some(lock)).resolve(offline).unwrap();
        assert_eq!(kept.lock(), lock);
        for below in ["x", "s", "s/q"] {
            let below = format!("{input}/{below}");
            let update = || FlakeLocker::new(root, Some(lock)).update_inputs([&*below]);
            let err = update().resolve(offline).unwrap_err().to_string();
            assert!(
                err.contains(&format!("input '{below}': flake.lock has")),
                "{err}"
            );
            let again = format!("pass --override-input {input} REFERENCE again");
            assert!(err.contains(&again), "{err}");
            // As the message says.
            let updated = update().override_input(input, reference);
            let updated = updated.resolve(offline).unwrap();
            assert!(updated.lock().contains(&new), "{below} {}", updated.lock());
        }
    }
}

/// The same lock from somebody else, with a path that nobody named on this machine.
/// Nothing opens it, and the error is not the one from reading it.
#[test]
fn a_local_path_that_only_the_lock_names_is_never_opened() {
    let repos = Repos::new();
    let root = flake(&format!(r#"inputs.dep.url = "github:o/dep/{REV_A}";"#));
    let over = |reference: &str| {
        let locker = FlakeLocker::new(&root, None).override_input("dep", reference);
        locker.resolve(offline).unwrap().lock().to_owned()
    };
    let lock = over(&repos.url("dep"));
    let missing = "file:///work/missing";
    let mut foreign = json(&lock);
    foreign["nodes"]["dep"]["locked"]["url"] = missing.into();
    let foreign = foreign.to_string();
    let follows = format!(
        r#"{{ inputs.dep.url = "github:o/dep/{REV_A}"; {}
           inputs.dep.inputs.x.follows = "y"; outputs = _: {{ }}; }}"#,
        repos.input("y", "y")
    );
    let refused = |locker: FlakeLocker| {
        let err = locker.resolve(offline).unwrap_err().to_string();
        assert!(err.contains(missing), "{err}");
        assert!(
            err.contains("pass --override-input dep REFERENCE again"),
            "{err}"
        );
    };
    refused(FlakeLocker::new(&root, Some(&foreign)).update_inputs(["dep/x"]));
    let kept = FlakeLocker::new(&root, Some(&foreign))
        .resolve(offline)
        .unwrap();
    assert_eq!(json(kept.lock()), json(&foreign));
    // An input that no longer follows another needs the flake of `dep` too.
    let locker = FlakeLocker::new(&follows, Some(&foreign));
    let following = locker.resolve(offline).unwrap().lock().to_owned();
    refused(FlakeLocker::new(&root, Some(&following)));
    let again = FlakeLocker::new(&root, Some(&following))
        .override_input("dep", &repos.url("dep"))
        .resolve(offline)
        .unwrap();
    assert_eq!(json(again.lock()), json(&lock));
    // In a downloaded flake, all of it is refused, also without an update.
    let downloaded = FlakeLocker::new(&root, Some(&foreign)).downloaded_root();
    let err = downloaded.resolve(offline).unwrap_err().to_string();
    assert!(err.contains("local path"), "{err}");
}
