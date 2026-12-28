//! A flake below the root has an input of its dependency follow another one, but
//! `flake.lock` pins it. The pin is used, and every command says so once.
use super::*;
use serde_json::{Value, json};

/// The project uses `quest`, which uses `overlay` and has its `lib` follow its own.
/// `overlay` by itself declares another `lib`.
struct Quest {
    project: Project,
    warning: String,
}

fn url(project: &Project, name: &str) -> String {
    format!("git+file://{}", project.fx.base.join(name).display())
}

impl Quest {
    fn new() -> Self {
        let project = Project::new();
        let base = &project.fx.base;
        let repo = |name: &str, text: &str| {
            let dir = base.join(name);
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("flake.nix"), text).unwrap();
            git(base, &dir, &["init", "-q", "-b", "main"]);
            git(base, &dir, &["add", "-A"]);
            git(base, &dir, &["commit", "-qm", "init"]);
        };
        for lib in ["old", "new"] {
            repo(lib, &format!("{{ outputs = _: {{ tag = \"{lib}\"; }}; }}"));
        }
        let old = url(&project, "old");
        for overlay in ["overlay", "fork"] {
            repo(
                overlay,
                &format!(
                    r#"{{ inputs.lib.url = "{old}"; outputs = {{ self, lib }}: {{ tag = "{overlay}-${{lib.tag}}"; }}; }}"#
                ),
            );
        }
        repo(
            "quest",
            &format!(
                r#"{{
  inputs.lib.url = "{}";
  inputs.overlay = {{ url = "{}"; inputs.lib.follows = "lib"; }};
  outputs = {{ self, lib, overlay }}: {{ inherit (overlay) tag; }};
}}"#,
                url(&project, "new"),
                url(&project, "overlay")
            ),
        );
        let flake = fs::read_to_string(project.dir.join("flake.nix")).unwrap();
        project.write("flake.nix", &flake.replacen("/dep\"", "/quest\"", 1));
        assert_success(&project.jdix(&["lock"]));
        project.commit();
        assert_eq!(project.dry_run(&[]), ("overlay-new-one".into(), false));
        Self {
            project,
            warning: String::new(),
        }
    }

    fn lock(&self) -> Value {
        let text = fs::read_to_string(self.project.dir.join("flake.lock")).unwrap();
        serde_json::from_str(&text).unwrap()
    }

    fn write_lock(&self, lock: &Value) {
        let text = serde_json::to_string_pretty(lock).unwrap() + "\n";
        self.project.write("flake.lock", &text);
        self.project.commit();
    }

    /// [Self::new] with a pin for `lib` of `overlay`, as a removed override leaves it.
    fn pinned() -> Self {
        let mut quest = Self::new();
        let mut lock = quest.lock();
        let pin = quest.pin("old");
        let warning = quest.warning(pin["locked"]["rev"].as_str().unwrap());
        lock["nodes"]["separate"] = pin;
        lock["nodes"]["overlay"]["inputs"]["lib"] = json!("separate");
        quest.write_lock(&lock);
        quest.warning = warning;
        quest
    }

    fn warning(&self, rev: &str) -> String {
        format!(
            "warning: input 'dep/overlay/lib' of 'git+file://{}' is locked to '{}?ref=refs/heads/main&rev={rev}', but the flake.nix of 'dep' has it follow 'dep/lib'. To update 'dep' and lock its inputs as declared, run: jdix update dep",
            self.project.dir.display(),
            url(&self.project, "old"),
        )
    }

    /// The node that `jdix lock` writes for this repository.
    fn pin(&self, repo: &str) -> Value {
        let dir = self.project.fx.base.join(format!("for-{repo}"));
        fs::create_dir(&dir).unwrap();
        let text = format!(
            r#"{{ inputs.lib.url = "{}"; outputs = _: {{ }}; }}"#,
            url(&self.project, repo)
        );
        fs::write(dir.join("flake.nix"), text).unwrap();
        let mut command = self.project.fx.jdix();
        let out = command.current_dir(&dir).arg("lock").output().unwrap();
        assert_success(&out);
        let lock = fs::read(dir.join("flake.lock")).unwrap();
        let lock: Value = serde_json::from_slice(&lock).unwrap();
        fs::remove_dir_all(&dir).unwrap();
        lock["nodes"]["lib"].clone()
    }

    #[track_caller]
    fn says_once(&self, out: &Output) {
        let log = stderr(out);
        let lines = log.lines().filter(|line| *line == self.warning).count();
        assert_eq!(lines, 1, "{}\n{log}", self.warning);
        assert_eq!(log.matches("has it follow").count(), 1, "{log}");
        assert!(!stdout(out).contains("has it follow"), "{}", stdout(out));
    }

    /// The lock is refused, and nothing is printed for a machine.
    #[track_caller]
    fn refused(&self, lock: &Value, says: &str) {
        self.write_lock(lock);
        for args in [&["ls", "--json"][..], &["build", "--dry-run", "--json"]] {
            let out = self.project.jdix(args);
            assert_eq!((out.status.code(), stdout(&out)), (Some(1), String::new()));
            let log = stderr(&out);
            assert!(log.contains(says), "{says}\n{log}");
            assert!(!log.contains("has it follow"), "{log}");
        }
        assert_eq!(self.lock(), *lock);
    }
}

