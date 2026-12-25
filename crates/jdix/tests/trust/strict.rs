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
    let command = err.lines().last().unwrap().trim();
    let start = format!("jdix trust --attribute {attribute} --digest ");
    let rest = command.strip_prefix(&start).expect(command);
    let (digest, path) = rest.split_once(' ').unwrap();
    assert_eq!((digest.len(), path), (64, &*fx.flake.display().to_string()));
}

/// `jdix trust` with `args` and strict trust, which records nothing by itself,
/// and then the command that it prints. Returns what that printed.
fn allow(fx: &Fixture, args: &[&str]) -> String {
    let mut jdix = fx.jdix();
    let out = jdix.arg("trust").args(args).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{args:?}: {}", stdout(&out));
    assert_eq!(stdout(&out), "");
    let err = stderr(&out);
    assert!(err.contains("nothing was recorded"), "{args:?}: {err}");
    let out = printed(&|program| fx.command(program), &err);
    assert!(out.status.success(), "{}", stderr(&out));
    stdout(&out) + &stderr(&out)
}

/// Run the command in the last line of `message` as printed.
pub fn printed(command: &dyn Fn(&str) -> std::process::Command, message: &str) -> Output {
    let printed = message.lines().last().unwrap().trim();
    assert!(printed.contains("jdix trust "), "{message}");
    let line = format!(
        "jdix() {{ '{}' \"$@\"; }}; {printed}",
        env!("CARGO_BIN_EXE_jdix")
    );
    command("sh").args(["-c", &line]).output().unwrap()
}

/// Refused with a command, which is run as printed. `recorded` is what that says
/// that it recorded.
fn printed_command_leads_back(fx: &Fixture, args: &[&str], recorded: &str) {
    let recorded = recorded.replace('#', &format!("{}#", fx.flake.display()));
    leads_back(&|program| fx.command(program), args, &recorded);
}

