//! Evaluation that reads what a derivation builds, as Nix does by default. Every
//! such build follows the rules of the other local builds.
use crate::support::*;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

#[cfg(target_os = "linux")]
mod shared_inputs;

const DISABLED: &str =
    "during evaluation because the option 'allow-import-from-derivation' is disabled";

/// `one` and `two` are named after what `generated` has, which is built here. Both
/// are in the cache, and so is what builds `generated`. None without a sandbox.
pub(crate) fn fixture() -> Option<Fixture> {
    let shell = crate::sandbox_shell()?;
    let fx = Fixture::new();
    edit(
        &fx,
        "      fail = mk",
        r#"      sh = mk "sh-${hello.name}" { };
      stdenv = mk "stdenv-${hello.name}" { shell = "${sh}/bin/sh"; };
      make = name: script: derivation {
        inherit name system stdenv;
        builder = "${sh}/bin/sh";
        args = [ "-c" script ];
      };
      generated = make "generated-1" "echo '\"first-${hello.name}\"' > $out";
      one = mk "one-${import generated}" { };
      two = mk "two-${import generated}" { };
      fail = mk"#,
    );
    edit(
        &fx,
        "inherit hello fail;",
        "inherit hello fail sh stdenv one two;",
    );
    let sh = Node::Dir(vec![("sh", Node::File(shell, true))]);
    fx.publish("sh", &Node::Dir(vec![("bin", sh)]), &fx.trusted);
    fx.publish("stdenv", &Node::Dir(vec![]), &fx.trusted);
    Some(fx)
}

fn edit(fx: &Fixture, from: &str, to: &str) {
    let path = fx.flake.join("flake.nix");
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains(from), "{text}");
    fs::write(&path, text.replacen(from, to, 1)).unwrap();
}

fn run(fx: &Fixture, args: &[&str]) -> Output {
    fx.jdix().args(args).output().unwrap()
}

fn failure(out: &Output) -> String {
    assert_eq!(out.status.code(), Some(1), "{}", stdout(out));
    stderr(out)
}

/// The directories of what evaluation built.
pub(crate) fn builds(fx: &Fixture) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(fx.root.join("local")) else {
        return Vec::new();
    };
    let mut found: Vec<_> = entries
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            let name = path.file_name().unwrap().to_string_lossy();
            name.starts_with("import-")
        })
        .collect();
    found.sort();
    found
}

/// Nothing in the directory of saved evaluations mentions what was read.
fn nothing_saved(fx: &Fixture) {
    let mut dirs = vec![fx.base.join("xdg-cache")];
    let mut evaluations = 0;
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.parent().unwrap().ends_with("evaluations") {
                evaluations += fs::metadata(&path).unwrap().len();
            }
        }
    }
    assert_eq!(evaluations, 0);
}

const BUILT: &str = "this derivation will be built:";

#[test]
fn every_command_that_evaluates_builds_once_and_announces_it() {
    let Some(fx) = fixture() else { return };
    let out = run(&fx, &["eval", "--raw", ".#one.name"]);
    assert_success(&out);
    assert!(
        stdout(&out).starts_with("one-first-hello-"),
        "{}",
        stdout(&out)
    );
    let said = stderr(&out);
    assert!(
        said.contains(BUILT) && said.contains("-generated-1.drv"),
        "{said}"
    );
    let first = builds(&fx);
    assert_eq!(first.len(), 1);

    // What was built is verified and read again, also by other commands.
    fx.publish("one", &hello_tree(), &fx.trusted);
    fx.publish("two", &hello_tree(), &fx.trusted);
    for args in [
        &["eval", "--raw", ".#two.name"][..],
        &["eval", "--impure", "--raw", ".#one.name"],
        &["build", ".#one"],
        &["build", ".#one", ".#two"],
        &["build", "--impure", ".#two"],
        &["build", "--dry-run", ".#one", ".#two"],
        &["build", "--no-build", ".#one"],
        &["ls"],
        &["x", ".#one", "--", "hello"],
        &["store", "gc"],
        &["eval", "--raw", ".#one.name"],
        // For path-info. The collection only keeps it while `x` still holds it.
        &["build", ".#one"],
    ] {
        let out = run(&fx, args);
        assert_success(&out);
        assert!(!stderr(&out).contains(BUILT), "{args:?}: {}", stderr(&out));
    }
    let mut info = fx.shim();
    let out = info.args(["path-info", ".#one"]).output().unwrap();
    assert_success(&out);
    assert!(!stderr(&out).contains(BUILT), "{}", stderr(&out));
    assert_eq!(builds(&fx), first);
    nothing_saved(&fx);
}

#[test]
fn an_edit_is_seen_at_once() {
    let Some(fx) = fixture() else { return };
    for name in ["first", "second", "first"] {
        let path = fx.flake.join("flake.nix");
        let text = fs::read_to_string(&path).unwrap();
        let text = text.replace("\\\"first-", &format!("\\\"{name}-"));
        fs::write(&path, text.replace("\\\"second-", &format!("\\\"{name}-"))).unwrap();
        let out = run(&fx, &["eval", "--raw", ".#one.name"]);
        assert_success(&out);
        assert!(
            stdout(&out).starts_with(&format!("one-{name}-")),
            "{}",
            stdout(&out)
        );
    }
    assert_eq!(builds(&fx).len(), 2);
    nothing_saved(&fx);
}

/// The kept output is checked before it is read. One that was changed is made
/// again.
#[test]
fn a_changed_output_is_not_read() {
    let Some(fx) = fixture() else { return };
    let name = run(&fx, &["eval", "--raw", ".#one.name"]);
    assert_success(&name);
    let mut dirs = builds(&fx);
    let mut changed = 0;
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if fs::read_to_string(&path).is_ok_and(|text| text.starts_with("\"first-")) {
                let _ = fs::remove_file(&path);
                use std::os::unix::fs::PermissionsExt;
                let parent = path.parent().unwrap();
                fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).unwrap();
                let _ = fs::remove_file(&path);
                fs::write(&path, "\"evil\"\n").unwrap();
                changed += 1;
            }
        }
    }
    assert!(changed > 0);
    let again = run(&fx, &["eval", "--raw", ".#one.name"]);
    assert_success(&again);
    assert_eq!(stdout(&again), stdout(&name));
    assert!(stderr(&again).contains(BUILT));
    // The new build took the place of the old one.
    assert_eq!(builds(&fx).len(), 1);
}

