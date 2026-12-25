//! Files with holes, as GNU tar and bsdtar store them in a PAX archive. The
//! published manual of GNU tar describes version 1.0 of this format: a map of the
//! parts with data, padded to a block, then only those parts.
use super::invalid;
use std::collections::VecDeque;
use std::io::{self, Read};

const BLOCK: usize = 512;
// A file at the size limit with a hole after every 4 KiB of data has fewer.
const MAX_PARTS: u64 = 1 << 20;

/// Reads a file as it was, with zeros for its holes.
pub(super) struct SparseFile<R> {
    entry: R,
    // How long the next parts are, and whether they are holes.
    parts: VecDeque<(bool, u64)>,
}

impl<R: Read> SparseFile<R> {
    /// Read the map of an `entry` with `stored` bytes, for a file of `size` bytes.
    pub(super) fn new(mut entry: R, stored: u64, size: u64) -> io::Result<Self> {
        let bad = || invalid("invalid map of a sparse file in the source archive");
        let mut block = [0; BLOCK];
        let mut at = BLOCK;
        let mut map = 0;
        let mut number = |map: &mut u64| {
            let mut number: Option<u64> = None;
            loop {
                if at == BLOCK {
                    entry.read_exact(&mut block)?;
                    *map += BLOCK as u64;
                    at = 0;
                }
                let byte = block[at];
                at += 1;
                number = match byte {
                    b'0'..=b'9' => number
                        .unwrap_or(0)
                        .checked_mul(10)
                        .and_then(|number| number.checked_add(u64::from(byte - b'0')))
                        .map(Some)
                        .ok_or_else(bad)?,
                    b'\n' => return number.ok_or_else(bad),
                    _ => return Err(bad()),
                };
            }
        };
        let count = number(&mut map)?;
        if count > MAX_PARTS {
            return Err(invalid(
                "a sparse file in the source archive has too many parts",
            ));
        }
        let mut parts = VecDeque::new();
        let (mut end, mut data) = (0, 0);
        for _ in 0..count {
            let start = number(&mut map)?;
            let len = number(&mut map)?;
            let hole = start.checked_sub(end).ok_or_else(bad)?;
            end = start
                .checked_add(len)
                .filter(|end| *end <= size)
                .ok_or_else(bad)?;
            data += len;
            parts.push_back((true, hole));
            parts.push_back((false, len));
        }
        parts.push_back((true, size - end));
        if map + data != stored {
            return Err(bad());
        }
        Ok(Self { entry, parts })
    }
}

impl<R: Read> Read for SparseFile<R> {
    // Fill `buf` over as many parts as it takes. The caller writes once for each
    // read, and parts can be tiny.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut filled = 0;
        while filled < buf.len() {
            let Some((hole, left)) = self.parts.front_mut() else {
                break;
            };
            if *left == 0 {
                self.parts.pop_front();
                continue;
            }
            let rest = &mut buf[filled..];
            let most = rest.len().min(usize::try_from(*left).unwrap_or(usize::MAX));
            let rest = &mut rest[..most];
            let read = if *hole {
                rest.fill(0);
                most
            } else {
                match self.entry.read(rest) {
                    // The caller takes this for the end, before the whole size.
                    Ok(0) => break,
                    Ok(read) => read,
                    // The caller would try again without what is in `buf` already.
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) => return Err(err),
                }
            };
            *left -= read as u64;
            filled += read;
        }
        Ok(filled)
    }
}
