//! Commands reuse the evaluation of an unchanged flake, and evaluate again
//! after any change that the evaluation could see.
mod replaced;

use super::support::{Fixture, assert_success, hello_tree, stderr, stdout, system};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A Git flake with one locked input and a package named after what it reads.
struct Project {
    fx: Fixture,
    dir: PathBuf,
}

fn git(home: &Path, dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert_success(&out);
}

impl Project {
    fn new() -> Self {
        let fx = Fixture::new();
        let (dep, dir) = (fx.base.join("dep"), fx.base.join("project"));
        let init = |dir: &Path, files: &[(&str, &str)]| {
            fs::create_dir(dir).unwrap();
            for (name, text) in files {
                fs::write(dir.join(name), text).unwrap();
            }
            git(&fx.base, dir, &["init", "-q", "-b", "main"]);
            git(&fx.base, dir, &["add", "-A"]);
            git(&fx.base, dir, &["commit", "-qm", "init"]);
        };
        init(
            &dep,
            &[("flake.nix", "{ outputs = { self }: { tag = \"dep\"; }; }")],
        );
        let flake = format!(
            r#"{{
  inputs.dep.url = "git+file://{}";
  outputs = {{ self, dep }}: let
    mk = system: derivation {{
      name = "${{dep.tag}}-${{builtins.readFile ./name}}";
      inherit system;
      builder = "/never";
    }};
    each = f: {{ {sys} = f "{sys}"; riscv64-linux = f "riscv64-linux"; }};
  in {{
    packages = each (system: {{
      default = mk system;
      revision = derivation {{ name = "rev-${{self.shortRev or "dirty"}}"; inherit system; builder = "/never"; }};
      env = derivation {{ name = "env-${{builtins.getEnv "JDIX_TEST_TAG"}}"; inherit system; builder = "/never"; }};
    }});
    devShells = each (system: {{ default = mk system; }});
  }};
}}
"#,
            dep.display(),
            sys = system()
        );
        init(
            &dir,
            &[("flake.nix", &flake), ("name", "one"), ("README", "x")],
        );
        let project = Self { fx, dir };
        assert_success(&project.jdix(&["lock"]));
        project.commit();
        project
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = self.fx.jdix();
        command.current_dir(&self.dir).args(args);
        command
    }

    fn jdix(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn commit(&self) {
        git(&self.fx.base, &self.dir, &["add", "-A"]);
        git(
            &self.fx.base,
            &self.dir,
            &["commit", "-q", "--allow-empty", "-m", "change"],
        );
    }

    fn write(&self, name: &str, text: &str) {
        fs::write(self.dir.join(name), text).unwrap();
    }

    /// Dry-run a build and return the derivation's name and whether an
    /// earlier evaluation was reused.
    fn dry_run(&self, args: &[&str]) -> (String, bool) {
        built(&self.jdix(&[&["-v", "build", "--dry-run", "--json"], args].concat()))
    }

    /// Remove the only copies of the locked input. Evaluation then fails, so
    /// a command that still succeeds did not evaluate.
    fn remove_input(&self) {
        fs::remove_dir_all(self.fx.base.join("dep")).unwrap();
        fs::remove_dir_all(self.fx.base.join("xdg-cache/jdix/inputs")).unwrap();
    }
}

fn built(out: &Output) -> (String, bool) {
    assert_success(out);
    let json: serde_json::Value = serde_json::from_str(&stdout(out)).unwrap();
    let drv = json[0]["drvPath"].as_str().unwrap();
    let name = drv.split_once('-').unwrap().1.trim_end_matches(".drv");
    (name.to_owned(), reused(out))
}

fn reused(out: &Output) -> bool {
    let log = stderr(out);
    let (hit, miss) = (
        log.contains("reusing the saved evaluation of "),
        log.contains("evaluated "),
    );
    assert!(hit != miss, "expected one of the two: {log}");
    hit
}

