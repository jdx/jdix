use super::{Path, Report, StoreObject, fs, input, private, relocate, support, symlink};
use crate::{check_reusable_prefix, check_reusable_tree, tree, verify_relocated};
use std::os::unix::fs::{MetadataExt, PermissionsExt};

// Probe the clean fixture independently so an unexpected verification
// failure on a supported host cannot turn a positive test into a skip.
pub(super) fn supports_reuse(prefix: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{AtFlags, CWD, StatxFlags, statx};
        let id = StatxFlags::MNT_ID;
        if !statx(CWD, prefix, AtFlags::SYMLINK_NOFOLLOW, id)
            .is_ok_and(|info| info.stx_mask & id.bits() != 0)
        {
            return false;
        }
    }
    rustix::fs::llistxattr(prefix, &mut [0; 1][..]) == Ok(0)
}

pub(super) fn check_reuse(prefix: &Path, verified: std::io::Result<Report>, expected: &Report) {
    if supports_reuse(prefix) {
        assert_eq!(&verified.unwrap(), expected);
    } else {
        assert!(verified.is_err());
    }
}

/// Check the sealed mode, then let the owner write.
fn writable(path: &Path, sealed: u32) {
    assert_eq!(path.symlink_metadata().unwrap().mode() & 0o7777, sealed);
    let mode = if path.is_dir() { 0o755 } else { 0o644 };
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn objects() -> [StoreObject; 2] {
    ['1', '2'].map(|id| StoreObject {
        store_path: format!("/nix/store/{}-synthetic", id.to_string().repeat(32)),
        nar_hash: format!("sha256:{}", "0".repeat(52)),
    })
}

#[test]
fn compares_rewritten_elf_links_and_file_objects_without_changing_them() {
    let source = private();
    let output = private();
    let objects = objects();
    let [program, loader] = &objects;
    let root = input(source.path(), program);
    fs::create_dir(&root).unwrap();
    let elf = support::elf(&loader.store_path, &format!("{}/lib", program.store_path));
    fs::write(root.join("tool"), elf).unwrap();
    symlink(&loader.store_path, root.join("loader")).unwrap();
    fs::write(input(source.path(), loader), vec![7; 32769]).unwrap();

    let prefix = output.path();
    let mut report = relocate(source.path(), prefix, prefix, &objects).unwrap();
    assert_eq!(report.elf_files_changed, 1);
    let verify = || verify_relocated(source.path(), prefix, &objects);
    let file = report.objects[1].path.clone();
    let inode = file.metadata().unwrap().ino();
    check_reuse(prefix, verify(), &report);
    assert_eq!(file.metadata().unwrap().ino(), inode);

    // A matching digest in an edited local report cannot vouch for a file.
    let mut changed = fs::read(&file).unwrap();
    *changed.last_mut().unwrap() = 8;
    writable(&file, 0o444);
    fs::write(&file, &changed).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
    report.objects[1].tree_sha256 = tree::digest(&file, 0).unwrap();
    report.verify_at(prefix).unwrap();
    assert!(verify().is_err());
    assert_eq!(fs::read(file).unwrap(), changed);
}

#[test]
fn checks_exact_aliases_entries_modes_and_raw_link_targets() {
    let source = private();
    let output = private();
    let objects = objects();
    for object in &objects {
        let root = input(source.path(), object);
        fs::create_dir(&root).unwrap();
        fs::write(root.join("file"), b"data").unwrap();
        symlink("file", root.join("link")).unwrap();
    }
    let prefix = output.path();
    let report = relocate(source.path(), prefix, prefix, &objects).unwrap();
    let root = &report.objects[0].path;
    let file = root.join("file");
    let verify = || verify_relocated(source.path(), prefix, &objects);
    // Relocation left the object read-only. An edit below first restores
    // the owner's write access, which verification also rejects, so each
    // check seals the directory again before verifying.
    let set = |path: &Path, mode| fs::set_permissions(path, fs::Permissions::from_mode(mode));
    writable(root, 0o555);
    assert!(verify().is_err());
    for dir in [prefix, root] {
        let extra = dir.join("extra");
        fs::write(&extra, b"").unwrap();
        set(root, 0o555).unwrap();
        assert!(verify().is_err());
        set(root, 0o755).unwrap();
        fs::remove_file(extra).unwrap();
    }
    set(root, 0o555).unwrap();
    check_reuse(prefix, verify(), &report);
    for mode in [0o644, 0o555, 0o400] {
        fs::set_permissions(&file, fs::Permissions::from_mode(mode)).unwrap();
        assert!(verify().is_err());
    }
    fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
    let outside = source.path().join("outside");
    fs::hard_link(&file, &outside).unwrap();
    assert!(verify().is_err());
    fs::remove_file(outside).unwrap();
    check_reuse(prefix, verify(), &report);
    // Moving a directory to another parent rewrites its `..` entry.
    writable(root, 0o555);
    let moved = source.path().join("moved");
    fs::rename(root, &moved).unwrap();
    symlink(&moved, root).unwrap();
    set(&moved, 0o555).unwrap();
    assert!(verify().is_err());
    set(&moved, 0o755).unwrap();
    fs::remove_file(root).unwrap();
    fs::rename(&moved, root).unwrap();
    set(root, 0o555).unwrap();
    check_reuse(prefix, verify(), &report);
    writable(root, 0o555);
    let link = root.join("link");
    fs::remove_file(&link).unwrap();
    symlink("file/", &link).unwrap();
    set(root, 0o555).unwrap();
    assert!(verify().is_err());
    set(root, 0o755).unwrap();
    fs::remove_file(&link).unwrap();
    symlink("file", &link).unwrap();
    fs::remove_file(&file).unwrap();
    set(root, 0o555).unwrap();
    assert!(verify().is_err());
    set(root, 0o755).unwrap();
    symlink(input(source.path(), &objects[0]).join("file"), &file).unwrap();
    set(root, 0o555).unwrap();
    assert!(verify().is_err());
    assert!(file.is_symlink());
}

#[test]
fn rejects_additional_file_metadata() {
    use rustix::fs::{XattrFlags, setxattr};

    let source = private();
    let output = private();
    let objects = objects();
    for object in &objects {
        fs::write(input(source.path(), object), b"inert").unwrap();
    }
    let prefix = output.path();
    let report = relocate(source.path(), prefix, prefix, &objects).unwrap();
    let file = &report.objects[0].path;
    if !supports_reuse(prefix) {
        assert!(verify_relocated(source.path(), prefix, &objects).is_err());
        return;
    }
    // A read-only file accepts no user attributes from its owner. Root
    // bypasses the mode, as in CI containers.
    if !rustix::process::geteuid().is_root() {
        assert!(setxattr(file, "user.test", b"extra", XattrFlags::CREATE).is_err());
    }
    writable(file, 0o444);
    let set = setxattr(file, "user.test", b"extra", XattrFlags::CREATE);
    fs::set_permissions(file, fs::Permissions::from_mode(0o444)).unwrap();
    match set {
        Ok(()) => (),
        Err(rustix::io::Errno::NOTSUP) => return,
        Err(e) => panic!("cannot set fixture attribute: {e}"),
    }
    assert_eq!(
        verify_relocated(source.path(), prefix, &objects)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::InvalidData
    );
}

#[test]
fn compares_every_byte_before_a_host_label_stops_reuse() {
    use std::io::ErrorKind;

    let source = private();
    let output = private();
    let objects = objects();
    for object in &objects {
        fs::write(input(source.path(), object), b"inert").unwrap();
    }
    let prefix = output.path();
    let report = relocate(source.path(), prefix, prefix, &objects).unwrap();
    if !supports_reuse(prefix) {
        return;
    }
    // As if the host had labeled every file: SELinux on Linux, provenance
    // on macOS.
    let verify = || {
        tree::LABELED.set(true);
        let verified = verify_relocated(source.path(), prefix, &objects);
        tree::LABELED.set(false);
        verified
    };
    // Unchanged, the label alone stops reuse.
    assert_eq!(verify().unwrap_err().kind(), ErrorKind::Unsupported);
    // Edited under the label, the difference is reported as an edit.
    let file = &report.objects[0].path;
    writable(file, 0o444);
    fs::write(file, b"edit!").unwrap();
    fs::set_permissions(file, fs::Permissions::from_mode(0o444)).unwrap();
    let err = verify().unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData, "{err}");
    assert!(err.to_string().contains("relocation mismatch"), "{err}");
}