/// An evaluation can read several outputs. If one can't be used, a command that may not
/// build, or whose build fails, takes none of the others away.
#[test]
fn a_refused_build_deletes_no_finished_output() {
    let Some(fx) = fixture() else { return };
    let made = r#"      first = make "first" "echo '\"1st\"' > $out";
      second = make "second" "echo '\"2nd\"' > $out";
      both = mk "both-${import first}-${import second}" { };
      later = mk "later-${import second}" { };
      one = mk"#;
    edit(&fx, "      one = mk", made);
    edit(&fx, "sh stdenv one", "sh stdenv both later one");
    let both = ["eval", "--raw", ".#both.name"];
    let later = ["eval", "--raw", ".#later.name"];
    let refusing = |args: &[&str]| {
        let conf = fx.config.join("nix.conf");
        let before = fs::read(&conf).ok();
        fs::write(&conf, "max-jobs = 0\n").unwrap();
        let out = run(&fx, args);
        match before {
            Some(before) => fs::write(&conf, before).unwrap(),
            None => fs::remove_file(&conf).unwrap(),
        }
        out
    };
    let out = run(&fx, &both);
    assert_success(&out);
    assert_eq!(stdout(&out).trim(), "both-1st-2nd");
    let [dir] = &builds(&fx)[..] else { panic!() };
    assert_success(&refusing(&later));

    // The directory is named after the first output.
    let key = dir.file_name().unwrap().to_string_lossy();
    let key = key.strip_prefix("import-").unwrap();
    let receipt = dir.join(format!("receipt-{key}.json"));
    let kept = fs::read(&receipt).unwrap();
    fs::write(&receipt, "{}").unwrap();
    for _ in 0..2 {
        let err = failure(&refusing(&both));
        assert!(err.contains("refusing to build"), "{err}");
        assert_success(&refusing(&later));
    }
    // Not even the one that could not be used, as that can pass.
    fs::write(&receipt, kept).unwrap();
    let out = refusing(&both);
    assert_success(&out);

    // A new build of the first one leaves the second one where it is.
    fs::write(&receipt, "{}").unwrap();
    let out = run(&fx, &both);
    assert_success(&out);
    let err = stderr(&out);
    assert!(
        err.contains("-first.drv") && !err.contains("-second.drv"),
        "{err}"
    );
    assert!(dir.exists());
    assert_success(&refusing(&later));
}

#[test]
fn nothing_is_built_when_builds_are_off() {
    let Some(fx) = fixture() else { return };
    fs::write(fx.config.join("nix.conf"), "").unwrap();
    for args in [
        &["build", "--dry-run", ".#one"][..],
        &["build", "--no-build", ".#one"],
        &["build", "--dry-run", "--all"],
    ] {
        let err = failure(&run(&fx, args));
        assert!(err.contains("refusing to build '"), "{args:?}: {err}");
        assert!(err.contains("which evaluation reads"), "{args:?}: {err}");
        assert!(!err.contains(BUILT), "{args:?}: {err}");
    }
    fs::write(fx.config.join("nix.conf"), "max-jobs = 0\n").unwrap();
    for args in [&["eval", ".#one.name"][..], &["ls"]] {
        let out = run(&fx, args);
        assert!(!stderr(&out).contains(BUILT), "{args:?}: {}", stderr(&out));
    }
}

/// With Nix's message, whoever turns it off. A flake can't turn it on again.
#[test]
fn the_option_turns_it_off() {
    let Some(fx) = fixture() else { return };
    let off = ["--option", "allow-import-from-derivation", "false"];
    for args in [
        &["eval", ".#one.name"][..],
        &["build", ".#one"],
        &["build", ".#one", ".#two"],
    ] {
        let out = fx.shim().args(off).args(args).output().unwrap();
        let err = failure(&out);
        assert!(err.contains(DISABLED), "{args:?}: {err}");
    }
    let conf = fx.config.join("nix.conf");
    for value in ["true", "false"] {
        let to = format!("{{\n  nixConfig.allow-import-from-derivation = {value};\n  outputs");
        let text = fs::read_to_string(fx.flake.join("flake.nix")).unwrap();
        edit(&fx, "{\n  outputs", &to);
        for config in ["true", "false"] {
            fs::write(&conf, format!("allow-import-from-derivation = {config}\n")).unwrap();
            let out = run(&fx, &["eval", ".#one.name"]);
            if (value, config) == ("true", "true") {
                assert_success(&out);
                assert!(!stderr(&out).contains("ignor"), "{}", stderr(&out));
            } else {
                assert!(failure(&out).contains(DISABLED), "{value} {config}");
            }
        }
        fs::write(fx.flake.join("flake.nix"), text).unwrap();
    }
}

#[test]
fn a_builder_that_fails_runs_once_and_no_code_can_hide_it() {
    let Some(fx) = fixture() else { return };
    let bad = "one two;\n        bad = mk \"bad-${import (make \"broken-1\" \"exit 1\")}\" { };";
    edit(&fx, "one two;", bad);
    let err = failure(&run(&fx, &["build", ".#bad", ".#one"]));
    assert!(err.contains("which evaluation reads"), "{err}");
    let apply = "x: (builtins.tryEval x).success";
    let err = failure(&run(&fx, &["eval", ".#bad.name", "--apply", apply]));
    assert!(err.contains("-broken-1.drv"), "{err}");
    // Listing packages evaluates again after an error.
    let err = failure(&run(&fx, &["build", "--all"]));
    assert_eq!(err.matches(BUILT).count(), 1, "{err}");
}

/// Without a sandbox nothing is built, whoever asks.
#[cfg(target_os = "linux")]
#[test]
fn no_sandbox_means_no_build() {
    let Some(fx) = fixture() else { return };
    for args in [
        &["eval", ".#one.name"][..],
        &["build", ".#one"],
        &["env", "--json", ".#one"],
    ] {
        let mut command = fx.command("/usr/bin/bwrap");
        command
            .args([
                "--dev-bind",
                "/",
                "/",
                "--ro-bind",
                "/dev/null",
                "/usr/bin/bwrap",
            ])
            .arg(env!("CARGO_BIN_EXE_jdix"))
            .args(args);
        let err = failure(&command.output().unwrap());
        assert!(
            err.contains("the build sandbox is unavailable"),
            "{args:?}: {err}"
        );
        assert!(!err.contains(BUILT), "{args:?}: {err}");
    }
}

/// A shell whose name is read from what is built, and a stand-in for its Bash.
fn shell(fx: &Fixture) {
    edit(
        fx,
        "      fail = mk",
        r#"      bash = mk "bash-${hello.name}" { inherit sh; };
      bashenv = mk "bashenv-${hello.name}" { shell = "${bash}/bin/bash"; };
      shellOf = generated: derivation {
        name = "dev-${import generated}";
        inherit system;
        stdenv = bashenv;
        builder = "${bash}/bin/bash";
      };
      dev = shellOf generated;
      netdev = shellOf fetched;
      fetched = derivation {
        name = "fetched-1";
        inherit system stdenv;
        builder = "${sh}/bin/sh";
        args = [ "-c" "echo '\"net\"' > $out" ];
        outputHashMode = "flat";
        outputHash = "@HASH@";
      };
      fail = mk"#,
    );
    edit(fx, "@HASH@", &crate::inputs::sri(b"\"net\"\n"));
    edit(
        fx,
        "inherit hello fail ",
        "inherit hello fail bash bashenv dev netdev ",
    );
    let (sh, bash) = (fx.out_path("sh"), fx.out_path("bash"));
    let script = format!(
        "#!{sh}/bin/sh\nprintf 'mise-dev-env-v1\\0x\\0NAME\\0%s\\0x\\0NIX_STORE\\0/nix/store\\0end\\0' \"$name\"\n"
    );
    let bin = Node::Dir(vec![("bash", Node::File(script.into_bytes(), true))]);
    let tree = Node::Dir(vec![("bin", bin)]);
    publish_with(&fx.cache, &bash, &[&sh], &tree, &fx.trusted, KEY_NAME);
    fx.publish("bashenv", &Node::Dir(vec![]), &fx.trusted);
}

