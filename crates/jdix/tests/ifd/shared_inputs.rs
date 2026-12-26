//! Builds during evaluation share one unpacked copy of a large locked input.
use super::*;
use jdix_flake::realise::Runtime;
use std::cell::Cell;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::rc::Rc;

/// From this many files and directories on an input is shared.
const LARGE: usize = 5_000;

/// The flake of [super::fixture] with an input of so many entries. `one` and `two` are
/// named after files of it that two derivations read.
fn fixture(entries: usize) -> Option<Fixture> {
    let fx = super::fixture()?;
    let big = fx.base.join("big");
    fs::create_dir(&big).unwrap();
    // The directory itself counts.
    for file in 1..entries {
        fs::write(big.join(format!("f{file}")), "").unwrap();
    }
    for name in ["one", "two"] {
        fs::rename(
            big.join(if name == "one" { "f1" } else { "f2" }),
            big.join(name),
        )
        .unwrap();
        fs::write(big.join(name), format!("\"{name}\"\n")).unwrap();
    }
    let git = |args: &[&str]| crate::evaluations::git(&fx.home, &big, args);
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-qm", "all"]);
    let input = format!(
        "inputs.big = {{ url = \"git+file://{}\"; flake = false; }};\n  outputs = {{ self, big }}:",
        big.display()
    );
    edit(&fx, "outputs = { self }:", &input);
    for name in ["one", "two"] {
        edit(
            &fx,
            &format!(r#"{name} = mk "{name}-${{import generated}}""#),
            &format!(
                r#"{name} = mk "{name}-${{import (make "read-{name}" "read x < ${{big}}/{name}; echo $x > $out")}}""#
            ),
        );
    }
    assert_success(&run(&fx, &["lock"]));
    Some(fx)
}

fn eval(fx: &Fixture, name: &str) -> String {
    let out = run(fx, &["eval", "--raw", &format!(".#{name}.name")]);
    assert_success(&out);
    assert_eq!(stdout(&out).trim(), format!("{name}-{name}"));
    stderr(&out)
}

/// The objects in the directory `store`.
fn objects(store: &Path) -> Vec<PathBuf> {
    let entries = fs::read_dir(store).into_iter().flatten();
    let paths = entries.map(|entry| entry.unwrap().path());
    let hidden = |path: &PathBuf| path.file_name().unwrap().as_encoded_bytes()[0] == b'.';
    let mut found: Vec<_> = paths.filter(|path| !hidden(path)).collect();
    found.sort();
    found
}

fn shared(fx: &Fixture) -> Vec<PathBuf> {
    objects(&fx.root.join("inputs/store"))
}

#[test]
fn two_evaluations_use_one_copy() {
    let Some(fx) = fixture(LARGE) else { return };
    assert!(eval(&fx, "one").contains(BUILT));
    let [input] = &shared(&fx)[..] else { panic!() };
    let first = input.metadata().unwrap();
    assert!(eval(&fx, "two").contains(BUILT));
    // An edit makes new builds.
    edit(&fx, "      one = mk", "      # edited\n      one = mk");
    assert!(eval(&fx, "one").contains(BUILT));
    assert!(!eval(&fx, "one").contains(BUILT));
    assert_eq!(shared(&fx), std::slice::from_ref(input));
    let last = input.metadata().unwrap();
    assert_eq!((last.ino(), last.ctime()), (first.ino(), first.ctime()));
    // Nobody else can look, and no build has its own.
    let mode = fx.root.join("inputs").metadata().unwrap().mode();
    assert_eq!(mode & 0o077, 0);
    let dirs = builds(&fx);
    assert_eq!(dirs.len(), 3);
    for dir in dirs {
        assert!(!dir.join("store").join(input.file_name().unwrap()).exists());
        let list = fs::read_to_string(dir.join("inputs")).unwrap();
        let name = input.file_name().unwrap().to_str().unwrap();
        assert_eq!(list, format!("/nix/store/{name}\n"));
    }
}

#[test]
fn a_small_input_stays_with_its_build() {
    let Some(fx) = fixture(LARGE - 1) else { return };
    eval(&fx, "one");
    assert!(!fx.root.join("inputs").exists());
    assert!(!builds(&fx)[0].join("inputs").exists());
}

#[test]
fn a_changed_copy_is_unpacked_again() {
    let Some(fx) = fixture(LARGE) else { return };
    eval(&fx, "one");
    let [input] = &shared(&fx)[..] else { panic!() };
    let writable = |mode| fs::set_permissions(input, fs::Permissions::from_mode(mode)).unwrap();
    for missing in [false, true] {
        writable(0o755);
        let file = input.join("two");
        fs::remove_file(&file).unwrap();
        if !missing {
            fs::write(&file, "\"evil\"\n").unwrap();
        }
        writable(0o555);
        // Neither a new build nor one that is there already uses it.
        edit(&fx, "      one = mk", "      # edited\n      one = mk");
        assert!(eval(&fx, "two").contains(BUILT));
        assert_eq!(fs::read_to_string(&file).unwrap(), "\"two\"\n");
        eval(&fx, "one");
    }
}

/// What no list names can go any time, so nothing is read with its help.
#[test]
fn a_build_that_lost_its_list_is_made_again() {
    let Some(fx) = fixture(LARGE) else { return };
    eval(&fx, "one");
    let [dir] = &builds(&fx)[..] else { panic!() };
    fs::remove_file(dir.join("inputs")).unwrap();
    assert!(eval(&fx, "one").contains(BUILT));
    assert!(!eval(&fx, "one").contains(BUILT));
    let left = builds(&fx);
    assert!(left.iter().any(|dir| dir.join("inputs").exists()));
    assert_eq!(shared(&fx).len(), 1);
}

/// Knowing the hash of an input gives nobody its contents.
#[test]
fn another_project_needs_the_input_itself() {
    let Some(fx) = fixture(LARGE) else { return };
    eval(&fx, "one");
    fs::rename(fx.base.join("big"), fx.base.join("away")).unwrap();
    fs::remove_dir_all(fx.base.join("xdg-cache")).unwrap();
    let other = fx.base.join("other");
    fs::create_dir(&other).unwrap();
    for file in ["flake.nix", "flake.lock"] {
        fs::copy(fx.flake.join(file), other.join(file)).unwrap();
    }
    let args = ["eval", "--raw", ".#two.name"];
    let out = fx.jdix().current_dir(&other).args(args).output().unwrap();
    let err = failure(&out);
    assert!(err.contains("big") && !err.contains(BUILT), "{err}");
}

#[cfg(debug_assertions)]
#[test]
fn a_collection_deletes_what_no_build_uses() {
    collection(false);
}

#[cfg(debug_assertions)]
#[test]
fn a_collection_beside_other_file_systems_deletes_it_too() {
    collection(true);
}

/// With `crosses`, `local` and `inputs/store` are on file systems of their own.
#[cfg(debug_assertions)]
fn collection(crosses: bool) {
    let Some(fx) = fixture(LARGE) else { return };
    fx.publish("hello", &hello_tree(), &fx.trusted);
    let collect = |kill: &str| {
        let mut command = fx.jdix();
        let command = crate::sharing::collecting(&mut command).env("JDIX_TEST_SHARE_KILL", kill);
        if crosses {
            command.env("JDIX_TEST_CROSS_DEVICES", "1");
        }
        command.args(["build", ".#hello", "-v"]).output().unwrap()
    };
    let unused = |dir: &Path| {
        let notes = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path());
        let notes = notes.filter(|path| path.is_file());
        for path in notes.chain([dir.to_owned()]) {
            let file = fs::File::open(path).unwrap();
            file.set_modified(std::time::SystemTime::UNIX_EPOCH)
                .unwrap();
        }
    };
    eval(&fx, "one");
    let [first] = &builds(&fx)[..] else { panic!() };
    // The first time it only looks.
    assert_success(&collect(""));
    eval(&fx, "two");
    unused(first);
    assert_success(&collect(""));
    // The other one still needs it.
    let left = builds(&fx);
    let [second] = &left[..] else {
        panic!("{left:?}")
    };
    assert_ne!(first, second);
    assert_eq!(shared(&fx).len(), 1);
    assert!(!eval(&fx, "two").contains(BUILT));

    let rests = || {
        let dir = if crosses { "inputs/store" } else { "." };
        let entries = fs::read_dir(fx.root.join(dir)).unwrap();
        let names = entries.map(|entry| entry.unwrap().file_name());
        names
            .filter(|name| name.to_string_lossy().starts_with(".gc-removing-"))
            .count()
    };
    unused(second);
    let killed = collect("detached an input");
    assert_eq!(killed.status.code(), None, "{}", stderr(&killed));
    assert_eq!((builds(&fx).len(), shared(&fx).len(), rests()), (0, 0, 1));
    assert!(eval(&fx, "two").contains(BUILT));
    assert_success(&run(&fx, &["store", "gc"]));
    assert_eq!((builds(&fx).len(), shared(&fx).len(), rests()), (1, 1, 0));
}

