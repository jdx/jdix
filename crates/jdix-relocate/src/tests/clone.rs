//! Files that relocation leaves byte-for-byte unchanged are cloned from the
//! input where the filesystem shares blocks (APFS, btrfs, XFS) and copied
//! otherwise. A clone is a separate inode, so neither side sees later
//! changes to the other.
use super::{StoreObject, fs, input, private, relocate};
use std::os::unix::fs::{MetadataExt, PermissionsExt};

fn objects() -> [StoreObject; 2] {
    ['5', '6'].map(|id| StoreObject {
        store_path: format!("/nix/store/{}-cloned", id.to_string().repeat(32)),
        nar_hash: format!("sha256:{}", "0".repeat(52)),
    })
}

// Several chunks of data with no store path, so comparisons cross the
// boundaries of the 1 MiB read buffer.
fn large() -> Vec<u8> {
    (0..(2 << 20) + 17).map(|i| (i % 251) as u8).collect()
}

#[test]
fn unchanged_files_are_clones_or_copies_with_their_own_inode() {
    let objects = objects();
    let sources = private();
    let tree = input(sources.path(), &objects[0]);
    fs::create_dir_all(tree.join("share")).unwrap();
    fs::create_dir(tree.join("bin")).unwrap();
    let script = format!("#!{}/bin/sh\n", objects[1].store_path);
    fs::write(tree.join("bin/tool"), &script).unwrap();
    fs::set_permissions(tree.join("bin/tool"), fs::Permissions::from_mode(0o555)).unwrap();
    fs::write(tree.join("share/data"), large()).unwrap();
    fs::write(tree.join("share/readme"), b"no store paths here").unwrap();
    fs::write(tree.join("share/empty"), b"").unwrap();
    fs::set_permissions(tree.join("share/readme"), fs::Permissions::from_mode(0o444)).unwrap();
    fs::write(input(sources.path(), &objects[1]), b"file object").unwrap();

    let prefix = private();
    crate::tree::CLONES.set(0);
    let report = relocate(sources.path(), prefix.path(), prefix.path(), &objects).unwrap();
    let cloned = crate::tree::CLONES.get();
    report.verify_at(prefix.path()).unwrap();
    let output = &report.objects[0].path;
    assert_eq!(report.text_files_changed, 1);
    let tool = fs::read_to_string(output.join("bin/tool")).unwrap();
    assert_ne!(tool, script);
    assert!(tool.starts_with(&format!("#!{}", report.objects[1].path.display())));

    let unchanged = [
        (tree.join("share/data"), output.join("share/data"), 0o444),
        (
            tree.join("share/readme"),
            output.join("share/readme"),
            0o444,
        ),
        (tree.join("share/empty"), output.join("share/empty"), 0o444),
        (
            input(sources.path(), &objects[1]),
            report.objects[1].path.clone(),
            0o444,
        ),
    ];
    // Only filesystems that share blocks clone. Others get plain copies.
    let expected = if cfg!(target_os = "macos") || cloned != 0 {
        unchanged.len()
    } else {
        0
    };
    assert_eq!(cloned, expected);
    for (source, copy, mode) in &unchanged {
        assert_eq!(fs::read(source).unwrap(), fs::read(copy).unwrap());
        let (source, copy) = (source.metadata().unwrap(), copy.metadata().unwrap());
        assert_ne!(source.ino(), copy.ino());
        assert_eq!(copy.nlink(), 1);
        assert_eq!(copy.mode() & 0o7777, *mode);
    }

    // The input keeps its bytes when the published copy changes.
    let copy = output.join("share/data");
    fs::set_permissions(&copy, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&copy, b"changed").unwrap();
    assert_eq!(fs::read(tree.join("share/data")).unwrap(), large());
    assert!(report.verify_at(prefix.path()).is_err());
}

#[test]
fn an_input_without_relocated_bytes_is_never_cloned_after_it_changes() {
    let objects = objects();
    let sources = private();
    let tree = input(sources.path(), &objects[0]);
    fs::create_dir(&tree).unwrap();
    fs::write(tree.join("data"), b"before").unwrap();
    fs::write(input(sources.path(), &objects[1]), b"file object").unwrap();
    let prefix = private();
    let report = relocate(sources.path(), prefix.path(), prefix.path(), &objects).unwrap();
    assert_eq!(
        fs::read(report.objects[0].path.join("data")).unwrap(),
        b"before"
    );
    // A changed input in a later relocation gives its new bytes.
    let data = tree.join("data");
    fs::write(&data, b"after!").unwrap();
    let again = private();
    let report = relocate(sources.path(), again.path(), again.path(), &objects).unwrap();
    assert_eq!(
        fs::read(report.objects[0].path.join("data")).unwrap(),
        b"after!"
    );
}

