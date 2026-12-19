#![cfg(unix)]

use mise_pkg_core::PackageEnvironment;
use mise_pkg_env::pkg_config_overlay;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;

fn write(path: &Path, contents: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

#[test]
fn first_file_of_each_name_wins_in_search_order() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let first = root.join("a/lib/pkgconfig");
    let second = root.join("b/share/pkgconfig");
    write(&first.join("x.pc"), "Libs: -L/a/lib -lx\n");
    write(&second.join("x.pc"), "Libs: -L/b/lib -lx\n");
    write(&second.join("y.pc"), "Libs: -ly\n");
    write(&second.join("notes.txt"), "");
    write(&second.join(".pc"), "");
    fs::create_dir(second.join("dir.pc")).unwrap();
    symlink("y.pc", second.join("alias.pc")).unwrap();
    symlink("missing.pc", second.join("dangling.pc")).unwrap();
    let env = PackageEnvironment {
        pkg_config_dirs: vec![first, second],
        library_dirs: vec![root.join("a/lib")],
        ..Default::default()
    };
    let dest = root.join("overlay");
    let overlay = pkg_config_overlay(&env, &dest).unwrap();
    assert_eq!(overlay.pkg_config_dirs, std::slice::from_ref(&dest));
    assert_eq!(overlay.library_dirs, env.library_dirs);
    let mut names: Vec<_> = fs::read_dir(&dest)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["alias.pc", "x.pc", "y.pc"]);
    assert_eq!(
        fs::read_to_string(dest.join("x.pc")).unwrap(),
        "Libs: -L/a/lib -lx -Wl,-rpath,/a/lib\n"
    );
    assert_eq!(
        fs::read_to_string(dest.join("alias.pc")).unwrap(),
        "Libs: -ly\n"
    );
    assert!(
        !fs::symlink_metadata(dest.join("alias.pc"))
            .unwrap()
            .is_symlink()
    );
    assert_eq!(
        fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
        0o555
    );
    assert_eq!(
        fs::metadata(dest.join("x.pc"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o444
    );
    // The destination is never reused.
    assert!(pkg_config_overlay(&env, &dest).is_err());
    fs::set_permissions(&dest, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn a_group_without_pc_files_has_no_pkg_config_directory() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    fs::create_dir_all(root.join("out/lib/pkgconfig")).unwrap();
    let env = PackageEnvironment {
        pkg_config_dirs: vec![root.join("out/lib/pkgconfig")],
        ..Default::default()
    };
    let overlay = pkg_config_overlay(&env, &root.join("overlay")).unwrap();
    assert!(overlay.pkg_config_dirs.is_empty());
    // Its absence tells a later reader that the group adds no directory.
    assert!(!root.join("overlay").exists());
}

#[test]
fn links_may_point_into_another_pkg_config_directory_of_the_group() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let dev = root.join("dev/lib/pkgconfig");
    let out = root.join("out/share/pkgconfig");
    write(&out.join("real.pc"), "Libs: -lreal\n");
    fs::create_dir_all(&dev).unwrap();
    symlink(out.join("real.pc"), dev.join("alias.pc")).unwrap();
    let env = PackageEnvironment {
        pkg_config_dirs: vec![dev, out],
        ..Default::default()
    };
    let dest = root.join("overlay");
    pkg_config_overlay(&env, &dest).unwrap();
    assert_eq!(
        fs::read_to_string(dest.join("alias.pc")).unwrap(),
        "Libs: -lreal\n"
    );
    fs::set_permissions(&dest, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn links_outside_the_group_and_relative_paths_are_refused() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let pc = root.join("out/lib/pkgconfig");
    // Inside the same output, but not in one of the group's directories.
    write(&root.join("out/secret.pc"), "Libs: -lsecret\n");
    write(&pc.join("ok.pc"), "Libs: -lok\n");
    symlink(root.join("out/secret.pc"), pc.join("secret.pc")).unwrap();
    let env = PackageEnvironment {
        pkg_config_dirs: vec![pc],
        ..Default::default()
    };
    assert!(pkg_config_overlay(&env, &root.join("overlay")).is_err());
    assert!(!root.join("overlay").exists());
    assert!(pkg_config_overlay(&PackageEnvironment::default(), Path::new("relative")).is_err());
    assert!(pkg_config_overlay(&PackageEnvironment::default(), &root.join("pkgconfig")).is_err());
    assert!(!root.join("pkgconfig").exists());
    let relative = PackageEnvironment {
        pkg_config_dirs: vec!["relative".into()],
        ..Default::default()
    };
    assert!(pkg_config_overlay(&relative, &root.join("other")).is_err());
    assert!(!root.join("other").exists());
}
