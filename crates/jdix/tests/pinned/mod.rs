//! A new build takes a finished download of the same project by its pinned
//! hash. jdix downloads it itself at first. Then the flake wants the same
//! contents from a builder that can only fail, and the server is gone.
use crate::sharing::{edit, remove, text};
use crate::support::{Fixture, Node, assert_success, stderr};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// jdix's own download, and a builder that fails.
const GOOD: &str = "download";
const BAD: &str = "exit 1";
const USE: &str = r#"read a < "$deps"; read b < "$src"; echo "$a $b" > "$out""#;

/// The package `local` uses `deps`, which the file `fetch` says how to get.
fn fixture() -> Option<Fixture> {
    let shell = crate::sandbox_shell()?;
    let fx = Fixture::new();
    let path = fx.flake.join("flake.nix");
    let packages = format!(
        r#"      sh = mk "sh-${{hello.name}}" {{ }};
      stdenv = mk "stdenv-${{hello.name}}" {{ shell = "${{sh}}/bin/sh"; }};
      deps = derivation ({{
        name = "deps-${{hello.name}}";
        inherit system;
        outputHashMode = "flat";
        outputHashAlgo = "sha256";
        outputHash = "{}";
      }} // (if builtins.readFile ./fetch == "download" then {{
        builder = "/bin/sh";
        __structuredAttrs = true;
        urls = [ "https://src.example/src" ];
      }} else {{
        inherit stdenv;
        builder = "${{sh}}/bin/sh";
        args = [ "-c" (builtins.readFile ./fetch) ];
      }}));
      local = mk "local-${{hello.name}}" {{
        inherit stdenv deps;
        src = ./secret;
        builder = "${{sh}}/bin/sh";
        args = [ "-c" (builtins.readFile ./script) ];
      }};
      fail = mk"#,
        crate::inputs::sri(b"done\n")
    );
    let flake = fs::read_to_string(&path).unwrap();
    let flake = flake.replacen("      fail = mk", &packages, 1).replacen(
        "inherit hello fail;",
        "inherit hello fail sh stdenv deps local;",
        1,
    );
    fs::write(&path, flake).unwrap();
    edit(&fx, "first");
    fs::write(fx.flake.join("fetch"), GOOD).unwrap();
    fs::write(fx.flake.join("script"), USE).unwrap();
    let bin = Node::Dir(vec![("sh", Node::File(shell, true))]);
    fx.publish("sh", &Node::Dir(vec![("bin", bin)]), &fx.trusted);
    fx.publish("stdenv", &Node::Dir(vec![]), &fx.trusted);
    Some(fx)
}

fn command(fx: &Fixture) -> Command {
    let mut command = fx.shim();
    command.args(["build", "-v", "--no-link", "--print-out-paths", ".#local"]);
    command
}

/// Without the server.
fn build(fx: &Fixture) -> Output {
    command(fx).output().unwrap()
}

/// With the server, which has the download.
fn download(fx: &Fixture) -> Output {
    serving(fx, command(fx))
}

fn serving(fx: &Fixture, mut command: Command) -> Output {
    let ca = fx.base.join("ca.pem");
    let served = BTreeMap::from([("/src", b"done\n".to_vec())]);
    let proxy = crate::inputs::serve(served, &ca);
    command.env("SSL_CERT_FILE", &ca).env("https_proxy", proxy);
    command.output().unwrap()
}

fn fetch(fx: &Fixture, script: &str) {
    fs::write(fx.flake.join("fetch"), script).unwrap();
}

fn refused(out: &Output) -> String {
    let err = stderr(out);
    assert_ne!(out.status.code(), Some(0), "{err}");
    err
}

