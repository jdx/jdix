//! Exercise the published tutorial with the CLI's synthetic signed package.
use crate::{Fixture, HELLO, assert_success, keep_capture, stdout, system};
use std::{fs, path::Path};

#[test]
fn first_flake_walkthrough() {
    let docs = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs");
    let page = fs::read_to_string(docs.join("guides/first-flake.md")).unwrap();
    let example = fs::read_to_string(docs.join("public/hello/flake.nix")).unwrap();
    let start = fs::read_to_string(docs.join("getting-started.md")).unwrap();
    let chooser = start
        .split_once("<CommandChooser>")
        .unwrap()
        .1
        .split_once("</CommandChooser>")
        .unwrap()
        .0;
    let fx = Fixture::cached();

    // Provide only the nixpkgs interface used by this example. Reuse the
    // fixture's signed hello as both the package and the shell derivation.
    let input = fx.flake.join("nixpkgs");
    fs::create_dir(&input).unwrap();
    let flake = fx.flake.join("flake.nix");
    fs::rename(&flake, input.join("fixture.nix")).unwrap();
    fs::write(
        input.join("flake.nix"),
        r#"{
          outputs = { self }:
            let fixture = (import ./fixture.nix).outputs { inherit self; };
            in {
              lib.genAttrs = names: f: builtins.listToAttrs
                (map (name: { inherit name; value = f name; }) names);
              legacyPackages = builtins.mapAttrs (_: packages: {
                inherit (packages) hello;
                mkShell = args: builtins.head args.packages;
              }) fixture.packages;
            };
        }"#,
    )
    .unwrap();
    assert!(example.contains("github:NixOS/nixpkgs/nixos-unstable"));
    fs::write(
        &flake,
        example.replace("github:NixOS/nixpkgs/nixos-unstable", "path:./nixpkgs"),
    )
    .unwrap();

    // Read the commands from the page, with no shell or arbitrary execution.
    let mut commands = page
        .split("```sh\n")
        .skip(1)
        .flat_map(|block| block.split_once("```").unwrap().0.lines())
        .filter_map(|line| line.strip_prefix("jdix "));
    let mut choices = chooser
        .lines()
        .filter_map(|line| line.strip_prefix("jdix "));
    let mut run = |expected: &str| {
        let line = commands.next().unwrap();
        assert_eq!(line, expected);
        if matches!(line.split_whitespace().next(), Some("dev" | "x" | "build"))
            || line.starts_with("run .#greet --")
        {
            assert_eq!(choices.next(), Some(line), "chooser and tutorial differ");
        }
        let out = fx
            .jdix()
            .env("JDIX_OFFLINE", "true")
            .args(line.split_whitespace())
            .output()
            .unwrap();
        assert_success(&out);
        stdout(&out)
    };
    run("lock");
    assert!(fx.flake.join("flake.lock").is_file());
    assert!(run("info").contains("nixpkgs"));
    let outputs = run("ls");
    for name in ["hello", "greet", "devShells"] {
        assert!(outputs.contains(name), "{outputs}");
    }
    assert!(run("run .#greet").contains(HELLO));
    assert!(run("run .#greet -- --greeting=Hi").contains("--greeting=Hi"));
    let version = run("x .#hello -- hello --version");
    assert!(version.contains("--version"));
    let bin = crate::build_path(&fx, ".#hello").join("bin");
    let drv = fx.eval_raw(&format!(".#devShells.{}.default.drvPath", system()));
    keep_capture(
        &fx,
        &drv,
        serde_json::json!({
            "PATH": { "type": "exported", "value": bin }
        }),
    );
    assert_eq!(run("dev -- hello --version"), version);
    let path = run("build .#hello -o result");
    assert!(fx.flake.join("result/bin/hello").is_file());
    assert!(Path::new(path.trim()).is_dir());
    assert_eq!(commands.next(), None);
    assert_eq!(choices.next(), None);
}
