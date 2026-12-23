// GNU Info files, as the Texinfo manual's "Info Format Specification"
// describes them. They are text, except that two directives have NUL bytes:
//
//     ^@^H[image src="<file>" (text="<text>")? (alt="<text>")? ^@^H]
//     ^@^H[index^@^H]
//
// where a quoted string has `\"` and `\\` for a quote and a backslash, and
// any whitespace separates the parts. The tag table of a file, and the
// indirect table of one split into several, hold byte offsets, which an
// equal-width rewrite keeps.

use memchr::memmem;

const OPEN: &[u8] = b"\0\x08[";
const CLOSE: &[u8] = b"\0\x08]";

/// Whether `bytes` is an Info file in UTF-8 whose only NULs are those of
/// complete directives.
pub(super) fn is_info(bytes: &[u8]) -> bool {
    let line = memchr::memchr(b'\n', bytes).map_or(bytes, |end| &bytes[..end]);
    if !line.starts_with(b"This is ")
        || memmem::find(line, b", produced by ").is_none()
        || memmem::find(bytes, b"\n\x1f\nFile: ").is_none()
        || std::str::from_utf8(bytes).is_err()
    {
        return false;
    }
    let mut rest = bytes;
    while let Some(at) = memchr::memchr(0, rest) {
        let Some(after) = directive(&rest[at..]) else {
            return false;
        };
        rest = after;
    }
    true
}

/// What follows the directive that `bytes` starts with.
fn directive(bytes: &[u8]) -> Option<&[u8]> {
    let bytes = bytes.strip_prefix(OPEN)?;
    if let Some(rest) = bytes.strip_prefix(b"index") {
        return rest.strip_prefix(CLOSE);
    }
    let mut rest = bytes.strip_prefix(b"image")?;
    loop {
        let next = rest.trim_ascii_start();
        if let Some(after) = next.strip_prefix(CLOSE) {
            return Some(after);
        }
        if next.len() == rest.len() {
            return None;
        }
        let value = [&b"src=\""[..], b"text=\"", b"alt=\""]
            .iter()
            .find_map(|name| next.strip_prefix(*name))?;
        rest = quoted(value)?;
    }
}

/// What follows the string that starts after its opening quote.
fn quoted(mut bytes: &[u8]) -> Option<&[u8]> {
    loop {
        match bytes {
            [b'"', rest @ ..] => return Some(rest),
            [b'\\', b'"' | b'\\', rest @ ..] => bytes = rest,
            [0 | b'\\', ..] | [] => return None,
            [_, rest @ ..] => bytes = rest,
        }
    }
}
