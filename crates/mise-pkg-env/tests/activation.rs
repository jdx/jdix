use mise_pkg_core::PackageEnvironment;
use mise_pkg_env::{activation, build_flags};
use std::collections::BTreeMap;
use std::env::join_paths;
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

fn dir(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(name)
}

#[test]
fn scoped_paths_precede_user_paths_and_reactivation_is_stable() {
    let project = PackageEnvironment {
        pkg_config_dirs: vec![dir("project"), dir("shared")],
        cmake_prefixes: vec![dir("project")],
        runtime_dirs: vec![dir("runtime")],
        include_dirs: vec![dir("headers")],
        library_dirs: vec![dir("libs")],
    };
    let task = PackageEnvironment {
        pkg_config_dirs: vec![dir("task"), dir("shared")],
        cmake_prefixes: vec![dir("task")],
        ..Default::default()
    };
    let inherited = BTreeMap::from([
        (
            "PKG_CONFIG_PATH".into(),
            join_paths([dir("user"), dir("shared"), dir("user")]).unwrap(),
        ),
        (
            "CMAKE_PREFIX_PATH".into(),
            join_paths([dir("user")]).unwrap(),
        ),
        ("CPPFLAGS".into(), OsString::from("-DDEBUG")),
        ("PATH".into(), dir("bin").into()),
    ]);
    let scoped = [task, project];
    let expected = BTreeMap::from([
        (
            "PKG_CONFIG_PATH".into(),
            join_paths([dir("task"), dir("shared"), dir("project"), dir("user")]).unwrap(),
        ),
        (
            "PKG_CONFIG_LIBDIR".into(),
            join_paths([dir("task"), dir("shared"), dir("project")]).unwrap(),
        ),
        (
            "CMAKE_PREFIX_PATH".into(),
            join_paths([dir("task"), dir("project"), dir("user")]).unwrap(),
        ),
    ]);
    assert_eq!(activation(&scoped, &inherited).unwrap(), expected);
    assert_eq!(activation(&scoped, &expected).unwrap(), expected);
    assert_eq!(
        activation(&scoped[1..], &inherited).unwrap()[OsStr::new("CMAKE_PREFIX_PATH")],
        join_paths([dir("project"), dir("user")]).unwrap()
    );
    assert!(activation(&[], &inherited).unwrap().is_empty());
}

#[test]
fn package_pkg_config_dirs_replace_the_default_search_path() {
    let package = PackageEnvironment {
        pkg_config_dirs: vec![dir("private")],
        ..Default::default()
    };
    let overrides = activation(std::slice::from_ref(&package), &BTreeMap::new()).unwrap();
    assert_eq!(overrides[OsStr::new("PKG_CONFIG_LIBDIR")], dir("private"));
    // An explicit search path, e.g. a sysroot's, stays after the packages.
    for (value, expected) in [
        (
            join_paths([dir("sysroot")]).unwrap(),
            vec![dir("private"), dir("sysroot")],
        ),
        (OsString::new(), vec![dir("private")]),
    ] {
        let inherited = BTreeMap::from([("PKG_CONFIG_LIBDIR".into(), value)]);
        assert_eq!(
            activation(std::slice::from_ref(&package), &inherited).unwrap()
                [OsStr::new("PKG_CONFIG_LIBDIR")],
            join_paths(expected).unwrap()
        );
    }
    let keys: Vec<_> = activation(
        &[PackageEnvironment {
            pkg_config_dirs: vec![dir("private")],
            cmake_prefixes: vec![dir("private")],
            ..Default::default()
        }],
        &BTreeMap::new(),
    )
    .unwrap()
    .into_keys()
    .collect();
    let mut variables = mise_pkg_env::VARIABLES.map(OsString::from).to_vec();
    variables.sort();
    assert_eq!(keys, variables);
}

#[test]
fn build_flags_are_individual_arguments_and_never_activated() {
    let package = PackageEnvironment {
        include_dirs: vec![dir("my headers"), dir("my headers")],
        library_dirs: vec![dir("my libs")],
        runtime_dirs: vec![dir("runtime")],
        ..Default::default()
    };
    let packages = [package];
    let flags = build_flags(&packages).unwrap();
    assert_eq!(
        flags.cppflags,
        [OsString::from(format!("-I{}", dir("my headers").display()))]
    );
    assert_eq!(
        flags.ldflags,
        [OsString::from(format!("-L{}", dir("my libs").display()))]
    );
    assert!(activation(&packages, &BTreeMap::new()).unwrap().is_empty());
}

#[test]
fn invalid_package_entries_fail_instead_of_changing_the_search_scope() {
    for path in [
        PathBuf::new(),
        "relative".into(),
        dir("a\0b"),
        dir(if cfg!(windows) { "a\"b" } else { "a:b" }),
    ] {
        let package = PackageEnvironment {
            pkg_config_dirs: vec![path],
            ..Default::default()
        };
        assert!(activation(&[package], &BTreeMap::new()).is_err());
    }
}

#[test]
fn rejects_ambiguous_semicolons_in_discovery_paths() {
    let mut package = PackageEnvironment {
        cmake_prefixes: vec![dir("one;two")],
        ..Default::default()
    };
    assert!(activation(std::slice::from_ref(&package), &BTreeMap::new()).is_err());
    package.pkg_config_dirs = std::mem::take(&mut package.cmake_prefixes);
    assert_eq!(
        activation(&[package], &BTreeMap::new()).is_err(),
        cfg!(windows)
    );
}

#[cfg(unix)]
#[test]
fn inherited_paths_need_not_be_utf8() {
    use std::os::unix::ffi::OsStringExt;
    let raw = OsString::from_vec(b"/user/\xff".to_vec());
    let package = PackageEnvironment {
        cmake_prefixes: vec![dir("native")],
        ..Default::default()
    };
    let inherited = BTreeMap::from([("CMAKE_PREFIX_PATH".into(), raw.clone())]);
    assert_eq!(
        activation(&[package], &inherited).unwrap()[OsStr::new("CMAKE_PREFIX_PATH")],
        join_paths([dir("native"), raw.into()]).unwrap()
    );
}

#[test]
fn inherited_key_casing_follows_the_host_environment() {
    let package = PackageEnvironment {
        pkg_config_dirs: vec![dir("private")],
        cmake_prefixes: vec![dir("private")],
        ..Default::default()
    };
    let inherited = BTreeMap::from([
        ("Pkg_Config_Path".into(), dir("user").into()),
        ("Cmake_Prefix_Path".into(), dir("user").into()),
    ]);
    let overrides = activation(&[package], &inherited).unwrap();
    for key in ["Pkg_Config_Path", "Cmake_Prefix_Path"] {
        if cfg!(windows) {
            assert_eq!(
                overrides[OsStr::new(key)],
                join_paths([dir("private"), dir("user")]).unwrap()
            );
        } else {
            assert_eq!(
                overrides[OsStr::new(&key.to_ascii_uppercase())],
                dir("private")
            );
        }
    }
}
