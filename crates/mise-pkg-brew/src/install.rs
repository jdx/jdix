use crate::{Bottle, Target, invalid};
use mise_pkg_core::{FileLock, PackageEnvironment};
use rustix::fs::{CWD, RenameFlags, renameat_with};
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

mod archive;
mod discovery;
mod elf;
mod lock;
mod macho;
mod manifest;
mod pair;
mod receipt;
pub use lock::PinnedManifest;
pub use manifest::MAX_ARCHIVE;
pub use pair::{BottleInput, InstalledPair, install_pair};
pub use receipt::check_prefix;

const LOCK: &str = ".mise-pkg-brew.lock";
const STAGE: &str = ".mise-pkg-brew-stage-";
fn marker(stage: &Path) -> PathBuf {
    // Both the stage builder and recovery scan require an ASCII suffix.
    let name = stage.file_name().unwrap().to_str().unwrap();
    stage.join(format!(".mise-pkg-brew-owner-{}", &name[STAGE.len()..]))
}

// An interrupted creator must never leave an unreadable lock at its final
// name, even if umask masked every owner bit. Racing creators reopen the
// winner's inode. Avoid a hard-link fallback, which can leave nlink > 1.
fn open_lock(parent: &Path, directory: &fs::File) -> io::Result<fs::File> {
    use rustix::fs::{Mode, OFlags, openat};
    use rustix::io::Errno;

    let flags = OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let open_existing = || openat(directory, LOCK, flags, Mode::empty()).map(fs::File::from);
    match open_existing() {
        Ok(file) => return Ok(file),
        Err(Errno::NOENT) => {}
        Err(err) => return Err(err.into()),
    }
    let candidate = tempfile::NamedTempFile::new_in(parent)?;
    candidate
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))?;
    match renameat_with(
        CWD,
        candidate.path(),
        directory,
        LOCK,
        RenameFlags::NOREPLACE,
    ) {
        Ok(()) => Ok(candidate.into_file()),
        Err(Errno::EXIST) => Ok(open_existing()?),
        Err(err) => Err(err.into()),
    }
}

// Serialize staging per private parent. The kernel releases the lock even
// after a crash. Only remove marked staging containers, never a published keg.
fn lock_parent(parent: &Path) -> io::Result<FileLock> {
    use rustix::fs::{Mode, OFlags, open};

    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let directory = fs::File::from(open(parent, flags, Mode::empty())?);
    let meta = directory.metadata()?;
    if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o077 != 0 {
        return Err(invalid("expected a private, user-owned parent directory"));
    }
    // Exclusive locks on NFS require a writable descriptor. Never unlink
    // the lock file, since a waiting publisher may already have it open.
    let lock = open_lock(parent, &directory)?;
    let meta = lock.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.uid() != rustix::process::geteuid().as_raw() {
        return Err(invalid("expected a private lock file"));
    }
    lock.set_permissions(fs::Permissions::from_mode(0o600))?;
    let lock = FileLock::exclusive(lock)?;
    for entry in fs::read_dir(parent)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(suffix) = name.as_encoded_bytes().strip_prefix(STAGE.as_bytes()) else {
            continue;
        };
        if suffix.len() != 16
            || !suffix.iter().all(u8::is_ascii_alphanumeric)
            || !entry.file_type()?.is_dir()
        {
            continue;
        }
        if marker(&entry.path())
            .symlink_metadata()
            .is_ok_and(|m| m.is_dir())
        {
            cleanup(&entry.path())?;
        } else {
            // A crash can leave an empty directory before marker creation
            // or after marker removal. Never recurse without a valid marker.
            match fs::remove_dir(entry.path()) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(lock)
}

// Preserve the marker across interrupted cleanup so the next attempt can
// distinguish an abandoned payload from unrelated files in the same parent.
fn cleanup(stage: &Path) -> io::Result<()> {
    let payload = stage.join("payload");
    match fs::remove_dir_all(&payload) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            restore_directory_access(&payload)?;
            fs::remove_dir_all(payload)?;
        }
        Err(e) => return Err(e),
    }
    fs::remove_dir(marker(stage))?;
    fs::remove_dir(stage)
}