const FOLLOWS: &str = "input \"dep/overlay/lib\" does not match its lock declaration: the flake.nix of \"dep\" has follows \"dep/lib\", but flake.lock has ";

#[test]
fn every_command_uses_the_pin_and_says_so_once() {
    let quest = Quest::pinned();
    let project = &quest.project;
    let before = fs::read(project.dir.join("flake.lock")).unwrap();
    let name = format!(".#packages.{}.default.name", system());
    let all: [&[&str]; 8] = [
        &["build", "--dry-run", "--json"],
        &["build", "--dry-run", "--json", ".#default", ".#revision"],
        &["build", "--all", "--dry-run", "--json"],
        &["eval", "--json", &name],
        &["ls", "--json"],
        &["ls", "--all-systems"],
        &["nix", "build", "--dry-run", "--json"],
        &["nix", "flake", "show", "--json"],
    ];
    let mut outputs = Vec::new();
    for args in all {
        let out = project.jdix(args);
        assert_success(&out);
        quest.says_once(&out);
        outputs.push(stdout(&out));
    }
    // An entry could not say it, so such an evaluation is never saved.
    for _ in 0..2 {
        let out = project.jdix(&["-v", "build", "--dry-run", "--json"]);
        quest.says_once(&out);
        assert_eq!(built(&out), ("overlay-old-one".into(), false));
    }
    assert_eq!(fs::read(project.dir.join("flake.lock")).unwrap(), before);
    let out = project.jdix(&["-q", "ls", "--json"]);
    assert_eq!(
        (stdout(&out), stderr(&out)),
        (outputs[4].clone(), String::new())
    );

    // The same pin without the `follows`: the same output without a warning.
    let dir = project.fx.base.join("quest");
    let text = fs::read_to_string(dir.join("flake.nix")).unwrap();
    fs::write(
        dir.join("flake.nix"),
        text.replace("inputs.lib.follows = \"lib\";", ""),
    )
    .unwrap();
    git(&project.fx.base, &dir, &["commit", "-qam", "separate"]);
    assert_success(&project.jdix(&["update", "dep"]));
    project.commit();
    for (args, before) in all.iter().zip(outputs) {
        let out = project.jdix(args);
        assert_success(&out);
        assert!(!stderr(&out).contains("has it follow"), "{}", stderr(&out));
        // One of the packages has the revision of the project itself in its name.
        if !before.contains("rev-") && !args.contains(&"--all") {
            assert_eq!(stdout(&out), before, "{args:?}");
        }
    }
}

