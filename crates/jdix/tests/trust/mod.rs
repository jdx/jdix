//! The answer that `jdix trust` records, and who obeys it.
mod caches;
#[cfg(target_os = "linux")]
mod decides;
pub(crate) mod strict;

use crate::support::{Fixture, assert_success, stderr, stdout};
#[cfg(target_os = "linux")]
use jdix_trust::Grant;
use jdix_trust::{Answer, TrustStore};
use std::fs;
use std::path::Path;

pub(crate) fn store(fx: &Fixture) -> TrustStore {
    TrustStore::new(fx.base.join("xdg-state/jdix/trust")).unwrap()
}

/// `jdix trust` with `args`: its exit code, and all that it printed.
fn trust(fx: &Fixture, args: &[&str]) -> (Option<i32>, String) {
    let out = fx.jdix().arg("trust").args(args).output().unwrap();
    (out.status.code(), stdout(&out) + &stderr(&out))
}

fn done(fx: &Fixture, args: &[&str]) -> String {
    let (code, text) = trust(fx, args);
    assert_eq!(code, Some(0), "{args:?}: {text}");
    text
}

#[test]
fn each_command_records_its_answer() {
    let fx = Fixture::new();
    let root = fx.flake.display().to_string();
    let store = store(&fx);
    let answer = || store.answer(&fx.flake).unwrap();
    let shown = |what: &str| {
        let text = done(&fx, &["--show"]);
        assert!(text.contains(&format!("\n  answer: {what}")), "{text}");
        assert!(text.contains(&format!("\n  store: {}\n", store.dir().display())));
        text
    };
    // To look creates nothing.
    shown("no answer");
    assert!(!store.dir().exists());

    let text = done(&fx, &[]);
    assert!(text.starts_with(&format!("trusted {root}\n")), "{text}");
    assert!(text.contains("still need a grant"), "{text}");
    assert_eq!(answer(), Some(Answer::Trusted));
    let text = shown("trusted  recorded 20");
    let version = concat!(" via jdix ", env!("CARGO_PKG_VERSION"), "\n");
    assert!(text.contains(version), "{text}");
    assert!(text.contains("still need a grant"), "{text}");
    assert!(!text.contains("unknown to jdix"), "{text}");

    done(&fx, &["--allow", "env:LD_PRELOAD"]);
    let text = done(&fx, &["--ignore"]);
    let first = format!("removed every grant for {root}\nignoring {root}: ");
    assert!(text.starts_with(&first), "{text}");
    assert_eq!(answer(), Some(Answer::Declined));
    shown("ignored");
    // It says what this doesn't stop.
    for still in ["not stop 'jdix build'", "--accept-flake-config"] {
        assert!(text.contains(still), "{text}");
    }
    let again = done(&fx, &["--ignore"]);
    assert!(again.contains("was ignored already"), "{again}");
    // An old command doesn't undo that, and records nothing.
    for args in [["--allow", "project"], ["--allow", "env:LD_PRELOAD"]] {
        let (code, text) = trust(&fx, &args);
        assert_eq!(code, Some(1), "{text}");
        assert!(
            text.trim_end().ends_with(&format!(" jdix trust {root}")),
            "{text}"
        );
        assert!(store.show(&fx.flake).unwrap().is_none());
    }

    let text = done(&fx, &["--untrust"]);
    assert!(text.contains("no longer ignored, but still not"), "{text}");
    assert_eq!(answer(), Some(Answer::Revoked));
    shown("not trusted");
    done(&fx, &["--ignore"]);
    done(&fx, &[]);
    assert_eq!(answer(), Some(Answer::Trusted));
    assert!(store.load(&fx.flake).unwrap().env_names().is_empty());

    // What the project was granted before is gone with either.
    done(&fx, &["--allow", "env:LD_PRELOAD"]);
    let text = done(&fx, &["--revoke", "project"]);
    assert!(text.ends_with("revoked 1 grant(s) matching project\n"));
    assert_eq!(answer(), Some(Answer::Revoked));
    done(&fx, &[]);
    assert!(store.load(&fx.flake).unwrap().env_names().is_empty());
}

