// CPython 3.11 to 3.15 bytecode. Marshalled strings carry their own lengths, so a
// store path can end a string right before a tag byte such as `N` or `r`,
// which the generic scan would take as part of the name. Walk the marshal
// stream and rewrite only inside complete string payloads.

use crate::unsupported;
use std::io;
use std::ops::Range;

// CPython's own limit on marshal nesting.
const MAX_DEPTH: usize = 2000;

/// Rewrites each string payload after the 16-byte header with `rewrite` and
/// returns whether any changed. The stream must end with its object.
pub(super) fn rewrite(
    bytes: &mut [u8],
    rewrite: impl FnMut(&mut [u8]) -> io::Result<bool>,
) -> io::Result<bool> {
    let mut walk = Walk {
        bytes,
        at: 16,
        rewrite,
        changed: false,
    };
    walk.object(0)?;
    if walk.at != walk.bytes.len() {
        return Err(malformed());
    }
    Ok(walk.changed)
}

fn malformed() -> io::Error {
    unsupported("unsupported CPython bytecode")
}

struct Walk<'a, F> {
    bytes: &'a mut [u8],
    at: usize,
    rewrite: F,
    changed: bool,
}

impl<F: FnMut(&mut [u8]) -> io::Result<bool>> Walk<'_, F> {
    fn take(&mut self, len: usize) -> io::Result<Range<usize>> {
        let end = self
            .at
            .checked_add(len)
            .filter(|&end| end <= self.bytes.len())
            .ok_or_else(malformed)?;
        let range = self.at..end;
        self.at = end;
        Ok(range)
    }

    fn skip(&mut self, len: usize) -> io::Result<()> {
        self.take(len).map(|_| ())
    }

    fn byte(&mut self) -> io::Result<usize> {
        let at = self.take(1)?.start;
        Ok(self.bytes[at].into())
    }

    fn long(&mut self) -> io::Result<i32> {
        let range = self.take(4)?;
        Ok(i32::from_le_bytes(self.bytes[range].try_into().unwrap()))
    }

    fn count(&mut self) -> io::Result<usize> {
        usize::try_from(self.long()?).map_err(|_| malformed())
    }

    fn string(&mut self, len: usize) -> io::Result<()> {
        let range = self.take(len)?;
        self.changed |= (self.rewrite)(&mut self.bytes[range])?;
        Ok(())
    }

    fn objects(&mut self, count: usize, depth: usize) -> io::Result<()> {
        (0..count).try_for_each(|_| self.object(depth))
    }

    // Types from CPython's marshal.c; the high bit only marks a reference.
    fn object(&mut self, depth: usize) -> io::Result<()> {
        if depth >= MAX_DEPTH {
            return Err(malformed());
        }
        let depth = depth + 1;
        match self.byte()? as u8 & 0x7f {
            b'0' | b'N' | b'F' | b'T' | b'S' | b'.' => {}
            b'i' | b'r' => self.skip(4)?,
            b'I' | b'g' => self.skip(8)?,
            b'y' => self.skip(16)?,
            b'f' => {
                let len = self.byte()?;
                self.skip(len)?;
            }
            b'x' => {
                for _ in 0..2 {
                    let len = self.byte()?;
                    self.skip(len)?;
                }
            }
            b'l' => {
                let digits = self.long()?.unsigned_abs() as usize;
                self.skip(digits.checked_mul(2).ok_or_else(malformed)?)?;
            }
            b's' | b't' | b'u' | b'a' | b'A' => {
                let len = self.count()?;
                self.string(len)?;
            }
            b'z' | b'Z' => {
                let len = self.byte()?;
                self.string(len)?;
            }
            b'(' | b'[' | b'<' | b'>' => {
                let count = self.count()?;
                self.objects(count, depth)?;
            }
            b')' => {
                let count = self.byte()?;
                self.objects(count, depth)?;
            }
            b':' => self.objects(3, depth)?,
            // Key and value pairs up to a NULL key: a dict or, from 3.15,
            // a frozendict.
            b'{' | b'}' => {
                while self.bytes.get(self.at) != Some(&b'0') {
                    self.objects(2, depth)?;
                }
                self.at += 1;
            }
            // 3.11+: argcount, posonlyargcount, kwonlyargcount, stacksize
            // and flags; code, consts, names, localsplusnames,
            // localspluskinds, filename, name and qualname; firstlineno;
            // linetable and exceptiontable.
            b'c' => {
                self.skip(5 * 4)?;
                self.objects(8, depth)?;
                self.skip(4)?;
                self.objects(2, depth)?;
            }
            _ => return Err(malformed()),
        }
        Ok(())
    }
}
