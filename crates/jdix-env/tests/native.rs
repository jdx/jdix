#![cfg(any(target_os = "linux", target_os = "macos"))]

use jdix_env::{activation, build_flags, from_output_roots, pkg_config_overlay, rpath_args};
use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::process::{Command, Output};

fn run(command: &mut Command) -> Output {
    let output = command.output().unwrap();
    assert!(output.status.success(), "{command:?}\n{output:?}");
    output
}

fn try_run(command: &mut Command) -> Option<Output> {
    match command.output() {
        Err(err) if err.kind() == ErrorKind::NotFound => {
            eprintln!("skipping unavailable {:?}", command.get_program());
            None
        }
        result => {
            let output = result.unwrap();
            assert!(output.status.success(), "{command:?}\n{output:?}");
            Some(output)
        }
    }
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
    if try_run(
        shared
            .args(["fixture.c", "-o"])
            .arg(runtime.join("lib").join(filename)),
    )
    .is_none()
    {
        return;
    }

    let packages = [from_output_roots([dev, runtime]).unwrap()];
    let overrides = activation(&packages, &Default::default()).unwrap();
    let libs = match try_run(
        tool("pkg-config")
            .envs(overrides)
            .args(["--libs-only-l", "fixture-native"]),
    ) {
        Some(probe) => {
            let libs = String::from_utf8(probe.stdout).unwrap();
            assert_eq!(libs.trim(), "-lfixture_native");
            libs
        }
        None => "-lfixture_native".to_owned(),
    };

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

/// Removes a tree with read-only directories, which `TempDir` can't.
struct Remove(PathBuf);

impl Drop for Remove {
    fn drop(&mut self) {
        let removed = jdix_core::tree::remove(&self.0);
        assert!(removed.is_ok() || std::thread::panicking(), "{removed:?}");
    }
}

// A build that uses only `pkg-config --cflags --libs` must produce a program
// that finds the private library itself. Otherwise the loader searches only
// host directories, which may hold another library with the same soname.
#[test]
fn pkg_config_links_a_private_library_with_its_runtime_path() {
    let temp = tempfile::tempdir().unwrap();
    let work = temp.path().canonicalize().unwrap();
    let tool = |name: &str| {
        let mut command = Command::new(name);
        command
            .current_dir(&work)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", &work)
            .env("TMPDIR", &work);
        command
    };
    let dev = work.join("dev");
    let runtime = work.join("runtime");
    fs::create_dir_all(dev.join("include")).unwrap();
    fs::create_dir_all(dev.join("lib/pkgconfig")).unwrap();
    fs::create_dir_all(runtime.join("lib")).unwrap();
    fs::write(dev.join("include/fixture.h"), "int fixture_value(void);\n").unwrap();
    fs::write(
        work.join("main.c"),
        "#include <fixture.h>\nint main(void) { return fixture_value() == 73 ? 0 : 1; }\n",
    )
    .unwrap();
    // Like a Nix dev output: the .pc names the separate library output.
    fs::write(
        dev.join("lib/pkgconfig/fixture-native.pc"),
        format!(
            "prefix={0}\nlibdir={0}/lib\nincludedir=${{pcfiledir}}/../../include\n\
             Name: fixture-native\nDescription: fixture\nVersion: 1\n\
             Libs: -L${{libdir}} -lfixture_native\nCflags: -I${{includedir}}\n",
            runtime.display()
        ),
    )
    .unwrap();
    let filename = if cfg!(target_os = "macos") {
        "libfixture_native.dylib"
    } else {
        "libfixture_native.so"
    };
    fs::write(
        work.join("fixture.c"),
        "int fixture_value(void) { return 73; }\n",
    )
    .unwrap();
    let mut shared = tool("cc");
    if cfg!(target_os = "macos") {
        shared.args([
            "-dynamiclib",
            "-install_name",
            "@rpath/libfixture_native.dylib",
        ]);
    } else {
        shared.args(["-shared", "-fPIC", "-Wl,-soname,libfixture_native.so"]);
    }
    if try_run(
        shared
            .arg("fixture.c")
            .arg("-o")
            .arg(runtime.join("lib").join(filename)),
    )
    .is_none()
    {
        return;
    }

    let package = from_output_roots([&dev, &runtime]).unwrap();
    let overlay = work.join("pc");
    let _remove = Remove(overlay.clone());
    let package = pkg_config_overlay(&package, &overlay).unwrap();
    assert_eq!(package.pkg_config_dirs, std::slice::from_ref(&overlay));
    let overrides = activation(&[package], &Default::default()).unwrap();
    let Some(probe) =
        try_run(
            tool("pkg-config")
                .envs(&overrides)
                .args(["--cflags", "--libs", "fixture-native"]),
        )
    else {
        return;
    };
    let flags = String::from_utf8(probe.stdout).unwrap();
    // Some pkg-config builds redefine the prefix from the file's location
    // by default. The overlay's absolute paths must survive that.
    let redefined = run(tool("pkg-config").envs(&overrides).args([
        "--define-prefix",
        "--cflags",
        "--libs",
        "fixture-native",
    ]));
    assert_eq!(String::from_utf8(redefined.stdout).unwrap(), flags);
    assert!(
        flags.contains(&format!("-Wl,-rpath,{}/lib", runtime.display())),
        "{flags}"
    );

    let executable = work.join("fixture-program");
    run(tool("cc")
        .arg("main.c")
        .args(flags.split_whitespace())
        .arg("-o")
        .arg(&executable));
    run(Command::new(&executable).current_dir(&work).env_clear());
    // Without the overlay, the same build has no runtime path and can't
    // find the private library.
    // The original file sits in a pkgconfig directory, so keep a default
    // --define-prefix from moving its libdir away from the library.
    let plain = run(tool("pkg-config")
        .env("PKG_CONFIG_LIBDIR", dev.join("lib/pkgconfig"))
        .args([
            "--dont-define-prefix",
            "--cflags",
            "--libs",
            "fixture-native",
        ]));
    let plain_executable = work.join("plain-program");
    run(tool("cc")
        .arg("main.c")
        .args(String::from_utf8(plain.stdout).unwrap().split_whitespace())
        .arg("-o")
        .arg(&plain_executable));
    let status = Command::new(&plain_executable)
        .current_dir(&work)
        .env_clear()
        .status()
        .unwrap();
    assert!(!status.success());
}
