//! Opening files of a directory by paths that an archive or a lockfile controls.
//!
//! [Beneath::find] follows the links itself, one name at a time. So nothing
//! outside of the directory is looked at, let alone opened, also if something
//! changes the directory meanwhile: what it returns is an open file, and not a
//! path that has to be opened again.

use std::cell::Cell;
use std::fs::File;

/// What is at a path, with its path from the directory without links.
#[derive(Debug)]
pub(super) enum Found {
    /// A regular file.
    File(Vec<u8>, File),
    Directory(Vec<u8>, File),
    /// A device, FIFO or socket. It is not opened.
    Special,
    /// Nothing, a link to nothing, or too many links.
    Missing,
    /// The path or a link in it leads out of the directory, also if only to
    /// come back, or a link is absolute.
    Outside,
}

/// A directory that no path leads out of.
#[derive(Debug)]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos")),
    expect(dead_code, reason = "only read where there is `openat`")
)]
pub(super) struct Beneath {
    root: File,
    /// What is left of the work for all paths together.
    steps: Cell<u64>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod imp {
    use super::{Beneath, Found};
    use rustix::fs::{AtFlags, FileType, Mode, OFlags};
    use rustix::io::Errno;
    use std::cell::Cell;
    use std::fs::File;
    use std::io;
    use std::path::Path;

    /// The links that a path may lead through, as on Linux.
    const MAX_LINKS: usize = 40;
    /// The names to follow and directories to open for all paths together. The
    /// largest project known, with Drupal, has 32,470 files, and each takes two
    /// for a name in its path. With links that go up and down again, a single path
    /// can take more than 10,000.
    const MAX_STEPS: u64 = 100_000_000;
    const DIRECTORY: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);
    /// Does not wait for a FIFO that took the place of a file.
    const FILE: OFlags = OFlags::RDONLY
        .union(OFlags::NOFOLLOW)
        .union(OFlags::NONBLOCK)
        .union(OFlags::NOCTTY)
        .union(OFlags::CLOEXEC);

    impl Beneath {
        /// `root` itself is trusted, but must not be a link.
        pub(in super::super) fn open(root: &Path) -> io::Result<Self> {
            let root = rustix::fs::open(root, DIRECTORY, Mode::empty())?;
            Ok(Self {
                root: root.into(),
                steps: Cell::new(MAX_STEPS),
            })
        }

        fn step(&self) -> io::Result<()> {
            let left = self.steps.get().checked_sub(1).ok_or_else(|| {
                io::Error::other("paths lead through too many links and directories")
            })?;
            self.steps.set(left);
            Ok(())
        }

