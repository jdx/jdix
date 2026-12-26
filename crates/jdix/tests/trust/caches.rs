//! Caches and keys that a project asks for: no yes to the project covers them,
//! and outside of a terminal only the settings of the user allow them.
use super::{done, store};
use crate::support::{Fixture, assert_success, stderr, stdout};
use std::fs;
use std::process::Output;

const URLS: &str = "JDIX_EXTRA_SUBSTITUTERS";
const KEYS: &str = "JDIX_EXTRA_TRUSTED_PUBLIC_KEYS";
const FROM_FLAKE: fn(&Fixture) = crate::other_cache_in_nix_config;
const FROM_FILE: fn(&Fixture) = |fx| crate::other_cache_in_jdix_toml(fx, &fx.flake);

/// A build that works only with the other cache and its key.
fn build(fx: &Fixture, vars: &[(&str, &str)]) -> Output {
    let mut command = fx.jdix();
    command.args(["--offline", "build", ".#hello"]);
    command.envs(vars.iter().copied()).output().unwrap()
}

/// The warning about left out caches, and nothing about other settings.
fn warning(out: &Output) -> String {
    let err = stderr(out);
    let Some(at) = err.find("warning: ignoring the caches and keys") else {
        assert!(!err.contains("substituters"), "{err}");
        return String::new();
    };
    assert_eq!(err.matches("warning: ignoring").count(), 1, "{err}");
    let end = err.find("error: ").unwrap_or(err.len());
    err[at..end].to_owned()
}

/// The values that a warning says to add to the variables.
fn printed<'a>(warning: &'a str, name: &str) -> Option<&'a str> {
    let start = format!("  {name}=");
    let line = warning.lines().find_map(|line| line.strip_prefix(&start));
    line.map(|value| value.trim_matches('\''))
}

fn no_grant(fx: &Fixture) {
    let recorded = store(fx).show(&fx.flake).unwrap();
    let mut entries = recorded.iter().flat_map(|file| file.entries());
    assert!(!entries.any(|entry| entry.kind() == "nix-config"));
}

/// A key that signed nothing.
fn other_key(name: &str) -> String {
    let key = ed25519_dalek::SigningKey::from_bytes(&[7; 32]).verifying_key();
    format!("{name}:{}", crate::support::base64(key.as_bytes()))
}

#[test]
fn the_variables_that_a_warning_names_allow_exactly_the_caches() {
    for setup in [FROM_FLAKE, FROM_FILE] {
        let fx = Fixture::new();
        setup(&fx);
        let out = build(&fx, &[("CI", "true")]);
        assert_eq!(out.status.code(), Some(1));
        let text = warning(&out);
        assert!(text.contains("Allow them with:\n  jdix trust "), "{text}");
        // That flag would take whatever a pull request asks for.
        assert!(!text.contains("--accept-flake-config"), "{text}");
        let url = printed(&text, URLS).unwrap();
        let key = printed(&text, KEYS).unwrap();
        // They are for one command, and nothing is recorded.
        for _ in 0..2 {
            let out = build(&fx, &[("CI", "true")]);
            assert_eq!(out.status.code(), Some(1));
            assert_eq!(warning(&out), text);
            // As printed, and among others with another slash at the end.
            let urls = format!("https://first.example.invalid,{url}/");
            let keys = format!("{},{key}", other_key("first-1"));
            for (urls, keys) in [(url, key), (&*urls, &*keys)] {
                let vars = [("CI", "true"), (URLS, urls), (KEYS, keys)];
                assert_eq!(warning(&build(&fx, &vars)), "");
            }
            no_grant(&fx);
        }
        assert_success(&build(&fx, &[(URLS, url), (KEYS, key)]));
        no_grant(&fx);
    }
}

#[test]
fn a_cache_or_a_key_alone_allows_nothing_more() {
    for setup in [FROM_FLAKE, FROM_FILE] {
        let fx = Fixture::new();
        setup(&fx);
        let first = warning(&build(&fx, &[]));
        let url = printed(&first, URLS).unwrap();
        let key = printed(&first, KEYS).unwrap();
        // The right name with another key.
        let wrong = other_key(key.split(':').next().unwrap());
        for (vars, urls, keys) in [
            (vec![(URLS, url)], None, Some(key)),
            (vec![(KEYS, key)], Some(url), None),
            (vec![(URLS, url), (KEYS, &*wrong)], None, Some(key)),
            (vec![(URLS, "")], Some(url), Some(key)),
        ] {
            let out = build(&fx, &vars);
            assert_eq!(out.status.code(), Some(1), "{vars:?}");
            let text = warning(&out);
            assert_eq!(printed(&text, URLS), urls, "{vars:?} {text}");
            assert_eq!(printed(&text, KEYS), keys, "{vars:?} {text}");
        }
    }
}

