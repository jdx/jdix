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
//!
//! Which bytes a compressor writes depends on its version, which a program
//! that uses this library chooses. So an existing database is right if it has
//! the right contents ([accepted]), however they are compressed.

use crate::{invalid, paths, paths::Paths, unsupported};
use flate2::bufread::{GzDecoder, ZlibDecoder};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufRead, Read};
use std::num::NonZeroU64;
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, PoisonError};

/// How much an index can hold unpacked. That of R's own base package has
/// 41 KiB.
const INDEX_LIMIT: u64 = 4 << 20;
/// How deep lists in an index can be.
const DEPTH: usize = 16;
/// The length of a record's contents.
const HEADER: usize = 4;

/// What the `.rdx` file beside an `.rdb` file is.
pub(crate) enum Index {
    /// Where the records of the database are.
    Records {
        records: Vec<Range<usize>>,
        /// Whether a byte in front of each record's data tells its kind.
        kinds: bool,
        /// Where the records start that only the environments of the package itself have.
        /// Any other can be a value of the package, whatever it looks like.
        environments: BTreeSet<usize>,
    },
    /// Data of R in another form, or none that can be read.
    Unknown,
    /// Nothing that looks like R's: another program's, or damaged at its start.
    Other,
}

impl Index {
    /// Read an `.rdx` file.
    pub(crate) fn read(mut file: impl BufRead) -> Self {
        // R writes gzip, but the help of its `gzfile` says that it reads these too:
        // no compression, bzip2, xz, lzma and zstd.
        const OTHERS: [&[u8]; 7] = [
            b"X\n",
            b"A\n",
            b"B\n",
            b"BZh",
            b"\xfd7zXZ\0",
            b"\x5d\0\0",
            b"\x28\xb5\x2f\xfd",
        ];
        const GZIP: &[u8] = b"\x1f\x8b";
        let Ok(start) = file.fill_buf() else {
            return Self::Unknown;
        };
        // Also one that is cut off before it says anything.
        if OTHERS.iter().any(|other| start.starts_with(other)) || GZIP.starts_with(start) {
            return Self::Unknown;
        }
        let gzip = start.starts_with(GZIP);
        let mut data = Vec::new();
        // What comes before an error is enough to tell whose file it is.
        let read = GzDecoder::new(file)
            .take(INDEX_LIMIT + 1)
            .read_to_end(&mut data);
        if !(data.starts_with(b"X\n") || data.starts_with(b"A\n") || data.starts_with(b"B\n")) {
            // Nobody can tell whose damaged data it is.
            return match gzip && read.is_err() {
                true => Self::Unknown,
                false => Self::Other,
            };
        }
        let whole = read.is_ok() && data.len() as u64 <= INDEX_LIMIT;
        let index = whole.then(|| Self::parse(&data)).flatten();
        index.unwrap_or(Self::Unknown)
    }