#[cfg(target_os = "macos")]
fn chflags(flag: &str, path: &Path) {
    let status = std::process::Command::new("/usr/bin/chflags")
        .args(["-h", flag])
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success());
}

#[cfg(target_os = "macos")]
#[test]
fn rejects_file_flags() {
    let source = private();
    let output = private();
    let objects = objects();
    for object in &objects {
        fs::write(input(source.path(), object), b"inert").unwrap();
    }
    let prefix = output.path();
    let report = relocate(source.path(), prefix, prefix, &objects).unwrap();
    let verify = || verify_relocated(source.path(), prefix, &objects);
    check_reuse(prefix, verify(), &report);
    if !supports_reuse(prefix) {
        return;
    }
    let file = &report.objects[0].path;
    chflags("nodump", file);
    assert_eq!(
        verify().unwrap_err().kind(),
        std::io::ErrorKind::InvalidData
    );
    chflags("dump", file);
    check_reuse(prefix, verify(), &report);
}

// Reuse signs each image on a private copy, which holds a directory open
// until its group is signed. A group ends before a subdirectory, so the
// copies never pile up with depth.
#[cfg(target_os = "macos")]
#[test]
fn signs_reused_copies_before_descending() {
    use std::process::Command;
    // Reuse signs a copy only for an image codesign signs.
    let _codesign = crate::binary::force_codesign();
    let source = private();
    let output = private();
    let objects = objects();
    let [program, library] = &objects;
    let image = source.path().join("image");
    fs::write(source.path().join("main.c"), "int main(void) { return 0; }").unwrap();
    let built = Command::new("/usr/bin/cc")
        .arg(source.path().join("main.c"))
        .arg("-o")
        .arg(&image)
        .arg(format!("-Wl,-rpath,{}/lib", library.store_path))
        .status()
        .unwrap();
    assert!(built.success());
    // Each level holds an image, then a directory with the next level.
    let mut dir = input(source.path(), program);
    for _ in 0..6 {
        fs::create_dir_all(dir.join("b")).unwrap();
        fs::copy(&image, dir.join("a")).unwrap();
        dir = dir.join("b");
    }
    fs::remove_file(&image).unwrap();
    fs::remove_file(source.path().join("main.c")).unwrap();
    fs::write(input(source.path(), library), b"inert").unwrap();
    let prefix = output.path();
    let report = relocate(source.path(), prefix, prefix, &objects).unwrap();
    assert_eq!(report.macho_files_signed, 6);
    crate::binary::LIVE_SCRATCH.with(|(_, peak)| peak.set(0));
    check_reuse(
        prefix,
        verify_relocated(source.path(), prefix, &objects),
        &report,
    );
    let (live, peak) = crate::binary::LIVE_SCRATCH.with(|(live, peak)| (live.get(), peak.get()));
    assert_eq!((live, peak), (0, 1));
}

