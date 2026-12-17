use std::iter::Peekable;
use std::str::Bytes;

// Only ASCII bytes occur in the pattern. Negation complements the result
// for every input byte, including bytes above 127.
#[derive(Clone, Default)]
pub(super) struct Class {
    mask: u128,
    negated: bool,
}

impl Class {
    pub(super) const ANY: Self = Self {
        mask: 0,
        negated: true,
    };

    pub(super) fn literal(byte: u8) -> Self {
        Self {
            mask: 1 << byte,
            negated: false,
        }
    }

    pub(super) fn contains(&self, byte: u8) -> bool {
        self.negated != (byte.is_ascii() && self.mask & (1 << byte) != 0)
    }

    // The opening bracket was consumed by the caller. Refuse collating
    // symbols, equivalence classes and backslashes rather than interpreting
    // them as escapes from a different regex dialect.
    pub(super) fn parse(bytes: &mut Peekable<Bytes<'_>>) -> Option<Self> {
        let mut class = Self {
            negated: bytes.next_if_eq(&b'^').is_some(),
            mask: 0,
        };
        loop {
            let first = bytes.next()?;
            match first {
                b']' if class.mask != 0 => return Some(class),
                b'[' if bytes.peek() == Some(&b':') => {
                    class.mask |= named(bytes)?;
                    continue;
                }
                b'[' if matches!(bytes.peek(), Some(b'.' | b'=')) => return None,
                b'\\' => return None,
                b'-' if class.mask != 0 && bytes.peek() != Some(&b']') => return None,
                _ => {}
            }
            let last = if bytes.next_if_eq(&b'-').is_some() {
                match bytes.next()? {
                    // A trailing dash joins the class as a literal.
                    b']' => {
                        class.mask |= (1 << first) | (1 << b'-');
                        return Some(class);
                    }
                    b'[' if matches!(bytes.peek(), Some(b':' | b'.' | b'=')) => return None,
                    b'\\' => return None,
                    end if end >= first => end,
                    _ => return None,
                }
            } else {
                first
            };
            for byte in first..=last {
                class.mask |= 1 << byte;
            }
        }
    }
}

fn named(bytes: &mut Peekable<Bytes<'_>>) -> Option<u128> {
    bytes.next_if_eq(&b':')?;
    let name: Vec<_> = bytes.by_ref().take_while(|&b| b != b':').collect();
    bytes.next_if_eq(&b']')?;
    let accept: fn(&u8) -> bool = match name.as_slice() {
        b"alnum" => u8::is_ascii_alphanumeric,
        b"alpha" => u8::is_ascii_alphabetic,
        b"blank" => |b| matches!(b, b' ' | b'\t'),
        b"cntrl" => u8::is_ascii_control,
        b"digit" => u8::is_ascii_digit,
        b"graph" => u8::is_ascii_graphic,
        b"lower" => u8::is_ascii_lowercase,
        b"print" => |b| b.is_ascii_graphic() || *b == b' ',
        b"punct" => u8::is_ascii_punctuation,
        b"space" => |b| b.is_ascii_whitespace() || *b == 0x0b,
        b"upper" => u8::is_ascii_uppercase,
        b"xdigit" => u8::is_ascii_hexdigit,
        _ => return None,
    };
    Some((0..=127).filter(accept).fold(0, |mask, b| mask | (1 << b)))
}
