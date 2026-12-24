//! What a builder with network access gets of the user's proxy settings.
use crate::inputs::sri;
use crate::support::*;
use std::fs;
use std::process::Output;

/// A package `fetched`, which only its own builder makes, with this script and
/// other attributes. Its result is `done`. False without a sandbox.
fn write(fx: &Fixture, script: &str, attrs: &str) -> bool {
    let Some(shell) = crate::sandbox_shell() else {
        eprintln!("skipped: no sandbox or static shell");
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
        eprintln!("skipped: {}", stderr(&out));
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
