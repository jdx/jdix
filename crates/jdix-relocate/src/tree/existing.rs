// Compare with the result of the regular relocation walk. Only the
// authenticated source determines which paths we descend into or how
// many names and bytes we will accept from an existing tree.
use crate::{invalid, paths::Paths, unsupported};
use jdix_core::ordered::{self, Ordered};
use rustix::fs::{Mode, OFlags, open};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::thread;

#[derive(Clone)]
pub(crate) struct Existing {
    mount: u64,
    // The first host label seen. A label cannot be authenticated, so the
    // tree is not reused, but every byte is still compared first: a
    // difference is an edit, not a limit of the host.
    labels: Arc<Labels>,
    /// Below a directory that is something else. A link there can lead anywhere, so
    /// nothing is looked at, and everything is a [mismatch].
    pub(crate) skipped: bool,
}

type Labels = OnceLock<&'static str>;

impl Existing {
    pub(crate) fn open(prefix: &Path, paths: &Paths) -> io::Result<Self> {
        let target = Self::within(prefix)?;
        names(
            prefix,
            (paths.by_source.values())
                .filter(|path| paths.in_prefix(path))
                .map(|p| p.file_name().unwrap()),
        )?;
        Ok(target)
    }

    /// For some of the objects in `prefix`, which can hold others.
    pub(crate) fn within(prefix: &Path) -> io::Result<Self> {
        super::check_prefix(prefix)?;
        let labels = Arc::new(Labels::new());
        let target = Self {
            mount: checked_mount(prefix, &labels)?,
            labels,
            skipped: false,
        };
        target.directory_mode(prefix, 0o700)?;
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
        if self.skipped {
            return Err(mismatch(path));
        }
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
        let mut compare = self.compare(input, path, mode, expected.len() as u64)?;
        compare.write_all(expected)?;
        compare.finish().map(drop)
    }

    /// Like [Self::file], comparing the bytes written to the result, `len`
    /// in all.
    pub(super) fn compare<'a>(
        &self,
        input: &Path,
        path: &'a Path,
        mode: u32,
        len: u64,
    ) -> io::Result<Compare<'a>> {
        let meta = self.linked_metadata(path)?;
        if meta.nlink() != 1 {
            let source = input.symlink_metadata()?;
            if !source.is_file() || (source.dev(), source.ino()) != (meta.dev(), meta.ino()) {
                return Err(mismatch(path));
            }
        }
        if !meta.is_file() || meta.mode() & 0o7777 != mode || meta.len() != len {
            return Err(mismatch(path));
        }
        let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
        let file = File::from(open(path, flags, Mode::empty())?);
        let opened = file.metadata()?;
        if opened.dev() != meta.dev() || opened.ino() != meta.ino() {
            return Err(mismatch(path));
        }
        Ok(Compare { file, path })
    }
}

/// An existing file being compared: writing bytes it does not hold fails.
pub(super) struct Compare<'a> {
    file: File,
    path: &'a Path,
}

impl Write for Compare<'_> {
    fn write(&mut self, expected: &[u8]) -> io::Result<usize> {
        let mut buffer = [0; 16 * 1024];
        let len = expected.len().min(buffer.len());
        self.file.read_exact(&mut buffer[..len])?;
        if buffer[..len] != expected[..len] {
            return Err(mismatch(self.path));
        }
        Ok(len)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Compare<'_> {
    /// The file, once it holds nothing more.
    pub(super) fn finish(mut self) -> io::Result<File> {
        if self.file.read(&mut [0])? != 0 {
            return Err(mismatch(self.path));
        }
        Ok(self.file)
    }
}

/// The checks of [Existing] that do not depend on the expected bytes, for
/// every one of `paths` in `prefix`: the prefix has exactly mode 0700, and
/// each path is this user's, on the prefix's mount, without file flags,
/// unexpected extended attributes or ACLs. A host label returns
/// `Unsupported`, as [Existing::finish] does.
pub(crate) fn check_host(prefix: &Path, paths: &[PathBuf]) -> io::Result<()> {
    if prefix.symlink_metadata()?.mode() & 0o7777 != 0o700 {
        return Err(mismatch(prefix));
    }
    let labels = Labels::new();
    let mount = checked_mount(prefix, &labels)?;
    let uid = rustix::process::geteuid().as_raw();
    for path in paths {
        if path.symlink_metadata()?.uid() != uid || checked_mount(path, &labels)? != mount {
            return Err(mismatch(path));
        }
    }
    match labels.get() {
        Some(label) => Err(unsupported(*label)),
        None => Ok(()),
    }
}

