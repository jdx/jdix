//! LLVM bitcode, which Clang writes instead of machine code for link-time
//! optimization, as a member of a static archive or a file of its own.
//! PostgreSQL's just-in-time compiler loads such files.
//!
//! A bitcode file is a stream of bits that describes itself: nested blocks of
//! records, whose values have the widths that the stream defined before them.
//! [Walk] reads it as <https://llvm.org/docs/BitCodeFormat.html> describes.
//! Text is stored in 8 or 7 bits a character and can start at any bit.
//!
//! Three kinds of text may name the store: strings of constants, those of
//! debug information and, in a member of an archive, the name of the source
//! file. That is in a record of the module and once more in the file's table of
//! strings, right after the name of the target. [scan] looks for store paths at every bit without
//! knowing the format, so a path anywhere else is noticed and refused. Nothing
//! moves, as each character keeps its width. Afterwards [scan] and
//! [has_piece], which know nothing about records either, must not find any
//! part of an old path.
//!
//! The compiler can also have put a part of a string into numbers. Those that
//! are constants of their own are searched for parts of the hash.
//!
//! Clang can split the path of a source file in debug information: the folder
//! `/nix` and the name `store/<hash>-...`, when the build was below `/nix` as
//! well. The folder is too short for another prefix, so every such name loses
//! its hash, also that of a package without a whole path in the file.
//!
//! A module can hold a hash of its own contents, the key for the cache of
//! `-flto=thin`. It can't be computed again in place, as its numbers have a
//! variable width. In a file of its own it becomes zeros, which LLVM reads as
//! no hash. An index of modules in another file keeps the old hash.
use crate::paths::{NAME_AT, NIX32, Paths, STORE, next_reference};
use crate::unsupported;
use memchr::memmem;
use std::collections::BTreeMap;
use std::io;
use std::ops::Range;
use std::rc::Rc;

pub(super) const MAGIC: &[u8; 4] = b"BC\xc0\xde";

/// What Clang puts before bitcode for macOS on Apple silicon: a magic number,
/// version 0, where the bitcode starts, its size, and all ones for an unknown
/// processor type. For Intel Macs it names the type, which is refused.
const WRAPPER: usize = 20;
const WRAPPER_MAGIC: u32 = 0x0b17_c0de;
/// The wrapped file is filled up with zeros to a multiple of this.
const WRAPPER_ALIGN: usize = 16;

/// Whether `data` starts with a wrapper around bitcode.
pub(super) fn is_wrapped(data: &[u8]) -> bool {
    data.starts_with(&WRAPPER_MAGIC.to_le_bytes())
}

/// Where the bitcode is in a wrapper like the ones that Clang writes.
pub(super) fn unwrap(data: &[u8]) -> Option<Range<usize>> {
    let header = data.first_chunk::<WRAPPER>()?;
    let word = |i: usize| u32::from_le_bytes(header[i * 4..][..4].try_into().unwrap());
    let known = [word(0), word(1), word(2), word(4)];
    (known == [WRAPPER_MAGIC, 0, WRAPPER as u32, u32::MAX]).then_some(())?;
    let end = WRAPPER.checked_add(word(3).try_into().ok()?)?;
    let rest = data.get(end..)?;
    let filled = data.len().is_multiple_of(WRAPPER_ALIGN) && rest.len() < WRAPPER_ALIGN;
    (filled && rest.iter().all(|byte| *byte == 0)).then_some(())?;
    data[WRAPPER..end]
        .starts_with(MAGIC)
        .then_some(WRAPPER..end)
}

/// A store path up to the dash after its hash.
const HEAD: usize = NAME_AT + 1;

/// The hashes of the store paths in `data`, at any bit.
pub(super) fn hashes(data: &[u8]) -> impl Iterator<Item = [u8; 32]> {
    scan(data).into_iter().map(|path| path.hash)
}

/// Rewrite the store paths of a member of an archive, which can be hidden
/// from a search for bytes. `hashes` are those of the whole archive, sorted,
/// of which no part may be left. The member is only changed if there is no
/// error, except by the last check. One with a hash of itself is refused.
pub(super) fn rewrite(data: &mut [u8], paths: &Paths, hashes: &[[u8; 32]]) -> io::Result<bool> {
    relocate(data, paths, &scan(data), hashes, false)
}

/// Rewrite a file of its own like a member of an archive, and clear the hash
/// of its contents if it changes.
pub(super) fn rewrite_file(data: &mut [u8], paths: &Paths) -> io::Result<bool> {
    if scan(data).is_empty() {
        return Ok(false);
    }
    let inner = match is_wrapped(data) {
        true => unwrap(data).ok_or_else(|| unsupported("unsupported wrapper of LLVM bitcode"))?,
        false => 0..data.len(),
    };
    let data = &mut data[inner];
    let found = scan(data);
    let mut hashes: Vec<_> = found.iter().map(|path| path.hash).collect();
    hashes.sort_unstable();
    hashes.dedup();
    relocate(data, paths, &found, &hashes, true)
}

