//! Read many files of a source without keeping their contents.
use super::{Body, Contents};
use std::borrow::Cow;
use std::io;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::{
    Backing,
    large::{Ahead, FileNar},
};

/// How far to read ahead of a file that follows the previous one.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const FIRST: u32 = 64 << 10;
#[cfg(any(target_os = "linux", target_os = "macos"))]
const MOST: u32 = 1 << 20;

/// Reads the contents of files, one after another. An archive that is in a file keeps
/// every body that [Contents::bytes] loads for as long as it lives. This reader does not,
/// so all files of a large source can be read with little memory. It checks the same
/// digests. Reading files in the order of [super::LargeSource::entries] is fastest.
#[derive(Default)]
pub struct ContentsReader<'a> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    file: Option<Sequence<'a>>,
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    none: std::marker::PhantomData<&'a ()>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct Sequence<'a> {
    nar: &'a FileNar,
    ahead: Ahead,
    // The end of the previous file, and how far to read ahead of the next.
    end: u32,
    window: u32,
}

impl<'a> ContentsReader<'a> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Pass the verified bytes to `f` in order, in one or more pieces. An empty file can
    /// have none. If this fails, `f` may have seen the start, which was verified, too.
    pub fn each(
        &mut self,
        contents: &Contents<'a>,
        mut f: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        match contents.0 {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Body::Indexed {
                backing: Backing::File(nar),
                offset,
                len,
                slot,
            } => match nar.loaded(slot) {
                Some(bytes) => f(bytes),
                None => self.sequence(nar).each(offset, len, f),
            },
            _ => f(contents.bytes()?),
        }
    }

    /// The verified bytes, copied only if they are not in memory.
    pub fn read(&mut self, contents: &Contents<'a>) -> io::Result<Cow<'a, [u8]>> {
        if let Some(bytes) = contents.resident() {
            return Ok(Cow::Borrowed(bytes));
        }
        let mut all = Vec::with_capacity(contents.len());
        self.each(contents, |bytes| {
            all.extend_from_slice(bytes);
            Ok(())
        })?;
        Ok(Cow::Owned(all))
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn sequence(&mut self, nar: &'a FileNar) -> &mut Sequence<'a> {
        // Bytes of one archive never answer for another.
        self.file.take_if(|file| !std::ptr::eq(file.nar, nar));
        self.file.get_or_insert_with(|| Sequence {
            nar,
            ahead: Ahead::default(),
            end: 0,
            window: 0,
        })
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Sequence<'_> {
    fn each(
        &mut self,
        offset: u32,
        len: u32,
        f: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        // Between two files are only names and a few tokens.
        let next = offset
            .checked_sub(self.end)
            .is_some_and(|gap| gap < 16 << 10);
        self.window = match next {
            true => (self.window * 2).clamp(FIRST, MOST),
            false => 0,
        };
        self.end = offset + len;
        let limit = self.end.saturating_add(self.window);
        self.nar.each_ahead(&mut self.ahead, offset, len, limit, f)
    }
}

impl<'a> Contents<'a> {
    // The bytes, unless they would have to be read first.
    fn resident(&self) -> Option<&'a [u8]> {
        match self.0 {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Body::Indexed {
                backing: Backing::File(nar),
                slot,
                ..
            } => nar.loaded(slot),
            _ => self.bytes().ok(),
        }
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use crate::source::{Entry, LargeSource, PinnedArchive, Spool};
    use std::collections::BTreeSet;
    use std::fs;
    use std::os::unix::fs::FileExt;

    fn bodies<'a>(source: &LargeSource<'a>) -> Vec<Contents<'a>> {
        let files = source.entries().filter_map(|(_, entry)| match entry {
            Entry::Regular { contents, .. } => Some(contents),
            _ => None,
        });
        files.collect()
    }

    #[test]
    fn reads_every_file_in_any_order_without_keeping_it() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::new(dir.path());
        let root = tempfile::tempdir().unwrap();
        let mut expected = Vec::new();
        for (i, len) in [0, 1, 40_000, 3 << 20, 7, 16 << 10, 6 << 20, 9]
            .iter()
            .enumerate()
        {
            let bytes = vec![i as u8 + 1; *len];
            fs::write(root.path().join(format!("{i}")), &bytes).unwrap();
            expected.push(bytes);
        }
        let capture = || {
            PinnedArchive::capture(root.path(), |_| true, &BTreeSet::new(), Some(&spool)).unwrap()
        };
        let (one, other) = (capture(), capture());
        assert!(!one.is_resident());
        let (one, other) = (one.index().unwrap(), other.index().unwrap());
        let (files, others) = (bodies(&one), bodies(&other));
        let mut reader = ContentsReader::new();
        for order in [[0, 1, 2, 3, 4, 5, 6, 7], [7, 3, 0, 6, 1, 2, 5, 4]] {
            for i in order {
                for files in [&files, &others] {
                    let read = reader.read(&files[i]).unwrap();
                    assert!(matches!(read, Cow::Owned(_)), "{i} was kept");
                    assert!(*read == expected[i], "{i}");
                }
            }
        }
        // What evaluation loaded is not read again.
        files[2].bytes().unwrap();
        let read = reader.read(&files[2]).unwrap();
        assert!(matches!(read, Cow::Borrowed(_)));
    }

    #[test]
    fn a_changed_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a"), vec![1; 9 << 20]).unwrap();
        let spool = Spool::new(dir.path());
        let archive =
            PinnedArchive::capture(root.path(), |_| true, &BTreeSet::new(), Some(&spool)).unwrap();
        let file = archive.nar_file().unwrap();
        file.write_all_at(b"x", 5 << 20).unwrap();
        let source = archive.index().unwrap();
        let contents = bodies(&source)[0];
        let err = ContentsReader::new().read(&contents).unwrap_err();
        assert!(err.to_string().contains("changed after verification"));
    }
}
