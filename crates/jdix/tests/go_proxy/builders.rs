//! A fixed output with Go whose own builder would run with network access, as
//! jdix does not know its phases.
use super::*;

const REFUSED: &str = "its own builder would run with network access and may get Go modules";

/// `one`, `two` and `both`, with phases of the project's own, and a shell with
/// the inputs of `both`.
fn custom() -> Go {
    let go = Go::new(&[LIB]);
    let file = go.fx.flake.join("flake.nix");
    let text = fs::read_to_string(&file).unwrap();
    let system = system();
    let shell = format!("{{\n    devShells.{system}.default = self.packages.{system}.both;\n");
    let copy = "cp -r --reflink=auto vendor $out";
    assert!(text.contains(copy));
    let text = text.replacen("in {\n", &format!("in {shell}"), 1).replacen(
        copy,
        "mkdir $out && cp -r vendor $out/custom",
        1,
    );
    fs::write(&file, text).unwrap();
    go
}

#[test]
fn private_modules_stop_every_command_before_the_builder() {
    let go = custom();
    if !go.can_build() {
        return;
    }
    // Also with grants for all modules that jdix can know.
    go.allow(&[
        "go-proxy:module=github.com/acme/*",
        "go-proxy:module=git.corp.example/*",
    ]);
    let mut commands = vec![
        &["build", ".#one"][..],
        &["build", ".#both"],
        &["nix", "build", ".#both"],
        &["run", ".#both"],
        &["build", "--offline", ".#both"],
    ];
    if cfg!(target_os = "linux") {
        commands.extend([
            &["dev", "--", "true"][..],
            &["env"],
            &["env", "--json"],
            &["x", "--", "true"],
            &["nix", "develop", "-c", "true"],
            &["nix", "print-dev-env"],
        ]);
    }
    for args in commands {
        let err = go.kept(PRIVATE_ALL, args);
        assert!(err.contains(REFUSED), "{args:?}: {err}");
        assert!(
            err.contains("no approval or go-proxy grant covers it"),
            "{err}"
        );
        assert!(!err.contains("(with network access)"), "{args:?}: {err}");
    }
    fs::write(go.env_file(), "GONOPROXY=git.corp.example\n").unwrap();
    let err = go.kept(&[], &["build", ".#one"]);
    assert!(err.contains(REFUSED) && err.contains("GONOPROXY"), "{err}");
    let err = go.kept(&[("GOENV", "relative")], &["build", ".#one"]);
    assert!(err.contains("your Go settings can't be read"), "{err}");
}

/// Neither a finished build nor an output in a cache starts a builder.
#[test]
fn an_output_that_is_there_needs_no_builder() {
    let go = custom();
    if !go.can_build() {
        return;
    }
    let file = go.fx.flake.join("flake.nix");
    let text = fs::read_to_string(&file).unwrap();
    // A builder that works here: it writes a text, and mentions Go.
    let start = text.find("      vendor = name: src: outputHash:").unwrap();
    let end = text.find("    in {").unwrap();
    let hash = sri(b"modules\n");
    let vendor = format!(
        r#"      vendor = name: src: _: derivation {{
        name = "${{name}}-${{pad}}-go-modules";
        inherit system;
        stdenv = self.packages.${{system}}.stdenv;
        builder = "${{self.packages.${{system}}.sh}}/bin/sh";
        args = [ "-c" "echo modules > $out; exit 0; go mod download" ];
        outputHashMode = "flat";
        outputHash = "{hash}";
      }};
"#
    );
    let text = format!("{}{vendor}{}", &text[..start], &text[end..]);
    fs::write(&file, text).unwrap();
    go.allow(&[]);
    let err = go.kept(PRIVATE_ALL, &["build", ".#both"]);
    assert!(err.contains(REFUSED), "{err}");
    // The proxy of these tests is on this machine, where no builder reaches it.
    let build = |vars: &[(&str, &str)], args: &[&str]| {
        let mut command = go.fx.jdix();
        command.envs(vars.iter().copied()).args(args);
        command.output().unwrap()
    };
    let out = build(&[], &["build", ".#both"]);
    if !out.status.success() {
        // Such as no pasta. Then no builder with network access can start.
        let err = stderr(&out);
        assert!(err.contains("jdix needs"), "{err}");
        eprintln!("skipped, as no builder with network access can start here: {err}");
        return;
    }
    for args in [&["build", ".#both"][..], &["build", "--offline", ".#both"]] {
        let again = build(PRIVATE_ALL, args);
        assert_success(&again);
        assert_eq!(stdout(&again), stdout(&out));
    }
}