// Everything created under a directory with an inheritable ACL inherits its
// entries. Relocation clears them, so its own prefixes stay reusable and
// any ACL found later is still a mismatch.
#[cfg(target_os = "macos")]
#[test]
fn clears_inherited_access_control_lists() {
    use std::process::Command;
    let source = private();
    let objects = objects();
    let [program, library] = &objects;
    let root = input(source.path(), program);
    fs::create_dir_all(root.join("share")).unwrap();
    fs::write(root.join("share/data"), b"inert").unwrap();
    symlink("share/data", root.join("link")).unwrap();
    fs::write(input(source.path(), library), b"inert").unwrap();
    let user = Command::new("/usr/bin/id").arg("-un").output().unwrap();
    let user = String::from_utf8(user.stdout).unwrap();
    let parent = private();
    let entry = format!(
        "user:{} allow list,add_file,file_inherit,directory_inherit",
        user.trim()
    );
    let status = Command::new("/bin/chmod")
        .args(["+a", &entry])
        .arg(parent.path())
        .status();
    assert!(status.unwrap().success());
    let prefix = parent.path().join("p");
    fs::create_dir(&prefix).unwrap();
    fs::set_permissions(&prefix, fs::Permissions::from_mode(0o700)).unwrap();
    let acl = |path: &Path| exacl::getfacl(path, exacl::AclOption::SYMLINK_ACL).unwrap();
    // The prefix inherited the entry, as anything created there would.
    assert!(!acl(&prefix).is_empty());
    let report = relocate(source.path(), &prefix, &prefix, &objects).unwrap();
    let mut pending = vec![prefix.clone()];
    let mut seen = 0;
    while let Some(path) = pending.pop() {
        assert!(acl(&path).is_empty(), "{}", path.display());
        seen += 1;
        if path.symlink_metadata().unwrap().is_dir() {
            for entry in fs::read_dir(&path).unwrap() {
                pending.push(entry.unwrap().path());
            }
        }
    }
    // The prefix, both objects, the directory, the file and the link.
    assert_eq!(seen, 6);
    check_reuse(
        &prefix,
        verify_relocated(source.path(), &prefix, &objects),
        &report,
    );
    crate::remove_tree(&prefix).unwrap();
}

