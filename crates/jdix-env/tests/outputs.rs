use jdix_core::PackageEnvironment;
use jdix_env::{activation, from_closure_roots, from_output_roots};
use std::collections::BTreeMap;
use std::fs;
#[cfg(unix)]
use std::io::ErrorKind;
use std::path::Path;

#[test]
fn selected_outputs_contribute_only_existing_native_directories_in_order() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let dev = root.join("dev");
    let runtime = root.join("runtime");
    for dir in [
        "dev/include",
        "dev/share/pkgconfig",
        "dev/share/cmake",
        "runtime/lib64/pkgconfig",
        "runtime/lib64/cmake",
        "runtime/bin",
        "runtime/dependencies/tool/lib/pkgconfig",
        "tool/bin",
    ] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    fs::write(dev.join("lib"), "not a directory").unwrap();
    let package = from_output_roots([&dev, &runtime, &dev]).unwrap();
    let pc = [dev.join("share/pkgconfig"), runtime.join("lib64/pkgconfig")];
    assert_eq!(package.pkg_config_dirs, pc);
    assert_eq!(package.cmake_prefixes, [dev.clone(), runtime.clone()]);
    assert_eq!(package.include_dirs, [dev.join("include")]);
    assert_eq!(package.library_dirs, [runtime.join("lib64")]);
    assert_eq!(package.runtime_dirs, package.library_dirs);
    assert_eq!(
        activation(&[package], &BTreeMap::new()).unwrap(),
        BTreeMap::from([
            ("PKG_CONFIG_PATH".into(), std::env::join_paths(&pc).unwrap()),
            (
                "PKG_CONFIG_LIBDIR".into(),
                std::env::join_paths(&pc).unwrap()
            ),
            (
                "CMAKE_PREFIX_PATH".into(),
                std::env::join_paths([dev, runtime]).unwrap()
            ),
        ])
    );
    assert_eq!(
        from_output_roots([root.join("tool")]).unwrap(),
        PackageEnvironment::default()
    );
}

#[test]
fn invalid_roots_do_not_return_a_partial_environment() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("file");
    fs::write(&file, "").unwrap();
    for root in [Path::new("relative"), &file, &temp.path().join("absent")] {
        assert!(from_output_roots([temp.path(), root]).is_err());
    }
}

#[cfg(unix)]
#[test]
fn internal_aliases_are_deduplicated_and_external_links_are_rejected() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let output = temp.path().canonicalize().unwrap().join("output");
    fs::create_dir_all(output.join("lib/pkgconfig")).unwrap();
    symlink("lib", output.join("lib64")).unwrap();
    let package = from_output_roots([&output]).unwrap();
    assert_eq!(package.library_dirs, [output.join("lib")]);
    assert_eq!(package.pkg_config_dirs, [output.join("lib/pkgconfig")]);
    // A file link is never a search directory, even outside the output.
    fs::write(temp.path().join("header.h"), "").unwrap();
    symlink(temp.path().join("header.h"), output.join("include")).unwrap();
    assert_eq!(
        from_output_roots([&output]).unwrap().include_dirs,
        [] as [&Path; 0]
    );
    symlink("../..", output.join("lib/cmake")).unwrap();
    assert_eq!(
        from_output_roots([&output]).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
}

#[cfg(unix)]
#[test]
fn runtime_paths_are_literal_linker_arguments() {
    use jdix_env::rpath_args;
    use std::ffi::OsString;
    let mut package = PackageEnvironment {
        runtime_dirs: vec!["/with spaces,commas".into(); 2],
        ..Default::default()
    };
    assert_eq!(
        rpath_args(std::slice::from_ref(&package)).unwrap(),
        ["-Xlinker", "-rpath", "-Xlinker", "/with spaces,commas"].map(OsString::from)
    );
    for path in ["/split:here", "/expand/$ORIGIN", "relative", "/bad\0path"] {
        package.runtime_dirs = vec![path.into()];
        assert_eq!(
            rpath_args(std::slice::from_ref(&package))
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
    }
}

#[cfg(unix)]
#[test]
fn closure_links_resolve_only_into_listed_objects() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let prefix = temp.path().canonicalize().unwrap();
    let (output, sibling, other) = (prefix.join("a"), prefix.join("b"), prefix.join("c"));
    fs::create_dir_all(sibling.join("lib/pkgconfig")).unwrap();
    fs::create_dir_all(other.join("include")).unwrap();
    fs::create_dir(&output).unwrap();
    symlink(sibling.join("lib"), output.join("lib")).unwrap();

    // Plain discovery keeps every directory link inside its own output.
    assert_eq!(
        from_output_roots([&output]).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    let package = from_closure_roots([&output], [&output, &sibling]).unwrap();
    assert_eq!(package.library_dirs, [sibling.join("lib")]);
    assert_eq!(package.runtime_dirs, [sibling.join("lib")]);
    assert_eq!(package.pkg_config_dirs, [sibling.join("lib/pkgconfig")]);
    assert!(package.cmake_prefixes.is_empty());

    // A dangling link names no directory.
    symlink("missing", output.join("lib64")).unwrap();
    assert_eq!(
        from_closure_roots([&output], [&output, &sibling])
            .unwrap()
            .library_dirs,
        [sibling.join("lib")]
    );

    // An object outside the listed closure is still refused.
    symlink(other.join("include"), output.join("include")).unwrap();
    assert_eq!(
        from_closure_roots([&output], [&output, &sibling])
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );
    assert!(from_closure_roots([&output], [Path::new("relative")]).is_err());
}

// nixpkgs' `buildFHSEnv` links to the folders in `/usr`, which are the user's.
#[cfg(unix)]
#[test]
fn fhs_links_are_no_search_directories() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let output = temp.path().canonicalize().unwrap().join("output");
    fs::create_dir_all(output.join("include")).unwrap();
    fs::create_dir(output.join("usr")).unwrap();
    symlink("/usr/lib64", output.join("usr/lib")).unwrap();
    for (lib, lib64) in [
        ("/usr/lib", "/usr/lib64"),
        // Also by way of another link in the package.
        ("/usr/lib", "lib"),
        ("usr/lib", "/usr/lib64"),
    ] {
        symlink(lib, output.join("lib")).unwrap();
        symlink(lib64, output.join("lib64")).unwrap();
        for package in [
            from_output_roots([&output]).unwrap(),
            from_closure_roots([&output], [&output]).unwrap(),
        ] {
            let include_dirs = vec![output.join("include")];
            let expected = PackageEnvironment {
                include_dirs,
                ..Default::default()
            };
            assert_eq!(package, expected, "{lib} {lib64}");
        }
        fs::remove_file(output.join("lib")).unwrap();
        fs::remove_file(output.join("lib64")).unwrap();
    }
    // Any other folder of the system is still an error.
    symlink("/usr", output.join("lib")).unwrap();
    assert!(from_output_roots([&output]).is_err());
}
