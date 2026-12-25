//! Whose reference each entry has, for every way in which an input can get one.

use super::*;
use crate::LocalFlake;
use crate::sources::fetch::lock::origin::Entry;
use serde_json::json;

fn flake(inputs: &str) -> String {
    format!("{{ {inputs} outputs = _: {{ }}; }}")
}

fn names(path: &str) -> Vec<String> {
    path.split('/').map(str::to_owned).collect()
}

// The new lock, and the entry at each input path.
struct Resolved {
    lock: Value,
    entries: BTreeMap<String, Entry>,
}

fn resolve(
    locker: &FlakeLocker,
    source: Option<&LocalFlake>,
    fake: &Fake,
) -> Result<Resolved, BuildError> {
    let source = source.map(|source| (source.source().unwrap(), source.flake_dir()));
    let (resolver, _) = locker.compute(source.as_ref(), |request| fake.send(request))?;
    let mut entries = BTreeMap::new();
    let mut open = vec![(ROOT, Vec::new())];
    while let Some((id, path)) = open.pop() {
        for (name, edge) in &resolver.graph.nodes[id].inputs {
            if let Edge::Node(child) = edge {
                let path = [path.as_slice(), std::slice::from_ref(name)].concat();
                entries.insert(path.join("/"), resolver.entries[*child].clone());
                open.push((*child, path));
            }
        }
    }
    let lock = json(&resolver.graph.serialize());
    Ok(Resolved { lock, entries })
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Declarer {
    Root,
    // A flake that the root names by a local path.
    User,
    Download,
    // Below another one.
    DeepDownload,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Relative,
    Path,
    Git,
    Registry,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Route {
    FirstLock,
    Follows,
    Kept,
    Update,
    UpdateBelow,
    CommandLine,
}

use {Declarer::*, Kind::*, Route::*};

// The input `s` of the download `far` or, for [DeepDownload], of the download
// `far/deep`. The flake `s` has the input `leaf`, a local repository.
struct Case {
    fake: Fake,
    dir: tempfile::TempDir,
    root: String,
    reference: String,
    input: &'static str,
    // The input path of the flake that names the reference.
    named_by: &'static str,
    old: Value,
    // Both have what `s` has.
    _git: GitRepo,
    _leaf: GitRepo,
}

impl Case {
    fn new(declarer: Declarer, kind: Kind) -> Self {
        let leaf = GitRepo::new();
        leaf.commit(&[("flake.nix", LEAF)], TIME);
        let leaf_url = format!("git+file://{}", leaf.path().display());
        let s = flake(&format!(r#"inputs.leaf.url = "{leaf_url}";"#));
        let git = GitRepo::new();
        git.commit(&[("flake.nix", s.as_bytes())], TIME);
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path().canonicalize().unwrap();
        for sub in ["s", "mine/s"] {
            std::fs::create_dir_all(top.join(sub)).unwrap();
            std::fs::write(top.join(sub).join("flake.nix"), &s).unwrap();
        }
        let reference = match kind {
            Relative => "path:./s".to_owned(),
            Path => format!("path:{}", top.join("s").display()),
            Git => format!("git+file://{}", git.path().display()),
            Registry => "zed".to_owned(),
        };
        let (input, named_by) = match declarer {
            Root => ("far/s", ""),
            User => ("mine/far/s", "mine"),
            Download => ("far/s", "far"),
            DeepDownload => ("far/deep/s", "far/deep"),
        };

        let mut fake = Fake::default();
        let mut serve = |repo: &str, inputs: &str| {
            let text = flake(inputs);
            let files = [("flake.nix", text.as_str()), ("s/flake.nix", &s)];
            let (tarball, hash) = relative_parents::nested_tarball(&files);
            let url = format!("https://github.com/o/{repo}/archive/{REV_A}.tar.gz");
            fake.bodies.insert(url, tarball);
            let pin = json!({ "type": "github", "owner": "o", "repo": repo, "rev": REV_A });
            let mut locked = pin.clone();
            locked["narHash"] = hash.into();
            json!({ "original": pin, "locked": locked })
        };
        let declaration = match kind {
            Relative => r#"{ type = "path"; path = "./s"; }"#.to_owned(),
            _ => format!(r#"{{ url = "{reference}"; }}"#),
        };
        let own = format!("inputs.s = {declaration};");
        let rule = format!("inputs.far.inputs.s = {declaration};");
        let far = format!(r#"inputs.far.url = "github:o/far/{REV_A}";"#);
        let mut nodes = json!({ "root": {} });
        let mut chain = vec!["root"];
        let mut root = match declarer {
            Root => {
                nodes["far"] = serve("far", r#"inputs.s.url = "github:o/none";"#);
                format!("{far} {rule}")
            }
            User => {
                nodes["far"] = serve("far", r#"inputs.s.url = "github:o/none";"#);
                let mine = flake(&format!("{far} {rule}"));
                std::fs::write(top.join("mine/flake.nix"), mine).unwrap();
                let source = LocalFlake::snapshot(&top.join("mine"), |_| true).unwrap();
                let mine = json!({ "type": "path", "path": top.join("mine") });
                let mut locked = mine.clone();
                locked["narHash"] = source.nar_hash().into();
                nodes["mine"] = json!({ "original": mine, "locked": locked });
                chain.push("mine");
                format!(
                    r#"inputs.mine.url = "path:{}";"#,
                    top.join("mine").display()
                )
            }
            Download => {
                nodes["far"] = serve("far", &own);
                far
            }
            DeepDownload => {
                nodes["deep"] = serve("deep", &own);
                let deep = format!(r#"inputs.deep.url = "github:o/deep/{REV_A}";"#);
                nodes["far"] = serve("far", &deep);
                far
            }
        };
        root = flake(&root);
        std::fs::write(top.join("flake.nix"), &root).unwrap();
        chain.push("far");
        if declarer == DeepDownload {
            chain.push("deep");
        }
        // The entries of `s` and `leaf`, as a lock of `s` alone has them.
        let alone = match kind {
            Relative | Registry => format!("git+file://{}", git.path().display()),
            Path | Git => reference.clone(),
        };
        let alone = FlakeLocker::new(&flake(&format!(r#"inputs.s.url = "{alone}";"#)), None)
            .resolve(offline)
            .unwrap();
        let mut alone = json(alone.lock());
        nodes["leaf"] = alone["nodes"]["leaf"].take();
        nodes["s"] = alone["nodes"]["s"].take();
        let pin = json!({ "type": "path", "path": "./s" });
        match kind {
            Relative => {
                let parent: Vec<_> = named_by
                    .split('/')
                    .filter(|name| !name.is_empty())
                    .collect();
                nodes["s"] = json!({ "original": pin, "locked": pin, "parent": parent });
            }
            Registry => {
                nodes["s"] = serve("zed", "");
                nodes["s"]["original"] = json!({ "type": "indirect", "id": "zed" });
            }
            Path | Git => {}
        }
        nodes["s"]["inputs"] = json!({ "leaf": "leaf" });
        chain.push("s");
        for pair in chain.windows(2) {
            nodes[pair[0]]["inputs"][pair[1]] = pair[1].into();
        }
        let old = json!({ "version": 7, "root": "root", "nodes": nodes });
        Self {
            fake,
            dir,
            root,
            reference,
            input,
            named_by,
            old,
            _git: git,
            _leaf: leaf,
        }
    }

    fn run(&self, route: Route) -> Result<Resolved, BuildError> {
        let old = self.old.to_string();
        let kept = FlakeLocker::new(&self.root, Some(&old));
        let mut source = LocalFlake::snapshot(self.dir.path(), |_| true).unwrap();
        let locker = match route {
            FirstLock => FlakeLocker::new(&self.root, None),
            Follows => {
                let follows = format!(r#"inputs.z.follows = "{}"; outputs ="#, self.input);
                let root = self.root.replace("outputs =", &follows);
                std::fs::write(self.dir.path().join("flake.nix"), &root).unwrap();
                source = LocalFlake::snapshot(self.dir.path(), |_| true).unwrap();
                FlakeLocker::new(&root, None)
            }
            Kept => kept,
            Update => kept.update_inputs([self.input]),
            UpdateBelow => kept.update_inputs([format!("{}/leaf", self.input)]),
            CommandLine => kept.override_input(self.input, &self.reference),
        };
        resolve(&locker, Some(&source), &self.fake)
    }
}

#[derive(Debug, PartialEq)]
enum Expected {
    // Whether the reference and the flake `s` count as downloaded.
    Locked(bool, bool),
    // Only the user can name a local path.
    Refused,
    Unsupported(&'static str),
}

fn expected(declarer: Declarer, kind: Kind, route: Route) -> Expected {
    use Expected::*;
    let user = matches!(declarer, Root | User);
    let local = kind != Registry;
    match route {
        FirstLock | Follows | Update if kind == Registry => Unsupported("registry"),
        FirstLock | Follows | Update if user => Locked(false, false),
        // The relative `s` of a download is part of it, but names the local `leaf`.
        FirstLock | Follows | Update => Refused,
        // Nothing reads the user's flake, so the lock alone doesn't show that it has the
        // reference.
        Kept => {
            let certain = declarer == Root;
            Locked(!certain, !certain || !local)
        }
        // `s` names `leaf`.
        UpdateBelow if user && local => Locked(false, false),
        UpdateBelow => Refused,
        CommandLine if kind == Relative => Unsupported("can only be an input of a flake"),
        CommandLine => Locked(false, !local),
    }
}

#[test]
fn every_entry_has_the_origin_of_its_reference() {
    for declarer in [Root, User, Download, DeepDownload] {
        for kind in [Relative, Path, Git, Registry] {
            for route in [FirstLock, Follows, Kept, Update, UpdateBelow, CommandLine] {
                let case = Case::new(declarer, kind);
                let label = format!("{declarer:?} {kind:?} {route:?}");
                let expected = expected(declarer, kind, route);
                let resolved = match case.run(route) {
                    Ok(resolved) => resolved,
                    Err(err) => {
                        let err = err.to_string();
                        let reason = match expected {
                            Expected::Refused
                                if route == UpdateBelow || route == Update && kind != Relative =>
                            {
                                "cannot update the local path"
                            }
                            Expected::Refused => "only your own flakes can name local paths",
                            Expected::Unsupported(reason) => reason,
                            Expected::Locked(..) => panic!("{label}: {err}"),
                        };
                        assert!(err.contains(reason), "{label}: {err}");
                        continue;
                    }
                };
                let entry = &resolved.entries[case.input];
                let found = Expected::Locked(entry.origin.downloaded, entry.downloaded);
                assert_eq!(found, expected, "{label}");
                let named_by: Vec<String> = match case.named_by {
                    "" => Vec::new(),
                    path => names(path),
                };
                match &entry.origin.flake {
                    None => assert_eq!(route, CommandLine, "{label}"),
                    // For the user's flake that nothing reads, the nearest download.
                    Some(flake) if route == Kept && declarer == User && kind != Relative => {
                        assert_eq!(**flake, *names("mine/far"), "{label}");
                    }
                    Some(flake) => assert_eq!(**flake, *named_by, "{label}"),
                }
                if kind == Relative {
                    let parent = &resolved.lock["nodes"]["s"]["parent"];
                    assert_eq!(*parent, json!(named_by), "{label}");
                }
                assert!(!resolved.entries.contains_key("z"), "{label}");
            }
        }
    }
}

// The root and `far` name the same relative path for `far/sub`, each for a directory of
// its own. The lock of `far` has an entry for its own.
#[test]
fn the_same_relative_path_is_part_of_the_flake_that_names_it() {
    let local = GitRepo::new();
    local.commit(&[("flake.nix", LEAF)], TIME);
    let local = format!("git+file://{}", local.path().display());
    let ours = format!("github:o/ours/{REV_C}");
    let sub = |x: &str| {
        flake(&format!(
            r#"inputs.dep.url = "github:o/dep"; inputs.dep.inputs.x.url = "{x}";"#
        ))
    };
    let relative = r#"{ type = "path"; path = "./sub"; };"#;
    for (more, x) in [("inputs.far.inputs.sub", Some("ours")), ("", None)] {
        let mut fake = Fake::default();
        for repo in ["ours", "x"] {
            fake.github("o", repo, REV_C, &[("flake.nix", LEAF)]);
        }
        fake.github("o", "dep", REV_A, &[("flake.nix", LEAF)]);
        fake.head("o", "dep", REV_A);
        let dep = FlakeLocker::new(&flake(r#"inputs.dep.url = "github:o/dep";"#), None)
            .resolve(|request| fake.send(request))
            .unwrap();
        let pin = json!({ "type": "path", "path": "./sub" });
        let mut lock = json(dep.lock());
        lock["nodes"]["root"]["inputs"] = json!({ "sub": "sub" });
        lock["nodes"]["sub"] =
            json!({ "original": pin, "locked": pin, "parent": [], "inputs": { "dep": "dep" } });
        let (tarball, _) = relative_parents::nested_tarball(&[
            ("flake.nix", &flake(&format!("inputs.sub = {relative}"))),
            ("flake.lock", &lock.to_string()),
            ("sub/flake.nix", &sub(&local)),
        ]);
        let url = format!("https://github.com/o/far/archive/{REV_A}.tar.gz");
        fake.bodies.insert(url, tarball);

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let rule = match more {
            "" => String::new(),
            more => format!("{more} = {relative}"),
        };
        let root = flake(&format!(
            r#"inputs.far.url = "github:o/far/{REV_A}"; {rule}"#
        ));
        std::fs::write(dir.path().join("flake.nix"), &root).unwrap();
        std::fs::write(dir.path().join("sub/flake.nix"), sub(&ours)).unwrap();
        let source = LocalFlake::snapshot(dir.path(), |_| true).unwrap();

        let first = resolve(&FlakeLocker::new(&root, None), None, &fake).unwrap();
        let user = x.is_some();
        let parent = if user { json!([]) } else { json!(["far"]) };
        assert_eq!(first.lock["nodes"]["sub"]["parent"], parent);
        assert_eq!(first.entries["far/sub"].downloaded, !user);
        assert!(first.entries["far/sub/dep"].origin.downloaded);

        // Now `dep` has an input.
        let dep = flake(&format!(r#"inputs.x.url = "github:o/x/{REV_C}";"#));
        fake.github("o", "dep", REV_B, &[("flake.nix", dep.as_bytes())]);
        fake.head("o", "dep", REV_B);
        // With its source, the root's own `sub` gives the inputs, and not the lock of
        // `far`.
        let full = resolve(&FlakeLocker::new(&root, None), Some(&source), &fake).unwrap();
        assert_eq!(full.lock["nodes"]["sub"]["parent"], parent);
        let rev = if user { REV_B } else { REV_A };
        assert_eq!(full.lock["nodes"]["dep"]["locked"]["rev"], rev);
        assert_eq!(full.entries["far/sub/dep"].origin.downloaded, !user);

        let check = |new: &Result<Resolved, BuildError>| match (x, new) {
            (Some(x), Ok(new)) => {
                assert_eq!(new.lock["nodes"]["sub"]["parent"], parent);
                assert_eq!(new.lock["nodes"]["x"]["original"]["repo"], x);
            }
            (None, Err(err)) => {
                let err = err.to_string();
                assert!(
                    err.contains("only your own flakes can name local paths"),
                    "{err}"
                );
            }
            (_, Ok(new)) => panic!("{}", new.lock),
            (_, Err(err)) => panic!("{err}"),
        };
        let old = first.lock.to_string();
        let locker = FlakeLocker::new(&root, Some(&old)).update_inputs(["far/sub/dep"]);
        check(&resolve(&locker, Some(&source), &fake));
        // An entry that is part of the other flake is not used, but resolved again.
        let mut old = first.lock.clone();
        old["nodes"]["sub"]["parent"] = if user { json!(["far"]) } else { json!([]) };
        let locker = FlakeLocker::new(&root, Some(&old.to_string())).update_inputs(["far/sub/dep"]);
        check(&resolve(&locker, Some(&source), &fake));
    }
}
