// Compare with the result of the regular relocation walk. Only the
// authenticated source determines which paths we descend into or how
// many names and bytes we will accept from an existing tree.
use crate::{invalid, paths::Paths, unsupported};
use rustix::fs::{Mode, OFlags, open};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Arc, OnceLock};

#[derive(Clone)]
pub(crate) struct Existing {
    mount: u64,
    // The first host label seen. A label cannot be authenticated, so the
    // tree is not reused, but every byte is still compared first: a
    // difference is an edit, not a limit of the host.
    labels: Arc<Labels>,
}

type Labels = OnceLock<&'static str>;

impl Existing {
    pub(crate) fn open(prefix: &Path, paths: &Paths) -> io::Result<Self> {
        super::check_prefix(prefix)?;
        let labels = Arc::new(Labels::new());
        let target = Self {
            mount: checked_mount(prefix, &labels)?,
            labels,
        };
        target.directory_mode(prefix, 0o700)?;
        names(
            prefix,
            paths.by_source.values().map(|p| p.file_name().unwrap()),
        )?;
        Ok(target)
    }

    /// After the whole tree matched: whether a host label prevents reuse.
    pub(crate) fn finish(&self) -> io::Result<()> {
        match self.labels.get() {
            Some(label) => Err(unsupported(*label)),
            None => Ok(()),
        }
    }

    fn metadata(&self, path: &Path) -> io::Result<fs::Metadata> {
        let meta = self.linked_metadata(path)?;
        if !meta.is_dir() && meta.nlink() != 1 {
            return Err(mismatch(path));
        }
        Ok(meta)
    }

    // Like [Self::metadata], with any number of links.
    fn linked_metadata(&self, path: &Path) -> io::Result<fs::Metadata> {
        let meta = path.symlink_metadata()?;
        if meta.uid() != rustix::process::geteuid().as_raw()
            || checked_mount(path, &self.labels)? != self.mount
        {
            return Err(mismatch(path));
        }
        Ok(meta)
    }

    /// A directory of a published object, which [super::seal] left read-only.
    pub(super) fn directory(&self, path: &Path) -> io::Result<()> {
        self.directory_mode(path, 0o555)
    }

    fn directory_mode(&self, path: &Path, mode: u32) -> io::Result<()> {
        let meta = self.metadata(path)?;
        if !meta.is_dir() || meta.mode() & 0o7777 != mode {
            return Err(mismatch(path));
        }
        Ok(())
    }

    pub(super) fn link(&self, path: &Path, target: &Path) -> io::Result<()> {
        if !self.metadata(path)?.is_symlink()
            || fs::read_link(path)?.as_os_str() != target.as_os_str()
        {
            return Err(mismatch(path));
        }
        Ok(())
    }

    /// A file of a published object. It has one link, or is the same
    /// inode as its input: an unchanged store file a prefix hard-linked.
    /// Its bytes are compared either way.
    pub(super) fn file(
        &self,
        input: &Path,
        path: &Path,
        mode: u32,
        expected: &[u8],
    ) -> io::Result<()> {
        let meta = self.linked_metadata(path)?;
        if meta.nlink() != 1 {
            let source = input.symlink_metadata()?;
            if !source.is_file() || (source.dev(), source.ino()) != (meta.dev(), meta.ino()) {
                return Err(mismatch(path));
            }
        }
        if !meta.is_file() || meta.mode() & 0o7777 != mode || meta.len() != expected.len() as u64 {
            return Err(mismatch(path));
        }
        let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
        let mut file = File::from(open(path, flags, Mode::empty())?);
        let opened = file.metadata()?;
        if opened.dev() != meta.dev() || opened.ino() != meta.ino() {
            return Err(mismatch(path));
        }
        let mut buffer = [0; 16 * 1024];
        for chunk in expected.chunks(buffer.len()) {
            let bytes = &mut buffer[..chunk.len()];
            file.read_exact(bytes)?;
            if chunk != bytes {
                return Err(mismatch(path));
            }
        }
        if file.read(&mut buffer[..1])? != 0 {
            return Err(mismatch(path));
        }
        Ok(())
    }
}

pub(super) fn names<'a>(dir: &Path, expected: impl Iterator<Item = &'a OsStr>) -> io::Result<()> {
    let mut remaining = expected.collect::<BTreeSet<_>>();
    for entry in dir.read_dir()? {
        if !remaining.remove(entry?.file_name().as_os_str()) {
            return Err(mismatch(dir));
        }
    }
    if !remaining.is_empty() {
        return Err(mismatch(dir));
    }
    Ok(())
}

// OverlayFS files and their parent can have different device numbers.
// Check the actual mount instead, which also rejects same-device bind mounts.
#[cfg(target_os = "linux")]
fn checked_mount(path: &Path, labels: &Labels) -> io::Result<u64> {
    use rustix::fs::{AtFlags, CWD, StatxFlags, statx};

    let id = StatxFlags::MNT_ID;
    let info = statx(CWD, path, AtFlags::SYMLINK_NOFOLLOW, id)?;
    if info.stx_mask & id.bits() == 0 {
        return Err(unsupported("cannot determine relocation mount ID"));
    }
    let mut buf = [0; SELINUX.len()];
    let names = rustix::fs::llistxattr(path, &mut buf[..]).map(|size| &buf[..size]);
    #[cfg(test)]
    let names = if labeled_for_tests() {
        Ok(SELINUX)
    } else {
        names
    };
    if let Some(label) = check_attributes(names)? {
        labels.get_or_init(|| label);
    }
    Ok(info.stx_mnt_id)
}