/// Every file called `name` in the directories of local builds, or for None
/// the finished downloads.
fn files(fx: &Fixture, name: Option<&str>) -> Vec<PathBuf> {
    let list = |dir: &Path| -> Vec<PathBuf> {
        let entries = fs::read_dir(dir).into_iter().flatten();
        entries.map(|entry| entry.unwrap().path()).collect()
    };
    let works = list(&fx.root.join("local"));
    let found = works.iter().flat_map(|work| match name {
        Some(name) => vec![work.join(name)],
        None => list(&work.join("builds"))
            .iter()
            .flat_map(|build| list(build))
            .filter(|path| path.to_str().unwrap().contains("-deps-"))
            .collect(),
    });
    let found: Vec<_> = found.filter(|path| path.is_file()).collect();
    assert!(!found.is_empty());
    found
}

#[test]
fn an_edit_takes_the_finished_download() {
    let Some(fx) = fixture() else { return };
    assert_eq!(text(&download(&fx)), "done first\n");
    fetch(&fx, BAD);
    edit(&fx, "second");
    let out = build(&fx);
    assert_eq!(text(&out), "done second\n");
    assert!(stderr(&out).contains("from earlier builds"));
    assert!(!stderr(&out).contains("with network access"));
    assert!(!stderr(&out).contains("fetched by pinned hash"));
    // Offline too, where no such builder may start, and from the build before,
    // whose own copy is all that is left.
    let first = files(&fx, None).len();
    assert_eq!(first, 2);
    edit(&fx, "third");
    let out = command(&fx).arg("--offline").output().unwrap();
    assert_eq!(text(&out), "done third\n");
    // A finished build is found again as before.
    assert_eq!(text(&build(&fx)), "done third\n");
    // Another hash is another download.
    let flake = fx.flake.join("flake.nix");
    let changed = fs::read_to_string(&flake).unwrap().replace(
        &crate::inputs::sri(b"done\n"),
        &crate::inputs::sri(b"other\n"),
    );
    fs::write(&flake, changed).unwrap();
    refused(&build(&fx));
}

/// One line on stderr that says so, unless `--quiet`.
#[test]
fn reuse_is_announced() {
    let Some(fx) = fixture() else { return };
    assert_eq!(text(&download(&fx)), "done first\n");
    fetch(&fx, BAD);
    let build = |script: &str, args: &[&str]| {
        edit(&fx, script);
        let mut command = fx.shim();
        command.args(["build", "--no-link"]).args(args);
        let out = command.output().unwrap();
        assert_success(&out);
        out
    };
    let lines = |out: &Output| -> Vec<String> {
        let err = stderr(out);
        let lines = err.lines().filter(|line| line.contains("reusing"));
        lines.map(str::to_owned).collect()
    };
    // The second package takes the same download, which is said once.
    let out = build("second", &["--json", ".#local", ".#deps"]);
    let said = lines(&out);
    assert_eq!(said.len(), 1, "{said:?}");
    let start = "reusing the finished download deps-";
    assert!(said[0].starts_with(start), "{said:?}");
    assert!(said[0].ends_with("update the hash in the flake"));
    serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap();
    assert!(lines(&build("third", &["--quiet", ".#local"])).is_empty());
}

/// A build that was stopped can leave half a download, which is not damage.
#[test]
fn an_unfinished_build_is_no_reason_to_warn() {
    let Some(fx) = fixture() else { return };
    fs::write(fx.flake.join("script"), "exit 1").unwrap();
    refused(&download(&fx));
    let path = files(&fx, None).remove(0);
    remove(&path);
    fs::write(&path, "do").unwrap();
    fs::write(fx.flake.join("script"), USE).unwrap();
    let mut command = fx.shim();
    command.args(["build", "--no-link", "--offline", ".#local"]);
    let err = refused(&command.output().unwrap());
    assert!(!err.contains("incomplete or damaged"), "{err}");
    let out = download(&fx);
    assert_eq!(text(&out), "done first\n");
    assert!(stderr(&out).contains("incomplete or damaged"));
}

