//! Walks through directories that others may be able to write in. Each step is
//! relative to an open directory, and none follows a link.
use rustix::fs::{
    AtFlags, CWD, Dev, Dir, FileType, Mode, OFlags, Stat, fchmod, fstat, openat, statat, unlinkat,
};
use rustix::io::Errno;
use std::ffi::{OsStr, OsString};
use std::io::{self, ErrorKind};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

fn invalid(message: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}

/// Remove a file, link or directory tree, restoring the owner's access to
/// each directory first, as for sealed trees. Each directory is opened
/// relative to its parent without following links, and a link is unlinked,
/// never followed. A missing path is not an error. However deep the tree,
/// the walk holds one directory open: it returns to a parent through the
/// child's `..`, checked against the parent it left. The ancestors of `path`
/// are resolved as usual.
///
/// On macOS, a file flag or access control list that stops the removal is taken
/// off, as a sandboxed program can set both on its own files. That never
/// changes `path`'s parent, nor what a symbolic link leads to. A file with a
/// second hard link elsewhere loses them there too, as both are the same file.
///
/// Several can remove the same tree at once. Each returns once it is gone.
pub fn remove(path: &Path) -> io::Result<()> {
    let name = path
        .file_name()
        .ok_or_else(|| invalid("expected a named path to remove"))?;
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    // The parent may allow search and write but not read (mode 0300).
    let flags = search_only() | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let parent = match openat(CWD, parent, flags, Mode::empty()) {
        Err(Errno::NOENT) => return Ok(()),
        parent => parent?,
    };
    for _ in 0..MAX_STARTS {
        match remove_in(parent.try_clone()?, name) {
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            result => return result,
        }
    }
    Err(invalid("directories keep vanishing during removal"))
}

/// Each new start needs a directory that someone else removed, so this is far more
/// than a tree that others only remove from can cause in practice.
const MAX_STARTS: usize = 100_000;

/// Remove `name` in `parent`. NotFound only if someone else removed the directory
/// that the walk was in, from where nothing leads back to the tree.
fn remove_in(parent: OwnedFd, name: &OsStr) -> io::Result<()> {
    // The directory `current` holds, with the entries still to remove from
    // it and its own name in the directory below it on the stack.
    struct Level {
        id: Identity,
        names: Vec<OsString>,
        name: Option<OsString>,
    }
    let mut current = parent;
    let mut levels = vec![Level {
        id: identity(&fstat(&current)?),
        names: vec![name.to_owned()],
        name: None,
    }];
    loop {
        let inside = levels.len() > 1;
        let level = levels.last_mut().unwrap();
        if let Some(entry) = level.names.pop() {
            let siblings = &level.names;
            let opened = clear_or_open(&current, &entry);
            let opened = match retry(opened, &current, inside, &entry, siblings, || {
                clear_or_open(&current, &entry)
            }) {
                // Someone else removed it.
                Err(error) if error.kind() == ErrorKind::NotFound => None,
                opened => opened?,
            };
            if let Some((child, names)) = opened {
                levels.push(Level {
                    id: identity(&fstat(&child)?),
                    names,
                    name: Some(entry),
                });
                current = child;
            }
            continue;
        }
        // Everything in `current` is gone.
        let Some(name) = levels.pop().unwrap().name else {
            return Ok(());
        };
        // The names below the parent are listed already, so search is
        // enough, as for the top, which need not be readable.
        let id = levels.last().unwrap().id;
        current = reopen_parent_with(&current, id, search_only())?;
        let unlink = || unlinkat(&current, &name, AtFlags::REMOVEDIR).map_err(io::Error::from);
        match retry(unlink(), &current, levels.len() > 1, &name, &[], unlink) {
            // Someone else removed it.
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            result => result?,
        }
    }
}

/// `result`, or what `again` returns after [unlock] if access was denied.
fn retry<T>(
    result: io::Result<T>,
    parent: &OwnedFd,
    inside: bool,
    name: &OsStr,
    siblings: &[OsString],
    again: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    match result {
        Err(error) if error.kind() == ErrorKind::PermissionDenied => {
            if unlock(parent, inside, name, siblings) {
                again()
            } else {
                Err(error)
            }
        }
        result => result,
    }
}

