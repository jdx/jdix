//! R's lazy-load databases, which hold the functions and data of a package:
//! `name.rdb` with a compressed record for each object, and `name.rdx` with
//! where each one is. Written from the R Internals manual ("Lazy loading" and
//! "Serialization Formats") and from databases that R wrote.
//!
//! A record starts with the length of its unpacked contents, four bytes with
//! the highest first. Then comes a zlib stream, or a byte with the kind of
//! what follows it.
//!
//! A record with a store path is compressed again in its place, since a
//! rewrite keeps the length of its contents. R reads as many bytes as the
//! index says and ignores what follows the stream, so zeros fill the rest,
//! and the index stays as it is.

use crate::{invalid, paths, paths::Paths, unsupported};
use flate2::bufread::{GzDecoder, ZlibDecoder};
use std::collections::BTreeMap;
use std::io::{self, Read};
use std::ops::Range;

/// How much an index can hold unpacked. That of R's own base package has
/// 41 KiB.
pub(crate) const INDEX_LIMIT: u64 = 16 << 20;
/// How deep lists in an index can be.
const DEPTH: usize = 16;
/// The length of a record's contents.
const HEADER: usize = 4;

/// Where the records of a database are, from its index.
pub(crate) struct Index {
    records: Vec<Range<usize>>,
    /// Whether a byte in front of each record's data tells its kind.
    kinds: bool,
}

impl Index {
    /// The index in the `.rdx` file `bytes`, or `None` if that is no index of
    /// a lazy-load database with compressed records.
    pub(crate) fn read(bytes: &[u8]) -> Option<Self> {
        let mut data = Vec::new();
        (GzDecoder::new(bytes).take(INDEX_LIMIT + 1))
            .read_to_end(&mut data)
            .ok()?;
        if data.len() as u64 > INDEX_LIMIT {
            return None;
        }
        let Value::List(items, names) = Reader::start(&data)?.item(0)? else {
            return None;
        };
        let named = |name: &[u8]| {
            let at = names.iter().position(|other| *other == name)?;
            items.get(at)
        };
        // TRUE or 1 is zlib. 2 and 3 are bzip2 and xz, and mark each record.
        let kinds = match named(b"compressed")? {
            Value::Numbers(mode) if mode == &[1] => false,
            Value::Numbers(mode) if mode == &[2] || mode == &[3] => true,
            _ => return None,
        };
        let mut found = BTreeMap::new();
        for group in [named(b"variables")?, named(b"references")?] {
            places(group, &mut found)?;
        }
        let records = found.into_iter().map(|(start, end)| start..end).collect();
        Some(Self { records, kinds })
    }
}

/// Add the place of every record in `value` to `found`: an offset and a
/// length. Objects can share a record.
fn places(value: &Value<'_>, found: &mut BTreeMap<usize, usize>) -> Option<()> {
    match value {
        Value::Numbers(place) => {
            let &[start, len] = place.as_slice() else {
                return None;
            };
            let start = usize::try_from(start).ok()?;
            let end = start.checked_add(usize::try_from(len).ok()?)?;
            (*found.entry(start).or_insert(end) == end).then_some(())
        }
        Value::List(items, _) => items.iter().try_for_each(|item| places(item, found)),
        Value::Nothing => Some(()),
        Value::Text(_) | Value::Other => None,
    }
}

/// What an index can hold, as far as it matters here.
enum Value<'a> {
    Nothing,
    Numbers(Vec<i32>),
    Text(Vec<&'a [u8]>),
    List(Vec<Value<'a>>, Vec<&'a [u8]>),
    Other,
}