/// The same for the inputs of a development shell, which has no receipt.
#[test]
fn a_shell_says_that_it_finished() {
    let Some(fx) = fixture() else { return };
    let shell = |fx: &Fixture| {
        let mut command = fx.shim();
        command.args(["develop", ".#local", "-c", "true"]);
        command
    };
    // The fixture's shell is no Bash, so what comes after the inputs fails.
    refused(&serving(&fx, shell(&fx)));
    let path = files(&fx, None).remove(0);
    remove(&path);
    fs::write(&path, "evil\n").unwrap();
    for finished in [true, false] {
        let name = if finished { "finished" } else { "project" };
        edit(&fx, name);
        if !finished {
            fs::remove_file(files(&fx, Some("finished")).remove(0)).unwrap();
        }
        let err = refused(&shell(&fx).arg("--offline").output().unwrap());
        let warned = err.contains("it is incomplete or damaged");
        assert_eq!(warned, finished, "{err}");
    }
}

#[test]
fn a_download_outlives_a_failed_build() {
    let Some(fx) = fixture() else { return };
    fs::write(fx.flake.join("script"), "exit 1").unwrap();
    refused(&download(&fx));
    fs::write(fx.flake.join("script"), USE).unwrap();
    fetch(&fx, BAD);
    assert_eq!(text(&build(&fx)), "done first\n");
}

#[test]
fn another_project_does_not_get_it() {
    let Some(fx) = fixture() else { return };
    assert_eq!(text(&download(&fx)), "done first\n");
    fetch(&fx, BAD);
    edit(&fx, "second");
    let other = fx.base.join("other");
    fs::create_dir(&other).unwrap();
    for entry in fs::read_dir(&fx.flake).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            fs::copy(&path, other.join(path.file_name().unwrap())).unwrap();
        }
    }
    let out = command(&fx).current_dir(&other).output().unwrap();
    let err = refused(&out);
    assert!(!err.contains("from earlier builds"), "{err}");
    // The first project still does, by any way to its directory.
    let link = fx.base.join("link");
    symlink(&fx.flake, &link).unwrap();
    let out = command(&fx).current_dir(&link).output().unwrap();
    assert_eq!(text(&out), "done second\n");
}

#[test]
fn an_unclear_record_means_no_reuse() {
    let Some(fx) = fixture() else { return };
    assert_eq!(text(&download(&fx)), "done first\n");
    let record = files(&fx, Some("project")).remove(0);
    let id = fs::read_to_string(&record).unwrap();
    assert!(id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit()));
    fetch(&fx, BAD);
    let bad = [
        String::new(),
        id[1..].to_owned(),
        format!("{id}\n"),
        id.to_uppercase(),
        "0".repeat(64),
    ];
    for (round, bad) in bad.iter().enumerate() {
        fs::write(&record, bad).unwrap();
        edit(&fx, &format!("round {round}"));
        refused(&build(&fx));
    }
    // As in every build of jdix 1.5 and earlier.
    fs::remove_file(&record).unwrap();
    edit(&fx, "none");
    refused(&build(&fx));
    let elsewhere = fx.base.join("elsewhere");
    fs::write(&elsewhere, &id).unwrap();
    symlink(&elsewhere, &record).unwrap();
    edit(&fx, "link");
    refused(&build(&fx));
    fs::remove_file(&record).unwrap();
    fs::write(&record, &id).unwrap();
    edit(&fx, "good");
    assert_eq!(text(&build(&fx)), "done good\n");
}

#[test]
fn a_damaged_download_is_fetched_again() {
    let Some(fx) = fixture() else { return };
    assert_eq!(text(&download(&fx)), "done first\n");
    let path = files(&fx, None).remove(0);
    remove(&path);
    fs::write(&path, "evil\n").unwrap();
    edit(&fx, "second");
    let out = command(&fx).arg("--offline").output().unwrap();
    let err = refused(&out);
    assert!(err.contains("it is incomplete or damaged"), "{err}");
    let out = download(&fx);
    assert_eq!(text(&out), "done second\n");
    assert!(stderr(&out).contains("fetched by pinned hash"));
    // Of two copies, the good one counts.
    fetch(&fx, BAD);
    edit(&fx, "third");
    assert_eq!(text(&build(&fx)), "done third\n");
}

