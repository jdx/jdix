// A sync per file cost one journal commit each and dominated relocations,
// even spread over workers. One syncfs once the copy is complete persists
// every file, directory, link and sealed mode it wrote. It also writes back
// other dirty data on the filesystem.
//
// Since Linux 5.8, syncfs reports any writeback error on the filesystem
// since the descriptor it is given was opened. The first file the copy
// writes is kept open for that, so an error from any later write still
// fails the copy. All of a copy's trees are in one output directory.
use std::fs::File;
use std::io;
use std::path::Path;

#[derive(Default)]
pub(super) struct Writes {
    anchor: Option<File>,
    created: bool,
}

impl Writes {
    /// A file the copy wrote and closed with this call.
    pub(super) fn sync(&mut self, file: File) -> io::Result<()> {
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
        assert_eq!(SYNCS.with(|n| n.get()), 1);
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
        assert_eq!(SYNCS.with(|n| n.get()), 1);
    }
}
