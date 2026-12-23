//! Which flakes can name absolute local paths as inputs.

use super::*;

// A directory and a repository, each holding a flake that would lock.
struct Local {
    dir: tempfile::TempDir,
    repo: GitRepo,
}

impl Local {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("flake.nix"), LEAF).unwrap();
        let repo = GitRepo::new();
        repo.commit(&[("flake.nix", LEAF)], TIME);
        Self { dir, repo }
    }

    fn dir(&self) -> String {
        self.dir
            .path()
            .canonicalize()
            .unwrap()
            .display()
            .to_string()
    }

    fn repo(&self) -> String {
        self.repo.path().display().to_string()
    }
}

fn declare(input: &str) -> String {
    format!("{{ inputs.x = {input}; outputs = _: {{ }}; }}")
}

fn github(repo: &str, rev: &str) -> String {
    format!("github:o/{repo}/{rev}")
}

fn dep_url() -> String {
    github("dep", REV_A)
}

// The user's flake, with the downloaded flake `dep` as its input.
fn user(more: &str) -> String {
    format!(
        r#"{{ inputs.dep.url = "{}"; {more} outputs = _: {{ }}; }}"#,
        dep_url()
    )
}

fn serve(dep: &[(&str, &[u8])]) -> Fake {
    let mut fake = Fake::default();
    fake.github("o", "dep", REV_A, dep);
    fake
}

fn refusal(fake: &Fake, locker: &FlakeLocker) -> String {
    match locker.resolve(|request| fake.send(request)) {
        Ok(outcome) => panic!("locked: {}", outcome.lock()),
        Err(err) => err.to_string(),
    }
}

fn assert_refused(err: &str, input: &str, flake: &str) {
    let flake = match flake {
        "" => "the downloaded flake itself".to_owned(),
        path => format!("the downloaded flake of input '{path}'"),
    };
    assert!(
        err.contains(&format!("input '{input}': the local path")),
        "{err}"
    );
    assert!(err.contains(&format!("comes from {flake},")), "{err}");
}

// Refuse the input `x` wherever a downloaded flake can declare it. `check` gets
// the error, the input's path and the path of the declaring flake.
fn everywhere(input: &str, check: impl Fn(&str, &str, &str)) {
    let declaring = declare(input);
    let dep = declaring.as_bytes();

    // An input of the user's flake.
    let fake = serve(&[("flake.nix", dep)]);
    let err = refusal(&fake, &FlakeLocker::new(&user(""), None));
    check(&err, "dep/x", "dep");
    let err = refusal(&fake, &FlakeLocker::new(&user(""), None).update_all());
    check(&err, "dep/x", "dep");
    assert!(
        fake.take_log().iter().all(|url| url.contains("/o/dep/")),
        "{input}"
    );

    // The top-level flake itself.
    let root = FlakeLocker::new(&declaring, None).downloaded_root();
    check(&refusal(&Fake::default(), &root), "x", "");

    // An input of an input.
    let mid = format!(
        r#"{{ inputs.mid.url = "{}"; outputs = _: {{ }}; }}"#,
        github("mid", REV_B)
    );
    let mut fake = serve(&[("flake.nix", mid.as_bytes())]);
    fake.github("o", "mid", REV_B, &[("flake.nix", dep)]);
    let err = refusal(&fake, &FlakeLocker::new(&user(""), None));
    check(&err, "dep/mid/x", "dep/mid");

    // A downloaded input of the user's local flake.
    let local = tempfile::tempdir().unwrap();
    std::fs::write(local.path().join("flake.nix"), user("")).unwrap();
    let top = format!(
        r#"{{ inputs.mine.url = "path:{}"; outputs = _: {{ }}; }}"#,
        local.path().canonicalize().unwrap().display()
    );
    let fake = serve(&[("flake.nix", dep)]);
    let err = refusal(&fake, &FlakeLocker::new(&top, None));
    check(&err, "mine/dep/x", "mine/dep");
}