// A crash between mkdir and chmod can leave even the owner unable to
// traverse a directory. Only repair directories inside the locked, marked
// payload. A link (including a link at the payload root) is never followed.
fn restore_directory_access(payload: &Path) -> io::Result<()> {
    let mut pending = vec![payload.to_owned()];
    while let Some(path) = pending.pop() {
        let meta = path.symlink_metadata()?;
        if !meta.is_dir() {
            continue;
        }
        if meta.mode() & 0o700 != 0o700 {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        }
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    Ok(())
}

// Creation modes are filtered by umask, even for the owner's bits.
// Set exact private modes before reopening or publishing anything.
fn private_dir(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new().mode(0o700).create(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(data)
}

struct Stage(PathBuf);

impl Drop for Stage {
    fn drop(&mut self) {
        // After publication, a cleanup failure must not report a failed install.
        let _ = cleanup(&self.0);
    }
}

/// Local, relocated output. Only the caller's original bottle and manifest
/// digests identify upstream bytes. Never serialize these paths into a lock.
#[derive(Debug)]
pub struct Installed {
    pub prefix: PathBuf,
    /// Candidate discovery paths. Before using these paths for a build, the
    /// caller must verify that its scoped pkg-config resolves the expected
    /// module and version and selects headers and libraries from this prefix.
    /// Shared libraries carry no search path: on Linux they are found by
    /// SONAME and on macOS by an `@rpath/` install name. A consumer must add
    /// `runtime_dirs` to its own search path, such as with `-Wl,-rpath,<dir>`.
    pub environment: PackageEnvironment,
}

impl Bottle {
    /// Install a dependency-free development library from a trusted plan.
    /// Supply the raw OCI image index, its independently trusted SHA-256 from
    /// the lock, and the gzipped tarball. Both digests must match before extraction.
    ///
    /// The caller specifies the target. For x86-64 Linux it guarantees a Core 2
    /// or newer CPU, and Linux bottles can be staged on either supported host.
    /// Apple silicon bottles can be staged only on macOS, which re-signs each
    /// rewritten library ad hoc. Only unrevisioned, unrebuilt bottles with no
    /// binary patch list, simple sibling links and supported pkg-config, ELF
    /// or Mach-O edits are accepted.
    ///
    /// Supply a new absolute prefix under a trusted, private user-owned directory.
    /// The parent reserves the `.mise-pkg-brew` namespace for locks and stages.
    /// Calls sharing it serialize to reclaim interrupted stages on retry.
    /// A successful call publishes the complete prefix in one no-replace rename.
    /// Existing paths are never reused. No Brew commands or hooks run.
    ///
    /// Success verifies artifact identity and stages the files. The installer
    /// does not execute pkg-config or interpret arbitrary flags in .pc files.
    /// Check discovery separately as described on [Installed::environment]
    /// before activating the package. In particular, a pinned .pc file can
    /// contain absolute paths outside this prefix.
    pub fn install(
        &self,
        manifest_sha256: &str,
        manifest: &[u8],
        archive: &[u8],
        target: Target,
        prefix: &Path,
    ) -> io::Result<Installed> {
        supported_host(target)?;
        let tab = manifest::verify(
            self,
            manifest_sha256,
            manifest,
            archive,
            target,
            manifest::Role::Single,
        )?;
        publish(prefix, |payload| {
            let keg = prepare_keg(payload, self)?;
            archive::extract(
                &payload.join("Cellar"),
                &keg,
                archive,
                tab,
                archive::Mode::Single,
            )?;
            let path = prefix.join("opt").join(&self.name);
            let lib = path.join("lib");
            let environment = PackageEnvironment {
                include_dirs: vec![path.join("include")],
                library_dirs: vec![lib.clone()],
                pkg_config_dirs: vec![lib.join("pkgconfig")],
                runtime_dirs: vec![lib],
                cmake_prefixes: vec![path],
            };
            Ok(Installed {
                prefix: prefix.into(),
                environment,
            })
        })
    }
}

fn prepare_keg(payload: &Path, bottle: &Bottle) -> io::Result<PathBuf> {
    let keg = Path::new(&bottle.name).join(&bottle.version);
    symlink(
        Path::new("../Cellar").join(&keg),
        payload.join("opt").join(&bottle.name),
    )?;
    Ok(keg)
}

fn prefix_parent(prefix: &Path) -> io::Result<&Path> {
    let parent = prefix
        .parent()
        .filter(|_| prefix.is_absolute() && prefix.file_name().is_some())
        .ok_or_else(|| invalid("expected an absolute installation prefix"))?;
    // Both pkg-config and CMake consume path lists. CMake additionally
    // treats semicolons as list separators on Unix.
    if prefix
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .any(|b| matches!(b, b':' | b';'))
    {
        return Err(invalid("ambiguous package discovery path"));
    }
    if prefix
        .file_name()
        .unwrap()
        .as_encoded_bytes()
        .starts_with(b".mise-pkg-brew")
    {
        return Err(invalid("reserved staging name"));
    }
    Ok(parent)
}

/// Refuse a target this host cannot stage before anything is written. Locking
/// stays host-independent.
fn supported_host(target: Target) -> io::Result<()> {
    if matches!(target, Target::MacOsArm64 { .. }) && !cfg!(target_os = "macos") {
        return Err(macho::unsupported_host());
    }
    Ok(())
}

fn publish<T>(prefix: &Path, stage_contents: impl FnOnce(&Path) -> io::Result<T>) -> io::Result<T> {
    let parent = prefix_parent(prefix)?;
    let _lock = lock_parent(parent)?;
    let stage = tempfile::Builder::new()
        .prefix(STAGE)
        .rand_bytes(16)
        .tempdir_in(parent)?;
    fs::set_permissions(stage.path(), fs::Permissions::from_mode(0o700))?;
    // A single mkdir publishes the complete marker before any payload.
    private_dir(&marker(stage.path()))?;
    let stage = Stage(stage.keep());
    let payload = stage.0.join("payload");
    private_dir(&payload)?;
    let cellar = payload.join("Cellar");
    private_dir(&cellar)?;
    private_dir(&payload.join("opt"))?;
    let result = stage_contents(&payload)?;
    renameat_with(CWD, payload, CWD, prefix, RenameFlags::NOREPLACE)?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn racing_lock_creators_share_one_reopenable_inode() {
        let parent = tempfile::tempdir().unwrap();
        fs::set_permissions(parent.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let directory = fs::File::open(parent.path()).unwrap();
        let barrier = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            let creators: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        open_lock(parent.path(), &directory).unwrap()
                    })
                })
                .collect();
            let locks: Vec<_> = creators.into_iter().map(|t| t.join().unwrap()).collect();
            let winner = fs::File::open(parent.path().join(LOCK))
                .unwrap()
                .metadata()
                .unwrap();
            assert_eq!(winner.mode() & 0o777, 0o600);
            assert_eq!(winner.nlink(), 1);
            for lock in locks {
                assert_eq!(lock.metadata().unwrap().ino(), winner.ino());
            }
        });
        assert_eq!(fs::read_dir(parent.path()).unwrap().count(), 1);
    }
}
