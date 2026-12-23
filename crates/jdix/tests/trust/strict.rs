//! `strict-trust`, and projects of other accounts.
use super::{done, trust};
use crate::support::{Fixture, HELLO, assert_success, stderr, stdout, system};
use std::fs;
use std::process::Output;

fn strict(fx: &Fixture) {
    fs::create_dir_all(fx.config.join("jdix")).unwrap();
    fs::write(fx.config.join("jdix/config.toml"), "strict-trust = true\n").unwrap();
}

fn run(fx: &Fixture, args: &[&str]) -> Output {
    fx.jdix().args(args).output().unwrap()
}

/// Refused for being new, with the command that allows it.
fn refused(fx: &Fixture, args: &[&str], attribute: &str) {
    let out = run(fx, args);
    assert_eq!(out.status.code(), Some(1), "{args:?}: {}", stdout(&out));
    assert_eq!(stdout(&out), "", "{args:?}");
    let err = stderr(&out);
    assert!(err.contains("strict trust is on"), "{args:?}: {err}");
    let command = format!("jdix trust --attribute {attribute} {}", fx.flake.display());
    assert_eq!(err.lines().last().unwrap().trim(), command);
}

/// The shell command `line` on a terminal, run by `script`, which is script(1)
/// with its environment: all it prints, after typing `answer` to `question`.
/// None without a script(1) here.
#[cfg(target_os = "linux")]
pub(crate) fn on_terminal(
    mut script: std::process::Command,
    line: &str,
    question: &str,
    answer: Option<&str>,
    meanwhile: impl Fn(),
) -> Option<String> {
    use std::io::{Read, Write};
    use std::process::Stdio;
    if !std::path::Path::new("/usr/bin/script").exists() {
        eprintln!("skipped: no script(1)");
        return None;
    }
    let mut child = script
        .args(["-q", "-e", "-c", line, "/dev/null"])
        .env("TERM", "xterm")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = child.stdout.take().unwrap();
    let mut all = Vec::new();
    let mut asked = false;
    let mut part = [0; 4096];
    while let Ok(n) = output.read(&mut part)
        && n > 0
    {
        all.extend(&part[..n]);
        if !asked && String::from_utf8_lossy(&all).contains(question) {
            asked = true;
            meanwhile();
            input.write_all(answer.unwrap_or("n").as_bytes()).unwrap();
        }
    }
    child.wait().unwrap();
    let all = String::from_utf8_lossy(&all).into_owned();
    assert_eq!(asked, answer.is_some(), "{line}: {all}");
    Some(all)
}

#[cfg(target_os = "linux")]
mod shells {
    use super::super::store;
    use super::*;
    use jdix_trust::{Answer, Grant};
    use serde_json::{Value, json};
    use std::os::unix::fs::PermissionsExt;

    fn exported(value: &str) -> Value {
        json!({ "type": "exported", "value": value })
    }

    fn variables() -> Value {
        json!({
            "BASH": { "type": "var", "value": "/bin/bash" },
            "PATH": exported("/s/bin"),
            "PYTHONPATH": exported("/s/python"),
            "GOPROXY": exported("off"),
            "version": exported("1"),
            "shellHook": exported("echo hook-ran"),
        })
    }

    fn attribute() -> String {
        format!("devShells.{}.default", system())
    }

    /// A project in strict mode whose dev shell is kept.
    fn project() -> Fixture {
        let fx = Fixture::new();
        crate::keep_dev_shell_of(&fx, variables());
        strict(&fx);
        fx
    }

    const WHOLE: [&[&str]; 6] = [
        &["dev", "--", "/usr/bin/env"],
        &["dev", "--no-hook", "--", "/usr/bin/env"],
        &["x", "--hook", "--", "/usr/bin/env"],
        &["env", "--hook"],
        &["nix", "develop", "-c", "/usr/bin/env"],
        &["nix", "print-dev-env"],
    ];
    const DATA: [&[&str]; 5] = [
        &["x", "--", "/usr/bin/env"],
        &["env"],
        &["env", "--json"],
        &["env", "--fish"],
        &["env", "--zsh"],
    ];