/// Reads R's serialization in its XDR form, as far as an index needs it.
struct Reader<'a> {
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    fn start(data: &'a [u8]) -> Option<Self> {
        let mut reader = Self {
            rest: data.strip_prefix(b"X\n")?,
        };
        let version = reader.number()?;
        // The versions of R that wrote it, and that can read it.
        reader.take(8)?;
        match version {
            2 => {}
            // The name of the native encoding.
            3 => {
                let len = reader.len()?;
                reader.take(len)?;
            }
            _ => return None,
        }
        Some(reader)
    }

    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let (taken, rest) = self.rest.split_at_checked(len)?;
        self.rest = rest;
        Some(taken)
    }

    fn number(&mut self) -> Option<i32> {
        Some(i32::from_be_bytes(self.take(4)?.try_into().ok()?))
    }

    fn len(&mut self) -> Option<usize> {
        usize::try_from(self.number()?).ok()
    }

    fn item(&mut self, depth: usize) -> Option<Value<'a>> {
        if depth > DEPTH {
            return None;
        }
        let flags = self.number()?;
        let (attributes, tag) = (flags & 0x200 != 0, flags & 0x400 != 0);
        match flags & 0xff {
            // NULL.
            254 => Some(Value::Nothing),
            // A symbol again. Its number is in the flags or follows them.
            255 => {
                if flags >> 8 == 0 {
                    self.number()?;
                }
                Some(Value::Other)
            }
            // A symbol, with its name.
            1 => self.item(depth + 1),
            // Attributes are the only pairlists in an index.
            9 => {
                let len = self.number()?;
                let text = match len {
                    -1 => &[],
                    _ => self.take(usize::try_from(len).ok()?)?,
                };
                Some(Value::Text(vec![text]))
            }
            // Logical values and integers.
            10 | 13 if !attributes && !tag => {
                let len = self.len()?;
                let numbers = self.take(len.checked_mul(4)?)?;
                let numbers = numbers.as_chunks().0.iter().copied();
                Some(Value::Numbers(numbers.map(i32::from_be_bytes).collect()))
            }
            // One floating-point number, as R's own data sets have the mode.
            14 if !attributes && !tag => {
                if self.len()? != 1 {
                    return None;
                }
                let number = f64::from_be_bytes(self.take(8)?.try_into().ok()?);
                let whole = number as i32;
                (f64::from(whole) == number).then(|| Value::Numbers(vec![whole]))
            }
            16 if !attributes => {
                let mut all = Vec::new();
                for _ in 0..self.len()? {
                    let Value::Text(text) = self.item(depth + 1)? else {
                        return None;
                    };
                    all.extend(text);
                }
                Some(Value::Text(all))
            }
            19 => {
                let mut items = Vec::new();
                for _ in 0..self.len()? {
                    items.push(self.item(depth + 1)?);
                }
                let names = match attributes {
                    true => self.names(depth + 1)?,
                    false => Vec::new(),
                };
                Some(Value::List(items, names))
            }
            _ => None,
        }
    }

    /// The names of a list, from the pairlist with its attributes.
    fn names(&mut self, depth: usize) -> Option<Vec<&'a [u8]>> {
        let mut names = Vec::new();
        loop {
            let flags = self.number()?;
            match flags & 0xff {
                254 => return Some(names),
                // With a tag, and without attributes of its own.
                2 if flags & 0x600 == 0x400 => {}
                _ => return None,
            }
            // An index has no other attribute.
            match self.item(depth)? {
                Value::Text(tag) if tag != [b"names"] => return None,
                Value::Text(_) | Value::Other => {}
                _ => return None,
            }
            let Value::Text(found) = self.item(depth)? else {
                return None;
            };
            names = found;
        }
    }
}

