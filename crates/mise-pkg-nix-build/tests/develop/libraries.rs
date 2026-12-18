use super::*;
use mise_pkg_nix_build::DevShellLibraries;
use std::fs::File;
use std::os::unix::fs::symlink;

#[test]
fn rejects_replaced_groups_and_escaping_search_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let prefix = tmp.path().join("group");
    fs::create_dir(&prefix).unwrap();
    fs::set_permissions(&prefix, fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir(prefix.join("dev")).unwrap();
    symlink("..", prefix.join("escape")).unwrap();
    symlink(&prefix, tmp.path().join("alias")).unwrap();
    let open = |path: &Path, dirs: &[std::path::PathBuf]| {
        DevShellLibraries::new(path, File::open(&prefix).unwrap(), dirs, &[])
    };
    for bad in ["..", "escape", "dev:bad", "dev/.", "missing", ""] {
        assert!(open(&prefix, &[prefix.join(bad)]).is_err(), "{bad}");
    }
    for path in [
        "/workspace/group",
        "/nix/store",
        "/etc/private",
        "/proc/self",
    ] {
        assert!(open(Path::new(path), &[prefix.join("dev")]).is_err());
    }
    let alias = tmp.path().join("alias");
    assert!(open(&alias, &[alias.join("dev")]).is_err());
    let dirs = [prefix.join("dev")];
    assert!(open(&prefix, &dirs).is_ok());
    assert!(
        DevShellLibraries::new(
            &prefix,
            File::open(&prefix).unwrap(),
            &[],
            std::slice::from_ref(&prefix)
        )
        .is_ok()
    );
    let lease = File::open(&prefix).unwrap();
    fs::rename(&prefix, tmp.path().join("old")).unwrap();
    fs::create_dir_all(&dirs[0]).unwrap();
    fs::set_permissions(&prefix, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(DevShellLibraries::new(&prefix, lease, &dirs, &[]).is_err());
}

#[test]
#[ignore = "requires Linux Bubblewrap, glibc Bash and MISE_PKG_TEST_STATIC_SH pointing to trusted static BusyBox"]
fn libraries_are_read_only_and_scoped_to_one_invocation() {
    let tmp = tempfile::tempdir().unwrap();
    let (closure, objects) = fixture(tmp.path());
    stage_bash(&objects[1]);
    fs::write(
        objects[0].path.join("setup"),
        r#"
set -eu
export PKG_CONFIG_PATH=/shell/pc CMAKE_PREFIX_PATH=/shell/cmake
set -- changed
"#,
    )
    .unwrap();
    let plan = DevShellPlan::new(&closure, &objects).unwrap();
    let checkout = tmp.path().join("project");
    fs::create_dir(&checkout).unwrap();
    let prefix = tmp.path().join("group");
    let dev = prefix.join("dev");
    let pc = dev.join("pkgconfig");
    fs::create_dir_all(&pc).unwrap();
    fs::set_permissions(&prefix, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(pc.join("demo.pc"), "synthetic").unwrap();
    fs::write(tmp.path().join("secret"), "hidden").unwrap();
    let group = DevShellLibraries::new(
        &prefix,
        File::open(&prefix).unwrap(),
        &[pc],
        &[dev, prefix.clone()],
    )
    .unwrap();
    let path = prefix.to_str().unwrap();
    let argv = [
        "/bin/sh",
        "-ec",
        r#"
[[ $PKG_CONFIG_PATH == "$1/dev/pkgconfig:/shell/pc" && $CMAKE_PREFIX_PATH == "$1/dev:$1:/shell/cmake" ]]
[[ $(<"$1/dev/pkgconfig/demo.pc") == synthetic && ! -e $1/../secret ]]
[[ ! -v shellHook && ! -v LD_LIBRARY_PATH && ! -v LIBRARY_PATH && ! -v LDFLAGS ]]
[[ $2 == '$(exit 99)' && $# == 2 ]]
if (echo bad > "$1/write") 2>/dev/null; then exit 90; fi
"#,
        "sh",
        path,
        "$(exit 99)",
    ];
    assert!(
        plan.status_trusted_in_with_libraries(&argv, &checkout, Path::new(""), &group)
            .unwrap()
            .success()
    );
    let plain = [
        "/bin/sh",
        "-ec",
        r#"[[ ! -e $1 && $PKG_CONFIG_PATH == /shell/pc && $CMAKE_PREFIX_PATH == /shell/cmake ]]"#,
        "sh",
        path,
    ];
    assert!(
        plan.status_trusted_in(&plain, &checkout, Path::new(""))
            .unwrap()
            .success()
    );
}