    fn nothing_runs(fx: &Fixture) {
        for args in WHOLE {
            refused(fx, args, &attribute());
        }
        for args in DATA {
            let out = run(fx, args);
            assert_success(&out);
            let (text, err) = (stdout(&out), stderr(&out));
            for name in ["PYTHONPATH", "GOPROXY", "echo captured", "\"BASH\""] {
                assert!(!text.contains(name), "{args:?}: {text}");
            }
            assert!(text.contains("version"), "{args:?}: {text}");
            assert!(
                err.contains("left out GOPROXY, PYTHONPATH, its functions"),
                "{args:?}: {err}"
            );
            assert!(err.contains("strict trust is on"), "{args:?}: {err}");
        }
    }

    fn all_runs(fx: &Fixture) {
        for args in WHOLE.into_iter().chain(DATA) {
            let out = run(fx, args);
            assert_success(&out);
            assert_eq!(stderr(&out), "", "{args:?}");
            assert!(stdout(&out).contains("PYTHONPATH"), "{args:?}");
        }
        assert!(stdout(&run(fx, DATA[2])).contains("\"BASH\""));
        for args in [WHOLE[0], WHOLE[2], WHOLE[4]] {
            assert!(stdout(&run(fx, args)).contains("hook-ran\n"), "{args:?}");
        }
        assert!(!stdout(&run(fx, WHOLE[1])).contains("hook-ran\n"));
    }

    /// Nothing that was allowed for the project as a whole, by name or in an
    /// earlier release stands for its contents.
    #[test]
    fn only_a_yes_to_the_contents_counts() {
        let fx = project();
        let store = store(&fx);
        nothing_runs(&fx);
        let hook = jdix_trust::sha256_hex(b"echo hook-ran");
        for grant in [
            Grant::Project,
            Grant::hook(".", &attribute(), &hook).unwrap(),
            Grant::env("PYTHONPATH").unwrap(),
            Grant::env("GOPROXY").unwrap(),
        ] {
            store.allow(&fx.flake, grant, "jdix trust").unwrap();
        }
        nothing_runs(&fx);
        store
            .set_answer(&fx.flake, Answer::Trusted, "mise 2027.1.0")
            .unwrap();
        nothing_runs(&fx);

        let text = done(&fx, &[]);
        assert!(text.contains("trusted exactly the current code"), "{text}");
        all_runs(&fx);
        let text = done(&fx, &["--show"]);
        assert!(
            text.contains(&format!("contents:.#{}=sha256:", attribute())),
            "{text}"
        );
        for no in ["--untrust", "--ignore"] {
            done(&fx, &[no]);
            for args in WHOLE {
                let out = run(&fx, args);
                assert_eq!(out.status.code(), Some(1), "{no} {args:?}");
                let ignored = stderr(&out).contains("is ignored");
                assert_eq!(ignored, no == "--ignore", "{}", stderr(&out));
            }
            for args in DATA {
                assert!(!stdout(&run(&fx, args)).contains("PYTHONPATH"));
            }
            // By name, as the refusal says.
            done(&fx, &["--attribute", &attribute()]);
            all_runs(&fx);
        }
        // Without the setting it is no yes to anything.
        fs::remove_file(fx.config.join("jdix/config.toml")).unwrap();
        assert_eq!(run(&fx, WHOLE[0]).status.code(), Some(1));
        assert!(!stdout(&run(&fx, DATA[1])).contains("PYTHONPATH"));
        let (code, text) = trust(&fx, &["--attribute", &attribute()]);
        assert_eq!(code, Some(1), "{text}");
        assert!(text.contains("needs strict-trust"), "{text}");
    }