fn relocate(
    data: &mut [u8],
    paths: &Paths,
    found: &[Found],
    hashes: &[[u8; 32]],
    clear: bool,
) -> io::Result<bool> {
    let refused = || unsupported("unsupported LLVM bitcode or store reference outside its strings");
    let Walk {
        texts, names, hash, ..
    } = Walk::read(data, hashes, !clear).ok_or_else(refused)?;
    if !clear && hash.is_some() {
        return Err(refused());
    }
    if !found.iter().all(|path| path.within(&texts)) {
        return Err(refused());
    }
    let mut changed = Vec::new();
    for mut text in texts {
        if paths.rewrite(&mut text.bytes)? {
            if text.width == 7 && !text.bytes.is_ascii() {
                return Err(unsupported(
                    "LLVM bitcode stores a store path in 7 bits a character, but the path of \
                     the prefix has a character outside ASCII; choose a prefix without one",
                ));
            }
            changed.push(text);
        }
    }
    for text in &changed {
        for (i, byte) in text.bytes.iter().enumerate() {
            write(data, text.at + i * text.width, text.width, *byte);
        }
    }
    for name in &names {
        data[name.clone()].fill(REMOVED);
    }
    let changed = !(changed.is_empty() && names.is_empty());
    if let Some(hash) = hash
        && changed
    {
        clear_numbers(data, hash);
    }
    if !scan(data).is_empty() || has_piece(data, hashes) {
        return Err(refused());
    }
    Ok(changed)
}

/// The `width` bits at bit `at`, the lowest first.
fn read(data: &[u8], at: usize, width: usize) -> Option<u64> {
    let end = at.checked_add(width)?;
    if width > 64 || end > data.len() * 8 {
        return None;
    }
    let mut bytes = [0; 16];
    let bits = &data[at / 8..end.div_ceil(8)];
    bytes[..bits.len()].copy_from_slice(bits);
    let mask = (1_u128 << width) - 1;
    Some((u128::from_le_bytes(bytes) >> (at % 8) & mask) as u64)
}

fn write(data: &mut [u8], at: usize, width: usize, value: u8) {
    for bit in 0..width {
        let (byte, mask) = ((at + bit) / 8, 1 << ((at + bit) % 8));
        if value >> bit & 1 == 1 {
            data[byte] |= mask;
        } else {
            data[byte] &= !mask;
        }
    }
}

/// Set the numbers in groups of six bits at the bits `range` to zero. The
/// highest bit of a group says whether the number goes on, and stays.
fn clear_numbers(data: &mut [u8], range: Range<usize>) {
    for group in range.step_by(6) {
        write(data, group, 5, 0);
    }
}

/// How a character can be stored.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Encoding {
    Eight,
    Seven,
    /// The letters, digits, `.` and `_`.
    Six,
    /// Two groups of a variable-width integer, in a record without a
    /// definition. All characters of a path need two.
    Groups,
}

impl Encoding {
    const ALL: [Self; 4] = [Self::Eight, Self::Seven, Self::Six, Self::Groups];

    const fn width(self) -> usize {
        match self {
            Self::Eight => 8,
            Self::Seven => 7,
            Self::Six => 6,
            Self::Groups => 12,
        }
    }

    /// The character for `bits`, or 0, which no path has.
    fn decode(self, bits: u32) -> u8 {
        const SIX: &[u8; 64] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._";
        match self {
            Self::Eight => bits as u8,
            Self::Seven => bits as u8 & 0x7f,
            Self::Six => SIX[bits as usize & 63],
            // The first group goes on, the second does not.
            Self::Groups if bits & 0b1000_0010_0000 == 0b10_0000 && bits >> 6 < 8 => {
                (bits & 31 | (bits >> 6) << 5) as u8
            }
            Self::Groups => 0,
        }
    }

    fn encode(self, byte: u8) -> u32 {
        let byte = u32::from(byte);
        match self {
            Self::Groups => byte & 31 | 32 | (byte >> 5) << 6,
            _ => byte,
        }
    }
}

/// Where a store path starts, in bits.
struct Found {
    at: usize,
    encoding: Encoding,
    hash: [u8; 32],
}

impl Found {
    /// Whether one of `texts`, sorted by position, holds the path.
    fn within(&self, texts: &[Text]) -> bool {
        let after = texts.partition_point(|text| text.at <= self.at);
        let Some(text) = after.checked_sub(1).map(|i| &texts[i]) else {
            return false;
        };
        let into = self.at - text.at;
        self.encoding.width() == text.width
            && into.is_multiple_of(text.width)
            && into / text.width + HEAD <= text.bytes.len()
    }
}