#[test]
fn commands_of_earlier_releases_keep_their_meaning() {
    let fx = Fixture::new();
    let store = store(&fx);
    let state = || {
        let grants = store.load(&fx.flake).unwrap();
        let answer = store.answer(&fx.flake).unwrap();
        let names = grants.env_names().join(" ");
        (answer, grants.project().is_some(), names)
    };
    // No single grant is a yes to the project, in any order.
    for args in [
        &["--untrust"][..],
        &["--allow", "env:A"],
        &["--allow", "project"],
        &["--allow", "env:B"],
    ] {
        done(&fx, args);
    }
    assert_eq!(state(), (None, true, "A B".into()));
    // The end of a no is worth a line, once.
    done(&fx, &["--untrust"]);
    for ends in [true, false] {
        let text = done(
            &fx,
            &["--allow", "env:A", "--allow", "env:B", "--allow=project"],
        );
        let lines = text.matches("no longer recorded as not trusted").count();
        assert_eq!(lines, usize::from(ends), "{text}");
    }
    // Without a yes to all, `project` alone is taken back, as before.
    done(&fx, &["--revoke", "project"]);
    assert_eq!(state(), (None, false, String::new()));
    done(&fx, &["--allow", "project"]);
    assert_eq!(state(), (None, true, "A B".into()));
    done(&fx, &["--revoke", "project", "--allow", "env:C"]);
    done(&fx, &[]);
    assert_eq!(state(), (Some(Answer::Trusted), true, "A B C".into()));
    // Granting `project` again leaves the yes as it is.
    done(&fx, &["--allow", "project"]);
    assert_eq!(state().0, Some(Answer::Trusted));
}

#[test]
fn the_flags_for_an_answer_exclude_each_other() {
    let fx = Fixture::new();
    for args in [
        &["--untrust", "--ignore"][..],
        &["--untrust", "--show"],
        &["--ignore", "--show"],
        &["--ignore", "--allow", "project"],
        &["--ignore", "--revoke", "project"],
        &["--untrust", "--allow", "project"],
    ] {
        let (code, text) = trust(&fx, args);
        assert_eq!(code, Some(1), "{args:?}");
        assert!(text.contains("cannot be combined"), "{args:?}: {text}");
    }
    assert!(!store(&fx).dir().exists());
}

/// Nothing of an ignored project runs, whatever the command, and in CI neither.
/// Builds and evaluation still work.
#[test]
fn nothing_of_an_ignored_project_runs() {
    let fx = Fixture::cached();
    #[cfg(target_os = "linux")]
    crate::keep_dev_shell(&fx, None);
    done(&fx, &["--ignore"]);
    let root = fx.flake.display();
    let ignored = format!(
        "error: {root} is ignored: you chose not to trust it. To change that, run:\n         \
         jdix trust {root}\n"
    );
    let mut refused = vec![
        &["run", ".#hello"][..],
        &["x", ".#hello", "--", "hello"],
        &["nix", "run", ".#hello"],
        &["nix", "shell", ".#hello", "-c", "hello"],
    ];
    if cfg!(target_os = "linux") {
        refused.extend([
            &["dev", "--", "/usr/bin/env"][..],
            &["dev", "--no-hook", "--", "/usr/bin/env"],
            &["x", "--hook", "--", "/usr/bin/env"],
            &["env", "--hook"],
            &["nix", "develop", "-c", "/usr/bin/env"],
            &["nix", "print-dev-env"],
        ]);
    }
    for ci in ["", "true"] {
        let run = |args: &[&str]| fx.jdix().env("CI", ci).args(args).output().unwrap();
        for args in &refused {
            let out = run(args);
            assert_eq!(out.status.code(), Some(1), "{args:?}");
            assert_eq!(stdout(&out), "", "{args:?}");
            assert_eq!(stderr(&out), ignored, "{args:?}");
        }
        for args in [&["build", ".#hello"][..], &["eval", ".#number"]] {
            assert_success(&run(args));
        }
    }
    assert_eq!(
        store(&fx).answer(&fx.flake).unwrap(),
        Some(Answer::Declined)
    );
}

