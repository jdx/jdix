#![cfg(any(target_os = "linux", target_os = "macos"))]

use mise_pkg_env::{activation, build_flags, from_output_roots, rpath_args};
use std::fs;
use std::process::{Command, Output};

fn run(command: &mut Command) -> Output {
    let output = command.output().unwrap();
    assert!(output.status.success(), "{command:?}\n{output:?}");
    output
}

#[test]
fn link_and_load_a_private_library_without_a_loader_environment() {
    let temp = tempfile::tempdir().unwrap();
    let work = temp.path();
    let tool = |name: &str| {
        let mut command = Command::new(name);
        command
            .current_dir(work)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", work)
            .env("TMPDIR", work);
        command
    };
    let dev = work.join("private headers");
    let runtime = work.join("private runtime");
    fs::create_dir_all(dev.join("include")).unwrap();
    fs::create_dir_all(dev.join("lib/pkgconfig")).unwrap();
    fs::create_dir_all(runtime.join("lib")).unwrap();
    fs::write(dev.join("include/fixture.h"), "int fixture_value(void);\n").unwrap();
    fs::write(
        work.join("fixture.c"),
        "int fixture_value(void) { return 73; }\n",
    )
    .unwrap();
    fs::write(
        work.join("main.c"),
        "#include <fixture.h>\nint main(void) { return fixture_value() == 73 ? 0 : 1; }\n",
    )
    .unwrap();
    fs::write(
        dev.join("lib/pkgconfig/fixture-native.pc"),
        include_str!("fixtures/prefix/lib/pkgconfig/fixture-native.pc"),
    )
    .unwrap();

    let mut shared = tool("cc");
    let filename = if cfg!(target_os = "macos") {
        shared.args([
            "-dynamiclib",
            "-install_name",
            "@rpath/libfixture_native.dylib",
        ]);
        "libfixture_native.dylib"
    } else {
        shared.args(["-shared", "-fPIC"]);
        "libfixture_native.so"
    };
    run(shared
        .args(["fixture.c", "-o"])
        .arg(runtime.join("lib").join(filename)));

    let packages = [from_output_roots([dev, runtime]).unwrap()];
    let overrides = activation(&packages, &Default::default()).unwrap();
    let probe = run(tool("pkg-config")
        .envs(overrides)
        .args(["--libs-only-l", "fixture-native"]));
    let libs = String::from_utf8(probe.stdout).unwrap();
    assert_eq!(libs.trim(), "-lfixture_native");

    let flags = build_flags(&packages).unwrap();
    let executable = work.join("fixture-program");
    run(tool("cc")
        .arg("main.c")
        .args(flags.cppflags)
        .args(flags.ldflags)
        .arg(libs.trim())
        .args(rpath_args(&packages).unwrap())
        .arg("-o")
        .arg(&executable));
    run(Command::new(executable).current_dir(work).env_clear());
}
