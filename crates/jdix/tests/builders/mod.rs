//! What a builder with network access gets of the user's settings.
use crate::inputs::sri;
use crate::support::*;
use std::fs;
use std::process::Output;

/// A package `fetched`, which only its own builder makes, with this script and
/// other attributes. Its result is `done`. False without a sandbox.
fn write(fx: &Fixture, script: &str, attrs: &str) -> bool {
    let Some(shell) = crate::sandbox_shell() else {
        return false;
    };
    let path = fx.flake.join("flake.nix");
    let text = fs::read_to_string(&path).unwrap();
    let packages = format!(
        r#"      sh = mk "sh-${{hello.name}}" {{ }};
      stdenv = mk "stdenv-${{hello.name}}" {{ shell = "${{sh}}/bin/sh"; }};
      fetched = mk "fetched-${{hello.name}}" {{
        inherit stdenv;
        builder = "${{sh}}/bin/sh";
        args = [ "-c" ''{script}'' ];
        outputHashMode = "flat";
        outputHash = "{}";
        {attrs}
      }};
      fail = mk"#,
        sri(b"done\n")
    );
    let text = text.replacen("      fail = mk", &packages, 1).replacen(
        "inherit hello fail;",
        "inherit hello sh stdenv fetched;",
        1,
    );
    fs::write(&path, text).unwrap();
    let sh = Node::Dir(vec![("sh", Node::File(shell, true))]);
    fx.publish("sh", &Node::Dir(vec![("bin", sh)]), &fx.trusted);
    fx.publish("stdenv", &Node::Dir(vec![]), &fx.trusted);
    true
}

fn build(fx: &Fixture, vars: &[(&str, &str)]) -> Output {
    let mut command = fx.jdix();
    command.envs(vars.iter().copied());
    command.args(["build", ".#fetched"]).output().unwrap()
}

