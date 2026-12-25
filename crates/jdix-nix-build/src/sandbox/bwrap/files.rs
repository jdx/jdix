//! Hands the files that setup left in `/build` to the next sandbox.
//!
//! Each sandbox has a `/build` of its own in memory. jdix opens that of the
//! first one before setup runs and reads it once all of that sandbox's
//! processes are gone. So no file is ever in a directory of the host, and the
//! kernel frees them all if jdix is killed.

use super::{BuildError, Command, Launcher, dev_file};
use command_fds::FdMapping;
use rustix::fs::{
    AtFlags, Dir, FileType, Mode, OFlags, ResolveFlags, chmodat, fchmod, openat, openat2,
    readlinkat, statat,
};
use rustix::io::Errno;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Seek};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Each file needs a descriptor until the sandbox has started, and many
/// systems allow 1024. [check_descriptors] counts what else needs one.
pub(crate) const MAX_ENTRIES: usize = 256;
/// Both copies are in memory for as long as the command runs.
pub(crate) const MAX_BYTES: u64 = 64 << 20;

/// A file for Bubblewrap's `--info-fd`.
pub(crate) fn info() -> io::Result<File> {
    use rustix::fs::{MemfdFlags, memfd_create};
    Ok(File::from(memfd_create(
        c"mise-develop",
        MemfdFlags::CLOEXEC,
    )?))
}

/// A sandbox that waits before it starts setup.
pub(crate) struct Setup {
    /// The `stat` of the sandbox's first process. It belongs to that process
    /// only, even if another one gets the same number later.
    first: File,
    build: io::Result<OwnedFd>,
}

impl Setup {
    /// `info` is what Bubblewrap wrote to its `--info-fd`.
    pub(crate) fn new(info: &File) -> io::Result<Self> {
        let mut text = vec![0; 4096];
        let count = info.read_at(&mut text, 0)?;
        let info: serde_json::Value = serde_json::from_slice(&text[..count])?;
        let process = info["child-pid"]
            .as_u64()
            .ok_or_else(|| io::Error::other("Bubblewrap named no process"))?;
        let process = PathBuf::from(format!("/proc/{process}"));
        let first = File::open(process.join("stat"))?;
        let flags = OFlags::DIRECTORY | OFlags::CLOEXEC;
        let build = rustix::fs::open(process.join("root"), flags | OFlags::PATH, Mode::empty())
            .and_then(|root| openat(root, "build", flags | OFlags::NOFOLLOW, Mode::empty()))
            .map_err(io::Error::from);
        Ok(Self { first, build })
    }

    /// Wait until no process of the sandbox is left. Bubblewrap can end a
    /// moment before them. The kernel kills them with the first one, which it
    /// shows as a zombie only after that.
    pub(crate) fn wait(&mut self) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            self.first.rewind()?;
            let mut stat = [0; 4096];
            let count = match io::Read::read(&mut self.first, &mut stat) {
                Err(error) if error.raw_os_error() == Some(Errno::SRCH.raw_os_error()) => {
                    return Ok(());
                }
                count => count?,
            };
            let state = memchr::memrchr(b')', &stat[..count]).and_then(|end| stat.get(end + 2));
            if matches!(state, None | Some(b'Z' | b'X')) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(io::Error::other(
                    "processes of the setup of the development shell don't end",
                ));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// What is in `/build`, or why it can't be handed on. Call [Self::wait]
    /// first.
    pub(crate) fn read(&self) -> Result<Files, String> {
        let unreadable = |error: &io::Error| format!("they can't be read ({error})");
        let build = self.build.as_ref().map_err(unreadable)?;
        // Setup can have changed the mode. Each sandbox starts with this one.
        fchmod(build, Mode::RWXU).map_err(|error| unreadable(&error.into()))?;
        read(build).map_err(|error| match error {
            Some(error) => unreadable(&error),
            None => format!(
                "there are more than {MAX_ENTRIES} entries or {} MiB",
                MAX_BYTES >> 20
            ),
        })
    }

