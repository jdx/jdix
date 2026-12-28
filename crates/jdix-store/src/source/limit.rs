use std::io;

/// Inside an [io::Error], says that a source is over a size or entry limit
/// and not malformed. The error's kind is [io::ErrorKind::InvalidData], as for
/// a malformed source.
#[derive(Clone, Debug, thiserror::Error)]
#[error("{reason}")]
#[non_exhaustive]
pub struct LimitExceeded {
    reason: &'static str,
}

impl LimitExceeded {
    pub fn new(reason: &'static str) -> Self {
        Self { reason }
    }

    /// Whether `err` holds this error, or another [io::Error] that does.
    pub fn is_in(err: &io::Error) -> bool {
        holds::<Self>(err)
    }
}

/// Inside an [io::Error], says that the file that holds a verified source changed
/// after its hashes were taken. The error's kind is [io::ErrorKind::InvalidData].
#[derive(Clone, Debug, thiserror::Error)]
#[error("{reason}")]
#[non_exhaustive]
pub struct SourceChanged {
    reason: &'static str,
}

impl SourceChanged {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn new(reason: &'static str) -> Self {
        Self { reason }
    }

    /// Whether `err` holds this error, or another [io::Error] that does.
    pub fn is_in(err: &io::Error) -> bool {
        holds::<Self>(err)
    }
}

impl From<SourceChanged> for io::Error {
    fn from(err: SourceChanged) -> Self {
        Self::new(io::ErrorKind::InvalidData, err)
    }
}

/// Whether `err` holds an error of this type, or another [io::Error] that does.
pub(crate) fn holds<E: std::error::Error + 'static>(err: &io::Error) -> bool {
    let mut next = err
        .get_ref()
        .map(|err| err as &(dyn std::error::Error + 'static));
    while let Some(err) = next {
        if err.is::<E>() {
            return true;
        }
        // An io::Error skips the error it holds in its own source().
        next = match err.downcast_ref::<io::Error>() {
            Some(err) => err.get_ref().map(|err| err as _),
            None => err.source(),
        };
    }
    false
}

impl From<LimitExceeded> for io::Error {
    fn from(err: LimitExceeded) -> Self {
        Self::new(io::ErrorKind::InvalidData, err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_found_below_other_errors() {
        let limit = || io::Error::from(LimitExceeded::new("too large"));
        assert_eq!(limit().kind(), io::ErrorKind::InvalidData);
        assert_eq!(limit().to_string(), "too large");
        assert!(LimitExceeded::is_in(&limit()));
        assert!(LimitExceeded::is_in(&io::Error::other(limit())));
        assert!(!LimitExceeded::is_in(&io::ErrorKind::FileTooLarge.into()));
        assert!(!LimitExceeded::is_in(&io::Error::other("too large")));
    }
}
