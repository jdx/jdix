//! The answer that `jdix trust` records, and who obeys it.
use crate::support::{Fixture, assert_success, stderr, stdout};
use jdix_trust::{Answer, Grant, TrustStore};
use std::fs;
use std::path::Path;

fn store(fx: &Fixture) -> TrustStore {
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
    assert!(text.contains("does not stop 'jdix run'"), "{text}");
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

/// The shell of an ignored project still opens when it has no hook, as
/// `--ignore` says.
#[cfg(target_os = "linux")]
#[test]
fn a_no_does_not_stop_a_shell_without_a_hook() {
    let fx = Fixture::new();
    crate::keep_dev_shell(&fx, None);
    done(&fx, &["--ignore"]);
    let out = fx.jdix().args(["dev", "--", "/usr/bin/env"]).output();
    assert_success(&out.unwrap());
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
    done(&fx, &[]);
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
    for flag in ["--ignore", "--untrust"] {
        done(&fx, &[flag]);
        for beside in [false, true] {
            if beside {
                earlier();
            }
            for args in with_hook {
                let out = run(args);
                assert_eq!(out.status.code(), Some(1), "{args:?}");
                assert_eq!(stdout(&out), "", "{args:?}");
                let err = stderr(&out);
                assert!(err.contains("not running the shellHook"), "{err}");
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
                assert!(err.contains("left out PYTHONPATH"), "{err}");
            }
        }
        let shown = done(&fx, &["--show"]);
        assert!(shown.contains("(nothing below counts)"), "{shown}");
    }
    // A yes to the project ends the no, and brings no earlier grant back.
    done(&fx, &[]);
    for args in with_hook {
        assert_eq!(run(args).status.code(), Some(1), "{args:?}");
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
