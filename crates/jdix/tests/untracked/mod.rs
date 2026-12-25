//! A Git flake reads only what Git tracks. Errors name the file that Git does
//! not, and the command that fixes it.
use super::support::{Fixture, assert_failure, assert_success, stderr, stdout, system};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A Git flake with one input, `dep`, which is another repository.
struct Project {
    fx: Fixture,
    dir: PathBuf,
}

impl Project {
    fn new(outputs: &str) -> Self {
        let fx = Fixture::new();
        let (dep, dir) = (fx.base.join("dep"), fx.base.join("project"));
        for dir in [&dep, &dir] {
            fs::create_dir(dir).unwrap();
        }
        let project = Self { fx, dir };
        fs::write(
            dep.join("flake.nix"),
            "{ outputs = _: { v = 1; missing = import ./extra.nix; }; }\n",
        )
        .unwrap();
        fs::write(
            project.dir.join("flake.nix"),
            format!(
                "{{ inputs.dep.url = \"git+file://{}\"; outputs = {{ self, dep }}: {{ {outputs} }}; }}\n",
                dep.display()
            ),
        )
        .unwrap();
        for dir in [&dep, &project.dir] {
            project.git_in(dir, &["init", "-q", "-b", "main"]);
            project.git_in(dir, &["add", "-A"]);
            project.git_in(dir, &["commit", "-qm", "init"]);
        }
        project
    }

    /// [Self::new] with its lock committed.
    fn locked(outputs: &str) -> Self {
        let project = Self::new(outputs);
        assert_success(&project.jdix(&["lock"]));
        project.git(&["add", "flake.lock"]);
        project.git(&["commit", "-qm", "lock"]);
        project
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.dir.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn git(&self, args: &[&str]) -> String {
        self.git_in(&self.dir, args)
    }

    fn git_in(&self, dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &self.fx.base)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert_success(&out);
        stdout(&out)
    }

    fn jdix(&self, args: &[&str]) -> Output {
        let mut command = self.fx.jdix();
        command.current_dir(&self.dir).args(args).output().unwrap()
    }

    /// The shim, as `nix`.
    fn nix(&self, args: &[&str]) -> Output {
        self.jdix(&[&["nix"], args].concat())
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.dir.join(path)).unwrap()
    }

    fn eval(&self, attribute: &str) -> Output {
        self.jdix(&["--no-warn-dirty", "eval", attribute])
    }

    /// The end of the warning that the native lock commands print.
    fn lock_warning(&self) -> String {
        let root = self.dir.display();
        format!(
            "warning: Git does not track '{root}/flake.lock', so evaluation and Nix ignore it; \
             run: git -C '{root}' --literal-pathspecs add -f '{root}/flake.lock'\n"
        )
    }

    /// The error for `path`, as jdix prints it.
    fn untracked(&self, path: &str) -> String {
        let root = self.dir.display();
        format!(
            "error: Path '{path}' in the repository \"{root}\" is not tracked by Git.\n       \
             To make it visible to Nix, run:\n\n       git -C \"{root}\" add -N \"{path}\"\n"
        )
    }
}