    /// The hook, a variable, a function, a program or a script: each is in the
    /// derivation, by its text or by its store path.
    #[test]
    fn what_changes_asks_again_and_nothing_else_does() {
        let fx = project();
        done(&fx, &[]);
        all_runs(&fx);
        let flake = fx.flake.join("flake.nix");
        let first = fs::read_to_string(&flake).unwrap();
        let script = fx.flake.join("hook.sh");
        fs::write(&script, "echo one").unwrap();
        // Another file changes nothing that runs.
        all_runs(&fx);
        let with = |attributes: &str| {
            let shell = "mk \"shell\" { }";
            assert!(first.contains(shell));
            fs::write(
                &flake,
                first.replace(shell, &format!("mk \"shell\" {{ {attributes} }}")),
            )
            .unwrap();
            let drv = fx.eval_raw(&format!(".#{}.drvPath", attribute()));
            // The same environment, as if the change could not be seen in it.
            crate::keep_capture(&fx, &drv, variables());
        };
        for attributes in [
            "shellHook = \"echo other\";",
            "PYTHONPATH = \"/other\";",
            "setup = \"greet() { echo other; }\";",
            "tools = [ fail ];",
            "shellHook = \"source ${./hook.sh}\";",
        ] {
            with(attributes);
            for args in WHOLE {
                refused(&fx, args, &attribute());
            }
        }
        // The last one with another script.
        done(&fx, &[]);
        all_runs(&fx);
        fs::write(&script, "echo two").unwrap();
        with("shellHook = \"source ${./hook.sh}\";");
        nothing_runs(&fx);
        fs::write(&script, "echo one").unwrap();
        all_runs(&fx);
        fs::write(&flake, first.replace("number = 42", "number = 43")).unwrap();
        nothing_runs(&fx);
        done(&fx, &[]);
        all_runs(&fx);
    }

    /// Neither the environment nor the project turns it off.
    #[test]
    fn a_project_cannot_turn_it_off() {
        let fx = project();
        for value in ["0", "false", ""] {
            for args in WHOLE {
                let mut jdix = fx.jdix();
                let out = jdix.env("JDIX_STRICT_TRUST", value).args(args).output();
                assert!(stderr(&out.unwrap()).contains("strict trust is on"));
            }
        }
        let own = fx.flake.join("jdix.toml");
        for value in ["false", "true"] {
            fs::write(&own, format!("strict-trust = {value}\n")).unwrap();
            let out = run(&fx, WHOLE[0]);
            assert_eq!(out.status.code(), Some(1));
            assert!(stderr(&out).contains("strict-trust"), "{}", stderr(&out));
        }
        fs::remove_file(own).unwrap();
        // The environment alone turns it on, also for `jdix nix`.
        fs::remove_file(fx.config.join("jdix/config.toml")).unwrap();
        let shim = |value: &str| {
            let mut jdix = fx.jdix();
            jdix.env("JDIX_STRICT_TRUST", value).args(WHOLE[4]);
            jdix.output().unwrap()
        };
        assert_success(&shim("0"));
        assert!(stderr(&shim("1")).contains("strict trust is on"));
    }

    /// `jdix` with `args` on a terminal: all it prints, after typing `answer` to
    /// the question. Without a question the answer is None. `after` is shell.
    fn typed(fx: &Fixture, args: &str, after: &str, answer: Option<&str>) -> Option<String> {
        typed_while(fx, args, after, answer, || {})
    }

    /// The same, with `meanwhile` between the question and the answer.
    fn typed_while(
        fx: &Fixture,
        args: &str,
        after: &str,
        answer: Option<&str>,
        meanwhile: impl Fn(),
    ) -> Option<String> {
        let line = format!("'{}' {args} {after}", env!("CARGO_BIN_EXE_jdix"));
        let script = fx.command("script");
        on_terminal(script, &line, "Trust exactly this?", answer, meanwhile)
    }

