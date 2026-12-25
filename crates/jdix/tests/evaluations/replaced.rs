//! An input that `flake.lock` has from another source than `flake.nix` declares is
//! used, and every command says so once.
use super::*;

/// [Project] with `dep` locked to the repository `other`, and the warning about it.
fn replaced() -> (Project, String) {
    let project = Project::new();
    let base = &project.fx.base;
    let (dep, other) = (base.join("dep"), base.join("other"));
    assert_success(
        &Command::new("cp")
            .arg("-r")
            .args([&dep, &other])
            .output()
            .unwrap(),
    );
    let tag = "{ outputs = { self }: { tag = \"other\"; }; }";
    fs::write(other.join("flake.nix"), tag).unwrap();
    git(base, &other, &["commit", "-qam", "other"]);
    let url = format!("git+file://{}", other.display());
    let out = project.jdix(&["lock", "--override-input", "dep", &url]);
    assert_success(&out);
    project.commit();
    let lock = fs::read_to_string(project.dir.join("flake.lock")).unwrap();
    let lock: serde_json::Value = serde_json::from_str(&lock).unwrap();
    let rev = lock["nodes"]["dep"]["locked"]["rev"].as_str().unwrap();
    let warning = format!(
        "warning: input 'dep' of 'git+file://{}' is locked to '{url}?ref=refs/heads/main&rev={rev}', but declared as 'git+file://{}'",
        project.dir.display(),
        dep.display()
    );
    (project, warning)
}

#[track_caller]
fn says_once(out: &Output, warning: &str) {
    let log = stderr(out);
    let lines = log.lines().filter(|line| *line == warning).count();
    assert_eq!(lines, 1, "{warning}\n{log}");
    assert_eq!(log.matches("is locked to '").count(), 1, "{log}");
    assert!(!stdout(out).contains("is locked to '"), "{}", stdout(out));
}

#[test]
fn every_command_says_once_that_an_input_is_replaced() {
    let (project, warning) = replaced();
    let name = format!(".#packages.{}.default.name", system());
    let all: [&[&str]; 8] = [
        &["build", "--dry-run", "--json"],
        &["build", "--dry-run", "--json", ".#default", ".#revision"],
        &["build", "--all", "--dry-run", "--json"],
        &["eval", "--json", &name],
        &["ls", "--json"],
        &["ls", "--all-systems"],
        &["nix", "build", "--dry-run", "--json"],
        &["nix", "flake", "show", "--json"],
    ];
    let mut before = Vec::new();
    for args in all {
        let out = project.jdix(args);
        assert_success(&out);
        says_once(&out, &warning);
        before.push(stdout(&out));
    }
    // The same source, declared by flake.nix: the same results without a warning.
    let flake = fs::read_to_string(project.dir.join("flake.nix")).unwrap();
    let flake = flake.replace("/dep\"", "/other\"");
    project.write("flake.nix", &flake);
    assert_success(&project.jdix(&["lock"]));
    project.commit();
    for (args, before) in all.iter().zip(before) {
        let out = project.jdix(args);
        assert_success(&out);
        assert!(!stderr(&out).contains("is locked to"), "{}", stderr(&out));
        // One of the packages has the revision of the project itself in its name.
        if !before.contains("rev-") && !args.contains(&"--all") {
            assert_eq!(stdout(&out), before, "{args:?}");
        }
    }
}

#[test]
fn a_saved_or_failed_evaluation_still_says_that_an_input_is_replaced() {
    let (project, warning) = replaced();
    let args = ["-v", "build", "--dry-run", "--json"];
    for saved in [false, true, true] {
        let out = project.jdix(&args);
        says_once(&out, &warning);
        assert_eq!(built(&out), ("other-one".into(), saved));
    }
    // Neither its settings nor its code keeps a flake from being named.
    let flake = fs::read_to_string(project.dir.join("flake.nix")).unwrap();
    let settings = "{ nixConfig = { quiet = true; verbosity = 0; warn-dirty = false; };";
    let aborts = flake.replacen(
        "outputs = { self, dep }: let",
        "outputs = abort \"x\"; o = let",
        1,
    );
    let throws = flake.replacen(
        "mk = system:",
        "mk = system: throw \"x\"; unused = system:",
        1,
    );
    assert!(aborts != flake && throws != flake);
    for text in [
        flake.replacen('{', settings, 1),
        aborts,
        throws,
        flake.replacen("inherit system;", "", 1),
        "{".into(),
    ] {
        project.write("flake.nix", &text);
        for args in [
            &args[..],
            &["build"],
            &["ls"],
            &["env"],
            &["run"],
            &["x", "--", "true"],
        ] {
            // macOS has no development environments and refuses them first.
            if cfg!(target_os = "linux") || !matches!(args[0], "env" | "x") {
                says_once(&project.jdix(args), &warning);
            }
        }
    }
    // An input that cannot be fetched.
    project.write("flake.nix", &flake);
    fs::remove_dir_all(project.fx.base.join("other")).unwrap();
    fs::remove_dir_all(project.fx.base.join("xdg-cache/jdix")).unwrap();
    let out = project.jdix(&args);
    assert_eq!(out.status.code(), Some(1));
    says_once(&out, &warning);
}