// Cloning is a storage detail. Checking the published tree in place gives
// the same report as the relocation that created it.
#[cfg(target_os = "linux")]
#[test]
fn verification_reports_match_cloned_relocations() {
    let objects = objects();
    let sources = private();
    let tree = input(sources.path(), &objects[0]);
    fs::create_dir(&tree).unwrap();
    fs::write(tree.join("data"), b"unchanged").unwrap();
    fs::write(input(sources.path(), &objects[1]), b"file object").unwrap();
    let prefix = private();
    let report = relocate(sources.path(), prefix.path(), prefix.path(), &objects).unwrap();
    // Hosts that cannot authenticate reuse, such as with SELinux labels,
    // refuse verification instead.
    let verified = crate::verify_relocated(sources.path(), prefix.path(), &objects);
    super::existing::check_reuse(prefix.path(), verified, &report);
}

// clonefile would carry flags and extended attributes that a written file
// never has, so such an input is written instead.
#[cfg(target_os = "macos")]
#[test]
fn inputs_with_extended_attributes_are_written_not_cloned() {
    let objects = objects();
    let sources = private();
    let tree = input(sources.path(), &objects[0]);
    fs::create_dir(&tree).unwrap();
    let data = tree.join("data");
    fs::write(&data, b"unchanged").unwrap();
    rustix::fs::setxattr(
        &data,
        "com.example.test",
        b"1",
        rustix::fs::XattrFlags::empty(),
    )
    .unwrap();
    fs::write(input(sources.path(), &objects[1]), b"file object").unwrap();
    let prefix = private();
    crate::tree::CLONES.set(0);
    let report = relocate(sources.path(), prefix.path(), prefix.path(), &objects).unwrap();
    assert_eq!(crate::tree::CLONES.get(), 1);
    let copy = report.objects[0].path.join("data");
    assert_eq!(fs::read(&copy).unwrap(), b"unchanged");
    assert_eq!(rustix::fs::listxattr_query(&copy).unwrap(), 0);
}

/// Each entry below `root`, by relative path, with everything a relocated
/// tree commits to and reuse checks: type, mode, bytes or link target, file
/// flags, extended attributes and ACL entries.
#[cfg(target_os = "macos")]
fn snapshot(root: &std::path::Path) -> Vec<(std::path::PathBuf, String)> {
    use std::os::macos::fs::MetadataExt as _;
    let mut entries = Vec::new();
    let mut pending = vec![root.to_owned()];
    while let Some(path) = pending.pop() {
        let meta = path.symlink_metadata().unwrap();
        let acl = exacl::getfacl(&path, exacl::AclOption::SYMLINK_ACL).map_or(0, |acl| acl.len());
        let xattrs = rustix::fs::llistxattr(&path, &mut [0u8; 0][..]).unwrap();
        let content = if meta.is_dir() {
            for entry in fs::read_dir(&path).unwrap() {
                pending.push(entry.unwrap().path());
            }
            "directory".to_owned()
        } else if meta.is_symlink() {
            format!("link {}", fs::read_link(&path).unwrap().display())
        } else {
            format!("file {:?}", fs::read(&path).unwrap())
        };
        let state = format!(
            "{content} mode {:o} flags {} xattrs {xattrs} acl {acl} links {}",
            meta.mode() & 0o7777,
            meta.st_flags(),
            meta.nlink() * u64::from(!meta.is_dir()),
        );
        entries.push((path.strip_prefix(root).unwrap().to_owned(), state));
    }
    entries.sort();
    entries
}

/// Seal a tree as the store does: read-only modes and the store's
/// modification time, directories after their entries.
#[cfg(target_os = "macos")]
fn seal_as_store(path: &std::path::Path) {
    use rustix::fs::{AtFlags, CWD, Timespec, Timestamps, utimensat};
    let meta = path.symlink_metadata().unwrap();
    if meta.is_symlink() {
        return;
    }
    if meta.is_dir() {
        for entry in fs::read_dir(path).unwrap() {
            seal_as_store(&entry.unwrap().path());
        }
    }
    let mode = match (meta.is_dir(), meta.mode() & 0o111 != 0) {
        (true, _) | (false, true) => 0o555,
        (false, false) => 0o444,
    };
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    let one = Timespec {
        tv_sec: 1,
        tv_nsec: 0,
    };
    let times = Timestamps {
        last_access: one,
        last_modification: one,
    };
    utimensat(CWD, path, &times, AtFlags::SYMLINK_NOFOLLOW).unwrap();
}