/// `jdix env` and an `.envrc` may build before the project is trusted, as for any
/// other input of the shell. A builder with network access waits for the trust.
#[cfg(target_os = "linux")]
#[test]
fn before_trust_only_builders_without_network_start() {
    const REFUSAL: &str = "not starting builders that need network access:";
    let Some(fx) = fixture() else { return };
    shell(&fx);
    let env = |attr: &str, envrc: bool| -> std::process::Command {
        let mut command = fx.jdix();
        if envrc {
            command.env("DIRENV_IN_ENVRC", "1");
        }
        command.args(["env", "--json", attr]);
        command
    };
    for envrc in [false, true] {
        let err = failure(&env(".#netdev", envrc).output().unwrap());
        assert!(
            err.contains(REFUSAL) && err.contains("-fetched-1.drv"),
            "{err}"
        );
        assert!(!err.contains("(with network access)"), "{err}");
        assert!(builds(&fx).iter().all(|dir| !dir.join("finished").exists()));
    }
    for (envrc, first) in [(true, true), (false, false)] {
        let out = env(".#dev", envrc).output().unwrap();
        assert_success(&out);
        assert!(
            stdout(&out).contains("dev-first-hello-"),
            "{}",
            stdout(&out)
        );
        assert_eq!(
            stderr(&out).contains("-generated-1.drv"),
            first,
            "{}",
            stderr(&out)
        );
    }
    // The same rule as for a package that is built in an .envrc.
    let build = |attr: &str| {
        let mut command = fx.jdix();
        command.env("DIRENV_IN_ENVRC", "1").args(["build", attr]);
        failure(&command.output().unwrap())
    };
    assert!(build(".#netdev").contains(REFUSAL));

    // With the trust it starts, unless this host lacks what it needs.
    assert_success(&run(&fx, &["trust"]));
    let out = env(".#netdev", true).output().unwrap();
    let err = stderr(&out);
    assert!(!err.contains(REFUSAL), "{err}");
    if !err.contains("jdix needs") {
        assert_success(&out);
        assert!(stdout(&out).contains("dev-net"), "{}", stdout(&out));
    }

    // Ignored: as its ordinary builds, which `env` and `build` still do.
    let fx = fixture().unwrap();
    shell(&fx);
    assert_success(&run(&fx, &["trust", "--ignore"]));
    let env = |attr| run(&fx, &["env", "--json", attr]);
    assert_success(&env(".#dev"));
    let err = failure(&env(".#netdev"));
    assert!(err.contains(REFUSAL), "{err}");
}

/// Sets `id` to something else each time that it runs. It is long, so that the names it
/// is in leave room for the prefix of a test.
#[cfg(target_os = "linux")]
const NEW_ID: &str = "read -r id < /proc/sys/kernel/random/uuid";
#[cfg(target_os = "macos")]
const NEW_ID: &str = "id=$$-0123456789abcdef0123456789abcdef";

/// `a` and `b` are named after `random`, whose builder never makes the same bytes
/// twice, and have it as an input too. `more` are attributes of `random`.
fn unreproducible(fx: &Fixture, more: &str) {
    let text = r#"      random = derivation {
        name = "random-1";
        inherit system stdenv;
        builder = "${sh}/bin/sh";
        args = [ "-c" "@NEW_ID@; echo \"\\\"$id\\\"\" > $out" ];
        @MORE@
      };
      uses = name: derivation {
        name = "uses-${name}-${import random}";
        inherit system stdenv random;
        builder = "${sh}/bin/sh";
        args = [ "-c" "read -r id < $random; echo $id > $out" ];
      };
      a = uses "a";
      b = uses "b";
      one = mk"#;
    let text = text.replace("@NEW_ID@", NEW_ID).replace("@MORE@", more);
    edit(fx, "      one = mk", &text);
    edit(fx, "sh stdenv one", "sh stdenv a b one");
}

/// The build uses the very output that evaluation read, also in another process:
/// a second run of this builder makes other bytes.
#[test]
fn a_build_uses_the_output_that_evaluation_read() {
    let Some(fx) = fixture() else { return };
    unreproducible(&fx, "");
    let mut read = Vec::new();
    // Built for evaluation in the same process, and then in an earlier one.
    for name in ["a", "b"] {
        let out = run(&fx, &["build", &format!(".#{name}")]);
        assert_success(&out);
        let err = stderr(&out);
        let made = if name == "a" { 1 } else { 0 };
        assert_eq!(err.matches("-random-1.drv").count(), made, "{err}");
        let id = fs::read_to_string(stdout(&out).trim()).unwrap();
        let eval = run(&fx, &["eval", "--raw", &format!(".#{name}.name")]);
        assert_success(&eval);
        let id = id.trim().replace('"', "");
        assert_eq!(stdout(&eval).trim(), format!("uses-{name}-{id}"));
        read.push(id);
    }
    assert_eq!(read[0], read[1]);
    // Its receipt restores without the directory of the evaluation.
    let out = run(&fx, &["build", ".#b"]);
    assert_success(&out);
    assert!(!stderr(&out).contains("will be built"), "{}", stderr(&out));
}

/// So does one of a remote flake, for which no earlier builds are known, also if
/// that output needs a download. It is downloaded once.
#[cfg(target_os = "linux")]
#[test]
fn a_build_of_a_remote_flake_uses_the_output_that_evaluation_read() {
    let Some(fx) = fixture() else { return };
    let download = r#"dl = derivation {
          name = "dl-1";
          inherit system;
          builder = "/bin/sh";
          __structuredAttrs = true;
          urls = [ "https://src.example/dl" ];
          outputHashMode = "flat";
          outputHash = "@HASH@";
        };"#;
    unreproducible(&fx, &download.replace("@HASH@", &crate::inputs::sri(b"dl")));
    let flake = fs::read_to_string(fx.flake.join("flake.nix")).unwrap();
    let archive = crate::inputs::archive(&[("flake.nix", &flake)]);
    let ca = fx.base.join("ca.pem");
    let hosts = ["flakes.example", "src.example"];
    let files = [
        ("/f.tar.gz".to_owned(), archive),
        ("/dl".to_owned(), b"dl".to_vec()),
    ];
    let (proxy, requests) = crate::inputs::serve_as(&hosts, files.into(), &ca);
    for name in ["a", "b"] {
        let mut jdix = fx.jdix();
        jdix.env("SSL_CERT_FILE", &ca).env("https_proxy", &proxy);
        let url = format!("https://flakes.example/f.tar.gz#{name}");
        assert_success(&jdix.args(["build", &url]).output().unwrap());
    }
    nothing_saved(&fx);
    let requests = requests.lock().unwrap();
    let downloads = requests.iter().filter(|url| url.ends_with("/dl"));
    assert_eq!(downloads.count(), 1, "{requests:?}");
}