#[test]
fn a_link_in_its_place_is_not_followed() {
    let Some(fx) = fixture() else { return };
    assert_eq!(text(&download(&fx)), "done first\n");
    let path = files(&fx, None).remove(0);
    remove(&path);
    let elsewhere = fx.base.join("elsewhere");
    fs::write(&elsewhere, "done\n").unwrap();
    symlink(&elsewhere, &path).unwrap();
    fetch(&fx, BAD);
    edit(&fx, "second");
    refused(&build(&fx));
    assert_success(&fx.shim().args(["store", "gc"]).output().unwrap());
}

#[test]
fn another_name_mode_or_hash_is_another_download() {
    let Some(fx) = fixture() else { return };
    assert_eq!(text(&download(&fx)), "done first\n");
    let flake = fx.flake.join("flake.nix");
    let good = fs::read_to_string(&flake).unwrap();
    let hash = crate::inputs::sri(b"done\n");
    let changes = [
        ("deps-${hello.name}", "deps-2-${hello.name}".to_owned()),
        ("\"flat\"", "\"recursive\"".to_owned()),
        (&*hash, crate::inputs::sri(b"other\n")),
    ];
    fetch(&fx, BAD);
    for (from, to) in &changes {
        assert_eq!(good.matches(from).count(), 1, "{from}");
        fs::write(&flake, good.replace(from, to)).unwrap();
        let err = refused(&build(&fx));
        assert!(!err.contains("from earlier builds"), "{from}: {err}");
    }
    // The server still has the old contents, so a new hash asks it and fails.
    fetch(&fx, GOOD);
    let err = refused(&download(&fx));
    assert!(err.contains("fetched by pinned hash"), "{err}");
    assert!(err.contains("hash mismatch"), "{err}");
    fetch(&fx, BAD);
    fs::write(&flake, &good).unwrap();
    edit(&fx, "second");
    assert_eq!(text(&build(&fx)), "done second\n");
}

#[test]
fn a_rebuild_is_never_answered_from_an_earlier_build() {
    let Some(fx) = fixture() else { return };
    assert_eq!(text(&download(&fx)), "done first\n");
    edit(&fx, "second");
    for flag in ["--rebuild", "--check"] {
        let err = refused(&command(&fx).arg(flag).output().unwrap());
        assert!(err.contains("cannot compare a fresh build"), "{err}");
        assert!(!err.contains("from earlier builds"), "{err}");
    }
}

#[test]
fn a_build_does_not_need_the_one_it_took_from() {
    let Some(fx) = fixture() else { return };
    assert_eq!(text(&download(&fx)), "done first\n");
    let first = files(&fx, Some("project")).remove(0);
    fetch(&fx, BAD);
    edit(&fx, "second");
    assert_eq!(text(&build(&fx)), "done second\n");
    remove(first.parent().unwrap());
    assert_success(&fx.shim().args(["store", "gc"]).output().unwrap());
    let out = command(&fx).arg("--offline").output().unwrap();
    assert_eq!(text(&out), "done second\n");
    edit(&fx, "third");
    assert_eq!(text(&build(&fx)), "done third\n");
}

/// The fixture's shell is no Bash, so what comes after its inputs fails.
fn shell(fx: &Fixture, options: &[&str]) -> Command {
    let mut command = fx.shim();
    command.args(options);
    command.args(["develop", ".#local", "-c", "true"]);
    command
}

/// Set up the only shell again without the network.
fn again(fx: &Fixture) -> String {
    refused(&shell(fx, &["--offline"]).output().unwrap())
}

#[test]
fn a_shell_that_is_set_up_again_keeps_its_download() {
    for collect in [false, true] {
        let Some(fx) = fixture() else { return };
        refused(&serving(&fx, shell(&fx, &[])));
        for text in ["first", "first", "second", "second", "first"] {
            edit(&fx, text);
            let err = again(&fx);
            assert!(!err.contains("cannot download"), "{collect} {text}: {err}");
            // What it was taken from is no longer needed.
            let work = files(&fx, Some("finished")).remove(0);
            assert!(!work.with_file_name("earlier").exists());
            if collect {
                assert_success(&fx.shim().args(["store", "gc"]).output().unwrap());
                assert_eq!(files(&fx, None).len(), 1);
            }
        }
    }
}

