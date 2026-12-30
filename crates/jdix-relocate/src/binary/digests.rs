//! Digests of files that other files have as text, such as in a lock file or a
//! list of checksums. A file that has one there can't change, as the digest
//! would be wrong then.
//!
//! These are MD5, SHA-1, SHA-256, SHA-384 and SHA-512, in hexadecimal digits or
//! in either alphabet of base64. A digest as bytes, or of another kind, isn't
//! found.

use data_encoding::{BASE64_NOPAD, BASE64URL_NOPAD, HEXLOWER};
use md5::Md5;
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha384, Sha512};
use std::collections::HashMap;

/// How much of a digest's text to look for. Other text doesn't have it by
/// chance, and a digest that was shortened to this would be wrong, too.
const START: usize = 16;
/// Sets the bit that differs between `A` and `a`, and leaves digits as they are.
const LOWER: u128 = u128::from_ne_bytes([0x20; START]);
/// No program has as many files that change. More would take much memory.
const MOST: usize = 1 << 16;

/// The digests of the old contents of files that change.
#[derive(Default)]
pub(crate) struct Digests {
    files: Vec<String>,
    /// The starts of their texts, with the file.
    starts: HashMap<u128, usize>,
}

impl Digests {
    /// Note that the file `name` with the old `contents` changes. Returns
    /// whether there is room for it.
    pub(crate) fn change(&mut self, name: &str, contents: &[u8]) -> bool {
        if self.files.len() == MOST {
            return false;
        }
        let digests = [
            Md5::digest(contents).to_vec(),
            Sha1::digest(contents).to_vec(),
            Sha256::digest(contents).to_vec(),
            Sha384::digest(contents).to_vec(),
            Sha512::digest(contents).to_vec(),
        ];
        for digest in &digests {
            for encoding in [HEXLOWER, BASE64_NOPAD, BASE64URL_NOPAD] {
                let text = encoding.encode(digest);
                let start = text.as_bytes().first_chunk().expect("a longer digest");
                self.starts
                    .insert(u128::from_le_bytes(*start), self.files.len());
            }
        }
        self.files.push(name.into());
        true
    }

    pub(crate) fn search(&self) -> Search<'_> {
        let bits = (self.starts.len() * 16).next_power_of_two().max(1 << 16);
        let mut search = Search {
            digests: self,
            filter: vec![0; bits / 64],
            shift: 64 - bits.ilog2(),
        };
        for &start in self.starts.keys() {
            let (at, bit) = search.slot(start);
            search.filter[at] |= bit;
        }
        search
    }
}

/// Finds all starts at once, in one pass over the bytes.
pub(crate) struct Search<'a> {
    digests: &'a Digests,
    /// A bit for the hash of the first half of each start. Most places in a
    /// file are ruled out by it.
    filter: Vec<u64>,
    shift: u32,
}

impl<'a> Search<'a> {
    fn slot(&self, start: u128) -> (usize, u64) {
        let hash = (start as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> self.shift;
        ((hash / 64) as usize, 1 << (hash % 64))
    }

    /// A file that changes and has its digest in `bytes`.
    pub(crate) fn find(&self, bytes: &[u8]) -> Option<&'a str> {
        for window in bytes.windows(START) {
            let text = u128::from_le_bytes(*window.first_chunk()?);
            // Base64 as it is, and hexadecimal digits in lower case.
            for text in [text, text | LOWER] {
                let (at, bit) = self.slot(text);
                if self.filter[at] & bit != 0
                    && let Some(&file) = self.digests.starts.get(&text)
                {
                    return Some(&self.digests.files[file]);
                }
            }
        }
        None
    }
}