#[test]
fn an_unchanged_flake_needs_neither_its_inputs_nor_the_evaluator() {
    let project = Project::new();
    assert_eq!(project.dry_run(&[]), ("dep-one".into(), false));
    project.remove_input();
    assert_eq!(project.dry_run(&[]), ("dep-one".into(), true));
    // A file the evaluation never read, in a new commit.
    project.write("README", "y");
    project.commit();
    assert_eq!(project.dry_run(&[]), ("dep-one".into(), true));
    // One that it read. Without the input this evaluation fails.
    project.write("name", "two");
    project.commit();
    let out = project.jdix(&["build", "--dry-run"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
}

/// An input that nothing needs may be missing. The next run could get it and
/// then has to check it, so nothing is saved.
#[test]
fn an_evaluation_without_one_of_its_inputs_is_never_saved() {
    let project = Project::new();
    let url = "https://src.example/extra.tar.gz";
    let flake = fs::read_to_string(project.dir.join("flake.nix")).unwrap();
    let flake = flake
        .replacen('{', &format!("{{\n  inputs.extra.url = \"{url}\";"), 1)
        .replace("{ self, dep }:", "{ self, dep, extra }:");
    project.write("flake.nix", &flake);
    let lock = fs::read_to_string(project.dir.join("flake.lock")).unwrap();
    let mut lock: serde_json::Value = serde_json::from_str(&lock).unwrap();
    let source = serde_json::json!({"type": "tarball", "url": url});
    let mut locked = source.clone();
    locked["narHash"] = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into();
    lock["nodes"]["extra"] = serde_json::json!({"locked": locked, "original": source});
    lock["nodes"]["root"]["inputs"]["extra"] = "extra".into();
    project.write("flake.lock", &lock.to_string());
    project.commit();

    for _ in 0..2 {
        let out = project.jdix(&["-v", "build", "--offline", "--dry-run", "--json"]);
        let log = stderr(&out);
        assert!(log.contains("flake input 'extra' is unavailable"), "{log}");
        assert_eq!(built(&out), ("dep-one".into(), false));
    }
}

#[test]
fn a_change_to_what_an_evaluation_read_evaluates_again() {
    let project = Project::new();
    project.dry_run(&[]);
    project.write("name", "two");
    project.commit();
    assert_eq!(project.dry_run(&[]), ("dep-two".into(), false));
    assert_eq!(project.dry_run(&[]), ("dep-two".into(), true));

    let lock = fs::read_to_string(project.dir.join("flake.lock")).unwrap();
    project.write("flake.lock", &format!("{lock}\n"));
    project.commit();
    assert_eq!(project.dry_run(&[]), ("dep-two".into(), false));

    // The other system has its own entry.
    let other = ["--system", "riscv64-linux"];
    assert_eq!(project.dry_run(&other), ("dep-two".into(), false));
    assert_eq!(project.dry_run(&other), ("dep-two".into(), true));
    assert_eq!(project.dry_run(&[]), ("dep-two".into(), true));
}

#[test]
fn git_state_that_an_evaluation_can_see_evaluates_again() {
    let project = Project::new();
    let (clean, _) = project.dry_run(&[".#revision"]);
    assert!(clean.starts_with("rev-") && clean != "rev-dirty", "{clean}");
    assert_eq!(project.dry_run(&[".#revision"]), (clean.clone(), true));
    project.commit();
    let (next, reused) = project.dry_run(&[".#revision"]);
    assert!(next != clean && !reused, "{next}");

    // A dirty tree also warns, whether or not the evaluation is reused.
    project.write("README", "dirty");
    for expected in [false, true] {
        let out = project
            .fx
            .shim()
            .current_dir(&project.dir)
            .args(["-v", "build", "--dry-run", "--json", ".#revision"])
            .output()
            .unwrap();
        assert_eq!(built(&out), ("rev-dirty".into(), expected));
        let warning = format!("warning: Git tree '{}' is dirty\n", project.dir.display());
        assert!(stderr(&out).contains(&warning), "{}", stderr(&out));
    }
}

#[test]
fn settings_and_grants_have_their_own_evaluations() {
    let project = Project::new();
    project.dry_run(&[]);
    let other = "https://other.example.invalid";
    let run = |substituters: Option<&str>| {
        let mut command = project.command(&["-v", "build", "--dry-run", "--json", "--offline"]);
        if let Some(url) = substituters {
            command.env("JDIX_EXTRA_SUBSTITUTERS", url);
        }
        built(&command.output().unwrap()).1
    };
    assert!(run(None));
    assert!(!run(Some(other)));
    assert!(run(Some(other)));
    assert!(run(None));

    // The entry names no cache: its URL could hold a password.
    for entry in fs::read_dir(project.fx.base.join("xdg-cache/jdix/evaluations")).unwrap() {
        let bytes = fs::read(entry.unwrap().path()).unwrap();
        for text in [other.to_owned(), hex(other)] {
            assert!(!bytes.windows(text.len()).any(|w| w == text.as_bytes()));
        }
    }
}

fn hex(text: &str) -> String {
    text.bytes().map(|byte| format!("{byte:02x}")).collect()
}

#[test]
fn a_reused_evaluation_still_asks_for_trust() {
    let fx = Fixture::new();
    let flake = fs::read_to_string(fx.flake.join("flake.nix")).unwrap();
    let config = "{ nixConfig.extra-substituters = [ \"https://flake.example.invalid\" ];";
    fs::write(fx.flake.join("flake.nix"), flake.replacen('{', config, 1)).unwrap();
    let run = |accept: bool| {
        let mut command = fx.shim();
        command.args(["-v", "build", "--dry-run", "--json", "--offline"]);
        if accept {
            command.arg("--accept-flake-config");
        }
        let out = command.output().unwrap();
        let ignored = stderr(&out)
            .contains("ignoring untrusted flake configuration setting 'extra-substituters'");
        assert_eq!(ignored, !accept, "{}", stderr(&out));
        built(&out).1
    };
    // Refused, then granted: each has its own entry, and refusing again
    // says so again.
    assert_eq!(
        [false, false, true, true, false].map(run),
        [false, true, false, true, true]
    );
}

#[test]
fn impure_and_overridden_evaluations_are_never_saved() {
    let project = Project::new();
    project.dry_run(&[]);
    let count = || {
        fs::read_dir(project.fx.base.join("xdg-cache/jdix/evaluations"))
            .unwrap()
            .count()
    };
    let before = count();
    for tag in ["a", "b"] {
        let out = project
            .fx
            .shim()
            .current_dir(&project.dir)
            .env("JDIX_TEST_TAG", tag)
            .args(["-v", "build", "--impure", "--dry-run", "--json", ".#env"])
            .output()
            .unwrap();
        assert_success(&out);
        assert!(stdout(&out).contains(&format!("-env-{tag}.drv")));
        assert!(stderr(&out).contains(": not saved, impure"));
    }
    let dep = project.fx.base.join("other");
    fs::create_dir(&dep).unwrap();
    fs::write(
        dep.join("flake.nix"),
        "{ outputs = { self }: { tag = \"other\"; }; }",
    )
    .unwrap();
    git(&project.fx.base, &dep, &["init", "-q", "-b", "main"]);
    git(&project.fx.base, &dep, &["add", "-A"]);
    git(&project.fx.base, &dep, &["commit", "-qm", "init"]);
    let url = format!("git+file://{}", dep.display());
    let out = project.jdix(&[
        "-v",
        "build",
        "--dry-run",
        "--json",
        "--override-input",
        "dep",
        &url,
    ]);
    assert_success(&out);
    assert!(stderr(&out).contains(": not saved, has overridden inputs"));
    assert!(stdout(&out).contains("-other-one.drv"), "{}", stdout(&out));
    assert_eq!(count(), before);
    assert_eq!(project.dry_run(&[]), ("dep-one".into(), true));
}

#[test]
fn build_run_and_shell_work_from_a_saved_evaluation() {
    let fx = Fixture::new();
    fx.publish("hello", &hello_tree(), &fx.trusted);
    let commands: [&[&str]; 2] = [
        &["-v", "build", ".#hello"],
        &["-v", "run", ".#hello", "--", "x"],
    ];
    for args in &commands {
        let [first, second] = [(), ()].map(|()| fx.jdix().args(*args).output().unwrap());
        assert_success(&first);
        assert_success(&second);
        assert!(!reused(&first) && reused(&second), "{args:?}");
        assert_eq!(stdout(&first), stdout(&second));
    }
    // `shell` selects the package `build` evaluated.
    let out = fx
        .shim()
        .args(["-v", "shell", ".#hello", "-c", "hello", "x"])
        .output()
        .unwrap();
    assert_success(&out);
    assert!(reused(&out));
}

// Entering a shell needs a sandbox and stdenv. Here each run stops when it
// would have to build one, which is after evaluation on every Linux host.
#[cfg(target_os = "linux")]
#[test]
fn a_dev_shell_reuses_its_evaluation() {
    let project = Project::new();
    fs::write(project.fx.config.join("nix.conf"), "max-jobs = 0\n").unwrap();
    let run = || {
        let out = project.jdix(&["-v", "env", "--bash"]);
        let log = stderr(&out);
        assert_eq!(out.status.code(), Some(1), "{log}");
        assert!(log.contains("error: refusing to build '"), "{log}");
        reused(&out)
    };
    assert!(!run());
    project.remove_input();
    assert!(run());
}

#[test]
fn several_installables_reuse_their_evaluations() {
    let project = Project::new();
    let args = [
        "-v",
        "build",
        "--dry-run",
        "--json",
        ".#default",
        ".#revision",
    ];
    let first = project.jdix(&args);
    assert_success(&first);
    assert!(!reused(&first));
    project.remove_input();
    let second = project.jdix(&args);
    assert_success(&second);
    assert_eq!(stdout(&first), stdout(&second));
    let hits = stderr(&second)
        .matches("reusing the saved evaluation of ")
        .count();
    assert_eq!(hits, 2);
}

#[test]
fn an_unusable_cache_directory_only_costs_the_evaluation() {
    let project = Project::new();
    project.dry_run(&[]);
    let dir = project.fx.base.join("xdg-cache/jdix/evaluations");
    fs::remove_dir_all(&dir).unwrap();
    fs::write(&dir, "not a directory").unwrap();
    let out = project.jdix(&["-v", "build", "--dry-run", "--json"]);
    assert_success(&out);
    assert!(stdout(&out).contains("-dep-one.drv"));
    assert!(stderr(&out).contains("not saving evaluations in "));
}

/// Two flakes of one repository, and one of them read as a plain directory
/// and as a Git tree, never answer for each other.
#[test]
fn every_flake_and_kind_of_source_has_its_own_evaluation() {
    let project = Project::new();
    let flake = |tag: &str| {
        format!(
            r#"{{ outputs = {{ self }}: {{ packages.{}.default = derivation {{
  name = "{tag}-${{builtins.readFile ./name}}-${{if self ? rev then "git" else "path"}}";
  system = "x"; builder = "/never";
}}; }}; }}"#,
            system()
        )
    };
    for dir in ["a", "b"] {
        fs::create_dir(project.dir.join(dir)).unwrap();
        project.write(&format!("{dir}/flake.nix"), &flake(dir));
        project.write(&format!("{dir}/name"), "one");
    }
    project.commit();
    let root = project.dir.display();
    let of = |scheme: &str, dir: &str| format!("{scheme}{root}?dir={dir}");
    let cases = [
        (of("", "a"), "a-one-git"),
        (of("", "b"), "b-one-git"),
        (of("path:", "a"), "a-one-path"),
        (of("path:", "b"), "b-one-path"),
        (of("git+file://", "a"), "a-one-git"),
        (of("git+file://", "b"), "b-one-git"),
        (".".to_owned(), "dep-one"),
    ];
    for (reference, name) in &cases {
        assert_eq!(project.dry_run(&[reference]).0, *name, "{reference}");
    }
    // Again, now that all of them are saved. `path:` and Git share an entry,
    // so the last one that ran holds it.
    for (reference, name) in &cases {
        assert_eq!(project.dry_run(&[reference]).0, *name, "{reference}");
        let expected = ((*name).to_owned(), true);
        assert_eq!(project.dry_run(&[reference]), expected, "{reference}");
    }

    // The lock of the root is not the one of `a`, whose own lock counts from
    // the moment it exists.
    let lock = fs::read_to_string(project.dir.join("flake.lock")).unwrap();
    project.write("flake.lock", &format!("{lock}\n"));
    project.commit();
    let a = of("", "a");
    assert_eq!(project.dry_run(&[&a]), ("a-one-git".into(), true));
    assert_eq!(project.dry_run(&[]), ("dep-one".into(), false));
    for text in [r#"{"nodes":{"root":{}},"root":"root","version":7}"#, "{"] {
        project.write("a/flake.lock", text);
        project.commit();
        let out = project.jdix(&["-v", "build", "--dry-run", "--json", &a]);
        if text == "{" {
            assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
        } else {
            assert_eq!(built(&out), ("a-one-git".into(), false));
        }
    }
}

