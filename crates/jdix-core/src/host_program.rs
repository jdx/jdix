//! Programs of the host that jdix starts from a fixed path, never from `PATH`.

use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

/// Where NixOS links the programs of the running system.
pub const NIXOS_PROGRAMS: &str = "/run/current-system/sw/bin";
/// The link of a running NixOS to its system in `/nix/store`.
pub const NIXOS_SYSTEM: &str = "/run/current-system";

/// A program at its usual path, or at the one NixOS has for it.
///
/// NixOS has nearly nothing in `/usr/bin` and `/bin`. Its path only counts if
/// the usual one is missing, and if only root can change what it leads to. The
/// wrappers in `/run/wrappers/bin` never count: they exist to give programs
/// more rights, which none of these may have.
#[derive(Clone, Copy, Debug)]
pub struct HostProgram {
    usual: &'static str,
    nixos: &'static str,
}

/// The same for builds, shells and evaluation with Nix, so that they agree.
pub const BUBBLEWRAP: HostProgram =
    HostProgram::new("/usr/bin/bwrap", "/run/current-system/sw/bin/bwrap");

impl HostProgram {
    /// `nixos` must be in [NIXOS_PROGRAMS].
    pub const fn new(usual: &'static str, nixos: &'static str) -> Self {
        Self { usual, nixos }
    }

    /// The path to start. This is the usual one if neither can be used, so
    /// that errors name it.
    pub fn path(&self) -> &'static str {
        match is_missing(self.usual) && check(Path::new(self.nixos)).is_ok() {
            true => self.nixos,
            false => self.usual,
        }
    }

    /// Whether `path` is one of the two. The answer stays the same if the
    /// program is installed or removed meanwhile.
    pub fn is(&self, path: &OsStr) -> bool {
        path == OsStr::new(self.usual) || path == OsStr::new(self.nixos)
    }

    /// Why the program at NixOS's path is not used, if it would be needed and
    /// is there.
    pub fn refusal(&self) -> Option<String> {
        if !is_missing(self.usual) || is_missing(self.nixos) {
            return None;
        }
        let refused = check(Path::new(self.nixos)).err()?;
        Some(format!("{} is not used: {refused}", self.nixos))
    }
}

/// Whether this system is NixOS, by the file that marks it.
pub fn is_nixos() -> bool {
    Path::new("/etc/NIXOS").exists()
}

/// A link to nothing is not missing, and neither is what can't be examined.
fn is_missing(path: &str) -> bool {
    fs::symlink_metadata(path).is_err_and(|error| {
        matches!(
            error.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
        )
    })
}

/// Why a path can't be trusted.
#[derive(Debug)]
enum Refused {
    Owner(PathBuf),
    Writable(PathBuf),
    NotAFile(PathBuf),
    TooManyLinks,
    Io(PathBuf, io::Error),
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let show = |path: &Path| crate::printable::printable_text(&path.to_string_lossy());
        match self {
            Self::Owner(path) => write!(f, "{} does not belong to root", show(path)),
            Self::Writable(path) => write!(f, "others than root can write to {}", show(path)),
            Self::NotAFile(path) => write!(f, "{} is not a file", show(path)),
            Self::TooManyLinks => write!(f, "it goes through too many links"),
            Self::Io(path, error) => write!(f, "{}: {error}", show(path)),
        }
    }
}

/// Check that `path`, which must be absolute, leads to a file that only root
/// can change or replace: every directory, link and file on the way.
fn check(path: &Path) -> Result<(), Refused> {
    check_with(path, &|path| fs::symlink_metadata(path).map(Entry::from))
}