/// A development shell has the output that evaluation read, too.
#[cfg(target_os = "linux")]
#[test]
fn a_shell_uses_the_output_that_evaluation_read() {
    let Some(fx) = fixture() else { return };
    shell(&fx);
    edit(
        &fx,
        "      dev = shellOf generated;",
        r#"      random = make "random-1" "read -r id < /proc/sys/kernel/random/uuid; echo \"\\\"$id\\\"\" > $out";
      dev = shellOf random;"#,
    );
    edit(
        &fx,
        "        stdenv = bashenv;",
        "        stdenv = bashenv;\n        inherit random;",
    );
    let out = run(&fx, &["env", "--json", ".#dev"]);
    assert_success(&out);
    let err = stderr(&out);
    assert_eq!(err.matches("-random-1.drv").count(), 1, "{err}");
    let name = run(&fx, &["eval", "--raw", ".#dev.name"]);
    assert_success(&name);
    assert!(stdout(&out).contains(&stdout(&name)), "{}", stdout(&out));
}

/// Commands that only look at a project start builders without network access at
/// once. One with network access, and what it needs, waits for the trust.
#[test]
fn commands_that_only_look_need_trust_for_network_access() {
    const REFUSAL: &str = "not starting builders that need network access:";
    // As flake.nix has it, by the name of the output that evaluation reads.
    let project = |read: &str| {
        let fx = fixture().unwrap();
        shell(&fx);
        // `jdix ls` evaluates all that is listed.
        edit(&fx, "bash bashenv dev netdev ", "");
        // Its input is built here too, and must not be before the answer.
        edit(
            &fx,
            "args = [ \"-c\" \"echo '\\\"net\\\"' > $out\" ];",
            "args = [ \"-c\" \"echo '\\\"net\\\"' > $out\" ];\n        input = make \"input-1\" \"echo > $out\";",
        );
        let name = match read {
            "fetched" => "looked-net",
            _ => "looked-first-${hello.name}",
        };
        // The same derivation, whose path takes no build to find out.
        let looked = format!(
            "      looked = mk \"looked-${{import {read}}}\" {{ }};\n      expected = mk \"{name}\" {{ }};\n      one = mk"
        );
        edit(&fx, "      one = mk", &looked);
        edit(&fx, "sh stdenv one", "sh stdenv looked expected one");
        let checks = "      checks.${system}.looked = looked;\n      number = 42;";
        edit(&fx, "      number = 42;", checks);
        fx.publish("expected", &hello_tree(), &fx.trusted);
        fx
    };
    if crate::sandbox_shell().is_none() {
        return;
    }
    // Whether it is a Nix-compatible command, and its arguments.
    let commands: [(bool, &[&str]); 8] = [
        (false, &["eval", "--raw", ".#looked.name"]),
        (false, &["eval", ".#looked", "--apply", "x: x.name"]),
        (false, &["ls"]),
        (false, &["ls", "--json"]),
        (false, &["store", "info", ".#looked"]),
        (true, &["eval", "--raw", ".#looked.name"]),
        (true, &["flake", "show"]),
        (true, &["path-info", ".#looked"]),
    ];
    let start = |fx: &Fixture, (nix, args): (bool, &[&str])| {
        let mut command = if nix { fx.shim() } else { fx.jdix() };
        command.args(args).output().unwrap()
    };
    // Path information is only there for what is in the store, which comes after
    // the evaluation.
    let evaluated = |command: (bool, &[&str]), out: &Output| {
        if !stderr(out).contains("-looked-") || !stderr(out).contains("is not valid") {
            assert_success(out);
        }
        // One derivation or several.
        let said = stderr(out);
        assert!(said.contains(" will be built:"), "{command:?}: {said}");
    };
    for command in commands {
        // Without network access.
        let fx = project("generated");
        evaluated(command, &start(&fx, command));

        let fx = project("fetched");
        let root = fx.flake.canonicalize().unwrap();
        let refused = |out: &Output, how: &str| {
            let err = failure(out);
            assert!(
                err.contains(REFUSAL) && err.contains("-fetched-1.drv") && err.contains(how),
                "{command:?}: {err}"
            );
            assert!(!err.contains(" will be built:"), "{command:?}: {err}");
            for dir in builds(&fx) {
                let started = fs::read_dir(dir.join("builds")).unwrap().count();
                assert_eq!(started, 0, "{command:?}");
            }
        };
        let out = start(&fx, command);
        let trust = format!("jdix trust {}", root.display());
        refused(&out, &trust);
        assert_success(&run(&fx, &["trust", "--ignore"]));
        refused(&start(&fx, command), "ignore");

        assert_success(&run(&fx, &["trust"]));
        let out = start(&fx, command);
        let err = stderr(&out);
        assert!(!err.contains(REFUSAL), "{command:?}: {err}");
        if !err.contains("jdix needs") {
            evaluated(command, &out);
            assert!(err.contains("(with network access)"), "{command:?}: {err}");
        }
    }
    // A command that builds or runs what it names needs no answer, as before.
    for args in [
        &["build", ".#looked"][..],
        &["x", ".#looked", "--", "hello"],
        &["run", ".#looked"],
        &["check"],
    ] {
        let fx = project("fetched");
        let err = stderr(&run(&fx, args));
        assert!(!err.contains(REFUSAL), "{args:?}: {err}");
    }
}

/// `jdix trust --show hook` and `--allow hook` build the inputs of the shell without
/// the trust, as jdix 1.5 did. What evaluation reads needs it.
#[cfg(target_os = "linux")]
#[test]
fn a_review_of_a_hook_needs_trust_only_for_what_evaluation_reads() {
    const REFUSAL: &str = "not starting builders that need network access:";
    if crate::sandbox_shell().is_none() {
        return;
    }
    let project = |default: &str| {
        let fx = fixture().unwrap();
        shell(&fx);
        let shells =
            format!("      devShells.${{system}}.default = {default};\n      number = 42;");
        edit(&fx, "      number = 42;", &shells);
        // The same shell, but it has the output as an input only.
        edit(
            &fx,
            "      netdev = ",
            r#"      plain = derivation {
        name = "dev-plain";
        inherit system fetched;
        stdenv = bashenv;
        builder = "${bash}/bin/bash";
      };
      netdev = "#,
        );
        fx
    };
    let pinned = format!(
        "hook:.#devShells.{}.default=sha256:{}",
        system(),
        "a".repeat(64)
    );
    // Without a terminal, a grant needs the hash. That it is wrong comes later.
    for (kind, hook) in [("--show", "hook"), ("--allow", &pinned)] {
        let review = |fx: &Fixture| stderr(&run(fx, &["trust", kind, hook]));
        let err = review(&project("plain"));
        assert!(!err.contains(REFUSAL), "{kind}: {err}");
        if !err.contains("jdix needs") {
            assert!(err.contains("(with network access)"), "{kind}: {err}");
        }
        let fx = project("netdev");
        let err = review(&fx);
        assert!(err.contains(REFUSAL), "{kind}: {err}");
        assert!(!err.contains(BUILT), "{kind}: {err}");
        assert_success(&run(&fx, &["trust"]));
        let err = review(&fx);
        assert!(!err.contains(REFUSAL), "{kind}: {err}");
    }
}

