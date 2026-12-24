//! Something else takes the place of an entry between looking at it and
//! changing it. Everything is below one temporary directory.
use super::*;
use crate::test_support::{TempDir, temp_dir};
use std::cell::Cell;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::PathBuf;
use std::process::Command;

const FILE: &[u8] = b"file";
const DIR: &[u8] = b"dir";

struct Swapped {
    tmp: TempDir,
    before: Vec<(u32, i64, i64)>,
}

impl Swapped {
    /// `out/in` with a file and a directory, and `outside` with the same.
    fn new() -> Self {
        let tmp = temp_dir();
        for base in ["out/in", "outside"] {
            let base = tmp.path().join(base);
            fs::create_dir_all(base.join("dir")).unwrap();
            fs::write(base.join("dir/below"), "").unwrap();
            fs::write(base.join("file"), "").unwrap();
            chmod(&base.join("file"), 0o640);
            chmod(&base.join("dir/below"), 0o640);
        }
        let mut swapped = Self {
            tmp,
            before: Vec::new(),
        };
        swapped.before = swapped.outside();
        swapped
    }

    fn path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    fn outside(&self) -> Vec<(u32, i64, i64)> {
        let of = |name| fs::symlink_metadata(self.path(name)).unwrap();
        [
            "outside",
            "outside/file",
            "outside/dir",
            "outside/dir/below",
        ]
        .map(of)
        .map(|m| (m.mode(), m.mtime(), m.mtime_nsec()))
        .into()
    }

    /// Put what `with` makes in the place of `out/in/{name}`.
    fn swap(&self, name: &str, with: impl Fn(&Self, &Path)) {
        let place = self.path("out/in").join(name);
        // Moving a directory needs write permission on it.
        chmod(&place, 0o700);
        fs::rename(&place, self.path("away")).unwrap();
        with(self, &place);
    }

    /// The walk was refused and changed nothing outside of the output.
    fn refused(&self, result: io::Result<()>, case: &str) {
        assert!(result.is_err(), "{case}");
        assert_eq!(self.outside(), self.before, "{case}");
    }
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn mode_of(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().mode() & 0o7777
}

fn seal(dir: &OwnedFd) -> io::Result<()> {
    Ok(fchmod(dir, SEALED)?)
}

type Replacement = (&'static str, fn(&Swapped, &Path));

const REPLACEMENTS: [Replacement; 6] = [
    ("link to a file", |s, at| {
        symlink(s.path("outside/file"), at).unwrap()
    }),
    ("link to a directory", |s, at| {
        symlink(s.path("outside/dir"), at).unwrap()
    }),
    ("file", |_, at| {
        fs::write(at, "").unwrap();
        chmod(at, 0o640);
    }),
    ("unreadable file", |_, at| {
        fs::write(at, "").unwrap();
        chmod(at, 0);
    }),
    ("directory", |_, at| {
        fs::create_dir(at).unwrap();
        chmod(at, 0o750);
    }),
    // Opening it must not wait for a writer.
    ("FIFO", |_, at| {
        let made = Command::new("mkfifo").arg(at).status().unwrap();
        assert!(made.success());
        chmod(at, 0o640);
    }),
];

#[test]
fn an_entry_swapped_before_its_mode_is_set_is_refused() {
    for (victim, modes) in [("file", [0o600, 0]), ("dir", [0o700, 0])] {
        for mode in modes {
            for (replacement, with) in REPLACEMENTS {
                let case = format!("{victim} {mode:o}, then a {replacement}");
                let swapped = Swapped::new();
                let place = swapped.path("out/in").join(victim);
                chmod(&place, mode);
                let new_mode = Cell::new(0);
                let entry = |dir: &OwnedFd, name: &OsStr, stat: &Stat| {
                    if name.as_bytes() != victim.as_bytes() {
                        return Ok(());
                    }
                    swapped.swap(victim, with);
                    new_mode.set(mode_of(&place));
                    set_mode(dir, name, stat, SEALED)
                };
                swapped.refused(walk(&swapped.path("out"), entry, seal), &case);
                // An unreadable file has no descriptor on macOS, so its mode is
                // set by name, and only then does the walk see what it was.
                if !(cfg!(target_os = "macos") && replacement == "unreadable file") {
                    assert_eq!(mode_of(&place), new_mode.get(), "{case}");
                }
            }
        }
    }
}

#[test]
fn a_directory_swapped_before_it_is_opened_is_refused() {
    for (replacement, with) in REPLACEMENTS {
        let swapped = Swapped::new();
        let place = swapped.path("out/in/dir");
        let new_mode = Cell::new(0);
        let entry = |_: &OwnedFd, name: &OsStr, _: &Stat| {
            if name.as_bytes() == DIR {
                swapped.swap("dir", with);
                new_mode.set(mode_of(&place));
            }
            Ok(())
        };
        let result = walk(&swapped.path("out"), entry, seal);
        swapped.refused(result, replacement);
        assert_eq!(mode_of(&place), new_mode.get(), "{replacement}");
    }
}

#[test]
fn an_open_directory_moved_away_ends_the_walk() {
    for link in [false, true] {
        let swapped = Swapped::new();
        let entry = |_: &OwnedFd, name: &OsStr, _: &Stat| {
            if name.as_bytes() == b"below" {
                swapped.swap("dir", |swapped, place| {
                    if link {
                        symlink(swapped.path("outside/dir"), place).unwrap();
                    }
                });
            }
            Ok(())
        };
        let mode = mode_of(swapped.tmp.path());
        let result = walk(&swapped.path("out"), entry, seal);
        swapped.refused(result, if link { "link" } else { "nothing" });
        // Its new parent is not taken for the old one.
        assert_eq!(mode_of(swapped.tmp.path()), mode);
        assert_ne!(mode_of(&swapped.path("out")), 0o555);
    }
}

// Without a swap the same walk succeeds, so the refusals are due to it.
#[test]
fn an_untouched_tree_is_walked_to_its_end() {
    let swapped = Swapped::new();
    let entry = |dir: &OwnedFd, name: &OsStr, stat: &Stat| match name.as_bytes() {
        FILE | DIR => set_mode(dir, name, stat, SEALED),
        _ => Ok(()),
    };
    walk(&swapped.path("out"), entry, seal).unwrap();
    for name in ["out", "out/in", "out/in/dir", "out/in/file"] {
        assert_eq!(mode_of(&swapped.path(name)), 0o555, "{name}");
    }
    assert_eq!(swapped.outside(), swapped.before);
}
