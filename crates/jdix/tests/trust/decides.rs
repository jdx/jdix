//! Who may run the code of a project: every command, place and answer.
use super::strict::on_terminal;
use super::{done, store};
use crate::support::{Fixture, HELLO, assert_success, stderr, stdout, system};
use jdix_trust::{Answer, Grant};
use std::fs;
use std::os::unix::fs::PermissionsExt;

const HOOK: &str = "echo hook-ran";
const QUESTION: &str = "and run its code?";
/// A code-bearing variable of the shell.
const CODE: &str = "/s/python";

fn project() -> Fixture {
    let fx = Fixture::cached();
    crate::keep_dev_shell(&fx, Some(HOOK));
    fx
}

/// [project] with a Bash of its own, which leaves a file when it starts.
fn project_with_bash() -> Fixture {
    let fx = Fixture::cached();
    let bash = fx.base.join("project-bash");
    let ran = fx.base.join("bash-ran");
    let script = format!("#!/bin/sh\n: > '{}'\nexec bash \"$@\"\n", ran.display());
    fs::write(&bash, script).unwrap();
    mode(&bash, 0o755);
    let mut variables = crate::dev_shell_variables(Some(HOOK));
    variables["BASH"] = serde_json::json!({ "type": "var", "value": bash });
    crate::keep_dev_shell_of(&fx, variables);
    fx
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    /// Runs the hook.
    Host,
    /// `dev --no-hook`.
    NoHook,
    /// `x -- cmd`, and `env`.
    Command,
    Env,
    Run,
    Build,
    Shim,
    ShimRun,
}
use Kind::*;

const COMMANDS: [(Kind, &str); 15] = [
    (Host, "dev -- /usr/bin/env"),
    (Host, "x --hook -- /usr/bin/env"),
    (Host, "env --hook"),
    (NoHook, "dev --no-hook -- /usr/bin/env"),
    (Command, "x -- /usr/bin/env"),
    (Env, "env"),
    (Env, "env --json"),
    (Env, "env --zsh"),
    (Env, "env --fish"),
    (Run, "run .#hello"),
    (Run, "x .#hello -- hello"),
    (Build, "build .#hello"),
    (Shim, "nix develop -c /usr/bin/env"),
    (Shim, "nix print-dev-env"),
    (ShimRun, "nix run .#hello"),
];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Place {
    /// In a shell with job control, on a terminal.
    Typed,
    /// The same terminal, but a script or `make` started it.
    Script,
    /// Typed where a project has turned off a sign of an agent.
    Hidden,
    /// stdout is a file.
    Terminal,
    Piped,
    Ci,
    /// CI with a terminal, as on Buildkite.
    CiTerminal,
    Agent,
    PromptsOff,
    /// In an `.envrc`, with terminals.
    Direnv,
}
use Place::*;

impl Place {
    /// Where somebody can answer, but nothing is trusted unasked.
    fn asks(self) -> bool {
        matches!(self, Script | Hidden | Terminal)
    }
}

const PLACES: [Place; 10] = [
    Typed, Script, Hidden, Terminal, Piped, Ci, CiTerminal, Agent, PromptsOff, Direnv,
];

struct Out {
    code: String,
    /// Everything on a terminal, else stdout.
    text: String,
    /// The same, else stderr.
    err: String,
}

/// Shell code that starts jdix as a shell with job control does for a typed command: it
/// leads a process group of its own, which has the terminal. Arguments can follow.
#[cfg(target_os = "linux")]
fn typed_jdix() -> String {
    format!("set -m; '{}'", env!("CARGO_BIN_EXE_jdix"))
}

/// Shells make that group in the parent and in the child, whichever comes first. If both
/// do it at the same time, macOS can refuse with EPERM, "child setpgid (P to P): Operation
/// not permitted". Then jdix is in no group of its own, and rightly doesn't ask. So only
/// the child does it here.
#[cfg(target_os = "macos")]
fn typed_jdix() -> String {
    const START: &str = r#"
        $SIG{TTOU} = "IGNORE";
        my $pid = fork // die "fork: $!";
        if (!$pid) {
            setpgid(0, 0) or die "setpgid: $!";
            tcsetpgrp(0, $$) or die "tcsetpgrp: $!";
            $SIG{TTOU} = "DEFAULT";
            exec @ARGV or die "exec: $!";
        }
        waitpid($pid, 0) == $pid or die "waitpid: $!";
        my $status = $?;
        tcsetpgrp(0, getpgrp) or die "tcsetpgrp: $!";
        exit($status & 127 ? 128 + ($status & 127) : $status >> 8);
    "#;
    let jdix = env!("CARGO_BIN_EXE_jdix");
    format!("/usr/bin/perl -MPOSIX -e '{START}' '{jdix}'")
}

/// Run `args` in `place`, and answer a question with `answer`. None without a
/// terminal here.
fn run_in(fx: &Fixture, place: Place, args: &str, answer: Option<&str>) -> Option<Out> {
    let jdix = env!("CARGO_BIN_EXE_jdix");
    let set = |command: &mut std::process::Command| {
        match place {
            Ci | CiTerminal => command.env("CI", "true"),
            Agent => command.env("CLAUDECODE", "1"),
            Hidden => command.env("CLAUDECODE", ""),
            PromptsOff => command.env("MISE_PROMPT", "0"),
            Direnv => command.env("DIRENV_IN_ENVRC", "1"),
            _ => command,
        };
    };
    if matches!(place, Piped | Ci) {
        let mut command = fx.jdix();
        set(&mut command);
        let out = command.args(args.split(' ')).output().unwrap();
        return Some(Out {
            code: out.status.code().unwrap().to_string(),
            text: stdout(&out),
            err: stderr(&out),
        });
    }
    let mut script = fx.command("script");
    set(&mut script);
    let file = fx.base.join("stdout");
    let to = match place {
        Terminal => format!(" > '{}'", file.display()),
        _ => String::new(),
    };
    let start = match place {
        Script => format!("'{jdix}'"),
        _ => typed_jdix(),
    };
    let line = format!("{start} {args}{to}; echo code=$?");
    let all = on_terminal(script, &line, QUESTION, answer, || {})?.replace('\r', "");
    let (err, code) = all.rsplit_once("code=").unwrap();
    let text = match place {
        Terminal => fs::read_to_string(&file).unwrap(),
        _ => err.to_owned(),
    };
    Some(Out {
        code: code.trim().to_owned(),
        text,
        err: err.to_owned(),
    })
}

/// What came of it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Did {
    /// With the hook, if the command has one, and every variable.
    Whole,
    /// Without the variables that carry code.
    Data,
    Refused,
}

/// What it says.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Says {
    Nothing,
    Trusted,
    Ci,
    /// How to trust it, for the hook or for variables.
    How,
    Ignored,
    /// That the record can't be understood, and which file it is.
    Damaged,
}

/// The table: what happens, and whether it asks and records.
fn expected(answer: Option<Answer>, place: Place, kind: Kind) -> (Did, Says, bool, bool) {
    let plain = |did, says| (did, says, false, false);
    let ci = matches!(place, Ci | CiTerminal);
    match (answer, kind) {
        (Some(Answer::Declined), Build) => plain(Did::Whole, Says::Nothing),
        // Silent where a shell loads it.
        (Some(Answer::Declined), Env) if matches!(place, Terminal | Piped | Ci | Direnv) => {
            plain(Did::Data, Says::Nothing)
        }
        (Some(Answer::Declined), Env | Command) => plain(Did::Data, Says::Ignored),
        (Some(Answer::Declined), _) => plain(Did::Refused, Says::Ignored),
        (Some(Answer::Trusted), _) => plain(Did::Whole, Says::Nothing),
        // A shell without its hook, and the Nix-compatible commands.
        (_, NoHook | Shim | ShimRun) => plain(Did::Whole, Says::Nothing),
        (_, Run | Build) if place != Typed => plain(Did::Whole, Says::Nothing),
        _ if ci => plain(Did::Whole, Says::Ci),
        _ if place == Typed => (Did::Whole, Says::Trusted, false, true),
        (_, Host) => (Did::Refused, Says::How, place.asks(), false),
        _ => plain(Did::Data, Says::How),
    }
}

/// Whether the output defines the functions of the shell and names its Bash. Only
/// a yes gets them into the shell that reads it.
fn expected_functions(did: Did, args: &str) -> bool {
    did == Did::Whole
        && matches!(
            args,
            "env" | "env --json" | "nix print-dev-env" | "env --hook"
        )
}