/// It may use inputs that its build doesn't list in a way that this version knows.
#[test]
fn a_record_of_a_newer_version_keeps_every_input() {
    let Some(fx) = fixture(LARGE) else { return };
    fx.publish("hello", &hello_tree(), &fx.trusted);
    let collect = || {
        let mut command = fx.jdix();
        let command = crate::sharing::collecting(&mut command).args(["build", ".#hello", "-v"]);
        command.output().unwrap()
    };
    eval(&fx, "one");
    assert_success(&collect());
    let [dir] = &builds(&fx)[..] else { panic!() };
    fs::remove_file(dir.join("inputs")).unwrap();
    let records = fs::read_dir(fx.root.join("runtime")).unwrap();
    let records = records.map(|entry| entry.unwrap().path());
    let name = dir.file_name().unwrap().to_str().unwrap();
    let record = records
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .find(|path| fs::read_to_string(path).unwrap().contains(name))
        .unwrap();
    let known = fs::read(&record).unwrap();
    fs::write(&record, "{\"form\":2}").unwrap();
    let out = collect();
    assert_success(&out);
    let warned = stderr(&out);
    assert!(warned.contains(&record.display().to_string()), "{warned}");
    assert_eq!((builds(&fx).len(), shared(&fx).len()), (1, 1));
    // This version knows that nothing lists the input.
    fs::write(&record, known).unwrap();
    // Another program's directory says nothing about it.
    let name = shared(&fx)[0].file_name().unwrap().to_owned();
    let foreign = fx.root.join(format!("local/import-{}", "0".repeat(64)));
    fs::create_dir(&foreign).unwrap();
    let list = format!("/nix/store/{}\n", name.to_str().unwrap());
    fs::write(foreign.join("inputs"), list).unwrap();
    assert_success(&collect());
    assert!(foreign.exists() && dir.exists());
    assert_eq!(shared(&fx).len(), 0);
}