#[test]
fn two_setups_of_a_shell_both_get_the_download() {
    let Some(fx) = fixture() else { return };
    refused(&serving(&fx, shell(&fx, &[])));
    std::thread::scope(|scope| {
        let setups = [(); 3].map(|()| scope.spawn(|| again(&fx)));
        for setup in setups {
            let err = setup.join().unwrap();
            assert!(!err.contains("cannot download"), "{err}");
        }
    });
}

/// Each step of a setup can be the last one, and a collection can come next.
#[test]
fn a_stopped_setup_keeps_the_download() {
    type Stop = fn(&Path);
    let stops: [(&str, Stop); 5] = [
        ("moved the builds", |work| {
            fs::rename(work.join("builds"), work.join("earlier")).unwrap();
        }),
        ("moved the sign", |work| {
            fs::rename(work.join("builds"), work.join("earlier")).unwrap();
            fs::rename(work.join("finished"), work.join("earlier/finished")).unwrap();
        }),
        ("removed the store", |work| {
            fs::rename(work.join("builds"), work.join("earlier")).unwrap();
            fs::rename(work.join("finished"), work.join("earlier/finished")).unwrap();
            remove(&work.join("store"));
        }),
        ("started to build", |work| {
            fs::rename(work.join("builds"), work.join("earlier")).unwrap();
            fs::rename(work.join("finished"), work.join("earlier/finished")).unwrap();
            fs::create_dir_all(work.join("builds/half")).unwrap();
        }),
        ("finished", |work| {
            fs::create_dir_all(work.join("earlier/half")).unwrap();
        }),
    ];
    for (step, stop) in stops {
        for collect in [false, true] {
            let Some(fx) = fixture() else { return };
            refused(&serving(&fx, shell(&fx, &[])));
            stop(files(&fx, Some("finished"))[0].parent().unwrap());
            if collect {
                assert_success(&fx.shim().args(["store", "gc"]).output().unwrap());
            }
            // Also for the next change of the project, which has another directory.
            if step.starts_with("moved") {
                edit(&fx, "second");
            }
            for _ in 0..2 {
                let err = again(&fx);
                assert!(!err.contains("cannot download"), "{step} {collect}: {err}");
            }
        }
    }
}

/// Nobody waits with the next try until one has built everything.
#[test]
fn each_failed_setup_adds_its_downloads() {
    let Some(fx) = fixture() else { return };
    let flake = fx.flake.join("flake.nix");
    let text = fs::read_to_string(&flake).unwrap();
    let from = "inherit stdenv deps;\n        src";
    let fail = r#"inherit stdenv deps;
        fail = mk "fail" { inherit stdenv deps; builder = "${sh}/bin/sh"; args = [ "-c" "exit 1" ]; };
        src"#;
    assert_eq!(text.matches(from).count(), 1);
    fs::write(&flake, text.replace(from, fail)).unwrap();
    // The first one stops before it downloads anything.
    assert!(again(&fx).contains("cannot download"));
    let failed = |command: &mut Command| {
        let err = refused(&command.output().unwrap());
        assert!(!err.contains("cannot download"), "{err}");
    };
    refused(&serving(&fx, shell(&fx, &[])));
    for _ in 0..4 {
        failed(&mut shell(&fx, &["--offline"]));
    }
    let work = files(&fx, None)[0].ancestors().nth(3).unwrap().to_owned();
    let kept = || fs::read_dir(work.join("earlier")).unwrap().count();
    assert_eq!(kept(), 2);
    // The last one can be half there, and the first one, too.
    for half in [work.join("builds"), work.join("earlier")] {
        let build = fs::read_dir(&half).unwrap().map(|build| build.unwrap());
        let mut builds: Vec<_> = build.map(|build| build.path()).collect();
        builds.sort();
        let is_download = |path: &PathBuf| path.to_str().unwrap().contains("-deps-");
        let outputs = |build: &PathBuf| {
            let outputs = fs::read_dir(build).unwrap();
            outputs.map(|path| path.unwrap().path()).find(is_download)
        };
        let path = builds.iter().find_map(outputs).unwrap();
        remove(&path);
        fs::write(&path, "do").unwrap();
        failed(&mut shell(&fx, &["--offline"]));
    }
    fs::write(&flake, &text).unwrap();
    failed(&mut shell(&fx, &["--offline"]));
}

