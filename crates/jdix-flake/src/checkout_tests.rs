//! Which checkouts are clean, see [jdix_nix_build::checkout].
use crate::flakeref::FlakeRef;
use std::path::Path;
use std::time::{Duration, SystemTime};

struct Quiet;
impl crate::Reporter for Quiet {}

struct Checkout(tempfile::TempDir);

impl Checkout {
    /// A repository whose `f` is stored as `stored`, checked out again.
    fn new(attributes: &str, stored: &[u8], config: &[(&str, &str)]) -> Self {
        let this = Self(tempfile::tempdir().unwrap());
        this.git(&["init", "-q", "-b", "main"]);
        this.write("flake.nix", b"{ outputs = _: { }; }\n");
        this.write("f", stored);
        this.git(&["add", "-A"]);
        this.git(&["commit", "-qm", "one"]);
        if !attributes.is_empty() {
            this.write(".gitattributes", attributes.as_bytes());
            this.git(&["add", ".gitattributes"]);
            this.git(&["commit", "-qm", "two"]);
        }
        for (key, value) in config {
            this.git(&["config", key, value]);
        }
        std::fs::remove_file(this.path("f")).unwrap();
        std::fs::remove_file(this.path(".git/index")).unwrap();
        this.git(&["reset", "-q", "--hard"]);
        this
    }

    fn path(&self, name: &str) -> std::path::PathBuf {
        self.0.path().join(name)
    }

    fn write(&self, name: &str, contents: &[u8]) {
        std::fs::write(self.path(name), contents).unwrap();
    }

    fn read(&self) -> Vec<u8> {
        std::fs::read(self.path("f")).unwrap()
    }

    fn git(&self, args: &[&str]) {
        let out = std::process::Command::new("git")
            .current_dir(self.0.path())
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
    }

    /// Make the index's file times useless, so that contents decide.
    fn touch(&self) -> &Self {
        set_time(&self.path("f"), SystemTime::now() - Duration::from_secs(99));
        self
    }

    /// Make the index newer than every file, so that its times decide.
    fn settle(&self) -> &Self {
        set_time(
            &self.path(".git/index"),
            SystemTime::now() + Duration::from_secs(99),
        );
        self
    }

    /// An index as `git read-tree` leaves it: without times and sizes.
    fn forget(&self) -> &Self {
        std::fs::remove_file(self.path(".git/index")).unwrap();
        self.git(&["read-tree", "HEAD"]);
        self
    }

    fn clean(&self) -> bool {
        self.opened().unwrap()
    }

    fn opened(&self) -> Result<bool, String> {
        Ok(!self.open()?.git.unwrap().dirty)
    }

    fn open(&self) -> Result<crate::source::Flake, String> {
        let flake = FlakeRef::Local {
            path: self.0.path().canonicalize().unwrap(),
            git: None,
            params: Default::default(),
        };
        crate::source::open(&Quiet, false, &flake).map_err(|err| err.to_string())
    }
}

fn set_time(path: &Path, time: SystemTime) {
    let file = std::fs::File::options().append(true).open(path).unwrap();
    file.set_modified(time).unwrap();
}

const LF: &[u8] = b"one\ntwo\n";
const CRLF: &[u8] = b"one\r\ntwo\r\n";

// Every expectation in this module is what Nix 2.36 does.
#[test]
fn a_checkout_that_git_converted_is_clean() {
    let crlf = [("core.autocrlf", "true")];
    let eol = [("core.eol", "crlf")];
    for (attributes, stored, config, on_disk) in [
        ("f text eol=crlf\n", LF, &[][..], CRLF),
        ("f eol=crlf\n", LF, &[], CRLF),
        ("* text=auto eol=crlf\n", LF, &[], CRLF),
        ("[attr]win text eol=crlf\nf win\n", LF, &[], CRLF),
        ("* text=auto\n", LF, &eol, CRLF),
        ("f crlf\n", LF, &eol, CRLF),
        ("", LF, &crlf, CRLF),
        ("f -text\n", LF, &crlf, LF),
        ("f crlf=input\n", LF, &crlf, LF),
        ("* text=auto eol=crlf\n", b"a\0b\n", &[], b"a\0b\n"),
        ("* text=auto eol=crlf\n", CRLF, &[], CRLF),
        ("* text=auto eol=crlf\n", b"a\r\nb\n", &[], b"a\r\nb\n"),
        ("f text eol=crlf\n", b"a\rb\n", &[], b"a\rb\r\n"),
        ("f filter=lfs -text\n", LF, &[], LF),
    ] {
        let checkout = Checkout::new(attributes, stored, config);
        assert_eq!(checkout.read(), on_disk, "{attributes}");
        assert!(checkout.touch().clean(), "{attributes} {config:?}");
    }
    let ident = Checkout::new("f ident\n", b"$Id$\n", &[]);
    assert!(ident.read().starts_with(b"$Id: "));
    assert!(ident.touch().clean());
    ident.write("f", &[&ident.read()[..], b"x\n"].concat());
    assert!(!ident.clean());
}