    fn parse(data: &[u8]) -> Option<Self> {
        let index = Reader::start(data)?.item(0)?;
        // TRUE or 1 is zlib. 2 and 3 are bzip2 and xz, and mark each record.
        let kinds = match index.get(b"compressed")? {
            Value::Numbers(mode) if mode == &[1] => false,
            Value::Numbers(mode) if mode == &[2] || mode == &[3] => true,
            _ => return None,
        };
        let mut found = BTreeMap::new();
        places(index.get(b"variables")?, &mut found)?;
        // A reference is an environment. One with large values is in several records: the
        // environment itself, and those values.
        let mut own = BTreeMap::new();
        let references = match index.get(b"references")? {
            Value::List(references, _) => &references[..],
            other => std::slice::from_ref(other),
        };
        for reference in references {
            let Value::List(parts, names) = reference else {
                places(reference, &mut own)?;
                continue;
            };
            for (at, part) in parts.iter().enumerate() {
                let itself = names.get(at) == Some(&&b"eagerKey"[..]);
                places(part, if itself { &mut own } else { &mut found })?;
            }
        }
        let environments = (own.keys().copied())
            .filter(|start| !found.contains_key(start))
            .collect();
        for (start, end) in own {
            if *found.entry(start).or_insert(end) != end {
                return None;
            }
        }
        let records = found.into_iter().map(|(start, end)| start..end).collect();
        Some(Self::Records {
            records,
            kinds,
            environments,
        })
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

/// Data of R, as far as it matters here.
enum Value<'a> {
    Nothing,
    Numbers(Vec<i32>),
    Text(Vec<&'a [u8]>),
    List(Vec<Value<'a>>, Vec<&'a [u8]>),
    Other,
}

impl<'a> Value<'a> {
    /// The item of a list with `name`.
    fn get(&self, name: &[u8]) -> Option<&Self> {
        let Self::List(items, names) = self else {
            return None;
        };
        items.get(names.iter().position(|other| *other == name)?)
    }

    fn text(&self) -> Option<&[&'a [u8]]> {
        match self {
            Self::Text(text) => Some(text),
            _ => None,
        }
    }
}

/// Reads R's serialization in its XDR form, as far as an index and the
/// environments of a package need it.
struct Reader<'a> {
    rest: &'a [u8],
    /// The names of the symbols, which a later one refers to by its number.
    /// Empty for an environment, which has a number too.
    seen: Vec<&'a [u8]>,
}

impl<'a> Reader<'a> {
    fn start(data: &'a [u8]) -> Option<Self> {
        let mut reader = Self {
            rest: data.strip_prefix(b"X\n")?,
            seen: Vec::new(),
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
        let mut value = match flags & 0xff {
            // NULL.
            254 => return Some(Value::Nothing),
            // The global, base and empty environment.
            241 | 242 | 253 => return Some(Value::Other),
            // A symbol, with its name, or one from before.
            1 | 255 => return Some(Value::Text(vec![self.symbol(flags)?])),
            // An environment in another record, by its name.
            247 => {
                self.number()?;
                for _ in 0..self.len()? {
                    self.item(depth + 1)?;
                }
                self.seen.push(b"");
                return Some(Value::Other);
            }
            9 => {
                let len = self.number()?;
                let text = match len {
                    -1 => &[],
                    _ => self.take(usize::try_from(len).ok()?)?,
                };
                return Some(Value::Text(vec![text]));
            }
            // Logical values and integers.
            10 | 13 => {
                let len = self.len()?;
                let numbers = self.take(len.checked_mul(4)?)?;
                let numbers = numbers.as_chunks().0.iter().copied();
                Value::Numbers(numbers.map(i32::from_be_bytes).collect())
            }
            // Floating-point numbers. R's own data sets have the mode as one.
            14 => {
                let len = self.len()?;
                let numbers = self.take(len.checked_mul(8)?)?;
                match numbers.try_into().map(f64::from_be_bytes) {
                    Ok(number) if f64::from(number as i32) == number => {
                        Value::Numbers(vec![number as i32])
                    }
                    _ => Value::Other,
                }
            }
            16 => {
                let mut all = Vec::new();
                for _ in 0..self.len()? {
                    let Value::Text(text) = self.item(depth + 1)? else {
                        return None;
                    };
                    all.extend(text);
                }
                Value::Text(all)
            }
            19 => {
                let mut items = Vec::new();
                for _ in 0..self.len()? {
                    items.push(self.item(depth + 1)?);
                }
                Value::List(items, Vec::new())
            }
            _ => return None,
        };
        if tag {
            return None;
        }
        if attributes {
            let found = self.names(depth + 1)?;
            if let Value::List(_, names) = &mut value {
                *names = found;
            }
        }
        Some(value)
    }

    fn symbol(&mut self, flags: i32) -> Option<&'a [u8]> {
        if flags & 0xff == 1 {
            let flags = self.number()?;
            if flags & 0xff != 9 {
                return None;
            }
            let len = self.len()?;
            let name = self.take(len)?;
            self.seen.push(name);
            return Some(name);
        }
        // The number is in the flags or follows them.
        let at = match flags >> 8 {
            0 => self.number()?,
            at => at,
        };
        self.seen
            .get(usize::try_from(at).ok()?.checked_sub(1)?)
            .copied()
    }