#[test]
fn a_missing_file_that_git_does_not_track_is_named() {
    let sys = system();
    let project = Project::locked(&format!(
        r#"
  imported = import ./extra.nix;
  read = builtins.readFile ./dir/data.txt;
  listed = builtins.readDir ./dir;
  copied = "${{./dir/data.txt}}";
  whole = import ./dir;
  exists = builtins.pathExists ./extra.nix;
  packages.{sys}.default = derivation {{ name = import ./extra.nix; system = "{sys}"; builder = "/never"; }};
"#
    ));
    // Nothing to add: the file is not there at all.
    let out = project.eval(".#imported");
    assert!(
        stderr(&out).starts_with("error: missing source file \"extra.nix\"\n"),
        "{}",
        stderr(&out)
    );

    project.write("extra.nix", "\"extra\"\n");
    project.write("dir/data.txt", "data\n");
    for (attribute, path) in [
        ("imported", "extra.nix"),
        ("read", "dir/data.txt"),
        ("listed", "dir"),
        ("copied", "dir/data.txt"),
        ("whole", "dir"),
    ] {
        let out = project.eval(&format!(".#{attribute}"));
        assert_eq!(out.status.code(), Some(1), "{attribute}");
        assert!(
            stderr(&out).starts_with(&project.untracked(path)),
            "{attribute}: {}",
            stderr(&out)
        );
    }
    let out = project.jdix(&["--no-warn-dirty", "build", "--dry-run"]);
    assert!(
        stderr(&out).starts_with(&project.untracked("extra.nix")),
        "{}",
        stderr(&out)
    );
    // As in Nix, an untracked file still does not exist.
    assert_eq!(stdout(&project.eval(".#exists")), "false\n");

    // The commands that the errors give are enough.
    project.git(&["add", "-N", "extra.nix"]);
    project.git(&["add", "-N", "dir/data.txt"]);
    assert_eq!(stdout(&project.eval(".#imported")), "\"extra\"\n");
    assert_eq!(stdout(&project.eval(".#read")), "\"data\\n\"\n");
    assert_success(&project.jdix(&["build", "--dry-run"]));
    // `./dir` has no default.nix, tracked or not.
    let out = project.eval(".#whole");
    assert!(
        stderr(&out).starts_with("error: missing source file \"dir/default.nix\"\n"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn a_file_that_git_add_would_not_provide_is_not_suggested() {
    let project = Project::locked(
        "dep = dep.missing; probed = if builtins.pathExists ./extra.nix then 0 else dep.missing; \
         gone = import ./gone/extra.nix; sub = import ./sub/extra.nix; own = import ./.git/extra.nix; \
         link = import ./link.nix; through = import ./linked/extra.nix; case = import ./EXTRA.nix;",
    );
    project.write("extra.nix", "1\n");
    project.write("real/extra.nix", "2\n");
    // Another repository, and the files of Git itself.
    project.write("sub/extra.nix", "3\n");
    project.git_in(&project.dir.join("sub"), &["init", "-q"]);
    project.write(".git/extra.nix", "4\n");
    // A submodule that is not checked out, but has a file.
    project.write("gone/extra.nix", "5\n");
    let head = project.git(&["rev-parse", "HEAD"]);
    let link = format!("160000,{},gone", head.trim());
    project.git(&["update-index", "--add", "--cacheinfo", &link]);
    // Links that Git tracks, to files that it does not.
    symlink("extra.nix", project.dir.join("link.nix")).unwrap();
    symlink("real", project.dir.join("linked")).unwrap();
    project.git(&["add", "link.nix", "linked"]);

    // `dep` has no extra.nix. The one here is not the file it needs.
    for (attribute, path) in [
        ("dep", "extra.nix"),
        ("probed", "extra.nix"),
        ("gone", "gone/extra.nix"),
        ("sub", "sub/extra.nix"),
        ("own", ".git/extra.nix"),
        ("case", "EXTRA.nix"),
    ] {
        let out = project.eval(&format!(".#{attribute}"));
        assert!(
            stderr(&out).starts_with(&format!("error: missing source file \"{path}\"\n")),
            "{attribute}: {}",
            stderr(&out)
        );
    }
    for (attribute, path) in [("link", "extra.nix"), ("through", "real")] {
        let out = project.eval(&format!(".#{attribute}"));
        assert!(
            stderr(&out).starts_with(&project.untracked(path)),
            "{attribute}: {}",
            stderr(&out)
        );
        project.git(&["add", "-N", path]);
        assert_success(&project.eval(&format!(".#{attribute}")));
    }
}

/// The command works as it is printed, whatever the name of the file is.
#[test]
fn the_suggested_command_adds_a_file_with_any_name() {
    let names = [
        "-n.nix",
        "a b's.nix",
        "$(touch pwned)`touch pwned`\".nix",
        "[y]*.nix",
        "a\u{202e}b!.nix",
        "a\u{1b}[2J\nb.nix",
    ];
    let outputs: String = (names.iter().enumerate())
        .map(|(i, name)| {
            let name = name
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('$', "\\$");
            format!("n{i} = import (./. + \"/{name}\");")
        })
        .collect();
    let project = Project::locked(&outputs);
    project.write("y-other.nix", "0\n");
    for name in names {
        project.write(name, "1\n");
    }
    for (i, name) in names.iter().enumerate() {
        let attribute = format!(".#n{i}");
        let text = stderr(&project.eval(&attribute));
        assert!(!text.contains(['\u{1b}', '\u{202e}']), "{text:?}");
        let (_, command) = text.split_once("run:\n\n").expect(&text);
        let command = command.lines().next().unwrap();
        let out = Command::new("sh")
            .current_dir(&project.fx.base)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["-c", command])
            .output()
            .unwrap();
        assert_success(&out);
        assert_success(&project.eval(&attribute));
        let tracked = project.git(&["ls-files", "-z"]);
        assert!(tracked.split('\0').any(|path| path == *name), "{tracked:?}");
    }
    assert!(!project.git(&["ls-files"]).contains("y-other"));
    assert!(!project.fx.base.join("pwned").exists());
}

/// The shell would drop the line break, and Git would look behind the link.
#[test]
fn a_link_whose_name_ends_in_a_line_break_is_not_suggested() {
    let project = Project::locked(
        r#"below = builtins.readDir (./. + "/link\n/sub"); link = builtins.readDir (./. + "/link\n");"#,
    );
    project.write("real/sub/file", "1\n");
    symlink("real", project.dir.join("link\n")).unwrap();
    for attribute in [".#below", ".#link"] {
        let text = stderr(&project.eval(attribute));
        assert!(
            text.starts_with("error: missing source file \"link"),
            "{text}"
        );
        assert!(!text.contains("git -C"), "{text}");
    }
}

#[test]
fn a_lock_file_above_the_current_directory_is_tracked() {
    let project = Project::new("v = dep.v;");
    project.write("a/b/file", "");
    let below = |args: &[&str]| {
        let mut command = project.fx.jdix();
        command.current_dir(project.dir.join("a/b")).args(args);
        let out = command.output().unwrap();
        assert_success(&out);
        out
    };
    let hint = project.lock_warning();
    let out = below(&["lock"]);
    assert!(stderr(&out).ends_with(&hint), "{}", stderr(&out));
    assert_eq!(
        project.git(&["status", "--short"]),
        "?? a/\n?? flake.lock\n"
    );
    below(&["nix", "flake", "lock"]);
    assert_eq!(
        project.git(&["status", "--short"]),
        " A flake.lock\n?? a/\n"
    );
}

#[test]
fn an_ignored_file_needs_force() {
    let project = Project::new("v = import ./extra.nix;");
    project.write(".gitignore", "extra.nix\nflake.lock\n");
    let hint = project.lock_warning();
    let out = project.jdix(&["lock"]);
    assert_success(&out);
    assert!(stderr(&out).ends_with(&hint), "{}", stderr(&out));

    project.write("extra.nix", "1\n");
    for path in ["flake.lock", "extra.nix"] {
        let named = project.untracked(path).replace("add -N", "add -f -N");
        let out = project.eval(".#v");
        assert!(stderr(&out).starts_with(&named), "{}", stderr(&out));
        project.git(&["add", "-f", "-N", path]);
    }
    assert_eq!(stdout(&project.eval(".#v")), "1\n");
}

#[test]
fn a_directory_is_suggested_only_if_git_can_add_it() {
    let project = Project::locked("v = builtins.readDir ./dir;");
    let missing = |out: &Output| stderr(out).starts_with("error: missing source file \"dir\"\n");
    // Git tracks files, so there is nothing to add here.
    fs::create_dir_all(project.dir.join("dir/deep/empty")).unwrap();
    let out = project.eval(".#v");
    assert!(missing(&out), "{}", stderr(&out));
    project.write("dir/nested/file", "");
    project.git_in(&project.dir.join("dir/nested"), &["init", "-q"]);
    let out = project.eval(".#v");
    assert!(missing(&out), "{}", stderr(&out));

    // Every file in it is ignored, but not the directory.
    project.write(".gitignore", "*.log\n");
    project.write("dir/deep/a.log", "");
    project.write("dir/deep/b.log", "");
    let named = project.untracked("dir").replace("add -N", "add -f -N");
    let out = project.eval(".#v");
    assert!(stderr(&out).starts_with(&named), "{}", stderr(&out));

    project.write("dir/deep/file", "");
    let out = project.eval(".#v");
    assert!(
        stderr(&out).starts_with(&project.untracked("dir")),
        "{}",
        stderr(&out)
    );
    fs::remove_dir_all(project.dir.join("dir/nested")).unwrap();
    project.git(&["add", "-N", "dir"]);
    assert_eq!(stdout(&project.eval(".#v")), "{ deep = \"directory\"; }\n");
}

#[test]
fn an_untracked_lock_file_is_not_blamed_for_other_errors() {
    let project = Project::new("");
    assert_success(&project.jdix(&["lock"]));
    for flake in [
        "{ nixConfig = 5; outputs = _: { v = 1; }; }",
        "{ outputs = _: { v = builtins.getFlake \"github:a/b\"; }; }",
        "{ outputs = _: { v = throw \"no\"; }; }",
    ] {
        project.write("flake.nix", flake);
        let out = project.eval(".#v");
        assert_eq!(out.status.code(), Some(1), "{flake}");
        assert!(!stderr(&out).contains("tracked"), "{}", stderr(&out));
    }
}

#[test]
fn an_untracked_lock_file_is_named() {
    let sys = system();
    let project = Project::new(&format!(
        r#"v = dep.v; packages.{sys}.default = derivation {{ name = "a"; system = "{sys}"; builder = "/never"; }};"#
    ));
    // Without a lock there is nothing to add.
    let out = project.eval(".#v");
    assert_eq!(out.status.code(), Some(1));
    assert!(!stderr(&out).contains("tracked"), "{}", stderr(&out));

    assert_success(&project.jdix(&["lock"]));
    for args in [
        &["eval", ".#v"][..],
        &["ls"],
        &["build", "--dry-run"],
        &["run", "--no-build"],
    ] {
        let out = project.jdix(&[&["--no-warn-dirty"], args].concat());
        assert_failure(&out, 1, &project.untracked("flake.lock"));
    }
    project.git(&["add", "-N", "flake.lock"]);
    assert_eq!(stdout(&project.eval(".#v")), "1\n");
}

#[test]
fn the_shim_lets_git_track_a_new_lock_file() {
    let project = Project::new("v = dep.v;");
    project.write("sub/file", "a\n");
    project.write("unstaged", "a\n");
    project.write("other", "a\n");
    project.git(&["add", "sub", "unstaged"]);
    project.write("unstaged", "b\n");
    let index = project.git(&["ls-files", "--stage"]);
    let out = project.nix(&["flake", "lock"]);
    assert_success(&out);
    assert!(!stderr(&out).contains("track"), "{}", stderr(&out));

    // Its contents stay unstaged, and the rest of the index is as it was.
    let new = "100644 e69de29bb2d1d6434b8b29ae775ad8c2e48c5391 0\tflake.lock\n";
    let staged = project.git(&["ls-files", "--stage"]);
    assert!(staged.contains(new), "{staged}");
    assert_eq!(staged.replace(new, ""), index);
    let status = " A flake.lock\nA  sub/file\nAM unstaged\n?? other\n";
    assert_eq!(project.git(&["status", "--short"]), status);
    assert_eq!(
        project.git(&["diff", "--cached", "--name-only"]),
        "sub/file\nunstaged\n"
    );
    project.git(&["fsck", "--strict"]);
    assert_eq!(stdout(&project.eval(".#v")), "1\n");

    // Nothing more to do for a tracked lock, whether or not it changes.
    let bytes = fs::read(project.dir.join(".git/index")).unwrap();
    assert_success(&project.nix(&["flake", "lock"]));
    assert_success(&project.nix(&["flake", "update"]));
    assert_eq!(fs::read(project.dir.join(".git/index")).unwrap(), bytes);

    project.git(&["commit", "-qam", "all"]);
    assert_eq!(project.git(&["status", "--short"]), "?? other\n");
    assert_eq!(
        project.git(&["show", "HEAD:flake.lock"]),
        fs::read_to_string(project.dir.join("flake.lock")).unwrap()
    );
}

#[test]
fn the_shim_keeps_git_aware_of_a_quick_edit() {
    let project = Project::new("v = dep.v;");
    // An edit that only the age of the index gives away: `git add` wrote the
    // index in the tick of the clock in which the file changed.
    let tick = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    let set = |path: &str| {
        let file = fs::File::options()
            .append(true)
            .open(project.dir.join(path));
        file.unwrap().set_modified(tick).unwrap();
    };
    project.git(&["config", "core.trustctime", "false"]);
    project.write("file", "a\n");
    set("file");
    project.git(&["add", "file"]);
    project.git(&["commit", "-qm", "file"]);
    fs::write(project.dir.join("file"), "b\n").unwrap();
    set("file");
    set(".git/index");

    assert_success(&project.nix(&["flake", "lock"]));
    assert_eq!(
        project.git(&["status", "--short"]),
        " M file\n A flake.lock\n"
    );
}

#[test]
fn the_shim_finds_the_index_of_a_new_lock_file() {
    let project = Project::new("v = dep.v;");
    // An existing lock that Git does not track, in a subdirectory.
    project.write("a/flake.nix", &project.read("flake.nix"));
    project.git(&["add", "a/flake.nix"]);
    assert_success(&project.jdix(&["lock", "./a"]));
    assert_eq!(
        project.git(&["status", "--short"]),
        "A  a/flake.nix\n?? a/flake.lock\n"
    );
    assert_success(&project.nix(&["flake", "lock", "./a"]));
    assert_eq!(
        project.git(&["status", "--short"]),
        " A a/flake.lock\nA  a/flake.nix\n"
    );

    // A linked worktree has an index of its own.
    project.git(&["worktree", "add", "-q", "../linked"]);
    let linked = project.fx.base.join("linked");
    assert_success(&project.nix(&["flake", "lock", "../linked"]));
    assert_eq!(
        project.git_in(&linked, &["status", "--short"]),
        " A flake.lock\n"
    );
    assert!(!project.git(&["ls-files"]).contains("\nflake.lock"));

    // A repository without a commit.
    let unborn = project.fx.base.join("unborn");
    fs::create_dir(&unborn).unwrap();
    fs::write(unborn.join("flake.nix"), project.read("flake.nix")).unwrap();
    project.git_in(&unborn, &["init", "-q"]);
    project.git_in(&unborn, &["add", "flake.nix"]);
    assert_success(&project.nix(&["flake", "lock", "../unborn"]));
    assert_eq!(
        project.git_in(&unborn, &["status", "--short"]),
        " A flake.lock\nA  flake.nix\n"
    );
}

#[test]
fn the_shim_tracks_a_linked_lock_file_as_git_does() {
    let project = Project::new("v = dep.v;");
    assert_success(&project.jdix(&["lock"]));
    fs::rename(
        project.dir.join("flake.lock"),
        project.dir.join("real.lock"),
    )
    .unwrap();
    symlink("real.lock", project.dir.join("flake.lock")).unwrap();
    let entry = || project.git(&["ls-files", "--stage", "flake.lock"]);

    project.git(&["add", "-N", "flake.lock"]);
    let expected = entry();
    assert!(expected.starts_with("120000 "), "{expected}");
    project.git(&["rm", "-q", "--cached", "flake.lock"]);
    assert_success(&project.nix(&["flake", "lock"]));
    assert_eq!(entry(), expected);
}

#[test]
fn the_shim_leaves_some_new_lock_files_untracked() {
    let project = Project::new("v = dep.v;");
    let lock = project.dir.join("flake.lock");
    let path = format!("path:{}", project.dir.display());
    assert_success(&project.nix(&["flake", "lock", &path]));
    assert_eq!(project.git(&["status", "--short"]), "?? flake.lock\n");
    fs::remove_file(&lock).unwrap();

    // Another Git process has the index. The lock file is written all the same.
    project.write(".git/index.lock", "");
    let out = project.nix(&["flake", "lock"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(
        err.contains("adding 'flake.lock' to the Git index"),
        "{err}"
    );
    assert!(lock.exists());
    fs::remove_file(project.dir.join(".git/index.lock")).unwrap();
    assert_eq!(project.git(&["status", "--short"]), "?? flake.lock\n");
    fs::remove_file(&lock).unwrap();

    project.write(".gitignore", "*.lock\n");
    project.git(&["add", ".gitignore"]);
    let out = project.nix(&["flake", "lock"]);
    assert_success(&out);
    assert!(
        stderr(&out).ends_with(&project.lock_warning()),
        "{}",
        stderr(&out)
    );
    assert!(lock.exists());
    assert_eq!(project.git(&["status", "--short"]), "A  .gitignore\n");
}

#[test]
fn native_lock_commands_say_how_to_track_a_new_lock_file() {
    let project = Project::new("v = dep.v;");
    let index = fs::read(project.dir.join(".git/index")).unwrap();
    let hint = project.lock_warning();
    // Also when the lock file is up to date.
    for args in [&["lock"][..], &["lock"], &["update"], &["update", "dep"]] {
        let out = project.jdix(args);
        assert_success(&out);
        assert!(stderr(&out).ends_with(&hint), "{args:?}: {}", stderr(&out));
    }
    let out = project.jdix(&["lock", "path:."]);
    assert_success(&out);
    assert!(!stderr(&out).contains("track"), "{}", stderr(&out));
    assert_eq!(fs::read(project.dir.join(".git/index")).unwrap(), index);

    project.git(&["add", "flake.lock"]);
    let out = project.jdix(&["lock"]);
    assert_success(&out);
    assert!(!stderr(&out).contains("track"), "{}", stderr(&out));
    assert_eq!(stdout(&project.eval(".#v")), "1\n");
}