#[test]
fn a_changed_file_is_dirty_whatever_its_line_endings() {
    for (attributes, on_disk) in [
        ("f text eol=crlf\n", &b"one\r\nTWO\r\n"[..]),
        ("f text eol=crlf\n", b"one\r\ntwo\n"),
        // The size isn't the one of the checkout.
        ("f text eol=crlf\n", LF),
        ("* text=auto\n", CRLF),
        ("f -text\n", CRLF),
    ] {
        let checkout = Checkout::new(attributes, LF, &[]);
        checkout.write("f", on_disk);
        assert!(!checkout.clean(), "{attributes} {on_disk:?}");
    }
}

#[test]
fn contents_decide_without_a_size_in_the_index() {
    for (attributes, on_disk, clean) in [
        ("f text\n", CRLF, true),
        ("f text eol=crlf\n", LF, true),
        ("f text=input\n", CRLF, true),
        ("f text filter=up\n", CRLF, true),
        ("f text working-tree-encoding=ISO-8859-1\n", CRLF, true),
        ("f text=other\n", CRLF, false),
        ("f -text\n", CRLF, false),
        ("", CRLF, false),
        ("f text\n", b"one\r\nTWO\r\n", false),
    ] {
        let checkout = Checkout::new(attributes, LF, &[]);
        checkout.write("f", on_disk);
        assert_eq!(checkout.forget().clean(), clean, "{attributes}");
    }
    // Git refuses these values, but Nix goes on.
    for (attributes, key) in [("", "core.autocrlf"), ("f text\n", "core.eol")] {
        let checkout = Checkout::new(attributes, LF, &[]);
        checkout.write("f", CRLF);
        checkout.forget().git(&["config", key, "other"]);
        assert!(checkout.clean(), "{key}");
    }
    // Attributes count before Git tracks them.
    let checkout = Checkout::new("", LF, &[]);
    checkout.write("f", CRLF);
    checkout.forget().write(".gitattributes", b"f text\n");
    assert!(checkout.clean());
}

// Git stores such a file differently now than it did, so only the times
// of the index can say that nothing changed.
#[test]
fn times_decide_before_contents() {
    let checkout = Checkout::new("f text\n", CRLF, &[]);
    assert!(checkout.settle().clean());
    assert!(!checkout.touch().clean());
}

#[test]
fn a_filter_never_runs() {
    let config = [
        ("filter.up.clean", "touch RAN; tr A-Z a-z"),
        ("filter.up.smudge", "tr a-z A-Z"),
        ("filter.up.required", "true"),
    ];
    let checkout = Checkout::new("f filter=up\n", LF, &config);
    assert_eq!(checkout.read(), b"ONE\nTWO\n");
    let _ = std::fs::remove_file(checkout.path("RAN"));
    assert!(checkout.settle().clean());
    assert!(!checkout.touch().clean());
    assert!(!checkout.path("RAN").exists());
}