    /// The names in the attributes of a value, which are a pairlist.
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
            let tag = self.number()?;
            if !matches!(tag & 0xff, 1 | 255) {
                return None;
            }
            let tag = self.symbol(tag)?;
            let value = self.item(depth)?;
            if tag == b"names" {
                let Value::Text(found) = value else {
                    return None;
                };
                names = found;
            }
        }
    }
}

/// How much a record with a path to change can hold, and all such records of
/// a file. Others are searched in small pieces, whatever their size.
const CONTENTS_LIMIT: usize = 64 << 20;
const CHANGED_LIMIT: usize = 256 << 20;
/// Above this much in the records that change, only one file at a time has its
/// contents in memory, over all threads: the copies that run together are
/// limited by the size of their files, which says little here.
pub(crate) const SMALL: usize = 16 << 20;
pub(crate) static LARGE: Mutex<()> = Mutex::new(());
/// How much of what only looks like a zlib stream is read in one file, both
/// its data and its contents, and how much each such place counts at least. As only its
/// end tells, a stream that the index doesn't name can't have more either.
const FALSE_STARTS: u64 = 1 << 30;
const FALSE_START: u64 = 4 << 10;
/// The highest one of zlib's levels.
const LEVEL: u8 = 9;
/// How much a record can hold to be read for [unused]. The largest one known
/// has 135 KiB, for ggplot2.
const ENVIRONMENT_LIMIT: usize = 1 << 20;
/// How often Zopfli looks for a better stream. More hardly helps.
const ROUNDS: NonZeroU64 = NonZeroU64::new(5).unwrap();
/// How much Zopfli may compress in one record, in one file and in one
/// package. With [ROUNDS] it takes 0.2 seconds for the 42 KiB of processx that
/// need it, and at worst some 30 seconds for a mebibyte. The limits count
/// bytes, not time, so that every machine gives the same result.
const DENSE_RECORD: usize = 128 << 10;
const DENSE_FILE: usize = 256 << 10;
const DENSE_PACKAGE: usize = 1 << 20;

/// What Zopfli compressed for one package, on all threads.
#[derive(Default)]
pub(crate) struct Work(AtomicUsize);

/// A record whose contents change.
struct Change {
    record: Range<usize>,
    contents: Vec<u8>,
    /// Whether the record can also stay as it is.
    optional: bool,
    /// The store paths that the old contents have.
    paths: BTreeSet<String>,
}

impl Change {
    /// Note the paths that no longer lead anywhere, once the record changes.
    fn record_dangling(&self, paths: &Paths) -> io::Result<()> {
        (self.paths.iter()).try_for_each(|path| paths.record_dangling(path))
    }
}

/// Which store paths are in a record.
#[derive(Clone, Copy, Default)]
struct Found {
    any: bool,
    /// One of the closure, also the package's own.
    closure: bool,
}

impl Found {
    /// What is in `bytes`, not compressed.
    fn visible(bytes: &[u8], paths: &Paths) -> Self {
        let mut found = Self::default();
        for path in references(bytes) {
            found.any = true;
            found.closure |= in_closure(std::str::from_utf8(&bytes[path]).unwrap(), paths);
        }
        found
    }
}

/// Whether a record with `len` bytes of contents and the paths in `found` can
/// change too, after others with `total`. If not, it stays as it is, which is
/// an error for a path of the closure.
fn has_room(found: Found, len: usize, total: &mut usize) -> io::Result<bool> {
    let limit = if len > CONTENTS_LIMIT {
        CONTENTS_LIMIT
    } else if *total + len > CHANGED_LIMIT {
        CHANGED_LIMIT
    } else {
        *total += len;
        return Ok(true);
    };
    if !found.closure {
        return Ok(false);
    }
    Err(unsupported(format!(
        "store references in more than {} MiB of an R database",
        limit >> 20
    )))
}