/// Every store path at any bit in every encoding that can hold one.
fn scan(data: &[u8]) -> Vec<Found> {
    let mut found = Vec::new();
    for encoding in [Encoding::Eight, Encoding::Seven, Encoding::Groups] {
        let width = encoding.width();
        for shift in 0..8 {
            let mut pattern = [0; 24];
            for (i, byte) in STORE.bytes().enumerate() {
                let at = shift + i * width;
                let bits = u64::from(encoding.encode(byte)) << (at % 8);
                for (j, byte) in bits.to_le_bytes()[..3].iter().enumerate() {
                    pattern[at / 8 + j] |= byte;
                }
            }
            // The bytes that the directory's name fills.
            let first = usize::from(shift != 0);
            let pattern = &pattern[first..(shift + STORE.len() * width) / 8];
            let mut from = 0;
            while let Some(at) = memmem::find(&data[from..], pattern) {
                let start = from + at;
                from = start + 1;
                let Some(at) = start.checked_sub(first).map(|byte| byte * 8 + shift) else {
                    continue;
                };
                let mut head = [0; HEAD];
                let whole = head.iter_mut().enumerate().all(|(i, byte)| {
                    let bits = read(data, at + i * width, width);
                    bits.is_some_and(|bits| {
                        *byte = encoding.decode(bits as u32);
                        true
                    })
                });
                let hash = &head[STORE.len()..NAME_AT];
                if whole
                    && head.starts_with(STORE.as_bytes())
                    && head[NAME_AT] == b'-'
                    && hash.iter().all(|byte| NIX32.contains(byte))
                {
                    found.push(Found {
                        at,
                        encoding,
                        hash: hash.try_into().unwrap(),
                    });
                }
            }
        }
    }
    found
}

/// The characters of a hash that count as a part of it. Fewer occur by chance:
/// debug information is full of text such as MD5 sums, and tables of numbers
/// hold some characters too. No compiler leaves only fewer. A string is stored
/// whole, or cut at a `/`, which no hash has. A copy in numbers has the whole
/// hash. A hash that a program itself cuts into four texts leaves one of eight.
const PIECE: usize = 8;

/// The same for characters in several places, four at least in each. A copy
/// in numbers of four bytes has 28, and two places occur by chance.
const APART: u32 = 12;

/// Whether a part of one of `hashes` is anywhere in `data`, at any bit and in
/// any encoding of text.
fn has_piece(data: &[u8], hashes: &[[u8; 32]]) -> bool {
    let number = |piece: &[u8]| piece.iter().fold(0, |n, byte| n << 8 | u64::from(*byte));
    Encoding::ALL.into_iter().any(|encoding| {
        let mut pieces: Vec<u64> = hashes
            .iter()
            .flat_map(|hash| hash.windows(PIECE))
            .map(number)
            .collect();
        pieces.sort_unstable();
        pieces.dedup();
        // Most characters are ruled out by the two that end a piece.
        let mut ends = vec![false; 1 << 16];
        for piece in &pieces {
            ends[*piece as usize & 0xffff] = true;
        }
        let width = encoding.width();
        (0..width).any(|phase| {
            let mut last = 0_u64;
            (phase..(data.len() * 8 + 1).saturating_sub(width))
                .step_by(width)
                .any(|at| {
                    let mut bytes = [0; 4];
                    let from = &data[at / 8..];
                    let n = from.len().min(4);
                    bytes[..n].copy_from_slice(&from[..n]);
                    let bits = u32::from_le_bytes(bytes) >> (at % 8) & ((1 << width) - 1);
                    last = last << 8 | u64::from(encoding.decode(bits));
                    ends[last as usize & 0xffff] && pieces.binary_search(&last).is_ok()
                })
        })
    })
}

/// A whole string with a store path.
struct Text {
    /// The bit where it starts.
    at: usize,
    /// The bits of each character: 7 or 8.
    width: usize,
    bytes: Vec<u8>,
}

/// The folder of a split path, and how the name goes on.
const FOLDER: &[u8] = b"/nix";
const IN_FOLDER: &[u8] = b"store/";
/// What nixpkgs puts in place of each character of a hash to remove a
/// reference. No hash has it.
pub(super) const REMOVED: u8 = b'e';

/// Where the hash is in `text`, if that is the name of a split path.
fn split_hash(text: &[u8]) -> Option<Range<usize>> {
    let (hash, rest) = text.strip_prefix(IN_FOLDER)?.split_first_chunk::<32>()?;
    let known = rest.starts_with(b"-") && hash.iter().all(|byte| NIX32.contains(byte));
    known.then_some(IN_FOLDER.len()..IN_FOLDER.len() + hash.len())
}