/// Every reference to a local project names a command that trusts it. A flake from
/// elsewhere can't be trusted, so its message promises no such thing.
#[test]
fn only_a_local_project_is_told_to_trust_itself() {
    const REFUSAL: &str = "not starting builders that need network access:";
    if crate::sandbox_shell().is_none() {
        return;
    }
    let project = || {
        let fx = fixture().unwrap();
        shell(&fx);
        fx
    };
    // Each has its own project: what was built once is read again without a builder.
    for (git, scheme) in [
        (false, "path:"),
        (false, ""),
        (true, "path:"),
        (true, ""),
        (true, "git+file://"),
    ] {
        let fx = project();
        if git {
            for args in [["init", "-q"], ["add", "."]] {
                let mut command = fx.command("git");
                let out = command.arg("-C").arg(&fx.flake).args(args).output();
                assert_success(&out.unwrap());
            }
        }
        let dir = fx.flake.canonicalize().unwrap();
        let reference = format!("{scheme}{}", dir.display());
        // It gets as far as a builder that this host may have no network for.
        let started = || {
            let mut command = fx.jdix();
            command.current_dir(&fx.base);
            let args = ["eval", "--raw", &format!("{reference}#netdev.name")];
            let out = command.args(args).output().unwrap();
            (!stderr(&out).contains(REFUSAL), stderr(&out))
        };
        let (starts, err) = started();
        assert!(!starts, "{git}, {reference}: {err}");
        let mut lines = err.lines().map(str::trim);
        let line = lines.find(|line| line.starts_with("jdix trust "));
        let line = line.unwrap_or_else(|| panic!("{git}, {reference}: {err}"));
        assert_success(&crate::trust::strict::printed(
            &|program| fx.command(program),
            line,
        ));
        let (starts, err) = started();
        assert!(starts, "{git}, {reference}: {err}");
    }

    let fx = project();
    let flake = fs::read_to_string(fx.flake.join("flake.nix")).unwrap();
    // The proxy here has a password, which no builder may get.
    let own = "outputHashMode = \"flat\";\n        https_proxy = \"\";";
    let flake = flake.replace("outputHashMode = \"flat\";", own);
    let archive = crate::inputs::archive(&[("flake.nix", &flake)]);
    let ca = fx.base.join("ca.pem");
    let files = [("/f.tar.gz".to_owned(), archive)];
    let (proxy, _requests) = crate::inputs::serve_as(&["flakes.example"], files.into(), &ca);
    let mut jdix = fx.jdix();
    jdix.env("SSL_CERT_FILE", &ca).env("https_proxy", &proxy);
    let url = "https://flakes.example/f.tar.gz#netdev.name";
    let err = failure(&jdix.args(["eval", "--raw", url]).output().unwrap());
    let copy = "it can't be trusted. To use it anyway, get a local copy";
    assert!(err.contains(REFUSAL) && err.contains(copy), "{err}");
    assert!(!err.contains("If you trust its code"), "{err}");
}

/// A command that evaluated and is still going to build has a shared lock on what
/// evaluation read. Another one that can't use that builds beside it.
#[test]
fn a_new_build_leaves_what_another_command_still_needs() {
    let Some(fx) = fixture() else { return };
    let eval = || {
        let out = run(&fx, &["eval", "--raw", ".#one.name"]);
        assert_success(&out);
        assert!(stderr(&out).contains(BUILT), "{}", stderr(&out));
    };
    eval();
    let [dir] = &builds(&fx)[..] else { panic!() };
    let forget = |dir: &Path| {
        let entries = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path());
        let name = |path: &PathBuf| path.file_name().unwrap().to_string_lossy().into_owned();
        let receipts: Vec<_> = entries
            .filter(|path| name(path).starts_with("receipt-"))
            .collect();
        assert!(!receipts.is_empty());
        for path in receipts {
            fs::remove_file(path).unwrap();
        }
    };
    forget(dir);
    let marker = dir.join("marker");
    fs::write(&marker, "").unwrap();
    let lock = jdix_core::FileLock::shared(fs::File::open(dir).unwrap()).unwrap();
    eval();
    assert!(marker.exists());
    let both = builds(&fx);
    assert_eq!(both.len(), 2, "{both:?}");
    // What the second one built is found again.
    let out = run(&fx, &["eval", "--raw", ".#one.name"]);
    assert_success(&out);
    assert!(!stderr(&out).contains(BUILT), "{}", stderr(&out));

    drop(lock);
    forget(both.iter().find(|path| *path != dir).unwrap());
    eval();
    assert!(!marker.exists());
}

/// Free space is measured in the root. What is elsewhere goes only by its age.
#[cfg(debug_assertions)]
#[test]
fn low_space_deletes_only_builds_on_the_same_file_system() {
    let Some(fx) = fixture() else { return };
    fx.publish("hello", &hello_tree(), &fx.trusted);
    let mut hello = fx.jdix();
    let hello = crate::sharing::collecting(&mut hello).args(["build", ".#hello"]);
    let config = hello.get_envs().find(|(name, _)| *name == "NIX_CONFIG");
    let config = config.unwrap().1.unwrap().to_str().unwrap();
    let config = format!("{config}\nmin-free = {}\n", 1_u64 << 60);
    assert_success(&hello.env("NIX_CONFIG", config).output().unwrap());
    assert_success(&run(&fx, &["eval", "--raw", ".#one.name"]));
    hello.env("JDIX_TEST_CROSS_DEVICES", "1");
    assert_success(&hello.output().unwrap());
    assert_eq!(builds(&fx).len(), 1);
    hello.env_remove("JDIX_TEST_CROSS_DEVICES");
    assert_success(&hello.output().unwrap());
    assert_eq!(builds(&fx).len(), 0);
}

/// A command that is killed while it deletes an old directory leaves nothing in the way,
/// and a collection deletes the rest.
#[cfg(debug_assertions)]
#[test]
fn a_killed_deletion_leaves_nothing_in_the_way() {
    killed_deletion(false);
}

#[cfg(debug_assertions)]
#[test]
fn a_killed_deletion_beside_another_file_system_does_not_either() {
    killed_deletion(true);
}