/// Rewrite the store paths in the records of the database `bytes`, which
/// belongs to the object `own`, at the same length. `None` if it is no
/// database that R wrote. Otherwise, whether it changed.
///
/// `existing` is an earlier result to verify. If its contents are right, it
/// is the result again. `work` counts for the whole package. Without it,
/// a record that needs Zopfli is an error, even if it can stay.
///
/// Records in bzip2 or xz aren't read: R uses them for data sets, if their
/// author asks for it.
pub(crate) fn rewrite(
    bytes: &mut [u8],
    index: &Index,
    own: &str,
    paths: &Paths,
    existing: Option<&[u8]>,
    work: Option<&Work>,
) -> io::Result<Option<bool>> {
    let (records, kinds, environments) = match index {
        Index::Records {
            records,
            kinds,
            environments,
        } => (records, kinds, environments),
        Index::Unknown => return search(bytes, paths),
        // Whatever it is, a path that the install would leave in it is an error, and so is
        // more data than is searched. Nothing else is.
        Index::Other => {
            return match streams(bytes, paths, &mut 0)? {
                Streams::Closure => Err(unknown()),
                Streams::None | Streams::Others => Ok(None),
            };
        }
    };
    let mut end = 0;
    let mut false_starts = 0;
    let mut check_rest = |rest: &[u8]| match streams(rest, paths, &mut false_starts)? {
        Streams::Closure => Err(unsupported(
            "a store reference outside the records of an R database",
        )),
        Streams::None | Streams::Others => Ok(()),
    };
    for record in records {
        if record.start < end || record.end > bytes.len() || record.len() < HEADER + 1 {
            return Err(invalid("invalid index of an R database"));
        }
        // R writes no other data. Without the index it reads none.
        check_rest(&bytes[end..record.start])?;
        end = record.end;
    }
    check_rest(&bytes[end..])?;
    check_visible(bytes, records, *kinds)?;
    let mut alone = None;
    let mut stored = false;
    let mut changes = Vec::new();
    let mut total = 0;
    for record in records {
        let mut start = record.start + HEADER;
        let len = length(&bytes[record.clone()]);
        if *kinds {
            start += 1;
            match bytes[start - 1] {
                b'2' | b'Z' => continue,
                // Not compressed, as that would have made it longer.
                b'0' => {
                    let data = &mut bytes[start..record.end];
                    let found = Found::visible(data, paths);
                    if found.any && has_room(found, data.len(), &mut total)? {
                        stored |= paths.rewrite(data)?;
                    }
                    continue;
                }
                _ => return Err(unsupported("unknown record in an R database")),
            }
        }
        let data = &bytes[start..record.end];
        let (found, used) = scan(data, Some(len), paths, &mut 0, u64::MAX)?;
        if !found.any {
            check_rest(&data[used..])?;
            continue;
        }
        if !has_room(found, len, &mut total)? {
            check_rest(&data[used..])?;
            continue;
        }
        if total > SMALL && alone.is_none() {
            alone = Some(LARGE.lock().unwrap_or_else(PoisonError::into_inner));
        }
        if data[used..].iter().any(|&byte| byte != 0) {
            return Err(unsupported("unknown data in a record of an R database"));
        }
        let mut contents = inflate(data, len)?.0;
        let unused = match environments.contains(&record.start) {
            true => unused(&contents),
            false => None,
        };
        let optional = references(&contents).all(|path| {
            let key = std::str::from_utf8(&contents[path.clone()]).unwrap();
            // A path outside the closure leads nowhere either way.
            !in_closure(key, paths) || key == own && unused == Some(path.start)
        });
        let mut found = BTreeSet::new();
        for path in references(&contents) {
            let key = std::str::from_utf8(&contents[path]).unwrap();
            if !found.contains(key) {
                found.insert(key.to_owned());
            }
        }
        // Only a record that changes in the end points them elsewhere.
        paths.rewrite_unrecorded(&mut contents)?;
        changes.push(Change {
            record: start..record.end,
            contents,
            optional,
            paths: found,
        });
    }
    if let Some(existing) = existing
        && accepted(existing, bytes, &changes)
    {
        for change in &changes {
            // One that stayed has the old bytes.
            if existing[change.record.clone()] != bytes[change.record.clone()] {
                change.record_dangling(paths)?;
            }
        }
        let changed = stored || existing != &*bytes;
        bytes.copy_from_slice(existing);
        return Ok(Some(changed));
    }
    let mut changed = stored;
    let mut dense = DENSE_FILE;
    for change in changes {
        let data = &mut bytes[change.record.clone()];
        let Some(packed) = compress(&change.contents, data.len(), &mut dense, work)? else {
            if change.optional && work.is_some() {
                continue;
            }
            return Err(unsupported(
                "a store reference in an R database, whose record gets too long",
            ));
        };
        let (contents, used) = inflate(&packed, change.contents.len())?;
        if used != packed.len() || contents != change.contents {
            return Err(invalid("a record of an R database did not compress"));
        }
        change.record_dangling(paths)?;
        let (start, rest) = data.split_at_mut(packed.len());
        start.copy_from_slice(&packed);
        rest.fill(0);
        changed = true;
    }
    Ok(Some(changed))
}

