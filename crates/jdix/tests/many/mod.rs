//! Commands with more packages than a process may have open files by default, which is 256
//! on macOS. The limit is lower here, so that fewer packages are enough.
use crate::support::{Fixture, Node, assert_success, stderr, stdout};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};

const LIMIT: usize = 64;

/// A flake with `count` small packages that are built locally.
fn fixture(count: usize) -> Option<Fixture> {
    let shell = crate::sandbox_shell()?;
    let fx = Fixture::new();
    let path = fx.flake.join("flake.nix");
    let packages = format!(
        r#"      sh = mk "sh-${{hello.name}}" {{ }};
      stdenv = mk "stdenv-${{hello.name}}" {{ shell = "${{sh}}/bin/sh"; }};
      many = builtins.listToAttrs (builtins.genList (n: {{
        name = "p${{toString n}}";
        value = mk "p${{toString n}}-${{hello.name}}" {{
          inherit stdenv;
          builder = "${{sh}}/bin/sh";
          args = [ "-c" "echo ${{toString n}} > $out" ];
        }};
      }}) {count});
      fail = mk"#
    );
    let mut flake = fs::read_to_string(&path).unwrap();
    for (from, to) in [
        ("      fail = mk", &*packages),
        ("inherit hello fail;", "inherit hello fail sh stdenv;"),
        ("packages.${system} = {", "packages.${system} = many // {"),
    ] {
        assert!(flake.contains(from), "{from}");
        flake = flake.replacen(from, to, 1);
    }
    fs::write(&path, flake).unwrap();
    let bin = Node::Dir(vec![("sh", Node::File(shell, true))]);
    fx.publish("sh", &Node::Dir(vec![("bin", bin)]), &fx.trusted);
    fx.publish("stdenv", &Node::Dir(vec![]), &fx.trusted);
    Some(fx)
}

/// jdix with few open files.
fn limited(fx: &Fixture) -> Command {
    let mut command = fx.command("/bin/sh");
    let script = format!("ulimit -Sn {LIMIT}; exec \"$0\" nix \"$@\"");
    command.args(["-c", &script, env!("CARGO_BIN_EXE_jdix")]);
    command
}

/// Build the packages. Their outputs.
fn build(fx: &Fixture, mut command: Command, count: usize) -> Vec<PathBuf> {
    command.args(["build", "--no-link", "--print-out-paths"]);
    command.args((0..count).map(|n| format!(".#p{n}")));
    let out = command.output().unwrap();
    assert_success(&out);
    let paths: Vec<_> = stdout(&out).lines().map(PathBuf::from).collect();
    assert_eq!(paths.len(), count);
    assert_eq!(fx.prefixes().len(), count);
    paths
}

#[test]
fn a_finished_package_needs_one_open_file() {
    // Two for each would be too many.
    const COUNT: usize = LIMIT * 2 / 3;
    let Some(fx) = fixture(COUNT) else { return };
    let paths = build(&fx, fx.shim(), COUNT);
    for _ in 0..2 {
        assert_eq!(build(&fx, limited(&fx), COUNT), paths);
    }
    // Whatever fails first, the message says what helps.
    let mut limited = fx.command("/bin/sh");
    limited.args(["-c", "ulimit -Sn 36; exec \"$0\" nix \"$@\""]);
    limited.args([env!("CARGO_BIN_EXE_jdix"), "build", "--no-link"]);
    limited.args((0..COUNT).map(|n| format!(".#p{n}")));
    let out = limited.output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert_eq!(err.matches("run: ulimit -n 4096\n").count(), 1, "{err}");
}

#[test]
fn a_collection_can_delete_more_than_it_may_open() {
    const COUNT: usize = LIMIT + 10;
    let Some(fx) = fixture(COUNT) else { return };
    let paths = build(&fx, fx.shim(), COUNT);
    // One prefix is in use, and stays.
    let mut using = fx.shim();
    using.args(["shell", ".#p0", ".#p7", "-c", "/bin/sh", "-c"]);
    using.arg("echo ready; read line");
    let using = using.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut using = using.spawn().unwrap();
    let mut line = String::new();
    let mut ready = BufReader::new(using.stdout.take().unwrap());
    ready.read_line(&mut line).unwrap();
    assert_eq!(line, "ready\n");

    let gc = |args: &[&str]| {
        let out = limited(&fx).args(["store", "gc"]).args(args).output();
        let out = out.unwrap();
        assert_success(&out);
        format!("{}{}", stdout(&out), stderr(&out))
    };
    let said = gc(&["--dry-run"]);
    let count = format!("{} store paths would be deleted", COUNT - 2);
    assert!(said.contains(&count), "{said}");
    assert_eq!(fx.prefixes().len(), COUNT);
    gc(&[]);
    let left = |n: usize| fs::read_to_string(&paths[n]).ok();
    for n in 0..COUNT {
        let used = [0, 7].contains(&n);
        assert_eq!(left(n), used.then(|| format!("{n}\n")), "{n}");
    }
    drop(using.stdin.take());
    using.wait().unwrap();
}