/// It has none in its `impureEnvVars`, as the fetchers for Composer and Yarn.
#[test]
fn every_builder_uses_the_proxy_of_the_user() {
    let fx = Fixture::new();
    let script = r#"
      if [ "$https_proxy" = http://proxy.invalid:1 ] && [ "$NO_PROXY" = one.example ] \
        && [ "$all_proxy" = own ] && [ -z "$ALL_PROXY$SECRET" ]
      then echo done > $out
      fi
    "#;
    if !write(&fx, script, r#"all_proxy = "own";"#) {
        return;
    }
    let vars = [
        ("https_proxy", "http://proxy.invalid:1"),
        ("NO_PROXY", "one.example"),
        ("ALL_PROXY", "http://other.invalid:1"),
        ("SECRET", "x"),
    ];
    let out = build(&fx, &vars);
    if stderr(&out).contains("jdix needs") {
        skipped(&format!(
            "no builder with network access can start: {}",
            stderr(&out)
        ));
        return;
    }
    assert_success(&out);
}

#[test]
fn a_proxy_that_no_builder_can_use_stops_the_build() {
    let fx = Fixture::new();
    if !write(&fx, "echo done > $out", "") {
        return;
    }
    for (name, value, reason) in [
        ("https_proxy", "http://127.0.0.1:3128", "(127.0.0.1)"),
        ("ALL_PROXY", "socks5h://localhost:1080", "(localhost)"),
        (
            "http_proxy",
            "http://me:s3cret@proxy.invalid",
            "a user name or password",
        ),
        (
            "https_proxy",
            "http://proxy.invalid/s3cret",
            "which can be a token",
        ),
    ] {
        let out = build(&fx, &[(name, value)]);
        let err = stderr(&out);
        assert_eq!(out.status.code(), Some(1), "{err}");
        assert!(err.contains(name) && err.contains(reason), "{err}");
        // Before the plan is even shown.
        assert!(!err.contains("(with network access)"), "{err}");
        assert!(!err.contains("s3cret"), "{err}");
    }
}

/// It has no sign of Go. A finished build is used again, so what it was built
/// with is not recorded.
#[test]
fn go_can_download_nothing_if_names_are_private() {
    // Their names in the script would be a sign of Go.
    let script = |value: &str| {
        format!(
            r#"go=GO; eval "all=\$"$go"PROXY\$"$go"SUMDB\$"$go"PRIVATE"
            [ "$all" = "{value}" ] && echo done > $out"#
        )
    };
    for (vars, value) in [
        (&[("GOPRIVATE", "git.corp.example")][..], "offoff"),
        (&[], ""),
        (&[("GOPRIVATE", "none")], ""),
    ] {
        let fx = Fixture::new();
        if !write(&fx, &script(value), "") {
            return;
        }
        let out = build(&fx, vars);
        let err = stderr(&out);
        if err.contains("jdix needs") {
            skipped(&format!("no builder with network access can start: {err}"));
            return;
        }
        assert_success(&out);
        for vars in [&[("GOPRIVATE", "*")][..], &[]] {
            let again = build(&fx, vars);
            assert_success(&again);
            assert_eq!(stdout(&again), stdout(&out));
        }
    }
}

/// A build whose dependency `firmware` is cached, but has a reference where jdix can't
/// change it.
fn write_firmware(fx: &Fixture, script: &str, attrs: &str) -> bool {
    let Some(shell) = crate::sandbox_shell() else {
        return false;
    };
    let path = fx.flake.join("flake.nix");
    let text = fs::read_to_string(&path).unwrap();
    let packages = format!(
        r#"      sh = mk "sh-${{hello.name}}" {{ }};
      stdenv = mk "stdenv-${{hello.name}}" {{ shell = "${{sh}}/bin/sh"; }};
      firmware = mk "firmware-${{hello.name}}" {{ }};
      image = mk "image-${{hello.name}}" {{
        inherit stdenv;
        builder = "${{sh}}/bin/sh";
        args = [ "-c" ''{script}'' ];
        {attrs}
      }};
      fail = mk"#
    );
    let text = text.replacen("      fail = mk", &packages, 1).replacen(
        "inherit hello fail;",
        "inherit hello sh stdenv firmware image;",
        1,
    );
    fs::write(&path, text).unwrap();
    let sh = Node::Dir(vec![("sh", Node::File(shell, true))]);
    fx.publish("sh", &Node::Dir(vec![("bin", sh)]), &fx.trusted);
    fx.publish("stdenv", &Node::Dir(vec![]), &fx.trusted);
    let itself = fx.out_path("firmware");
    let bytes = [b"\x01\x00\xff", itself.as_bytes(), b"\x00\xff\x02"].concat();
    let rom = Node::Dir(vec![("rom", Node::File(bytes, false))]);
    fx.publish("firmware", &rom, &fx.trusted);
    true
}

#[test]
fn says_before_a_build_what_can_not_be_relocated() {
    use std::os::unix::fs::PermissionsExt;
    const WARNING: &str = "jdix can't relocate firmware-";
    let run_with = |script: &str, attrs: &str, prepare: &dyn Fn(&std::path::Path)| {
        let fx = Fixture::new();
        fs::create_dir_all(&fx.root).unwrap();
        fs::set_permissions(&fx.root, fs::Permissions::from_mode(0o700)).unwrap();
        prepare(&fx.root);
        if !write_firmware(&fx, script, attrs) {
            return None;
        }
        let out = fx.jdix().args(["build", ".#image"]).output().unwrap();
        let text = stderr(&out);
        if text.contains("jdix needs") {
            skipped(&format!("no builder can start: {text}"));
            return None;
        }
        Some((out.status.success(), text))
    };
    let run = |script: &str, attrs: &str| run_with(script, attrs, &|_| {});
    let firmware = r#"buildInputs = [ firmware ];"#;
    // It says so even if the build does not get far.
    let Some((built, text)) = run("exit 7", firmware) else {
        return;
    };
    assert!(!built && text.contains(WARNING), "{text}");
    assert!(
        text.contains("(rom: store reference in an unsupported binary format)"),
        "{text}"
    );
    let (built, text) = run("echo $buildInputs > $out", firmware).unwrap();
    assert!(!built && text.contains(WARNING), "{text}");
    // Only what the build makes shows whether it refers to that. This one works.
    let (built, text) = run("echo done > $out", firmware).unwrap();
    assert!(built && text.contains(WARNING), "{text}");
    // Nobody is told about a tool of the build.
    let tool = r#"nativeBuildInputs = [ firmware ];"#;
    let (built, text) = run("echo done > $out", tool).unwrap();
    assert!(built && !text.contains(WARNING), "{text}");
    // It can work where files are shared. If nobody can tell, nothing is said.
    let damage = |root: &std::path::Path| fs::write(root.join("jdixs"), "").unwrap();
    let (built, text) = run_with("echo it runs >&2; exit 7", firmware, &damage).unwrap();
    assert!(!built && !text.contains(WARNING), "{text}");
    assert!(text.contains("it runs"), "{text}");
}