/// A grant for the flake that `dir` selects ends when it is revoked, whatever
/// was saved while it applied.
#[test]
fn a_revoked_cache_grant_does_not_live_on_in_a_saved_evaluation() {
    let fx = Fixture::new();
    let sub = fx.flake.join("sub");
    fs::create_dir(&sub).unwrap();
    let flake = fs::read_to_string(fx.flake.join("flake.nix")).unwrap();
    let config = "{ nixConfig.extra-substituters = [ \"https://flake.example.invalid\" ];";
    fs::write(sub.join("flake.nix"), flake.replacen('{', config, 1)).unwrap();
    let reference = format!("path:{}?dir=sub", fx.flake.display());
    let trust = |change: &str, grant: &str| {
        let args = ["trust", change, grant, &reference];
        fx.jdix().args(args).output().unwrap()
    };
    let run = || {
        let args = ["-v", "build", "--dry-run", "--json", "--offline"];
        let out = fx.jdix().args(args).arg(&reference).output().unwrap();
        let refused = stderr(&out).contains("ignoring the caches and keys");
        (refused, built(&out).1)
    };
    assert_eq!([run(), run()], [(true, false), (true, true)]);
    let wrong = format!("nix-config=sha256:{}", "0".repeat(64));
    let refusal = stderr(&trust("--allow", &wrong));
    let current = refusal
        .lines()
        .find_map(|line| line.trim().strip_prefix("current: "))
        .unwrap_or_else(|| panic!("{refusal}"));
    assert_success(&trust("--allow", "project"));
    assert_success(&trust("--allow", current));
    assert_eq!([run(), run()], [(false, false), (false, true)]);
    assert_success(&trust("--revoke", "nix-config"));
    assert_eq!(run(), (true, true));
}