/// One value in the definition of a kind of record.
#[derive(Clone, Copy)]
enum Field {
    Literal(u64),
    Fixed(usize),
    Variable(usize),
    Six,
}

/// The definition of a kind of record.
struct Shape {
    fields: Vec<Field>,
    last: Last,
}

/// What follows the fields of a record.
enum Last {
    Nothing,
    Array(Field),
    Bytes,
}

type Shapes = Rc<Vec<Rc<Shape>>>;

/// Blocks.
const BLOCK_INFO: u64 = 0;
const MODULE: u64 = 8;
const CONSTANTS: u64 = 11;
const FUNCTION: u64 = 12;
const METADATA: u64 = 15;
/// In an index: the names of modules, and their hashes.
const MODULE_NAMES: u64 = 19;
/// The table with the names of symbols, which their place and length refer to.
const STRING_TABLE: u64 = 23;
/// A copy of the symbols for linkers.
const SYMBOL_TABLE: u64 = 25;
/// A record of a [MODULE]: a SHA-1 of its contents, as numbers of 32 bits.
const HASH: u64 = 17;
/// Records of a [MODULE]: the name of the target, and that of the source file.
/// LLVM derives the identifiers of local symbols from the second when it
/// reads a file. An index in another file can hold those, so only a member
/// of an archive may change.
const TARGET: u64 = 2;
const SOURCE: u64 = 16;
/// The records that start with the place and length of a symbol's name in the table
/// of strings, and where the same for the name of its partition follows: variables,
/// functions, aliases of two kinds and indirect functions. Groups have no partition.
const NAMED: [(u64, usize); 6] = [(7, 16), (8, 19), (9, 10), (14, 11), (18, 8), (12, 0)];
/// How many of their values tell about names.
const NAMED_LEN: usize = 21;
const HASH_LEN: usize = 5;
/// The record of a [STRING_TABLE] or [SYMBOL_TABLE].
const TABLE: u64 = 1;
/// Records of [CONSTANTS].
const INTEGER: u64 = 4;
const WIDE_INTEGER: u64 = 5;
const STRING: u64 = 8;
const C_STRING: u64 = 9;
const DATA: u64 = 22;
/// A record of [METADATA]: the number of strings, where their characters
/// start, and bytes with the lengths and then the characters.
const STRINGS: u64 = 35;

/// The most fields of a definition, and the most definitions for a kind of
/// block, in one block, and of kinds of blocks with any. LLVM has a few dozen.
/// A few bits can use a definition again, so the time is only in proportion to
/// the file with a limit. A definition also takes much more memory than its
/// bits.
const FIELDS: usize = 64;
const SHAPES: usize = 256;
/// The most names of source files with a store path in a file. The table of strings
/// is searched for each, and the name of every symbol is compared with each. Clang
/// writes at most two modules in a file.
const SOURCES: usize = 8;
/// The longest name of a target, if a source file has a store path. Such names
/// have less than 100 characters. One can take 8 times its bytes in the file.
const TARGET_LEN: usize = 256;
/// Modules hold functions, which hold constants and metadata.
const DEPTH: usize = 16;

struct Walk<'a> {
    data: &'a [u8],
    at: usize,
    /// Every four characters of the hashes, sorted, with the number of the hash
    /// and their place in it.
    pieces: Vec<([u8; 4], usize, usize)>,
    /// Whether the first of the pieces with the same text was in numbers.
    seen: Vec<bool>,
    /// The characters of each hash that were in numbers, a bit for each.
    spelled: Vec<u32>,
    /// Definitions for all blocks of a kind.
    shapes: BTreeMap<u64, Shapes>,
    texts: Vec<Text>,
    /// The bytes with the hashes of split paths. Which folder belongs to which
    /// name is only in the records of source files, which the format's
    /// description doesn't give. So the folder must be a string of the same
    /// block, or for a function's block, of the module's.
    names: Vec<Range<usize>>,
    /// Whether the module's block has the folder.
    folder: bool,
    /// The bits of the module's hash.
    hash: Option<Range<usize>>,
    /// Whether the name of a source file may have a store path.
    may_name: bool,
    /// The name of the module's target, up to one character over [TARGET_LEN].
    target: Vec<u8>,
    /// How long that is, and it with the name of the source file after it, for
    /// each module that has a store path in the second.
    sources: Vec<(usize, Vec<u8>)>,
    /// Where those are in the table of strings.
    copies: Vec<Copy>,
    /// The copies that no symbol's name may share a byte with.
    apart: Vec<Copy>,
}

/// The name of a source file in the table of strings, from its start.
#[derive(Clone, Eq, PartialEq)]
struct Copy {
    /// How long the name of the target before it is.
    target: usize,
    name: Range<usize>,
}