/// What [check] needs to know about a file.
#[derive(Clone, Copy, Debug)]
struct Entry {
    uid: u32,
    mode: u32,
    kind: Kind,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kind {
    Directory,
    Link,
    File,
    Other,
}

impl From<fs::Metadata> for Entry {
    fn from(meta: fs::Metadata) -> Self {
        let kind = if meta.is_dir() {
            Kind::Directory
        } else if meta.is_symlink() {
            Kind::Link
        } else if meta.is_file() {
            Kind::File
        } else {
            Kind::Other
        };
        Self {
            uid: meta.uid(),
            mode: meta.mode(),
            kind,
        }
    }
}

impl Entry {
    fn only_root_can_write(self) -> bool {
        const STICKY: u32 = 0o1000;
        const GROUP: u32 = 0o020;
        const OTHERS: u32 = 0o002;
        match self.kind {
            // A link has no mode of its own.
            Kind::Link => true,
            // `/nix/store` belongs to root and the group of Nix's builders.
            // They may add entries, but its sticky bit keeps them from
            // replacing one of root's, and only those count here.
            Kind::Directory if self.mode & STICKY != 0 => self.mode & OTHERS == 0,
            _ => self.mode & (GROUP | OTHERS) == 0,
        }
    }
}

fn check_with(path: &Path, entry: &dyn Fn(&Path) -> io::Result<Entry>) -> Result<(), Refused> {
    // As many as Linux follows.
    const MAX_LINKS: usize = 40;
    let mut links = 0;
    let mut rest: VecDeque<OsString> = parts(path);
    let mut current = PathBuf::from("/");
    loop {
        let found = entry(&current).map_err(|error| Refused::Io(current.clone(), error))?;
        if found.uid != 0 {
            return Err(Refused::Owner(current));
        }
        if !found.only_root_can_write() {
            return Err(Refused::Writable(current));
        }
        match found.kind {
            Kind::Link => {
                links += 1;
                if links > MAX_LINKS {
                    return Err(Refused::TooManyLinks);
                }
                let target =
                    fs::read_link(&current).map_err(|error| Refused::Io(current.clone(), error))?;
                match target.is_absolute() {
                    true => current = "/".into(),
                    false => _ = current.pop(),
                }
                for part in parts(&target).into_iter().rev() {
                    rest.push_front(part);
                }
            }
            Kind::Directory => {}
            Kind::File if rest.is_empty() => return Ok(()),
            Kind::File | Kind::Other => return Err(Refused::NotAFile(current)),
        }
        match rest.pop_front() {
            None if found.kind == Kind::Link => {}
            None => return Err(Refused::NotAFile(current)),
            // The directory above was examined on the way here.
            Some(part) if part == ".." => _ = current.pop(),
            Some(part) => current.push(part),
        }
    }
}

fn parts(path: &Path) -> VecDeque<OsString> {
    path.components()
        .filter_map(|part| match part {
            Component::Normal(name) => Some(name.to_owned()),
            Component::ParentDir => Some("..".into()),
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    /// Everything here belongs to root, except what `other` changes.
    fn check_as_root(path: &Path, other: impl Fn(&Path, &mut Entry)) -> Result<(), String> {
        check_with(path, &|path| {
            let mut entry = Entry::from(fs::symlink_metadata(path)?);
            entry.uid = 0;
            other(path, &mut entry);
            Ok(entry)
        })
        .map_err(|error| error.to_string())
    }

    /// The layout of NixOS below `root`: the path in it, and all that the path
    /// goes through.
    fn nixos(root: &Path) -> (PathBuf, Vec<PathBuf>) {
        let store = root.join("nix/store");
        for dir in ["system", "path/bin", "bubblewrap/bin"] {
            fs::create_dir_all(store.join(dir)).unwrap();
        }
        fs::create_dir(root.join("run")).unwrap();
        fs::write(store.join("bubblewrap/bin/bwrap"), "").unwrap();
        symlink(store.join("system"), root.join("run/current-system")).unwrap();
        symlink(store.join("path"), store.join("system/sw")).unwrap();
        // A relative one, with a step up.
        symlink("../../bubblewrap/bin/bwrap", store.join("path/bin/bwrap")).unwrap();
        let steps = [
            "run",
            "run/current-system",
            "nix",
            "nix/store",
            "nix/store/system",
            "nix/store/system/sw",
            "nix/store/path",
            "nix/store/path/bin",
            "nix/store/path/bin/bwrap",
            "nix/store/bubblewrap",
            "nix/store/bubblewrap/bin",
            "nix/store/bubblewrap/bin/bwrap",
        ];
        let steps = steps.map(|step| root.join(step)).to_vec();
        for step in steps.iter().filter(|step| !step.is_symlink()) {
            set(step, 0o755);
        }
        (root.join("run/current-system/sw/bin/bwrap"), steps)
    }

    /// A folder whose parents don't matter: those of a temporary one are open
    /// to everybody.
    fn root() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        set(&root, 0o755);
        (dir, root)
    }

    fn set(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn a_program_of_nixos_is_trusted_if_only_root_can_change_it() {
        let (_dir, root) = root();
        let (path, steps) = nixos(&root);
        let above = |step: &Path, entry: &mut Entry| {
            if !step.starts_with(&root) {
                entry.mode = 0o040755;
            }
        };
        assert_eq!(check_as_root(&path, above), Ok(()));
        for changed in &steps {
            let name = changed.display();
            let owned = check_as_root(&path, |step, entry| {
                above(step, entry);
                if step == changed {
                    entry.uid = 1000;
                }
            });
            assert_eq!(owned, Err(format!("{name} does not belong to root")));
            if changed.is_symlink() {
                continue;
            }
            for bits in [0o020, 0o002] {
                let writable = check_as_root(&path, |step, entry| {
                    above(step, entry);
                    if step == changed {
                        entry.mode |= bits;
                    }
                });
                let expected = format!("others than root can write to {name}");
                assert_eq!(writable, Err(expected), "{bits:o}");
            }
        }
    }

    #[test]
    fn only_a_sticky_directory_of_a_group_is_as_good_as_one_of_root() {
        let (_dir, root) = root();
        let (path, _) = nixos(&root);
        let store = root.join("nix/store");
        let with = |changed: &Path, mode: u32| {
            check_as_root(&path, |step, entry| {
                if !step.starts_with(&root) {
                    entry.mode = 0o040755;
                }
                if step == changed {
                    entry.mode = entry.mode & !0o7777 | mode;
                }
            })
            .is_ok()
        };
        assert!(with(&store, 0o1775));
        assert!(with(&store, 0o1755));
        assert!(!with(&store, 0o775));
        assert!(!with(&store, 0o1777));
        // For a file, that bit means nothing.
        assert!(!with(&store.join("bubblewrap/bin/bwrap"), 0o1775));
    }

    #[test]
    fn a_path_must_lead_to_a_file() {
        let (_dir, root) = root();
        let check = |path: &Path| {
            check_as_root(path, |step, entry| {
                if !step.starts_with(&root) {
                    entry.mode = 0o040755;
                }
            })
        };
        for (link, target) in [("loop", "loop"), ("gone", "nothing"), ("up", "..")] {
            symlink(target, root.join(link)).unwrap();
        }
        fs::write(root.join("file"), "").unwrap();
        set(&root.join("file"), 0o644);
        assert!(check(&root.join("loop")).unwrap_err().contains("too many"));
        assert!(check(&root.join("gone")).is_err());
        assert!(check(&root.join("file/below")).is_err());
        assert!(check(&root.join("up")).unwrap_err().contains("not a file"));
        assert_eq!(check(&root.join("file")), Ok(()));
    }

    /// `/bin/sh` stands in for the one of NixOS. Every system here has it, and
    /// it belongs to root.
    #[test]
    fn the_usual_path_comes_first() {
        let missing = "/nonexistent/bin/tool";
        let program = HostProgram::new("/bin/ls", "/bin/sh");
        assert_eq!(program.path(), "/bin/ls");
        assert_eq!(program.refusal(), None);
        let program = HostProgram::new(missing, "/bin/sh");
        // In a user namespace without root, nothing belongs to root.
        if check(Path::new("/bin/sh")).is_ok() {
            assert_eq!(program.path(), "/bin/sh");
            assert_eq!(program.refusal(), None);
        } else {
            assert_eq!(program.path(), missing);
            assert!(program.refusal().is_some());
        }
        assert!(program.is(OsStr::new(missing)) && program.is(OsStr::new("/bin/sh")));
        assert!(!program.is(OsStr::new("/bin/ls")));
        let program = HostProgram::new(missing, "/nonexistent/other");
        assert_eq!((program.path(), program.refusal()), (missing, None));
    }

    #[test]
    fn a_program_of_another_user_is_not_used() {
        let (_dir, root) = root();
        if fs::metadata(&root).unwrap().uid() == 0 {
            return;
        }
        let (path, _) = nixos(&root);
        let path: &'static str = path.to_str().unwrap().to_owned().leak();
        let missing = "/nonexistent/bin/bwrap";
        let program = HostProgram::new(missing, path);
        assert_eq!(program.path(), missing);
        let refusal = program.refusal().unwrap();
        assert!(
            refusal.starts_with(&format!("{path} is not used: ")),
            "{refusal}"
        );
        // A link to nothing at the usual path is not missing.
        let link = root.join("link");
        symlink("nothing", &link).unwrap();
        let link: &'static str = link.to_str().unwrap().to_owned().leak();
        assert_eq!(HostProgram::new(link, "/bin/sh").path(), link);
    }
}
