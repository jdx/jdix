// Compare with the result of the regular relocation walk. Only the
// authenticated source determines which paths we descend into or how
// many names and bytes we will accept from an existing tree.
use crate::{invalid, paths::Paths, unsupported};
use rustix::fs::{Mode, OFlags, open};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, mpsc};
use std::thread;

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
    shared: Arc<Shared>,
    jobs: Option<mpsc::Sender<Job>>,
    workers: Vec<thread::JoinHandle<()>>,
    next: usize,
}

struct Shared {
    queued: Mutex<Queued>,
    room: Condvar,
    /// The first failure in walk order so far, by its number.
    failed: Mutex<Option<(usize, io::Error)>>,
    /// Tests hold this to keep received jobs from running.
    #[cfg(test)]
    gate: std::sync::RwLock<()>,
}

struct Job {
    at: usize,
    existing: Existing,
    input: PathBuf,
    path: PathBuf,
    mode: u32,
    expected: Vec<u8>,
}

/// Comparisons queued or running.
#[derive(Default)]
struct Queued {
    jobs: usize,
    /// Their expected bytes.
    bytes: usize,
}

/// At most this many threads compare files.
const CHECK_THREADS: usize = 8;
/// At most this many expected bytes wait for comparison, unless one file
/// alone is larger.
const QUEUED_BYTES: usize = 256 << 20;
/// At most this many comparisons wait or run, however small their files,
/// so a tree of many empty files cannot queue a job and two paths for each.
const QUEUED_JOBS: usize = 8 * CHECK_THREADS;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    fn failed_before(&self, at: usize) -> bool {
        lock(&self.failed)
            .as_ref()
            .is_some_and(|(first, _)| *first < at)
    }

    fn fail(&self, at: usize, error: io::Error) {
        let mut failed = lock(&self.failed);
        if failed.as_ref().is_none_or(|(first, _)| at < *first) {
            *failed = Some((at, error));
        }
    }
}

/// Returns a job's bytes to the queue's budget, even if comparing panicked.
struct Release<'a>(&'a Shared, usize);

impl Drop for Release<'_> {
    fn drop(&mut self) {
        let mut queued = lock(&self.0.queued);
        queued.jobs -= 1;
        queued.bytes -= self.1;
        drop(queued);
        self.0.room.notify_all();
    }
}

impl Checks {
    pub(crate) fn new() -> Self {
        let threads = thread::available_parallelism()
            .map_or(1, std::num::NonZero::get)
            .min(CHECK_THREADS);
        let shared = Arc::new(Shared {
            queued: Mutex::new(Queued::default()),
            room: Condvar::new(),
            failed: Mutex::new(None),
            #[cfg(test)]
            gate: std::sync::RwLock::new(()),
        });
        let (jobs, receiver) = mpsc::channel::<Job>();
        let receiver = Arc::new(Mutex::new(receiver));
        let workers = (0..threads)
            .map(|_| {
                let shared = Arc::clone(&shared);
                let receiver = Arc::clone(&receiver);
                thread::spawn(move || {
                    loop {
                        // Hold the receiver only while waiting for a job.
                        let job = lock(&receiver).recv();
                        let Ok(job) = job else { break };
                        let _release = Release(&shared, job.expected.len());
                        #[cfg(test)]
                        drop(shared.gate.read());
                        // A later file cannot change which failure is first.
                        if shared.failed_before(job.at) {
                            continue;
                        }
                        let compared =
                            job.existing
                                .file(&job.input, &job.path, job.mode, &job.expected);
                        if let Err(error) = compared {
                            shared.fail(job.at, error);
                        }
                    }
                })
            })
            .collect();
        Self {
            shared,
            jobs: Some(jobs),
            workers,
            next: 0,
        }
    }