/// With `crosses`, `local` is on a file system of its own.
#[cfg(debug_assertions)]
fn killed_deletion(crosses: bool) {
    let Some(fx) = fixture() else { return };
    let eval = ["eval", "--raw", ".#one.name"];
    assert_success(&run(&fx, &eval));
    let [dir] = &builds(&fx)[..] else { panic!() };
    let forget = || {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy();
            if name.starts_with("receipt-") {
                fs::remove_file(path).unwrap();
            }
        }
    };
    let rests = || {
        let dir = if crosses { "local" } else { "." };
        let entries = fs::read_dir(fx.root.join(dir)).unwrap();
        let names = entries.map(|entry| entry.unwrap().file_name());
        names
            .filter(|name| name.to_string_lossy().starts_with(".gc-removing-import-"))
            .count()
    };
    forget();
    let mut killed = fx.jdix();
    killed.env("JDIX_TEST_SHARE_KILL", "detached an import");
    if crosses {
        killed.env("JDIX_TEST_CROSS_DEVICES", "1");
    }
    let killed = killed.args(eval).output().unwrap();
    assert_eq!(killed.status.code(), None, "{}", stderr(&killed));
    assert_eq!((builds(&fx).len(), rests()), (0, 1));
    assert_success(&run(&fx, &eval));
    assert_eq!(builds(&fx), std::slice::from_ref(dir));

    assert_success(&run(&fx, &["store", "gc"]));
    assert_eq!(rests(), 0);
    // The new one has the same name and stays.
    let out = run(&fx, &eval);
    assert_success(&out);
    assert!(!stderr(&out).contains(BUILT), "{}", stderr(&out));
}

/// What evaluation read goes after 7 unused days, without `store gc`. If it is needed
/// again, it is built again.
#[test]
fn what_evaluation_read_goes_when_nobody_needs_it() {
    let Some(fx) = fixture() else { return };
    fx.publish("hello", &hello_tree(), &fx.trusted);
    // This also looks for old builds the first time.
    let eval = |auto: &str| {
        let mut command = fx.jdix();
        let command = crate::sharing::collecting(&mut command).env("JDIX_AUTO_GC", auto);
        let out = command.args(["build", ".#hello", "-v"]).output().unwrap();
        assert_success(&out);
        stderr(&out)
    };
    eval("true");
    let first = run(&fx, &["eval", "--raw", ".#one.name"]);
    assert_success(&first);
    let [dir] = &builds(&fx)[..] else { panic!() };
    let sign = jdix_store::state_directory(&dir.join("store")).unwrap();
    assert!(sign.is_dir());
    let unused = || {
        let long_ago = std::time::SystemTime::UNIX_EPOCH;
        let notes = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path());
        let notes = notes.filter(|path| path.is_file());
        for path in notes.chain([dir.clone()]) {
            fs::File::open(path)
                .unwrap()
                .set_modified(long_ago)
                .unwrap();
        }
    };
    unused();
    for options in [&["--dry-run"][..], &[]] {
        let out = fx.jdix().args(["store", "gc"]).args(options).output();
        let out = out.unwrap();
        assert_success(&out);
        assert!(!stderr(&out).contains("local build"), "{}", stderr(&out));
    }
    eval("false");
    assert!(dir.exists());
    // A use counts.
    assert_success(&run(&fx, &["eval", "--raw", ".#one.name"]));
    eval("true");
    assert!(dir.exists());
    unused();
    let err = eval("true");
    let said = "auto-gc: deleted 1 old local build, ";
    assert!(err.contains(said) && !dir.exists(), "{err}");

    let again = run(&fx, &["eval", "--raw", ".#one.name"]);
    assert_success(&again);
    assert_eq!(stdout(&again), stdout(&first));
    assert!(stderr(&again).contains(BUILT), "{}", stderr(&again));
}

/// Evaluation reads a fetched source from the cache too, also if its URL is gone.
#[test]
fn a_source_that_evaluation_reads_comes_from_the_cache_first() {
    for no_build in [true, false] {
        let fx = Fixture::new();
        // The hash of `"read"` and a newline.
        edit(
            &fx,
            "      fail = mk",
            r#"      src = derivation {
        name = "${hello.name}-src";
        inherit system;
        builder = "/bin/sh";
        __structuredAttrs = true;
        urls = [ "https://example.invalid/src" ];
        outputHashMode = "flat";
        outputHashAlgo = "sha256";
        outputHash = builtins.hashString "sha256" "\"read\"\n";
      };
      named = mk "named-${import src}" { };
      fail = mk"#,
        );
        edit(&fx, "inherit hello fail;", "inherit hello fail src named;");
        fx.publish(
            "src",
            &Node::File(b"\"read\"\n".to_vec(), false),
            &fx.trusted,
        );
        let mut jdix = fx.jdix();
        jdix.args(["eval", "--raw", ".#named.name"]);
        if no_build {
            fs::write(fx.config.join("nix.conf"), "max-jobs = 0\n").unwrap();
        }
        let out = jdix.output().unwrap();
        assert_success(&out);
        assert_eq!(stdout(&out).trim_end(), "named-read");

        // A cache that fails is asked once, and again only if the source fails too.
        let path = fx.eval_raw(".#src.outPath");
        let narinfo = format!("/{}.narinfo", &path["/nix/store/".len()..][..32]);
        let ca = fx.base.join("ca.pem");
        let text = fs::read(fx.cache.join(&narinfo[1..])).unwrap();
        for (source, asked) in [(true, 1), (false, 2)] {
            fs::remove_dir_all(&fx.root).unwrap();
            let mut files: std::collections::BTreeMap<_, _> = fs::read_dir(fx.cache.join("nar"))
                .unwrap()
                .map(|entry| entry.unwrap())
                .map(|entry| {
                    let name = entry.file_name().into_string().unwrap();
                    (format!("/nar/{name}"), fs::read(entry.path()).unwrap())
                })
                .collect();
            files.insert(narinfo.clone(), [b"once: ", &text[..]].concat());
            if source {
                files.insert("/src".to_owned(), b"\"read\"\n".to_vec());
            }
            let hosts = ["example.invalid", "cache.invalid"];
            let (proxy, requests) = crate::inputs::serve_as(&hosts, files, &ca);
            let public = crate::support::base64(fx.trusted.verifying_key().as_bytes());
            let mut jdix = fx.jdix();
            jdix.env("SSL_CERT_FILE", &ca)
                .env("https_proxy", &proxy)
                .env(
                    "NIX_CONFIG",
                    format!(
                        "substituters = https://cache.invalid\ntrusted-public-keys = {}:{public}",
                        crate::support::KEY_NAME
                    ),
                );
            let out = jdix
                .args(["eval", "--raw", ".#named.name"])
                .output()
                .unwrap();
            assert_success(&out);
            assert_eq!(stdout(&out).trim_end(), "named-read");
            let requests = requests.lock().unwrap();
            let found = requests.iter().filter(|path| **path == narinfo).count();
            assert_eq!(found, asked, "{requests:?}");
        }

        // An entry with other contents than the pinned ones, or without a trusted
        // signature, is not read. The source has to match, too.
        let right = &b"\"read\"\n"[..];
        let untrusted = ed25519_dalek::SigningKey::from_bytes(&crate::UNTRUSTED);
        for (entry, key, source, code) in [
            (&b"1"[..], &fx.trusted, right, 0),
            (b"1", &fx.trusted, b"1", 1),
            (right, &untrusted, right, 0),
        ] {
            fx.publish("src", &Node::File(entry.to_vec(), false), key);
            fs::remove_dir_all(&fx.root).unwrap();
            let files = [("/src".to_owned(), source.to_vec())];
            let (proxy, _) = crate::inputs::serve_as(&["example.invalid"], files.into(), &ca);
            let mut jdix = fx.jdix();
            jdix.env("SSL_CERT_FILE", &ca).env("https_proxy", &proxy);
            let out = jdix
                .args(["eval", "--raw", ".#named.name"])
                .output()
                .unwrap();
            let log = stderr(&out);
            assert_eq!(out.status.code(), Some(code), "{log}");
            assert!(log.contains("-src from the binary cache: "), "{log}");
            assert_eq!(stdout(&out).trim_end(), ["named-read", ""][code as usize]);
        }
    }
}