/// Byte-for-byte comparisons of existing files with their expected bytes,
/// run on a bounded set of threads while the walk goes on. Comparisons are
/// numbered in walk order, and [Checks::finish] reports the failure that
/// comes first in that order: the one a walk comparing each file in turn
/// reports, whichever thread finishes first.
pub(crate) struct Checks {
    jobs: Ordered,
    /// How many walks share what one may hold in memory.
    walks: usize,
    /// If the walk goes on after a difference, see [Self::of_several]: why the host or
    /// this version refused a comparison, which says nothing about what is there.
    refused: Option<Arc<OnceLock<io::Error>>>,
}

/// With the walks themselves, 32 threads at most.
const THREADS_OF_A_SHARED_OBJECT: usize = 32 / ordered::MOST_THREADS - 1;

impl Checks {
    pub(crate) fn new() -> Self {
        Self::with(ordered::MOST_THREADS, 1, false)
    }

    /// For one of up to [ordered::MOST_THREADS] walks at once. A difference doesn't
    /// stop this one, so that it finds out whether this version refuses anything in the
    /// original.
    pub(crate) fn of_several() -> Self {
        Self::with(THREADS_OF_A_SHARED_OBJECT, ordered::MOST_THREADS, true)
    }

    fn with(threads: usize, walks: usize, goes_on: bool) -> Self {
        let cores = thread::available_parallelism().map_or(1, std::num::NonZero::get);
        Self {
            jobs: Ordered::new(cores.min(threads), "comparing an existing file"),
            walks,
            refused: goes_on.then(Arc::default),
        }
    }

    /// Queue a comparison of the existing file at `path` with `expected`,
    /// as [Existing::file] does. Once a queued comparison has failed, this
    /// returns an error to stop the walk, unless that goes on, and
    /// [Self::finish] reports the failure.
    pub(crate) fn file(
        &mut self,
        existing: Existing,
        input: &Path,
        path: &Path,
        mode: u32,
        expected: Vec<u8>,
    ) -> io::Result<()> {
        let (input, path) = (input.to_owned(), path.to_owned());
        let refused = self.refused.clone();
        let queued = self.jobs.run(
            expected.len().saturating_mul(self.walks),
            ordered::MOST_JOBS,
            Box::new(move |_| {
                let compared = existing.file(&input, &path, mode, &expected);
                compared.or_else(|error| difference(refused.as_deref(), error).map_or(Ok(()), Err))
            }),
        );
        match self.refused.is_some() {
            // It only fails after another one did, which [Self::finish] still reports.
            true => Ok(()),
            false => queued,
        }
    }

    /// The result of a comparison that the walk made itself. If the walk goes on, a
    /// difference is only recorded.
    pub(crate) fn compared(&mut self, result: io::Result<()>) -> io::Result<()> {
        match result {
            Err(error) if self.refused.is_some() => {
                let at = self.reserve();
                self.fail(at, error).map_or(Ok(()), Err)
            }
            result => result,
        }
    }

    /// Take the next number in walk order for a comparison made elsewhere,
    /// whose failure is passed to [Self::fail].
    pub(crate) fn reserve(&mut self) -> usize {
        self.jobs.reserve()
    }

    /// Record the failure of the comparison numbered `at` by [Self::reserve].
    /// [Self::finish] reports it if nothing earlier in walk order failed. Returns the
    /// error that stops the walk, or None if that goes on.
    pub(crate) fn fail(&self, at: usize, error: io::Error) -> Option<io::Error> {
        let error = difference(self.refused.as_deref(), error)?;
        let stop = self.jobs.fail(at, error);
        self.refused.is_none().then_some(stop)
    }

    /// Wait for every queued comparison, and report the first failure in
    /// walk order. If the walk went on, the second one is a refused comparison.
    pub(crate) fn finish(mut self) -> (io::Result<()>, Option<io::Error>) {
        let failed = self.jobs.finish().map_or(Ok(()), |(_, error)| Err(error));
        // Every job is done, so nothing else has it.
        let refused = self.refused.take().and_then(Arc::into_inner);
        (failed, refused.and_then(OnceLock::into_inner))
    }
}