#[test]
fn no_command_of_the_configuration_runs() {
    let checkout = Checkout::new("f text eol=crlf filter=x diff=x merge=x\n", LF, &[]);
    let run = checkout.path("run");
    std::fs::write(&run, "#!/bin/sh\ntouch \"$0.RAN\"\nexit 1\n").unwrap();
    std::fs::create_dir(checkout.path("hooks")).unwrap();
    let names = ["post-index-change", "post-checkout", "fsmonitor-watchman"];
    let hooks = names.map(|name| checkout.path("hooks").join(name));
    for hook in &hooks {
        std::fs::copy(&run, hook).unwrap();
    }
    #[cfg(unix)]
    for file in hooks.iter().chain([&run]) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let program = run.to_str().unwrap();
    let config = checkout.path(".git/config");
    let mut text = std::fs::read_to_string(&config).unwrap();
    text += &format!(
        "[core]\nhooksPath = {}\nfsmonitor = {program}\nsshCommand = {program}\n\
         askPass = {program}\neditor = {program}\npager = {program}\n\
         alternateRefsCommand = {program}\n[credential]\nhelper = {program}\n\
         [filter \"x\"]\nclean = {program}\nsmudge = {program}\nprocess = {program}\n\
         required = true\n[diff \"x\"]\ncommand = {program}\ntextconv = {program}\n\
         [merge \"x\"]\ndriver = {program}\n[gpg]\nprogram = {program}\n",
        checkout.path("hooks").display(),
    );
    std::fs::write(&config, text).unwrap();
    assert!(checkout.touch().clean());
    checkout.write("f", b"other\n");
    assert!(!checkout.clean());
    assert!(!checkout.path("run.RAN").exists());
    assert!(hooks.iter().all(|h| !h.with_extension("RAN").exists()));
}

/// None of them may block: a pipe without a writer never ends.
#[cfg(unix)]
#[test]
fn a_pipe_or_device_is_not_read() {
    let fresh = || Checkout::new("f text eol=crlf\n", LF, &[]);
    let pipe = |checkout: &Checkout, name: &str| {
        let path = checkout.path(name);
        let made = std::process::Command::new("mkfifo").arg(&path).status();
        assert!(made.unwrap().success());
        path
    };
    // An included one is skipped, as in gix.
    let checkout = fresh();
    let path = pipe(&checkout, "pipe");
    checkout.git(&["config", "include.path", path.to_str().unwrap()]);
    assert!(checkout.touch().clean());
    // The others are refused.
    for value in [path.to_str().unwrap(), "/dev/zero"] {
        // Not with `git config`: Git itself waits for the included pipe.
        let config = checkout.path(".git/config");
        let mut text = std::fs::read_to_string(&config).unwrap();
        text += &format!("[core]\nattributesFile = {value}\n");
        std::fs::write(&config, text).unwrap();
        assert!(
            checkout
                .opened()
                .unwrap_err()
                .contains("isn't a regular file")
        );
    }
    for name in [
        ".git/config",
        ".git/config.worktree",
        ".git/info/attributes",
        ".gitattributes",
    ] {
        let checkout = fresh();
        let _ = std::fs::remove_file(checkout.path(name));
        if name == ".gitattributes" {
            checkout.git(&["rm", "-q", "--cached", name]);
            checkout.git(&["commit", "-qm", "untracked"]);
        }
        pipe(&checkout, name);
        let err = checkout.touch().opened().unwrap_err();
        assert!(err.contains("isn't a regular file"), "{name}: {err}");
    }
}

#[test]
fn a_linked_worktree_uses_the_shared_configuration() {
    let checkout = Checkout::new("", LF, &[("core.autocrlf", "true")]);
    checkout.git(&["worktree", "add", "-q", "--detach", "linked"]);
    let linked = checkout.path("linked").canonicalize().unwrap();
    assert_eq!(std::fs::read(linked.join("f")).unwrap(), b"one\r\ntwo\r\n");
    let open = || {
        let flake = FlakeRef::Local {
            path: linked.clone(),
            git: None,
            params: Default::default(),
        };
        let flake = crate::source::open(&Quiet, false, &flake);
        flake.map(|flake| !flake.git.unwrap().dirty)
    };
    set_time(
        &linked.join("f"),
        SystemTime::now() - Duration::from_secs(99),
    );
    assert!(open().unwrap());
    let mut text = std::fs::read(checkout.path(".git/config")).unwrap();
    text.extend_from_slice(b"[url \"https://user:secret@host/\n");
    checkout.write(".git/config", &text);
    let err = open().unwrap_err().to_string();
    assert!(err.contains("config is invalid"), "{err}");
    assert!(!err.contains("secret"), "{err}");
}

