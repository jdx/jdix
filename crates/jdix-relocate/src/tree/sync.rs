// A sync per file cost one journal commit each and dominated relocations,
// even spread over workers. One syncfs once the copy is complete persists
// every file, directory, link and sealed mode it wrote. It also writes back
// other dirty data on the filesystem.
//
// Since Linux 5.8, syncfs reports any writeback error on the filesystem
// since the descriptor it is given was opened. The output directory is
// opened before the copy writes anything, and every tree of the copy is
// created inside it, so an error from any write of the copy still fails
// it. Only filesystems whose own superblock records those errors qualify:
// a stacked one such as OverlayFS can lose an error on the filesystem
// beneath it. Elsewhere, and on an older kernel, each file is synced once it
// is written, on a few threads, which reports its errors, and the final
// syncfs still makes the directories, links and sealed modes durable.
//
// That other data can take many seconds while another program writes. So a
// small copy syncs its own files and directories instead, once they are sealed.
// Each file stays open from before its first write until then, so its sync reports
// every error of its writes. A copy with a link doesn't: nothing syncs a
// symbolic link alone. The threads of the copy do these syncs, so that the
// filesystem can put several into one journal commit. That takes about 0.1 ms for
// each on an idle NVMe disk, so only a copy with few files does it.
use jdix_core::ordered::{MOST_JOBS, MOST_THREADS, Ordered};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

/// The most files and directories that a copy syncs one by one.
const SMALL: usize = 64;
/// The most files that small copies keep open in this process, all together. At most a
/// quarter of what it may open, see [Places].
const MOST_HELD: usize = 4 * SMALL;

/// All that a small copy made so far.
struct Small {
    places: Places,
    files: Vec<(File, Held)>,
    dirs: Vec<PathBuf>,
}

/// How many files small copies may keep open, all together.
#[derive(Clone, Copy)]
struct Places {
    taken: &'static AtomicUsize,
    most: usize,
}

impl Places {
    fn of_process() -> Self {
        static TAKEN: AtomicUsize = AtomicUsize::new(0);
        let files = rustix::process::getrlimit(rustix::process::Resource::Nofile).current;
        let quarter = files.map_or(MOST_HELD, |n| usize::try_from(n / 4).unwrap_or(MOST_HELD));
        Self {
            taken: &TAKEN,
            most: quarter.min(MOST_HELD),
        }
    }

    fn take(self) -> Option<Held> {
        // Dropping it frees the place again.
        let held = Held(self.taken);
        (self.taken.fetch_add(1, Ordering::Relaxed) < self.most).then_some(held)
    }
}