/// Take file flags and access control lists off `name` in `parent`, off some of
/// the `siblings` that are removed next, and off `parent` too if it is `inside`
/// the tree. False if that could not be tried.
///
/// No safe call does this relative to an open directory, and a path could lead
/// elsewhere by now, since who made the tree may still run. So a child process gets
/// `parent` as its input and names only entries in it. `chflags` and `chmod` would
/// not do: a list can deny what they read first, and a directory can deny that
/// anyone enters it. Setting both needs neither, and changes a link itself.
#[cfg(target_os = "macos")]
fn unlock(parent: &OwnedFd, inside: bool, name: &OsStr, siblings: &[OsString]) -> bool {
    use std::process::{Command, Stdio};
    // `fsetattrlist` (229) for the directory and `setattrlistat` (524) with
    // FSOPT_NOFOLLOW (1) for each name. They set ATTR_CMN_FLAGS (0x40000) to 0, and
    // ATTR_CMN_EXTENDED_SECURITY (0x400000) to a `kauth_filesec` without a list.
    const SCRIPT: &str = r"
        my $inside = shift;
        my $none = pack('lLLx32LL', 8, 44, 0x12cc16d, 0xffffffff, 0);
        my @set = ([0x40000, pack('L', 0)], [0x400000, $none]);
        $$_[0] = pack('SSL5', 5, 0, $$_[0], 0, 0, 0, 0) for @set;
        if ($inside) { syscall(229, 0, $$_[0], $$_[1], length $$_[1], 0) for @set }
        for my $name (@ARGV) {
            syscall(524, 0, $name, $$_[0], $$_[1], length $$_[1], 1) for @set;
        }";
    // Far below the limit for arguments, with names of 255 bytes.
    const MOST: usize = 500;
    let Ok(dir) = parent.try_clone() else {
        return false;
    };
    let mut command = Command::new("/usr/bin/perl");
    command.args(["-e", SCRIPT, "--"]).env_clear();
    command.arg(if inside { "1" } else { "" });
    let next = siblings.iter().rev().take(MOST).map(OsString::as_os_str);
    for name in std::iter::once(name).chain(next) {
        // Never a number to Perl.
        command.arg(Path::new(".").join(name));
    }
    // An entry can be gone, so what failed says little.
    command
        .stdin(Stdio::from(dir))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
}

/// Elsewhere only root can set such flags, and a list cannot deny the owner.
#[cfg(not(target_os = "macos"))]
fn unlock(_: &OwnedFd, _: bool, _: &OsStr, _: &[OsString]) -> bool {
    false
}

/// Remove `name` in `parent` if it is not a directory or is empty. Otherwise
/// open it with owner access restored, and list it.
fn clear_or_open(parent: &OwnedFd, name: &OsStr) -> io::Result<Option<(OwnedFd, Vec<OsString>)>> {
    let stat = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        unlinkat(parent, name, AtFlags::empty())?;
        return Ok(None);
    }
    // An empty directory needs no access of its own, even with mode 0.
    match unlinkat(parent, name, AtFlags::REMOVEDIR) {
        Err(Errno::NOTEMPTY | Errno::EXIST) => {}
        result => return result.map(|()| None).map_err(Into::into),
    }
    #[cfg(test)]
    tests::before_open(name);
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = match openat(parent, name, flags, Mode::empty()) {
        // A populated directory without owner read access, as an interrupted
        // copy can leave.
        Err(Errno::ACCESS) => {
            open_up(parent, name, &stat)?;
            openat(parent, name, flags, Mode::empty())?
        }
        result => result?,
    };
    let opened = fstat(&fd)?;
    if identity(&opened) != identity(&stat) {
        return Err(invalid("directory replaced during removal"));
    }
    let mode = Mode::from_raw_mode(opened.st_mode);
    if !mode.contains(Mode::RWXU) {
        fchmod(&fd, mode | Mode::RWXU)?;
    }
    let mut names = Vec::new();
    for entry in Dir::read_from(&fd)? {
        let entry = entry?;
        let entry = entry.file_name().to_bytes();
        if entry != b"." && entry != b".." {
            names.push(OsStr::from_bytes(entry).to_owned());
        }
    }
    Ok(Some((fd, names)))
}

