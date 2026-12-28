//! Directory walks that hold a bounded number of descriptors whatever the
//! depth: macOS shells start with a soft limit of 256. A walk keeps the
//! directory it is in open, and returns to a parent through the child's
//! `..`, which is never a link, checked against the parent it left.

use crate::nar::invalid;
use rustix::fs::{Mode, OFlags, Stat, fstat, openat};
use std::fs::File;
use std::io;
use std::os::fd::AsFd;

/// A directory's device and inode.
pub(crate) type Identity = (rustix::fs::Dev, u64);

pub(crate) fn identity(stat: &Stat) -> Identity {
    (stat.st_dev, stat.st_ino)
}

/// Which mount a descriptor's inode is on. Stat of a mount point already
/// reports the mounted filesystem, so a directory is compared with its
/// parent. Without mount IDs (before Linux 5.8, or off Linux) the device
/// number stands in, which misses a bind mount of the same filesystem.
pub(crate) fn mount(fd: impl AsFd) -> io::Result<(bool, u64)> {
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{AtFlags, StatxFlags, statx};
        use rustix::io::Errno;
        let flags = AtFlags::EMPTY_PATH | AtFlags::SYMLINK_NOFOLLOW;
        match statx(&fd, "", flags, StatxFlags::MNT_ID) {
            Ok(stat)
                if StatxFlags::from_bits_retain(stat.stx_mask).contains(StatxFlags::MNT_ID) =>
            {
                return Ok((true, stat.stx_mnt_id));
            }
            // An older container runtime refuses the call instead.
            Ok(_) | Err(Errno::NOSYS | Errno::PERM) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok((false, fstat(fd)?.st_dev as u64))
}

/// The directory above `dir`. It must be the directory `id` names, the one
/// the walk passed through on its way down, or the tree moved meanwhile.
pub(crate) fn reopen_parent(dir: &File, id: Identity) -> io::Result<File> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let parent = File::from(openat(dir, "..", flags, Mode::empty())?);
    if identity(&fstat(&parent)?) != id {
        return Err(invalid("directory moved during the walk"));
    }
    Ok(parent)
}

/// Run `f` with `slot` holding `child`, a directory just opened inside the
/// directory `slot` holds, and no other descriptor for that directory, so a
/// recursive walk holds one descriptor whatever its depth. Afterwards
/// `slot` holds the outer directory again. After an error it may still
/// hold `child`.
pub(crate) fn within<T>(
    slot: &mut File,
    child: File,
    f: impl FnOnce(&mut File) -> io::Result<T>,
) -> io::Result<T> {
    let id = identity(&fstat(&*slot)?);
    drop(std::mem::replace(slot, child));
    let result = f(slot)?;
    *slot = reopen_parent(slot, id)?;
    Ok(result)
}

/// `depth` nested directories `d` below `top`, each with a file `f`.
#[cfg(test)]
pub(crate) fn nest(top: &std::path::Path, depth: usize) -> std::path::PathBuf {
    let mut dir = top.to_owned();
    for _ in 0..depth {
        dir.push("d");
    }
    std::fs::create_dir_all(&dir).unwrap();
    let mut level = dir.clone();
    loop {
        std::fs::write(level.join("f"), "x").unwrap();
        if level == top {
            return dir;
        }
        level.pop();
    }
}

/// Run the calling test again alone in a child process that may hold at most
/// `limit` descriptors, a limit no concurrent test should share. Returns
/// whether this is that child, which runs the test's body.
#[cfg(test)]
pub(crate) fn with_descriptor_limit(limit: u64) -> bool {
    with_limit(rustix::process::Resource::Nofile, limit)
}

/// As [with_descriptor_limit], for any limit of a process.
#[cfg(test)]
pub(crate) fn with_limit(resource: rustix::process::Resource, limit: u64) -> bool {
    use rustix::process::{Rlimit, setrlimit};
    const CHILD: &str = "MISE_TEST_LIMIT";
    if std::env::var_os(CHILD).is_some() {
        let limit = Rlimit {
            current: Some(limit),
            maximum: Some(limit),
        };
        setrlimit(resource, limit).unwrap();
        return true;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .env(CHILD, "1")
        .args(["--exact", "--test-threads=1"])
        .arg(std::thread::current().name().unwrap())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{output:?}"
    );
    false
}

#[test]
fn refuses_a_parent_the_walk_did_not_come_from() {
    let tmp = tempfile::tempdir().unwrap();
    for dir in ["a/b", "c"] {
        std::fs::create_dir_all(tmp.path().join(dir)).unwrap();
    }
    let a = File::open(tmp.path().join("a")).unwrap();
    let b = File::open(tmp.path().join("a/b")).unwrap();
    let id = identity(&fstat(&a).unwrap());
    reopen_parent(&b, id).unwrap();
    // Moved elsewhere while the walk was below it.
    std::fs::rename(tmp.path().join("a/b"), tmp.path().join("c/b")).unwrap();
    let error = reopen_parent(&b, id).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
}