/// Only the root that has the inputs knows what uses them.
#[test]
fn a_link_to_another_root_is_not_followed() {
    let Some(fx) = fixture(LARGE) else { return };
    fx.publish("hello", &hello_tree(), &fx.trusted);
    eval(&fx, "one");
    let [input] = &shared(&fx)[..] else { panic!() };
    let signed = || objects(&fx.root.join("runtime/store"));
    let before = (shared(&fx), signed());
    assert!(!before.1.is_empty());
    let other = fx.base.join("other");
    let run = |args: &[&str]| {
        let mut command = fx.jdix();
        let command = crate::sharing::collecting(&mut command).env("JDIX_ROOT", &other);
        let out = command.args(args).output().unwrap();
        assert_success(&out);
        assert!(!stderr(&out).contains("warning"), "{}", stderr(&out));
    };
    let private = |name: &str| {
        let dir = other.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    };
    run(&["build", ".#hello"]);
    private("local");
    // It is damaged, but another root's to repair.
    let writable = |mode| fs::set_permissions(input, fs::Permissions::from_mode(mode)).unwrap();
    writable(0o755);
    fs::remove_file(input.join("two")).unwrap();
    writable(0o555);
    let link = other.join("inputs");
    let targets = ["inputs", "runtime/store", "nowhere"];
    for (target, name) in targets.into_iter().zip(["one", "two", "one"]) {
        let to = fx.root.join(target);
        match target {
            "inputs" => std::os::unix::fs::symlink(to, &link).unwrap(),
            _ => {
                private("inputs");
                std::os::unix::fs::symlink(to, link.join("store")).unwrap();
            }
        }
        run(&["build", ".#hello"]);
        run(&["eval", "--raw", &format!(".#{name}.name")]);
        run(&["build", ".#hello"]);
        assert_eq!((shared(&fx), signed()), before, "{target}");
        assert!(!input.join("two").exists());
        match target {
            "inputs" => fs::remove_file(&link).unwrap(),
            _ => fs::remove_dir_all(&link).unwrap(),
        }
    }
}