/// The user has just named the source.
#[test]
fn an_override_on_the_command_line_is_no_surprise() {
    let (project, warning) = replaced();
    let url = |name: &str| format!("git+file://{}", project.fx.base.join(name).display());
    for name in ["dep", "other"] {
        let args = ["build", "--dry-run", "--override-input", "dep", &url(name)];
        let out = project.jdix(&args);
        assert_success(&out);
        assert!(!stderr(&out).contains("is locked to"), "{}", stderr(&out));
    }
    // It says nothing about the other inputs.
    let flake = project.fx.base.join("outer");
    fs::create_dir(&flake).unwrap();
    let inputs = format!(
        "{{ inputs.dep.url = \"{0}\"; inputs.more.url = \"{0}\"; outputs = i: {{ x = i.dep.tag + i.more.tag; }}; }}",
        url("dep")
    );
    fs::write(flake.join("flake.nix"), inputs).unwrap();
    let jdix = |args: &[&str]| {
        let mut command = project.fx.jdix();
        command.current_dir(&flake).args(args).output().unwrap()
    };
    assert_success(&jdix(&["lock", "--override-input", "dep", &url("other")]));
    let out = jdix(&[
        "eval",
        "--raw",
        ".#x",
        "--override-input",
        "more",
        &url("other"),
    ]);
    assert_success(&out);
    assert_eq!(stdout(&out), "otherother");
    let of = |dir: &std::path::Path| format!(" of 'git+file://{}'", dir.display());
    let warning = warning.replace(
        &of(&project.dir),
        &format!(" of 'path:{}'", flake.display()),
    );
    says_once(&out, &warning);
}

/// A yes to a project covers it whatever it contains, also its lock, but never keeps
/// the warning away. With strict trust, the yes is to the code that runs, so other code
/// from a replaced input needs another one.
#[test]
fn a_yes_never_covers_a_replaced_input_in_silence() {
    let fx = Fixture::cached();
    for (name, tag) in [("dep", "hello"), ("other", "fail"), ("same", "hello")] {
        let dir = fx.base.join(name);
        fs::create_dir(&dir).unwrap();
        let flake = format!("{{ outputs = _: {{ tag = \"{tag}\"; }}; }}");
        fs::write(dir.join("flake.nix"), flake).unwrap();
        git(&fx.base, &dir, &["init", "-q", "-b", "main"]);
        git(&fx.base, &dir, &["add", "-A"]);
        git(&fx.base, &dir, &["commit", "-qm", "init"]);
    }
    let url = |name: &str| format!("git+file://{}", fx.base.join(name).display());
    let file = fx.flake.join("flake.nix");
    let text = fs::read_to_string(&file).unwrap();
    let program = "if dep.tag == \"hello\" then \"${hello}/bin/hello\" else \"${fail}/bin/fail\"";
    let text = text
        .replace("\"${hello}/bin/hello\"", program)
        .replace("{ self }:", "{ self, dep }:")
        .replacen('{', &format!("{{ inputs.dep.url = \"{}\";", url("dep")), 1);
    fs::write(&file, text).unwrap();
    let jdix = |args: &[&str]| fx.jdix().args(args).output().unwrap();
    let run = || jdix(&["run", ".#hello"]);
    let lock_to = |name: &str| {
        assert_success(&jdix(&["lock", "--override-input", "dep", &url(name)]));
        let flake = fx.flake.display();
        format!(
            "warning: input 'dep' of 'path:{flake}' is locked to '{}?",
            url(name)
        )
    };
    assert_success(&jdix(&["lock"]));
    assert_success(&jdix(&["trust", "--allow", "project"]));
    let out = run();
    assert_success(&out);
    assert_eq!(stderr(&out), "");
    let warning = lock_to("other");
    let out = run();
    assert_eq!(
        stderr(&out).matches(&warning).count(),
        1,
        "{}",
        stderr(&out)
    );
    assert!(stderr(&out).contains("failing"), "{}", stderr(&out));

    fs::create_dir_all(fx.config.join("jdix")).unwrap();
    fs::write(fx.config.join("jdix/config.toml"), "strict-trust = true\n").unwrap();
    assert_success(&jdix(&["update", "dep"]));
    let refused = |out: &Output| {
        let log = stderr(out);
        assert!(log.contains("strict trust is on"), "{log}");
        let line = log.lines().last().unwrap().trim();
        let words = line.strip_prefix("jdix trust ").unwrap().split(' ');
        words.map(str::to_owned).collect::<Vec<_>>()
    };
    let allow = refused(&run());
    let args: Vec<_> = ["trust"]
        .into_iter()
        .chain(allow.iter().map(|arg| &**arg))
        .collect();
    assert_success(&jdix(&args));
    assert_success(&run());
    // The same program from another source: allowed, and named.
    let warning = lock_to("same");
    let out = run();
    assert_success(&out);
    assert_eq!(
        stderr(&out).matches(&warning).count(),
        1,
        "{}",
        stderr(&out)
    );
    // Another program.
    let warning = lock_to("other");
    let out = run();
    assert_eq!(
        stderr(&out).matches(&warning).count(),
        1,
        "{}",
        stderr(&out)
    );
    assert_ne!(refused(&out), allow);
}