/// `error` of a comparison, unless it was refused and that goes to `refused`.
fn difference(refused: Option<&OnceLock<io::Error>>, error: io::Error) -> Option<io::Error> {
    match refused {
        Some(refused) if error.kind() == io::ErrorKind::Unsupported => {
            let _ = refused.set(error);
            None
        }
        _ => Some(error),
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

    #[cfg(test)]
    refused_for_tests(path)?;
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

// A comparison made outside the queue, such as a staged Mach-O image's
// after its group is signed, is reported in its place in walk order.
#[cfg(test)]
#[test]
fn reserved_comparisons_keep_their_place_in_walk_order() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let labels = Arc::new(Labels::new());
    let existing = Existing {
        mount: checked_mount(dir.path(), &labels).unwrap(),
        labels,
        skipped: false,
    };
    let queued = dir.path().join("queued");
    fs::write(&queued, b"on disk").unwrap();
    fs::set_permissions(&queued, fs::Permissions::from_mode(0o444)).unwrap();
    let reserved = || io::Error::other("reserved");
    // Reserved first, queued second: the reserved failure is first.
    let mut checks = Checks::new();
    let at = checks.reserve();
    checks
        .file(
            existing.clone(),
            &queued,
            &queued,
            0o444,
            b"expected".to_vec(),
        )
        .unwrap();
    let _ = checks.fail(at, reserved());
    assert_eq!(checks.finish().0.unwrap_err().to_string(), "reserved");
    // Queued first, reserved second: the queued mismatch is first.
    let mut checks = Checks::new();
    checks
        .file(
            existing.clone(),
            &queued,
            &queued,
            0o444,
            b"expected".to_vec(),
        )
        .unwrap();
    let at = checks.reserve();
    let _ = checks.fail(at, reserved());
    let error = checks.finish().0.unwrap_err();
    assert_ne!(error.to_string(), "reserved");
    assert!(error.to_string().contains("queued"), "{error}");
}

/// What the host doesn't let it look at is no difference, and hides none.
#[cfg(test)]
#[test]
fn a_refused_comparison_is_no_difference() {
    let refusal = || unsupported("no metadata");
    for differs in [false, true] {
        let mut checks = Checks::of_several();
        assert!(checks.compared(Err(refusal())).is_ok());
        let at = checks.reserve();
        assert!(checks.fail(at, refusal()).is_none());
        if differs {
            assert!(checks.compared(Err(invalid("different"))).is_ok());
        }
        let (compared, refused) = checks.finish();
        assert_eq!(compared.is_err(), differs);
        assert_eq!(refused.unwrap().to_string(), "no metadata");
    }
}

// The slowest comparison comes first, and every later one fails at once.
// The first in walk order is reported anyway.
#[cfg(test)]
#[test]
fn checks_report_the_first_failure_in_walk_order() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let labels = Arc::new(Labels::new());
    let existing = Existing {
        mount: checked_mount(dir.path(), &labels).unwrap(),
        labels,
        skipped: false,
    };
    let first = dir.path().join("first");
    let mut expected = vec![0; 64 << 20];
    fs::write(&first, &expected).unwrap();
    fs::set_permissions(&first, fs::Permissions::from_mode(0o444)).unwrap();
    *expected.last_mut().unwrap() = 1;
    for _ in 0..3 {
        let mut checks = Checks::new();
        checks
            .file(existing.clone(), &first, &first, 0o444, expected.clone())
            .unwrap();
        for i in 0..64 {
            let missing = dir.path().join(format!("missing{i}"));
            // Refused once a comparison failed, as the walk then stops.
            let _ = checks.file(existing.clone(), &missing, &missing, 0o444, Vec::new());
        }
        let error = checks.finish().0.unwrap_err();
        assert_eq!(error.to_string(), mismatch(&first).to_string());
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
    #[cfg(test)]
    refused_for_tests(path)?;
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

/// The host refuses to say anything about a file with this name while [HOST_REFUSES] is
/// set, on whichever thread it is compared. Only one test has such a file.
#[cfg(test)]
pub(crate) const REFUSED_BY_HOST: &str = "refused-by-the-host";
#[cfg(test)]
pub(crate) static HOST_REFUSES: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
fn refused_for_tests(path: &Path) -> io::Result<()> {
    let refuses = HOST_REFUSES.load(std::sync::atomic::Ordering::SeqCst);
    match refuses && path.ends_with(REFUSED_BY_HOST) {
        true => Err(unsupported("the host refuses to look at it")),
        false => Ok(()),
    }
}

fn mismatch(path: &Path) -> io::Error {
    invalid(format!("relocation mismatch at {}", path.display()))
}
