//! Files copied beside the walk give what a copy of one after the other does.
use super::*;
use crate::paths::MAX_DANGLING;
use crate::tree::sync::{FORCE_BATCHED, LIMIT};
use crate::tree::with_input_limit;
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;

fn relocated(
    source: &Path,
    prefix: &Path,
    objects: &[StoreObject],
    threads: usize,
    batched: bool,
) -> io::Result<Report> {
    for entry in prefix.read_dir().unwrap() {
        crate::tree::remove(&entry.unwrap().path()).unwrap();
    }
    LIMIT.set(Some(threads));
    FORCE_BATCHED.set(Some(batched));
    let report = relocate(source, prefix, prefix, objects);
    LIMIT.set(None);
    FORCE_BATCHED.set(None);
    report
}

fn dangling(n: usize) -> String {
    const DIGITS: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";
    let digits = (0..32).rev().map(|i| match i {
        0..6 => DIGITS[n >> (5 * i) & 31] as char,
        _ => 'z',
    });
    format!("/nix/store/{}-gone\n", digits.collect::<String>())
}

/// Paths, modes and contents below `dir`, in order.
fn listing(dir: &Path) -> Vec<(PathBuf, u32, Vec<u8>)> {
    let mut all = Vec::new();
    let mut names: Vec<_> = (dir.read_dir().unwrap())
        .map(|entry| entry.unwrap().path())
        .collect();
    names.sort();
    for path in names {
        let meta = path.symlink_metadata().unwrap();
        let contents = match () {
            _ if meta.is_dir() => Vec::new(),
            _ if meta.is_symlink() => fs::read_link(&path).unwrap().into_os_string().into_vec(),
            _ => fs::read(&path).unwrap(),
        };
        all.push((path.clone(), meta.mode(), contents));
        if meta.is_dir() {
            all.extend(listing(&path));
        }
    }
    all
}

#[test]
fn the_number_of_threads_changes_nothing() {
    let objects = jq()[..3].to_vec();
    let source = private();
    for (n, object) in objects[..2].iter().enumerate() {
        let root = input(source.path(), object);
        for dir in ["bin", "empty", "share/a/b"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        for i in 0..150 {
            // Some change, some do not, and some have references in common
            // that name nothing.
            let text = match i % 3 {
                0 => format!("{}/bin/{i}", object.store_path),
                1 => "x".repeat(i * 100),
                _ => dangling(i / 9) + &dangling(1000 * n + i),
            };
            let dir = ["bin", "share", "share/a/b"][i / 3 % 3];
            let file = root.join(dir).join(i.to_string());
            fs::write(&file, text).unwrap();
            if dir == "bin" {
                fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
            }
            symlink(
                format!("../bin/{i}"),
                root.join("share").join(format!("l{i}")),
            )
            .unwrap();
        }
        // Streamed by the walk, with the limit below.
        fs::write(root.join("large"), object.store_path.repeat(2000)).unwrap();
    }
    // An object can also be a single file.
    fs::write(input(source.path(), &objects[2]), dangling(5)).unwrap();
    let output = private();
    let prefix = output.path();
    let mut expected = None;
    for batched in [false, true] {
        for threads in [1, 2, 8] {
            let report = with_input_limit(64 << 10, || {
                relocated(source.path(), prefix, &objects, threads, batched)
            })
            .unwrap();
            report.verify_at(prefix).unwrap();
            assert!(report.text_files_changed > 100);
            assert!(report.dangling.len() > 100);
            let found = (report, listing(prefix));
            match &expected {
                None => expected = Some(found),
                Some(expected) => {
                    assert!(*expected == found, "{threads} threads, batched {batched}")
                }
            }
        }
    }
}

#[test]
fn the_first_refused_file_is_reported() {
    let objects = jq()[..1].to_vec();
    let source = private();
    let root = input(source.path(), &objects[0]);
    fs::create_dir(&root).unwrap();
    // An archive whose members relocation would change. The first one takes
    // much longer to refuse than all that follow.
    let refused = |padding: usize| {
        let mut zip = b"PK\x03\x04".to_vec();
        zip.resize(4 + padding, 0);
        zip.extend_from_slice(objects[0].store_path.as_bytes());
        zip
    };
    fs::write(root.join("0"), "fine").unwrap();
    fs::write(root.join("1"), refused(32 << 20)).unwrap();
    for i in 2..9 {
        fs::write(root.join(i.to_string()), refused(0)).unwrap();
    }
    // The walk itself refuses this one.
    symlink("/outside", root.join("9")).unwrap();
    let output = private();
    let mut expected = None;
    for threads in [1, 2, 8] {
        let error = relocated(source.path(), output.path(), &objects, threads, false).unwrap_err();
        let error = error.to_string();
        assert!(
            error.contains(&format!("{}: ", root.join("1").display())),
            "{error}"
        );
        assert_eq!(*expected.get_or_insert_with(|| error.clone()), error);
    }
}

#[test]
fn too_many_dangling_references_name_the_same_file() {
    let objects = jq()[..2].to_vec();
    let source = private();
    let roots = [0, 1].map(|n| input(source.path(), &objects[n]));
    // 100 new references in each file, and 100 of the one before. The last
    // one that fits is in the 41st file.
    let file = |n: usize| roots[n / 30].join(format!("{:02}", n % 30));
    for root in &roots {
        fs::create_dir(root).unwrap();
    }
    for n in 0..60 {
        let from = 100 * usize::max(n, 1) - 100;
        let text: String = (from..100 * (n + 1)).map(dangling).collect();
        fs::write(file(n), text).unwrap();
    }
    let over = MAX_DANGLING / 100;
    let output = private();
    let run = |threads| {
        relocated(source.path(), output.path(), &objects, threads, true)
            .unwrap_err()
            .to_string()
    };
    let root = roots[over / 30].canonicalize().unwrap();
    let expected = format!(
        "{}: {}: more than {MAX_DANGLING} dangling store references",
        root.display(),
        root.join(format!("{:02}", over % 30)).display()
    );
    for threads in [1, 2, 8] {
        assert_eq!(run(threads), expected);
    }
    // A failure further on changes nothing. One before it comes first.
    let refused = [b"PK\x03\x04", objects[0].store_path.as_bytes()].concat();
    fs::write(file(over + 1), &refused).unwrap();
    for threads in [1, 2, 8] {
        assert_eq!(run(threads), expected);
    }
    fs::write(file(over - 1), &refused).unwrap();
    for threads in [1, 2, 8] {
        let error = run(threads);
        assert!(
            error.contains(&format!("{:02}: ", (over - 1) % 30)),
            "{error}"
        );
        assert!(!error.contains("dangling"), "{error}");
    }
}
