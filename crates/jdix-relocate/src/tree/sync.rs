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
// is written, on a few [threads], which reports its errors, and the final
// syncfs still makes the directories, links and sealed modes durable.
pub(crate) mod threads;

use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::OnceLock;

#[derive(Default)]
pub(crate) struct Writes {
    // The output directory, opened before the copy wrote anything.
    output: Option<File>,
    // Whether the final sync alone covers the files too.
    batched: bool,
    wrote: bool,
    // Syncs the files where the final sync alone does not cover them.
    threads: Option<threads::Threads>,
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
        self.threads = (!self.batched).then(threads::Threads::new);
        self.output = Some(dir);
        Ok(())
    }

    /// Name `object` in the errors of the files synced from now on.
    pub(crate) fn object(&mut self, object: &Path) {
        if let Some(threads) = &mut self.threads {
            threads.object(object);
        }
    }

    /// A file the copy wrote and is done with. It is closed once synced,
    /// before [Self::wait] returns. The error may be of an earlier file.
    pub(crate) fn sync(&mut self, file: File) -> io::Result<()> {
        self.wrote = true;
        if self.batched {
            return Ok(());
        }
        #[cfg(test)]
        if super::SKIP_SYNC.with(|skip| skip.get()) {
            return Ok(());
        }
        match &mut self.threads {
            Some(threads) => threads.sync(file),
            None => file.sync_all(),
        }
    }

    /// Wait until every file so far is synced and closed. Fails with the
    /// failure of the first one written that has any, which precedes any
    /// error the copy met since. Must succeed before the copy is published.
    pub(crate) fn wait(&mut self) -> io::Result<()> {
        match self.threads.take() {
            Some(mut threads) => threads.wait(),
            None => Ok(()),
        }
    }

    /// A directory, symbolic link or hard link the copy created.
    pub(crate) fn created(&mut self) {
        self.wrote = true;
    }

    /// Persist everything written into the output. A copy that wrote
    /// nothing, such as a check of an existing installation, syncs nothing.
    pub(crate) fn finish(mut self) -> io::Result<()> {
        self.wait()?;
        let Some(dir) = self.output.filter(|_| self.wrote) else {
            return Ok(());
        };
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
            threads: (!batched).then(threads::Threads::new),
        }
    }

    #[test]
    fn one_sync_covers_every_file() {
        let dir = tempfile::tempdir().unwrap();
        SYNCS.with(|n| n.set(0));
        let mut writes = Writes::default();
        writes.begin(dir.path()).unwrap();
        for _ in 0..16 {
            writes
                .sync(tempfile::tempfile_in(dir.path()).unwrap())
                .unwrap();
        }
        writes.finish().unwrap();
        assert_eq!(SYNCS.with(|n| n.get()), 1);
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
