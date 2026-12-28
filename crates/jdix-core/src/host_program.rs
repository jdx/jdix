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
/// Where NixOS puts programs that get more rights when they start.
const NIXOS_WRAPPERS: &str = "/run/wrappers";

/// A program at its usual path, or at the one NixOS has for it.
///
/// NixOS has nearly nothing in `/usr/bin` and `/bin`. Its path only counts if
/// the usual one is missing, and if only root can change what it leads to. A
/// program that gets more rights when it starts never counts, and neither do
/// the wrappers in `/run/wrappers`, which exist for that.
///
/// The path is checked again for each command, but by name: root can switch to
/// another system between the check and the start. The resolved name would not
/// do, since `true`, `head` and others are links to one program that goes by
/// the name it is started with.
#[derive(Clone, Copy, Debug)]
pub struct HostProgram {
    usual: &'static str,
    nixos: &'static str,
}

/// The same for builds, shells and evaluation with Nix, so that they agree.
pub const BUBBLEWRAP: HostProgram =
    HostProgram::new("/usr/bin/bwrap", "/run/current-system/sw/bin/bwrap");

/// What a check of the sandbox runs in it.
pub const TRUE: HostProgram = HostProgram::new("/usr/bin/true", "/run/current-system/sw/bin/true");

/// The end of a message that some of `programs` are missing: why those of NixOS
/// are not used, or nothing.
pub fn refusals(programs: &[HostProgram]) -> String {
    let refused: Vec<_> = programs.iter().filter_map(HostProgram::refusal).collect();
    match refused.is_empty() {
        true => String::new(),
        false => format!(" ({})", refused.join("; ")),
    }
}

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

    /// Whether there is nothing at either path.
    pub fn is_missing(&self) -> bool {
        is_missing(self.usual) && is_missing(self.nixos)
    }

    /// The name to look the program up with in a shell script: NixOS's path if
    /// it counts, because a shell there has no default `PATH`, and otherwise
    /// the last part of the usual one, for the shell to find.
    pub fn in_shell(&self) -> &'static str {
        let path = self.path();
        match path == self.nixos {
            true => path,
            false => path.rsplit('/').next().unwrap_or(path),
        }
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
    Privileged(PathBuf),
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
            Self::Privileged(path) => {
                write!(f, "{} gives programs more rights", show(path))
            }
            Self::NotAFile(path) => write!(f, "{} is not a file", show(path)),
            Self::TooManyLinks => write!(f, "it goes through too many links"),
            Self::Io(path, error) => write!(f, "{}: {error}", show(path)),
        }
    }
}

/// Check that `path`, which must be absolute, leads to a file that only root
/// can change or replace: every directory, link and file on the way.
fn check(path: &Path) -> Result<(), Refused> {
    check_with(path, &|path| {
        let mut entry = Entry::from(fs::symlink_metadata(path)?);
        entry.capable = entry.kind == Kind::File && has_capabilities(path);
        Ok(entry)
    })
}

/// Whether a file has capabilities, or may have some.
#[cfg(target_os = "linux")]
fn has_capabilities(path: &Path) -> bool {
    use rustix::io::Errno;
    let read = rustix::fs::lgetxattr(path, "security.capability", &mut [0_u8; 64][..]);
    !matches!(read, Err(Errno::NODATA | Errno::OPNOTSUPP))
}

#[cfg(not(target_os = "linux"))]
fn has_capabilities(_: &Path) -> bool {
    false
}

/// What [check] needs to know about a file.
#[derive(Clone, Copy, Debug)]
struct Entry {
    uid: u32,
    mode: u32,
    kind: Kind,
    /// With file capabilities.
    capable: bool,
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
            capable: false,
        }
    }
}

