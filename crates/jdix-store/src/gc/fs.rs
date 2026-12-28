//! Filesystem capability classification for store garbage collection.
//!
//! Store reclamation ([super::Registry::reclaim] and [super::Registry::collect])
//! requires persistent inode numbers across restarts for crash-safe journal
//! recovery, along with `flock(2)`, `RENAME_NOREPLACE`, and (on Linux)
//! `openat2(2)` with `RESOLVE_NO_XDEV`.
//!
//! Reclamation does not reject filesystems by magic number on its own; it
//! fails closed whenever an invariant is violated at runtime (for example,
//! inode renumbering on overlayfs copy-up or recovery). Callers that want to
//! check filesystem suitability before enabling reclamation can query
//! [filesystem_support].

use rustix::fs::{Mode, OFlags, fstatfs, open};
use std::fs::File;
use std::io;
use std::path::Path;

/// Known filesystem reclamation properties for a store directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FilesystemSupport {
    /// Local filesystem with persistent inode numbers across remounts and
    /// restarts (for example ext2/3/4, XFS, Btrfs, ZFS, F2FS, bcachefs, APFS,
    /// or HFS+).
    PersistentInodes,
    /// Ephemeral in-memory filesystem (for example Linux `tmpfs`): inodes are
    /// stable for the mount's lifetime and no orphaned reclamation state
    /// survives a reboot.
    Ephemeral,
    /// Stacked overlay filesystem (for example Linux OverlayFS): upper-layer
    /// objects work within a single container lifetime, but lower-layer
    /// copy-up and cross-restart journal recovery are not guaranteed and fail
    /// closed.
    Overlay,
    /// Any other filesystem (for example FUSE, NFS, or SMB) whose
    /// persistent-inode semantics cannot be confirmed from its filesystem type
    /// alone.
    Unknown,
}

impl FilesystemSupport {
    /// Whether this filesystem is known to satisfy the persistent-inode
    /// requirement of [super::Registry::reclaim] and [super::Registry::collect]
    /// across restarts.
    #[must_use]
    pub fn supports_reclaim(self) -> bool {
        matches!(self, Self::PersistentInodes | Self::Ephemeral)
    }
}

/// Inspect the filesystem hosting `store` without following a final symlink.
///
/// Fails if `store` does not exist, is a symlink, is not a directory, or
/// cannot be queried.
pub fn filesystem_support(store: &Path) -> io::Result<FilesystemSupport> {
    // Trim trailing slashes and `/.` (while preserving `/`) so a trailing
    // separator does not resolve a final symlink before `O_NOFOLLOW` applies.
    let store = store.components().as_path();
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let dir = File::from(open(store, flags, Mode::empty())?);
    let stat = fstatfs(&dir)?;
    #[cfg(target_os = "linux")]
    {
        Ok(classify_linux_magic(stat.f_type as u32))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(classify_macos_fstype(&stat.f_fstypename))
    }
}

#[cfg(any(target_os = "linux", test))]
const EXT_SUPER_MAGIC: u32 = 0xEF53;
#[cfg(any(target_os = "linux", test))]
const XFS_SUPER_MAGIC: u32 = 0x5846_5342;
#[cfg(any(target_os = "linux", test))]
const BTRFS_SUPER_MAGIC: u32 = 0x9123_683E;
#[cfg(any(target_os = "linux", test))]
const ZFS_SUPER_MAGIC: u32 = 0x2FC1_2FC1;
#[cfg(any(target_os = "linux", test))]
const F2FS_SUPER_MAGIC: u32 = 0xF2F5_2010;
#[cfg(any(target_os = "linux", test))]
const BCACHEFS_SUPER_MAGIC: u32 = 0xCA45_1A4E;
#[cfg(any(target_os = "linux", test))]
const TMPFS_MAGIC: u32 = 0x0102_1994;
#[cfg(any(target_os = "linux", test))]
const OVERLAYFS_SUPER_MAGIC: u32 = 0x794C_7630;