/// A source in an ignored repository can't be trusted or granted anything. A
/// repository that is only not trusted makes it count for nothing, and jdix
/// says so.
#[test]
fn a_repository_that_refuses_does_so_for_a_source_in_it() {
    let fx = Fixture::new();
    let store = store(&fx);
    let source = fx.flake.join("N");
    fs::create_dir(&source).unwrap();
    fs::copy(fx.flake.join("flake.nix"), source.join("flake.nix")).unwrap();
    assert_success(&fx.command("git").args(["init", "-q"]).output().unwrap());
    let reference = format!("path:{}", source.display());
    let repository = format!("jdix trust {}\n", fx.flake.display());

    done(&fx, &["--allow", "project", &reference]);
    done(&fx, &["--ignore"]);
    for args in [
        &[&*reference][..],
        &["--revoke", "project", "--allow", "project", &reference],
    ] {
        let (code, text) = trust(&fx, args);
        assert_eq!(code, Some(1), "{text}");
        assert!(text.contains(&repository), "{text}");
        assert_eq!(store.answer(&source).unwrap(), None);
        assert!(store.load(&source).unwrap().project().is_some());
    }
    done(&fx, &["--untrust"]);
    for args in [&["--allow", "project", &reference][..], &[&*reference]] {
        let text = done(&fx, args);
        assert!(text.contains("does not count yet"), "{text}");
        assert!(text.ends_with(&repository), "{text}");
    }
    let shown = done(&fx, &["--show", &reference]);
    assert!(shown.contains("so nothing here counts"), "{shown}");
    // The source's no decides, whatever became of the repository's grants.
    done(&fx, &["--ignore", &reference]);
    done(&fx, &[]);
    let id = jdix_trust::project_id(&fx.flake).unwrap();
    let file = store.dir().join(format!("v1/projects/{id}.json"));
    let grants = fs::read(&file).unwrap();
    fs::write(&file, "{").unwrap();
    let (code, text) = trust(&fx, &["--allow", "project", &reference]);
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("is ignored"), "{text}");
    // To end a no, the answer of the repository has to be known.
    done(&fx, &["--untrust", &reference]);
    for args in [
        &["--allow", "project", &reference][..],
        &["--show", &reference],
    ] {
        let (code, text) = trust(&fx, args);
        assert_eq!(code, Some(1), "{text}");
        assert!(text.contains(&id), "{text}");
    }
    fs::write(&file, grants).unwrap();
    assert!(!done(&fx, &[&reference]).contains("does not count"));
}

/// Trust can be taken back when the directory is gone, or is no directory.
#[test]
fn a_no_works_for_a_directory_that_is_gone() {
    let fx = Fixture::new();
    let store = store(&fx);
    let base = fx.flake.join("projects");
    let there = base.join("there");
    fs::create_dir_all(&there).unwrap();
    let link = fx.base.join("link");
    std::os::unix::fs::symlink(&base, &link).unwrap();
    let app = base.join("app");
    let text = |path: &Path| path.display().to_string();
    // A project around the directory, which is not the one that is meant.
    done(&fx, &[&text(&fx.flake)]);
    let names = [
        text(&app),
        text(&app) + "/",
        text(&link.join("app")),
        "path:".to_owned() + &text(&app),
        "../app".to_owned(),
    ];
    for (flag, answer) in [
        ("--untrust", Answer::Revoked),
        ("--ignore", Answer::Declined),
    ] {
        for file in [false, true] {
            for name in &names {
                store
                    .set_answer(&app, Answer::Trusted, "jdix 1.4.0")
                    .unwrap();
                if file {
                    fs::write(&app, "").unwrap();
                }
                let run = |flag: &str| {
                    let mut jdix = fx.jdix();
                    jdix.current_dir(&there).args(["trust", flag, name]);
                    let out = jdix.output().unwrap();
                    assert_success(&out);
                    stdout(&out)
                };
                assert!(run("--show").contains("answer: trusted"), "{name}");
                run(flag);
                assert_eq!(store.answer(&app).unwrap(), Some(answer), "{name}");
                if file {
                    fs::remove_file(&app).unwrap();
                }
            }
        }
    }
    let around = store.answer(&fx.flake).unwrap();
    assert_eq!(around, Some(Answer::Trusted));

    // Nothing is recorded for a name that nobody trusted, nor is a yes for a
    // directory that isn't there.
    let other = text(&base.join("other"));
    for args in [
        &["--untrust", &other][..],
        &["--ignore", &other],
        &[&*text(&app)],
    ] {
        let (code, text) = trust(&fx, args);
        assert_eq!(code, Some(1), "{args:?}");
        assert!(text.contains("No such file"), "{text}");
    }
    assert_eq!(store.answer(Path::new(&other)).unwrap(), None);
    assert_eq!(store.answer(&app).unwrap(), Some(Answer::Declined));
}