/// A flake that another one of its source names by a relative path is part of
/// what the evaluation read, wherever it is.
#[test]
fn a_relative_input_that_changes_evaluates_again() {
    let project = Project::new();
    fs::create_dir_all(project.dir.join("app")).unwrap();
    fs::create_dir_all(project.dir.join("lib/deep")).unwrap();
    project.write(
        "lib/flake.nix",
        "{ outputs = { self }: { tag = builtins.readFile ./deep/tag; }; }",
    );
    project.write("lib/deep/tag", "one");
    let flake = format!(
        r#"{{
  inputs.lib.url = "path:../lib";
  outputs = {{ self, lib }}: {{ packages.{}.default = derivation {{
    name = "app-${{lib.tag}}"; system = "x"; builder = "/never";
  }}; }};
}}"#,
        system()
    );
    project.write("app/flake.nix", &flake);
    let lock = serde_json::json!({
        "nodes": {
            "lib": {
                "locked": { "path": "../lib", "type": "path" },
                "original": { "path": "../lib", "type": "path" },
                "parent": [],
            },
            "root": { "inputs": { "lib": "lib" } },
        },
        "root": "root",
        "version": 7,
    });
    project.write("app/flake.lock", &lock.to_string());
    project.commit();
    let root = project.dir.display();
    for scheme in ["path:", "git+file://"] {
        project.write("lib/deep/tag", "one");
        project.commit();
        let reference = format!("{scheme}{root}?dir=app");
        assert_eq!(project.dry_run(&[&reference]).0, "app-one");
        assert_eq!(project.dry_run(&[&reference]), ("app-one".into(), true));
        project.write("lib/deep/tag", "two");
        assert_eq!(project.dry_run(&[&reference]), ("app-two".into(), false));
        assert_eq!(project.dry_run(&[&reference]), ("app-two".into(), true));
    }
}