/// Somebody keeps `~/.local/share` on another disk. The root itself can't be a link.
#[test]
fn a_root_below_a_link_shares_and_cleans_up() {
    let Some(mut fx) = fixture(LARGE) else { return };
    fx.publish("hello", &hello_tree(), &fx.trusted);
    let real = fx.base.join("disk");
    fs::create_dir(&real).unwrap();
    fs::set_permissions(&real, fs::Permissions::from_mode(0o700)).unwrap();
    let link = fx.base.join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    fx.root = link.join("root");
    let shared = || objects(&real.join("root/inputs/store"));
    assert!(eval(&fx, "one").contains(BUILT));
    assert!(eval(&fx, "two").contains(BUILT));
    assert!(!eval(&fx, "one").contains(BUILT));
    assert_eq!(shared().len(), 1);
    for dir in builds(&fx) {
        fs::remove_file(dir.join("inputs")).unwrap();
    }
    for _ in 0..2 {
        let mut command = fx.jdix();
        let command = crate::sharing::collecting(&mut command).args(["build", ".#hello"]);
        assert_success(&command.output().unwrap());
    }
    assert_eq!(shared().len(), 0);
}

/// A package that has the input too is built as before, from its own copy.
#[test]
fn a_build_after_the_evaluation_has_the_same_input() {
    let Some(fx) = fixture(LARGE) else { return };
    let used = r#"      used = make "used-${import (make "read" "read x < ${big}/one; echo $x > $out")}" "read x < ${big}/two; echo $x > $out";
      one = mk"#;
    edit(&fx, "      one = mk", used);
    edit(&fx, "sh stdenv one", "sh stdenv used one");
    let out = run(&fx, &["build", ".#used"]);
    assert_success(&out);
    let result = fs::read_to_string(stdout(&out).trim()).unwrap();
    assert_eq!(result.trim(), "\"two\"");
    assert_eq!(shared(&fx).len(), 1);
}

/// Reports to a test, and trusts nobody.
struct Hook<F>(F);

impl<F: Fn(&str)> jdix_flake::Reporter for Hook<F> {
    fn progress(&self, message: &str) {
        (self.0)(message);
    }
}

struct Nothing;

impl jdix_flake::TrustPolicy for Nothing {
    fn decide(
        &self,
        _: &jdix_flake::source::Flake,
        _: &std::collections::BTreeMap<String, String>,
    ) -> jdix_flake::Result<jdix_flake::nix_config::Applied> {
        Ok(Default::default())
    }
}