#[test]
fn a_shell_does_not_take_its_own_damaged_download() {
    let Some(fx) = fixture() else { return };
    refused(&serving(&fx, shell(&fx, &[])));
    let path = files(&fx, None).remove(0);
    remove(&path);
    fs::write(&path, "evil\n").unwrap();
    for _ in 0..2 {
        let err = again(&fx);
        assert!(err.contains("it is incomplete or damaged"), "{err}");
        assert!(err.contains("cannot download"), "{err}");
    }
    refused(&serving(&fx, shell(&fx, &[])));
    assert!(!again(&fx).contains("cannot download"));
    // Without its builds, it starts anew.
    remove(files(&fx, None)[0].ancestors().nth(2).unwrap());
    assert!(again(&fx).contains("cannot download"));
    refused(&serving(&fx, shell(&fx, &[])));
    assert_eq!(fs::read(&files(&fx, None)[0]).unwrap(), b"done\n");
}

#[test]
fn a_directory_that_cannot_be_read_does_not_stop_a_shell() {
    use std::os::unix::fs::PermissionsExt;
    let Some(fx) = fixture() else { return };
    refused(&serving(&fx, shell(&fx, &[])));
    let path = files(&fx, None).remove(0);
    let closed = fs::Permissions::from_mode(0o000);
    fs::set_permissions(path.parent().unwrap(), closed).unwrap();
    let err = refused(&serving(&fx, shell(&fx, &[])));
    assert!(!err.contains("ermission denied"), "{err}");
    assert_eq!(fs::read(&files(&fx, None)[0]).unwrap(), b"done\n");
    assert!(!again(&fx).contains("cannot download"));
}

/// A copy of a project has the same shell in the same directory, but is another project.
#[test]
fn a_shell_of_another_project_does_not_get_it() {
    let Some(fx) = fixture() else { return };
    refused(&serving(&fx, shell(&fx, &[])));
    let other = fx.base.join("other");
    fs::create_dir(&other).unwrap();
    for entry in fs::read_dir(&fx.flake).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            fs::copy(&path, other.join(path.file_name().unwrap())).unwrap();
        }
    }
    let mut command = shell(&fx, &["--offline"]);
    let err = refused(&command.current_dir(&other).output().unwrap());
    assert!(err.contains("cannot download"), "{err}");
}

/// Build the same package again without the network. The script fails, so it needs its
/// inputs every time.
fn retry(fx: &Fixture, verb: &str) {
    let mut command = fx.shim();
    command.args(["--offline", verb, ".#local"]);
    let err = refused(&command.output().unwrap());
    assert!(!err.contains("cannot download"), "{verb}: {err}");
    // It got as far as the script.
    assert!(err.contains("builder failed"), "{verb}: {err}");
}

#[test]
fn a_failed_package_that_is_built_again_keeps_its_download() {
    for collect in [false, true] {
        let Some(fx) = fixture() else { return };
        fs::write(fx.flake.join("script"), "exit 1").unwrap();
        refused(&download(&fx));
        for verb in ["build", "run", "build", "run"] {
            if collect {
                assert_success(&fx.shim().args(["store", "gc"]).output().unwrap());
            }
            retry(&fx, verb);
        }
        // The other package has a directory of its own.
        let mut command = fx.shim();
        command.args(["--offline", "build", "--no-link", ".#deps"]);
        assert_success(&command.output().unwrap());
        retry(&fx, "build");
    }
}