impl<'a> Walk<'a> {
    /// Read a whole file, and sort the strings with a store path by position.
    /// `None` for a file that isn't understood to its end, has several hashes
    /// of its modules or those of other modules, or has a part of one of
    /// `hashes` in numbers. The names of source files only count if they `may_name`
    /// a store path.
    fn read(data: &'a [u8], hashes: &[[u8; 32]], may_name: bool) -> Option<Self> {
        data.starts_with(MAGIC).then_some(())?;
        let mut pieces: Vec<_> = hashes
            .iter()
            .enumerate()
            .flat_map(|(hash, text)| {
                let pieces = text.windows(4).enumerate();
                pieces.map(move |(at, piece)| (piece.try_into().unwrap(), hash, at))
            })
            .collect();
        pieces.sort_unstable();
        let mut walk = Self::pass(data, pieces, hashes.len(), may_name, Vec::new())?;
        // The names of symbols come before and after, and can be many. So look at
        // them once it is known which bytes change.
        if !walk.copies.is_empty() {
            let copies = std::mem::take(&mut walk.copies);
            Self::pass(data, Vec::new(), 0, may_name, copies)?;
        }
        walk.texts.sort_unstable_by_key(|text| text.at);
        Some(walk)
    }

    /// Read a file from its start to its end.
    fn pass(
        data: &'a [u8],
        pieces: Vec<([u8; 4], usize, usize)>,
        hashes: usize,
        may_name: bool,
        apart: Vec<Copy>,
    ) -> Option<Self> {
        let mut walk = Self {
            data,
            at: 32,
            seen: vec![false; pieces.len()],
            spelled: vec![0; hashes],
            pieces,
            shapes: BTreeMap::new(),
            texts: Vec::new(),
            names: Vec::new(),
            folder: false,
            hash: None,
            may_name,
            target: Vec::new(),
            sources: Vec::new(),
            copies: Vec::new(),
            apart,
        };
        while walk.at < data.len() * 8 {
            // Outside of blocks, codes have two bits.
            (walk.fixed(2)? == 1).then_some(())?;
            walk.block(&mut Vec::new(), data.len() * 8)?;
            // Each module has its own.
            walk.shapes.clear();
            walk.folder = false;
            walk.target.clear();
        }
        Some(walk)
    }

    fn fixed(&mut self, width: usize) -> Option<u64> {
        let value = read(self.data, self.at, width)?;
        self.at += width;
        Some(value)
    }

    fn variable(&mut self, width: usize) -> Option<u64> {
        let more = 1 << (width - 1);
        let (mut value, mut shift) = (0_u64, 0);
        loop {
            let group = self.fixed(width)?;
            let bits = group & (more - 1);
            (shift < 64 && bits << shift >> shift == bits).then_some(())?;
            value |= bits << shift;
            if group & more == 0 {
                return Some(value);
            }
            shift += width - 1;
        }
    }

    fn size(&mut self, width: usize) -> Option<usize> {
        self.variable(width)?.try_into().ok()
    }

    /// Go on at the next four bytes. What is skipped must be zero.
    fn align(&mut self) -> Option<()> {
        let skipped = self.at.next_multiple_of(32) - self.at;
        (self.fixed(skipped)? == 0).then_some(())
    }

    fn value(&mut self, field: Field) -> Option<u64> {
        match field {
            Field::Literal(value) => Some(value),
            Field::Fixed(width) => self.fixed(width),
            Field::Variable(width) => self.variable(width),
            Field::Six => self
                .fixed(6)
                .map(|bits| Encoding::Six.decode(bits as u32).into()),
        }
    }

    /// Read a definition.
    fn shape(&mut self) -> Option<Rc<Shape>> {
        let count = self.size(5).filter(|count| *count <= FIELDS)?;
        let mut fields = Vec::new();
        let mut last = Last::Nothing;
        let mut i = 0;
        while i < count {
            match self.field()? {
                Ok(field) => fields.push(field),
                Err(3) => {
                    // The kind of its elements is the last field.
                    (i + 2 == count).then_some(())?;
                    let Ok(element) = self.field()? else {
                        return None;
                    };
                    // Without any bits, a few bytes could stand for any
                    // number of elements.
                    (!matches!(element, Field::Literal(_) | Field::Fixed(0))).then_some(())?;
                    last = Last::Array(element);
                    i += 1;
                }
                Err(5) => {
                    (i + 1 == count).then_some(())?;
                    last = Last::Bytes;
                }
                Err(_) => return None,
            }
            i += 1;
        }
        Some(Rc::new(Shape { fields, last }))
    }

