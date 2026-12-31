// CPython 3.8 to 3.15 bytecode. Marshalled strings carry their own lengths, so a
// store path can end a string right before a tag byte such as `N` or `r`,
// which the generic scan would take as part of the name. Walk the marshal
// stream and rewrite only inside complete string payloads.

use crate::unsupported;
use std::io;
use std::ops::Range;

// CPython's own limit on marshal nesting. The walk keeps its own stack, a
// few entries per level, so deep input cannot exhaust the thread's.
const MAX_DEPTH: usize = 2000;
// 3.10's final release. Up to it, from 3.8, code objects have another layout,
// and sources are hashed with SipHash-2-4, which 3.11 replaced with SipHash-1-3.
pub(super) const PY310: u16 = 3439;
// Slice constants from 3.14a1 (magic 3608), and frozendicts from 3.15, which
// starts at magic 3650.
const SLICE: u16 = 3608;
const FROZENDICT: u16 = 3650;

/// Rewrites each string payload after the 16-byte header with `rewrite` and
/// returns whether any changed. The stream must end with its object.
pub(super) fn rewrite(
    bytes: &mut [u8],
    rewrite: impl FnMut(&mut [u8]) -> io::Result<bool>,
) -> io::Result<bool> {
    let magic = u16::from_le_bytes([bytes[0], bytes[1]]);
    let mut walk = Walk {
        bytes,
        magic,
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

/// The source hash in a hash-based file: CPython's `_imp.source_hash`,
/// SipHash-1-3 (2-4 up to 3.10) keyed with the header's first word and zero, in
/// the byte order of a little-endian host.
pub(crate) fn source_hash(magic: u32, source: &[u8]) -> [u8; 8] {
    let (rounds, last_rounds) = if magic as u16 <= PY310 {
        (2, 4)
    } else {
        (1, 3)
    };
    let (k0, k1) = (u64::from(magic), 0u64);
    let mut v = [
        k0 ^ 0x736f_6d65_7073_6575,
        k1 ^ 0x646f_7261_6e64_6f6d,
        k0 ^ 0x6c79_6765_6e65_7261,
        k1 ^ 0x7465_6462_7974_6573,
    ];
    let round = |v: &mut [u64; 4]| {
        v[0] = v[0].wrapping_add(v[1]);
        v[1] = v[1].rotate_left(13) ^ v[0];
        v[0] = v[0].rotate_left(32);
        v[2] = v[2].wrapping_add(v[3]);
        v[3] = v[3].rotate_left(16) ^ v[2];
        v[0] = v[0].wrapping_add(v[3]);
        v[3] = v[3].rotate_left(21) ^ v[0];
        v[2] = v[2].wrapping_add(v[1]);
        v[1] = v[1].rotate_left(17) ^ v[2];
        v[2] = v[2].rotate_left(32);
    };
    let compress = |v: &mut [u64; 4], m: u64| {
        v[3] ^= m;
        for _ in 0..rounds {
            round(v);
        }
        v[0] ^= m;
    };
    let (words, rest) = source.as_chunks::<8>();
    for word in words {
        compress(&mut v, u64::from_le_bytes(*word));
    }
    let mut last = [0; 8];
    last[..rest.len()].copy_from_slice(rest);
    last[7] = source.len() as u8;
    compress(&mut v, u64::from_le_bytes(last));
    v[2] ^= 0xff;
    for _ in 0..last_rounds {
        round(&mut v);
    }
    (v[0] ^ v[1] ^ v[2] ^ v[3]).to_le_bytes()
}

fn malformed() -> io::Error {
    unsupported("unsupported CPython bytecode")
}

struct Walk<'a, F> {
    bytes: &'a mut [u8],
    magic: u16,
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
        let mut pending = vec![Pending::Objects(1, 1)];
        while let Some(next) = pending.pop() {
            match next {
                Pending::Objects(0, _) => {}
                Pending::Objects(_, depth) if depth > MAX_DEPTH => return Err(malformed()),
                Pending::Objects(count, depth) => {
                    pending.push(Pending::Objects(count - 1, depth));
                    self.object(depth + 1, &mut pending)?;
                }
                Pending::Skip(len) => self.skip(len)?,
                // CPython reads the NULL key as one more object.
                Pending::Pairs(depth) if depth > MAX_DEPTH => return Err(malformed()),
                Pending::Pairs(_) if self.bytes.get(self.at) == Some(&b'0') => self.at += 1,
                Pending::Pairs(depth) => {
                    pending.extend([Pending::Pairs(depth), Pending::Objects(2, depth)]);
                }
            }
        }
        Ok(())
    }

    // Types from CPython's marshal.c; the high bit only marks a reference.
    // Nested objects are queued in `pending`, last to read first, at `inner`
    // depth.
    fn object(&mut self, inner: usize, pending: &mut Vec<Pending>) -> io::Result<()> {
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
            b'(' | b'[' | b'<' | b'>' => pending.push(Pending::Objects(self.count()?, inner)),
            b')' => pending.push(Pending::Objects(self.byte()?, inner)),
            b':' if self.magic >= SLICE => pending.push(Pending::Objects(3, inner)),
            // Key and value pairs up to a NULL key: a dict or a frozendict.
            b'{' => pending.push(Pending::Pairs(inner)),
            b'}' if self.magic >= FROZENDICT => pending.push(Pending::Pairs(inner)),
            // 3.8 to 3.10: argcount, posonlyargcount, kwonlyargcount, nlocals,
            // stacksize and flags; code, consts, names, varnames, freevars,
            // cellvars, filename and name; firstlineno; linetable (lnotab
            // before 3.10).
            b'c' if self.magic <= PY310 => {
                self.skip(6 * 4)?;
                pending.extend([
                    Pending::Objects(1, inner),
                    Pending::Skip(4),
                    Pending::Objects(8, inner),
                ]);
            }
            // 3.11+: argcount, posonlyargcount, kwonlyargcount, stacksize
            // and flags; code, consts, names, localsplusnames,
            // localspluskinds, filename, name and qualname; firstlineno;
            // linetable and exceptiontable.
            b'c' => {
                self.skip(5 * 4)?;
                pending.extend([
                    Pending::Objects(2, inner),
                    Pending::Skip(4),
                    Pending::Objects(8, inner),
                ]);
            }
            _ => return Err(malformed()),
        }
        Ok(())
    }
}