/// The files of the fixture's cache by the path in a URL, for [crate::inputs::serve_as].
pub(crate) fn cache_files(fx: &Fixture) -> std::collections::BTreeMap<String, Vec<u8>> {
    let mut files = std::collections::BTreeMap::new();
    for dir in ["", "nar/"] {
        for entry in fs::read_dir(fx.cache.join(dir)).unwrap() {
            let entry = entry.unwrap();
            if entry.path().is_file() {
                let name = entry.file_name().into_string().unwrap();
                files.insert(format!("/{dir}{name}"), fs::read(entry.path()).unwrap());
            }
        }
    }
    files
}

/// A fixed output `src` with its own builder, a path in `hello`, that evaluation reads.
fn read_built_source(fx: &Fixture) {
    edit(
        fx,
        "      fail = mk",
        r#"      src = derivation {
        name = "${hello.name}-src";
        inherit system;
        builder = "${hello}/bin/hello";
        outputHashMode = "flat";
        outputHashAlgo = "sha256";
        outputHash = builtins.hashString "sha256" "\"read\"\n";
      };
      named = mk "named-${import src}" { };
      fail = mk"#,
    );
    edit(fx, "inherit hello fail;", "inherit hello fail src named;");
}

/// `jdix eval` of what [read_built_source] adds, with caches that `files` answers for.
fn eval_with_caches(
    fx: &Fixture,
    files: std::collections::BTreeMap<String, Vec<u8>>,
    caches: &str,
) -> (Output, Vec<String>) {
    let ca = fx.base.join("ca.pem");
    let hosts = ["example.invalid", "cache.invalid"];
    let (proxy, requests) = crate::inputs::serve_as(&hosts, files, &ca);
    let public = crate::support::base64(fx.trusted.verifying_key().as_bytes());
    let name = crate::support::KEY_NAME;
    let config = format!("substituters = {caches}\ntrusted-public-keys = {name}:{public}");
    let mut jdix = fx.jdix();
    jdix.env("SSL_CERT_FILE", &ca)
        .env("https_proxy", &proxy)
        .env("NIX_CONFIG", config);
    let out = jdix.args(["eval", "--raw", ".#named.name"]).output();
    let requests = requests.lock().unwrap().clone();
    (out.unwrap(), requests)
}

/// If one cache fails and the next one has a fixed output, there is nothing to warn about.
#[test]
fn a_source_that_another_cache_has_gives_no_warning() {
    let fx = Fixture::new();
    read_built_source(&fx);
    let tree = Node::File(b"\"read\"\n".to_vec(), false);
    fx.publish("src", &tree, &fx.trusted);
    let mut files = cache_files(&fx);
    let path = fx.eval_raw(".#src.outPath");
    let narinfo = format!("/{}.narinfo", &path["/nix/store/".len()..][..32]);
    files.insert(narinfo, b"status: 503".to_vec());
    let caches = format!("https://cache.invalid file://{}", fx.cache.display());
    let (out, _) = eval_with_caches(&fx, files, &caches);
    assert_success(&out);
    assert_eq!(stdout(&out).trim_end(), "named-read");
    let log = stderr(&out);
    assert!(!log.contains("from the binary cache: "), "{log}");
}

/// If its entry can't be used and its source can't be planned either, the error says both.
#[test]
fn a_source_that_cannot_be_planned_either_names_both_reasons() {
    let fx = Fixture::new();
    read_built_source(&fx);
    fx.publish("hello", &hello_tree(), &fx.trusted);
    let tree = Node::File(b"\"read\"\n".to_vec(), false);
    let untrusted = ed25519_dalek::SigningKey::from_bytes(&crate::UNTRUSTED);
    fx.publish("src", &tree, &untrusted);
    let mut files = cache_files(&fx);
    let path = fx.eval_raw(".#hello.outPath");
    let narinfo = format!("/{}.narinfo", &path["/nix/store/".len()..][..32]);
    files.insert(narinfo, b"status: 503".to_vec());
    let (out, _) = eval_with_caches(&fx, files, "https://cache.invalid");
    let log = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{log}");
    let warned = log.matches("-src from the binary cache: ").count();
    assert_eq!(warned, 1, "{log}");
    let (source, cache) = log
        .split_once("the binary cache can't be used either: ")
        .unwrap_or_else(|| panic!("{log}"));
    assert!(source.contains("503"), "{log}");
    assert!(cache.contains("signature"), "{log}");
}