/// Rewrite the store paths in the records of the database `bytes` of the
/// object `own`, at the same length. Returns whether any changed.
///
/// `limit` is how much all records can hold unpacked, and one of them a
/// quarter of that. Records in bzip2 or xz
/// aren't read: R uses them for data sets, if their author asks for it.
pub(crate) fn rewrite(
    bytes: &mut [u8],
    index: &Index,
    own: &str,
    paths: &Paths,
    limit: u64,
) -> io::Result<bool> {
    let mut end = 0;
    for record in &index.records {
        if record.start < end || record.end > bytes.len() || record.len() < HEADER + 1 {
            return Err(invalid("invalid index of an R database"));
        }
        end = record.end;
    }
    // Only what the kind of its record says is not compressed can change.
    let mut offset = 0;
    while let Some(reference) = paths::next_reference(bytes, offset) {
        offset = reference.end;
        let after = index
            .records
            .partition_point(|record| record.start <= reference.start);
        let holds = |record: &Range<usize>| {
            let data = record.start + HEADER;
            index.kinds
                && bytes[data] == b'0'
                && data < reference.start
                && reference.end <= record.end
        };
        if !index.records[..after].last().is_some_and(holds) {
            return Err(unsupported(
                "a store reference outside the records of an R database",
            ));
        }
    }
    let mut left = limit;
    let mut slow = SLOW_LIMIT;
    let mut changed = false;
    for record in &index.records {
        let (header, mut data) = bytes[record.clone()].split_at_mut(HEADER);
        let len = u32::from_be_bytes(header.try_into().unwrap());
        if index.kinds {
            let (kind, rest) = data.split_at_mut(1);
            data = rest;
            match kind[0] {
                b'2' | b'Z' => continue,
                // Not compressed, as that would have made it longer.
                b'0' => {
                    changed |= paths.rewrite(data)?;
                    continue;
                }
                _ => return Err(unsupported("unknown record in an R database")),
            }
        }
        if u64::from(len) > limit / 4 {
            return Err(unsupported(format!(
                "R database with a record of more than {} MiB",
                limit >> 22
            )));
        }
        left = left.checked_sub(u64::from(len)).ok_or_else(|| {
            unsupported(format!(
                "R database with more than {} MiB of contents",
                limit >> 20
            ))
        })?;
        let (mut contents, used) = inflate(data, len as usize)?;
        if paths::next_reference(&contents, 0).is_none() {
            continue;
        }
        if data[used..].iter().any(|&byte| byte != 0) {
            return Err(unsupported("unknown data in a record of an R database"));
        }
        let foreign = references(&contents).any(|path| path != own.as_bytes());
        paths.rewrite(&mut contents)?;
        let packed = match compress(&contents, data.len(), foreign, &mut slow)? {
            Some(packed) => packed,
            // R replaces a package's own path when it loads the package.
            None if !foreign => continue,
            None => {
                return Err(unsupported(
                    "a store reference in an R database, whose record gets too long",
                ));
            }
        };
        if inflate(&packed, contents.len())? != (contents, packed.len()) {
            return Err(invalid("a record of an R database did not compress"));
        }
        let (start, rest) = data.split_at_mut(packed.len());
        start.copy_from_slice(&packed);
        rest.fill(0);
        changed = true;
    }
    Ok(changed)
}

/// The highest one of zlib's levels.
const LEVEL: u8 = 9;
/// How much of one database Zopfli may compress. It takes about 10 seconds
/// for a mebibyte.
const SLOW_LIMIT: usize = 1 << 20;

/// `contents` as a zlib stream of at most `len` bytes, if there is one.
///
/// The compressors and their settings are fixed here, not flate2's, whose
/// backend another crate in the same program can choose: the bytes must not
/// depend on it. A test has their digests.
///
/// The new paths compress worse than the old ones, so a record that zlib
/// wrote at a high level can get too long by a few bytes. If it `must` fit,
/// Zopfli finds a stream that is a few percent shorter, slowly. The code of
/// the package processx needs it, which many others use.
fn compress(
    contents: &[u8],
    len: usize,
    must: bool,
    slow: &mut usize,
) -> io::Result<Option<Vec<u8>>> {
    let packed = miniz_oxide::deflate::compress_to_vec_zlib(contents, LEVEL);
    if packed.len() <= len {
        return Ok(Some(packed));
    }
    let Some(left) = slow.checked_sub(contents.len()).filter(|_| must) else {
        return Ok(None);
    };
    *slow = left;
    let mut packed = Vec::new();
    let options = zopfli::Options::default();
    zopfli::compress(options, zopfli::Format::Zlib, contents, &mut packed)?;
    Ok((packed.len() <= len).then_some(packed))
}

/// The contents of the zlib stream that `data` starts with, which must have
/// `len` bytes, and the length of the stream.
fn inflate(data: &[u8], len: usize) -> io::Result<(Vec<u8>, usize)> {
    let mut contents = Vec::new();
    let mut stream = ZlibDecoder::new(data);
    (&mut stream)
        .take(len as u64 + 1)
        .read_to_end(&mut contents)
        .map_err(|_| invalid("damaged record in an R database"))?;
    if contents.len() != len {
        return Err(invalid("wrong length in an R database"));
    }
    Ok((contents, stream.total_in() as usize))
}

fn references(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut from = 0;
    std::iter::from_fn(move || {
        let range = paths::next_reference(bytes, from)?;
        from = range.end;
        Some(&bytes[range])
    })
}
