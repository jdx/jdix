//! The modes and times of a build's output.
//!
//! Every change is made through a directory that is held open, to what was
//! examined there. A link is never followed, also not one that took the place
//! of something else meanwhile. The walk holds one directory open, however
//! deep the tree is.

use rustix::fs::{
    AtFlags, CWD, Dir, FileType, Mode, OFlags, Stat, Timespec, Timestamps, UTIME_OMIT, fchmod,
    fstat, futimens, openat, statat, utimensat,
};
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// The levels below an output, more than any package has.
const MAX_DEPTH: usize = 256;
const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
/// Read-only, and search on directories.
const SEALED: Mode = Mode::from_raw_mode(0o555);
const DATA: Mode = Mode::from_raw_mode(0o444);
/// One second after the Unix epoch. The time of the last access stays.
const STORE_TIMES: Timestamps = Timestamps {
    last_access: Timespec {
        tv_sec: 0,
        tv_nsec: UTIME_OMIT,
    },
    last_modification: Timespec {
        tv_sec: 1,
        tv_nsec: 0,
    },
};

/// See [super::open_up].
pub(super) fn open_up(path: &Path) -> io::Result<()> {
    let entry = |dir: &OwnedFd, name: &OsStr, stat: &Stat| {
        let mode = mode(stat);
        let wanted = match FileType::from_raw_mode(stat.st_mode) {
            FileType::Directory => mode | Mode::RWXU,
            FileType::RegularFile => mode | Mode::RUSR,
            _ => return Ok(()),
        };
        set_mode(dir, name, stat, wanted)
    };
    walk(path, entry, |_| Ok(()))
}

/// See [super::canonicalize].
pub(super) fn canonicalize(path: &Path) -> io::Result<()> {
    let entry = |dir: &OwnedFd, name: &OsStr, stat: &Stat| {
        match FileType::from_raw_mode(stat.st_mode) {
            FileType::RegularFile if mode(stat).contains(Mode::XUSR) => {
                set_mode(dir, name, stat, SEALED)?;
            }
            FileType::RegularFile => set_mode(dir, name, stat, DATA)?,
            FileType::Symlink => {}
            // A directory's turn comes after its entries. The audit refuses
            // anything else.
            _ => return Ok(()),
        }
        Ok(utimensat(
            dir,
            name,
            &STORE_TIMES,
            AtFlags::SYMLINK_NOFOLLOW,
        )?)
    };
    walk(path, entry, |dir| {
        fchmod(dir, SEALED)?;
        Ok(futimens(dir, &STORE_TIMES)?)
    })
}

/// Call `entry` with every entry of the tree at `path`, itself included, by
/// name in its directory, and a directory before what is in it. Call `left`
/// with every directory after what is in it, so with the top one last.
fn walk(
    path: &Path,
    entry: impl Fn(&OwnedFd, &OsStr, &Stat) -> io::Result<()>,
    left: impl Fn(&OwnedFd) -> io::Result<()>,
) -> io::Result<()> {
    /// A directory on the way to the open one, with what is still to do there.
    struct Level {
        id: Identity,
        names: Vec<OsString>,
    }
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(changed("expected a named output"));
    };
    let parent = match parent.as_os_str().is_empty() {
        true => Path::new("."),
        false => parent,
    };
    // Only the path to the output may have links.
    let mut current = openat(CWD, parent, DIRECTORY - OFlags::NOFOLLOW, Mode::empty())?;
    let mut levels = vec![Level {
        id: identity(&fstat(&current)?),
        names: vec![name.to_owned()],
    }];
    loop {
        let level = levels.last_mut().expect("the output's directory");
        if let Some(name) = level.names.pop() {
            let stat = statat(&current, &name, AtFlags::SYMLINK_NOFOLLOW)?;
            entry(&current, &name, &stat)?;
            if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
                continue;
            }
            if levels.len() > MAX_DEPTH + 1 {
                return Err(io::Error::other("output nested too deeply"));
            }
            let child = openat(&current, &name, DIRECTORY, Mode::empty())?;
            same(&child, &stat)?;
            levels.push(Level {
                id: identity(&stat),
                names: names(&child)?,
            });
            current = child;
            continue;
        }
        levels.pop();
        let Some(level) = levels.last() else {
            return Ok(());
        };
        left(&current)?;
        // `..` is never a link.
        let parent = openat(&current, "..", DIRECTORY, Mode::empty())?;
        if identity(&fstat(&parent)?) != level.id {
            return Err(changed("an output's directory moved"));
        }
        current = parent;
    }
}

/// Set the mode of the file or directory `name` in `dir`, which `stat`
/// describes, unless it is right already.
fn set_mode(dir: &OwnedFd, name: &OsStr, stat: &Stat, wanted: Mode) -> io::Result<()> {
    if mode(stat) == wanted {
        return Ok(());
    }
    // Does not wait for a FIFO that took the place of a file.
    let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    match openat(dir, name, flags, Mode::empty()) {
        Ok(opened) => {
            same(&opened, stat)?;
            return Ok(fchmod(&opened, wanted)?);
        }
        Err(rustix::io::Errno::ACCESS) => {}
        Err(error) => return Err(error.into()),
    }
    // Its builder left it unreadable, so it can't be opened.
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        // This needs no access to it, and the link in /proc leads to exactly
        // what was opened.
        let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let opened = openat(dir, name, flags, Mode::empty())?;
        same(&opened, stat)?;
        let link = format!("/proc/self/fd/{}", opened.as_raw_fd());
        Ok(rustix::fs::chmod(link, wanted)?)
    }
    #[cfg(target_os = "macos")]
    {
        // Changes a link itself, should one be there by now.
        rustix::fs::chmodat(dir, name, wanted, AtFlags::SYMLINK_NOFOLLOW)?;
        let now = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if identity(&now) != identity(stat) {
            return Err(changed("an output changed while its modes were set"));
        }
        Ok(())
    }
}

fn names(dir: &OwnedFd) -> io::Result<Vec<OsString>> {
    let mut names = Vec::new();
    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_bytes();
        if !matches!(name, b"." | b"..") {
            names.push(OsStr::from_bytes(name).to_owned());
        }
    }
    Ok(names)
}

fn mode(stat: &Stat) -> Mode {
    Mode::from_raw_mode(stat.st_mode & 0o7777)
}

/// The device and inode.
type Identity = (rustix::fs::Dev, u64);

fn identity(stat: &Stat) -> Identity {
    (stat.st_dev, stat.st_ino)
}

/// Refuse a descriptor for anything but what `stat` describes.
fn same(opened: impl AsFd, stat: &Stat) -> io::Result<()> {
    if identity(&fstat(opened)?) != identity(stat) {
        return Err(changed("an output changed while its modes were set"));
    }
    Ok(())
}

fn changed(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests;