/// The same in the environment that `command` starts a program in.
fn leads_back(command: &dyn Fn(&str) -> std::process::Command, args: &[&str], recorded: &str) {
    let jdix = env!("CARGO_BIN_EXE_jdix");
    let out = command(jdix).args(args).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{args:?}: {}", stdout(&out));
    let err = stderr(&out);
    assert!(err.contains("strict trust is on"), "{args:?}: {err}");
    assert!(err.contains("jdix trust --attribute "), "{err}");
    let out = printed(command, &err);
    assert!(out.status.success(), "{args:?}: {err}: {}", stderr(&out));
    let said = format!("trusted exactly the current code of the {recorded}\n");
    assert_eq!(stdout(&out), said, "{args:?}: {err}");
    let out = command(jdix).args(args).output().unwrap();
    // `fail` is a program that ran, too.
    let ran = out.status.success() || stderr(&out) == "failing\n";
    assert!(ran, "{args:?}: {}", stderr(&out));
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
        crate::support::skipped("no script(1)");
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

    /// `BASH` and `SHELL` go without a warning when nothing else is left out, and
    /// stay with a yes, as all else does.
    #[test]
    fn a_shell_of_only_data_is_whole_after_a_yes() {
        let fx = Fixture::new();
        let plain = json!({
            "BASH": { "type": "var", "value": "/bin/bash" },
            "SHELL": exported("/s/bin/bash"),
            "PATH": exported("/s/bin"),
            "version": exported("1"),
        });
        crate::keep_dev_shell_of(&fx, plain.clone());
        let drv = fx.eval_raw(&format!(".#{}.drvPath", attribute()));
        crate::keep_capture_with(&fx, &drv, plain, json!({}));
        strict(&fx);
        let check = |whole: bool| {
            for args in DATA {
                let out = run(&fx, args);
                assert_success(&out);
                assert_eq!(stderr(&out), "", "{args:?}");
                let text = stdout(&out);
                assert!(text.contains("version"), "{args:?}: {text}");
                assert_eq!(text.contains("/s/bin/bash"), whole, "{args:?}: {text}");
            }
            let text = stdout(&run(&fx, DATA[2]));
            assert_eq!(text.contains("\"BASH\""), whole, "{text}");
        };
        check(false);
        allow(&fx, &[]);
        check(true);
        done(&fx, &["--ignore"]);
        check(false);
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

        let text = allow(&fx, &[]);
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
            allow(&fx, &["--attribute", &attribute()]);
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
        allow(&fx, &[]);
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
        allow(&fx, &[]);
        all_runs(&fx);
        fs::write(&script, "echo two").unwrap();
        with("shellHook = \"source ${./hook.sh}\";");
        nothing_runs(&fx);
        fs::write(&script, "echo one").unwrap();
        all_runs(&fx);
        fs::write(&flake, first.replace("number = 42", "number = 43")).unwrap();
        nothing_runs(&fx);
        allow(&fx, &[]);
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

    /// A project can use one name in several places. The printed command means
    /// the shell that was refused, and no other.
    #[test]
    fn the_printed_command_means_the_refused_shell() {
        let fx = Fixture::new();
        let system = system();
        let path = fx.flake.join("flake.nix");
        let odd = "it's $(touch ran).y";
        let text = fs::read_to_string(&path).unwrap();
        let text = text.replacen(
            "      number = 42;",
            &format!(
                r#"      devShells.${{system}} = {{
        hello = mk "one" {{ }};
        "{odd}" = mk "two" {{ }};
        packages.${{system}}.hello = mk "three" {{ }};
        devShells.${{system}}.hello = mk "four" {{ }};
      }};
      tools.shell = mk "five" {{ }};"#
            ),
            1,
        );
        fs::write(&path, text).unwrap();
        let shells = format!("devShells.{system}");
        let package = format!("packages.{system}.hello");
        let names = [
            package.clone(),
            format!("{shells}.hello"),
            format!("{shells}.\"{odd}\""),
            "tools.shell".to_owned(),
        ];
        let lures = [
            format!("{shells}.{package}"),
            format!("{shells}.{shells}.hello"),
        ];
        for name in names.iter().chain(&lures) {
            let drv = fx.eval_raw(&format!(".#{name}.drvPath"));
            crate::keep_capture(&fx, &drv, variables());
        }
        strict(&fx);
        // `.#.x` is exactly x, as Nix has it.
        let references = names.each_ref().map(|name| format!(".#.{name}"));
        let dev = |reference: &str| run(&fx, &["dev", reference, "--", "/bin/echo", "in"]);
        for (i, name) in names.iter().enumerate() {
            let args = ["dev", &references[i], "--", "/bin/echo", "in"];
            printed_command_leads_back(&fx, &args, &format!("dev shell #{name}"));
            for later in &references[i + 1..] {
                assert_eq!(dev(later).status.code(), Some(1), "{name}: {later}");
            }
        }
        for lure in &lures {
            assert_eq!(dev(&format!(".#.{lure}")).status.code(), Some(1));
        }
        assert!(!fx.flake.join("ran").exists());
    }

    /// A name in a hook grant means the shell that `jdix dev` finds with it.
    #[test]
    fn a_hook_grant_finds_what_dev_finds() {
        let fx = Fixture::new();
        let system = system();
        let path = fx.flake.join("flake.nix");
        let text = fs::read_to_string(&path).unwrap().replacen(
            "      number = 42;",
            r#"      devShells.${system}.ci = mk "ci" { };
      ci = mk "lure" { };"#,
            1,
        );
        fs::write(&path, text).unwrap();
        let full = format!("devShells.{system}.ci");
        for (name, hook) in [(&*full, "echo hook-ran"), ("ci", "echo lure")] {
            let drv = fx.eval_raw(&format!(".#.{name}.drvPath"));
            let mut variables = variables();
            variables["shellHook"] = exported(hook);
            crate::keep_capture(&fx, &drv, variables);
        }
        let pin = |name: &str, hook: &str| {
            let digest = jdix_trust::sha256_hex(hook.as_bytes());
            format!("hook:.#{name}=sha256:{digest}")
        };
        done(&fx, &["--allow", "project"]);
        let (code, text) = trust(&fx, &["--allow", &pin("ci", "echo lure")]);
        assert_eq!(code, Some(1), "{text}");
        let text = done(&fx, &["--allow", &pin("ci", "echo hook-ran")]);
        assert!(text.contains(&pin(&full, "echo hook-ran")), "{text}");
        let out = run(&fx, &["dev", ".#ci", "--", "/bin/true"]);
        assert_success(&out);
        assert_eq!(stdout(&out), "hook-ran\n");
    }

    /// Run the command that `message` ends with. It works, and after it still no
    /// code of the project runs, since no message showed any.
    fn allows_no_code(fx: &Fixture, message: &str) -> String {
        let out = printed(&|program| fx.command(program), message);
        assert!(out.status.success(), "{message}: {}", stderr(&out));
        for args in WHOLE {
            refused(fx, args, &attribute());
        }
        assert!(!stdout(&run(fx, DATA[1])).contains("PYTHONPATH"));
        stdout(&out) + &stderr(&out)
    }

    /// The commands about caches allow those, and no code.
    #[test]
    fn a_message_about_caches_allows_no_code() {
        let fx = project();
        crate::other_cache_in_jdix_toml(&fx, &fx.flake);
        for no in [None, Some("--untrust")] {
            if let Some(no) = no {
                done(&fx, &[no]);
            }
            // The build itself fails without the cache.
            let err = stderr(&run(&fx, &["--offline", "build", ".#hello"]));
            let (_, rest) = err.split_once("Allow them with:\n").unwrap();
            assert!(rest.contains("nix-config=sha256:"), "{err}");
            allows_no_code(&fx, rest.lines().next().unwrap());
            let err = stderr(&run(&fx, &["--offline", "build", ".#hello"]));
            assert!(!err.contains("ignoring the caches"), "{err}");
        }
        assert_success(&run(&fx, &["--offline", "build", ".#hello"]));
    }

    /// Caches of a project around a `path:` source are allowed there.
    #[test]
    fn a_message_about_caches_of_another_project_allows_no_code() {
        let fx = project();
        let source = fx.flake.join("N");
        crate::other_cache_in_jdix_toml(&fx, &source);
        fs::create_dir(source.join("sub")).unwrap();
        fs::write(source.join("sub/flake.nix"), "{ outputs = _: { }; }").unwrap();
        for args in [&["init", "-q"][..], &["add", "-A"]] {
            assert_success(&fx.command("git").args(args).output().unwrap());
        }
        let reference = format!("path:{}?dir=sub", source.display());
        let (code, text) = trust(&fx, &["--show", "nix-config", &reference]);
        assert_eq!(code, Some(1), "{text}");
        assert!(text.contains("belong to the project"), "{text}");
        allows_no_code(&fx, &text);
    }

    /// The commands that end a no allow no code either, and then a grant works.
    #[test]
    fn a_message_about_a_no_allows_no_code() {
        let fx = project();
        let ignoring = done(&fx, &["--ignore"]);
        let grant = || trust(&fx, &["--allow", "project"]);
        let (code, text) = grant();
        assert_eq!(code, Some(1), "{text}");
        for message in [&ignoring, &text] {
            done(&fx, &["--ignore"]);
            assert!(message.contains("without trusting any code"), "{message}");
            allows_no_code(&fx, message);
            assert_eq!(grant().0, Some(0));
        }
        let text = stderr(&{
            done(&fx, &["--ignore"]);
            run(&fx, WHOLE[0])
        });
        allows_no_code(&fx, &text);

        // One that this version doesn't understand.
        let id = jdix_trust::project_id(&fx.flake).unwrap();
        let file = store(&fx).dir().join(format!("v1/refusals/{id}.json"));
        fs::write(file, "{}").unwrap();
        let (code, text) = grant();
        assert_eq!(code, Some(1), "{text}");
        assert!(text.contains("can't undo for one grant"), "{text}");
        allows_no_code(&fx, &text);
        assert_eq!(grant().0, Some(0));

        store(&fx)
            .set_answer(&fx.flake, Answer::Trusted, "mise 2027.1.0")
            .unwrap();
        let text = done(&fx, &["--revoke", "env:PYTHONPATH"]);
        assert!(text.contains("is still trusted"), "{text}");
        allows_no_code(&fx, &text);
    }

    /// So do the ones about a repository around a source.
    #[test]
    fn a_message_about_a_repository_allows_no_code() {
        let fx = project();
        let source = fx.flake.join("N");
        fs::create_dir(&source).unwrap();
        fs::copy(fx.flake.join("flake.nix"), source.join("flake.nix")).unwrap();
        for args in [&["init", "-q"][..], &["add", "-A"]] {
            assert_success(&fx.command("git").args(args).output().unwrap());
        }
        let reference = format!("path:{}", source.display());

        let (code, text) = trust(&fx, &["--allow", "env:PYTHONPATH", &reference]);
        assert_eq!(code, Some(1), "{text}");
        assert!(text.contains("for the whole repository"), "{text}");
        allows_no_code(&fx, &text);
        let text = done(&fx, &["--revoke", "env:PYTHONPATH", &reference]);
        assert!(text.contains("still allowed for"), "{text}");
        allows_no_code(&fx, &text);
        assert!(!done(&fx, &["--show"]).contains("env:"));

        done(&fx, &["--allow", "project", &reference]);
        done(&fx, &["--untrust"]);
        let text = done(&fx, &["--allow", "project", &reference]);
        assert!(text.contains("does not count yet"), "{text}");
        allows_no_code(&fx, &text);
        let text = done(&fx, &["--allow", "project", &reference]);
        assert!(!text.contains("does not count"), "{text}");
    }

    /// Without a terminal, nobody would see what a plain `jdix trust` allows.
    #[test]
    fn without_a_terminal_a_yes_needs_the_digest() {
        let fx = project();
        for args in [&[][..], &["--attribute", &attribute()]] {
            let (code, text) = trust(&fx, args);
            assert_eq!(code, Some(1), "{text}");
            assert!(text.contains("shellHook:\necho hook-ran"), "{text}");
            assert!(text.contains("PYTHONPATH=/s/python"), "{text}");
            assert!(text.contains("nothing was recorded"), "{text}");
            nothing_runs(&fx);
        }
        assert_eq!(store(&fx).answer(&fx.flake).unwrap(), None);
        allow(&fx, &[]);
        all_runs(&fx);
        // Nothing is new.
        let text = done(&fx, &[]);
        assert!(text.contains("already trusted"), "{text}");
        // Without strict trust, nothing has changed.
        fs::remove_file(fx.config.join("jdix/config.toml")).unwrap();
        assert!(done(&fx, &[]).starts_with("trusted "));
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
        for args in ["dev -- /bin/true", "env --hook"] {
            let text = typed(&fx, "--version", &format!("; {jdix} {args}"), None).unwrap();
            assert!(text.contains("strict trust is on"), "{args}: {text}");
        }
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
        // The home directory is no project that jdix trusts by itself.
        fs::set_permissions(&flake, fs::Permissions::from_mode(0o600)).unwrap();
        let mut jdix = fx.jdix();
        let out = jdix.env("HOME", &fx.flake).args(WHOLE[0]).output();
        let err = stderr(&out.unwrap());
        assert!(err.contains("is or holds your home directory"), "{err}");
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
    allow(&fx, &["--attribute", &app, &reference]);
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
    allow(&fx, &["--attribute", &app]);
    works(&programs);
    refuse(&packages, &package);
    allow(&fx, &["--attribute", &package]);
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
    assert!(stderr(&out).contains("strict trust is on"));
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

/// Also for programs and packages, whatever else has the same name.
#[test]
fn the_printed_command_means_the_refused_program() {
    let fx = Fixture::cached();
    let system = system();
    let path = fx.flake.join("flake.nix");
    let text = fs::read_to_string(&path).unwrap();
    let text = text
        .replacen(
            "        inherit hello fail;",
            "        inherit hello fail;\n        packages.${system}.hello = fail;",
            1,
        )
        .replacen(
            "      apps.${system}.hello = {",
            r#"      tools.hello = hello;
      apps.${system}.apps.${system}.hello = {
        type = "app";
        program = "${fail}/bin/fail";
      };
      apps.${system}.hello = {"#,
            1,
        )
        // Only static names of one set can be in several places.
        .replace("apps.${system}", &format!("apps.{system}"));
    fs::write(&path, text).unwrap();
    strict(&fx);
    let app = format!("apps.{system}.hello");
    printed_command_leads_back(&fx, &["run", ".#hello"], &format!("app #{app}"));
    let package = format!("packages.{system}.hello");
    let args = ["x", ".#hello", "--", "hello"];
    printed_command_leads_back(&fx, &args, &format!("package #{package}"));
    // `--attribute tools.hello` would be a dev shell.
    let out = run(&fx, &["x", ".#tools.hello", "--", "hello"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(
        err.ends_with("Run the same command on a terminal to review it\n"),
        "{err}"
    );
}

/// When `config.toml` can't tell whether it is on, no command guesses, and what
/// runs nothing of the project works.
#[test]
#[cfg(unix)]
fn an_unreadable_setting_stops_every_program() {
    let fx = Fixture::cached();
    let config = fx.config.join("jdix/config.toml");
    fs::create_dir_all(&config).unwrap();
    let stopped = |args: &[&str]| {
        let out = run(&fx, args);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {}", stdout(&out));
        let err = stderr(&out);
        assert!(err.contains("config.toml"), "{args:?}: {err}");
        assert_eq!(stdout(&out), "", "{args:?}");
    };
    let programs: [&[&str]; 4] = [
        &["run", ".#hello"],
        &["x", ".#hello", "--", "hello"],
        &["nix", "run", ".#hello"],
        &["nix", "shell", ".#hello", "-c", "hello"],
    ];
    programs.iter().for_each(|args| stopped(args));
    fs::remove_dir(&config).unwrap();
    std::os::unix::fs::symlink(fx.base.join("gone"), &config).unwrap();
    programs.iter().for_each(|args| stopped(args));
    assert_success(&run(&fx, &["nix", "build", "--no-link", ".#hello"]));
    fs::remove_file(&config).unwrap();
    fs::write(&config, "warn-dirty = true # not strict-trust\n").unwrap();
    for args in programs {
        assert_success(&run(&fx, args));
    }
}

/// However a flake is named, and whatever else has the same name in it or in
/// another flake of the project, the printed command means what was refused.
/// One test for each thing that is refused, so that they run at the same time.
mod the_printed_command_means_the_refused_flake {
    use super::{Refused::*, every_way_to_name_a_flake};

    #[test]
    fn of_an_app() {
        every_way_to_name_a_flake(false, App);
    }

    #[test]
    fn of_a_package() {
        every_way_to_name_a_flake(false, Package);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn of_a_dev_shell() {
        every_way_to_name_a_flake(false, Shell);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn of_a_package_as_dev_shell() {
        every_way_to_name_a_flake(false, PackageShell);
    }

    #[test]
    fn of_an_app_in_git() {
        every_way_to_name_a_flake(true, App);
    }

    #[test]
    fn of_a_package_in_git() {
        every_way_to_name_a_flake(true, Package);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn of_a_dev_shell_in_git() {
        every_way_to_name_a_flake(true, Shell);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn of_a_package_as_dev_shell_in_git() {
        every_way_to_name_a_flake(true, PackageShell);
    }
}

/// The place of what is refused in `kinds` of [every_way_to_name_a_flake].
#[derive(Clone, Copy)]
enum Refused {
    App,
    Package,
    #[cfg(target_os = "linux")]
    Shell,
    #[cfg(target_os = "linux")]
    PackageShell,
}

fn every_way_to_name_a_flake(git: bool, refused: Refused) {
    let fx = Fixture::cached();
    let system = system();
    let top = fx.flake.clone();
    let text = fs::read_to_string(top.join("flake.nix")).unwrap();
    let (start, _) = text.split_once("    in {").unwrap();
    let flake = |own: &str, other: &str| {
        format!(
            r#"{start}
      app = drv: {{ type = "app"; program = "${{drv}}/bin/${{if drv == hello then "hello" else "fail"}}"; }};
    in {{
      devShells.{system} = {{
        s = mk "shell-{own}" {{ }};
        hello = mk "lure-{own}" {{ }};
        packages.{system}.hello = mk "lure-package-{own}" {{ }};
        devShells.{system}.s = mk "lure-shell-{own}" {{ }};
      }};
      packages.{system} = {{
        hello = {own};
        s = {other};
        packages.{system}.hello = {other};
      }};
      apps.{system} = {{
        hello = app {own};
        apps.{system}.hello = app {other};
      }};
    }};
}}
"#
        )
    };
    let sub = top.join("sub");
    fs::create_dir(&sub).unwrap();
    fs::write(top.join("flake.nix"), flake("fail", "hello")).unwrap();
    fs::write(sub.join("flake.nix"), flake("hello", "fail")).unwrap();
    let link = fx.base.join("link");
    std::os::unix::fs::symlink(&top, &link).unwrap();
    let worktree = fx.base.join("linked worktree");
    if git {
        for args in [
            &["init", "-q"][..],
            &["add", "-A"],
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "commit",
                "-qm",
                "c",
            ],
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "other",
                worktree.to_str().unwrap(),
            ],
        ] {
            assert_success(&fx.command("git").args(args).output().unwrap());
        }
    }
    if cfg!(target_os = "linux") {
        #[cfg(target_os = "linux")]
        for dir in [".", "./sub"] {
            for attribute in ["devShells", "packages", "apps"] {
                let names: &[&str] = match attribute {
                    "devShells" => &["s", "hello", "packages.SYS.hello", "devShells.SYS.s"],
                    "packages" => &["hello"],
                    _ => &[],
                };
                for name in names {
                    let name = name.replace("SYS", &system);
                    let drv = fx.eval_raw(&format!("{dir}#.{attribute}.{system}.{name}.drvPath"));
                    crate::keep_capture(
                        &fx,
                        &drv,
                        serde_json::json!({
                            "shellHook": { "type": "exported", "value": "echo hook" },
                        }),
                    );
                }
            }
        }
    }
    strict(&fx);

    // Each way to name a flake, with the source and the directory it means.
    let (at, in_worktree) = (top.display(), worktree.display());
    let mut forms = vec![
        (".".to_owned(), &top, ""),
        (format!("path:{at}"), &top, ""),
        (link.display().to_string(), &top, ""),
        (format!("{at}?dir=sub"), &top, "sub"),
        (format!("path:{at}?dir=sub"), &top, "sub"),
        (format!("{}?dir=sub", link.display()), &top, "sub"),
        (format!("path:{at}/sub"), &sub, ""),
    ];
    if git {
        forms.extend([
            ("./sub".to_owned(), &top, "sub"),
            (format!("{at}/sub"), &top, "sub"),
            (format!("{}/sub", link.display()), &top, "sub"),
            (format!("git+file://{at}"), &top, ""),
            (format!("git+file://{at}?dir=sub"), &top, "sub"),
            (in_worktree.to_string(), &worktree, ""),
            (format!("{in_worktree}/sub"), &worktree, "sub"),
        ]);
    } else {
        forms.extend([
            ("./sub".to_owned(), &sub, ""),
            (format!("{at}/sub"), &sub, ""),
        ]);
    }
    let package = format!("packages.{system}.hello");
    let mut kinds = vec![
        (
            "app",
            vec!["run"],
            "hello".to_owned(),
            format!("apps.{system}.hello"),
        ),
        ("package", vec!["x"], "hello".to_owned(), package.clone()),
    ];
    if cfg!(target_os = "linux") {
        kinds.push((
            "dev shell",
            vec!["dev"],
            "s".to_owned(),
            format!("devShells.{system}.s"),
        ));
        kinds.push(("dev shell", vec!["dev"], format!(".{package}"), package));
    }
    let args = |kind: &(&str, Vec<&str>, String, String), form: &str| {
        let mut args: Vec<String> = kind.1.iter().map(|&word| word.into()).collect();
        args.push(format!("{form}#{}", kind.2));
        if kind.1[0] != "run" {
            args.extend(["--", "/bin/echo", "in"].map(String::from));
        }
        args
    };
    let k = refused as usize;
    let kind = &kinds[k];
    for (i, (form, root, dir)) in forms.iter().enumerate() {
        let trust = fx.base.join(format!("trust-{i}"));
        let command = |program: &str| {
            let mut command = fx.command(program);
            command.env("JDIX_TRUST_DIR", &trust);
            command
        };
        let dir_of = |root: &std::path::Path, dir: &str| match dir {
            "" => root.to_owned(),
            dir => root.join(dir),
        };
        let recorded = format!("{} {}#{}", kind.0, dir_of(root, dir).display(), kind.3);
        let words = args(kind, form);
        let words: Vec<&str> = words.iter().map(String::as_str).collect();
        leads_back(&command, &words, &recorded);
        // One other name for everything that is something else.
        let mut seen = vec![(*root, *dir, k)];
        for (other, other_root, other_dir) in &forms {
            for (l, other_kind) in kinds.iter().enumerate() {
                if seen.contains(&(*other_root, *other_dir, l)) {
                    continue;
                }
                seen.push((*other_root, *other_dir, l));
                // The outputs and the dev shell of a package share a record.
                let out = command(env!("CARGO_BIN_EXE_jdix"))
                    .args(args(other_kind, other))
                    .output()
                    .unwrap();
                assert_eq!(out.status.code(), Some(1), "{words:?}: {other}: {l}");
                assert!(
                    stderr(&out).contains("strict trust is on"),
                    "{}",
                    stderr(&out)
                );
            }
        }
    }
}

/// The printed command records nothing for other code than the refused one.
#[test]
fn a_digest_names_the_code() {
    let fx = Fixture::cached();
    strict(&fx);
    let app = format!("apps.{}.hello", system());
    let refusal = || stderr(&run(&fx, &["run", ".#hello"]));
    let err = refusal();
    let digest = err.split("--digest ").nth(1).unwrap()[..64].to_owned();
    let flake = fx.flake.join("flake.nix");
    let text = fs::read_to_string(&flake).unwrap();
    fs::write(
        &flake,
        text.replace("${hello}/bin/hello", "${fail}/bin/fail"),
    )
    .unwrap();
    let records = |digest: &str| {
        let (code, text) = trust(&fx, &["--attribute", &app, "--digest", digest]);
        if code != Some(0) {
            assert!(text.contains("nothing was recorded"), "{text}");
        }
        code == Some(0)
    };
    assert!(!records(&digest) && !records("") && !records(&digest[..63]));
    assert!(refusal().contains("strict trust is on"));
    assert_eq!(super::store(&fx).answer(&fx.flake).unwrap(), None);
    fs::write(&flake, &text).unwrap();
    assert!(refusal().contains(&digest));
    assert!(records(&digest));
    assert_success(&run(&fx, &["run", ".#hello"]));
    let (code, text) = trust(&fx, &["--digest", &digest]);
    assert_ne!(code, Some(0));
    assert!(text.contains("--attribute"), "{text}");
}

/// A no and `--show` need no settings, and a yes does.
#[test]
fn a_no_works_with_broken_settings() {
    let fx = Fixture::new();
    done(&fx, &[]);
    fs::create_dir_all(fx.config.join("jdix")).unwrap();
    fs::write(fx.config.join("jdix/config.toml"), "[broken\n").unwrap();
    let (code, text) = trust(&fx, &["--show"]);
    assert_eq!(code, Some(0), "{text}");
    assert!(text.contains("answer: trusted"), "{text}");
    for args in [&[][..], &["--allow", "project"], &["--show", "hook"]] {
        assert_ne!(trust(&fx, args).0, Some(0), "{args:?}");
    }
    // Only the kinds that `--show` knows are none of a path.
    fs::create_dir(fx.flake.join("project")).unwrap();
    let (code, text) = trust(&fx, &["--show", "project"]);
    assert_eq!(code, Some(0), "{text}");
    assert!(text.contains("answer: trusted"), "{text}");
    let answer = || super::store(&fx).answer(&fx.flake).unwrap();
    for (flag, expected) in [
        (&["--ignore"][..], jdix_trust::Answer::Declined),
        (&["--untrust"], jdix_trust::Answer::Revoked),
    ] {
        let text = done(&fx, flag);
        assert_eq!(answer(), Some(expected));
        // Strict trust could be on, so no message may name a plain yes.
        let plain = format!("jdix trust {}", fx.flake.display());
        assert!(!text.contains(&plain), "{text}");
    }
    fs::write(fx.config.join("jdix/config.toml"), "").unwrap();
    done(&fx, &[]);
    fs::write(fx.flake.join("jdix.toml"), "[broken\n").unwrap();
    done(&fx, &["--revoke", "project"]);
    assert_eq!(answer(), Some(jdix_trust::Answer::Revoked));
}

/// A yes to an app is for its program, whichever name an app has.
#[test]
fn a_yes_to_an_app_is_for_its_program() {
    let fx = Fixture::cached();
    let system = system();
    let path = fx.flake.join("flake.nix");
    let text = fs::read_to_string(&path).unwrap().replacen(
        "      number = 42;",
        r#"      defaultApp.${system} = {
        type = "app";
        program = "${hello}/bin/hello";
      };"#,
        1,
    );
    fs::write(&path, &text).unwrap();
    strict(&fx);
    for name in [
        format!("defaultApp.{system}"),
        format!("apps.{system}.hello"),
    ] {
        fs::write(&path, &text).unwrap();
        let args = ["run", &format!(".#.{name}")];
        printed_command_leads_back(&fx, &args, &format!("app #{name}"));
        // Another program in the same output.
        fs::write(&path, text.replace("}/bin/hello", "}/bin/other")).unwrap();
        let out = run(&fx, &args);
        assert_eq!(out.status.code(), Some(1));
        let err = stderr(&out);
        assert!(err.contains("strict trust is on"), "{name}: {err}");
    }
}

/// Every place that names a `jdix trust` command, with the test that runs that
/// command as printed with strict trust. With a new one, add a test: it must not
/// allow code that the message doesn't show.
#[test]
fn every_message_with_a_trust_command_is_tested() {
    const HELPER: &str = "makes the text for the others";
    // Strict trust refuses before this one is reached.
    const OFF: &str = "not with strict trust";
    let known = [
        ("go_proxy.rs", "allow_commands", HELPER),
        (
            "go_proxy.rs",
            "command",
            "a_message_about_go_modules_allows_no_code",
        ),
        (
            "go_proxy.rs",
            "note_withheld",
            "keeps what `command` above would print",
        ),
        (
            "native.rs",
            "project_caches",
            "a_message_about_caches_allows_no_code",
        ),
        ("strict.rs", "command", "every_way_to_name_a_flake"),
        ("decide.rs", "command", OFF),
        ("decide.rs", "record_typed", OFF),
        (
            "decide.rs",
            "network_in",
            "network_builds_in_an_envrc_need_a_yes",
        ),
        ("trust.rs", "allow_command", HELPER),
        ("trust.rs", "allow_command_for", HELPER),
        ("trust.rs", "chain", HELPER),
        (
            "trust.rs",
            "check_env_project",
            "a_message_about_a_repository_allows_no_code",
        ),
        (
            "trust.rs",
            "current_caches",
            "a_message_about_caches_of_another_project_allows_no_code",
        ),
        (
            "trust.rs",
            "directory_hint",
            "without_a_terminal_a_yes_needs_the_digest",
        ),
        (
            "trust.rs",
            "end_ignore",
            "a_message_about_a_no_allows_no_code",
        ),
        (
            "trust.rs",
            "record",
            "a_message_about_go_modules_allows_no_code",
        ),
        ("trust.rs", "refused", OFF),
        (
            "trust.rs",
            "replace_record",
            "a_damaged_record_is_never_a_yes",
        ),
        (
            "trust.rs",
            "allow_flake_command",
            "a_message_about_caches_allows_no_code",
        ),
        ("trust.rs", "deprecated", OFF),
        (
            "trust.rs",
            "repository_refuses",
            "a_message_about_a_repository_allows_no_code",
        ),
        (
            "trust.rs",
            "still_allowed",
            "a_message_about_a_repository_allows_no_code",
        ),
        ("trust.rs", "trust", "a_message_about_a_no_allows_no_code"),
    ];
    let mut found = std::collections::BTreeSet::new();
    let app = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/app");
    let mut dirs = vec![app];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            let file = path.file_name().unwrap().to_str().unwrap().to_owned();
            let text = fs::read_to_string(&path).unwrap();
            let mut function = String::new();
            for line in text.lines().take_while(|line| *line != "mod tests {") {
                let line = line.trim();
                let starts = line.starts_with("fn ") || line.starts_with("pub");
                if let Some((_, rest)) = line.split_once("fn ").filter(|_| starts) {
                    let end = rest.find(['(', '<']).unwrap();
                    function = rest[..end].to_owned();
                    continue;
                }
                let names = [
                    ".trust(",
                    "chain(&[",
                    "chain(&first",
                    "chain(&commands",
                    "allow_command",
                    "jdix trust",
                ];
                if !line.starts_with("//")
                    && !line.starts_with("const VIA")
                    && names.iter().any(|name| line.contains(name))
                {
                    found.insert((file.clone(), function.clone()));
                }
            }
        }
    }
    let known: std::collections::BTreeSet<_> = known
        .iter()
        .map(|(file, function, _)| ((*file).to_owned(), (*function).to_owned()))
        .collect();
    assert_eq!(found, known);
}

/// A builder with network access starts by itself only for a trusted project.
/// A host that lacks what such a builder needs says so only after that
/// decision, and after those of --no-build and --offline. The command that a
/// refusal with strict trust names allows no code by itself.
#[test]
fn network_builds_in_an_envrc_need_a_yes() {
    let fx = Fixture::new();
    let path = fx.flake.join("flake.nix");
    let text = fs::read_to_string(&path).unwrap();
    let text = text
        .replacen(
            "      fail = mk",
            &format!(
                r#"      sh = mk "sh-${{hello.name}}" {{ }};
      stdenv = mk "stdenv-${{hello.name}}" {{ shell = "${{sh}}/bin/sh"; }};
      fetched = mk "fetched-${{hello.name}}" {{
        inherit stdenv;
        builder = "${{sh}}/bin/sh";
        outputHashMode = "flat";
        outputHashAlgo = "sha256";
        outputHash = "{}";
      }};
      fail = mk"#,
                "0".repeat(64)
            ),
            1,
        )
        .replacen("inherit hello fail;", "inherit hello sh stdenv fetched;", 1);
    fs::write(&path, text).unwrap();
    let sh = crate::support::Node::File(b"never a program".to_vec(), true);
    let sh = crate::support::Node::Dir(vec![("bin", crate::support::Node::Dir(vec![("sh", sh)]))]);
    fx.publish("sh", &sh, &fx.trusted);
    fx.publish("stdenv", &crate::support::Node::Dir(vec![]), &fx.trusted);
    let build = |in_envrc: bool, strict: bool| {
        let mut command = fx.jdix();
        if in_envrc {
            command.env("DIRENV_IN_ENVRC", "1");
        }
        if strict {
            command.env("JDIX_STRICT_TRUST", "1");
        }
        let out = command.args(["build", ".#fetched"]).output().unwrap();
        assert_eq!(out.status.code(), Some(1));
        stderr(&out)
    };
    let refusal = "not starting builders that need network access:";
    let root = fx.flake.display();
    let store = super::store(&fx);
    for answer in [
        None,
        Some(jdix_trust::Answer::Declined),
        Some(jdix_trust::Answer::Trusted),
    ] {
        if let Some(answer) = answer {
            store.set_answer(&fx.flake, answer, "test").unwrap();
        }
        let err = build(true, false);
        if err.contains("the build sandbox is unavailable") {
            crate::support::skipped("no build sandbox");
            return;
        }
        // No cache here has pasta. Another host may lack more.
        let lacks = cfg!(target_os = "linux") && !std::path::Path::new("/usr/bin/pasta").exists();
        let trusted = answer == Some(jdix_trust::Answer::Trusted);
        assert_eq!(err.contains(refusal), !trusted, "{answer:?}: {err}");
        if lacks {
            assert_eq!(err.contains("(install passt)"), trusted, "{err}");
        }
        assert_eq!(err.contains("(with network access)"), trusted, "{err}");
        if !trusted {
            assert!(err.contains(&format!("jdix trust {root}")), "{err}");
        }
        // A command that somebody asked for is no different from before.
        let err = build(false, false);
        if err.contains("the build sandbox is unavailable") {
            crate::support::skipped("no build sandbox");
            return;
        }
        assert!(err.contains("(with network access)"), "{answer:?}: {err}");
        for (flag, own) in [("--no-build", "(--no-build"), ("--offline", " offline: ")] {
            let out = fx.jdix().args(["build", flag, ".#fetched"]).output();
            let err = stderr(&out.unwrap());
            assert!(
                err.contains(own) && !err.contains("jdix needs"),
                "{flag}: {err}"
            );
        }
    }
    let err = build(true, true);
    assert!(err.contains(refusal), "{err}");
    let command = |program: &str| {
        let mut command = fx.command(program);
        command.env("JDIX_STRICT_TRUST", "1");
        command
    };
    printed(&command, &err);
    let err = build(true, true);
    assert!(err.contains(refusal), "{err}");
}