#[test]
fn the_configuration_of_a_worktree_counts_only_with_the_extension() {
    let checkout = Checkout::new("", LF, &[]);
    checkout.write("f", b"one\r\ntwo\r\n");
    checkout.write(".git/config.worktree", b"[core]\n\tautocrlf = true\n");
    assert!(!checkout.forget().clean());
    checkout.git(&["config", "extensions.worktreeConfig", "true"]);
    assert!(checkout.clean());

    checkout.write(".git/config.worktree", b"[secret\n");
    let err = checkout.opened().unwrap_err();
    assert!(err.contains("line 1 of "), "{err}");
    assert!(!err.contains("secret"), "{err}");
    let config = checkout.path(".git/config");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, text.replace("worktreeConfig = true", "")).unwrap();
    assert!(!checkout.opened().unwrap());
}

#[test]
fn a_nearer_attribute_file_wins_and_counts_only_below_it() {
    let checkout = Checkout::new("*.t eol=crlf\n", LF, &[]);
    std::fs::create_dir_all(checkout.path("a/b")).unwrap();
    checkout.write("a/.gitattributes", b"*.t -text\n");
    checkout.write(
        "a/b/.gitattributes",
        b"[attr]lines text eol=crlf\nx.t eol=crlf text\n",
    );
    for name in ["a/b/x.t", "a/x.t", "b.t"] {
        checkout.write(name, b"one\n");
    }
    checkout.git(&["add", "-A"]);
    checkout.git(&["commit", "-qm", "more"]);
    for name in ["a/b/x.t", "b.t"] {
        checkout.write(name, b"one\r\n");
    }
    assert!(checkout.forget().clean());
    checkout.write("a/x.t", b"one\r\n");
    assert!(!checkout.clean());
}

#[test]
fn an_object_that_cannot_be_read_is_not_described() {
    // Git's rule for `text=auto` needs the stored file, and a missing `.gitattributes` counts as it
    // is in the index.
    for name in ["f", ".gitattributes"] {
        let checkout = Checkout::new("f text=auto\n", LF, &[]);
        let out = std::process::Command::new("git")
            .current_dir(checkout.0.path())
            .args(["rev-parse", &format!("HEAD:{name}")])
            .output()
            .unwrap();
        let id = String::from_utf8(out.stdout).unwrap();
        let (directory, file) = id.trim().split_at(2);
        checkout.write("f", b"one\r\ntwo\r\n");
        // The index has no sizes, so that contents decide.
        checkout.forget();
        if name == ".gitattributes" {
            std::fs::remove_file(checkout.path(name)).unwrap();
            checkout.git(&["update-index", "--assume-unchanged", name]);
        }
        let object = checkout.path(&format!(".git/objects/{directory}/{file}"));
        std::fs::remove_file(&object).unwrap();
        std::fs::write(&object, "secret").unwrap();
        let err = checkout.opened().unwrap_err();
        assert!(
            err.contains("reading the Git repository: "),
            "{name}: {err}"
        );
        assert!(err.ends_with(".git is missing or damaged"), "{name}: {err}");
        assert!(!err.contains(file) && !err.contains("secret"), "{err}");
    }
}

#[cfg(unix)]
#[test]
fn a_link_in_place_of_a_folder_is_a_change() {
    for mark in [None, Some("--skip-worktree"), Some("--assume-unchanged")] {
        let checkout = Checkout::new("", LF, &[]);
        std::fs::create_dir_all(checkout.path("a/b")).unwrap();
        for name in ["a/b/f", "a/b/g"] {
            checkout.write(name, LF);
        }
        checkout.git(&["add", "-A"]);
        checkout.git(&["commit", "-qm", "folder"]);
        if let Some(mark) = mark {
            checkout.git(&["update-index", mark, "a/b/f", "a/b/g"]);
        }
        assert!(checkout.clean());
        std::fs::rename(checkout.path("a"), checkout.path("other")).unwrap();
        std::os::unix::fs::symlink("other", checkout.path("a")).unwrap();
        let assumed = mark == Some("--assume-unchanged");
        let flake = checkout.open().unwrap();
        assert_eq!(!flake.git.as_ref().unwrap().dirty, assumed, "{mark:?}");
        let source = flake.snapshot.source().unwrap();
        let link = source.entries().any(|(path, _)| path == b"a");
        assert_eq!(link, assumed, "{mark:?}");
    }
}

#[test]
fn macros_that_expand_too_far_give_no_verdict() {
    let mut attributes = "[attr]m0 text\n".to_owned();
    for index in 1..30 {
        let last = index - 1;
        attributes += &format!("[attr]m{index} m{last} m{last}\n");
    }
    attributes += "f m29\n";
    let checkout = Checkout::new(&attributes, LF, &[]);
    checkout.write("f", b"one\r\ntwo\r\n");
    let err = checkout.forget().opened().unwrap_err();
    assert!(err.contains("more than 4 MiB"), "{err}");
}