/// The same for a record that may have been an ignore: nothing trusts the project
/// unasked, and nobody is asked.
fn expected_damaged(kind: Kind) -> (Did, Says, bool, bool) {
    let (did, says) = match kind {
        Host => (Did::Refused, Says::Damaged),
        Command | Env => (Did::Data, Says::Damaged),
        NoHook | Run | Shim | ShimRun => (Did::Whole, Says::Damaged),
        Build => (Did::Whole, Says::Nothing),
    };
    (did, says, false, false)
}

#[test]
fn every_command_in_every_place_with_every_answer() {
    let answers = [
        None,
        Some(Answer::Revoked),
        Some(Answer::Declined),
        Some(Answer::Trusted),
        // Of a record that is damaged then.
        Some(Answer::Declined),
        Some(Answer::Trusted),
    ];
    super::in_parallel(answers.len(), |i| {
        let answer = answers[i];
        let fx = project_with_bash();
        let marker = fx.base.join("bash-ran");
        let store = store(&fx);
        let root = fx.flake.display();
        let damaged = i >= 4;
        // A project's record that can't be read at all.
        let unreadable = i == 5;
        let (file, why) = match unreadable {
            true => {
                let file = store.project_file(&fx.flake).unwrap();
                let why = format!("invalid trust file {}", file.display());
                (file, why)
            }
            false => {
                let file = refusal_file(&store, &fx.flake);
                let why = format!("the trust record {} can't be understood", file.display());
                (file, why)
            }
        };
        for place in PLACES {
            for (kind, args) in COMMANDS {
                let _ = fs::remove_dir_all(store.dir());
                if let Some(answer) = answer {
                    store.set_answer(&fx.flake, answer, "test").unwrap();
                }
                if damaged {
                    fs::write(&file, "{").unwrap();
                }
                let _ = fs::remove_file(&marker);
                let case = format!("{answer:?} {damaged} {place:?} jdix {args}");
                let (did, says, asks, records) = match damaged {
                    true if unreadable && matches!(kind, Command | Env) => {
                        (Did::Refused, Says::Damaged, false, false)
                    }
                    // Where it would trust the project.
                    true if unreadable && kind == Build && place == Typed => {
                        (Did::Whole, Says::Damaged, false, false)
                    }
                    true => expected_damaged(kind),
                    false => expected(answer, place, kind),
                };
                let Some(out) = run_in(&fx, place, args, asks.then_some("n")) else {
                    return;
                };
                let (text, err) = (&out.text, &out.err);
                let refused = did == Did::Refused;
                assert_eq!(out.code, if refused { "1" } else { "0" }, "{case}: {err}");
                let whole = did == Did::Whole;
                match kind {
                    Run | ShimRun => assert_eq!(text.contains(HELLO), whole, "{case}: {text}"),
                    Build => {}
                    _ => assert_eq!(text.contains(CODE), whole, "{case}: {text}"),
                }
                let functions = expected_functions(did, args);
                for part in ["echo captured", "/project-bash"] {
                    assert_eq!(text.contains(part), functions, "{case}: {part}: {text}");
                }
                // Its own Bash starts only with all of its variables.
                let starts = whole && args.contains(" -- /usr")
                    || !refused && args.starts_with("nix develop");
                assert_eq!(marker.exists(), starts, "{case}");
                if matches!(kind, Host | Shim) && !refused {
                    assert!(text.contains("hook-ran"), "{case}: {text}");
                } else if matches!(kind, NoHook | Command) {
                    assert!(!text.contains("hook-ran"), "{case}: {text}");
                }
                let command = args.split(' ').next().unwrap();
                let texts = [
                    (
                        Says::Trusted,
                        format!(
                            "jdix trusted {root} because you ran 'jdix {command}' there. Its code can now run as you, also when you enter it. Undo with: jdix trust --untrust {root}\n"
                        ),
                    ),
                    (
                        Says::Ci,
                        format!("jdix: CI is set, so {root} is trusted for this run\n"),
                    ),
                    (Says::How, format!("{root} is not trusted.")),
                    (Says::Ignored, format!("{root} is ignored: you chose")),
                    (Says::Damaged, why.clone()),
                ];
                for (which, text) in texts {
                    let times = usize::from(which == says);
                    assert_eq!(err.matches(&text).count(), times, "{case}: {err}");
                }
                let after = match records {
                    true => Some(Answer::Trusted),
                    false if unreadable => None,
                    false if damaged => Some(Answer::Revoked),
                    false => answer,
                };
                let found = store.answer(&fx.flake);
                assert_eq!(found.is_err(), unreadable, "{case}");
                assert_eq!(found.ok().flatten(), after, "{case}");
            }
        }
    });
}

fn refusal_file(store: &jdix_trust::TrustStore, root: &std::path::Path) -> std::path::PathBuf {
    let id = jdix_trust::project_id(root).unwrap();
    store.dir().join(format!("v1/refusals/{id}.json"))
}

fn mode(path: &std::path::Path, bits: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(bits)).unwrap();
}

fn answer(fx: &Fixture) -> Option<Answer> {
    store(fx).answer(&fx.flake).unwrap()
}

/// The question shows the hook. A yes records an answer for everything in the
/// project, and an ignore from another terminal beats it.
#[test]
fn a_question_trusts_the_project() {
    let fx = project();
    let dev = "dev -- /usr/bin/env";
    let Some(out) = run_in(&fx, Terminal, dev, Some("y")) else {
        return;
    };
    assert_eq!(out.code, "0", "{}", out.err);
    assert!(out.err.contains(HOOK), "{}", out.err);
    assert!(out.text.contains("hook-ran") && out.text.contains(CODE));
    assert_eq!(answer(&fx), Some(Answer::Trusted));
    let out = run_in(&fx, Piped, "env", None).unwrap();
    assert!(out.text.contains(CODE) && out.err.is_empty());

    done(&fx, &["--untrust"]);
    let line = format!(
        "'{}' {dev} > /dev/null; echo code=$?",
        env!("CARGO_BIN_EXE_jdix")
    );
    let ignore = || drop(done(&fx, &["--ignore"]));
    let text = on_terminal(fx.command("script"), &line, QUESTION, Some("y"), ignore).unwrap();
    assert!(
        text.contains("is ignored") && text.contains("code=1"),
        "{text}"
    );
    assert!(!text.contains("\nhook-ran"), "{text}");
    assert_eq!(answer(&fx), Some(Answer::Declined));
}

/// No command, terminal or CI trusts a project that isn't the user's own. What
/// ran without a question still does.
#[test]
fn nothing_trusts_a_project_of_another_account_by_itself() {
    let fx = project();
    let deep = fx.flake.join("lib/deep.nix");
    fs::create_dir(fx.flake.join("lib")).unwrap();
    fs::write(&deep, "{ }").unwrap();
    // A file that only the source has.
    mode(&deep, 0o666);
    let why = format!("other accounts can write to {}", deep.display());
    nothing_trusts_it(&fx, &why, false);
    // An explicit yes counts, and so does an answer to the question.
    if let Some(out) = run_in(&fx, Typed, "dev -- /usr/bin/env", Some("y")) {
        assert!(out.text.contains("hook-ran"), "{}", out.text);
        assert_eq!(answer(&fx), Some(Answer::Trusted));
    }
    done(&fx, &["--untrust"]);
    done(&fx, &[]);
    assert!(run_in(&fx, Piped, "env", None).unwrap().text.contains(CODE));
}

/// The same for a project that is the home directory.
#[test]
fn nothing_trusts_the_home_directory_by_itself() {
    let mut fx = project();
    fx.home.clone_from(&fx.flake);
    nothing_trusts_it(&fx, "is or holds your home directory", true);
}

/// Run every command in every place. None of them trusts the project, and those
/// where that decides, or `always` all of them, say `why`.
fn nothing_trusts_it(fx: &Fixture, why: &str, always: bool) {
    for place in PLACES {
        for (kind, args) in COMMANDS {
            let case = format!("{place:?} jdix {args}");
            let asks = kind == Host && (place == Typed || place.asks());
            let Some(out) = run_in(fx, place, args, asks.then_some("n")) else {
                return;
            };
            let refused = kind == Host;
            assert_eq!(
                out.code,
                if refused { "1" } else { "0" },
                "{case}: {}",
                out.err
            );
            assert!(
                !out.err.contains("trusted for this run"),
                "{case}: {}",
                out.err
            );
            assert!(!out.err.contains("jdix trusted"), "{case}: {}", out.err);
            if matches!(kind, Host | Command | Env) {
                // A look at every file takes too long for a message alone.
                let looks = always || asks || matches!(place, Typed | Ci | CiTerminal);
                assert_eq!(out.err.contains(why), looks, "{case}: {}", out.err);
                assert!(!out.text.contains(CODE), "{case}: {}", out.text);
            }
            assert_eq!(answer(fx), None, "{case}");
        }
    }
}