/// The hash and the time in a reference count on every run, also after a run
/// without them has saved its evaluation.
#[test]
fn a_saved_evaluation_does_not_skip_the_parameters_of_a_reference() {
    let project = Project::new();
    let sub = project.dir.join("a");
    fs::create_dir(&sub).unwrap();
    let flake = format!(
        r#"{{ outputs = {{ self }}: {{ packages.{}.default = derivation {{
  name = "a-${{toString (self.lastModified or 0)}}"; system = "x"; builder = "/never";
}}; }}; }}"#,
        system()
    );
    project.write("a/flake.nix", &flake);
    project.commit();
    let root = project.dir.display();
    let wrong = format!("narHash=sha256-{}=", "A".repeat(43));
    for scheme in ["", "path:", "git+file://"] {
        let reference = format!("{scheme}{root}?dir=a");
        let (name, _) = project.dry_run(&[&reference]);
        assert_eq!(project.dry_run(&[&reference]), (name.clone(), true));
        let pinned = format!("{reference}&{wrong}");
        let refused = || {
            let out = project.jdix(&["-v", "build", "--dry-run", "--json", &pinned]);
            let log = stderr(&out);
            assert_eq!(out.status.code(), Some(1), "{pinned}: {log}");
            assert!(!log.contains("saved evaluation"), "{pinned}: {log}");
            log
        };
        // The right hash uses the saved result, and the wrong one still does not.
        let log = refused();
        let hash = log
            .split(|c: char| c.is_whitespace() || "',".contains(c))
            .find(|word| word.starts_with("sha256-") && !wrong.contains(*word))
            .unwrap_or_else(|| panic!("{log}"));
        let right = format!("{reference}&narHash={}", hash.replace('+', "%2B"));
        assert_eq!(project.dry_run(&[&right]), (name.clone(), true));
        refused();
    }
    let at = |time: u32| format!("path:{root}?dir=a&lastModified={time}");
    for time in [5, 6] {
        let expected = format!("a-{time}");
        assert_eq!(project.dry_run(&[&at(time)]), (expected.clone(), false));
        assert_eq!(project.dry_run(&[&at(time)]), (expected, true));
    }
}

/// An update from a directory below the flake writes the lock that a build there
/// reads, so the evaluation saved before it no longer counts.
#[test]
fn an_update_from_below_the_flake_evaluates_again() {
    let project = Project::new();
    let deep = project.dir.join("deep/er");
    fs::create_dir_all(&deep).unwrap();
    let below = |args: &[&str]| project.command(args).current_dir(&deep).output().unwrap();
    let build = || built(&below(&["-v", "build", "--dry-run", "--json"]));
    assert_eq!(project.dry_run(&[]), ("dep-one".into(), false));
    assert_eq!(build(), ("dep-one".into(), true));

    let dep = project.fx.base.join("dep");
    let text = "{ outputs = { self }: { tag = \"new\"; }; }";
    fs::write(dep.join("flake.nix"), text).unwrap();
    git(&project.fx.base, &dep, &["commit", "-qam", "new"]);
    assert_eq!(build(), ("dep-one".into(), true));
    assert_success(&below(&["update"]));
    assert!(!deep.join("flake.lock").exists());
    assert_eq!(build(), ("new-one".into(), false));
    assert_eq!(project.dry_run(&[]), ("new-one".into(), true));
}