fn unknown() -> io::Error {
    unsupported("unknown index of an R database")
}

/// Search a database whose index is unknown, one record after the other. A
/// path of the closure must not stay in it unnoticed.
fn search(bytes: &[u8], paths: &Paths) -> io::Result<Option<bool>> {
    let mut at = 0;
    while at < bytes.len() {
        let record = &bytes[at..];
        let searched = match record.len() > HEADER {
            true => scan(
                &record[HEADER..],
                Some(length(record)),
                paths,
                &mut 0,
                u64::MAX,
            ),
            false => Err(invalid("an R database ends early")),
        };
        match searched {
            Ok((found, used)) if !found.closure => at += HEADER + used,
            // The first record can be in another form, such as bzip2. Its length
            // is unknown, so look for a stream everywhere.
            Err(_) if at == 0 => {
                return match streams(bytes, paths, &mut 0)? {
                    // Nothing in it looks like a database.
                    Streams::None => Ok(None),
                    Streams::Others if !Found::visible(bytes, paths).closure => Ok(Some(false)),
                    Streams::Others | Streams::Closure => Err(unknown()),
                };
            }
            _ => return Err(unknown()),
        }
    }
    Ok(Some(false))
}

/// The zlib streams in some data.
enum Streams {
    None,
    /// None of them has a store path of the closure.
    Others,
    /// One has.
    Closure,
}

/// Look for zlib streams at every place of `bytes`, as R and every usual
/// compressor write them: with a window of 32 KiB. `false_starts` counts what
/// was read of data that only looks like one.
fn streams(bytes: &[u8], paths: &Paths, false_starts: &mut u64) -> io::Result<Streams> {
    let mut found = Streams::None;
    let mut at = 0;
    while let Some(next) = memchr::memchr(0x78, &bytes[at..]) {
        at += next;
        let stream = &bytes[at..];
        if stream.len() < 2 || !u16::from_be_bytes([stream[0], stream[1]]).is_multiple_of(31) {
            at += 1;
            continue;
        }
        let mut work = 0;
        let most = FALSE_STARTS - *false_starts;
        match scan(stream, None, paths, &mut work, most) {
            Ok((in_it, _)) if in_it.closure => return Ok(Streams::Closure),
            Ok((_, used)) => {
                found = Streams::Others;
                at += used;
            }
            Err(_) => {
                *false_starts += work.max(FALSE_START);
                if *false_starts > FALSE_STARTS {
                    return Err(unsupported("too much unknown data in an R database"));
                }
                at += 1;
            }
        }
    }
    Ok(found)
}