    /// A field, or the code of an array or bytes.
    fn field(&mut self) -> Option<Result<Field, u64>> {
        if self.fixed(1)? == 1 {
            return self.variable(8).map(|value| Ok(Field::Literal(value)));
        }
        Some(Ok(match self.fixed(3)? {
            1 => Field::Fixed(self.size(5).filter(|width| *width <= 64)?),
            2 => Field::Variable(self.size(5).filter(|width| (2..=32).contains(width))?),
            4 => Field::Six,
            code => return Some(Err(code)),
        }))
    }

    /// Read a block in `parents`, after the code that starts it.
    fn block(&mut self, parents: &mut Vec<u64>, limit: usize) -> Option<()> {
        (parents.len() < DEPTH).then_some(())?;
        let id = self.variable(8)?;
        (id != MODULE_NAMES && (id != MODULE || parents.is_empty())).then_some(())?;
        let width = self.size(4).filter(|width| (2..=32).contains(width))?;
        self.align()?;
        let words = usize::try_from(self.fixed(32)?).ok()?;
        let end = self.at.checked_add(words.checked_mul(32)?)?;
        (end <= limit).then_some(())?;
        parents.push(id);
        let shared = self.shapes.get(&id).cloned().unwrap_or_default();
        let mut own = Vec::new();
        // The kind of block that a block of definitions is about.
        let mut about = None;
        loop {
            (self.at < end).then_some(())?;
            match self.fixed(width)? {
                0 => {
                    self.align()?;
                    break;
                }
                1 => self.block(parents, end)?,
                2 => {
                    let shape = self.shape()?;
                    if id == BLOCK_INFO {
                        (self.shapes.len() <= SHAPES).then_some(())?;
                        let shapes = self.shapes.entry(about?).or_default();
                        (shapes.len() < SHAPES).then_some(())?;
                        Rc::make_mut(shapes).push(shape);
                    } else {
                        (own.len() < SHAPES).then_some(())?;
                        own.push(shape);
                    }
                }
                3 => {
                    let code = self.variable(6)?;
                    let count = self.size(6)?;
                    if id == BLOCK_INFO && code == 1 {
                        (count > 0).then_some(())?;
                        about = Some(self.variable(6)?);
                        self.skip(count - 1, Field::Variable(6))?;
                    } else {
                        self.record(parents, code, &[], count, Field::Variable(6))?;
                    }
                }
                code => {
                    let i = usize::try_from(code - 4).ok()?;
                    let shape = shared.get(i).or_else(|| own.get(i - shared.len()))?;
                    let shape = Rc::clone(shape);
                    self.shaped(parents, &shape)?;
                }
            }
        }
        parents.pop();
        (self.at == end).then_some(())
    }

    fn skip(&mut self, count: usize, field: Field) -> Option<()> {
        (0..count).try_for_each(|_| self.value(field).map(drop))
    }

    /// Read a record with a definition.
    fn shaped(&mut self, block: &[u64], shape: &Shape) -> Option<()> {
        // Its code is the first value.
        let (code, fields) = shape.fields.split_first()?;
        let code = self.value(*code)?;
        let values: Vec<_> = fields
            .iter()
            .map(|field| self.value(*field))
            .collect::<Option<_>>()?;
        match shape.last {
            Last::Nothing => self.record(block, code, &values, 0, Field::Six),
            Last::Array(element) => {
                let count = self.size(6)?;
                self.record(block, code, &values, count, element)
            }
            Last::Bytes => {
                (block != [MODULE] || code != HASH).then_some(())?;
                self.names_are_apart(block, code, &values)?;
                let len = self.size(6)?;
                self.align()?;
                let start = self.at / 8;
                let end = start.checked_add(len)?;
                (end <= self.data.len()).then_some(())?;
                self.at = end * 8;
                self.align()?;
                if block.last() == Some(&METADATA) && code == STRINGS {
                    let &[count, offset] = values.as_slice() else {
                        return None;
                    };
                    self.strings(block, start..end, count, offset)?;
                }
                if block == [STRING_TABLE] && code == TABLE {
                    self.source_copies(start..end);
                }
                if block == [SYMBOL_TABLE] && !self.apart.is_empty() {
                    self.symbols_are_apart(&self.data[start..end])?;
                }
                Some(())
            }
        }
    }

    /// Whether `block` is one of a module, or of a function in one.
    fn is_known(block: &[u64]) -> bool {
        matches!(block, [MODULE, _] | [MODULE, FUNCTION, _])
    }