    #[test]
    fn a_person_is_asked_and_shown_the_code() {
        let fx = project();
        // What a shell loads is no place for a question.
        for (args, after) in [("env", "| cat"), ("env --json", "| cat")] {
            let Some(text) = typed(&fx, args, after, None) else {
                return;
            };
            assert!(text.contains("left out"), "{text}");
        }
        let jdix = format!("DIRENV_IN_ENVRC=1 '{}'", env!("CARGO_BIN_EXE_jdix"));
        let text = typed(&fx, "--version", &format!("; {jdix} env"), None).unwrap();
        assert!(text.contains("left out"), "{text}");
        typed(&fx, "env", "", Some("n")).unwrap();
        let text = typed(&fx, "dev -- /bin/echo entered", "", Some("n")).unwrap();
        for shown in [
            "echo hook-ran",
            "PYTHONPATH=/s/python",
            "GOPROXY=off",
            "-shell.drv",
        ] {
            assert!(text.contains(shown), "{shown}: {text}");
        }
        assert!(!text.contains("hook-ran\r\nentered"), "{text}");
        nothing_runs(&fx);
        let text = typed(&fx, "x -- /usr/bin/env", "", Some("y")).unwrap();
        assert!(text.contains("PYTHONPATH=/s/python\r\n"), "{text}");
        all_runs(&fx);
        typed(&fx, "dev -- /bin/echo entered", "", None).unwrap();
        // Nobody is asked after `--ignore`.
        done(&fx, &["--ignore"]);
        let text = typed(&fx, "dev -- /bin/echo entered", "", None).unwrap();
        assert!(text.contains("is ignored"), "{text}");
    }

    /// A yes to a question doesn't undo a `--ignore` that came before it.
    #[test]
    fn an_answer_never_ends_an_ignore() {
        let fx = project();
        let args = "dev -- /bin/echo entered";
        let ignore = || drop(done(&fx, &["--ignore"]));
        let Some(text) = typed_while(&fx, args, "", Some("y"), ignore) else {
            return;
        };
        assert!(!text.contains("hook-ran\r\nentered"), "{text}");
        let answer = store(&fx).answer(&fx.flake).unwrap();
        assert_eq!(answer, Some(Answer::Declined));
    }

    /// Another account's files change what is said, and nothing else.
    #[test]
    fn a_project_of_others_is_named_and_works_as_before() {
        let fx = Fixture::new();
        crate::keep_dev_shell_of(&fx, variables());
        // The test can't give files away. Others may write to this one.
        let file = fx.flake.join("jdix.toml");
        fs::write(&file, "").unwrap();
        let mode = |mode| fs::set_permissions(&file, fs::Permissions::from_mode(mode)).unwrap();
        for path in [&fx.flake, &fx.flake.join("flake.nix")] {
            let private = if path.is_dir() { 0o700 } else { 0o600 };
            fs::set_permissions(path, fs::Permissions::from_mode(private)).unwrap();
        }
        let said = format!("other accounts can write to {}", file.display());
        for args in [WHOLE[0], WHOLE[1], WHOLE[3], WHOLE[4], DATA[0], DATA[1]] {
            mode(0o600);
            let own = run(&fx, args);
            mode(0o666);
            let theirs = run(&fx, args);
            assert_eq!(own.status, theirs.status, "{args:?}");
            let stable = |out: &Output| {
                let text = stdout(out);
                text.lines()
                    .filter(|line| !line.contains("nix-shell."))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            assert_eq!(stable(&own), stable(&theirs), "{args:?}");
            assert!(!stderr(&own).contains("other accounts"), "{}", stderr(&own));
            // Only where something is refused.
            let named = !stderr(&own).is_empty();
            assert_eq!(
                stderr(&theirs).contains(&said),
                named,
                "{args:?}: {}",
                stderr(&theirs)
            );
        }
        // So it is for the flake itself.
        mode(0o600);
        let flake = fx.flake.join("flake.nix");
        fs::set_permissions(&flake, fs::Permissions::from_mode(0o666)).unwrap();
        let err = stderr(&run(&fx, WHOLE[0]));
        let named = format!("other accounts can write to {}", flake.display());
        assert!(err.contains(&named), "{err}");
        // The user's own project is not named, not even in the home directory.
        fs::set_permissions(&flake, fs::Permissions::from_mode(0o600)).unwrap();
        let mut jdix = fx.jdix();
        let out = jdix.env("HOME", &fx.flake).args(WHOLE[0]).output();
        let err = stderr(&out.unwrap());
        assert!(err.contains("it is not trusted.\n"), "{err}");
        // An explicit yes counts, and then there is nothing to say.
        let hook = jdix_trust::sha256_hex(b"echo hook-ran");
        let pin = format!("hook:.#{}=sha256:{hook}", attribute());
        done(&fx, &["--allow", "project", "--allow", &pin]);
        let out = run(&fx, WHOLE[0]);
        assert_success(&out);
        assert!(stdout(&out).contains("hook-ran"));
        done(
            &fx,
            &["--allow", "env:PYTHONPATH", "--allow", "env:GOPROXY"],
        );
        for args in DATA {
            assert_eq!(stderr(&run(&fx, args)), "", "{args:?}");
        }
    }
}

/// A yes to the contents of a source in a repository doesn't beat the no of the
/// repository.
#[test]
fn a_repository_that_refuses_stops_known_contents() {
    let fx = Fixture::cached();
    let source = fx.flake.join("N");
    fs::create_dir(&source).unwrap();
    fs::copy(fx.flake.join("flake.nix"), source.join("flake.nix")).unwrap();
    assert_success(&fx.command("git").args(["init", "-q"]).output().unwrap());
    strict(&fx);
    let reference = format!("path:{}", source.display());
    let hello = format!("{reference}#hello");
    let ran = || run(&fx, &["run", &hello]);
    assert!(stderr(&ran()).contains("strict trust is on"));
    let app = format!("apps.{}.hello", system());
    done(&fx, &["--attribute", &app, &reference]);
    assert_success(&ran());
    done(&fx, &["--untrust", "."]);
    let out = ran();
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("strict trust is on"));
    done(&fx, &["--ignore", "."]);
    let out = ran();
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("is ignored"));
}