// Objects and key-value pairs carry the depth they are read at.
enum Pending {
    Objects(usize, usize),
    Skip(usize),
    Pairs(usize),
}

#[cfg(test)]
mod tests {
    // Values from CPython's `_imp.source_hash` with each header's magic word.
    #[test]
    fn source_hash_matches_cpython() {
        let source = b"print(\"/nix/store/abc\")\n".as_slice();
        for (magic, data, hash) in [
            (3413, b"".as_slice(), "81e4881b3643e8e9"),
            (3413, b"1234567", "6cb74a124a81dd6e"),
            (3413, b"12345678", "8f7469e1ec48a4ff"),
            (3413, source, "6d49db95cb704e92"),
            (3425, b"", "ac0bb7c83e5b1c5f"),
            (3425, b"1234567", "1557a2e46f25e261"),
            (3425, b"12345678", "f7c31b3518beedb5"),
            (3425, source, "4714563d1ee98eac"),
            (3439, b"", "8cc0cd2525e7fd27"),
            (3439, b"x", "844f8d016fe2e3c3"),
            (3439, b"1234567", "4ddf7317308ac8dc"),
            (3439, b"12345678", "b849ee5673b9ef96"),
            (3439, source, "87659350f9ab26d8"),
            (3531, b"", "baf18eedc9387a25"),
            (3531, b"x", "6aab892215f1cd94"),
            (3531, b"1234567", "56964585ee43bbf1"),
            (3531, b"12345678", "64efc1c8505ebb34"),
            (3531, source, "9fac91a0afaf675f"),
            (3627, source, "0fec80f4e1f14c97"),
            (3666, b"", "4a3c34e72b7ffc07"),
            (3666, b"12345678", "18e165041c1a67b0"),
            (3666, source, "6b63bf4707732eff"),
        ] {
            let key = u32::from(magic as u16) | 0x0a0d << 16;
            let hex: String = super::source_hash(key, data)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            assert_eq!(hex, hash, "{magic} {data:?}");
        }
    }
}