impl Entry {
    /// Whether a process that starts this file gets more rights.
    fn is_privileged(self) -> bool {
        const SET_IDS: u32 = 0o6000;
        self.kind == Kind::File && (self.capable || self.mode & SET_IDS != 0)
    }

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
        if current.starts_with(NIXOS_WRAPPERS) || found.is_privileged() {
            return Err(Refused::Privileged(current));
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
    fn a_program_with_more_rights_is_not_used() {
        let (_dir, root) = root();
        let (path, steps) = nixos(&root);
        let file = steps.last().unwrap();
        let with = |change: &dyn Fn(&mut Entry)| {
            check_as_root(&path, |step, entry| {
                if !step.starts_with(&root) {
                    entry.mode = 0o040755;
                }
                if step == file {
                    change(entry);
                }
            })
        };
        let refused = Err(format!("{} gives programs more rights", file.display()));
        assert_eq!(with(&|_| {}), Ok(()));
        assert_eq!(with(&|entry| entry.mode |= 0o4000), refused);
        assert_eq!(with(&|entry| entry.mode |= 0o2000), refused);
        assert_eq!(with(&|entry| entry.capable = true), refused);
        // On a directory, that bit only sets the group of new files.
        let setgid = check_as_root(&path, |step, entry| {
            entry.mode = entry.mode & !0o7777 | 0o755;
            if step == root.join("nix/store") {
                entry.mode |= 0o2000;
            }
        });
        assert_eq!(setgid, Ok(()));
    }

    /// They belong to root and have no such bits while they are being replaced.
    #[test]
    fn nothing_below_the_wrappers_of_nixos_is_used() {
        let (_dir, root) = root();
        let link = root.join("bwrap");
        symlink("/run/wrappers/bin/bwrap", &link).unwrap();
        let checked = check_with(&link, &|path| {
            if path.starts_with(&root) {
                let mut entry = Entry::from(fs::symlink_metadata(path)?);
                entry.uid = 0;
                return Ok(entry);
            }
            Ok(Entry {
                uid: 0,
                mode: 0o755,
                kind: match path.ends_with("bwrap") {
                    true => Kind::File,
                    false => Kind::Directory,
                },
                capable: false,
            })
        });
        assert_eq!(
            checked.unwrap_err().to_string(),
            "/run/wrappers gives programs more rights"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_without_capabilities_has_none() {
        let file = tempfile::NamedTempFile::new().unwrap();
        assert!(!has_capabilities(file.path()));
        // One that can't be examined may have some.
        assert!(has_capabilities(Path::new("/nonexistent/file")));
    }

    #[test]
    fn what_cannot_be_examined_is_not_missing() {
        let (_dir, root) = root();
        let below = root.join("closed/tool");
        fs::create_dir(root.join("closed")).unwrap();
        fs::write(&below, "").unwrap();
        fs::write(root.join("file"), "").unwrap();
        assert!(is_missing(root.join("closed/other").to_str().unwrap()));
        assert!(is_missing(root.join("file/below").to_str().unwrap()));
        assert!(!is_missing(below.to_str().unwrap()));
        set(&root.join("closed"), 0o000);
        // Root can examine everything.
        if fs::symlink_metadata(&below).is_err() {
            for name in ["closed/tool", "closed/other"] {
                assert!(!is_missing(root.join(name).to_str().unwrap()), "{name}");
            }
        }
        set(&root.join("closed"), 0o755);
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
        let trusted = check(Path::new("/bin/sh")).is_ok();
        assert_eq!(program.in_shell(), if trusted { "/bin/sh" } else { "tool" });
        assert!(!program.is_missing());
        assert!(program.is(OsStr::new(missing)) && program.is(OsStr::new("/bin/sh")));
        assert!(!program.is(OsStr::new("/bin/ls")));
        let program = HostProgram::new(missing, "/nonexistent/other");
        assert_eq!((program.path(), program.refusal()), (missing, None));
        assert!(program.is_missing() && program.in_shell() == "tool");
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
        assert_eq!(program.in_shell(), "bwrap");
        let missing_too = HostProgram::new(missing, "/nonexistent/other");
        assert_eq!(refusals(&[missing_too]), "");
        assert_eq!(
            refusals(&[program, missing_too, program]),
            format!(" ({refusal}; {refusal})")
        );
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