/// Give the owner access to the directory `name` in `parent`, which `stat`
/// describes and which the owner cannot open. Never changes what a link leads to.
fn open_up(parent: &OwnedFd, name: &OsStr, stat: &Stat) -> io::Result<()> {
    let mode = Mode::from_raw_mode(stat.st_mode) | Mode::RWXU;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::fd::AsRawFd;
        // Opening it like this needs no access to it. fchmod refuses such a
        // descriptor, but its link in /proc names exactly this directory.
        let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let dir = openat(parent, name, flags, Mode::empty())?;
        if identity(&fstat(&dir)?) != identity(stat) {
            return Err(invalid("directory replaced during removal"));
        }
        // This needs search permission.
        if rustix::fs::chmodat(&dir, ".", mode, AtFlags::empty()).is_ok() {
            return Ok(());
        }
        let link = format!("/proc/self/fd/{}", dir.as_raw_fd());
        rustix::fs::chmod(link.as_str(), mode).map_err(|error| match error {
            // Without /proc. The directory itself is not missing.
            Errno::NOENT => ErrorKind::PermissionDenied.into(),
            error => error.into(),
        })
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        // Changes a link itself.
        Ok(rustix::fs::chmodat(
            parent,
            name,
            mode,
            AtFlags::SYMLINK_NOFOLLOW,
        )?)
    }
}

/// Access to a directory that needs only search permission, for a
/// descriptor used as the base of `*at` calls but never listed: `O_PATH` on
/// Linux and `O_SEARCH` on macOS (`O_EXEC` with `O_DIRECTORY`, which rustix
/// does not name; libc defines `O_EXEC` as 0x40000000). Elsewhere a
/// directory must also be readable.
fn search_only() -> OFlags {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    return OFlags::PATH;
    #[cfg(target_os = "macos")]
    return OFlags::from_bits_retain(0x4000_0000);
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
    return OFlags::RDONLY;
}

/// A directory's device and inode.
pub type Identity = (Dev, u64);

pub fn identity(stat: &Stat) -> Identity {
    (stat.st_dev, stat.st_ino)
}

/// The directory above `dir`, opened through its `..` entry, which is never
/// a link. It must be the directory `id` names, the one the walk passed
/// through on its way down, or the tree was moved meanwhile.
pub fn reopen_parent(dir: impl AsFd, id: Identity) -> io::Result<OwnedFd> {
    reopen_parent_with(dir, id, OFlags::RDONLY)
}