/// Every line, however many there are, then their number.
#[test]
fn all_replaced_inputs_of_all_flakes_are_named() {
    let (project, _) = replaced();
    let base = &project.fx.base;
    let url = |name: &str| format!("git+file://{}", base.join(name).display());
    let flake = |name: &str, count: usize| {
        let dir = base.join(name);
        fs::create_dir(&dir).unwrap();
        let inputs: String = (0..count)
            .map(|n| format!("inputs.i{n:02}.url = \"{}\"; ", url("dep")))
            .collect();
        let text = format!(
            "{{ {inputs} outputs = _: {{ packages.{sys}.default = derivation {{ name = \"{name}\"; system = \"{sys}\"; builder = \"/never\"; }}; }}; }}",
            sys = system()
        );
        fs::write(dir.join("flake.nix"), text).unwrap();
        let mut command = project.fx.jdix();
        command.current_dir(&dir).arg("lock");
        for n in 0..count {
            command.args(["--override-input", &format!("i{n:02}"), &url("other")]);
        }
        assert_success(&command.output().unwrap());
        format!("path:{}", dir.display())
    };
    let (many, two) = (flake("many", 30), flake("two", 2));
    let out = project.jdix(&["build", "--dry-run", &many, &two]);
    assert_success(&out);
    let log = stderr(&out);
    for (flake, count) in [(&many, 30), (&two, 2)] {
        for n in 0..count {
            let start = format!("warning: input 'i{n:02}' of '{flake}' is locked to '");
            assert_eq!(log.matches(&start).count(), 1, "{start}\n{log}");
        }
        let total = format!(
            "warning: {count} inputs of '{flake}' are locked to other sources than declared"
        );
        assert_eq!(
            log.lines().filter(|line| *line == total).count(),
            1,
            "{log}"
        );
    }
}