#[test]
fn the_users_config_allows_caches_and_the_projects_does_not() {
    let fx = Fixture::new();
    FROM_FLAKE(&fx);
    let first = warning(&build(&fx, &[]));
    let config = format!(
        "extra-substituters = [\"{}\"]\nextra-trusted-public-keys = [\"{}\"]\n",
        printed(&first, URLS).unwrap(),
        printed(&first, KEYS).unwrap()
    );
    // The project names them twice, and that is no yes.
    let own = fx.flake.join("jdix.toml");
    fs::write(&own, &config).unwrap();
    let out = build(&fx, &[]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert_eq!(err.matches("ignoring the caches and keys").count(), 2);
    fs::remove_file(own).unwrap();

    fs::create_dir_all(fx.config.join("jdix")).unwrap();
    fs::write(fx.config.join("jdix/config.toml"), config).unwrap();
    let out = build(&fx, &[]);
    assert_success(&out);
    assert_eq!(warning(&out), "");
}

/// Neither a yes to the project nor CI answers the question about caches, and
/// strict trust changes nothing about it.
#[test]
fn no_yes_to_the_code_covers_caches() {
    for setup in [FROM_FLAKE, FROM_FILE] {
        let fx = Fixture::new();
        setup(&fx);
        done(&fx, &[]);
        let vars = [("CI", "true"), ("JDIX_STRICT_TRUST", "1")];
        for vars in [&vars[..0], &vars[..1], &vars[1..], &vars] {
            let out = build(&fx, vars);
            assert_eq!(out.status.code(), Some(1), "{vars:?}");
            assert!(warning(&out).contains("nix-config grant"), "{vars:?}");
        }
        no_grant(&fx);
    }
}

/// Without a home directory there is no grant, but what the user allows for every
/// project needs none.
#[test]
fn covered_caches_need_no_place_for_grants() {
    for setup in [FROM_FLAKE, FROM_FILE] {
        let fx = Fixture::new();
        setup(&fx);
        let first = warning(&build(&fx, &[]));
        let url = printed(&first, URLS).unwrap();
        let key = printed(&first, KEYS).unwrap();
        let build = |vars: &[(&str, &str)]| {
            let mut command = fx.jdix();
            command.env_remove("HOME").env_remove("XDG_STATE_HOME");
            command.args(["--offline", "build", ".#hello"]);
            command.envs(vars.iter().copied()).output().unwrap()
        };
        for ci in ["true", ""] {
            assert_success(&build(&[("CI", ci), (URLS, url), (KEYS, key)]));
            // Nothing else is a yes.
            for vars in [&[][..], &[(URLS, url)], &[(KEYS, key)]] {
                let out = build(&[&[("CI", ci)], vars].concat());
                assert_eq!(out.status.code(), Some(1), "{vars:?}");
                let err = stderr(&out);
                assert!(err.contains("cannot locate the trust store"), "{err}");
            }
        }
        // A place that can't be used may have an ignore in it.
        let file = fx.base.join("file");
        fs::write(&file, "").unwrap();
        let file = file.to_str().unwrap();
        let out = build(&[("JDIX_TRUST_DIR", file), (URLS, url), (KEYS, key)]);
        assert_eq!(out.status.code(), Some(1));
    }
}

/// The warning names only values that `jdix` takes, and says what a key means.
#[test]
fn the_warning_names_no_values_that_would_be_refused() {
    let fx = Fixture::new();
    let good = other_key("good-1");
    let warned = |urls: &str, keys: &str| {
        let text = format!("extra-substituters = [{urls}]\nextra-trusted-public-keys = [{keys}]\n");
        fs::write(fx.flake.join("jdix.toml"), text).unwrap();
        warning(&build(&fx, &[]))
    };
    let meaning = "Whoever holds the private part of a key can then supply packages for everything";
    let https = "https://cache.example.invalid";
    let text = warned(
        &format!("\"http://cache.example.invalid\", \"{https}\""),
        &format!("\"nokey\", \"short-1:AAAA\", \"{good}\""),
    );
    assert_eq!(printed(&text, URLS), Some(https), "{text}");
    assert_eq!(printed(&text, KEYS), Some(&*good), "{text}");
    assert_eq!(text.matches(meaning).count(), 1, "{text}");
    // The printed values stop nothing.
    let err = stderr(&build(&fx, &[(URLS, https), (KEYS, &good)]));
    assert!(!err.contains("invalid trusted-public-keys"), "{err}");
    let text = warned("\"http://cache.example.invalid\"", "\"nokey\"");
    assert!(
        text.contains("nix-config") && !text.contains(meaning),
        "{text}"
    );
    assert_eq!((printed(&text, URLS), printed(&text, KEYS)), (None, None));
}

/// A flake from the internet can't get a grant. Also when none of its caches can
/// be used, it is told.
#[test]
fn a_flake_from_the_internet_leaves_no_cache_out_silently() {
    let fx = Fixture::new();
    let ca = fx.base.join("ca.pem");
    let flake = |list: &str| {
        format!("{{ nixConfig.extra-substituters = [ {list} ]; outputs = _: {{ x = 1; }}; }}")
    };
    let files = [
        ("bad", "\"cache.example.invalid\""),
        (
            "both",
            "\"cache.example.invalid\" \"https://good.example.invalid\"",
        ),
    ]
    .map(|(name, list)| {
        let archive = crate::inputs::archive(&[("flake.nix", &flake(list))]);
        (format!("/{name}.tar.gz"), archive)
    });
    let (proxy, _requests) = crate::inputs::serve_as(&["flakes.example"], files.into(), &ca);
    for (name, urls) in [
        ("bad", None),
        ("both", Some("https://good.example.invalid")),
    ] {
        let mut jdix = fx.jdix();
        jdix.env("SSL_CERT_FILE", &ca).env("https_proxy", &proxy);
        let url = format!("https://flakes.example/{name}.tar.gz#x");
        let out = jdix.args(["eval", &url]).output().unwrap();
        assert_success(&out);
        let err = stderr(&out);
        let why = "the host of the URL 'cache.example.invalid' is not certain";
        assert_eq!(err.matches(why).count(), 1, "{name}: {err}");
        assert_eq!(printed(&err, URLS), urls, "{name}: {err}");
        assert!(!err.contains("jdix trust"), "{name}: {err}");
        let grant = "can't get a grant for them";
        assert_eq!(err.contains(grant), urls.is_some(), "{name}: {err}");
    }
}

/// What one project was granted is not what the user allows for every project:
/// another flake in the same command that asks for the same is still told.
#[test]
fn a_grant_of_one_project_covers_no_other_flake() {
    let fx = Fixture::new();
    FROM_FILE(&fx);
    let text = warning(&build(&fx, &[]));
    let url = printed(&text, URLS).unwrap();
    let key = printed(&text, KEYS).unwrap();
    let line = text.lines().find(|line| line.contains("--allow")).unwrap();
    let out = super::strict::printed(&|program| fx.command(program), line);
    assert_success(&out);
    let other = fx.base.join("other");
    fs::create_dir(&other).unwrap();
    let flake = format!(
        "{{ nixConfig = {{ extra-substituters = [ \"{url}\" ]; extra-trusted-public-keys = [ \"{key}\" ]; }}; outputs = _: {{ x = 1; }}; }}"
    );
    fs::write(other.join("flake.nix"), flake).unwrap();
    let eval = |vars: &[(&str, &str)]| {
        let mut command = fx.jdix();
        command.args(["eval", &format!("path:{}#x", other.display())]);
        let out = command.envs(vars.iter().copied()).output().unwrap();
        assert_success(&out);
        warning(&out)
    };
    let text = eval(&[]);
    assert!(text.contains("other"), "{text}");
    assert_eq!(printed(&text, URLS), Some(url), "{text}");
    assert_eq!(printed(&text, KEYS), Some(key), "{text}");
    // What the user allows is enough for both.
    assert_eq!(eval(&[(URLS, url), (KEYS, key)]), "");
}

/// The variables are about caches that the user has anyway, so they also work
/// where a project is ignored. The Nix-compatible commands don't read them.
#[test]
fn the_variables_are_the_users_own() {
    let fx = Fixture::new();
    FROM_FLAKE(&fx);
    let first = warning(&build(&fx, &[]));
    let vars = [URLS, KEYS].map(|name| (name, printed(&first, name).unwrap()));
    let shim = |vars: &[(&str, &str)]| {
        let mut shim = fx.shim();
        shim.args(["build", ".#hello", "--no-link", "--offline"]);
        let out = shim.envs(vars.iter().copied()).output().unwrap();
        assert_eq!(out.status.code(), Some(1));
        stderr(&out)
    };
    assert_eq!(shim(&[]), shim(&vars));
    assert!(shim(&vars).contains("Pass '--accept-flake-config' to trust it"));
    done(&fx, &["--ignore"]);
    let out = build(&fx, &vars);
    assert_success(&out);
    assert_eq!(warning(&out), "");
}

#[test]
fn a_terminal_asks_only_about_what_the_user_does_not_have() {
    const QUESTION: &str = "Allow them for this project?";
    for setup in [FROM_FLAKE, FROM_FILE] {
        let fx = Fixture::new();
        setup(&fx);
        let first = warning(&build(&fx, &[]));
        let vars = [URLS, KEYS].map(|name| (name, printed(&first, name).unwrap()));
        let run = |vars: &[(&str, &str)], answer| {
            let mut script = fx.command("script");
            script.envs(vars.iter().copied());
            let jdix = env!("CARGO_BIN_EXE_jdix");
            let line = format!("'{jdix}' --offline build .#hello");
            super::strict::on_terminal(script, &line, QUESTION, answer, || {})
        };
        // A grant counts only in a trusted project.
        done(&fx, &[]);
        // on_terminal checks whether it asked.
        if run(&vars[..1], Some("n\n")).is_none() {
            return;
        }
        no_grant(&fx);
        run(&vars, None);
        no_grant(&fx);
        run(&vars[1..], Some("y\n"));
        // From now on the grant counts, with and without the variables.
        for vars in [&vars[..0], &vars[..1], &vars] {
            let out = build(&fx, vars);
            assert_success(&out);
            assert_eq!(warning(&out), "");
        }
    }
}

/// `timeout` in a script gives its command a process group of its own. That one
/// can't read from the terminal, so a question would stop it for good.
#[test]
fn a_background_process_asks_nothing() {
    // macOS 15 has none.
    let timeout = std::process::Command::new("timeout")
        .args(["9", "true"])
        .status();
    if timeout.is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound) {
        crate::support::skipped("no timeout command");
        return;
    }
    let fx = Fixture::new();
    FROM_FLAKE(&fx);
    let jdix = env!("CARGO_BIN_EXE_jdix");
    let run = |timeout: &str, answer| {
        let line = format!("{timeout} 30 '{jdix}' --offline build .#hello; echo code=$?");
        let question = "Allow them for this project?";
        super::strict::on_terminal(fx.command("script"), &line, question, answer, || {})
    };
    let Some(text) = run("timeout", None) else {
        return;
    };
    // Only the other cache has the package, but the command ends.
    assert!(text.contains("code=1"), "{text}");
    assert!(text.contains("ignoring the caches and keys"), "{text}");
    no_grant(&fx);
    // In the script's own group there is somebody to ask.
    run("timeout --foreground", Some("n\n"));
}