/// [reopen_parent], opening it with `access`, such as [search_only].
fn reopen_parent_with(dir: impl AsFd, id: Identity, access: OFlags) -> io::Result<OwnedFd> {
    let flags = access | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let parent = openat(dir, "..", flags, Mode::empty())?;
    if identity(&fstat(&parent)?) != id {
        return Err(invalid("directory moved during the walk"));
    }
    Ok(parent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::PathBuf;

    type Hook = Box<dyn FnMut(&OsStr)>;

    thread_local! {
        /// Runs after a directory is examined and before it is opened.
        static BEFORE_OPEN: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    pub(super) fn before_open(name: &OsStr) {
        BEFORE_OPEN.with_borrow_mut(|hook| {
            if let Some(hook) = hook {
                hook(name);
            }
        });
    }

    fn set_mode(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn mode(path: &Path) -> u32 {
        path.symlink_metadata().unwrap().permissions().mode() & 0o7777
    }

    /// A tree whose directories are read-only, and a directory outside of it.
    fn fixture(dir: &Path) -> (PathBuf, PathBuf) {
        let (tree, outside) = (dir.join("tree"), dir.join("outside"));
        for dir in [tree.join("a/b"), outside.join("b")] {
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("file"), "text").unwrap();
        }
        symlink(&outside, tree.join("a/link")).unwrap();
        for path in [tree.join("a/b"), tree.join("a"), tree.clone()] {
            set_mode(&path, 0o555);
        }
        set_mode(&outside, 0o555);
        (tree, outside)
    }

    #[track_caller]
    fn check_outside(outside: &Path) {
        assert_eq!(mode(outside), 0o555);
        assert_eq!(fs::read(outside.join("b/file")).unwrap(), b"text");
    }

    #[test]
    fn removes_read_only_trees_and_no_target_of_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let (tree, outside) = fixture(dir.path());
        remove(&dir.path().join("missing")).unwrap();
        remove(&dir.path().join("missing/tree")).unwrap();
        let link = dir.path().join("link");
        symlink(&tree, &link).unwrap();
        remove(&link).unwrap();
        assert!(link.symlink_metadata().is_err());
        assert_eq!(mode(&tree), 0o555);
        remove(&tree).unwrap();
        assert!(!tree.exists());
        check_outside(&outside);
        set_mode(&outside, 0o755);
    }

    #[test]
    fn a_directory_replaced_by_a_link_is_an_error() {
        // Also one that has to be opened up first.
        for sealed in [0o555, 0o300, 0o000] {
            let dir = tempfile::tempdir().unwrap();
            let (tree, outside) = fixture(dir.path());
            set_mode(&tree.join("a/b"), sealed);
            let (b, target) = (tree.join("a/b"), outside.clone());
            let aside = dir.path().join("aside");
            let hook = move |name: &OsStr| {
                if name == "b" {
                    set_mode(&b, 0o755);
                    fs::rename(&b, &aside).unwrap();
                    symlink(&target, &b).unwrap();
                }
            };
            BEFORE_OPEN.set(Some(Box::new(hook)));
            remove(&tree).unwrap_err();
            BEFORE_OPEN.set(None);
            check_outside(&outside);
            // What is there now is only a link.
            remove(&tree).unwrap();
            assert!(!tree.exists());
            check_outside(&outside);
            set_mode(&outside, 0o755);
        }
    }

    #[test]
    fn a_link_is_never_opened_up() {
        let dir = tempfile::tempdir().unwrap();
        let (tree, outside) = fixture(dir.path());
        let parent = OwnedFd::from(fs::File::open(tree.join("a")).unwrap());
        let stat = statat(&parent, "b", AtFlags::SYMLINK_NOFOLLOW).unwrap();
        let opened = open_up(&parent, OsStr::new("link"), &stat);
        // Where a link has a mode of its own, that is what changes.
        assert!(opened.is_err() || cfg!(target_os = "macos"));
        check_outside(&outside);
        set_mode(&outside, 0o755);
        remove(&tree).unwrap();
    }

    #[test]
    fn a_directory_replaced_by_another_one_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let (tree, outside) = fixture(dir.path());
        let (b, aside) = (tree.join("a/b"), dir.path().join("aside"));
        let there = b.clone();
        let hook = move |name: &OsStr| {
            if name == "b" {
                set_mode(&b, 0o755);
                fs::rename(&b, &aside).unwrap();
                fs::create_dir(&b).unwrap();
                fs::write(b.join("new"), "").unwrap();
            }
        };
        BEFORE_OPEN.set(Some(Box::new(hook)));
        let error = remove(&tree).unwrap_err();
        BEFORE_OPEN.set(None);
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert!(there.join("new").exists());
        set_mode(&outside, 0o755);
    }

    #[test]
    fn an_entry_that_is_gone_does_not_end_the_removal() {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("tree");
        for name in ["a", "b", "c"] {
            fs::create_dir_all(tree.join(name)).unwrap();
            fs::write(tree.join(name).join("file"), "").unwrap();
        }
        let there = tree.clone();
        let hook = move |name: &OsStr| {
            if name == "b" {
                fs::remove_dir_all(there.join(name)).unwrap();
            }
        };
        BEFORE_OPEN.set(Some(Box::new(hook)));
        remove(&tree).unwrap();
        BEFORE_OPEN.set(None);
        assert!(!tree.exists());
    }

    #[test]
    fn a_tree_is_gone_after_each_of_several_removals() {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("tree");
        for _ in 0..50 {
            for path in ["a/b/c/d", "a/b/e", "a/f", "g/h", "i"] {
                let path = tree.join(path);
                fs::create_dir_all(&path).unwrap();
                fs::write(path.join("file"), "").unwrap();
                set_mode(&path, 0o555);
            }
            let start = std::sync::Barrier::new(4);
            std::thread::scope(|scope| {
                for _ in 0..4 {
                    scope.spawn(|| {
                        start.wait();
                        remove(&tree).unwrap();
                        assert!(tree.symlink_metadata().is_err());
                    });
                }
            });
        }
    }

    /// Deeper than any path may be long.
    #[test]
    fn removes_a_tree_with_longer_paths_than_allowed() {
        use rustix::fs::mkdirat;
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("tree");
        fs::create_dir(&tree).unwrap();
        let mut current = OwnedFd::from(fs::File::open(&tree).unwrap());
        let name = "d".repeat(100);
        for _ in 0..300 {
            mkdirat(&current, &name, Mode::RWXU).unwrap();
            let flags = OFlags::RDONLY | OFlags::DIRECTORY;
            let next = openat(&current, &name, flags, Mode::empty()).unwrap();
            fchmod(&current, Mode::from_raw_mode(0o555)).unwrap();
            current = next;
        }
        remove(&tree).unwrap();
        assert!(!tree.exists());
    }

    #[cfg(target_os = "macos")]
    fn tool(program: &str, args: &[&str], path: &Path) {
        let mut command = std::process::Command::new(program);
        assert!(command.args(args).arg(path).status().unwrap().success());
    }

    /// What a program can set on its own files goes with them, and nothing outside
    /// of the tree changes, nor its parent.
    #[cfg(target_os = "macos")]
    #[test]
    fn removes_locked_files_and_changes_nothing_else() {
        const DENY: &str = "everyone deny delete,delete_child,list,search,add_file,\
             writeattr,writeextattr,writesecurity,chown";
        let dir = tempfile::tempdir().unwrap();
        let (tree, outside) = fixture(dir.path());
        // Mode, owner, group, flags and list. The parent has one entry less in the end.
        let listed = |path: &Path| {
            let mut command = std::process::Command::new("/bin/ls");
            let out = command.args(["-lde", "-O"]).arg(path).output().unwrap();
            let out = String::from_utf8(out.stdout).unwrap();
            let (file, list) = out.split_once('\n').unwrap();
            let fields: Vec<_> = file.split_whitespace().collect();
            let kept = [fields[0], fields[2], fields[3], fields[4]];
            (kept.map(str::to_owned), list.to_owned())
        };
        set_mode(&tree.join("a"), 0o755);
        for name in ["-n", "x y", "new\nline"] {
            fs::write(tree.join("a").join(name), "").unwrap();
        }
        let theirs = outside.join("b/file");
        for path in [&theirs, &outside] {
            tool("/bin/chmod", &["+a", "everyone deny delete"], path);
            tool("/usr/bin/chflags", &["uchg"], path);
        }
        tool("/bin/chmod", &["+a", "everyone deny chown"], dir.path());
        let same = [&theirs, &outside, &dir.path().to_owned()].map(|path| listed(path));
        let all = [
            "a/b/file",
            "a/b",
            "a/-n",
            "a/x y",
            "a/new\nline",
            "a/link",
            "a",
            "",
        ];
        for path in all.map(|path| tree.join(path)) {
            // The tree itself, without the slash that `join` adds.
            let path = path.components().collect::<PathBuf>();
            tool("/bin/chmod", &["-h", "+a", DENY], &path);
            tool("/usr/bin/chflags", &["-h", "uchg,uappnd"], &path);
        }
        remove(&tree).unwrap();
        assert!(tree.symlink_metadata().is_err());
        assert_eq!(
            [&theirs, &outside, &dir.path().to_owned()].map(|path| listed(path)),
            same
        );
        for path in [&outside, &theirs] {
            tool("/usr/bin/chflags", &["nouchg"], path);
            tool("/bin/chmod", &["-N"], path);
        }
        check_outside(&outside);
        set_mode(&outside, 0o755);
    }

    /// Set the flag `uchg` and a list that denies everyone `rights` in one call. After
    /// either alone, `chmod` or `chflags` may not be able to set the other.
    #[cfg(target_os = "macos")]
    fn lock_at_once(rights: &str, path: &Path) {
        const SCRIPT: &str = r"
            my ($rights, $path) = (oct shift, shift);
            my $everyone = 'abcdefabcdefabcdefabcdef0000000c';
            my $list = pack('Lx32LLH32LL', 0x12cc16d, 1, 0, $everyone, 2, $rights);
            my $value = pack('LlL', 2, 8, length $list) . $list;
            my $what = pack('SSL5', 5, 0, 0x440000, 0, 0, 0, 0);
            exit(syscall(524, -2, $path, $what, $value, length $value, 1) ? 1 : 0);";
        tool("/usr/bin/perl", &["-e", SCRIPT, "--", rights], path);
    }

    /// Whichever rights a list denies, with a flag and without.
    #[cfg(target_os = "macos")]
    #[test]
    fn removes_what_denies_that_anyone_looks_at_it() {
        // KAUTH_VNODE_*: all rights that a list can deny, and those that chflags, chmod
        // and a walk need first.
        let rights = [
            ("read", "0x2"),
            ("execute", "0x8"),
            ("readattr", "0x80"),
            ("readsecurity", "0x800"),
            ("read,readattr,readextattr,readsecurity", "0xa82"),
            (
                "read,write,execute,append,delete,readattr,writeattr,readextattr,\
                 writeextattr,readsecurity,writesecurity,chown",
                "0x3fbe",
            ),
        ];
        let kept = tempfile::tempdir().unwrap();
        let target = kept.path().join("file");
        fs::write(&target, "text").unwrap();
        tool("/bin/chmod", &["+a", "everyone deny delete"], &target);
        tool("/usr/bin/chflags", &["uchg"], &target);
        for (names, mask) in rights {
            for flag in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let tree = dir.path().join("tree");
                fs::create_dir_all(tree.join("a/b")).unwrap();
                fs::write(tree.join("a/b/file"), "").unwrap();
                fs::write(tree.join("a/file"), "").unwrap();
                symlink(&target, tree.join("a/link")).unwrap();
                for path in ["a/b/file", "a/b", "a/file", "a/link", "a"] {
                    let path = tree.join(path);
                    match flag {
                        true => lock_at_once(mask, &path),
                        false => {
                            let deny = format!("everyone deny {names}");
                            tool("/bin/chmod", &["-h", "+a", &deny], &path);
                        }
                    }
                }
                if flag {
                    fs::remove_dir_all(tree.join("a")).unwrap_err();
                }
                remove(&tree).unwrap_or_else(|error| panic!("{names}, {flag}: {error}"));
                assert!(tree.symlink_metadata().is_err(), "{names}, {flag}");
            }
        }
        // Only the link went, and what it led to is still locked.
        assert_eq!(fs::read(&target).unwrap(), b"text");
        fs::remove_file(&target).unwrap_err();
        tool("/usr/bin/chflags", &["nouchg"], &target);
        fs::remove_file(&target).unwrap_err();
        tool("/bin/chmod", &["-N"], &target);
    }

    /// The tree's parent is not part of it.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_locked_parent_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let (tree, outside) = fixture(dir.path());
        tool("/usr/bin/chflags", &["uchg"], dir.path());
        let error = remove(&tree).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        assert!(tree.exists());
        tool("/usr/bin/chflags", &["nouchg"], dir.path());
        remove(&tree).unwrap();
        check_outside(&outside);
        set_mode(&outside, 0o755);
    }
}