/// The place of one open file, free again when dropped.
struct Held(&'static AtomicUsize);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Default)]
pub(crate) struct Writes {
    // The output directory, opened before the copy wrote anything.
    output: Option<File>,
    // Whether the final sync alone covers the files too.
    batched: bool,
    wrote: bool,
    // What to sync on its own instead, while that is all the copy made.
    small: Option<Arc<Mutex<Option<Small>>>>,
    // Copy files, or only sync them.
    threads: Option<Ordered>,
    #[cfg(test)]
    hook: Option<Hook>,
    // The number of the one file these are the writes of.
    at: usize,
}

impl Writes {
    /// Start a copy into `output` before anything is written to it. Without
    /// this call each file is synced on its own and nothing else is.
    pub(crate) fn begin(&mut self, output: &Path) -> io::Result<()> {
        let dir = File::open(output)?;
        self.batched = batched(&dir)?;
        #[cfg(test)]
        if let Some(forced) = FORCE_BATCHED.with(|b| b.get()) {
            self.batched = forced;
        }
        self.threads = Some(threads(self.batched));
        if self.batched {
            let places = Places::of_process();
            #[cfg(test)]
            let places = PLACES.get().unwrap_or(places);
            self.small = Some(Arc::new(Mutex::new(Some(Small {
                places,
                files: Vec::new(),
                dirs: Vec::new(),
            }))));
        }
        #[cfg(test)]
        {
            self.hook = HOOK.with_borrow(Clone::clone);
        }
        self.output = Some(dir);
        Ok(())
    }

    /// Name `object` in the errors of the files synced from now on.
    pub(crate) fn object(&mut self, object: &Path) {
        if let Some(threads) = &mut self.threads {
            threads.object(object);
        }
    }

    /// Whether [Self::file] can run copies beside the walk.
    pub(crate) fn beside(&self) -> bool {
        self.threads.is_some()
    }

    /// The number of the next file.
    pub(crate) fn next(&self) -> usize {
        self.threads.as_ref().map_or(0, Ordered::next)
    }

    /// Copy one file, holding up to `bytes` bytes in memory, on a thread if
    /// there are any. `copy` gets the writes to use for it. The error may be
    /// of an earlier file.
    pub(crate) fn file(
        &mut self,
        bytes: usize,
        copy: impl FnOnce(usize, Self) -> io::Result<()> + Send + 'static,
    ) -> io::Result<()> {
        let writes = Self {
            batched: self.batched,
            small: self.small.clone(),
            #[cfg(test)]
            hook: self.hook.clone(),
            ..Self::default()
        };
        // Also a file that is a new link to its input.
        self.wrote = true;
        let threads = (self.threads.as_mut()).ok_or_else(|| io::Error::other("no threads"))?;
        let copy = move |at| copy(at, Self { at, ..writes });
        threads.run(bytes, MOST_JOBS, Box::new(copy))
    }

    /// A file the copy wrote and is done with. It is closed once synced,
    /// before [Self::wait] returns. The error may be of an earlier file.
    pub(crate) fn sync(&mut self, file: File) -> io::Result<()> {
        self.wrote = true;
        if self.batched {
            self.small(|small| {
                let held = small.places.take();
                let kept = held.map(|held| small.files.push((file, held)));
                kept.is_some()
            });
            return Ok(());
        }
        #[cfg(test)]
        if super::SKIP_SYNC.with(|skip| skip.get()) {
            return Ok(());
        }
        #[cfg(test)]
        let hook = self.hook.clone();
        let sync = move |_at| {
            #[cfg(test)]
            if let Some(hook) = hook {
                return hook(_at, &file);
            }
            file.sync_all()
        };
        match &mut self.threads {
            // Each waiting file is open, so only one for each thread.
            Some(threads) => threads.run(0, threads.threads(), Box::new(sync)),
            None => sync(self.at),
        }
    }

    /// Wait until every file so far is synced and closed. Fails with the
    /// failure of the first one written that has any, which precedes any
    /// error the copy met since. Must succeed before the copy is published.
    pub(crate) fn wait(&mut self) -> io::Result<()> {
        self.failed().map_or(Ok(()), |(_, error)| Err(error))
    }

    /// [Self::wait], returning the failure with the number of its file.
    pub(crate) fn failed(&mut self) -> Option<(usize, io::Error)> {
        self.threads.take()?.finish()
    }

    /// A symbolic link or hard link the copy created.
    pub(crate) fn created(&mut self) {
        self.wrote = true;
        self.small(|_| false);
    }

    /// A directory the copy created.
    pub(crate) fn created_dir(&mut self, dir: &Path) {
        self.wrote = true;
        self.small(|small| {
            small.dirs.push(dir.to_owned());
            true
        });
    }

    /// Add to what a small copy made, unless the copy is no longer one: `add` says no,
    /// or there is too much. That also closes its files.
    fn small(&self, add: impl FnOnce(&mut Small) -> bool) {
        let Some(small) = &self.small else { return };
        let mut small = small.lock().unwrap_or_else(PoisonError::into_inner);
        let keep = |small: &mut Small| add(small) && small.files.len() + small.dirs.len() <= SMALL;
        if !small.as_mut().is_some_and(keep) {
            *small = None;
        }
    }

    /// Persist everything written into the output. A copy that wrote
    /// nothing, such as a check of an existing installation, syncs nothing.
    pub(crate) fn finish(mut self) -> io::Result<()> {
        self.wait()?;
        let Some(dir) = self.output.filter(|_| self.wrote) else {
            return Ok(());
        };
        let small = self.small.and_then(|small| {
            let mut small = small.lock().unwrap_or_else(PoisonError::into_inner);
            small.take()
        });
        if let Some(small) = small {
            #[cfg(test)]
            if super::SKIP_SYNC.with(|skip| skip.get()) {
                return Ok(());
            }
            let mut threads = threads(false);
            let mut sync = |sync: Box<dyn FnOnce() -> io::Result<()> + Send>| {
                threads.run(0, MOST_JOBS, Box::new(|_| sync()))
            };
            // An error here only says that one before failed.
            let _ = (|| {
                for (file, held) in small.files {
                    #[cfg(test)]
                    let hook = self.hook.clone();
                    sync(Box::new(move || {
                        let _held = held;
                        #[cfg(test)]
                        if let Some(hook) = hook {
                            hook(0, &file)?;
                        }
                        file.sync_all()
                    }))?;
                }
                for path in small.dirs {
                    sync(Box::new(move || File::open(path)?.sync_all()))?;
                }
                io::Result::Ok(())
            })();
            threads.finish().map_or(Ok(()), |(_, error)| Err(error))?;
            return dir.sync_all();
        }
        #[cfg(test)]
        {
            SYNCS.with(|n| n.set(n.get() + 1));
            if super::SKIP_SYNC.with(|skip| skip.get()) {
                return Ok(());
            }
        }
        Ok(rustix::io::retry_on_intr(|| rustix::fs::syncfs(&dir))?)
    }
}

/// Threads that copy files. A file that needs an fsync of its own gets it
/// there, and its result counts, but no other file waits for it, and the
/// filesystem can put several into one journal commit.
fn threads(batched: bool) -> Ordered {
    let cores = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    let files = rustix::process::getrlimit(rustix::process::Resource::Nofile).current;
    let limit = limit(cores, files, batched);
    #[cfg(test)]
    let limit = LIMIT.get().unwrap_or(limit);
    // One thread gains little over copying each file in turn.
    Ordered::new(if limit < 2 { 0 } else { limit }, "copying a file")
}

/// How many files may be copied at once: at most [MOST_THREADS], one for each
/// core, or two where the threads mostly wait for each file's sync, and one
/// for each 32 files the process may have open. A copy opens a few at a time.
fn limit(cores: usize, descriptors: Option<u64>, batched: bool) -> usize {
    let descriptors = descriptors.map_or(usize::MAX, |n| usize::try_from(n).unwrap_or(usize::MAX));
    MOST_THREADS
        .min(cores.saturating_mul(if batched { 1 } else { 2 }))
        .min(descriptors / 32)
}

/// Runs in place of a file's fsync, with its number.
#[cfg(test)]
pub(crate) type Hook = std::sync::Arc<dyn Fn(usize, &File) -> io::Result<()> + Send + Sync>;

/// Whether one syncfs through `dir` reports every writeback error of what
/// is written below it.
fn batched(dir: &File) -> io::Result<bool> {
    static KERNEL: OnceLock<bool> = OnceLock::new();
    let kernel = *KERNEL
        .get_or_init(|| reports_writeback_errors(rustix::system::uname().release().to_bytes()));
    Ok(kernel && records_own_errors(rustix::fs::fstatfs(dir)?.f_type as u32))
}

/// Whether a kernel release such as `5.15.0-91-generic` is 5.8 or later.
/// A release that does not parse counts as older.
fn reports_writeback_errors(release: &[u8]) -> bool {
    let mut parts = release.split(|&byte| byte == b'.').map(|part| {
        let digits = part.iter().take_while(|byte| byte.is_ascii_digit()).count();
        std::str::from_utf8(&part[..digits])
            .ok()?
            .parse::<u32>()
            .ok()
    });
    match (parts.next().flatten(), parts.next().flatten()) {
        (Some(major), Some(minor)) => (major, minor) >= (5, 8),
        _ => false,
    }
}

/// Local filesystems whose writeback errors are recorded on their own
/// superblock, by statfs magic: ext2, ext3 and ext4 share one; then XFS,
/// Btrfs and tmpfs.
fn records_own_errors(magic: u32) -> bool {
    matches!(magic, 0xEF53 | 0x5846_5342 | 0x9123_683E | 0x0102_1994)
}

#[cfg(test)]
thread_local! {
    /// For the copies of this thread.
    pub(crate) static HOOK: std::cell::RefCell<Option<Hook>> = const { std::cell::RefCell::new(None) };
    pub(crate) static LIMIT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    static PLACES: std::cell::Cell<Option<Places>> = const { std::cell::Cell::new(None) };
    pub(crate) static SYNCS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static FORCE_BATCHED: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
mod tests {
    use super::*;

    // A copy into `dir`, forced onto the batched path or the fallback.
    fn writes(dir: &Path, batched: bool) -> Writes {
        Writes {
            output: Some(File::open(dir).unwrap()),
            batched,
            wrote: false,
            threads: Some(threads(batched)),
            ..Writes::default()
        }
    }

    #[test]
    fn small_machines_and_descriptor_limits_get_fewer_threads() {
        for (cores, descriptors, expected) in [
            (32, Some(1024), 8),
            (4, None, 8),
            (2, Some(1024), 4),
            (1, Some(1 << 20), 2),
            (32, Some(256), 8),
            (32, Some(128), 4),
            (32, Some(63), 1),
            (32, Some(0), 0),
        ] {
            assert_eq!(
                limit(cores, descriptors, false),
                expected,
                "{cores} {descriptors:?}"
            );
        }
        for (cores, expected) in [(32, 8), (4, 4), (1, 1)] {
            assert_eq!(limit(cores, None, true), expected);
        }
    }

    #[test]
    fn one_sync_covers_every_file_of_a_large_copy() {
        // Not those of the process, which other tests take and its limit decides.
        static TAKEN: AtomicUsize = AtomicUsize::new(0);
        PLACES.set(Some(Places {
            taken: &TAKEN,
            most: SMALL,
        }));
        let dir = tempfile::tempdir().unwrap();
        let synced = Arc::new(Mutex::new(0));
        let count = Arc::clone(&synced);
        HOOK.set(Some(Arc::new(move |_, _| {
            *count.lock().unwrap() += 1;
            Ok(())
        })));
        FORCE_BATCHED.set(Some(true));
        // How many files and directories, whether there is a link, and the syncs
        // of files and of the whole file system.
        for (files, dirs, link, own, all) in [
            (16, 3, false, 16, 0),
            (SMALL - 1, 1, false, SMALL - 1, 0),
            (SMALL, 1, false, 0, 1),
            (16, 3, true, 0, 1),
        ] {
            SYNCS.set(0);
            *synced.lock().unwrap() = 0;
            let mut writes = Writes::default();
            writes.begin(dir.path()).unwrap();
            for _ in 0..dirs {
                writes.created_dir(dir.path());
            }
            if link {
                writes.created();
            }
            for _ in 0..files {
                let file = tempfile::tempfile_in(dir.path()).unwrap();
                (writes.file(1, move |_, mut writes| writes.sync(file))).unwrap();
            }
            writes.finish().unwrap();
            assert_eq!((*synced.lock().unwrap(), SYNCS.get()), (own, all));
        }
        assert_eq!(TAKEN.load(Ordering::Relaxed), 0);
        PLACES.set(None);
        HOOK.set(None);
        FORCE_BATCHED.set(None);
    }

    #[test]
    fn small_copies_at_once_leave_files_for_the_rest_of_the_process() {
        use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
        const CHILD: &str = "JDIX_TEST_HELD_CHILD";
        // The limit, and how many files are held, are of a whole process.
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "--test-threads=1"])
                .arg(std::thread::current().name().unwrap())
                .env(CHILD, "1")
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && text.contains("1 passed"),
                "{text}"
            );
            return;
        }
        let maximum = getrlimit(Resource::Nofile).maximum;
        let current = Some(200);
        setrlimit(Resource::Nofile, Rlimit { current, maximum }).unwrap();
        FORCE_BATCHED.set(Some(true));
        let dir = tempfile::tempdir().unwrap();
        // 480 files, and only 50 places. Each copy would fit alone.
        let copies: Vec<_> = (0..12)
            .map(|_| {
                let mut writes = Writes::default();
                writes.begin(dir.path()).unwrap();
                for _ in 0..40 {
                    let file = tempfile::tempfile_in(dir.path()).unwrap();
                    writes.sync(file).unwrap();
                }
                writes
            })
            .collect();
        let taken = || Places::of_process().taken.load(Ordering::Relaxed);
        assert_eq!(taken(), 40);
        for writes in copies {
            writes.finish().unwrap();
        }
        // Only the first got places. They are free again.
        assert_eq!((SYNCS.get(), taken()), (11, 0));
        FORCE_BATCHED.set(None);
    }

    #[test]
    fn a_small_copy_reports_what_it_could_not_sync() {
        let dir = tempfile::tempdir().unwrap();
        for missing in [false, true] {
            FORCE_BATCHED.set(Some(true));
            let mut writes = Writes::default();
            writes.begin(dir.path()).unwrap();
            FORCE_BATCHED.set(None);
            match missing {
                true => writes.created_dir(&dir.path().join("missing")),
                // Linux rejects fsync on /dev/null.
                false => writes.sync(File::open("/dev/null").unwrap()).unwrap(),
            }
            assert!(writes.finish().is_err());
        }
    }

    #[test]
    fn only_a_copy_that_wrote_something_syncs() {
        let dir = tempfile::tempdir().unwrap();
        for batched in [true, false] {
            SYNCS.with(|n| n.set(0));
            writes(dir.path(), batched).finish().unwrap();
            assert_eq!(SYNCS.with(|n| n.get()), 0);
            // A copy of only directories and links.
            let mut created = writes(dir.path(), batched);
            created.created();
            created.finish().unwrap();
            assert_eq!(SYNCS.with(|n| n.get()), 1);
        }
    }

    #[test]
    fn the_fallback_syncs_each_file_then_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        // Linux rejects fsync on /dev/null: only the fallback syncs it.
        let null = || File::open("/dev/null").unwrap();
        SYNCS.with(|n| n.set(0));
        let mut failing = writes(dir.path(), false);
        // Without room for a thread the sync itself fails, otherwise the end.
        let result = failing.sync(null()).and_then(|()| failing.finish());
        assert!(result.is_err());
        assert_eq!(SYNCS.with(|n| n.get()), 0);
        writes(dir.path(), true).sync(null()).unwrap();
        SYNCS.with(|n| n.set(0));
        let mut fallback = writes(dir.path(), false);
        fallback
            .sync(tempfile::tempfile_in(dir.path()).unwrap())
            .unwrap();
        fallback.finish().unwrap();
        assert_eq!(SYNCS.with(|n| n.get()), 1);
    }

    #[test]
    fn without_begin_each_file_is_synced() {
        let dir = tempfile::tempdir().unwrap();
        SYNCS.with(|n| n.set(0));
        let mut writes = Writes::default();
        writes
            .sync(tempfile::tempfile_in(dir.path()).unwrap())
            .unwrap();
        writes.created();
        writes.finish().unwrap();
        assert_eq!(SYNCS.with(|n| n.get()), 0);
        assert!(
            Writes::default()
                .sync(File::open("/dev/null").unwrap())
                .is_err()
        );
    }

    #[test]
    fn only_kernels_that_report_writeback_errors_sync_once() {
        for (release, batched) in [
            ("5.8.0", true),
            ("5.15.0-91-generic", true),
            ("6.1.0+", true),
            ("7.0.0-48-generic", true),
            ("10.0", true),
            ("5.7.19", false),
            ("4.19.0-27-amd64", false),
            ("3.10.0-1160.el7.x86_64", false),
            ("5", false),
            ("", false),
            ("linux", false),
        ] {
            assert_eq!(
                reports_writeback_errors(release.as_bytes()),
                batched,
                "{release}"
            );
        }
    }

    #[test]
    fn stacked_and_remote_filesystems_sync_each_file() {
        for magic in [0xEF53, 0x5846_5342, 0x9123_683E, 0x0102_1994] {
            assert!(records_own_errors(magic), "{magic:#x}");
        }
        // OverlayFS, FUSE, NFS, ZFS and SMB2.
        for magic in [0x794C_7630, 0x6573_5546, 0x6969, 0x2FC1_2FC1, 0xFE53_4D42] {
            assert!(!records_own_errors(magic), "{magic:#x}");
        }
    }
}