/// An evaluation that restores several outputs looks at an input that they share once.
/// The next one, also of the same session, looks itself.
#[test]
fn one_evaluation_checks_a_shared_input_once() {
    let Some(fx) = fixture(LARGE) else { return };
    let read = |name: &str| {
        format!(r#"${{import (make "read-{name}" "read x < ${{big}}/{name}; echo $x > $out")}}"#)
    };
    let all = format!(
        r#"all = mk "all-{}-${{import (make "middle" "echo '\"middle\"' > $out")}}-{}" {{ }};
      fail = mk"#,
        read("one"),
        read("two")
    );
    edit(&fx, "fail = mk", &all);
    edit(&fx, "sh stdenv one two;", "sh stdenv one two all;");
    let key = base64(fx.trusted.verifying_key().as_bytes());
    let settings = jdix_flake::Settings {
        root: fx.root.clone(),
        cache_dir: fx.base.join("session-cache"),
        substituters: vec![format!("file://{}", fx.cache.display())],
        trusted_public_keys: vec![format!("{KEY_NAME}:{key}")],
        offline: false,
        connect_timeout: 5,
        system: None,
        warn_dirty: false,
        proxy: None,
        home: Some(fx.home.clone()),
        cores: None,
        access_tokens: Vec::new(),
        auto_gc: jdix_flake::store::AutoGcPolicy {
            enabled: false,
            ..Default::default()
        },
    };
    // Between the restores of `read-one` and `read-two`, `middle` is built: jdix says so.
    let copy = fx.root.join("inputs/store");
    let (armed, built) = (Rc::new(Cell::new(false)), Rc::new(Cell::new(0)));
    let changed = move || objects(&copy)[0].join("f10");
    let open = || {
        let (armed, built, changed) = (armed.clone(), built.clone(), changed.clone());
        let report = move |message: &str| {
            if message.starts_with("  /nix/store/") {
                built.set(built.get() + 1);
                if armed.take() {
                    assert!(message.contains("-middle.drv"), "{message}");
                    // The directory itself stays as it is.
                    let file = changed();
                    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
                    fs::write(&file, "changed").unwrap();
                }
            }
        };
        let (report, trust) = (Box::new(Hook(report)), Box::new(Nothing));
        let mut session = jdix_flake::Session::new(settings.clone(), report, trust).unwrap();
        session.import_from_derivation = true;
        session
    };
    let flake = jdix_flake::flakeref::parse_flake(fx.flake.to_str().unwrap(), None).unwrap();
    let evaluate = |session: &jdix_flake::Session| {
        built.set(0);
        let installable = jdix_nix_build::Installable::Package("all");
        let found = session.evaluate(&flake, installable, &session.fetches());
        let found = found.unwrap().resolved.closure.drv_path;
        assert!(found.ends_with("-all-one-middle-two.drv"), "{found}");
        (found, built.get())
    };
    let (first, count) = evaluate(&open());
    assert_eq!(count, 3);

    // Forget only `middle`.
    let [dir] = &builds(&fx)[..] else { panic!() };
    let receipts = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path());
    let middle = receipts.filter(|path| {
        path.extension().is_some_and(|kind| kind == "json")
            && fs::read_to_string(path).unwrap().contains("-middle.drv")
    });
    let [middle] = &middle.collect::<Vec<_>>()[..] else {
        panic!()
    };
    let name = middle.file_stem().unwrap().to_str().unwrap();
    let key = name.strip_prefix("receipt-").unwrap();
    let runtime = Runtime::open(&fx.root, &format!("import:{key}")).unwrap();
    assert!(runtime.remove().unwrap());
    drop(runtime);

    // The session that built it would still have it.
    let session = open();
    armed.set(true);
    assert_eq!(evaluate(&session), (first.clone(), 1));
    assert!(!armed.get());
    // So `read-two` did not look at all files again. The next evaluation does.
    assert_eq!(fs::read_to_string(changed()).unwrap(), "changed");
    assert_eq!(evaluate(&session), (first, 0));
    assert_eq!(fs::read_to_string(changed()).unwrap(), "");
}
