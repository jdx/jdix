// CPython 3.11 to 3.15 bytecode. Marshalled strings carry their own lengths, so a
// store path can end a string right before a tag byte such as `N` or `r`,
// which the generic scan would take as part of the name. Walk the marshal
// stream and rewrite only inside complete string payloads.

use crate::unsupported;
use std::io;
use std::ops::Range;

// The walk keeps its own stack, so deep input cannot exhaust the thread's.
// A nesting level queues at most four entries, so this bound still admits
// CPython's own marshal nesting limit of 2000.
const MAX_PENDING: usize = 4 * 2000;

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
    walk.run()?;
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

    // CPython reads the ASCII string types one byte per character, so a
    // non-ASCII prefix written into one would load as other text.
    fn string(&mut self, len: usize, ascii: bool) -> io::Result<()> {
        let range = self.take(len)?;
        let payload = &mut self.bytes[range];
        if (self.rewrite)(payload)? {
            if ascii && !payload.is_ascii() {
                return Err(unsupported("non-ASCII prefix in a CPython ASCII string"));
            }
            self.changed = true;
        }
        Ok(())
    }

    fn run(&mut self) -> io::Result<()> {
        let mut pending = vec![Pending::Objects(1)];
        while let Some(next) = pending.pop() {
            match next {
                Pending::Objects(0) => {}
                Pending::Objects(count) => {
                    pending.push(Pending::Objects(count - 1));
                    self.object(&mut pending)?;
                }
                Pending::Skip(len) => self.skip(len)?,
                Pending::Pairs if self.bytes.get(self.at) == Some(&b'0') => self.at += 1,
                Pending::Pairs => pending.extend([Pending::Pairs, Pending::Objects(2)]),
            }
            if pending.len() > MAX_PENDING {
                return Err(malformed());
            }
        }
        Ok(())
    }

    // Types from CPython's marshal.c; the high bit only marks a reference.
    // Nested objects are queued in `pending`, last to read first.
    fn object(&mut self, pending: &mut Vec<Pending>) -> io::Result<()> {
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
            tag @ (b's' | b't' | b'u' | b'a' | b'A') => {
                let len = self.count()?;
                self.string(len, matches!(tag, b'a' | b'A'))?;
            }
            b'z' | b'Z' => {
                let len = self.byte()?;
                self.string(len, true)?;
            }
            b'(' | b'[' | b'<' | b'>' => pending.push(Pending::Objects(self.count()?)),
            b')' => pending.push(Pending::Objects(self.byte()?)),
            b':' => pending.push(Pending::Objects(3)),
            // Key and value pairs up to a NULL key: a dict or, from 3.15,
            // a frozendict.
            b'{' | b'}' => pending.push(Pending::Pairs),
            // 3.11+: argcount, posonlyargcount, kwonlyargcount, stacksize
            // and flags; code, consts, names, localsplusnames,
            // localspluskinds, filename, name and qualname; firstlineno;
            // linetable and exceptiontable.
            b'c' => {
                self.skip(5 * 4)?;
                pending.extend([Pending::Objects(2), Pending::Skip(4), Pending::Objects(8)]);
            }
            _ => return Err(malformed()),
        }
        Ok(())
    }
}

enum Pending {
    Objects(usize),
    Skip(usize),
    Pairs,
}