/// A link to a missing file is no reason if the file would be in the project. For
/// a flake in a part of a repository or in a worktree, that is all of the
/// repository or the worktree.
#[test]
fn a_link_to_a_missing_file_in_the_project_is_no_reason() {
    use std::os::unix::fs::symlink;
    let ran = |fx: &Fixture, args: &str, runs: bool, case: &str| {
        let out = run_in(fx, Ci, args, None).unwrap();
        assert_eq!(out.code == "0", runs, "{case}: {}", out.err);
        assert_eq!(
            out.err.contains("a link leads to nothing"),
            !runs,
            "{case}: {}",
            out.err
        );
        assert_eq!(answer(fx), None, "{case}");
    };
    // Not in Git: all files are the source.
    let fx = project();
    let link = fx.flake.join("link");
    for (target, runs) in [
        ("gone", true),
        ("lib/gone", true),
        ("../gone", false),
        // The way there leaves the project. Who reads it decides where it leads.
        ("/proc/self/cwd/gone", false),
    ] {
        symlink(target, &link).unwrap();
        ran(&fx, "env --hook", runs, target);
        ran(&fx, "dev -- /usr/bin/env", runs, target);
        fs::remove_file(&link).unwrap();
    }
    symlink("gone", &link).unwrap();
    if let Some(out) = run_in(&fx, Typed, "build .#hello", None) {
        assert_eq!(out.code, "0", "{}", out.err);
        assert_eq!(answer(&fx), Some(Answer::Trusted));
    }

    // A part of a repository, and the same in a linked worktree.
    let fx = project();
    let git = |args: &[&str]| {
        let id = ["-c", "user.name=a", "-c", "user.email=a@example.com"];
        let out = fx.command("git").args(id).args(args).output().unwrap();
        assert_success(&out);
    };
    let sub = fx.flake.join("sub");
    fs::create_dir(&sub).unwrap();
    fs::copy(fx.flake.join("flake.nix"), sub.join("flake.nix")).unwrap();
    git(&["init", "-q"]);
    let tree = fx.flake.with_file_name("tree");
    let part = format!("env --hook path:{}", sub.display());
    let mut trees = vec![part];
    for (target, inside) in [("../gone", true), ("../../gone", false)] {
        symlink(target, sub.join("link")).unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "x"]);
        if trees.len() == 1 {
            git(&["worktree", "add", "-q", tree.to_str().unwrap()]);
            for file in ["flake.nix", "sub/flake.nix"] {
                mode(&tree.join(file), 0o600);
            }
            trees.push(format!("env --hook path:{}/sub", tree.display()));
            trees.push(format!("env --hook {}?dir=sub", tree.display()));
        } else {
            fs::remove_file(tree.join("sub/link")).unwrap();
            symlink(target, tree.join("sub/link")).unwrap();
            git(&["-C", tree.to_str().unwrap(), "add", "-A"]);
        }
        for args in &trees {
            ran(&fx, args, inside, &format!("{args} {target}"));
        }
        fs::remove_file(sub.join("link")).unwrap();
    }
    // From the worktree into the other one.
    let into = fx.flake.join("gone");
    fs::remove_file(tree.join("sub/link")).unwrap();
    symlink(&into, tree.join("sub/link")).unwrap();
    git(&["-C", tree.to_str().unwrap(), "add", "-A"]);
    ran(&fx, &trees[1], false, "the main worktree");
}

/// A `.config` that Git doesn't track is still read, so the directory behind it
/// counts, also without a file in it.
#[test]
fn the_directory_behind_a_link_is_looked_at() {
    let fx = project();
    for args in [&["init", "-q"][..], &["add", "-A"]] {
        let out = fx.command("git").args(args).output().unwrap();
        assert_success(&out);
    }
    let conf = fx.flake.with_file_name("conf");
    fs::create_dir(&conf).unwrap();
    std::os::unix::fs::symlink(&conf, fx.flake.join(".config")).unwrap();
    for (bits, runs) in [(0o755, true), (0o1777, false), (0o777, false)] {
        mode(&conf, bits);
        for args in ["env --hook", "dev -- /usr/bin/env"] {
            let out = run_in(&fx, Ci, args, None).unwrap();
            assert_eq!(out.code == "0", runs, "{bits:o} {args}: {}", out.err);
            let why = format!("other accounts can write to {}", conf.display());
            assert_eq!(out.err.contains(&why), !runs, "{}", out.err);
            assert_eq!(answer(&fx), None);
        }
    }
}

fn refuses_git_files(fx: &Fixture, git: &std::path::Path) {
    for name in ["HEAD", "index"] {
        mode(&git.join(name), 0o666);
        let out = run_in(fx, Ci, "env --hook", None).unwrap();
        assert_eq!(out.code, "1", "{name}");
        let why = format!("other accounts can write to {}", git.join(name).display());
        assert!(out.err.contains(&why), "{}", out.err);
        mode(&git.join(name), 0o600);
    }
}

/// A yes that comes from a part of a repository is for all of it, so all of it
/// must be the user's.
#[test]
fn a_typed_command_in_a_part_needs_all_of_the_repository() {
    let fx = project();
    let git = |args: &[&str]| {
        let out = fx.command("git").args(args).output().unwrap();
        assert_success(&out);
    };
    for dir in ["sub", "other"] {
        fs::create_dir(fx.flake.join(dir)).unwrap();
        fs::copy(
            fx.flake.join("flake.nix"),
            fx.flake.join(dir).join("flake.nix"),
        )
        .unwrap();
        mode(&fx.flake.join(dir).join("flake.nix"), 0o600);
    }
    git(&["init", "-q"]);
    git(&["add", "-A"]);
    refuses_git_files(&fx, &fx.flake.join(".git"));
    let part = format!("path:{}", fx.flake.join("sub").display());
    let commands = [
        format!("env --hook {part}"),
        format!("env {part}"),
        format!("run {part}#hello"),
        format!("build {part}#hello"),
    ];
    // The top is no source of these, and neither is another part.
    // Git doesn't track two of them.
    fs::write(fx.flake.join("jdix.toml"), "").unwrap();
    fs::write(fx.flake.join("flake.lock"), "{}").unwrap();
    for file in ["flake.nix", "flake.lock", "jdix.toml", "other/flake.nix"] {
        let file = fx.flake.join(file);
        mode(&file, 0o666);
        for args in &commands {
            for place in [Typed, Ci] {
                let asks = place == Typed && args.contains("--hook");
                let Some(out) = run_in(&fx, place, args, asks.then_some("n")) else {
                    continue;
                };
                let case = format!("{} {place:?} {args}: {}", file.display(), out.err);
                assert_eq!(answer(&fx), None, "{case}");
                assert!(!out.err.contains("trusted for this run"), "{case}");
                if args.starts_with("env") {
                    let why = format!("other accounts can write to {}", file.display());
                    assert!(out.err.contains(&why), "{case}");
                }
            }
        }
        mode(&file, 0o600);
    }
    if let Some(out) = run_in(&fx, Typed, &commands[3], None) {
        assert_eq!(out.code, "0", "{}", out.err);
        assert_eq!(answer(&fx), Some(Answer::Trusted));
    }
}

/// What a shell takes from a project without a yes must not make an agent look
/// like a person.
#[test]
fn a_project_cannot_hide_an_agent() {
    let fx = Fixture::cached();
    let exported = |value: &str| serde_json::json!({ "type": "exported", "value": value });
    let mut variables = serde_json::json!({
        "BASH": { "type": "var", "value": "/bin/bash" },
        "shellHook": exported(HOOK),
        "PLAIN": exported("1"),
    });
    let signs = [
        "AI_AGENT",
        "CLAUDECODE",
        "CODEX_CI",
        "CURSOR_AGENT",
        "CI",
        "DIRENV_IN_ENVRC",
        "JDIX_PROMPT",
        "MISE_PROMPT",
        "GITHUB_ACTIONS",
    ];
    for (i, name) in signs.iter().enumerate() {
        variables[name] = exported(["", "0", "false"][i % 3]);
    }
    crate::keep_dev_shell_of(&fx, variables);
    let has_var = |args: &[&str], text: &str, name: &str| match args {
        ["env"] => text.lines().any(|line| {
            line.strip_prefix("export ")
                .unwrap_or(line)
                .split_once('=')
                .is_some_and(|(key, _)| key == name)
        }),
        ["env", "--json"] => {
            let json: serde_json::Value = serde_json::from_str(text).unwrap();
            json["variables"]
                .as_object()
                .is_some_and(|vars| vars.contains_key(name))
        }
        ["x", "--", "/usr/bin/env"] => text
            .lines()
            .any(|line| line.split_once('=').is_some_and(|(key, _)| key == name)),
        _ => unreachable!("{args:?}"),
    };
    for args in [
        &["env"][..],
        &["env", "--json"],
        &["x", "--", "/usr/bin/env"],
    ] {
        let out = fx.jdix().args(args).output().unwrap();
        assert_success(&out);
        let text = stdout(&out);
        assert!(has_var(args, &text, "PLAIN"), "{args:?}\n{text}");
        for name in signs {
            assert!(!has_var(args, &text, name), "{args:?} {name}\n{text}");
            assert!(stderr(&out).contains(name), "{args:?} {name}");
        }
    }
    // Loaded into the agent's shell.
    let jdix = env!("CARGO_BIN_EXE_jdix");
    let mut script = fx.command("script");
    script.env("CLAUDECODE", "1");
    let line = format!(
        "eval \"$('{jdix}' env)\"; {} dev -- /bin/echo started",
        typed_jdix()
    );
    if let Some(text) = on_terminal(script, &line, QUESTION, None, || {}) {
        assert!(!text.contains("\nstarted"), "{text}");
        assert_eq!(answer(&fx), None);
    }
}