/// Refuse a store path that is not compressed, except where the kind of its
/// record says so. zlib can also leave a part of its input as it is, which
/// the search of the contents finds.
fn check_visible(bytes: &[u8], records: &[Range<usize>], kinds: bool) -> io::Result<()> {
    let mut offset = 0;
    while let Some(reference) = paths::next_reference(bytes, offset) {
        offset = reference.end;
        let after = records.partition_point(|record| record.start <= reference.start);
        let read = |record: &Range<usize>| {
            let data = record.start + HEADER + usize::from(kinds);
            data <= reference.start
                && reference.end <= record.end
                && !(kinds && matches!(bytes[data - 1], b'2' | b'Z'))
        };
        if !records[..after].last().is_some_and(read) {
            return Err(unsupported(
                "a store reference outside the records of an R database",
            ));
        }
    }
    Ok(())
}

/// Whether `existing` is `bytes` with every one of `changes`, compressed in
/// whatever way. Everything else must be the same byte for byte.
fn accepted(existing: &[u8], bytes: &[u8], changes: &[Change]) -> bool {
    if existing.len() != bytes.len() {
        return false;
    }
    let mut at = 0;
    for change in changes {
        let Range { start, end } = change.record;
        let right = || {
            let data = &existing[start..end];
            inflate(data, change.contents.len()).is_ok_and(|(contents, used)| {
                contents == change.contents && data[used..].iter().all(|&byte| byte == 0)
            })
        };
        let stayed = change.optional && existing[start..end] == bytes[start..end];
        if existing[at..start] != bytes[at..start] || !(stayed || right()) {
            return false;
        }
        at = end;
    }
    existing[at..] == bytes[at..]
}

/// Where a string is that names a file or folder of the package, but that
/// nothing needs. It can stay if there is no room for the new path. R writes
/// environments as a list of its own, which a value of a package can look just like, so
/// `contents` has to be a record of [Index::Records]' environments. Two kinds have such a
/// string:
///
/// - The namespace has the folder that the package was installed in as `path`.
///   R sets it again when it loads the package.
/// - A `srcfile` has the name of the file that some code came from. By its
///   help, R reads that file as text to show the source, and does without if
///   it can't. vctrs has one, whose record even Zopfli makes too long.
///
/// Nothing replaces a path in code or in a variable, as a run of R 4.6.2 with
/// a package in another folder showed.
fn unused(contents: &[u8]) -> Option<usize> {
    if contents.len() > ENVIRONMENT_LIMIT {
        return None;
    }
    let environment = Reader::start(contents)?.item(0)?;
    environment.get(b"enclos")?;
    let bindings = environment.get(b"bindings")?;
    let class = (environment.get(b"attributes")).and_then(|all| all.get(b"class"));
    let source = class
        .and_then(Value::text)
        .is_some_and(|class| class.contains(&&b"srcfile"[..]));
    let namespace = [&b"spec"[..], b"exports", b"imports"];
    let name = if source {
        &b"filename"[..]
    } else if namespace.iter().all(|name| bindings.get(name).is_some()) {
        b"path"
    } else {
        return None;
    };
    let &[path] = bindings.get(name)?.text()? else {
        return None;
    };
    (path.as_ptr() as usize).checked_sub(contents.as_ptr() as usize)
}

fn in_closure(key: &str, paths: &Paths) -> bool {
    paths.with_hash_of(key).next().is_some()
}