/// `jdix mcp` runs commands with `-q`, which is not the user's choice.
#[test]
fn mcp_answers_name_replaced_inputs_beside_the_output() {
    use std::io::Write;
    let (project, warning) = replaced();
    let warning = warning.strip_prefix("warning: ").unwrap();
    let call = |name: &str, arguments: serde_json::Value| {
        let mut command = project.command(&["mcp"]);
        command.stdin(std::process::Stdio::piped());
        command.stdout(std::process::Stdio::piped());
        let mut child = command.spawn().unwrap();
        let params = serde_json::json!({ "name": name, "arguments": arguments });
        let request = serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params
        });
        writeln!(child.stdin.take().unwrap(), "{request}").unwrap();
        let out = child.wait_with_output().unwrap();
        assert_success(&out);
        let answer: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
        answer["result"].clone()
    };
    let name = format!(".#packages.{}.default.name", system());
    let calls = [
        ("eval", serde_json::json!({ "target": name })),
        ("ls", serde_json::json!({})),
        ("store_info", serde_json::json!({ "refs": ["."] })),
    ];
    let named = |answer: &serde_json::Value| {
        let content = answer["content"].as_array().unwrap();
        assert_eq!(content.len(), 2, "{answer:#}");
        let text = content[1]["text"].as_str().unwrap();
        assert!(text.starts_with("Warning from jdix, not part of the output"));
        assert_eq!(text.lines().skip(1).collect::<Vec<_>>(), [warning]);
        assert_eq!(
            answer["_meta"]["jdix/warnings"],
            serde_json::json!([warning])
        );
        let output = content[0]["text"].as_str().unwrap().to_owned();
        assert!(!output.contains("locked to"), "{output}");
        output
    };
    let mut before = Vec::new();
    for (tool, arguments) in &calls {
        let answer = call(tool, arguments.clone());
        // Nothing is built, so there is no store path to describe.
        assert_eq!(answer["isError"], *tool == "store_info", "{answer:#}");
        before.push(named(&answer));
    }
    assert_eq!(before[0], "\"other-one\"");
    // `eval` has the same answer on the command line.
    let out = project.jdix(&["eval", "--json", &name]);
    assert_eq!(stdout(&out).trim(), before[0]);

    // Evaluation cannot learn how the lines are marked, also if it sees the environment.
    let answer = call(
        "eval",
        serde_json::json!({ "target": "--impure", "expr": "builtins.getEnv \"__JDIX_MCP_MARK\"" }),
    );
    let content = serde_json::json!([{ "type": "text", "text": "\"\"" }]);
    assert_eq!(answer["content"], content);

    // An error, whose text cannot pretend to be such a warning.
    let flake = fs::read_to_string(project.dir.join("flake.nix")).unwrap();
    let throws =
        r#"mk = system: throw "x\njdix-replaced-input: fake\nwarning: fake"; unused = system:"#;
    project.write("flake.nix", &flake.replacen("mk = system:", throws, 1));
    let answer = call("eval", calls[0].1.clone());
    assert_eq!(answer["isError"], true);
    assert!(named(&answer).contains("fake"));

    // Without such an input, the answer is as before.
    project.write("flake.nix", &flake.replace("/dep\"", "/other\""));
    assert_success(&project.jdix(&["lock"]));
    let answer = call("eval", calls[0].1.clone());
    let content = serde_json::json!([{ "type": "text", "text": before[0] }]);
    assert_eq!(
        answer,
        serde_json::json!({ "content": content, "isError": false })
    );
}

/// The user's own `-q` hides it, as all warnings.
#[test]
fn only_the_user_can_hide_it() {
    let (project, _) = replaced();
    let out = project.jdix(&["-q", "build", "--dry-run", "--json"]);
    assert_success(&out);
    assert!(!stderr(&out).contains("locked to"), "{}", stderr(&out));
}

/// No setting of a user or a project changes how the line starts.
#[test]
fn the_environment_does_not_change_the_warning() {
    let (project, warning) = replaced();
    let mut command = project.command(&["build", "--dry-run"]);
    let out = command.env("__JDIX_MCP_MARK", "note: ").output().unwrap();
    assert_success(&out);
    says_once(&out, &warning);
}

/// A saved evaluation that fetched a source by itself doesn't skip the warning.
#[test]
fn a_saved_evaluation_with_fetches_still_says_that_an_input_is_replaced() {
    let project = Fetching::new("");
    let base = &project.fx.base;
    for name in ["dep", "other"] {
        let dir = base.join(name);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("flake.nix"), "{ outputs = _: { }; }").unwrap();
        git(base, &dir, &["init", "-q", "-b", "main"]);
        git(base, &dir, &["add", "-A"]);
        git(base, &dir, &["commit", "-qm", "init"]);
    }
    let url = |name: &str| format!("git+file://{}", base.join(name).display());
    let file = project.fx.flake.join("flake.nix");
    let text = fs::read_to_string(&file).unwrap();
    let inputs = format!(
        "inputs.dep.url = \"{}\";\n  outputs = {{ self, dep }}:",
        url("dep")
    );
    fs::write(&file, text.replace("outputs = { self }:", &inputs)).unwrap();
    let lock = ["lock", "--override-input", "dep", &url("other")];
    assert_success(&project.fx.jdix().args(lock).output().unwrap());
    let start = format!(
        "warning: input 'dep' of 'path:{}' is locked to '{}?",
        project.fx.flake.display(),
        url("other")
    );
    for saved in [false, true, true] {
        let out = project.run(&["--dry-run", "--json"]);
        assert_eq!(built(&out), ("at-0".into(), saved));
        let log = stderr(&out);
        assert_eq!(log.matches(&start).count(), 1, "{log}");
        assert_eq!(log.matches("is locked to '").count(), 1, "{log}");
    }
    assert_eq!(project.downloads(), 1);
}