#[test]
fn a_failed_evaluation_says_it_too() {
    let quest = Quest::pinned();
    let project = &quest.project;
    let flake = fs::read_to_string(project.dir.join("flake.nix")).unwrap();
    let throws = "mk = system: throw \"x\"; unused = system:";
    project.write("flake.nix", &flake.replacen("mk = system:", throws, 1));
    for args in [
        &["build"][..],
        &["env"],
        &["run"],
        &["eval", ".#packages.riscv64-linux.default.name"],
    ] {
        let out = project.jdix(args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        quest.says_once(&out);
    }
}

#[test]
fn the_named_command_locks_the_follows() {
    let quest = Quest::pinned();
    let (_, command) = quest.warning.split_once("run: jdix ").unwrap();
    let args: Vec<_> = command.split(' ').collect();
    assert_success(&quest.project.jdix(&args));
    let lock = quest.lock();
    let edge = &lock["nodes"]["overlay"]["inputs"]["lib"];
    assert_eq!(*edge, json!(["dep", "lib"]));
    let out = quest.project.jdix(&["build", "--dry-run", "--json"]);
    assert_success(&out);
    assert!(!stderr(&out).contains("has it follow"), "{}", stderr(&out));
}

/// The lock of an override can be read again, here and with the override in memory.
#[test]
fn the_lock_of_an_override_can_be_read() {
    let mut quest = Quest::new();
    let project = &quest.project;
    let fork = url(project, "fork");
    let args = ["--override-input", "dep/overlay", &fork];
    let name = format!(".#packages.{}.default.name", system());
    let out = project.jdix(&[&["eval", "--raw", &name], &args[..]].concat());
    assert_success(&out);
    let in_memory = stdout(&out);

    assert_success(&project.jdix(&[&["lock"], &args[..]].concat()));
    project.commit();
    let lock = quest.lock();
    let label = lock["nodes"]["overlay"]["inputs"]["lib"].as_str().unwrap();
    let rev = lock["nodes"][label]["locked"]["rev"].as_str().unwrap();
    let warning = quest.warning(rev);
    quest.warning = warning;
    let project = &quest.project;
    for _ in 0..2 {
        let out = project.jdix(&["build", "--dry-run", "--json", "-v"]);
        quest.says_once(&out);
        // The other warning is about the source of `overlay`.
        assert_eq!(stderr(&out).matches("but declared as").count(), 1);
        assert_eq!(built(&out), ("fork-old-one".into(), false));
    }
    assert_eq!(quest.lock(), lock);
    assert_eq!(in_memory, "fork-old-one");
}

#[test]
fn every_other_difference_still_stops() {
    let quest = Quest::pinned();
    let lock = quest.lock();
    let edit = |change: &dyn Fn(&mut Value)| {
        let mut lock = lock.clone();
        change(&mut lock["nodes"]);
        lock
    };
    // The `lib` that `dep` has, and one that nothing declares.
    for other in ["new", "dep"] {
        let other = quest.pin(other);
        quest.refused(&edit(&|nodes| nodes["separate"] = other.clone()), FOLLOWS);
    }
    // The declared one, but with a branch or a revision that `overlay` doesn't have.
    quest.refused(
        &edit(&|nodes| nodes["separate"]["original"]["ref"] = json!("main")),
        FOLLOWS,
    );
    let rev = lock["nodes"]["separate"]["locked"]["rev"].clone();
    quest.refused(
        &edit(&|nodes| nodes["separate"]["original"]["rev"] = rev.clone()),
        FOLLOWS,
    );
    // Another target.
    quest.refused(
        &edit(&|nodes| {
            nodes["overlay"]["inputs"]["lib"] = json!(["dep"]);
            nodes.as_object_mut().unwrap().remove("separate");
        }),
        &format!("{FOLLOWS}follows \"dep\""),
    );
    // No pin.
    quest.refused(
        &edit(&|nodes| {
            nodes["overlay"].as_object_mut().unwrap().remove("inputs");
            nodes.as_object_mut().unwrap().remove("separate");
        }),
        "input \"dep/overlay/lib\" does not match its lock declaration: the flake.nix of \"dep/overlay\" has ",
    );
    // A part of one.
    for (key, says) in [
        ("narHash", FOLLOWS),
        ("rev", "separate"),
        ("url", "separate"),
    ] {
        let lock = edit(&|nodes| {
            let locked = nodes["separate"]["locked"].as_object_mut().unwrap();
            locked.remove(key).unwrap();
        });
        quest.refused(&lock, says);
    }
    // Contents that are not the pinned ones.
    let hash = json!("sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=");
    quest.refused(
        &edit(&|nodes| nodes["separate"]["locked"]["narHash"] = hash.clone()),
        "mismatch",
    );
}

/// The `flake.nix` that the user can edit is always what counts for its own inputs.
#[test]
fn a_follows_of_the_root_still_stops() {
    let quest = Quest::pinned();
    let project = &quest.project;
    let flake = fs::read_to_string(project.dir.join("flake.nix")).unwrap();
    let follows = "inputs.dep.inputs.overlay.inputs.lib.follows = \"dep/lib\";\n  outputs";
    project.write("flake.nix", &flake.replacen("outputs", follows, 1));
    quest.refused(
        &quest.lock(),
        "input \"dep/overlay/lib\" does not match its lock declaration: flake.nix has follows \"dep/lib\", but flake.lock has ",
    );
}