/// As for a build, whatever the root of the output is. Nothing else has it here.
#[test]
fn a_cached_source_is_read_whatever_its_root_is() {
    let file = |executable| Node::File(b"\"read\"\n".to_vec(), executable);
    let directory = || Node::Dir(vec![("default.nix", file(false))]);
    for tree in [file(false), file(true), directory()] {
        let fx = Fixture::new();
        read_built_source(&fx);
        let nar = crate::support::nar(&tree);
        let hash = crate::support::nix32(&<sha2::Sha256 as sha2::Digest>::digest(nar));
        edit(&fx, r#""flat""#, r#""recursive""#);
        let flat = r#"builtins.hashString "sha256" "\"read\"\n""#;
        edit(&fx, flat, &format!("\"{hash}\""));
        fx.publish("src", &tree, &fx.trusted);
        for _ in 0..2 {
            let out = run(&fx, &["eval", "--offline", "--raw", ".#named.name"]);
            assert_success(&out);
            assert_eq!(stdout(&out).trim_end(), "named-read");
            assert!(!stderr(&out).contains("from the binary cache: "));
        }
    }
}

/// As [read_built_source], but `src` is a download.
fn read_downloaded_source(fx: &Fixture) {
    read_built_source(fx);
    edit(
        fx,
        r#"builder = "${hello}/bin/hello";"#,
        r#"builder = "/bin/sh"; __structuredAttrs = true; urls = [ "https://example.invalid/src" ];"#,
    );
}

fn narinfo(fx: &Fixture, name: &str) -> String {
    let path = fx.eval_raw(&format!(".#{name}.outPath"));
    format!("/{}.narinfo", &path["/nix/store/".len()..][..32])
}

const READ: &[u8] = b"\"read\"\n";

/// A fixed output has no references. If the caches fail for one that a wrong entry names,
/// that says nothing about the source.
#[test]
fn a_reference_that_cannot_be_fetched_leaves_the_source() {
    let fx = Fixture::new();
    read_downloaded_source(&fx);
    let paths = ["src", "hello"].map(|name| fx.eval_raw(&format!(".#{name}.outPath")));
    let tree = Node::File(READ.to_vec(), false);
    let name = crate::support::KEY_NAME;
    let references = [paths[1].as_str()];
    crate::support::publish_with(&fx.cache, &paths[0], &references, &tree, &fx.trusted, name);
    let mut files = cache_files(&fx);
    files.insert(narinfo(&fx, "hello"), b"status: 503".to_vec());
    files.insert("/src".to_owned(), READ.to_vec());
    let (out, requests) = eval_with_caches(&fx, files, "https://cache.invalid");
    let log = stderr(&out);
    assert_success(&out);
    assert_eq!(stdout(&out).trim_end(), "named-read");
    assert!(requests.contains(&narinfo(&fx, "hello")), "{requests:?}");
    let warned = log.matches("-src from the binary cache: ").count();
    assert_eq!(warned, 1, "{log}");
}

/// If the source fails and what the cache then has can't be used, the error says both.
#[test]
fn a_cache_that_fails_after_the_source_does_not_hide_it() {
    // The contents are not the pinned ones, or not there at all.
    for complete in [true, false] {
        let fx = Fixture::new();
        read_downloaded_source(&fx);
        fx.publish("src", &Node::File(b"1".to_vec(), false), &fx.trusted);
        let mut files = cache_files(&fx);
        if !complete {
            files.retain(|path, _| !path.starts_with("/nar/"));
        }
        let text = files.get_mut(&narinfo(&fx, "src")).unwrap();
        *text = [b"once: ", &text[..]].concat();
        let (out, _) = eval_with_caches(&fx, files, "https://cache.invalid");
        let log = stderr(&out);
        assert_eq!(out.status.code(), Some(1), "{log}");
        let error = log.split_once("error: ").unwrap().1;
        let parts = error.split_once("the binary cache can't be used either: ");
        let (source, cache) = parts.unwrap_or_else(|| panic!("{log}"));
        assert!(source.contains("https://example.invalid/src"), "{log}");
        assert_eq!(cache.contains("hash mismatch"), complete, "{log}");
    }
}

/// If the metadata already shows that the cache has something else, its archive is not asked
/// for. The warning and the error are the same as for one that was downloaded.
#[test]
fn a_source_with_another_archive_in_the_cache_is_downloaded() {
    for source in [true, false] {
        let fx = Fixture::new();
        read_downloaded_source(&fx);
        let tree = |body: &[u8]| Node::File(body.to_vec(), true);
        let nar = crate::support::nar(&tree(READ));
        let hash = crate::support::nix32(&<sha2::Sha256 as sha2::Digest>::digest(nar));
        edit(&fx, r#""flat""#, r#""recursive"; executable = true"#);
        let flat = r#"builtins.hashString "sha256" "\"read\"\n""#;
        edit(&fx, flat, &format!("\"{hash}\""));
        fx.publish("src", &tree(b"1"), &fx.trusted);
        let mut files = cache_files(&fx);
        if source {
            files.insert("/src".to_owned(), READ.to_vec());
        }
        let (out, requests) = eval_with_caches(&fx, files, "https://cache.invalid");
        let log = stderr(&out);
        assert_eq!(out.status.code(), Some(i32::from(!source)), "{log}");
        assert_eq!(stdout(&out).trim_end(), ["", "named-read"][source as usize]);
        let warned = log.matches("-src from the binary cache: ").count();
        assert_eq!(warned, 1, "{log}");
        assert!(log.contains("but its metadata has sha256-"), "{log}");
        assert!(
            !requests.iter().any(|path| path.starts_with("/nar/")),
            "{requests:?}"
        );
        let error = log.split_once("error: ").map(|(_, error)| error);
        assert_eq!(error.is_some(), !source, "{log}");
        if let Some(error) = error {
            let parts = error.split_once("the binary cache can't be used either: ");
            let (source, cache) = parts.unwrap_or_else(|| panic!("{log}"));
            assert!(source.contains("https://example.invalid/src"), "{log}");
            assert!(cache.contains("but its metadata has sha256-"), "{log}");
        }
    }
}

/// The same if its own builder can't run.
#[test]
fn a_source_that_cannot_be_built_is_named_with_the_cache_entry() {
    for off in [false, true] {
        let fx = Fixture::new();
        read_built_source(&fx);
        fx.publish("hello", &hello_tree(), &fx.trusted);
        fx.publish("src", &Node::File(b"1".to_vec(), false), &fx.trusted);
        if off {
            fs::write(fx.config.join("nix.conf"), "max-jobs = 0\n").unwrap();
        }
        let out = run(&fx, &["eval", "--raw", ".#named.name"]);
        let log = stderr(&out);
        assert_eq!(out.status.code(), Some(1), "{log}");
        let error = log.split_once("error: ").unwrap().1;
        let (source, cache) = error
            .split_once("he binary cache can't be used either: ")
            .unwrap_or_else(|| panic!("{log}"));
        assert!(source.contains("src.drv"), "{log}");
        assert!(cache.contains("hash mismatch"), "{log}");
    }
}

/// What an earlier build of the project downloaded comes before any cache, also after an
/// edit of something else.
#[test]
fn a_source_that_is_here_is_not_looked_for_in_a_cache() {
    let fx = Fixture::new();
    read_downloaded_source(&fx);
    let info = narinfo(&fx, "src");
    let failing = || std::collections::BTreeMap::from([(info.clone(), b"status: 503".to_vec())]);
    let mut files = failing();
    files.insert("/src".to_owned(), READ.to_vec());
    let (out, requests) = eval_with_caches(&fx, files, "https://cache.invalid");
    assert_success(&out);
    assert!(requests.contains(&info), "{requests:?}");
    edit(&fx, "named-${", "again-${");
    let (out, requests) = eval_with_caches(&fx, failing(), "https://cache.invalid");
    assert_success(&out);
    assert_eq!(stdout(&out).trim_end(), "again-read");
    assert!(requests.is_empty(), "{requests:?}");
    let log = stderr(&out);
    assert!(!log.contains("from the binary cache: "), "{log}");
}