#[cfg(target_os = "linux")]
const SELINUX: &[u8] = b"security.selinux\0";

// NARs have no labels. An inherited SELinux label is indistinguishable
// from a later edit without a trusted policy for this prefix. Distinguish
// that limitation from unexpected metadata such as capabilities or ACLs.
#[cfg(target_os = "linux")]
fn check_attributes(names: rustix::io::Result<&[u8]>) -> io::Result<Option<&'static str>> {
    use rustix::io::Errno;
    match names {
        Ok([]) => Ok(None),
        Ok(SELINUX) => Ok(Some("cannot authenticate SELinux labels for reuse")),
        Err(Errno::NOTSUP) => Err(unsupported("reuse requires extended attribute inspection")),
        Ok(_) | Err(Errno::RANGE) => Err(invalid("unexpected relocated extended attributes")),
        Err(e) => Err(e.into()),
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn distinguishes_platform_limits_from_unexpected_metadata() {
    use rustix::io::Errno;
    use std::io::ErrorKind;
    assert!(check_attributes(Ok(SELINUX)).unwrap().is_some());
    assert_eq!(
        check_attributes(Err(Errno::NOTSUP)).unwrap_err().kind(),
        ErrorKind::Unsupported
    );
    for result in [Ok(b"security.capability\0".as_slice()), Err(Errno::RANGE)] {
        assert_eq!(
            check_attributes(result).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }
    assert_eq!(
        check_attributes(Err(Errno::ACCESS)).unwrap_err().kind(),
        ErrorKind::PermissionDenied
    );
}

// macOS has no bind mounts, so a mounted volume is its own device. NARs
// have no file flags, extended attributes or access control lists, and
// relocation sets none.
#[cfg(target_os = "macos")]
fn checked_mount(path: &Path, labels: &Labels) -> io::Result<u64> {
    let info = rustix::fs::lstat(path)?;
    if info.st_flags != 0 {
        return Err(invalid("unexpected relocated file flags"));
    }
    let mut buf = [0; PROVENANCE.len()];
    let names = rustix::fs::llistxattr(path, &mut buf[..]).map(|size| &buf[..size]);
    #[cfg(test)]
    let names = if labeled_for_tests() {
        Ok(PROVENANCE)
    } else {
        names
    };
    if let Some(label) = check_attributes(names)? {
        labels.get_or_init(|| label);
    }
    check_acl(exacl::getfacl(path, exacl::AclOption::SYMLINK_ACL).map(|acl| acl.len()))?;
    Ok(info.st_dev as u64)
}

// An ACL entry can grant another user write access that the mode bits do
// not show, and listxattr hides the attribute that stores it. Read the
// extended ACL itself, without following a final symlink. Any entry is a
// mismatch, so the prefix is rebuilt instead of reused.
#[cfg(target_os = "macos")]
fn check_acl(entries: io::Result<usize>) -> io::Result<()> {
    match entries {
        Ok(0) => Ok(()),
        Ok(_) => Err(invalid("unexpected relocated access control list")),
        Err(e)
            if e.kind() == io::ErrorKind::Unsupported
                || e.raw_os_error() == Some(rustix::io::Errno::NOTSUP.raw_os_error()) =>
        {
            Err(unsupported("reuse requires access control list inspection"))
        }
        Err(e) => Err(e),
    }
}

// macOS 13 and later can label files written by a process that Gatekeeper
// tracks. Like an SELinux label on Linux, an inherited label is
// indistinguishable from a later edit, so this is a limit of reuse.
#[cfg(target_os = "macos")]
const PROVENANCE: &[u8] = b"com.apple.provenance\0";

#[cfg(target_os = "macos")]
fn check_attributes(names: rustix::io::Result<&[u8]>) -> io::Result<Option<&'static str>> {
    use rustix::io::Errno;
    match names {
        Ok([]) => Ok(None),
        Ok(PROVENANCE) => Ok(Some("cannot authenticate macOS provenance for reuse")),
        Err(Errno::NOTSUP) => Err(unsupported("reuse requires extended attribute inspection")),
        Ok(_) | Err(Errno::RANGE) => Err(invalid("unexpected relocated extended attributes")),
        Err(e) => Err(e.into()),
    }
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn distinguishes_platform_limits_from_unexpected_metadata() {
    use rustix::io::Errno;
    use std::io::ErrorKind;
    assert!(check_attributes(Ok(PROVENANCE)).unwrap().is_some());
    assert_eq!(
        check_attributes(Err(Errno::NOTSUP)).unwrap_err().kind(),
        ErrorKind::Unsupported
    );
    for result in [Ok(b"com.apple.quarantine\0".as_slice()), Err(Errno::RANGE)] {
        assert_eq!(
            check_attributes(result).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }
    check_acl(Ok(0)).unwrap();
    assert_eq!(check_acl(Ok(1)).unwrap_err().kind(), ErrorKind::InvalidData);
    let notsup = io::Error::from_raw_os_error(Errno::NOTSUP.raw_os_error());
    assert_eq!(
        check_acl(Err(notsup)).unwrap_err().kind(),
        ErrorKind::Unsupported
    );
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn checked_mount(_: &Path, _: &Labels) -> io::Result<u64> {
    Err(unsupported(
        "cannot verify relocated metadata on this platform",
    ))
}

// Tests cannot give files a real SELinux label or macOS provenance, so
// they can make every path look labeled on the current thread.
#[cfg(test)]
thread_local! {
    pub(crate) static LABELED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
fn labeled_for_tests() -> bool {
    LABELED.get()
}

fn mismatch(path: &Path) -> io::Error {
    invalid(format!("relocation mismatch at {}", path.display()))
}
