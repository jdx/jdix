use mise_pkg_core::PackageEnvironment;
use mise_pkg_env::activation;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::process::{Command, Output};

fn fixture(path: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(path)
}

fn probe(command: &mut Command, package: PackageEnvironment) -> Option<Output> {
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default());
    let overrides = activation(&[package], &Default::default()).unwrap();
    match command.output() {
        Err(err) if err.kind() == ErrorKind::NotFound => {
            eprintln!("skipping unavailable {:?}", command.get_program());
            None
        }
        result => {
            assert!(
                !result.unwrap().status.success(),
                "fixture visible outside scope"
            );
            let output = command.envs(overrides).output().unwrap();
            assert!(output.status.success(), "{output:?}");
            Some(output)
        }
    }
}

#[test]
fn pkg_config_finds_scoped_fixture() {
    let package = PackageEnvironment {
        pkg_config_dirs: vec![fixture("pkgconfig")],
        ..Default::default()
    };
    if let Some(output) = probe(
        Command::new("pkg-config").args(["--modversion", "fixture-native"]),
        package,
    ) {
        assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), "1.2.3");
    }
}

#[test]
fn cmake_finds_scoped_config() {
    let package = PackageEnvironment {
        cmake_prefixes: vec![fixture("prefix")],
        ..Default::default()
    };
    probe(
        Command::new("cmake")
            .arg("-P")
            .arg(fixture("discover.cmake")),
        package,
    );
}