/// `--allow` for what `jdix trust` covers warns once, on stderr; stdout and the
/// exit code stay as they were.
#[test]
fn old_grants_are_deprecated_and_still_work() {
    let fx = Fixture::new();
    let root = fx.flake.display().to_string();
    let trust = |args: &[&str]| {
        let out = fx.jdix().arg("trust").args(args).output().unwrap();
        assert_success(&out);
        (stdout(&out), stderr(&out))
    };
    let quiet = |args: &[&str], text: String| assert_eq!(trust(args), (text, String::new()));
    let allowed = |what: &str| format!("allowed {what} for {root}\n");
    quiet(&["--allow", "project"], allowed("project"));
    let old = ["--allow", "env:PYTHONPATH", "--allow", "env:NODE_OPTIONS"];
    let (text, err) = trust(&old);
    let both = allowed("env:PYTHONPATH") + &allowed("env:NODE_OPTIONS");
    assert_eq!(text, both);
    assert_eq!(
        err,
        "warning: '--allow' is deprecated for hooks and variables: 'jdix trust' covers them now\n"
    );
    let out = fx.jdix().args(["-q", "trust"]).args(old).output().unwrap();
    assert_success(&out);
    assert_eq!(stderr(&out), "");
    // There is nothing else that takes back one grant.
    quiet(
        &["--revoke", "env:PYTHONPATH"],
        "revoked 1 grant(s) matching env:PYTHONPATH\n".into(),
    );
}