    /// Queue a comparison of the existing file at `path` with `expected`,
    /// as [Existing::file] does. Once a queued comparison has failed, this
    /// returns an error to stop the walk, and [Self::finish] reports the
    /// failure.
    pub(crate) fn file(
        &mut self,
        existing: Existing,
        input: &Path,
        path: &Path,
        mode: u32,
        expected: Vec<u8>,
    ) -> io::Result<()> {
        if lock(&self.shared.failed).is_some() {
            return Err(io::Error::other("an existing file did not match"));
        }
        let len = expected.len();
        let mut queued = lock(&self.shared.queued);
        while queued.jobs >= QUEUED_JOBS || queued.bytes > 0 && queued.bytes + len > QUEUED_BYTES {
            queued = self
                .shared
                .room
                .wait(queued)
                .unwrap_or_else(PoisonError::into_inner);
        }
        queued.jobs += 1;
        queued.bytes += len;
        drop(queued);
        let job = Job {
            at: self.next,
            existing,
            input: input.to_owned(),
            path: path.to_owned(),
            mode,
            expected,
        };
        self.next += 1;
        let sent = self.jobs.as_ref().map(|jobs| jobs.send(job));
        if !matches!(sent, Some(Ok(()))) {
            let mut queued = lock(&self.shared.queued);
            queued.jobs -= 1;
            queued.bytes -= len;
            return Err(io::Error::other("file comparisons stopped"));
        }
        Ok(())
    }

    /// Take the next number in walk order for a comparison made elsewhere,
    /// whose failure is passed to [Self::fail].
    // Only staged Mach-O images, on macOS, compare outside the queue.
    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn reserve(&mut self) -> usize {
        self.next += 1;
        self.next - 1
    }

    /// Record the failure of the comparison numbered `at` by [Self::reserve].
    /// [Self::finish] reports it if nothing earlier in walk order failed.
    // Only staged Mach-O images, on macOS, compare outside the queue.
    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn fail(&self, at: usize, error: io::Error) -> io::Error {
        self.shared.fail(at, error);
        io::Error::other("an existing file did not match")
    }

    /// Wait for every queued comparison, and report the first failure in
    /// walk order.
    pub(crate) fn finish(mut self) -> io::Result<()> {
        self.join()?;
        match lock(&self.shared.failed).take() {
            Some((_, error)) => Err(error),
            None => Ok(()),
        }
    }

    fn join(&mut self) -> io::Result<()> {
        drop(self.jobs.take());
        let mut panicked = false;
        for worker in self.workers.drain(..) {
            panicked |= worker.join().is_err();
        }
        match panicked {
            true => Err(io::Error::other("a file comparison panicked")),
            false => Ok(()),
        }
    }
}

impl Drop for Checks {
    // A walk that stops early still waits for its threads.
    fn drop(&mut self) {
        let _ = self.join();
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
    assert_eq!(checks.finish().unwrap_err().to_string(), "reserved");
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
    let error = checks.finish().unwrap_err();
    assert_ne!(error.to_string(), "reserved");
    assert!(error.to_string().contains("queued"), "{error}");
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
        let error = checks.finish().unwrap_err();
        assert_eq!(error.to_string(), mismatch(&first).to_string());
    }
}

// Empty files cost no bytes, so only the job bound keeps a walk that
// outruns the threads from queueing one for every file.
#[cfg(test)]
#[test]
fn checks_bound_the_queued_jobs_as_well_as_bytes() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};
    let dir = tempfile::tempdir().unwrap();
    let files: Vec<_> = (0..1000)
        .map(|i| {
            let file = dir.path().join(format!("empty{i}"));
            fs::write(&file, b"").unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
            file
        })
        .collect();
    let labels = Arc::new(Labels::new());
    let existing = Existing {
        mount: checked_mount(dir.path(), &labels).unwrap(),
        labels,
    };
    let mut checks = Checks::new();
    let shared = Arc::clone(&checks.shared);
    let jobs = || lock(&shared.queued).jobs;
    // No received job runs while this is held.
    let held = shared.gate.write().unwrap();
    let walk = thread::spawn(move || {
        for file in &files {
            checks
                .file(existing.clone(), file, file, 0o444, Vec::new())
                .unwrap();
        }
        checks
    });
    let start = Instant::now();
    while jobs() < QUEUED_JOBS && start.elapsed() < Duration::from_secs(10) {
        thread::sleep(Duration::from_millis(1));
    }
    thread::sleep(Duration::from_millis(100));
    let (queued, finished) = (jobs(), walk.is_finished());
    // Release the threads before any assertion, so a failure cannot leave
    // them waiting.
    drop(held);
    walk.join().unwrap().finish().unwrap();
    assert_eq!(queued, QUEUED_JOBS);
    assert!(!finished);
    assert_eq!(jobs(), 0);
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