    /// Whether setup left more than the `declared` files as they were and
    /// stdenv's `env-vars`, which it writes for every shell. If that can't be
    /// seen here, it counts as more if the shell `listed` anything else.
    pub(crate) fn left_more(&self, declared: &[(String, String)], listed: usize) -> bool {
        match &self.build {
            Ok(build) => left_more(build, declared).unwrap_or(true),
            Err(_) => listed > 0,
        }
    }
}

fn left_more(build: &OwnedFd, declared: &[(String, String)]) -> io::Result<bool> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let dir = openat(build, ".", flags | OFlags::DIRECTORY, Mode::empty())?;
    for entry in Dir::read_from(&dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let stat = statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return Ok(true);
        }
        if name.to_bytes() == b"env-vars" {
            continue;
        }
        let text = declared
            .iter()
            .find(|(file, _)| file.as_bytes() == name.to_bytes())
            .map(|(_, text)| text.as_bytes())
            .filter(|text| text.len() as u64 == stat.st_size as u64);
        let Some(text) = text else { return Ok(true) };
        let mut found = vec![0; text.len()];
        File::from(openat(&dir, name, flags, Mode::empty())?).read_exact_at(&mut found, 0)?;
        if found != text {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Refuse `mappings` that the child couldn't make. It moves those that are in
/// the way of others above all of them first.
pub(super) fn check_descriptors(mappings: &[FdMapping]) -> Result<(), BuildError> {
    use rustix::process::{Resource, getrlimit};
    /// For what other threads and starting a program open.
    const RESERVE: u64 = 32;
    let highest = mappings
        .iter()
        .map(|mapping| mapping.parent_fd.as_raw_fd().max(mapping.child_fd))
        .max()
        .unwrap_or(0);
    match getrlimit(Resource::Nofile).current {
        Some(limit) if highest as u64 + mappings.len() as u64 + RESERVE > limit => {
            Err(BuildError::Unsupported(format!(
                "they need more open files than the limit of {limit}"
            )))
        }
        _ => Ok(()),
    }
}

/// The files, directories and links of a `/build`. Sockets, pipes and devices
/// are left out, as nothing is left that uses them.
pub(crate) struct Files(Vec<(PathBuf, Entry)>);

enum Entry {
    Directory(u32),
    File(File, u32),
    Link(Vec<u8>),
}

/// None is for a tree that is too large.
fn read(root: &OwnedFd) -> Result<Files, Option<io::Error>> {
    let error = |error: Errno| Some(io::Error::from(error));
    let beneath = ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV;
    let directory = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut files: Vec<(PathBuf, Entry)> = Vec::new();
    let mut left = MAX_BYTES;
    let mut seen = 0;
    // Parents come before what they hold.
    let mut open = vec![PathBuf::new()];
    while let Some(parent) = open.pop() {
        let path = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            &parent
        };
        let dir = openat2(root, path, directory, Mode::empty(), beneath).map_err(error)?;
        for entry in Dir::read_from(&dir).map_err(error)? {
            let entry = entry.map_err(error)?;
            let name = entry.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            seen += 1;
            if seen > MAX_ENTRIES {
                return Err(None);
            }
            let stat = statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW).map_err(error)?;
            let path = parent.join(OsStr::from_bytes(name.to_bytes()));
            let kind = FileType::from_raw_mode(stat.st_mode);
            // No program gets to run as another user or group. Only a
            // directory has a use for the sticky bit.
            let kept = if kind == FileType::Directory {
                0o1777
            } else {
                0o777
            };
            let mode = stat.st_mode & kept;
            // No process is left that could put a link in its place.
            let allow = |needed: u32| {
                if mode & needed == needed {
                    return Ok(());
                }
                let mode = Mode::from_raw_mode(mode | needed);
                chmodat(&dir, name, mode, AtFlags::empty()).map_err(error)
            };
            let entry = match kind {
                FileType::Directory => {
                    allow(0o500)?;
                    open.push(path.clone());
                    Entry::Directory(mode)
                }
                FileType::RegularFile => {
                    left = left.checked_sub(stat.st_size as u64).ok_or(None)?;
                    allow(0o400)?;
                    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
                    let file = openat(&dir, name, flags, Mode::empty()).map_err(error)?;
                    Entry::File(file.into(), mode)
                }
                FileType::Symlink => {
                    let target = readlinkat(&dir, name, Vec::new()).map_err(error)?;
                    Entry::Link(target.into_bytes())
                }
                _ => continue,
            };
            files.push((path, entry));
        }
    }
    Ok(Files(files))
}