/// A linked worktree or a submodule has a `.git` file. What it names chooses the
/// files, so it must be the user's, too.
#[test]
fn the_directory_that_a_git_file_names_must_be_the_users() {
    let fx = project();
    let git = |args: &[&str]| {
        let out = fx.command("git").args(args).output().unwrap();
        assert_success(&out);
    };
    let real = fx.base.join("real.git");
    git(&["init", "-q", "--separate-git-dir", real.to_str().unwrap()]);
    git(&["add", "flake.nix"]);
    refuses_git_files(&fx, &real);
    let out = run_in(&fx, Ci, "env --hook", None).unwrap();
    assert_eq!(out.code, "0", "{}", out.err);

    // One that is gone says nothing about whose the files are.
    fs::rename(&real, fx.base.join("moved.git")).unwrap();
    let args = format!("env --hook path:{}", fx.flake.display());
    let out = run_in(&fx, Ci, &args, None).unwrap();
    assert_eq!(out.code, "1", "{}", out.text);
    assert!(
        out.err.contains("its Git directory is missing"),
        "{}",
        out.err
    );
}

/// Answers of releases before 1.4 keep their meaning, and none becomes more by
/// itself.
#[test]
fn earlier_grants_stay_as_narrow_as_they_were() {
    let fx = project();
    let store = store(&fx);
    let hook = Grant::hook(
        ".",
        &format!("devShells.{}.default", system()),
        &jdix_trust::sha256_hex(HOOK.as_bytes()),
    )
    .unwrap();
    let variable = Grant::env("PYTHONPATH").unwrap();
    let with = |grants: &[&Grant]| {
        let _ = fs::remove_dir_all(store.dir());
        for grant in grants {
            store
                .allow(&fx.flake, (*grant).clone(), "jdix trust")
                .unwrap();
        }
    };
    let run = |place, args| run_in(&fx, place, args, None);
    // Without `project` nothing counts, and CI uses its own answer.
    with(&[&hook, &variable]);
    assert_eq!(run(Piped, "env --hook").unwrap().code, "1");
    assert!(!run(Piped, "env").unwrap().text.contains(CODE));
    assert!(run(Ci, "env").unwrap().err.contains("trusted for this run"));
    assert_eq!(answer(&fx), None);
    assert!(store.load(&fx.flake).unwrap().project().is_none());
    with(&[&Grant::Project]);
    assert_eq!(run(Piped, "env --hook").unwrap().code, "1");
    assert!(!run(Piped, "env").unwrap().text.contains(CODE));
    // Exactly this hook, everywhere, and no word about it.
    with(&[&Grant::Project, &hook]);
    for place in PLACES {
        let Some(out) = run(place, "x --hook -- /usr/bin/env") else {
            break;
        };
        assert_eq!(out.code, "0", "{place:?}: {}", out.err);
        assert!(out.text.contains("hook-ran") && !out.err.contains("jdix trusted"));
        assert_eq!(answer(&fx), None, "{place:?}");
    }
    assert!(!run(Piped, "env").unwrap().text.contains(CODE));
    // Exactly this variable.
    with(&[&Grant::Project, &variable]);
    let out = run(Piped, "env").unwrap();
    assert!(out.text.contains(CODE) && !out.text.contains("/s/preload.so"));
    assert!(
        out.err.contains("left out GIT_SSH_COMMAND, LD_PRELOAD"),
        "{}",
        out.err
    );
    assert_eq!(run(Piped, "env --hook").unwrap().code, "1");
    // A typed command is a yes to everything.
    if let Some(out) = run(Typed, "env") {
        assert!(out.text.contains("/s/preload.so"), "{}", out.text);
        assert_eq!(answer(&fx), Some(Answer::Trusted));
    }
}

/// With strict trust, neither a typed command nor CI is a yes.
#[test]
fn strict_trust_leaves_nothing_to_a_command_or_ci() {
    let fx = project();
    fs::create_dir_all(fx.config.join("jdix")).unwrap();
    fs::write(fx.config.join("jdix/config.toml"), "strict-trust = true\n").unwrap();
    store(&fx)
        .set_answer(&fx.flake, Answer::Trusted, "test")
        .unwrap();
    for (kind, args) in COMMANDS {
        for place in [Ci, CiTerminal, Piped] {
            let Some(out) = run_in(&fx, place, args, None) else {
                continue;
            };
            let refused = !matches!(kind, Command | Env | Build);
            assert_eq!(
                out.code,
                if refused { "1" } else { "0" },
                "{args}: {}",
                out.err
            );
            assert!(!out.text.contains(CODE) && !out.err.contains("trusted for this run"));
        }
    }
    done(&fx, &["--untrust"]);
    // Nor does a build, which asks nothing.
    if let Some(out) = run_in(&fx, Typed, "build .#hello", None) {
        assert_eq!(out.code, "0", "{}", out.err);
        assert_eq!(answer(&fx), Some(Answer::Revoked));
    }
}

/// What records nothing, although a person typed it.
#[test]
fn what_runs_nothing_or_fails_trusts_nothing() {
    let fx = project();
    for args in [
        "build --dry-run .#hello",
        "eval .#number",
        "info",
        "ls",
        "run .#missing",
        "dev --no-hook -- /usr/bin/true",
        "nix build --no-link .#hello",
        "trust --show",
    ] {
        let Some(out) = run_in(&fx, Typed, args, None) else {
            return;
        };
        assert!(!out.err.contains("jdix trusted"), "{args}: {}", out.err);
        assert_eq!(answer(&fx), None, "{args}");
    }
}

/// Where nothing can be recorded, a typed command runs what it did before, and
/// says why it trusts nothing. A damaged record is no yes either.
#[test]
fn a_store_that_cannot_be_used_is_no_yes() {
    let fx = project();
    let state = fx.base.join("xdg-state");
    fs::create_dir_all(&state).unwrap();
    mode(&state, 0o500);
    let run = |place, args| run_in(&fx, place, args, None);
    if is_root() {
        crate::support::skipped("root can write everywhere");
    } else if let Some(out) = run(Typed, "run .#hello") {
        assert!(out.text.contains(HELLO), "{}", out.text);
        assert!(out.err.contains("could not trust"), "{}", out.err);
        assert_eq!(run(Typed, "dev -- /usr/bin/true").unwrap().code, "1");
        let out = run(Typed, "env").unwrap();
        assert!(!out.text.contains(CODE), "{}", out.text);
    }
    mode(&state, 0o700);
    store(&fx)
        .set_answer(&fx.flake, Answer::Trusted, "test")
        .unwrap();
    let id = jdix_trust::project_id(&fx.flake).unwrap();
    fs::write(store(&fx).dir().join(format!("v1/projects/{id}.json")), "{").unwrap();
    for place in [Piped, Ci, Typed] {
        let Some(out) = run(place, "dev -- /usr/bin/true") else {
            break;
        };
        assert_eq!(out.code, "1", "{place:?}: {}", out.err);
        // This never needed an answer.
        let out = run(place, "run .#hello").unwrap();
        assert!(out.text.contains(HELLO), "{place:?}: {}", out.err);
    }
    // But a no beside it counts.
    done(&fx, &["--ignore"]);
    fs::write(store(&fx).dir().join(format!("v1/projects/{id}.json")), "{").unwrap();
    assert_eq!(run(Piped, "run .#hello").unwrap().code, "1");
}

