//! Marks an I/O error whose kind doesn't say that something could not be had: a server
//! or network failed, or a file is not there. Nothing was received that was wrong.
use std::fmt;
use std::io;

#[derive(Debug)]
struct Unavailable(String);

impl fmt::Display for Unavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unavailable {}

/// An error with this message, for which [is_unavailable] is true.
pub fn error(kind: io::ErrorKind, message: impl Into<String>) -> io::Error {
    io::Error::new(kind, Unavailable(message.into()))
}

/// `error` with another kind and message, but still unavailable if it was.
pub fn reworded(error: &io::Error, kind: io::ErrorKind, message: String) -> io::Error {
    match is_unavailable(error) {
        true => self::error(kind, message),
        false => io::Error::new(kind, message),
    }
}

/// Whether [error] made it, or the network failed by its kind. Any other error can also
/// be about wrong data.
pub fn is_unavailable(error: &io::Error) -> bool {
    use io::ErrorKind::*;
    let network = matches!(
        error.kind(),
        TimedOut
            | ConnectionRefused
            | ConnectionReset
            | ConnectionAborted
            | NotConnected
            | HostUnreachable
            | NetworkUnreachable
            | NetworkDown
    );
    network
        || error
            .get_ref()
            .is_some_and(|inner| inner.is::<Unavailable>())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_marked_error_or_a_network_error_is_unavailable() {
        let marked = error(io::ErrorKind::Other, "no server");
        assert!(is_unavailable(&marked));
        assert_eq!(marked.to_string(), "no server");
        let again = reworded(&marked, io::ErrorKind::Other, "key: no server".into());
        assert!(is_unavailable(&again));
        assert!(is_unavailable(&io::ErrorKind::TimedOut.into()));
        let other = io::Error::other("no server");
        assert!(!is_unavailable(&other));
        assert!(!is_unavailable(&reworded(
            &other,
            io::ErrorKind::Other,
            "key".into()
        )));
        for kind in [
            io::ErrorKind::InvalidData,
            io::ErrorKind::UnexpectedEof,
            io::ErrorKind::NotFound,
            io::ErrorKind::PermissionDenied,
        ] {
            assert!(!is_unavailable(&kind.into()), "{kind:?}");
        }
    }
}