// Probe whether fclonefileat works between source_dir and target_dir.
#[cfg(target_os = "macos")]
fn supports_clone(source_dir: &std::path::Path, target_dir: &std::path::Path) -> bool {
    use rustix::fs::{CloneFlags, Mode, OFlags, fclonefileat, open};
    use rustix::io::Errno;
    let probe = source_dir.join(".clone-probe");
    fs::create_dir(&probe).unwrap();
    let source = open(
        &probe,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .unwrap();
    let parent = open(
        target_dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .unwrap();
    let supported = match fclonefileat(
        &source,
        &parent,
        ".clone-probe-out",
        CloneFlags::NOFOLLOW | CloneFlags::NOOWNERCOPY,
    ) {
        Ok(()) => {
            fs::remove_dir(target_dir.join(".clone-probe-out")).unwrap();
            true
        }
        Err(Errno::XDEV | Errno::NOTSUP | Errno::OPNOTSUPP | Errno::NOSYS) => false,
        Err(err) => panic!("clone probe failed: {err}"),
    };
    fs::remove_dir(&probe).unwrap();
    supported
}

// Cloning a whole unchanged directory of a sealed store object gives the
// tree, report and reuse check that copying each entry gives.
#[cfg(target_os = "macos")]
#[test]
fn unchanged_store_directories_clone_whole_with_the_same_result() {
    let objects: [StoreObject; 2] = ['7', '8'].map(|id| StoreObject {
        store_path: format!("/nix/store/{}-tree", id.to_string().repeat(32)),
        nar_hash: format!("sha256:{}", "0".repeat(52)),
    });
    let sources = private();
    let tree = input(sources.path(), &objects[0]);
    let dependency = input(sources.path(), &objects[1]);
    for dir in ["share/doc/deep", "share/mixed/sub", "bin", "lib"] {
        fs::create_dir_all(tree.join(dir)).unwrap();
    }
    fs::create_dir_all(dependency.join("share")).unwrap();
    fs::write(tree.join("share/doc/a.txt"), b"plain text").unwrap();
    fs::write(tree.join("share/doc/deep/b.txt"), large()).unwrap();
    std::os::unix::fs::symlink("a.txt", tree.join("share/doc/link")).unwrap();
    fs::write(tree.join("share/mixed/plain.txt"), b"no references").unwrap();
    let reference = format!("see {}/share\n", objects[1].store_path);
    fs::write(tree.join("share/mixed/ref.txt"), &reference).unwrap();
    fs::write(tree.join("share/mixed/sub/c.txt"), b"").unwrap();
    fs::write(
        tree.join("bin/tool"),
        format!("#!{}/bin/sh\n", objects[1].store_path),
    )
    .unwrap();
    fs::set_permissions(tree.join("bin/tool"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(tree.join("lib/libx"), b"library").unwrap();
    fs::set_permissions(tree.join("lib/libx"), fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink(&objects[1].store_path, tree.join("dependency")).unwrap();
    fs::write(dependency.join("share/data"), b"dependency data").unwrap();

    let prefix = private();
    let supported = supports_clone(sources.path(), prefix.path());
    let relocate_with = |clones: bool| {
        crate::tree::NO_TREE_CLONES.set(!clones);
        crate::tree::TREE_CLONES.set(0);
        let report = relocate(sources.path(), prefix.path(), prefix.path(), &objects).unwrap();
        crate::tree::NO_TREE_CLONES.set(false);
        report.verify_at(prefix.path()).unwrap();
        let verified = crate::verify_relocated(sources.path(), prefix.path(), &objects);
        super::existing::check_reuse(prefix.path(), verified, &report);
        let snapshot = snapshot(prefix.path());
        for object in &report.objects {
            crate::remove_tree(&object.path).unwrap();
        }
        (report, snapshot, crate::tree::TREE_CLONES.get())
    };
    // An input that is not a sealed store object is copied entry by entry.
    let (unsealed, unsealed_tree, clones) = relocate_with(true);
    assert_eq!(clones, 0);
    seal_as_store(&tree);
    seal_as_store(&dependency);
    let (copied, copied_tree, clones) = relocate_with(false);
    assert_eq!(clones, 0);
    let (cloned, cloned_tree, clones) = relocate_with(true);
    // The dependency's root, share/doc, share/mixed/sub and lib, never a
    // directory holding a changed entry, and share/mixed/plain.txt beside
    // one.
    assert_eq!(clones, if supported { 5 } else { 0 });
    assert_eq!(copied, unsealed);
    assert_eq!(cloned, copied);
    assert_eq!(cloned_tree, copied_tree);
    assert_eq!(cloned_tree, unsealed_tree);
    assert_eq!(cloned.text_files_changed, 2);
    assert_eq!(cloned.links_changed, 1);
}

// Each object relocated or checked is counted, in closure order.
#[test]
fn relocation_and_verification_report_each_object() {
    use jdix_core::progress::{Event, Outcome, Recorder, labels, outcomes};
    let objects = objects();
    let sources = private();
    let tree = input(sources.path(), &objects[0]);
    fs::create_dir(&tree).unwrap();
    fs::write(tree.join("data"), b"unchanged").unwrap();
    fs::write(input(sources.path(), &objects[1]), b"file object").unwrap();
    let prefix = private();
    let (report, events) =
        Recorder::record(|| relocate(sources.path(), prefix.path(), prefix.path(), &objects));
    report.unwrap();
    let progress: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            Event::Message { message, .. } => Some(message.clone()),
            Event::Advance { by, .. } => Some(format!("+{by}")),
            _ => None,
        })
        .collect();
    let path = |index: usize| objects[index].store_path.clone();
    assert_eq!(progress, [path(0), "+1".into(), path(1), "+1".into()]);
    assert_eq!(
        outcomes(&events),
        [("relocating store paths".to_owned(), Outcome::Done)]
    );
    // Hosts that cannot authenticate reuse refuse it, so only the task's
    // name is the same everywhere.
    let (_, events) =
        Recorder::record(|| crate::verify_relocated(sources.path(), prefix.path(), &objects));
    assert_eq!(labels(&events), ["verifying store paths"]);
}