// An ACL entry can let another user write to a prefix whose mode bits look
// sealed. Any entry, on a file, a directory or a link, is a mismatch.
#[cfg(target_os = "macos")]
#[test]
fn rejects_access_control_lists() {
    use std::process::Command;
    let source = private();
    let output = private();
    let objects = objects();
    let [program, library] = &objects;
    let root = input(source.path(), program);
    fs::create_dir_all(root.join("share")).unwrap();
    fs::write(root.join("share/data"), b"inert").unwrap();
    symlink("share/data", root.join("link")).unwrap();
    fs::write(input(source.path(), library), b"inert").unwrap();
    let prefix = output.path();
    let report = relocate(source.path(), prefix, prefix, &objects).unwrap();
    let verify = || verify_relocated(source.path(), prefix, &objects);
    check_reuse(prefix, verify(), &report);
    if !supports_reuse(prefix) {
        return;
    }
    let acl = |op: &str, path: &Path| {
        let mut chmod = Command::new("/bin/chmod");
        // -h acts on a link itself.
        if path.is_symlink() {
            chmod.arg("-h");
        }
        let status = chmod.arg(op).arg("everyone allow write").arg(path).status();
        assert!(status.unwrap().success());
    };
    let root = &report.objects[0].path;
    for path in [
        root.clone(),
        root.join("share"),
        root.join("share/data"),
        root.join("link"),
        report.objects[1].path.clone(),
    ] {
        acl("+a", &path);
        assert_eq!(
            verify().unwrap_err().kind(),
            std::io::ErrorKind::InvalidData,
            "{}",
            path.display()
        );
        acl("-a", &path);
        check_reuse(prefix, verify(), &report);
    }
}

// Relocation signs every rewritten Mach-O image. Reuse signs a private copy
// and compares, leaving the prefix as it was, and a different signature
// over the same code is a mismatch.
#[cfg(target_os = "macos")]
#[test]
fn reproduces_signed_images_without_changing_them() {
    use std::process::Command;
    let source = private();
    let output = private();
    let objects = objects();
    let [program, library] = &objects;
    let root = input(source.path(), program);
    fs::create_dir_all(root.join("bin")).unwrap();
    let main = source.path().join("main.c");
    fs::write(&main, "int main(void) { return 0; }").unwrap();
    // Two images, signed together.
    for name in ["tool", "other"] {
        let built = Command::new("/usr/bin/cc")
            .arg(&main)
            .arg("-o")
            .arg(root.join("bin").join(name))
            .arg(format!("-Wl,-rpath,{}/lib", library.store_path))
            .status()
            .unwrap();
        assert!(built.success());
    }
    fs::remove_file(main).unwrap();
    fs::write(input(source.path(), library), b"inert").unwrap();

    let prefix = output.path();
    let report = relocate(source.path(), prefix, prefix, &objects).unwrap();
    assert_eq!(report.macho_files_signed, 2);
    let verify = || verify_relocated(source.path(), prefix, &objects);
    let file = report.objects[0].path.join("bin/tool");
    let before = (fs::read(&file).unwrap(), file.metadata().unwrap().ino());
    check_reuse(prefix, verify(), &report);
    assert_eq!(
        (fs::read(&file).unwrap(), file.metadata().unwrap().ino()),
        before
    );
    if !supports_reuse(prefix) {
        return;
    }
    // codesign replaces the file through its directory.
    let dir = file.parent().unwrap();
    writable(dir, 0o555);
    writable(&file, 0o555);
    let signed = Command::new("/usr/bin/codesign")
        .args([
            "--force",
            "--sign",
            "-",
            "--identifier",
            "org.example.other",
        ])
        .arg(&file)
        .status()
        .unwrap();
    assert!(signed.success());
    for path in [&file, dir] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o555)).unwrap();
    }
    assert_ne!(fs::read(&file).unwrap(), before.0);
    assert_eq!(
        verify().unwrap_err().kind(),
        std::io::ErrorKind::InvalidData
    );
}

