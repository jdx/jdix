//! pkt-line framing from Git's published protocol documentation
//! (gitprotocol-common and gitprotocol-v2).

use super::invalid;
use jdix_core::redact;
use std::io;

/// The largest pkt-line, including its four-byte length.
const MAX_PKT: usize = 65520;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Packet<'a> {
    Flush,
    Delim,
    End,
    Data(&'a [u8]),
}

pub(super) struct Reader<'a> {
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    pub(super) fn new(bytes: &'a [u8]) -> Self {
        Self { rest: bytes }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.rest.is_empty()
    }

    /// The next packet. Running out of input is an error.
    pub(super) fn next(&mut self) -> io::Result<Packet<'a>> {
        let Some((head, rest)) = self.rest.split_first_chunk::<4>() else {
            return Err(invalid("truncated git pkt-line"));
        };
        let len = std::str::from_utf8(head)
            .ok()
            .filter(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
            .and_then(|hex| usize::from_str_radix(hex, 16).ok())
            .ok_or_else(|| invalid("invalid git pkt-line length"))?;
        let packet = match len {
            0 => Packet::Flush,
            1 => Packet::Delim,
            2 => Packet::End,
            3 => return Err(invalid("invalid git pkt-line length")),
            _ if len > MAX_PKT => return Err(invalid("git pkt-line is too long")),
            _ => {
                let Some((data, rest)) = rest.split_at_checked(len - 4) else {
                    return Err(invalid("truncated git pkt-line"));
                };
                self.rest = rest;
                return Ok(Packet::Data(data));
            }
        };
        self.rest = rest;
        Ok(packet)
    }

    /// The next text line without its newline. An `ERR` packet fails.
    pub(super) fn line(&mut self) -> io::Result<Option<&'a [u8]>> {
        match self.next()? {
            Packet::Data(data) => text(data).map(Some),
            _ => Ok(None),
        }
    }
}

/// Strip one trailing newline and turn an `ERR` packet into an error.
pub(super) fn text(data: &[u8]) -> io::Result<&[u8]> {
    let line = data.strip_suffix(b"\n").unwrap_or(data);
    if let Some(message) = line.strip_prefix(b"ERR ") {
        return Err(server_error(message));
    }
    Ok(line)
}

/// An error reported by the server, reduced to printable ASCII. Its kind is
/// [io::ErrorKind::Other], which the fetch uses to retry a refused filter.
pub(super) fn server_error(message: &[u8]) -> io::Error {
    let message: String = message
        .iter()
        .map(|&b| {
            if b.is_ascii_graphic() || b == b' ' {
                b as char
            } else {
                '?'
            }
        })
        .collect();
    // Cut only afterwards: half a URL doesn't tell what is a secret in it.
    let message: String = redact::text(&message).chars().take(256).collect();
    io::Error::other(ServerError(format!("git server error: {}", message.trim())))
}

/// Tells a refusal by the server from data that is malformed.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct ServerError(String);

pub(super) fn is_server_error(err: &io::Error) -> bool {
    err.get_ref().is_some_and(|err| err.is::<ServerError>())
}

/// Name the submodule in an error its server reported.
pub(super) fn in_submodule(err: io::Error, url: &str) -> io::Error {
    if is_server_error(&err) {
        io::Error::other(ServerError(format!("{err} (submodule {url})")))
    } else {
        err
    }
}

pub(super) fn write_line(out: &mut Vec<u8>, line: &str) {
    // Every request line is far shorter than MAX_PKT.
    out.extend_from_slice(format!("{:04x}", line.len() + 5).as_bytes());
    out.extend_from_slice(line.as_bytes());
    out.push(b'\n');
}

pub(super) fn write_delim(out: &mut Vec<u8>) {
    out.extend_from_slice(b"0001");
}

pub(super) fn write_flush(out: &mut Vec<u8>) {
    out.extend_from_slice(b"0000");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_server_error_is_cut_without_half_a_secret() {
        for start in 200..256 {
            let filler = "x".repeat(start);
            let text = format!("{filler} https://user:SECRET@h.example/r.git {filler}");
            let shown = server_error(text.as_bytes()).to_string();
            assert!(!shown.contains("user"), "{shown}");
            assert!(shown.len() <= "git server error: ".len() + 256, "{shown}");
        }
    }

    #[test]
    fn frames_and_parses_lines() {
        let mut out = Vec::new();
        write_line(&mut out, "command=fetch");
        write_delim(&mut out);
        write_flush(&mut out);
        assert_eq!(out, b"0012command=fetch\n00010000");
        let mut reader = Reader::new(&out);
        assert_eq!(reader.line().unwrap(), Some(&b"command=fetch"[..]));
        assert_eq!(reader.next().unwrap(), Packet::Delim);
        assert_eq!(reader.next().unwrap(), Packet::Flush);
        assert!(reader.is_empty());
        assert!(reader.next().is_err());
    }

    #[test]
    fn rejects_malformed_packets() {
        for bytes in [&b"0003"[..], b"00zz", b"0010short", b"fff1", b"00"] {
            assert!(Reader::new(bytes).next().is_err(), "{bytes:?}");
        }
        let err = Reader::new(b"000eERR nope\x07\n").line().unwrap_err();
        assert_eq!(err.to_string(), "git server error: nope?");
        assert!(is_server_error(&err));
        let err = in_submodule(err, "https://example.com/sub");
        assert!(is_server_error(&err));
        assert_eq!(
            err.to_string(),
            "git server error: nope? (submodule https://example.com/sub)"
        );
        let err = in_submodule(invalid("truncated git pkt-line"), "https://example.com/sub");
        assert!(!is_server_error(&err));
        assert_eq!(err.to_string(), "truncated git pkt-line");
    }
}