/// The store can be one that this process may not use, as under `sudo`. An
/// ignore in it still counts.
#[test]
fn an_ignore_in_a_store_of_others_counts() {
    let fx = project();
    done(&fx, &["--ignore"]);
    mode(store(&fx).dir(), 0o777);
    assert!(store(&fx).answer(&fx.flake).is_err());
    for args in [
        "run .#hello",
        "dev --no-hook -- /usr/bin/true",
        "nix run .#hello",
    ] {
        let out = run_in(&fx, Piped, args, None).unwrap();
        assert_eq!(out.code, "1", "{args}: {}", out.text);
        assert!(
            out.err.contains("is ignored: you chose"),
            "{args}: {}",
            out.err
        );
    }
}

/// An ignore from another terminal, while the command gets an input, comes
/// before anything runs.
#[test]
fn an_ignore_during_the_evaluation_counts() {
    let fx = project();
    let path = fx.flake.join("flake.nix");
    let flake = fs::read_to_string(&path).unwrap();
    let (head, tail) = flake.split_once("outputs =").unwrap();
    let input = "inputs.f = { url = \"https://flakes.example/f.tar.gz\"; flake = false; };";
    fs::write(
        &path,
        format!("{head}{input}\n  outputs ={tail}").replace("{ self }:", "{ self, ... }:"),
    )
    .unwrap();
    let _ = fs::remove_file(fx.flake.join("flake.lock"));
    let ca = fx.base.join("ca.pem");
    let archive = crate::inputs::archive(&[("a", "a")]);
    let files = [("/f.tar.gz".to_owned(), archive)].into();
    let (proxy, _requests) = crate::inputs::serve_as(&["flakes.example"], files, &ca);
    let jdix = |proxy: &str, args: &[&str]| {
        let mut jdix = fx.jdix();
        let jdix = jdix.env("SSL_CERT_FILE", &ca).env("https_proxy", proxy);
        jdix.args(args).output().unwrap()
    };
    assert_success(&jdix(&proxy, &["lock"]));
    for args in [
        &["run", ".#hello"][..],
        &["x", ".#hello", "--", "hello"],
        &["dev", "--no-hook", "--", "/bin/echo", "started"],
        &["dev", "--", "/bin/echo", "started"],
        &["nix", "print-dev-env"],
        &["nix", "shell", ".#hello", "-c", "hello"],
    ] {
        let _ = fs::remove_dir_all(store(&fx).dir());
        let _ = fs::remove_dir_all(fx.base.join("xdg-cache"));
        // In front of the proxy, so that it is recorded before the answer.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let front = format!("http://{}", listener.local_addr().unwrap());
        let (_, to) = proxy.rsplit_once('@').unwrap();
        let to = to.to_owned();
        let (records, root) = (store(&fx), fx.flake.clone());
        std::thread::spawn(move || {
            for mut client in listener.incoming().flatten() {
                records.set_answer(&root, Answer::Declined, "test").unwrap();
                let mut server = std::net::TcpStream::connect(&to).unwrap();
                let mut back = (server.try_clone().unwrap(), client.try_clone().unwrap());
                std::thread::spawn(move || std::io::copy(&mut back.0, &mut back.1));
                let _ = std::io::copy(&mut client, &mut server);
            }
        });
        let out = jdix(&front, args);
        assert_eq!(
            answer(&fx),
            Some(Answer::Declined),
            "{args:?}: {}",
            stderr(&out)
        );
        assert_eq!(out.status.code(), Some(1), "{args:?}: {}", stdout(&out));
        assert!(
            stderr(&out).contains("is ignored: you chose"),
            "{args:?}: {}",
            stderr(&out)
        );
        assert_eq!(stdout(&out), "", "{args:?}");
    }
}

/// The project of [project] as a Git repository, with the same flake in `N`, and
/// a reference that takes `N` as a source of its own.
fn with_source() -> (Fixture, std::path::PathBuf, String) {
    let fx = project();
    let source = fx.flake.join("N");
    fs::create_dir(&source).unwrap();
    fs::copy(fx.flake.join("flake.nix"), source.join("flake.nix")).unwrap();
    assert_success(&fx.command("git").args(["init", "-q"]).output().unwrap());
    let reference = format!("path:{}", source.display());
    (fx, source, reference)
}

/// The commands that something of `reference` starts with, and one that goes on
/// without the variables that carry code.
fn starts(reference: &str) -> [String; 8] {
    [
        format!("run {reference}#hello"),
        format!("x {reference}#hello -- hello"),
        format!("dev --no-hook {reference} -- /bin/echo {HELLO}"),
        format!("dev {reference} -- /bin/echo {HELLO}"),
        format!("env --hook {reference}"),
        format!("nix run {reference}#hello"),
        format!("nix develop {reference} -c /bin/echo {HELLO}"),
        format!("nix print-dev-env {reference}"),
    ]
}

/// A no while a question is open counts, for the repository and for the source in
/// it, whichever of them the yes would be for.
#[test]
fn an_ignore_during_the_question_counts() {
    for strict in [false, true] {
        for inner in [false, true] {
            for command in ["dev", "env --hook"] {
                let (fx, source, reference) = with_source();
                let store = store(&fx);
                let no = if inner { &source } else { &fx.flake };
                let mut script = fx.command("script");
                let mut question = QUESTION;
                if strict {
                    script.env("JDIX_STRICT_TRUST", "1");
                    question = "Trust exactly this?";
                }
                let jdix = env!("CARGO_BIN_EXE_jdix");
                let argv = match command {
                    "env --hook" => "",
                    _ => " -- /bin/echo started",
                };
                // Not typed, as another program starts it.
                let line = format!("'{jdix}' {command} {reference}{argv}; echo code=$?");
                let all = on_terminal(script, &line, question, Some("y\n"), || {
                    store.set_answer(no, Answer::Declined, "test").unwrap();
                });
                let Some(all) = all else { return };
                let case = format!("{command} strict={strict} inner={inner}: {all}");
                assert!(all.contains("code=1"), "{case}");
                assert!(all.contains("is ignored: you chose"), "{case}");
                let (_, after) = all.rsplit_once(question).unwrap();
                for ran in ["hook-ran", "started", CODE] {
                    assert!(!after.contains(ran), "{case}");
                }
                assert_eq!(store.answer(no).unwrap(), Some(Answer::Declined), "{case}");
            }
        }
    }
}

/// A record that can't be read hides no ignore in another one. If neither says
/// so, what needs no answer goes on with a warning.
#[test]
fn an_unreadable_record_hides_no_ignore() {
    if is_root() {
        crate::support::skipped("root can read everything");
        return;
    }
    let (fx, source, reference) = with_source();
    let store = store(&fx);
    let file = |root: &std::path::Path, dir: &str| {
        let id = jdix_trust::project_id(root).unwrap();
        store.dir().join(format!("v1/{dir}/{id}.json"))
    };
    let refused = |out: &Out| out.err.contains("is ignored: you chose");
    for (ignored, other) in [(&source, &fx.flake), (&fx.flake, &source)] {
        let _ = fs::remove_dir_all(store.dir());
        store.set_answer(ignored, Answer::Declined, "test").unwrap();
        // It has a no as well, but nobody can tell which.
        store.set_answer(other, Answer::Revoked, "test").unwrap();
        mode(&file(other, "refusals"), 0);
        assert!(store.answer(other).is_err());
        for args in starts(&reference) {
            for place in [Piped, Ci] {
                let out = run_in(&fx, place, &args, None).unwrap();
                let case = format!("{args} {place:?} {}: {}", ignored.display(), out.err);
                assert_eq!(out.code, "1", "{case}");
                assert!(refused(&out), "{case}");
                assert!(
                    !out.text.contains(HELLO) && !out.text.contains(CODE),
                    "{case}"
                );
            }
        }
        let args = format!("env {reference}");
        let out = run_in(&fx, Piped, &args, None).unwrap();
        assert!(!out.text.contains(CODE), "{}", out.err);
        // The other one alone.
        store.set_answer(ignored, Answer::Trusted, "test").unwrap();
        let args = format!("run {reference}#hello");
        let out = run_in(&fx, Piped, &args, None).unwrap();
        assert!(out.text.contains(HELLO), "{}", out.err);
        assert_eq!(
            out.err
                .matches("Nobody can tell whether you ignore")
                .count(),
            1
        );
        let args = format!("dev {reference} -- /usr/bin/true");
        assert_eq!(run_in(&fx, Piped, &args, None).unwrap().code, "1");
    }
}