impl Files {
    /// Whether Bubblewrap can make them all: before 0.5.0 it can't give a file
    /// a mode, so programs would lose theirs.
    fn fits(&self, modes: bool) -> bool {
        modes
            || !self
                .0
                .iter()
                .any(|(_, entry)| matches!(entry, Entry::File(_, mode) if mode & 0o111 != 0))
    }

    /// Leave them out if Bubblewrap is too old for them.
    pub(crate) fn check(self) -> Result<Self, String> {
        if self.fits(has_modes(&Launcher::ask())) {
            return Ok(self);
        }
        Err("some are programs, which needs Bubblewrap 0.5.0".into())
    }

    /// Put them into the `/build` of `sandbox`, with descriptors from `fd` on.
    /// Returns the next free one and the number of arguments that Bubblewrap
    /// reads from the first.
    pub(super) fn mount(
        &self,
        launcher: &Launcher,
        fd: i32,
        sandbox: &mut Command,
        mappings: &mut Vec<FdMapping>,
    ) -> io::Result<(i32, usize)> {
        let modes = has_modes(launcher);
        let mut next = fd + 1;
        let mut args: Vec<Vec<u8>> = Vec::new();
        let mut last = Vec::new();
        for (path, entry) in &self.0 {
            let path = Path::new("/build").join(path);
            let path = path.as_os_str().as_bytes().to_owned();
            match entry {
                Entry::Directory(mode) => {
                    args.extend([b"--dir".to_vec(), path.clone()]);
                    if modes {
                        // Inner ones first, and all after what they hold.
                        let mode = format!("{mode:04o}").into_bytes();
                        last.push([b"--chmod".to_vec(), mode, path]);
                    }
                }
                Entry::File(file, mode) => {
                    if modes {
                        args.extend([b"--perms".to_vec(), format!("{mode:04o}").into_bytes()]);
                    }
                    args.extend([b"--file".to_vec(), next.to_string().into_bytes(), path]);
                    mappings.push(FdMapping {
                        parent_fd: file.try_clone()?.into(),
                        child_fd: next,
                    });
                    next += 1;
                }
                Entry::Link(target) => {
                    args.extend([b"--symlink".to_vec(), target.clone(), path]);
                }
            }
        }
        args.extend(last.into_iter().rev().flatten());
        let count = args.len();
        let mut text = Vec::new();
        for arg in args {
            text.extend(arg);
            text.push(0);
        }
        mappings.push(dev_file(fd, &text, false)?);
        sandbox.args(["--args", &fd.to_string()]);
        Ok((next, count))
    }
}

/// `--perms` came with the same release.
fn has_modes(launcher: &Launcher) -> bool {
    launcher.has("--chmod") != Some(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_that_cannot_be_handed_on_are_named() {
        let first = File::open("/proc/self/stat").unwrap();
        let build = Err(io::ErrorKind::PermissionDenied.into());
        let error = Setup { first, build }.read().err().unwrap();
        assert_eq!(error, "they can't be read (permission denied)");
        let file = || File::open("/dev/null").unwrap();
        let files = |mode| Files(vec![("name".into(), Entry::File(file(), mode))]);
        assert!(files(0o644).fits(false) && files(0o755).fits(true));
        assert!(!files(0o755).fits(false));
    }
}