        /// What is at `path`.
        pub(in super::super) fn find(&self, path: &str) -> io::Result<Found> {
            // The names that are left, the next one last.
            let mut rest = Vec::new();
            let push = |rest: &mut Vec<Vec<u8>>, path: &[u8]| {
                rest.extend(path.split(|b| *b == b'/').rev().map(<[u8]>::to_vec));
            };
            if path.starts_with('/') {
                return Ok(Found::Outside);
            }
            push(&mut rest, path.as_bytes());
            let mut names = Vec::<Vec<u8>>::new();
            let mut dir = self.root.try_clone()?;
            let mut links = 0;
            let enter = |dir: &File, name: &[u8]| -> io::Result<File> {
                self.step()?;
                Ok(File::from(rustix::fs::openat(
                    dir,
                    name,
                    DIRECTORY,
                    Mode::empty(),
                )?))
            };
            while let Some(name) = rest.pop() {
                self.step()?;
                match name.as_slice() {
                    b"" | b"." => continue,
                    b".." => {
                        if names.pop().is_none() {
                            return Ok(Found::Outside);
                        }
                        // Its `..` could be another directory by now.
                        dir = self.root.try_clone()?;
                        for name in &names {
                            dir = enter(&dir, name)?;
                        }
                        continue;
                    }
                    _ => {}
                }
                let stat = match rustix::fs::statat(&dir, &*name, AtFlags::SYMLINK_NOFOLLOW) {
                    Ok(stat) => stat,
                    Err(Errno::NOENT) => return Ok(Found::Missing),
                    Err(err) => return Err(err.into()),
                };
                match FileType::from_raw_mode(stat.st_mode) {
                    FileType::Directory => {
                        dir = enter(&dir, &name)?;
                        names.push(name);
                    }
                    FileType::Symlink => {
                        links += 1;
                        if links > MAX_LINKS {
                            return Ok(Found::Missing);
                        }
                        let target = rustix::fs::readlinkat(&dir, &*name, Vec::new())?;
                        if target.to_bytes().starts_with(b"/") {
                            return Ok(Found::Outside);
                        }
                        push(&mut rest, target.to_bytes());
                    }
                    // Also for a slash after the name.
                    _ if !rest.is_empty() => return Ok(Found::Missing),
                    FileType::RegularFile => {
                        let file =
                            File::from(rustix::fs::openat(&dir, &*name, FILE, Mode::empty())?);
                        if !file.metadata()?.is_file() {
                            return Ok(Found::Special);
                        }
                        names.push(name);
                        return Ok(Found::File(names.join(&b'/'), file));
                    }
                    _ => return Ok(Found::Special),
                }
            }
            Ok(Found::Directory(names.join(&b'/'), dir))
        }
    }
}