/// Every command that uses a grant finds the refusal, also beside grants that
/// an earlier release recorded after it.
#[cfg(target_os = "linux")]
#[test]
fn a_no_stops_hooks_and_variables_in_every_command() {
    use std::os::unix::fs::PermissionsExt;
    let fx = Fixture::new();
    crate::keep_dev_shell(&fx, Some("echo hook-ran"));
    let root = fx.flake.display().to_string();
    let store = store(&fx);
    let hook = Grant::hook(
        ".",
        &format!("devShells.{}.default", crate::support::system()),
        &jdix_trust::sha256_hex(b"echo hook-ran"),
    )
    .unwrap();
    let earlier = || {
        for grant in [
            Grant::Project,
            hook.clone(),
            Grant::env("PYTHONPATH").unwrap(),
        ] {
            store.allow(&fx.flake, grant, "jdix trust").unwrap();
        }
    };
    let with_hook = [
        &["dev", "--", "/usr/bin/env"][..],
        &["x", "--hook", "--", "/usr/bin/env"],
        &["env", "--hook"],
    ];
    let without = [
        &["x", "--", "/usr/bin/env"][..],
        &["env"],
        &["env", "--json"],
        &["env", "--fish"],
        &["env", "--zsh"],
    ];
    let run = |args: &[&str]| fx.jdix().args(args).output().unwrap();
    earlier();
    for args in with_hook {
        assert_success(&run(args));
    }
    for args in without {
        assert!(stdout(&run(args)).contains("PYTHONPATH"), "{args:?}");
    }
    let id = jdix_trust::project_id(&fx.flake).unwrap();
    let file = store.dir().join(format!("v1/projects/{id}.json"));
    for flag in ["--ignore", "--untrust"] {
        done(&fx, &[flag]);
        for beside in ["nothing", "damaged", "grants"] {
            match beside {
                // The no decides, so it doesn't matter that nobody can read this.
                "damaged" => fs::write(&file, "{").unwrap(),
                "grants" => {
                    fs::remove_file(&file).unwrap();
                    earlier();
                }
                _ => {}
            }
            let shown = done(&fx, &["--show"]);
            assert_eq!(shown.contains("can't be read"), beside == "damaged");
            for args in with_hook {
                let out = run(args);
                assert_eq!(out.status.code(), Some(1), "{args:?}");
                assert_eq!(stdout(&out), "", "{args:?}");
                let err = stderr(&out);
                assert_eq!(
                    err.contains("not running the shellHook"),
                    flag == "--untrust",
                    "{err}"
                );
                let ignored = format!("{root} is ignored: you chose not to trust it");
                assert_eq!(err.contains(&ignored), flag == "--ignore", "{err}");
                let last = err.lines().last().unwrap().trim();
                assert!(last.starts_with(&format!("jdix trust {root}")), "{err}");
            }
            for args in without {
                let out = run(args);
                assert_success(&out);
                assert!(!stdout(&out).contains("PYTHONPATH"), "{args:?}");
                let err = stderr(&out);
                // A shell loads `jdix env` on every `cd`.
                let silent = flag == "--ignore" && args[0] == "env";
                assert_eq!(err.is_empty(), silent, "{args:?}: {err}");
                assert!(
                    silent || err.contains("PYTHONPATH, its functions from"),
                    "{err}"
                );
            }
        }
        let shown = done(&fx, &["--show"]);
        assert!(shown.contains("(nothing below counts)"), "{shown}");
        // A no that can't be read safely is an error, not the lack of one.
        let no = store.dir().join(format!("v1/refusals/{id}.json"));
        let mode = |mode| fs::set_permissions(&no, fs::Permissions::from_mode(mode)).unwrap();
        mode(0o666);
        for args in with_hook.iter().chain(&without) {
            let out = run(args);
            assert_eq!(out.status.code(), Some(1), "{args:?}");
            assert_eq!(stdout(&out), "", "{args:?}");
        }
        mode(0o600);
    }
    // A yes to the project ends the no, and is one for everything in it.
    done(&fx, &["--untrust"]);
    fs::write(&file, "{").unwrap();
    done(&fx, &[]);
    for args in with_hook {
        assert_success(&run(args));
    }
    for args in without {
        assert!(stdout(&run(args)).contains("PYTHONPATH"), "{args:?}");
    }
}