/// `run` and `x` with references run only the program or package that was
/// allowed.
#[test]
fn programs_and_packages_need_a_yes_to_their_store_paths() {
    let fx = Fixture::cached();
    let system = system();
    let app = format!("apps.{system}.hello");
    let package = format!("packages.{system}.hello");
    let programs: [&[&str]; 2] = [&["run", ".#hello"], &["nix", "run", ".#hello"]];
    let packages: [&[&str]; 2] = [
        &["x", ".#hello", "--", "hello"],
        &["nix", "shell", ".#hello", "-c", "hello"],
    ];
    for args in programs.iter().chain(&packages) {
        assert_success(&run(&fx, args));
    }
    strict(&fx);
    let refuse = |of: &[&[&str]], attribute: &str| {
        for args in of {
            refused(&fx, args, attribute);
        }
    };
    let works = |of: &[&[&str]]| {
        for args in of {
            let out = run(&fx, args);
            assert_success(&out);
            assert!(stdout(&out).starts_with(HELLO), "{}", stdout(&out));
        }
    };
    refuse(&programs, &app);
    refuse(&packages, &package);
    // The one for the whole project is none.
    let (code, text) = trust(&fx, &["--allow", "project"]);
    assert_eq!(code, Some(0), "{text}");
    refuse(&programs, &app);
    done(&fx, &["--attribute", &app]);
    works(&programs);
    refuse(&packages, &package);
    done(&fx, &["--attribute", &package]);
    works(&programs);
    works(&packages);
    // Builds and evaluation run nothing on the host.
    assert_success(&run(&fx, &["build", ".#fail"]));

    // The same names for something else.
    let flake = fx.flake.join("flake.nix");
    let text = fs::read_to_string(&flake).unwrap();
    let other = text
        .replace("${hello}/bin/hello", "${fail}/bin/fail")
        .replace("inherit hello fail;", "hello = fail; inherit fail;");
    fs::write(&flake, &other).unwrap();
    refuse(&programs, &app);
    refuse(&packages, &package);
    // Another program of the same package.
    let other = text.replace("${hello}/bin/hello", "${hello}/bin/other");
    fs::write(&flake, &other).unwrap();
    let out = run(&fx, programs[0]);
    assert_eq!(out.status.code(), Some(1));
    // A change that nothing runs.
    fs::write(
        &flake,
        text.replace("greeting = \"hi\"", "greeting = \"ho\""),
    )
    .unwrap();
    works(&programs);
    works(&packages);

    done(&fx, &["--ignore"]);
    for args in programs.iter().chain(&packages) {
        let out = run(&fx, args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert!(stderr(&out).contains("is ignored"), "{}", stderr(&out));
    }
}