#[test]
fn two_builds_of_a_package_both_get_the_download() {
    let Some(fx) = fixture() else { return };
    fs::write(fx.flake.join("script"), "exit 1").unwrap();
    refused(&download(&fx));
    std::thread::scope(|scope| {
        for verb in ["build", "run", "build"] {
            let fx = &fx;
            scope.spawn(move || retry(fx, verb));
        }
    });
}

/// It was finished, but can't be restored. A retry can stop at each step.
#[test]
fn a_package_without_a_good_receipt_keeps_its_download() {
    type Stop = fn(&Path);
    let stops: [(&str, Stop); 6] = [
        ("damaged", |work| {
            fs::write(work.join("receipt.json"), "{}").unwrap();
        }),
        ("renamed the receipt", |work| {
            fs::rename(work.join("receipt.json"), work.join("finished")).unwrap();
        }),
        ("moved the builds", |work| {
            fs::rename(work.join("receipt.json"), work.join("finished")).unwrap();
            fs::rename(work.join("builds"), work.join("earlier")).unwrap();
        }),
        ("moved the sign", |work| {
            fs::rename(work.join("builds"), work.join("earlier")).unwrap();
            fs::rename(work.join("receipt.json"), work.join("earlier/finished")).unwrap();
        }),
        ("started to build", |work| {
            fs::rename(work.join("builds"), work.join("earlier")).unwrap();
            fs::rename(work.join("receipt.json"), work.join("earlier/finished")).unwrap();
            fs::create_dir_all(work.join("builds/half")).unwrap();
        }),
        ("not recorded", |work| {
            fs::create_dir_all(work.join("earlier/half")).unwrap();
            fs::write(work.join("receipt.json"), "{}").unwrap();
        }),
    ];
    for (step, stop) in stops {
        let Some(fx) = fixture() else { return };
        assert_eq!(text(&download(&fx)), "done first\n");
        let work = files(&fx, Some("receipt.json")).remove(0);
        let work = work.parent().unwrap();
        stop(work);
        for _ in 0..2 {
            let out = command(&fx).arg("--offline").output().unwrap();
            assert_success(&out);
            assert_eq!(text(&out), "done first\n", "{step}");
            assert!(work.join("receipt.json").is_file(), "{step}");
            assert!(!work.join("earlier").exists(), "{step}");
        }
    }
}

#[test]
fn a_package_does_not_take_its_own_damaged_download() {
    let Some(fx) = fixture() else { return };
    assert_eq!(text(&download(&fx)), "done first\n");
    let path = files(&fx, None).remove(0);
    remove(&path);
    fs::write(&path, "evil\n").unwrap();
    fs::write(files(&fx, Some("receipt.json")).remove(0), "{}").unwrap();
    for _ in 0..2 {
        let err = refused(&command(&fx).arg("--offline").output().unwrap());
        assert!(err.contains("it is incomplete or damaged"), "{err}");
        assert!(err.contains("cannot download"), "{err}");
    }
    assert_eq!(text(&download(&fx)), "done first\n");
    assert_eq!(fs::read(&files(&fx, None)[0]).unwrap(), b"done\n");
}

/// A copy of a project has the same package in the same directory.
#[test]
fn a_failed_package_of_another_project_does_not_get_it() {
    let Some(fx) = fixture() else { return };
    fs::write(fx.flake.join("script"), "exit 1").unwrap();
    refused(&download(&fx));
    let other = fx.base.join("other");
    fs::create_dir(&other).unwrap();
    for entry in fs::read_dir(&fx.flake).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            fs::copy(&path, other.join(path.file_name().unwrap())).unwrap();
        }
    }
    let mut command = command(&fx);
    let out = command.arg("--offline").current_dir(&other).output();
    let err = refused(&out.unwrap());
    assert!(err.contains("cannot download"), "{err}");
}
