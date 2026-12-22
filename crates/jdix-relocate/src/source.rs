//! A file's bytes by range, whether it was read whole or is too large to.
//! The checks of a format's tables use this, so they are the same for both.

use crate::{invalid, unsupported};
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::unix::fs::FileExt;

pub(crate) trait Source {
    /// The most archive members to keep a record of.
    const MEMBERS: usize;
    /// The most sections of one ELF archive member to keep a record of.
    const SECTIONS: usize;

    fn size(&self) -> usize;

    /// The bytes in `range`, or `None` when it is not inside the file.
    fn get(&self, range: Range<usize>) -> Option<Cow<'_, [u8]>> {
        let len = range.len();
        self.get_framed(range, len)
    }

    /// As [Source::get], for an archive member of `len` bytes and the few
    /// around it in `range`. Only `len` counts toward the limit on one read.
    fn get_framed(&self, range: Range<usize>, len: usize) -> Option<Cow<'_, [u8]>>;
}

impl Source for [u8] {
    const MEMBERS: usize = usize::MAX;
    const SECTIONS: usize = usize::MAX;

    fn size(&self) -> usize {
        self.len()
    }

    fn get_framed(&self, range: Range<usize>, _: usize) -> Option<Cow<'_, [u8]>> {
        self.get(range).map(Cow::Borrowed)
    }
}

/// An open file that is never held in memory whole. Each range is read when
/// asked for and freed by the caller.
pub(crate) struct Ranges<'a> {
    file: &'a File,
    size: usize,
    /// The longest range or archive member to read at once.
    longest: usize,
    /// How many more bytes to read in total. A check that holds several
    /// ranges at once is bounded by this rather than by `longest`.
    budget: Cell<u64>,
    error: RefCell<Option<io::Error>>,
}

impl<'a> Ranges<'a> {
    pub(crate) fn new(file: &'a File, size: u64, longest: u64, budget: u64) -> io::Result<Self> {
        let fits = |n: u64| usize::try_from(n).map_err(|_| unsupported("file is too large"));
        Ok(Self {
            file,
            size: fits(size)?,
            longest: fits(longest)?,
            budget: Cell::new(budget),
            error: RefCell::new(None),
        })
    }

    /// The result of a check that read from here. A read that failed, or was
    /// refused for its length, comes before what the check made of it.
    pub(crate) fn result<T>(self, checked: io::Result<T>) -> io::Result<T> {
        match self.error.into_inner() {
            Some(error) => Err(error),
            None => checked,
        }
    }
}

impl Source for Ranges<'_> {
    // Records of this many take less than 64 MiB.
    const MEMBERS: usize = 1 << 20;
    // Their records are held beside a member that can itself be as long as the
    // limit on one read.
    const SECTIONS: usize = 1 << 20;

    fn size(&self) -> usize {
        self.size
    }

    fn get_framed(&self, range: Range<usize>, len: usize) -> Option<Cow<'_, [u8]>> {
        if range.start > range.end || range.end > self.size {
            return None;
        }
        let left = self.budget.get().checked_sub(range.len() as u64);
        let limit = self.longest >> 20;
        let read = match left {
            _ if len > self.longest => Err(unsupported(format!(
                "a table or archive member exceeds the {limit} MiB limit"
            ))),
            None => Err(unsupported(format!(
                "tables together exceed the {limit} MiB limit"
            ))),
            Some(left) => {
                self.budget.set(left);
                let mut bytes = vec![0; range.len()];
                self.file
                    .read_exact_at(&mut bytes, range.start as u64)
                    .map(|()| bytes)
                    .map_err(|e| match e.kind() {
                        io::ErrorKind::UnexpectedEof => {
                            invalid("file size changed during relocation")
                        }
                        _ => e,
                    })
            }
        };
        match read {
            Ok(bytes) => Some(Cow::Owned(bytes)),
            Err(error) => {
                self.error.borrow_mut().get_or_insert(error);
                None
            }
        }
    }
}