#[cfg(any(target_os = "linux", test))]
fn classify_linux_magic(magic: u32) -> FilesystemSupport {
    match magic {
        EXT_SUPER_MAGIC | XFS_SUPER_MAGIC | BTRFS_SUPER_MAGIC | ZFS_SUPER_MAGIC
        | F2FS_SUPER_MAGIC | BCACHEFS_SUPER_MAGIC => FilesystemSupport::PersistentInodes,
        TMPFS_MAGIC => FilesystemSupport::Ephemeral,
        OVERLAYFS_SUPER_MAGIC => FilesystemSupport::Overlay,
        _ => FilesystemSupport::Unknown,
    }
}

#[cfg(target_os = "macos")]
fn classify_macos_fstype(name: &[std::ffi::c_char]) -> FilesystemSupport {
    let bytes: Vec<u8> = name
        .iter()
        .take_while(|&&byte| byte != 0)
        .map(|&byte| byte as u8)
        .collect();
    classify_macos_name(&bytes)
}

#[cfg(any(target_os = "macos", test))]
fn classify_macos_name(name: &[u8]) -> FilesystemSupport {
    match name {
        b"apfs" | b"hfs" => FilesystemSupport::PersistentInodes,
        _ => FilesystemSupport::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_linux_filesystems() {
        for magic in [
            EXT_SUPER_MAGIC,
            XFS_SUPER_MAGIC,
            BTRFS_SUPER_MAGIC,
            ZFS_SUPER_MAGIC,
            F2FS_SUPER_MAGIC,
            BCACHEFS_SUPER_MAGIC,
        ] {
            let support = classify_linux_magic(magic);
            assert_eq!(support, FilesystemSupport::PersistentInodes, "{magic:#x}");
            assert!(support.supports_reclaim(), "{magic:#x}");
        }

        let tmpfs = classify_linux_magic(TMPFS_MAGIC);
        assert_eq!(tmpfs, FilesystemSupport::Ephemeral);
        assert!(tmpfs.supports_reclaim());

        let overlay = classify_linux_magic(OVERLAYFS_SUPER_MAGIC);
        assert_eq!(overlay, FilesystemSupport::Overlay);
        assert!(!overlay.supports_reclaim());

        // FUSE, NFS, SMB2, and unknown magic values fail closed for supports_reclaim.
        for magic in [0x6573_5546, 0x6969, 0xFE53_4D42, 0] {
            let support = classify_linux_magic(magic);
            assert_eq!(support, FilesystemSupport::Unknown, "{magic:#x}");
            assert!(!support.supports_reclaim(), "{magic:#x}");
        }
    }

    #[test]
    fn classifies_macos_filesystems() {
        for name in [b"apfs".as_slice(), b"hfs".as_slice()] {
            let support = classify_macos_name(name);
            assert_eq!(support, FilesystemSupport::PersistentInodes);
            assert!(support.supports_reclaim());
        }
        for name in [
            b"nfs".as_slice(),
            b"smbfs".as_slice(),
            b"fuse".as_slice(),
            b"".as_slice(),
        ] {
            let support = classify_macos_name(name);
            assert_eq!(support, FilesystemSupport::Unknown);
            assert!(!support.supports_reclaim());
        }
    }

    #[test]
    fn queries_real_directory_and_rejects_symlinks_and_missing_paths() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let _ = filesystem_support(tmp.path())?;

        let missing = tmp.path().join("missing");
        assert_eq!(
            filesystem_support(&missing).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );

        let file = tmp.path().join("file");
        std::fs::write(&file, b"x")?;
        assert!(filesystem_support(&file).is_err());

        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(tmp.path(), &link)?;
        assert!(filesystem_support(&link).is_err());

        // Trailing slashes and `/.` must not bypass `O_NOFOLLOW` on a symlink
        // to a directory.
        for suffix in ["/", "///", "/."] {
            let mut with_suffix = link.as_os_str().to_os_string();
            with_suffix.push(suffix);
            assert!(
                filesystem_support(Path::new(&with_suffix)).is_err(),
                "expected symlink with suffix {suffix:?} to be rejected"
            );
        }

        // Root `/` remains valid after trailing-separator normalization.
        let _ = filesystem_support(Path::new("/"))?;
        Ok(())
    }
}
