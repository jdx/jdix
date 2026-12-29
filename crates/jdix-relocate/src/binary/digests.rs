//! Digests of files that other files have as text, such as in a lock file or a
//! list of checksums. A file that has one there can't change, as the digest
//! would be wrong then.
//!
//! These are MD5, SHA-1, SHA-256 and SHA-512, in hexadecimal digits or in
//! base64. A digest as bytes, or of another kind, isn't found.

use data_encoding::{BASE64_NOPAD, HEXLOWER};
use md5::Md5;
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use std::collections::HashSet;

/// How long they are as text, without padding.
const HEX: [usize; 4] = [32, 40, 64, 128];
const BASE64: [usize; 4] = [22, 27, 43, 86];

#[derive(Default)]
pub(super) struct Digests {
    /// What is as long as one.
    words: HashSet<Box<[u8]>>,
    /// The files that change, with the digests of their old contents.
    changed: Vec<(String, Vec<String>)>,
}

impl Digests {
    /// Note what could be a digest in `contents`.
    pub(super) fn read(&mut self, contents: &[u8]) {
        let is_word = |byte: &u8| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/');
        for word in contents.split(|byte| !is_word(byte)) {
            // A digest in hexadecimal digits can also be a part of a path.
            for part in word.split(|byte| matches!(byte, b'+' | b'/')) {
                if HEX.contains(&part.len()) && part.iter().all(u8::is_ascii_hexdigit) {
                    self.words.insert(part.to_ascii_lowercase().into());
                }
            }
            if BASE64.contains(&word.len()) {
                self.words.insert(word.into());
            }
        }
    }

    /// Note that the file `name` with the old `contents` changes.
    pub(super) fn change(&mut self, name: &str, contents: &[u8]) {
        let digests = [
            Md5::digest(contents).to_vec(),
            Sha1::digest(contents).to_vec(),
            Sha256::digest(contents).to_vec(),
            Sha512::digest(contents).to_vec(),
        ];
        let texts = |digest: &Vec<u8>| [HEXLOWER.encode(digest), BASE64_NOPAD.encode(digest)];
        let digests = digests.iter().flat_map(texts).collect();
        self.changed.push((name.into(), digests));
    }

    /// A file that changes and has its digest anywhere.
    pub(super) fn stale(&self) -> Option<&str> {
        let is_known = |digest: &String| self.words.contains(digest.as_bytes());
        let (name, _) = (self.changed.iter()).find(|(_, digests)| digests.iter().any(is_known))?;
        Some(name)
    }
}