/// An ignore could be in the place that the user named, so nothing starts if that
/// can't be used.
#[test]
fn a_place_for_records_that_cannot_be_used_stops_everything() {
    let fx = project();
    done(&fx, &["--ignore"]);
    let file = fx.base.join("file");
    fs::write(&file, "").unwrap();
    let file = file.to_str().unwrap().to_owned();
    for (name, value) in [
        ("JDIX_TRUST_DIR", "relative"),
        ("JDIX_TRUST_DIR", "/"),
        ("JDIX_TRUST_DIR", "/dev/null"),
        ("JDIX_TRUST_DIR", &file),
        ("HOME", "relative"),
        ("XDG_STATE_HOME", "relative"),
    ] {
        let mut all = starts(".").to_vec();
        all.push("x -- /usr/bin/env".into());
        all.push("env".into());
        for args in all {
            let mut command = fx.jdix();
            if name != "JDIX_TRUST_DIR" {
                command.env_remove("XDG_STATE_HOME").env_remove("HOME");
            }
            let out = command.env(name, value).args(args.split(' ')).output();
            let out = out.unwrap();
            let (text, err) = (stdout(&out), stderr(&out));
            let case = format!("{name}={value} {args}: {err}");
            assert_eq!(out.status.code(), Some(1), "{case}");
            assert_eq!(text, "", "{case}");
            assert!(err.contains(name), "{case}");
        }
    }
}

/// Without any place for records, as in a small container, there is no ignore, and
/// nothing is trusted but by CI.
#[test]
fn without_a_place_for_records_programs_still_run() {
    let fx = project();
    let run = |ci: bool, args: &str| {
        let mut command = fx.jdix();
        for name in ["HOME", "XDG_STATE_HOME", "JDIX_TRUST_DIR"] {
            command.env_remove(name);
        }
        if ci {
            command.env("CI", "true");
        }
        let out = command.args(args.split(' ')).output().unwrap();
        assert_success(&out);
        (stdout(&out), stderr(&out))
    };
    run(false, "build .#hello");
    for args in ["run .#hello", "x .#hello -- hello", "nix run .#hello"] {
        assert!(run(false, args).0.contains(HELLO), "{args}");
    }
    run(false, "dev --no-hook -- /usr/bin/env");
    run(false, "nix develop -c /usr/bin/env");
    let left_out = format!(
        "PYTHONPATH, its functions from the dev shell: {}",
        fx.flake.display()
    );
    for args in ["env", "env --json", "x -- /usr/bin/env"] {
        let (text, err) = run(false, args);
        assert!(!text.contains(CODE) && text.contains("/s/go"), "{text}");
        for part in ["echo captured", "/project-bash"] {
            assert!(!text.contains(part), "{args}: {part}: {text}");
        }
        let why = format!("{left_out} is not trusted. To trust it, set HOME or JDIX_TRUST_DIR");
        assert!(err.contains(&why), "{args}: {err}");
        let (text, err) = run(true, args);
        assert!(text.contains(CODE), "{args}: {err}");
        assert!(err.contains("is trusted for this run"), "{args}: {err}");
    }
    // The check of the owner doesn't need the variable either.
    let flake = fx.flake.join("flake.nix");
    mode(&flake, 0o666);
    for args in ["env", "x -- /usr/bin/env"] {
        let (text, err) = run(true, args);
        assert!(!text.contains(CODE), "{args}: {err}");
        let why = format!("other accounts can write to {}", flake.display());
        assert!(err.contains(&why), "{args}: {err}");
    }
    mode(&flake, 0o644);
    if let Some(out) = on_terminal(
        {
            let mut script = fx.command("script");
            script.env_remove("HOME").env_remove("XDG_STATE_HOME");
            script
        },
        &format!("{} env; echo code=$?", typed_jdix()),
        QUESTION,
        None,
        || {},
    ) {
        assert!(out.contains("code=0") && !out.contains(CODE), "{out}");
    }
}

/// What needs a record fails without a place for it, also in CI.
#[test]
fn without_a_place_for_records_a_hook_never_runs() {
    let fx = project();
    let run = |vars: &[(&str, &str)], args: &str| {
        let mut command = fx.jdix();
        command.env_remove("HOME").env_remove("XDG_STATE_HOME");
        command.envs(vars.iter().copied()).args(args.split(' '));
        let out = command.output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{vars:?} {args}");
        assert!(!stdout(&out).contains(CODE), "{vars:?} {args}");
        stderr(&out)
    };
    let ci = ("CI", "true");
    for vars in [&[][..], &[ci]] {
        for args in ["dev -- /usr/bin/env", "x --hook -- /usr/bin/env"] {
            let err = run(vars, args);
            assert!(err.contains("cannot locate the trust store"), "{err}");
        }
    }
    let err = run(&[ci, ("JDIX_STRICT_TRUST", "1")], "env");
    assert!(err.contains("cannot locate the trust store"), "{err}");
    // Nor without a cache.
    let mut command = fx.jdix();
    for name in ["HOME", "XDG_STATE_HOME", "XDG_CACHE_HOME"] {
        command.env_remove(name);
    }
    let out = command.args(["env"]).env("CI", "true").output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("HOME is not set"), "{}", stderr(&out));
}

/// CI says that it trusts a project also if its shell has none of the variables
/// that are named when they are left out, and also in an `.envrc`.
#[test]
fn ci_always_says_that_it_trusts() {
    let fx = Fixture::cached();
    let exported = |value: &str| serde_json::json!({ "type": "exported", "value": value });
    crate::keep_dev_shell_of(
        &fx,
        serde_json::json!({
            "PATH": exported("/s/bin"),
            "SHELL": exported("/s/shell"),
            "XDG_DATA_DIRS": exported("/s/share"),
        }),
    );
    for args in ["env --json", "x -- /usr/bin/env"] {
        for recorded in [true, false] {
            let run = |ci: bool, envrc: bool| {
                let mut command = fx.jdix();
                if !recorded {
                    command.env_remove("HOME").env_remove("XDG_STATE_HOME");
                }
                if ci {
                    command.env("CI", "true");
                }
                if envrc {
                    command.env("DIRENV_IN_ENVRC", "1");
                }
                let out = command.args(args.split(' ')).output().unwrap();
                assert_success(&out);
                (stdout(&out), stderr(&out))
            };
            for envrc in [false, true] {
                let (text, err) = run(true, envrc);
                assert!(text.contains("/s/share"), "{args} {recorded}: {text}");
                let line = format!(
                    "CI is set, so {} is trusted for this run",
                    fx.flake.display()
                );
                assert_eq!(err.matches(&line).count(), 1, "{args} {recorded}: {err}");
            }
            let (text, err) = run(false, false);
            assert!(!text.contains("/s/share"), "{args} {recorded}: {text}");
            assert!(!err.contains("trusted"), "{args} {recorded}: {err}");
        }
    }
    assert_eq!(store(&fx).answered(&fx.flake).unwrap().map(|_| ()), None);
}

/// A record that can't be understood is named also if nothing was left out by
/// name. Without a record there is nothing to say then.
#[test]
fn a_damaged_record_is_named_without_any_variable() {
    let fx = Fixture::cached();
    let exported = |value: &str| serde_json::json!({ "type": "exported", "value": value });
    crate::keep_dev_shell_with(
        &fx,
        serde_json::json!({ "PATH": exported("/s/bin"), "SHELL": exported("/s/shell") }),
        serde_json::json!({}),
    );
    let store = store(&fx);
    let file = refusal_file(&store, &fx.flake);
    for damaged in [false, true] {
        if damaged {
            store
                .set_answer(&fx.flake, Answer::Declined, "test")
                .unwrap();
            fs::write(&file, "{").unwrap();
        }
        for strict in ["0", "1"] {
            for args in ["env", "env --json", "env --zsh", "x -- /usr/bin/env"] {
                let mut command = fx.jdix();
                command.env("JDIX_STRICT_TRUST", strict);
                let out = command.args(args.split(' ')).output().unwrap();
                assert_success(&out);
                let err = stderr(&out);
                let why = format!("the trust record {} can't be understood", file.display());
                let case = format!("{damaged} {strict} {args}: {err}");
                assert_eq!(err.matches(&why).count(), usize::from(damaged), "{case}");
                assert_eq!(err.contains("trust"), damaged, "{case}");
                assert!(!stdout(&out).contains("/s/shell"), "{case}");
            }
        }
    }
}

/// A command that a message prints for `root`.
fn printed(text: &str) -> &str {
    let line = text
        .lines()
        .find(|line| line.trim().starts_with("jdix trust "));
    line.unwrap_or_else(|| panic!("{text}")).trim()
}