#[test]
fn verifies_trees_relocated_from_separate_directories() {
    use crate::{relocate_trees, verify_relocated_trees};
    let sources = private();
    let output = private();
    let objects = objects();
    let [program, library] = &objects;
    let root = sources.path().join("program");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("config"), format!("{}/lib\n", library.store_path)).unwrap();
    let file = sources.path().join("library");
    fs::write(&file, b"inert").unwrap();
    let trees = [(program.clone(), root), (library.clone(), file)];
    let prefix = output.path();
    let report = relocate_trees(&trees, prefix, prefix).unwrap();
    let verify = || verify_relocated_trees(&trees, prefix);
    check_reuse(prefix, verify(), &report);
    // Each object is compared with its own tree.
    let swapped = [
        (program.clone(), trees[1].1.clone()),
        (library.clone(), trees[0].1.clone()),
    ];
    assert!(verify_relocated_trees(&swapped, prefix).is_err());
    let config = report.objects[0].path.join("config");
    writable(&config, 0o444);
    fs::write(&config, format!("{}/lib\n", library.store_path)).unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o444)).unwrap();
    assert!(verify().is_err());
}

// Files are compared on several threads, but the failure reported is the
// first in walk order, as when comparing each file in turn: here a changed
// file before a missing one and an extra name.
#[test]
fn reports_the_first_mismatch_in_walk_order() {
    let source = private();
    let output = private();
    let objects = objects();
    let root = input(source.path(), &objects[0]);
    for dir in ["a", "b", "c"] {
        fs::create_dir_all(root.join(dir)).unwrap();
        for i in 0..40 {
            fs::write(root.join(format!("{dir}/{i:02}")), [b'x'; 64]).unwrap();
        }
    }
    fs::write(input(source.path(), &objects[1]), b"inert").unwrap();
    let prefix = output.path();
    let report = relocate(source.path(), prefix, prefix, &objects).unwrap();
    let verify = || verify_relocated(source.path(), prefix, &objects);
    check_reuse(prefix, verify(), &report);
    if !supports_reuse(prefix) {
        return;
    }
    let tree = &report.objects[0].path;
    let first = tree.join("a/00");
    writable(&first, 0o444);
    let mut bytes = fs::read(&first).unwrap();
    *bytes.last_mut().unwrap() = b'y';
    fs::write(&first, bytes).unwrap();
    fs::set_permissions(&first, fs::Permissions::from_mode(0o444)).unwrap();
    for dir in ["b", "c"] {
        writable(&tree.join(dir), 0o555);
    }
    fs::remove_file(tree.join("b/39")).unwrap();
    fs::write(tree.join("c/extra"), b"").unwrap();
    for dir in ["b", "c"] {
        fs::set_permissions(tree.join(dir), fs::Permissions::from_mode(0o555)).unwrap();
    }
    for _ in 0..10 {
        let error = verify().unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData, "{error}");
        assert!(
            error
                .to_string()
                .ends_with(&format!("relocation mismatch at {}", first.display())),
            "{error}"
        );
    }
}

#[test]
fn a_labeled_or_shared_prefix_is_refused_before_relocating() {
    let prefix = private();
    if !supports_reuse(prefix.path()) {
        return;
    }
    check_reusable_prefix(prefix.path()).unwrap();
    tree::LABELED.set(true);
    let labeled = check_reusable_prefix(prefix.path());
    tree::LABELED.set(false);
    assert_eq!(labeled.unwrap_err().kind(), std::io::ErrorKind::Unsupported);
    fs::set_permissions(prefix.path(), fs::Permissions::from_mode(0o750)).unwrap();
    assert!(check_reusable_prefix(prefix.path()).is_err());
}

#[test]
fn files_labeled_as_they_are_relocated_are_refused_before_first_use() {
    let source = private();
    let output = private();
    let objects = objects();
    for object in &objects {
        fs::write(input(source.path(), object), b"inert").unwrap();
    }
    let prefix = output.path();
    relocate(source.path(), prefix, prefix, &objects).unwrap();
    if !supports_reuse(prefix) {
        return;
    }
    check_reusable_tree(prefix).unwrap();
    // As if the host had labeled what relocation wrote.
    tree::LABELED.set(true);
    let labeled = check_reusable_tree(prefix);
    tree::LABELED.set(false);
    assert_eq!(labeled.unwrap_err().kind(), std::io::ErrorKind::Unsupported);
}