    /// Read a record's `count` last values, each a `field`, after `values`.
    fn record(
        &mut self,
        block: &[u64],
        code: u64,
        values: &[u64],
        count: usize,
        field: Field,
    ) -> Option<()> {
        if block == [MODULE] && code == HASH {
            // As LLVM writes it: once, without a definition.
            let known = values.is_empty() && count == HASH_LEN && self.hash.is_none();
            (known && matches!(field, Field::Variable(6))).then_some(())?;
            let start = self.at;
            for _ in 0..count {
                u32::try_from(self.value(field)?).ok()?;
            }
            self.hash = Some(start..self.at);
            return Some(());
        }
        if block == [MODULE] && code == TARGET && values.is_empty() {
            self.target.clear();
            for _ in 0..count {
                let byte = self.value(field)?.try_into();
                if self.target.len() <= TARGET_LEN {
                    self.target.push(byte.unwrap_or_default());
                }
            }
            return Some(());
        }
        if block == [MODULE] && !self.apart.is_empty() {
            let more = count.min(NAMED_LEN.saturating_sub(values.len()));
            let mut first = values.to_vec();
            for _ in 0..more {
                first.push(self.value(field)?);
            }
            self.names_are_apart(block, code, &first)?;
            return self.skip(count - more, field);
        }
        if let Field::Fixed(width @ (7 | 8)) = field
            && self.may_name
            && block == [MODULE]
            && code == SOURCE
            && values.is_empty()
        {
            let at = self.at;
            let name = self.characters(count, width)?;
            if next_reference(&name, 0).is_some() {
                // Those before the last table are in `copies`.
                let count = self.sources.len() + self.copies.len();
                (count < SOURCES && self.target.len() <= TARGET_LEN).then_some(())?;
                let source = [&self.target[..], &name].concat();
                self.sources.push((self.target.len(), source));
            }
            self.keep(at, width, name);
            return Some(());
        }
        if block.last() != Some(&CONSTANTS) {
            return self.skip(count, field);
        }
        match (code, field) {
            (STRING | C_STRING, Field::Fixed(width @ (7 | 8)))
                if values.is_empty() && Self::is_known(block) =>
            {
                let at = self.at;
                let bytes = self.characters(count, width)?;
                self.keep(at, width, bytes);
                Some(())
            }
            (INTEGER | WIDE_INTEGER | DATA, _) => {
                let mut last = [[0; 2]; 4];
                let mut check = |walk: &mut Self, value| {
                    (!walk.spells_piece(code == DATA, value, &mut last)).then_some(())
                };
                for value in values {
                    check(self, *value)?;
                }
                for _ in 0..count {
                    let value = self.value(field)?;
                    check(self, value)?;
                }
                Some(())
            }
            _ => self.skip(count, field),
        }
    }

    /// The next `count` characters of up to eight bits.
    fn characters(&mut self, count: usize, width: usize) -> Option<Vec<u8>> {
        // Checked before anything of this size is allocated.
        let len = count.checked_mul(width)?;
        (len <= self.data.len() * 8 - self.at).then_some(())?;
        let mut bytes = Vec::with_capacity(count);
        for _ in 0..count {
            bytes.push(self.fixed(width)? as u8);
        }
        Some(bytes)
    }

    /// Keep the copies of the names of source files in the table of strings at the
    /// bytes `range`.
    fn source_copies(&mut self, range: Range<usize>) {
        for (target, source) in std::mem::take(&mut self.sources) {
            let copies: Vec<_> = memmem::find_iter(&self.data[range.clone()], &source).collect();
            // LLVM writes each once.
            if let [at] = copies[..]
                && target > 0
            {
                let name = at + target..at + source.len();
                self.keep((range.start + name.start) * 8, 8, source[target..].to_vec());
                self.copies.push(Copy { target, name });
            }
        }
    }

    /// Check that text in the table of strings, with its place and length, shares no
    /// byte with a name of a source file that changes.
    fn is_apart(&self, [start, len]: [u64; 2]) -> Option<()> {
        let end = start.saturating_add(len);
        let shares =
            |copy: &Copy| len > 0 && start < copy.name.end as u64 && (copy.name.start as u64) < end;
        (!self.apart.iter().any(shares)).then_some(())
    }

    /// The same for the names in the first `values` of a record of a module.
    fn names_are_apart(&self, block: &[u64], code: u64, values: &[u64]) -> Option<()> {
        let named = NAMED.iter().find(|(named, _)| *named == code);
        let Some((_, partition)) = named.filter(|_| block == [MODULE]) else {
            return Some(());
        };
        [0, *partition]
            .iter()
            .try_for_each(|at| match values.get(*at..at + 2) {
                Some(&[start, len]) => self.is_apart([start, len]),
                _ => Some(()),
            })
    }