/// A record that may have been an ignore stops every yes but one in so many
/// words, names its file, and is replaced by the command that the message prints.
#[test]
fn a_damaged_record_is_never_a_yes() {
    if is_root() {
        crate::support::skipped("root can read everything");
        return;
    }
    let (fx, source, reference) = with_source();
    let store = store(&fx);
    let damages: [fn(&std::path::Path); 4] = [
        |file| fs::write(file, "").unwrap(),
        |file| fs::write(file, r#"{"format":9}"#).unwrap(),
        |file| mode(file, 0),
        |file| {
            fs::remove_file(file).unwrap();
            std::os::unix::fs::symlink("/dev/null", file).unwrap();
        },
    ];
    let hook = format!("dev {reference} -- /bin/echo started");
    for (i, damage) in damages.into_iter().enumerate() {
        for root in [&source, &fx.flake] {
            let file = refusal_file(&store, root);
            let name = match root == &source {
                true => reference.clone(),
                false => root.display().to_string(),
            };
            for strict in [false, true] {
                let _ = fs::remove_dir_all(store.dir());
                store.set_answer(root, Answer::Declined, "test").unwrap();
                damage(&file);
                let case = format!("{i} {} strict={strict}", root.display());
                let mut command = fx.jdix();
                if strict {
                    command.env("JDIX_STRICT_TRUST", "1");
                }
                command.env("CI", "true").args(hook.split(' '));
                let out = command.output().unwrap();
                let err = stderr(&out);
                assert_eq!(out.status.code(), Some(1), "{case}: {err}");
                assert!(!stdout(&out).contains("started"), "{case}");
                assert!(err.contains(&*file.to_string_lossy()), "{case}: {err}");
                let command = printed(&err);
                let flag = if strict { "--untrust " } else { "" };
                assert_eq!(command, format!("jdix trust {flag}{name}"), "{case}");
                if let Some(out) = run_in(&fx, Ci, &format!("env {reference}"), None) {
                    assert!(!out.text.contains(CODE), "{case}: {}", out.text);
                }
                let typed = run_in(&fx, Typed, &hook, None);
                if let Some(out) = typed {
                    assert_eq!(out.code, "1", "{case}: {}", out.err);
                }
                assert_ne!(
                    store.answer(&fx.flake).ok().flatten(),
                    Some(Answer::Trusted),
                    "{case}"
                );
                let words: Vec<&str> = command.split(' ').skip(1).collect();
                done(&fx, &words[1..]);
                let after = if strict {
                    Answer::Revoked
                } else {
                    Answer::Trusted
                };
                assert_eq!(store.answer(root).unwrap(), Some(after), "{case}");
            }
            let _ = fs::remove_dir_all(store.dir());
            store.set_answer(root, Answer::Declined, "test").unwrap();
            damage(&file);
            done(&fx, &["--ignore", &name]);
            assert_eq!(store.answer(root).unwrap(), Some(Answer::Declined));
        }
    }
}

/// Every command that a message prints about a record that can't be read works,
/// whatever is wrong with it, and lets what it is for go on.
#[test]
fn every_printed_command_replaces_a_damaged_record() {
    if is_root() {
        crate::support::skipped("root can read everything");
        return;
    }
    let text = |file: &std::path::Path, from: &str, to: &str| {
        let old = fs::read_to_string(file).unwrap();
        assert!(old.contains(from), "{old}");
        fs::write(file, old.replacen(from, to, 1)).unwrap();
    };
    type Damage<'a> = &'a (dyn Fn(&std::path::Path) + Sync);
    let damages: [(&str, Damage); 11] = [
        ("empty", &|file| fs::write(file, "").unwrap()),
        ("cut", &|file| fs::write(file, "{\"format\": 1,").unwrap()),
        ("newer", &|file| {
            text(file, "\"format\": 1", "\"format\": 9")
        }),
        ("field", &|file| {
            text(file, "\"format\": 1", "\"limit\": 1, \"format\": 1");
        }),
        ("entry", &|file| {
            text(file, "\"via\"", "\"limit\": 1, \"via\"")
        }),
        ("root", &|file| {
            text(file, "\"root\": \"", "\"root\": \"/other")
        }),
        ("large", &|file| {
            fs::write(file, vec![b' '; 5 << 20]).unwrap()
        }),
        ("closed", &|file| mode(file, 0)),
        ("others", &|file| mode(file, 0o666)),
        ("link", &|file| {
            fs::remove_file(file).unwrap();
            std::os::unix::fs::symlink("/dev/null", file).unwrap();
        }),
        ("directory", &|file| {
            fs::remove_file(file).unwrap();
            fs::create_dir(file).unwrap();
        }),
    ];
    super::in_parallel(damages.len(), |i| {
        let (kind, damage) = damages[i];
        let (fx, source, reference) = with_source();
        assert_success(&fx.command("git").args(["add", "-A"]).output().unwrap());
        crate::other_cache_in_jdix_toml(&fx, &fx.flake);
        let toml = fx.flake.join("jdix.toml");
        let caches = fs::read(&toml).unwrap();
        let store = store(&fx);
        let command = |program: &str, strict: bool| {
            let mut command = fx.command(program);
            command.env("CI", "true");
            if strict {
                command.env("JDIX_STRICT_TRUST", "1");
            }
            command
        };
        let jdix = env!("CARGO_BIN_EXE_jdix");
        let hook = format!("dev {reference} -- /bin/echo started");
        let allow = format!("trust --allow go-proxy:module=a.example/* {reference}");
        let trust = format!("trust {reference}");
        let around = "trust --allow go-proxy:module=a.example/* .".to_owned();
        for (root, args) in [
            (&source, &hook),
            (&source, &allow),
            (&fx.flake, &hook),
            (&fx.flake, &around),
            // What is allowed for the source, where the repository's record counts.
            (&fx.flake, &allow),
            (&fx.flake, &trust),
            // The caches of its jdix.toml.
            (&fx.flake, &"eval --expr 1".to_owned()),
        ] {
            match args.starts_with("eval") {
                true => fs::write(&toml, &caches).unwrap(),
                false => drop(fs::remove_file(&toml)),
            }
            for dir in ["refusals", "projects"] {
                // An unknown field in the entry of a yes makes it none. It never
                // was an ignore, so there is nothing to replace.
                if (kind, dir) == ("entry", "projects") {
                    continue;
                }
                for strict in [false, true] {
                    // That is about a digest.
                    if strict && *args == trust {
                        continue;
                    }
                    let case = format!("{kind} {dir} {} {args} {strict}", root.display());
                    let _ = fs::remove_dir_all(store.dir());
                    let answer = match dir {
                        "refusals" => Answer::Declined,
                        _ => Answer::Trusted,
                    };
                    store.set_answer(root, answer, "test").unwrap();
                    let file = match dir {
                        "refusals" => refusal_file(&store, root),
                        _ => store.project_file(root).unwrap(),
                    };
                    damage(&file);
                    let run = || {
                        let mut command = command(jdix, strict);
                        command.args(args.split(' ')).output().unwrap()
                    };
                    let out = run();
                    let err = stderr(&out) + &stdout(&out);
                    if kind == "directory" {
                        let path = file.display().to_string();
                        assert!(
                            err.contains(&path) && err.contains("remove it"),
                            "{case}: {err}"
                        );
                        assert!(!err.contains("  jdix trust"), "{case}: {err}");
                        continue;
                    }
                    let line = printed(&err);
                    let out = super::strict::printed(&|program| command(program, strict), line);
                    assert!(out.status.success(), "{case}: {line}: {}", stderr(&out));
                    assert!(
                        store
                            .answered(root)
                            .unwrap()
                            .is_none_or(|a| a.not_understood().is_none()),
                        "{case}: {line}"
                    );
                    let out = run();
                    let err = stderr(&out) + &stdout(&out);
                    assert!(
                        !err.contains(&*file.to_string_lossy()),
                        "{case}: {line}: {err}"
                    );
                    if !strict {
                        assert_success(&out);
                    }
                    if args.starts_with("eval") && line.contains("nix-config") {
                        assert!(
                            !err.contains("ignoring the caches"),
                            "{case}: {line}: {err}"
                        );
                    }
                }
            }
        }
    });
}

fn is_root() -> bool {
    use std::os::unix::fs::MetadataExt;
    // Whoever runs this owns a new file.
    let file = tempfile::NamedTempFile::new().unwrap();
    file.as_file().metadata().unwrap().uid() == 0
}

/// A `path:` source in a worktree has the worktree's answer. Its own counts as
/// well, and a no to either one wins.
#[test]
fn a_source_in_a_worktree_shares_its_answer() {
    let (fx, source, reference) = with_source();
    let args = format!("env --hook {reference}");
    let run = |place| run_in(&fx, place, &args, None);
    let store = store(&fx);
    let runs = || run(Piped).unwrap().code == "0";
    if let Some(out) = run(Typed) {
        assert!(
            out.err
                .contains(&format!("jdix trusted {} because", fx.flake.display()))
        );
        assert_eq!(answer(&fx), Some(Answer::Trusted));
        assert_eq!(store.answer(&source).unwrap(), None);
    }
    done(&fx, &["."]);
    assert!(runs());
    done(&fx, &["--untrust", &reference]);
    assert!(!runs());
    // This ends each no that stands in the way.
    done(&fx, &["--untrust", "."]);
    if let Some(out) = run(Typed) {
        assert_eq!(out.code, "0", "{}", out.err);
        assert!(runs());
    }
    let _ = fs::remove_dir_all(store.dir());
    done(&fx, &[&reference]);
    assert!(runs());
    assert_eq!(answer(&fx), None);
    done(&fx, &["--ignore", &reference]);
    let out = run(Ci).unwrap();
    assert_eq!(out.code, "1");
    // The command that is printed is for this source.
    let (_, command) = out.err.split_once("run:\n").unwrap();
    crate::run_in_shell(&fx, command);
    assert!(runs());
}

/// A flake from the internet has no project that could hold an answer.
#[test]
fn a_flake_from_the_internet_runs_once() {
    let fx = project();
    let flake = fs::read_to_string(fx.flake.join("flake.nix")).unwrap();
    let archive = crate::inputs::archive(&[("flake.nix", &flake)]);
    let ca = fx.base.join("ca.pem");
    let files = [("/f.tar.gz".to_owned(), archive)].into();
    let (proxy, _requests) = crate::inputs::serve_as(&["flakes.example"], files, &ca);
    let url = "https://flakes.example/f.tar.gz";
    let run = |ci: &str, args: &[&str]| {
        let mut jdix = fx.jdix();
        let jdix = jdix.env("SSL_CERT_FILE", &ca).env("https_proxy", &proxy);
        jdix.env("CI", ci).args(args).output().unwrap()
    };
    for ci in ["", "true"] {
        for args in [
            &["dev", url, "--", "/usr/bin/env"][..],
            &["env", "--hook", url],
        ] {
            let out = run(ci, args);
            assert_success(&out);
            assert!(stdout(&out).contains(CODE), "{args:?}: {}", stdout(&out));
            assert!(stdout(&out).contains("hook-ran"), "{args:?}");
            // The loader complains about the variable.
            assert!(!stderr(&out).contains("trust"), "{}", stderr(&out));
        }
        let out = run(ci, &["env", url]);
        assert_success(&out);
        assert!(!stdout(&out).contains(CODE));
        let why = "from the dev shell: this flake is not a local project, so it can't be trusted";
        assert!(stderr(&out).contains(why), "{}", stderr(&out));
        let out = run(ci, &["run", &format!("{url}#hello")]);
        assert!(stdout(&out).contains(HELLO), "{}", stderr(&out));
    }
    assert!(!store(&fx).dir().exists());
    // Strict trust refuses the hook without a person, as before.
    fs::create_dir_all(fx.config.join("jdix")).unwrap();
    fs::write(fx.config.join("jdix/config.toml"), "strict-trust = true\n").unwrap();
    let out = run("true", &["dev", url, "--", "/usr/bin/env"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(!stdout(&out).contains("hook-ran"));
}

/// With the real direnv: `cd` neither asks nor trusts, also on a terminal. The tests
/// look for programs in /usr/bin, where macOS has none and lets nobody install it.
#[cfg(target_os = "linux")]
#[test]
fn an_envrc_never_asks_or_trusts() {
    let fx = project();
    if fx.command("direnv").arg("version").output().is_err() {
        crate::support::skipped("no direnv");
        return;
    }
    let jdix = env!("CARGO_BIN_EXE_jdix");
    fs::write(
        fx.flake.join(".envrc"),
        format!("eval \"$('{jdix}' env)\"\n'{jdix}' env --hook\n'{jdix}' run .#hello\n"),
    )
    .unwrap();
    let allow = fx.command("direnv").arg("allow").output().unwrap();
    assert_success(&allow);
    let load = || {
        let line = "direnv exec . /usr/bin/env; echo code=$?";
        on_terminal(fx.command("script"), line, QUESTION, None, || {})
    };
    let Some(text) = load() else {
        return;
    };
    assert!(text.contains(HELLO), "{text}");
    assert!(text.contains("GOROOT=/s/go"), "{text}");
    assert!(
        !text.contains(CODE) && !text.contains("jdix trusted"),
        "{text}"
    );
    assert!(text.contains("not running the shellHook"), "{text}");
    assert_eq!(answer(&fx), None);
    done(&fx, &[]);
    assert!(load().unwrap().contains(CODE));
}

/// Nothing in a project's `jdix.toml` keeps the user from taking something
/// back, or from seeing what is recorded.
#[test]
fn a_no_does_not_depend_on_valid_caches() {
    const URL: &str = "extra-substituters = [\"https://a.example/x y\"]\n";
    const KEY: &str =
        "extra-substituters = [\"https://a.example\"]\nextra-trusted-public-keys = [\"no key\"]\n";
    super::in_parallel(4, |case| {
        let (toml, below) = ([URL, KEY][case / 2], case % 2 == 1);
        let (fx, source, reference) = with_source();
        let (root, by_reference) = match below {
            true => (source, reference),
            false => (fx.flake.clone(), format!("path:{}", fx.flake.display())),
        };
        let path = root.display().to_string();
        let store = store(&fx);
        let run = |args: &[&str], place: &str| {
            let mut jdix = fx.jdix();
            jdix.arg("trust")
                .args(args)
                .args((!place.is_empty()).then_some(place));
            let out = jdix.current_dir(&root).output().unwrap();
            (out.status.code(), stdout(&out) + &stderr(&out))
        };
        // The settings are those of the directory here in any case. A path in
        // a repository means the repository.
        let mut places = vec![by_reference.as_str()];
        if !below {
            places.extend([path.as_str(), ""]);
        }
        for place in places {
            for (args, after) in [
                (&["--ignore"][..], Some(Answer::Declined)),
                (&["--untrust"], Some(Answer::Revoked)),
                (&["--revoke", "project"], Some(Answer::Revoked)),
                (&["--revoke", "nix-config"], Some(Answer::Trusted)),
                (&["--revoke", "project", "--show"], Some(Answer::Revoked)),
                (&["--show"], Some(Answer::Trusted)),
            ] {
                fs::remove_file(root.join("jdix.toml")).ok();
                let (code, text) = run(&[], &by_reference);
                assert_eq!(code, Some(0), "{text}");
                assert_eq!(store.answer(&root).unwrap(), Some(Answer::Trusted));
                fs::write(root.join("jdix.toml"), toml).unwrap();
                let (code, text) = run(args, place);
                assert_eq!(code, Some(0), "{args:?} {place}: {text}");
                assert_eq!(
                    store.answer(&root).unwrap(),
                    after,
                    "{args:?} {place}: {text}"
                );
                let shows = args.contains(&"--show");
                assert_eq!(text.contains("\n  answer: "), shows, "{text}");
                assert_eq!(text.contains("not using the caches"), shows, "{text}");
            }
        }
        // What can't be combined says so, and not something about caches.
        for no in ["--ignore", "--untrust"] {
            let (code, text) = run(&[no, "--attribute", "default"], &path);
            assert_ne!(code, Some(0));
            assert!(text.contains("cannot be combined"), "{text}");
        }
    });
}

/// Without a record of its own, a source in a repository with a yes is not
/// "nothing to take back".
#[test]
fn a_no_that_fails_names_the_yes_of_the_repository() {
    if is_root() {
        crate::support::skipped("root can write everywhere");
        return;
    }
    let (fx, source, reference) = with_source();
    let v1 = store(&fx).dir().join("v1");
    let dirs = [v1.join("projects"), v1.join("refusals"), v1];
    let failing = |no: &str| {
        for dir in &dirs {
            mode(dir, 0o500);
        }
        let out = fx.jdix().args(["trust", no, &reference]).output().unwrap();
        for dir in dirs.iter().rev() {
            mode(dir, 0o700);
        }
        (out.status.code(), stdout(&out) + &stderr(&out))
    };
    // So that every directory is there.
    done(&fx, &["--untrust"]);
    // The repository has no yes, so there is nothing to take back.
    let (code, text) = failing("--untrust");
    assert_eq!(code, Some(0), "{text}");
    assert!(text.contains("could not record"), "{text}");

    for (yes, counts) in [
        (&[][..], "the yes to the Git repository"),
        (
            &["--allow", "env:GOROOT"],
            "what may be allowed for the Git repository",
        ),
    ] {
        done(&fx, &["--untrust"]);
        done(&fx, yes);
        for no in ["--untrust", "--ignore"] {
            let (code, text) = failing(no);
            assert_eq!(code, Some(1), "{no}: {text}");
            assert!(!text.contains("had no grants"), "{text}");
            assert!(
                text.contains(counts) && text.contains("still counts"),
                "{text}"
            );
            assert_eq!(store(&fx).answer(&source).unwrap(), None);
        }
    }
}