/// The commands that change what is recorded.
#[cfg(target_os = "linux")]
const CHANGES: [&[&str]; 7] = [
    &[],
    &["--allow", "project"],
    &["--allow", "env:A"],
    &["--revoke", "project"],
    &["--revoke", "env:A"],
    &["--untrust"],
    &["--ignore"],
];

/// Run `case` for the numbers below `count`, eight at a time.
#[cfg(target_os = "linux")]
fn in_parallel(count: usize, case: impl Fn(usize) + Sync) {
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if i >= count {
                        break;
                    }
                    case(i);
                }
            });
        }
    });
}

/// Each command decides on what is there when it has the lock. While it waits,
/// another one finishes: the end is as if they had run in that order.
#[cfg(target_os = "linux")]
#[test]
fn a_command_that_waits_sees_what_another_one_did() {
    let fx = Fixture::new();
    let starts: [&[&[&str]]; 5] = [
        &[&["--revoke", "env:B"]],
        &[&["--allow", "env:A"]],
        &[&[], &["--allow", "env:A"]],
        &[&["--untrust"]],
        &[&["--ignore"]],
    ];
    let jdix = |dir: &Path, args: &[&str]| {
        let mut jdix = fx.jdix();
        jdix.env("JDIX_TRUST_DIR", dir).arg("trust").args(args);
        jdix
    };
    let run = |dir: &Path, args: &[&str]| jdix(dir, args).output().unwrap().status.code();
    let state = |dir: &Path| {
        let store = TrustStore::new(dir).unwrap();
        let grants = store.load(&fx.flake).unwrap();
        let grants: Vec<String> = grants.grants().map(ToString::to_string).collect();
        (store.answer(&fx.flake).unwrap(), grants)
    };
    let copy = |from: &Path, to: &Path| {
        for kind in ["projects", "refusals"] {
            let (from, to) = (from.join("v1").join(kind), to.join("v1").join(kind));
            if to.exists() {
                fs::remove_dir_all(&to).unwrap();
            }
            if from.exists() {
                let copied = fx.command("cp").arg("-a").args([&from, &to]).output();
                assert_success(&copied.unwrap());
            }
        }
    };
    let count = starts.len() * CHANGES.len() * CHANGES.len();
    in_parallel(count, |i| {
        let start = starts[i / CHANGES.len() / CHANGES.len()];
        let waiting = CHANGES[i / CHANGES.len() % CHANGES.len()];
        let other = CHANGES[i % CHANGES.len()];
        let what = format!("{start:?}, then {other:?} while {waiting:?} waits");
        let [raced, ordered] = ["raced", "ordered"].map(|name| {
            let dir = fx.base.join(format!("{name}-{i}"));
            // So that there is a lock to hold.
            run(&dir, &["--allow", "env:B"]);
            run(&dir, &["--revoke", "env:B"]);
            for args in start {
                assert_eq!(run(&dir, args), Some(0), "{what}");
            }
            dir
        });
        run(&ordered, other);

        let lock = fs::File::open(raced.join("v1/lock")).unwrap();
        lock.lock().unwrap();
        let mut command = jdix(&raced, waiting);
        let mut child = command
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id().to_string();
        let waits = || {
            let locks = fs::read_to_string("/proc/locks").unwrap();
            locks
                .lines()
                .any(|line| line.contains("->") && line.split_whitespace().any(|word| word == pid))
        };
        let mut early = false;
        while !early && !waits() {
            early = child.try_wait().unwrap().is_some();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        if early {
            child.wait().unwrap();
            // It failed before, without a change: an ignored project.
            assert_eq!(waiting[0], "--allow", "{what}");
            assert_eq!(state(&raced).0, Some(Answer::Declined), "{what}");
            return;
        }
        // The other one's files, under the lock as if it had it.
        copy(&ordered, &raced);
        drop(lock);
        let code = child.wait().unwrap().code();
        assert_eq!(code, run(&ordered, waiting), "{what}");
        assert_eq!(state(&raced), state(&ordered), "{what}");
    });
}

/// The same without holding anything up, with as many at once as there are.
#[cfg(target_os = "linux")]
#[test]
fn an_ignored_project_stays_so_whatever_else_runs() {
    let fx = Fixture::new();
    in_parallel(64, |i| {
        let dir = fx.base.join(format!("trust-{i}"));
        let start = |args: &[&str]| {
            let mut jdix = fx.jdix();
            jdix.env("JDIX_TRUST_DIR", &dir).arg("trust").args(args);
            jdix.stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap()
        };
        assert!(start(&[]).wait().unwrap().success());
        let running = [
            &["--revoke", "project"][..],
            &["--ignore"],
            &["--revoke", "project"],
            &["--allow", "project"],
            &["--revoke", "env:A"],
            &["--allow", "env:A"],
        ]
        .map(start);
        for mut child in running {
            child.wait().unwrap();
        }
        let store = TrustStore::new(&dir).unwrap();
        assert_eq!(store.answer(&fx.flake).unwrap(), Some(Answer::Declined));
        assert!(store.load(&fx.flake).unwrap().entries().is_empty());
    });
}

/// Without a yes or a grant there is nothing to take back, so this works also
/// where nothing can be written.
#[test]
fn untrust_works_where_nothing_can_be_recorded() {
    use std::os::unix::fs::PermissionsExt;
    let fx = Fixture::new();
    let mode = |dir: &Path, mode| {
        fs::set_permissions(dir, fs::Permissions::from_mode(mode)).unwrap();
    };
    let home = fx.base.join("read-only");
    fs::create_dir(&home).unwrap();
    let store = TrustStore::new(home.join("trust")).unwrap();
    let run = |args: &[&str]| {
        let mut jdix = fx.jdix();
        jdix.env("JDIX_TRUST_DIR", store.dir()).arg("trust");
        jdix.args(args).output().unwrap()
    };
    mode(&home, 0o500);
    if fs::create_dir(home.join("x")).is_ok() {
        crate::support::skipped("root can write everywhere");
        return;
    }
    let out = run(&["--untrust"]);
    assert_success(&out);
    let root = fx.flake.display();
    assert_eq!(stdout(&out), format!("{root} had no grants\n"));
    assert!(stderr(&out).starts_with("warning: could not record"));
    for args in [&["--ignore"][..], &[], &["--allow", "project"]] {
        assert_eq!(run(args).status.code(), Some(1), "{args:?}");
    }
    mode(&home, 0o700);
    assert!(!store.dir().exists());

    // With a yes it is an error.
    assert_success(&run(&[]));
    let projects = store.dir().join("v1/projects");
    let v1 = store.dir().join("v1");
    mode(&projects, 0o500);
    mode(&v1, 0o500);
    let out = run(&["--untrust"]);
    mode(&v1, 0o700);
    mode(&projects, 0o700);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("may still stand"), "{}", stderr(&out));
    assert_eq!(store.answer(&fx.flake).unwrap(), Some(Answer::Trusted));

    // Where a no stands already, there is no earlier yes to warn of.
    let refusals = v1.join("refusals");
    for (no, other, answer, still) in [
        ("--ignore", "--untrust", Answer::Declined, "ignored"),
        ("--untrust", "--ignore", Answer::Revoked, "not trusted"),
    ] {
        assert_success(&run(&[no]));
        for dir in [&projects, &refusals, &v1] {
            mode(dir, 0o500);
        }
        let out = run(&[other]);
        for dir in [&v1, &refusals, &projects] {
            mode(dir, 0o700);
        }
        assert_eq!(out.status.code(), Some(1));
        let err = stderr(&out);
        assert!(!err.contains("may still stand"), "{err}");
        assert!(
            err.contains(&format!("now says that it is {still}")),
            "{err}"
        );
        assert_eq!(store.answer(&fx.flake).unwrap(), Some(answer));
    }
}

/// Commands that run at the same time leave one of their answers, whole.
#[test]
fn answers_at_the_same_time_leave_one_of_them() {
    let fx = Fixture::new();
    let store = store(&fx);
    for _ in 0..6 {
        let children: Vec<_> = [
            &[][..],
            &["--untrust"],
            &["--allow", "env:A"],
            &["--allow", "project"],
            &["--revoke", "project"],
        ]
        .into_iter()
        .map(|args| {
            let mut jdix = fx.jdix();
            let jdix = jdix.arg("trust").args(args);
            jdix.stdout(std::process::Stdio::null()).spawn().unwrap()
        })
        .collect();
        for mut child in children {
            // Any of them can find the answer of another one in its way.
            child.wait().unwrap();
        }
        store.answer(&fx.flake).unwrap();
        done(&fx, &["--ignore"]);
        done(&fx, &["--untrust"]);
        assert_eq!(store.answer(&fx.flake).unwrap(), Some(Answer::Revoked));
    }
}
