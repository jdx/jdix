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
fn a_group_without_pc_files_keeps_its_directories() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    fs::create_dir_all(root.join("out/lib/pkgconfig")).unwrap();
    let env = PackageEnvironment {
        pkg_config_dirs: vec![root.join("out/lib/pkgconfig")],
        ..Default::default()
    };
    let overlay = pkg_config_overlay(&env, &root.join("overlay")).unwrap();
    assert_eq!(overlay, env);
    // Its absence tells a later reader to use the outputs' own directories.
    assert!(!root.join("overlay").exists());
}

#[test]
fn files_that_cant_be_copied_faithfully_keep_the_original_directories() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    // No pkg-config implementation reads a `$` in ${pcfiledir} back the same.
    let pinned = root.join("o$ut/lib/pkgconfig");
    write(&root.join("a/lib/pkgconfig/a.pc"), "Libs: -L/a -la\n");
    write(
        &pinned.join("p.pc"),
        "prefix=${pcfiledir}/../..\nLibs: -lp\n",
    );
    let env = PackageEnvironment {
        pkg_config_dirs: vec![root.join("a/lib/pkgconfig"), pinned.clone()],
        ..Default::default()
    };
    let dest = root.join("overlay");
    assert_eq!(pkg_config_overlay(&env, &dest).unwrap(), env);
    assert!(!dest.exists());
    // Without a reference the same directory is fine.
    write(&pinned.join("p.pc"), "Libs: -lp\n");
    assert_ne!(pkg_config_overlay(&env, &dest).unwrap(), env);
    fs::set_permissions(&dest, fs::Permissions::from_mode(0o755)).unwrap();

    let big = root.join("big/lib/pkgconfig");
    write(&big.join("big.pc"), &"#".repeat((1 << 20) + 1));
    let env = PackageEnvironment {
        pkg_config_dirs: vec![root.join("a/lib/pkgconfig"), big],
        ..Default::default()
    };
    let dest = root.join("overlay2");
    assert_eq!(pkg_config_overlay(&env, &dest).unwrap(), env);
    assert!(!dest.exists());
}

#[test]
fn shadowed_files_are_never_read() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let first = root.join("a/lib/pkgconfig");
    let second = root.join("b/lib/pkgconfig");
    write(&first.join("x.pc"), "Libs: -lx\n");
    write(&second.join("x.pc"), &"#".repeat((1 << 20) + 1));
    let env = PackageEnvironment {
        pkg_config_dirs: vec![first, second],
        ..Default::default()
    };
    let dest = root.join("overlay");
    let overlay = pkg_config_overlay(&env, &dest).unwrap();
    assert_eq!(overlay.pkg_config_dirs, std::slice::from_ref(&dest));
    assert_eq!(
        fs::read_to_string(dest.join("x.pc")).unwrap(),
        "Libs: -lx\n"
    );
    fs::set_permissions(&dest, fs::Permissions::from_mode(0o755)).unwrap();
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
fn links_outside_the_group_keep_the_original_directories() {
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
    // ok.pc is written first; the partial overlay is removed again, and
    // nothing from outside the group is copied.
    assert_eq!(
        pkg_config_overlay(&env, &root.join("overlay")).unwrap(),
        env
    );
    assert!(!root.join("overlay").exists());
    assert!(!root.join(".pkg-config-overlay.partial").exists());
    // A trailing separator names the same directory.
    fs::remove_file(pc_secret(&root)).unwrap();
    let dest = format!("{}/overlay/", root.display());
    let overlay = pkg_config_overlay(&env, Path::new(&dest)).unwrap();
    assert_eq!(overlay.pkg_config_dirs.len(), 1);
    assert!(root.join("overlay/ok.pc").exists());
    fs::set_permissions(root.join("overlay"), fs::Permissions::from_mode(0o755)).unwrap();
}

fn pc_secret(root: &Path) -> std::path::PathBuf {
    root.join("out/lib/pkgconfig/secret.pc")
}

#[test]
fn a_link_loop_keeps_the_original_directories() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let pc = root.join("out/lib/pkgconfig");
    write(&pc.join("a.pc"), "Libs: -L/a -la\n");
    symlink("loop.pc", pc.join("loop.pc")).unwrap();
    let env = PackageEnvironment {
        pkg_config_dirs: vec![pc],
        ..Default::default()
    };
    assert_eq!(
        pkg_config_overlay(&env, &root.join("overlay")).unwrap(),
        env
    );
    assert!(!root.join("overlay").exists());
    assert!(!root.join(".pkg-config-overlay.partial").exists());
}

#[test]
fn relative_paths_and_a_pkgconfig_name_are_refused() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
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
