// A sync per file cost one journal commit each and dominated relocations,
// even spread over workers. One syncfs once the copy is complete persists
// every file, directory, link and sealed mode it wrote. It also writes back
// other dirty data on the filesystem.
//
// Since Linux 5.8, syncfs reports any writeback error on the filesystem
// since the descriptor it is given was opened. The first file the copy
// writes is kept open for that, so an error from any later write still
// fails the copy. All of a copy's trees are in one output directory.
// An older kernel, which syncfs would not tell of a lost write, syncs each
// file instead.
use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::OnceLock;

#[derive(Default)]
pub(super) struct Writes {
    anchor: Option<File>,
    created: bool,
}

impl Writes {
    /// A file the copy wrote and closed with this call.
    pub(super) fn sync(&mut self, file: File) -> io::Result<()> {
        if !batched() {
            return file.sync_all();
        }
        if self.anchor.is_none() {
            self.anchor = Some(file);
        }
        Ok(())
    }

    /// A directory or symbolic link the copy created.
    pub(super) fn created(&mut self) {
        self.created = true;
    }

    /// Persist everything written into `output`. A copy that wrote nothing,
    /// such as a check of an existing installation, syncs nothing.
    pub(super) fn finish(self, output: &Path) -> io::Result<()> {
        if !batched() {
            return Ok(());
        }
        let anchor = match self.anchor {
            Some(file) => file,
            None if self.created => File::open(output)?,
            None => return Ok(()),
        };
        #[cfg(test)]
        SYNCS.with(|n| n.set(n.get() + 1));
        Ok(rustix::io::retry_on_intr(|| rustix::fs::syncfs(&anchor))?)
    }
}

/// Whether this kernel's syncfs reports writeback errors: Linux 5.8 and
/// later. A release that does not parse counts as older.
fn batched() -> bool {
    static BATCHED: OnceLock<bool> = OnceLock::new();
    *BATCHED.get_or_init(|| reports_writeback_errors(rustix::system::uname().release().to_bytes()))
}

/// Whether a kernel release such as `5.15.0-91-generic` is 5.8 or later.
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

#[cfg(test)]
thread_local! {
    pub(crate) static SYNCS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_sync_covers_every_file() {
        let dir = tempfile::tempdir().unwrap();
        SYNCS.with(|n| n.set(0));
        let mut writes = Writes::default();
        for _ in 0..16 {
            writes
                .sync(tempfile::tempfile_in(dir.path()).unwrap())
                .unwrap();
        }
        writes.finish(dir.path()).unwrap();
        assert_eq!(SYNCS.with(|n| n.get()), usize::from(batched()));
    }

    #[test]
    fn only_a_copy_that_wrote_something_syncs() {
        let dir = tempfile::tempdir().unwrap();
        SYNCS.with(|n| n.set(0));
        Writes::default().finish(dir.path()).unwrap();
        assert_eq!(SYNCS.with(|n| n.get()), 0);
        let mut writes = Writes::default();
        writes.created();
        writes.finish(dir.path()).unwrap();
        assert_eq!(SYNCS.with(|n| n.get()), usize::from(batched()));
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
}