/// Git and Nix go on without it. A link to itself can't be read by root, either.
#[cfg(unix)]
#[test]
fn an_attribute_file_that_cannot_be_read_does_not_count() {
    #[derive(Default)]
    struct Warnings(std::sync::Mutex<Vec<String>>);
    impl crate::Reporter for Warnings {
        fn warn(&self, message: &str) {
            self.0.lock().unwrap().push(message.into());
        }
    }
    let open = |checkout: &Checkout| {
        let flake = FlakeRef::Local {
            path: checkout.0.path().canonicalize().unwrap(),
            git: None,
            params: Default::default(),
        };
        let report = Warnings::default();
        let flake = crate::source::open(&report, false, &flake).unwrap();
        (!flake.git.unwrap().dirty, report.0.into_inner().unwrap())
    };
    let checkout = Checkout::new("", b"one\r\n", &[]);
    let link = checkout.path(".git/loop");
    std::os::unix::fs::symlink("loop", &link).unwrap();
    checkout.git(&["config", "core.attributesFile", link.to_str().unwrap()]);
    // The file's times are enough.
    assert_eq!(open(checkout.settle()), (true, vec![]));
    let (clean, warnings) = open(checkout.touch());
    assert!(clean);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains(".git/loop can't be read"),
        "{warnings:?}"
    );
}

#[test]
fn an_encoding_is_not_decoded() {
    let utf16 = b"o\0n\0e\0\n\0";
    let checkout = Checkout::new("", LF, &[]);
    checkout.write(".gitattributes", b"f text working-tree-encoding=UTF-16LE\n");
    checkout.write("f", utf16);
    checkout.git(&["add", "-A"]);
    checkout.git(&["commit", "-qm", "encoded"]);
    assert!(checkout.settle().clean());
    assert!(!checkout.touch().clean());
}

#[test]
fn the_index_must_be_as_head() {
    let checkout = Checkout::new("", LF, &[]);
    assert!(checkout.clean());
    checkout.write("f", b"staged\n");
    checkout.git(&["add", "f"]);
    checkout.write("f", LF);
    assert!(!checkout.clean());
}

// Git sorts the directory `a` as `a/`, so after `a.b` and before `a0`.
#[test]
fn nested_directories_are_compared_with_head() {
    let checkout = Checkout::new("", LF, &[]);
    for name in ["a/b/c/one", "a/b/two", "a.b", "a0", "a/d/three", "z/y/x"] {
        let path = checkout.path(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, name).unwrap();
    }
    checkout.git(&["add", "-A"]);
    assert!(!checkout.clean());
    checkout.git(&["commit", "-qm", "nested"]);
    assert!(checkout.clean());
    checkout.write("a/b/c/one", b"else");
    assert!(!checkout.clean());
}

#[test]
fn git_can_be_told_to_ignore_a_change() {
    let checkout = Checkout::new("", LF, &[]);
    checkout.write("f", b"else\n");
    assert!(!checkout.clean());
    checkout.git(&["update-index", "--assume-unchanged", "f"]);
    assert!(checkout.clean());
    checkout.git(&["update-index", "--no-assume-unchanged", "f"]);
    checkout.git(&["update-index", "--skip-worktree", "f"]);
    assert!(checkout.clean());
    std::fs::remove_file(checkout.path("f")).unwrap();
    assert!(!checkout.clean());
    checkout.git(&["update-index", "--no-skip-worktree", "f"]);
    checkout.git(&["update-index", "--assume-unchanged", "f"]);
    assert!(checkout.clean());
}

#[test]
fn a_mode_counts_unless_the_configuration_says_no() {
    use std::os::unix::fs::PermissionsExt;
    let checkout = Checkout::new("", LF, &[]);
    let mode = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(checkout.path("f"), mode).unwrap();
    assert!(!checkout.clean());
    checkout.git(&["config", "core.fileMode", "false"]);
    assert!(checkout.clean());
    std::fs::remove_file(checkout.path("f")).unwrap();
    std::os::unix::fs::symlink("flake.nix", checkout.path("f")).unwrap();
    assert!(!checkout.clean());
}
