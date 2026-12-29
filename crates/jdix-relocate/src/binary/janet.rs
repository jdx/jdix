//! The image in Janet's static library: its core library as `marshal` writes
//! it, which C code holds as one large array of bytes. `janet` reads it once at
//! the start.
//! A string in it is the byte 206, its length and its bytes. A length up to 127
//! takes one byte, one up to 8191 two, of which the first starts with the bits
//! 100. A path of the same width keeps that valid. Nothing in an image is a
//! checksum or hash of a string, as Janet builds its tables again when it reads
//! one. This comes from what `marshal` of Janet 1.41.2 writes.

use super::archive::is_text;
use crate::paths::next_reference;
use std::ops::Range;

/// The name of the array.
pub(super) const ARRAY: &[u8] = b"janet_core_image_bytes";
/// The name of the number of its bytes, in a word of eight bytes.
pub(super) const SIZE: &[u8] = b"janet_core_image_size";
const STRING: u8 = 206;

/// The strings of an image that start with a store reference. `None` if
/// there is one anywhere else, or more than `most` strings.
pub(super) fn strings(image: &[u8], most: usize) -> Option<Vec<Range<usize>>> {
    let mut strings = Vec::new();
    let mut from = 0;
    while let Some(reference) = next_reference(image, from) {
        let start = reference.start;
        let len = match image[..start] {
            [.., STRING, len @ ..=0x7f] => usize::from(len),
            [.., STRING, high @ 0x80..=0x9f, low] => {
                usize::from(high & 0x1f) << 8 | usize::from(low)
            }
            _ => return None,
        };
        let end = start.checked_add(len)?;
        (reference.end <= end && is_text(image.get(start..end)?) && strings.len() < most)
            .then_some(())?;
        strings.push(start..end);
        from = end;
    }
    Some(strings)
}