/// `contents` as a zlib stream of at most `len` bytes, if there is one.
///
/// The new paths compress worse than the old ones, so a record that zlib
/// wrote at a high level can get too long by a few bytes. Then Zopfli finds a
/// stream that is a few percent shorter, slowly. The code of the package
/// processx needs it, which many others use.
fn compress(
    contents: &[u8],
    len: usize,
    dense: &mut usize,
    work: Option<&Work>,
) -> io::Result<Option<Vec<u8>>> {
    let packed = miniz_oxide::deflate::compress_to_vec_zlib(contents, LEVEL);
    if packed.len() <= len {
        return Ok(Some(packed));
    }
    let Some(work) = work.filter(|_| contents.len() <= DENSE_RECORD.min(*dense)) else {
        return Ok(None);
    };
    *dense -= contents.len();
    // An error whichever thread gets there, as the sum is always the same.
    if work.0.fetch_add(contents.len(), Relaxed) + contents.len() > DENSE_PACKAGE {
        return Err(unsupported(format!(
            "more than {} MiB of records in R databases that get too long",
            DENSE_PACKAGE >> 20
        )));
    }
    let options = zopfli::Options {
        iteration_count: ROUNDS,
        ..zopfli::Options::default()
    };
    let mut packed = Vec::new();
    zopfli::compress(options, zopfli::Format::Zlib, contents, &mut packed)?;
    Ok((packed.len() <= len).then_some(packed))
}

/// The length of a record's contents, which its header has.
fn length(record: &[u8]) -> usize {
    u32::from_be_bytes(record[..HEADER].try_into().unwrap()) as usize
}

/// The contents of the zlib stream that `data` starts with, which must have
/// `len` bytes, and the length of the stream.
fn inflate(data: &[u8], len: usize) -> io::Result<(Vec<u8>, usize)> {
    let mut contents = Vec::new();
    let used = read(data, Some(len), &mut 0, u64::MAX, |piece| {
        contents.extend_from_slice(piece);
    })?;
    Ok((contents, used))
}

/// Search the contents of a stream in pieces, without keeping them, as [read]
/// does. Returns the length of the stream too.
fn scan(
    data: &[u8],
    len: Option<usize>,
    paths: &Paths,
    work: &mut u64,
    most: u64,
) -> io::Result<(Found, usize)> {
    let mut found = Found::default();
    let mut window = Vec::new();
    let used = read(data, len, work, most, |piece| {
        window.extend_from_slice(piece);
        let mut offset = 0;
        // The hash part of a reference tells the object.
        while let Some(range) = paths::next_reference(&window, offset) {
            offset = range.end;
            let key = std::str::from_utf8(&window[range]).unwrap();
            found.any = true;
            found.closure |= in_closure(key, paths);
        }
        // One could start in the last bytes and be decided by the next piece.
        let decided = window.len().saturating_sub(paths::SHORTEST_REFERENCE - 1);
        window.drain(..decided);
    })?;
    Ok((found, used))
}

/// Hand the contents of the zlib stream that `data` starts with to `piece`.
/// They must have `len` bytes, if it is known. Returns the length of the
/// stream, and counts what it read and unpacked in `work`, also on failure. More than
/// `most` is one.
fn read(
    data: &[u8],
    len: Option<usize>,
    work: &mut u64,
    most: u64,
    mut piece: impl FnMut(&[u8]),
) -> io::Result<usize> {
    let mut stream = ZlibDecoder::new(data);
    let mut buffer = vec![0; 64 << 10];
    let mut left = len;
    loop {
        let read = stream.read(&mut buffer);
        *work = stream.total_in() + stream.total_out();
        if *work > most {
            return Err(unsupported("too much data in a record of an R database"));
        }
        let Ok(n) = read else {
            return Err(invalid("damaged record in an R database"));
        };
        if left.is_some_and(|left| n > left || n == 0 && left != 0) {
            return Err(invalid("wrong length in an R database"));
        }
        if n == 0 {
            return Ok(stream.total_in() as usize);
        }
        left = left.map(|left| left - n);
        piece(&buffer[..n]);
    }
}

fn references(bytes: &[u8]) -> impl Iterator<Item = Range<usize>> {
    let mut from = 0;
    std::iter::from_fn(move || {
        let range = paths::next_reference(bytes, from)?;
        from = range.end;
        Some(range)
    })
}