#[test]
fn a_downloaded_flake_cannot_name_a_local_path() {
    let local = Local::new();
    let (dir, repo) = (local.dir(), local.repo());
    let encoded = dir.replace('/', "%2F");
    let head = local.repo.head_ref();
    let missing = format!("{dir}/missing");
    for input in [
        format!(r#"{{ url = "path:{dir}"; }}"#),
        format!(r#"{{ url = "path:{dir}"; flake = false; }}"#),
        format!(r#"{{ url = "path:{encoded}"; }}"#),
        format!(r#"{{ url = "path://{dir}"; }}"#),
        format!(r#"{{ url = "path:{dir}?dir=."; }}"#),
        format!(
            r#"{{ url = "path:{dir}/../{}"; }}"#,
            dir.rsplit('/').next().unwrap()
        ),
        format!(r#"{{ url = "path:/proc/self/root{dir}"; }}"#),
        r#"{ url = "path:/proc/self/cwd"; flake = false; }"#.to_owned(),
        format!(r#"{{ type = "path"; path = "{dir}"; }}"#),
        // A path that does not exist gives the same error: nothing opened it.
        format!(r#"{{ url = "path:{missing}"; }}"#),
        format!(r#"{{ url = "git+file://{repo}"; }}"#),
        format!(r#"{{ url = "git+file://{repo}"; flake = false; }}"#),
        format!(r#"{{ url = "git+file://{repo}?ref={head}"; }}"#),
        format!(r#"{{ url = "git+file://{repo}?shallow=1"; }}"#),
        format!(r#"{{ url = "git+file:///proc/self/root{repo}"; }}"#),
        r#"{ url = "git+file:///proc/self/cwd"; }"#.to_owned(),
        r#"{ url = "git+file:///%2e%2e/repo"; }"#.to_owned(),
        r#"{ url = "git+file://~/repo"; }"#.to_owned(),
        format!(r#"{{ url = "git+file://localhost{repo}"; }}"#),
        format!(r#"{{ url = "git+file://{missing}"; }}"#),
        // Attributes beside a URL replace the ones it implies.
        format!(r#"{{ type = "git"; url = "git+file://{repo}"; }}"#),
        r#"{ type = "tarball"; url = "git+file:///srv/a.tar.gz"; }"#.to_owned(),
        r#"{ type = "file"; url = "git+file:///srv/a"; flake = false; }"#.to_owned(),
        format!(r#"{{ type = "path"; path = "{dir}"; url = "github:o/x"; }}"#),
    ] {
        everywhere(&input, |err, x, flake| {
            assert_refused(err, x, flake);
        });
    }
}

// These have never been read as inputs of any flake. The error must still say
// which input of which flake it is about.
#[test]
fn an_unsupported_reference_names_its_input_and_flake() {
    let local = Local::new();
    let dir = local.dir();
    let mut inputs: Vec<String> = ["git", "tarball", "file"]
        .iter()
        .flat_map(|kind| {
            [
                "file:///srv/a",
                "FILE:///srv/a",
                "file:/srv/a",
                "/srv/a",
                "~/a",
            ]
            .map(|url| format!(r#"{{ type = "{kind}"; url = "{url}"; }}"#))
        })
        .collect();
    inputs.push(r#"{ type = "indirect"; id = "flake"; }"#.to_owned());
    for url in [
        dir.as_str(),
        "~/flake",
        "./flake",
        "../../flake",
        "path:~/flake",
        "path:./flake",
        "path:../../flake",
        "path:%2e%2e/flake",
        "path:%7E/flake",
        "file:///srv/a",
        "file:/srv/a.tar.gz",
        "file+file:///srv/a",
        "tarball+file:///srv/a.tar.gz",
        "git+file:/srv/repo",
        "git+file:repo",
        "git+path:/srv/repo",
        // jdix never reads a registry, so no name can lead to a local path.
        "flake",
        "flake:flake",
    ] {
        inputs.push(format!(r#"{{ url = "{url}"; }}"#));
    }
    for input in inputs {
        everywhere(&input, |err, x, flake| {
            let named = err.contains(&format!("input '{x}'"))
                || err.contains("input 'x'")
                    && (flake.is_empty() || err.contains(&format!("input '{flake}'")));
            assert!(named, "{input}: {err}");
        });
    }
    // A relative path without a lock entry is not looked up either.
    for path in ["./sub", "../../sub", "~/sub"] {
        let input = format!(r#"{{ type = "path"; path = "{path}"; }}"#);
        everywhere(&input, |err, x, _| {
            assert!(
                err.contains(&format!("input '{x}': relative path")),
                "{err}"
            );
        });
    }
}

#[test]
fn a_downloaded_override_cannot_name_a_local_path() {
    let local = Local::new();
    let mid = declare(&format!(r#"{{ url = "{}"; }}"#, github("none", REV_C)));
    for url in [
        format!("path:{}", local.dir()),
        format!("git+file://{}", local.repo()),
    ] {
        let dep = format!(
            r#"{{ inputs.mid.url = "{}"; inputs.mid.inputs.x.url = "{url}"; outputs = _: {{ }}; }}"#,
            github("mid", REV_B)
        );
        let mut fake = serve(&[("flake.nix", dep.as_bytes())]);
        fake.github("o", "mid", REV_B, &[("flake.nix", mid.as_bytes())]);
        let err = refusal(&fake, &FlakeLocker::new(&user(""), None));
        assert_refused(&err, "dep/mid/x", "dep");
        // Nor below a local flake that the user puts there.
        let mine = tempfile::tempdir().unwrap();
        std::fs::write(mine.path().join("flake.nix"), &mid).unwrap();
        let flake = user(&format!(
            r#"inputs.dep.inputs.mid.url = "path:{}";"#,
            mine.path().canonicalize().unwrap().display()
        ));
        let err = refusal(&fake, &FlakeLocker::new(&flake, None));
        assert_refused(&err, "dep/mid/x", "dep");
    }
}

#[test]
fn follows_cannot_lead_to_a_local_path_of_a_downloaded_flake() {
    let local = Local::new();
    let url = format!("path:{}", local.dir());
    let dep =
        format!(r#"{{ inputs.x.follows = "z"; inputs.z.url = "{url}"; outputs = _: {{ }}; }}"#);
    let fake = serve(&[("flake.nix", dep.as_bytes())]);
    let err = refusal(&fake, &FlakeLocker::new(&user(""), None));
    assert_refused(&err, "dep/z", "dep");
    let flake = user(r#"inputs.mine.follows = "dep/z";"#);
    let err = refusal(&fake, &FlakeLocker::new(&flake, None));
    assert_refused(&err, "dep/z", "dep");
    // A follows path is relative to the flake that declares it, so it cannot
    // name an input that only the user's flake has.
    let dep = r#"{ inputs.x.follows = "mine"; outputs = _: { }; }"#;
    let fake = serve(&[("flake.nix", dep.as_bytes())]);
    let flake = user(&format!(r#"inputs.mine.url = "{url}";"#));
    let err = refusal(&fake, &FlakeLocker::new(&flake, None));
    assert!(err.contains("which is not an input"), "{err}");
}

// A lock with the input `x`, or with `x` below the input `mid`.
fn lock_with(x: Value, below_mid: bool) -> String {
    let mut nodes = serde_json::json!({ "root": { "inputs": { "x": "x" } }, "x": x });
    if below_mid {
        nodes["root"] = json(r#"{ "inputs": { "mid": "mid" } }"#);
        nodes["mid"] = serde_json::json!({
            "inputs": { "x": "x" },
            "original": { "type": "github", "owner": "o", "repo": "mid", "rev": REV_B },
            "locked": { "type": "github", "owner": "o", "repo": "mid", "rev": REV_B,
                "narHash": "sha256-m", "lastModified": 1 },
        });
    }
    serde_json::json!({ "nodes": nodes, "root": "root", "version": 7 }).to_string()
}

#[test]
fn a_downloaded_lock_cannot_name_a_local_path() {
    let local = Local::new();
    let (dir, repo) = (local.dir(), local.repo());
    let path = serde_json::json!({ "type": "path", "path": dir });
    let git = serde_json::json!({ "type": "git", "url": format!("file://{repo}") });
    let forge = serde_json::json!({ "type": "github", "owner": "o", "repo": "x", "rev": REV_C });
    let indirect = serde_json::json!({ "type": "indirect", "id": "x" });
    let mid = format!(
        r#"{{ inputs.mid.url = "{}"; outputs = _: {{ }}; }}"#,
        github("mid", REV_B)
    );
    for (original, locked, input) in [
        (&path, &path, format!(r#"{{ url = "path:{dir}"; }}"#)),
        (&git, &git, format!(r#"{{ url = "git+file://{repo}"; }}"#)),
        // Resolved through a registry, or not what was declared at all.
        (&indirect, &path, r#"{ url = "x"; }"#.to_owned()),
        (&indirect, &git, r#"{ url = "x"; }"#.to_owned()),
        (
            &forge,
            &path,
            format!(r#"{{ url = "{}"; }}"#, github("x", REV_C)),
        ),
    ] {
        let mut locked = locked.clone();
        locked["narHash"] = "sha256-x".into();
        locked["lastModified"] = 1.into();
        let node = serde_json::json!({ "original": original, "locked": locked });
        for (flake, below_mid) in [(declare(&input), false), (mid.clone(), true)] {
            let lock = lock_with(node.clone(), below_mid);
            let fake = serve(&[
                ("flake.nix", flake.as_bytes()),
                ("flake.lock", lock.as_bytes()),
            ]);
            let err = refusal(&fake, &FlakeLocker::new(&user(""), None));
            if below_mid {
                assert_refused(&err, "dep/mid/x", "dep/mid");
            } else {
                assert_refused(&err, "dep/x", "dep");
            }
        }
    }

    // The user's own reference to the same input does not use that entry.
    let mut locked = git.clone();
    locked["narHash"] = "sha256-x".into();
    locked["rev"] = REV_D.into();
    let lock = lock_with(
        serde_json::json!({ "original": git, "locked": locked }),
        false,
    );
    let flake = declare(&format!(r#"{{ url = "git+file://{repo}"; }}"#));
    let fake = serve(&[
        ("flake.nix", flake.as_bytes()),
        ("flake.lock", lock.as_bytes()),
    ]);
    let outcome = FlakeLocker::new(&user(""), None)
        .override_input("dep/x", &format!("git+file://{repo}"))
        .resolve(|request| fake.send(request))
        .unwrap();
    let locked = &json(outcome.lock())["nodes"]["x"]["locked"];
    assert_ne!(locked["rev"], REV_D);
}

#[test]
fn a_link_in_a_downloaded_tree_does_not_lead_to_a_local_flake() {
    let local = Local::new();
    let mut tar = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_ustar();
    header.set_entry_type(tar::EntryType::Directory);
    header.set_mode(0o755);
    header.set_size(0);
    tar.append_data(&mut header, "repo/", io::empty()).unwrap();
    let mut header = tar::Header::new_ustar();
    header.set_entry_type(tar::EntryType::Symlink);
    header.set_mode(0o777);
    header.set_size(0);
    tar.append_link(&mut header, "repo/sub", local.dir())
        .unwrap();
    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(&tar.into_inner().unwrap()).unwrap();
    let mut fake = Fake::default();
    fake.bodies.insert(
        format!("https://github.com/o/dep/archive/{REV_A}.tar.gz"),
        gz.finish().unwrap(),
    );
    for dir in ["sub", "../..", "sub/../../.."] {
        let flake = user("").replace(&dep_url(), &format!("{}?dir={dir}", dep_url()));
        let err = refusal(&fake, &FlakeLocker::new(&flake, None));
        assert!(err.contains("input 'dep'"), "{dir}: {err}");
    }
}

#[test]
fn the_users_own_flakes_can_name_local_paths() {
    let local = Local::new();
    let (dir, repo) = (local.dir(), local.repo());
    let mine = tempfile::tempdir().unwrap();
    std::fs::write(
        mine.path().join("flake.nix"),
        format!(
            r#"{{ inputs.a.url = "path:{dir}"; inputs.b.url = "git+file://{repo}";
              inputs.c = {{ type = "path"; path = "{dir}"; flake = false; }};
              outputs = _: {{ }}; }}"#
        ),
    )
    .unwrap();
    let mine_dir = mine.path().canonicalize().unwrap().display().to_string();
    // A local flake that names a local flake, and overrides of and in it.
    let top = format!(
        r#"{{ inputs.mine.url = "path:{mine_dir}"; inputs.mine.inputs.c.url = "path:{dir}";
          inputs.d.url = "git+file://{repo}"; outputs = _: {{ }}; }}"#
    );
    let outcome = FlakeLocker::new(&top, None).resolve(offline).unwrap();
    let nodes = &json(outcome.lock())["nodes"];
    assert_eq!(nodes["a"]["locked"]["path"], dir);
    assert_eq!(nodes["b"]["locked"]["url"], format!("file://{repo}"));
    assert_eq!(nodes["c"]["original"]["path"], dir);
    assert_eq!(nodes["d"]["locked"]["url"], format!("file://{repo}"));
    // Every kind of update still reads them.
    let next = local
        .repo
        .commit(&[("flake.nix", b"{ outputs = _: { }; }")], TIME + 1);
    for locker in [
        FlakeLocker::new(&top, Some(outcome.lock())).update_all(),
        FlakeLocker::new(&top, Some(outcome.lock())).update_inputs(["mine"]),
        FlakeLocker::new(&top, Some(outcome.lock())).update_inputs(["mine/b"]),
    ] {
        let updated = locker.resolve(offline).unwrap();
        let inputs = &json(updated.lock());
        let label = inputs["nodes"]["mine"]["inputs"]["b"].as_str().unwrap();
        assert_eq!(inputs["nodes"][label]["locked"]["rev"], next);
    }

    // The user can give a downloaded flake a local input.
    let dep = declare(&format!(r#"{{ url = "{}"; }}"#, github("none", REV_C)));
    let fake = serve(&[("flake.nix", dep.as_bytes())]);
    for more in [
        format!(r#"inputs.dep.inputs.x.url = "path:{mine_dir}";"#),
        format!(r#"inputs.mine.url = "path:{mine_dir}"; inputs.dep.inputs.x.follows = "mine";"#),
    ] {
        let outcome = FlakeLocker::new(&user(&more), None)
            .resolve(|request| fake.send(request))
            .unwrap();
        assert_eq!(json(outcome.lock())["nodes"]["a"]["locked"]["path"], dir);
    }

    // An update of one input of that local flake reads it again too.
    let flake = user(&format!(r#"inputs.dep.inputs.x.url = "path:{mine_dir}";"#));
    let outcome = FlakeLocker::new(&flake, None)
        .resolve(|request| fake.send(request))
        .unwrap();
    let next = local.repo.commit(&[("flake.nix", LEAF)], TIME + 2);
    let updated = FlakeLocker::new(&flake, Some(outcome.lock()))
        .update_inputs(["dep/x/b"])
        .resolve(|request| fake.send(request))
        .unwrap();
    assert_eq!(json(updated.lock())["nodes"]["b"]["locked"]["rev"], next);
}

// The revision that a lock has for the input at `path`.
fn locked_rev(lock: &str, path: &str) -> String {
    let lock = json(lock);
    let mut label = "root";
    for name in path.split('/') {
        label = lock["nodes"][label]["inputs"][name].as_str().unwrap();
    }
    lock["nodes"][label]["locked"]["rev"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn with_input(name: &str, repo: &GitRepo, more: &str) -> String {
    format!(
        r#"{{ inputs.{name}.url = "git+file://{}"; {more} outputs = _: {{ }}; }}"#,
        repo.path().display()
    )
}

#[test]
fn an_update_keeps_the_overrides_of_a_reused_local_flake() {
    let (mine, x, y) = (GitRepo::new(), GitRepo::new(), GitRepo::new());
    y.commit(&[("flake.nix", LEAF)], TIME);
    x.commit(&[("flake.nix", with_input("y", &y, "").as_bytes())], TIME);
    // A local flake overrides an input of a downloaded one.
    let more = format!(
        r#"inputs.dep.inputs.x.url = "git+file://{}";"#,
        x.path().display()
    );
    mine.commit(&[("flake.nix", user(&more).as_bytes())], TIME);
    let dep = declare(&format!(r#"{{ url = "{}"; }}"#, github("none", REV_C)));
    let fake = serve(&[("flake.nix", dep.as_bytes())]);
    let top = with_input("mine", &mine, "");
    let old = FlakeLocker::new(&top, None)
        .resolve(|request| fake.send(request))
        .unwrap();
    let next_x = x.commit(
        &[
            ("flake.nix", with_input("y", &y, "").as_bytes()),
            ("n", b""),
        ],
        TIME + 1,
    );
    let next_y = y.commit(&[("flake.nix", LEAF), ("n", b"")], TIME + 1);
    for (input, next) in [("mine/dep/x", &next_x), ("mine/dep/x/y", &next_y)] {
        let new = FlakeLocker::new(&top, Some(old.lock()))
            .update_inputs([input])
            .resolve(offline)
            .unwrap();
        assert_eq!(&locked_rev(new.lock(), input), next);
        assert_eq!(
            locked_rev(new.lock(), "mine"),
            locked_rev(old.lock(), "mine")
        );
    }
}

#[test]
fn an_update_can_name_an_input_several_local_flakes_down() {
    let (a, b, c) = (GitRepo::new(), GitRepo::new(), GitRepo::new());
    c.commit(&[("flake.nix", LEAF)], TIME);
    b.commit(&[("flake.nix", with_input("c", &c, "").as_bytes())], TIME);
    a.commit(&[("flake.nix", with_input("b", &b, "").as_bytes())], TIME);
    let dep = declare(&format!(r#"{{ url = "{}"; }}"#, github("none", REV_C)));
    let fake = serve(&[("flake.nix", dep.as_bytes())]);
    let flake = user(&format!(
        r#"inputs.dep.inputs.x.url = "git+file://{}";"#,
        a.path().display()
    ));
    let old = FlakeLocker::new(&flake, None)
        .resolve(|request| fake.send(request))
        .unwrap();
    let next = c.commit(&[("flake.nix", LEAF), ("n", b"")], TIME + 1);
    let new = FlakeLocker::new(&flake, Some(old.lock()))
        .update_inputs(["dep/x/b/c"])
        .resolve(offline)
        .unwrap();
    assert_eq!(locked_rev(new.lock(), "dep/x/b/c"), next);
}

#[test]
fn an_update_reads_the_locked_revision_of_a_reused_local_flake() {
    let (mine, c) = (GitRepo::new(), GitRepo::new());
    c.commit(&[("flake.nix", LEAF)], TIME);
    let naming = with_input("c", &c, "");
    let plain = declare(&format!(r#"{{ url = "{}"; }}"#, github("none", REV_C)));
    mine.commit(&[("flake.nix", naming.as_bytes())], TIME);
    let fake = serve(&[("flake.nix", plain.as_bytes())]);
    let flake = user(&format!(
        r#"inputs.dep.inputs.x.url = "git+file://{}";"#,
        mine.path().display()
    ));
    let old = FlakeLocker::new(&flake, None)
        .resolve(|request| fake.send(request))
        .unwrap();
    let update = |lock: &str| {
        FlakeLocker::new(&flake, Some(lock))
            .update_inputs(["dep/x/c"])
            .resolve(offline)
    };

    // The locked revision names the input, the current one does not.
    let leaf = mine.commit(&[("flake.nix", LEAF)], TIME + 1);
    let next = c.commit(&[("flake.nix", LEAF), ("n", b"")], TIME + 1);
    let new = update(old.lock()).unwrap();
    assert_eq!(locked_rev(new.lock(), "dep/x/c"), next);
    assert_eq!(
        locked_rev(new.lock(), "dep/x"),
        locked_rev(old.lock(), "dep/x")
    );

    // The current revision names the input, the locked one does not.
    let at_leaf = FlakeLocker::new(&flake, None)
        .resolve(|request| fake.send(request))
        .unwrap();
    assert_eq!(locked_rev(at_leaf.lock(), "dep/x"), leaf);
    let (mut lock, naming_lock) = (json(at_leaf.lock()), json(old.lock()));
    lock["nodes"]["x"]["inputs"] = naming_lock["nodes"]["x"]["inputs"].clone();
    lock["nodes"]["c"] = naming_lock["nodes"]["c"].clone();
    mine.commit(&[("flake.nix", naming.as_bytes())], TIME + 2);
    let err = update(&lock.to_string()).unwrap_err().to_string();
    assert!(
        err.contains("input 'dep/x/c': cannot update the local path"),
        "{err}"
    );

    // The locked revision counts only with its own hash.
    let mut lock = json(old.lock());
    lock["nodes"]["x"]["locked"]["narHash"] = format!("sha256-{}=", "A".repeat(43)).into();
    let err = update(&lock.to_string()).unwrap_err().to_string();
    assert!(
        err.contains("dep/x") && !err.contains("cannot update"),
        "{err}"
    );
}

// The user's local flakes do not vouch for a path that only a downloaded flake
// between them names.
#[test]
fn an_update_still_refuses_what_a_downloaded_flake_below_a_local_one_names() {
    let (mine, x, y) = (GitRepo::new(), GitRepo::new(), GitRepo::new());
    for repo in [&x, &y] {
        repo.commit(&[("flake.nix", LEAF)], TIME);
    }
    let url = |repo: &GitRepo| format!("git+file://{}", repo.path().display());
    // `mine` names `y`, but as another input.
    let more = format!(
        r#"inputs.y.url = "{0}"; inputs.dep.inputs.other.url = "{0}";"#,
        url(&y)
    );
    mine.commit(&[("flake.nix", user(&more).as_bytes())], TIME);
    let top = with_input("mine", &mine, "");
    let dep = declare(&format!(r#"{{ url = "{}"; }}"#, url(&y)));
    let fake = serve(&[("flake.nix", dep.as_bytes())]);
    // Such an entry can only come from the command line or an older lock.
    let old = FlakeLocker::new(&top, None)
        .override_input("mine/dep/x", &url(&y))
        .resolve(|request| fake.send(request))
        .unwrap();
    for (input, refusal_of) in [
        ("mine/dep/x", "cannot update the local path"),
        (
            "mine/dep",
            "comes from the downloaded flake of input 'mine/dep'",
        ),
    ] {
        let locker = FlakeLocker::new(&top, Some(old.lock())).update_inputs([input]);
        let err = refusal(&fake, &locker);
        assert!(err.contains(refusal_of), "{err}");
    }
    // Nor for the same input with another path.
    let more = format!(r#"inputs.dep.inputs.x.url = "{}";"#, url(&x));
    mine.commit(&[("flake.nix", user(&more).as_bytes())], TIME + 1);
    let mut lock = json(
        FlakeLocker::new(&top, None)
            .resolve(|request| fake.send(request))
            .unwrap()
            .lock(),
    );
    lock["nodes"]["x"]["original"]["url"] = url(&y).replace("git+", "").into();
    let lock = lock.to_string();
    let locker = FlakeLocker::new(&top, Some(&lock)).update_inputs(["mine/dep/x"]);
    let err = refusal(&fake, &locker);
    assert!(err.contains("cannot update the local path"), "{err}");
}

// `mine` and `inner` are the user's local flakes, with `dep` between them. `dep`
// names `y` in each way it can, and an older lock has that entry.
#[test]
fn a_downloaded_flake_between_local_flakes_does_not_pass_as_local() {
    let (mine, inner, y) = (GitRepo::new(), GitRepo::new(), GitRepo::new());
    let url = |repo: &GitRepo| format!("git+file://{}", repo.path().display());
    let none = github("none", REV_C);
    y.commit(&[("flake.nix", LEAF)], TIME);
    inner.commit(
        &[(
            "flake.nix",
            declare(&format!(r#"{{ url = "{none}"; }}"#)).as_bytes(),
        )],
        TIME,
    );
    let more = format!(r#"inputs.dep.inputs.inner.url = "{}";"#, url(&inner));
    mine.commit(&[("flake.nix", user(&more).as_bytes())], TIME);
    let top = with_input("mine", &mine, "");
    let y_url = url(&y);
    for (names, input) in [
        // An override in the local flake below it.
        (
            format!(r#"inputs.inner.inputs.x.url = "{y_url}";"#),
            "mine/dep/inner/x",
        ),
        // The target of a follows, for its own input and for that flake's.
        (
            format!(r#"inputs.z.url = "{y_url}"; inputs.a.follows = "z";"#),
            "mine/dep/z",
        ),
        (
            format!(r#"inputs.z.url = "{y_url}"; inputs.inner.inputs.x.follows = "z";"#),
            "mine/dep/z",
        ),
    ] {
        let dep = format!(r#"{{ inputs.inner.url = "{none}"; {names} outputs = _: {{ }}; }}"#);
        let mut fake = serve(&[("flake.nix", dep.as_bytes())]);
        fake.github("o", "none", REV_C, &[("flake.nix", LEAF)]);
        let old = FlakeLocker::new(&top, None)
            .override_input(input, &y_url)
            .resolve(|request| fake.send(request))
            .unwrap();
        let update = |inputs: &[&str]| {
            FlakeLocker::new(&top, Some(old.lock()))
                .update_inputs(inputs)
                .resolve(|request| fake.send(request))
        };
        let refused = |err: BuildError| {
            let err = err.to_string();
            assert!(
                err.contains(&format!("input '{input}'")) && err.contains("local path"),
                "{names}: {err}"
            );
        };
        refused(update(&[input]).unwrap_err());
        // Resolving the local flake again too can select its own declaration,
        // but never the path that `dep` names.
        match update(&["mine/dep/inner", input]) {
            Ok(new) => assert!(!new.lock().contains(&y_url["git+".len()..]), "{names}"),
            Err(err) => refused(err),
        }
        // An update of the path that follows it reads nothing.
        for follower in ["mine/dep/a", "mine/dep/inner/x"] {
            if follower == input {
                continue;
            }
            let kept = FlakeLocker::new(&top, Some(old.lock()))
                .update_inputs([follower])
                .resolve(|request| fake.send(request))
                .unwrap();
            let z = |lock: &str| locked_rev(lock, input);
            assert_eq!(z(kept.lock()), z(old.lock()));
        }
    }
}

#[test]
fn a_downloaded_flake_can_name_the_null_device() {
    let dep = declare(r#"{ url = "file:///dev/null"; flake = false; }"#);
    let fake = serve(&[("flake.nix", dep.as_bytes())]);
    FlakeLocker::new(&user(""), None)
        .resolve(|request| fake.send(request))
        .unwrap();
}

#[test]
fn an_override_can_name_a_local_path() {
    let local = Local::new();
    let dep = declare(r#"{ url = "path:/work/missing"; }"#);
    let fake = serve(&[("flake.nix", dep.as_bytes())]);
    for url in [
        format!("path:{}", local.dir()),
        format!("git+file://{}", local.repo()),
    ] {
        // For the user's flake, an input of an input and a downloaded root.
        let whole = FlakeLocker::new(&user(""), None)
            .override_input("dep", &url)
            .resolve(offline)
            .unwrap();
        assert!(json(whole.lock())["nodes"]["dep"]["locked"]["narHash"].is_string());
        let nested = FlakeLocker::new(&user(""), None)
            .override_input("dep/x", &url)
            .resolve(|request| fake.send(request))
            .unwrap();
        assert!(json(nested.lock())["nodes"]["x"]["locked"]["narHash"].is_string());
        FlakeLocker::new(&dep, None)
            .downloaded_root()
            .override_input("x", &url)
            .resolve(offline)
            .unwrap();
        // The lock keeps it without the option.
        let kept = FlakeLocker::new(&user(""), Some(nested.lock()))
            .resolve(offline)
            .unwrap();
        assert_eq!(kept.lock(), nested.lock());
        // A new resolution needs the option again, since a lock does not say
        // who named the path.
        let update = FlakeLocker::new(&user(""), Some(nested.lock())).update_inputs(["dep/x"]);
        let err = refusal(&fake, &update);
        assert!(
            err.contains(&format!("cannot update the local path '{url}'")),
            "{err}"
        );
        for step in [
            "set inputs.dep.inputs.x.url in your flake.nix",
            "pass --override-input dep/x REFERENCE again",
        ] {
            assert!(err.contains(step), "{err}");
        }
        update
            .override_input("dep/x", &url)
            .resolve(|request| fake.send(request))
            .unwrap();
    }
}

#[test]
fn relative_inputs_of_a_complete_lock_are_kept() {
    let sub = serde_json::json!({
        "original": { "type": "path", "path": "./sub" },
        "locked": { "type": "path", "path": "./sub" },
        "parent": [],
    });
    let own = lock_with(sub, false);
    let flake = declare(r#"{ type = "path"; path = "./sub"; }"#);
    for locker in [
        FlakeLocker::new(&flake, Some(&own)),
        FlakeLocker::new(&flake, Some(&own)).downloaded_root(),
    ] {
        let kept = locker.resolve(offline).unwrap();
        assert_eq!(json(kept.lock()), json(&own));
        assert!(!kept.should_write() || kept.changes().is_empty());
    }
    let fake = serve(&[
        ("flake.nix", flake.as_bytes()),
        ("flake.lock", own.as_bytes()),
    ]);
    let outcome = FlakeLocker::new(&user(""), None)
        .resolve(|request| fake.send(request))
        .unwrap();
    let nodes = &json(outcome.lock())["nodes"];
    assert_eq!(nodes["x"]["locked"]["path"], "./sub");
}

#[test]
fn a_complete_lock_is_kept_without_opening_its_local_paths() {
    for (kind, key, value) in [
        ("path", "path", "/work/missing"),
        ("git", "url", "file:///work/missing"),
    ] {
        let mut attrs = serde_json::json!({ "type": kind });
        attrs[key] = value.into();
        let mut locked = attrs.clone();
        locked["narHash"] = "sha256-x".into();
        locked["lastModified"] = 1.into();
        if kind == "git" {
            locked["rev"] = REV_C.into();
        }
        let x = serde_json::json!({ "original": attrs, "locked": locked });
        let lock = lock_with(x, true);
        let flake = format!(
            r#"{{ inputs.mid.url = "{}"; outputs = _: {{ }}; }}"#,
            github("mid", REV_B)
        );
        let kept = FlakeLocker::new(&flake, Some(&lock))
            .resolve(offline)
            .unwrap();
        assert_eq!(json(kept.lock()), json(&lock));
        // The same with a new input beside it, and for a downloaded flake.
        let more = flake.replace(
            "outputs",
            r#"inputs.n = { url = "file:///dev/null"; flake = false; }; outputs"#,
        );
        for locker in [
            FlakeLocker::new(&more, Some(&lock)),
            FlakeLocker::new(&more, Some(&lock)).downloaded_root(),
        ] {
            let kept = locker.resolve(offline).unwrap();
            assert_eq!(json(kept.lock())["nodes"]["x"], json(&lock)["nodes"]["x"]);
        }
        // Resolving the input again is refused.
        for update in ["mid/x", "mid"] {
            let mid = declare(&match kind {
                "git" => format!(r#"{{ url = "git+{value}"; }}"#),
                _ => format!(r#"{{ url = "path:{value}"; }}"#),
            });
            let mut fake = Fake::default();
            fake.github("o", "mid", REV_B, &[("flake.nix", mid.as_bytes())]);
            let locker = FlakeLocker::new(&flake, Some(&lock)).update_inputs([update]);
            let err = refusal(&fake, &locker);
            if update == "mid" {
                assert_refused(&err, "mid/x", "mid");
            } else {
                assert!(
                    err.contains("input 'mid/x': cannot update the local path"),
                    "{err}"
                );
            }
        }
    }
}

#[test]
fn evaluation_needs_the_pins_of_a_locked_local_repository() {
    let local = Local::new();
    let url = format!("git+file://{}", local.repo());
    let own = FlakeLocker::new(&declare(&format!(r#"{{ url = "{url}"; }}"#)), None)
        .resolve(offline)
        .unwrap();
    let fetch = |lock: &Value| {
        let lock = lock.to_string();
        let digest = Sha256::digest(&lock).into();
        crate::FetchedSources::fetch_with(
            &lock,
            digest,
            &crate::sources::fetch::cache::Disabled,
            offline,
        )
    };
    let own = json(own.lock());
    fetch(&own).unwrap();
    let wrong = format!("sha256-{}=", "A".repeat(43));
    let head = local.repo.head_ref();
    for (key, value) in [
        ("narHash", Value::Null),
        ("narHash", "".into()),
        ("narHash", wrong.into()),
        ("rev", Value::Null),
        ("rev", "".into()),
        ("rev", "HEAD".into()),
        ("rev", head.into()),
        ("rev", "0".repeat(40).into()),
    ] {
        let mut lock = own.clone();
        let locked = lock["nodes"]["x"]["locked"].as_object_mut().unwrap();
        let label = format!("{key} {value}");
        match value {
            Value::Null => locked.remove(key),
            value => locked.insert(key.to_owned(), value),
        };
        assert!(fetch(&lock).is_err(), "{label}");
    }
    // An absolute directory is never read, whatever its hash.
    let mut lock = own.clone();
    lock["nodes"]["x"]["original"] = serde_json::json!({ "type": "path", "path": local.dir() });
    lock["nodes"]["x"]["locked"] = serde_json::json!({ "type": "path", "path": local.dir(),
        "narHash": own["nodes"]["x"]["locked"]["narHash"], "lastModified": 1 });
    assert!(fetch(&lock).is_err());
}