    /// The same for all texts that the table of symbols refers to, except for the
    /// name of the source file itself. The table is numbers of 32 bits: a version,
    /// then the place and length of each text, or the place and number of entries
    /// of each list. One that doesn't name the source file where it is has
    /// another layout.
    fn symbols_are_apart(&self, table: &[u8]) -> Option<()> {
        const HEADER: usize = 76;
        let pair = |at: usize| {
            let bytes = table.get(at..at.checked_add(8)?)?;
            let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
            Some([word(0), word(4)])
        };
        let text = |at: usize| self.is_apart(pair(at)?.map(u64::from));
        let [modules, _] = pair(12)?;
        let ([target, target_len], [source, source_len]) = (pair(44)?, pair(52)?);
        let named = Copy {
            target: target_len as usize,
            name: source as usize..(source as usize).checked_add(source_len as usize)?,
        };
        (modules as usize == HEADER
            && target.checked_add(target_len)? == source
            && self.apart.contains(&named))
        .then_some(())?;
        // Who wrote it, the target, and options for the linker.
        text(4)?;
        text(44)?;
        text(60)?;
        // Groups, symbols with two names, symbols with two texts after two numbers,
        // and libraries: the size of an entry, and where its texts are.
        for (list, size, texts) in [
            (20, 12, &[0][..]),
            (28, 24, &[0, 8]),
            (36, 24, &[8, 16]),
            (68, 8, &[0]),
        ] {
            let [start, count] = pair(list)?.map(|n| n as usize);
            let end = count.checked_mul(size)?.checked_add(start)?;
            (end <= table.len()).then_some(())?;
            for entry in (start..end).step_by(size) {
                texts.iter().try_for_each(|at| text(entry + at))?;
            }
        }
        Some(())
    }

    fn keep(&mut self, at: usize, width: usize, bytes: Vec<u8>) {
        if next_reference(&bytes, 0).is_some() {
            self.texts.push(Text { at, width, bytes });
        }
    }

    /// Whether the numbers of the file up to `value` hold a part of a hash, in
    /// each way to read them as text: [PIECE] characters in a row, or [APART]
    /// in several places. `last` has the four characters before.
    fn spells_piece(&mut self, array: bool, value: u64, last: &mut [[u32; 2]; 4]) -> bool {
        // The numbers of an array have one to eight bytes. Others have eight,
        // with the sign in the lowest bit.
        let texts = match array {
            true => [(value, 1), (value, 2), (value, 4), (value, 8)],
            false => {
                let plain = value >> 1;
                [(plain, 8), (plain.wrapping_neg(), 8), (0, 0), (0, 0)]
            }
        };
        texts.iter().zip(last).any(|((value, size), last)| {
            // A comparison of strings can load them with the highest byte first.
            let bytes = &value.to_le_bytes()[..*size];
            bytes.iter().zip(bytes.iter().rev()).any(|(little, big)| {
                [little, big]
                    .into_iter()
                    .zip(&mut *last)
                    .any(|(byte, last)| {
                        *last = *last << 8 | u32::from(*byte);
                        self.spell(last.to_be_bytes())
                    })
            })
        })
    }

    /// Whether a part of a hash was in numbers, now with `text`.
    fn spell(&mut self, text: [u8; 4]) -> bool {
        let first = self.pieces.partition_point(|(piece, ..)| *piece < text);
        let same = self.pieces[first..].iter();
        let mut same = same.take_while(|(piece, ..)| *piece == text).peekable();
        // Each piece only once, so that many of the same don't take long.
        if same.peek().is_none() || std::mem::replace(&mut self.seen[first], true) {
            return false;
        }
        same.any(|(_, hash, at)| {
            let spelled = &mut self.spelled[*hash];
            *spelled |= 0b1111 << at;
            let in_a_row = (1..PIECE).fold(*spelled, |rest, i| rest & *spelled >> i);
            in_a_row != 0 || spelled.count_ones() >= APART
        })
    }

    /// Read the strings of debug information in the bytes `range`.
    fn strings(
        &mut self,
        block: &[u64],
        range: Range<usize>,
        count: u64,
        offset: u64,
    ) -> Option<()> {
        let start = range.start.checked_add(usize::try_from(offset).ok()?)?;
        (Self::is_known(block) && start <= range.end).then_some(())?;
        let after = std::mem::replace(&mut self.at, range.start * 8);
        let mut text = start;
        let (mut names, mut folder) = (Vec::new(), self.folder);
        for _ in 0..count {
            let len = self.size(6)?;
            (self.at <= start * 8).then_some(())?;
            let end = text.checked_add(len).filter(|end| *end <= range.end)?;
            let bytes = &self.data[text..end];
            if next_reference(bytes, 0).is_some() {
                self.keep(text * 8, 8, bytes.to_vec());
            }
            names.extend(split_hash(bytes).map(|hash| text + hash.start..text + hash.end));
            folder |= bytes == FOLDER;
            text = end;
        }
        if folder {
            self.names.append(&mut names);
            self.folder |= block == [MODULE, METADATA];
        }
        self.at = after;
        (text == range.end).then_some(())
    }
}