/// ZIP archives are not unpacked there either.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod imp {
    use super::{Beneath, Found};
    use std::io;
    use std::path::Path;

    impl Beneath {
        pub(in super::super) fn open(_: &Path) -> io::Result<Self> {
            Err(io::ErrorKind::Unsupported.into())
        }

        pub(in super::super) fn find(&self, _: &str) -> io::Result<Found> {
            Err(io::ErrorKind::Unsupported.into())
        }
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Read;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn describe(found: Found) -> String {
        let text = |path| String::from_utf8(path).unwrap();
        match found {
            Found::File(path, mut file) => {
                let mut contents = String::new();
                file.read_to_string(&mut contents).unwrap();
                format!("file {}: {contents}", text(path))
            }
            Found::Directory(path, _) => format!("directory {}", text(path)),
            other => format!("{other:?}"),
        }
    }

    #[test]
    fn follows_links_only_inside() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        fs::create_dir_all(root.join("d/e")).unwrap();
        fs::write(tmp.path().join("secret"), "secret").unwrap();
        fs::write(root.join("d/x"), "inside").unwrap();
        let fifo = root.join("fifo");
        let status = std::process::Command::new("mkfifo").arg(&fifo).status();
        assert!(status.unwrap().success());
        for (link, target) in [
            ("l", "d/e"),
            ("to-x", "./d//x"),
            ("d/e/up", "../../to-x"),
            ("absolute", "/etc"),
            ("out", "../secret"),
            ("back", "../root/d/x"),
            ("d/deep", "e/../../../secret"),
            ("to-fifo", "fifo"),
            ("gone", "nothing"),
            ("loop", "loop"),
            ("slash", "d/x/"),
        ] {
            symlink(target, root.join(link)).unwrap();
        }
        let beneath = Beneath::open(&root).unwrap();
        for (path, expected) in [
            ("", "directory "),
            ("d/./e//", "directory d/e"),
            ("d/x", "file d/x: inside"),
            ("to-x", "file d/x: inside"),
            ("l/up", "file d/x: inside"),
            // The parent of the link's target, and not of the link.
            ("l/../x", "file d/x: inside"),
            ("d/x/", "Missing"),
            ("d/x/..", "Missing"),
            ("slash", "Missing"),
            ("gone", "Missing"),
            ("loop", "Missing"),
            ("fifo", "Special"),
            ("to-fifo", "Special"),
            ("..", "Outside"),
            ("d/../../secret", "Outside"),
            ("/etc", "Outside"),
            ("absolute", "Outside"),
            ("absolute/passwd", "Outside"),
            ("out", "Outside"),
            ("back", "Outside"),
            ("d/deep", "Outside"),
        ] {
            let found = beneath.find(path).unwrap();
            assert_eq!(describe(found), expected, "{path}");
        }
        assert!(Beneath::open(&root.join("l")).is_err());
    }

    /// Whether Linux follows all links of `path`, which leads to a file.
    ///
    /// Linux starts a lookup again if, for example, something is mounted
    /// meanwhile, anywhere on the machine. It then also counts the links from
    /// before, so more than 20 can already be too many. It never counts too few,
    /// so a single success is enough.
    #[cfg(target_os = "linux")]
    fn kernel_follows(path: &std::path::Path) -> bool {
        (0..1000).any(|_| match rustix::fs::stat(path) {
            Ok(_) => true,
            Err(rustix::io::Errno::LOOP) => false,
            Err(err) => panic!("{}: {err}", path.display()),
        })
    }

    /// As many links as Linux follows, and all paths share a limit on the work.
    #[test]
    fn limits_links_and_steps() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("d")).unwrap();
        fs::write(tmp.path().join("l0"), "end").unwrap();
        for n in 1..=41 {
            symlink(format!("d/../l{}", n - 1), tmp.path().join(format!("l{n}"))).unwrap();
        }
        let mut beneath = Beneath::open(tmp.path()).unwrap();
        for (path, expected) in [("l40", "file l0: end"), ("l41", "Missing")] {
            assert_eq!(describe(beneath.find(path).unwrap()), expected);
            // macOS itself follows fewer.
            #[cfg(target_os = "linux")]
            assert_eq!(
                kernel_follows(&tmp.path().join(path)),
                expected != "Missing",
                "{path}"
            );
        }
        // A step for each name, and one to open `d`.
        *beneath.steps.get_mut() = 10;
        for left in [5, 0] {
            assert_eq!(describe(beneath.find("l1").unwrap()), "file l0: end");
            assert_eq!(beneath.steps.get(), left);
        }
        let error = beneath.find("l0").unwrap_err();
        assert!(error.to_string().contains("too many links"), "{error}");
    }

    /// Neither a file nor a directory in the path can become a link to outside
    /// between a check and its use.
    #[test]
    fn stays_inside_while_links_change() {
        let tmp = tempfile::tempdir().unwrap();
        let path = |name: &str| tmp.path().join(name);
        for (directory, text) in [("outside", "secret"), ("root/real", "inside")] {
            fs::create_dir_all(path(directory)).unwrap();
            fs::write(path(directory).join("x"), text).unwrap();
        }
        symlink("../outside", path("root/link")).unwrap();
        symlink("../../outside/x", path("root/real/link")).unwrap();
        let beneath = Beneath::open(&path("root")).unwrap();
        let done = AtomicBool::new(false);
        let mut read = 0;
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let swap = |a: &str, b: &str| {
                    let from = [(a, "root/tmp"), (b, a), ("root/tmp", b)];
                    for (from, to) in from {
                        fs::rename(path(from), path(to)).unwrap();
                    }
                };
                while !done.load(Ordering::Relaxed) {
                    swap("root/real", "root/link");
                    swap("root/real", "root/link");
                    swap("root/real/x", "root/real/link");
                    swap("root/real/x", "root/real/link");
                }
            });
            for _ in 0..20_000 {
                // It can also fail, as the names are not always there.
                if let Ok(Found::File(_, mut file)) = beneath.find("real/x") {
                    let mut text = String::new();
                    file.read_to_string(&mut text).unwrap();
                    if text != "inside" {
                        done.store(true, Ordering::Relaxed);
                        panic!("read {text:?}");
                    }
                    read += 1;
                }
            }
            done.store(true, Ordering::Relaxed);
        });
        assert!(read > 0);
    }
}
