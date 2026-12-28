//! Whether something failed that was checked, or it just couldn't be done.
use crate::{Error, realise::InputError};
use jdix_core::unavailable::is_unavailable;
use jdix_nix_build::BuildError;
use std::fmt;
use std::io::{self, ErrorKind};

/// An error whose type still says what kind it is, which [Error] doesn't.
#[derive(Debug)]
pub(crate) struct Failure {
    pub(crate) error: Error,
    /// Nothing that was checked was wrong: something could not be had, there was no
    /// space, this version refuses the package, or a build failed. What can't be told
    /// apart from a failed check is not one of these.
    pub(crate) harmless: bool,
}

impl Failure {
    /// For what the caller refuses before it has looked at any data.
    pub(crate) fn harmless(error: Error) -> Self {
        Self {
            error,
            harmless: true,
        }
    }

    /// The same failure with another message.
    pub(crate) fn reworded(self, words: impl FnOnce(Error) -> Error) -> Self {
        Self {
            error: words(self.error),
            ..self
        }
    }

    /// This failure after the failed check `first`, which decides.
    pub(crate) fn after(self, first: &str) -> Self {
        let error = self.error.to_string();
        match (error.contains(first), first.contains(&error)) {
            (true, _) => self.error,
            (_, true) => Error::msg(first),
            _ => Error::msg(format!("{first}; then: {error}")),
        }
        .into()
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.fmt(f)
    }
}

impl From<Error> for Failure {
    /// Only its text is left, which says nothing for sure.
    fn from(error: Error) -> Self {
        Self {
            error,
            harmless: false,
        }
    }
}

impl From<Failure> for Error {
    fn from(failure: Failure) -> Self {
        failure.error
    }
}

impl From<io::Error> for Failure {
    fn from(err: io::Error) -> Self {
        BuildError::Io(err).into()
    }
}

impl From<BuildError> for Failure {
    fn from(err: BuildError) -> Self {
        Self {
            harmless: is_harmless_build(&err),
            error: err.into(),
        }
    }
}

impl From<InputError> for Failure {
    fn from(err: InputError) -> Self {
        Self {
            error: err.error,
            harmless: err.harmless,
        }
    }
}

pub(crate) fn is_harmless_build(err: &BuildError) -> bool {
    match err {
        // A definite miss is a cache without an original.
        BuildError::Cache(jdix_store::Error::Fetch { source, .. })
        | BuildError::Fetch { source, .. } => {
            is_harmless(source) || source.kind() == ErrorKind::NotFound
        }
        BuildError::Cache(jdix_store::Error::Store { source, .. }) => is_harmless(source),
        BuildError::Io(source) => is_harmless(source) || source.kind() == ErrorKind::Unsupported,
        // Unless [jdix_core::checks] has something, such as a wrong output in a cache.
        BuildError::Unsupported(_)
        | BuildError::Failed(_)
        | BuildError::Reference { .. }
        | BuildError::Sandbox(_) => true,
        // Such as [BuildError::Fixed] and [BuildError::Invalid], which are about wrong
        // hashes too.
        _ => false,
    }
}

/// Whether a server gave no answer, or one that says it can't answer now. A network that
/// fails or stalls in the middle of an answer is the same case: nothing was refused.
/// Everything else, such as a wrong certificate, a refused login or an answer that ends
/// early, is no outage.
pub(crate) fn is_outage(err: &io::Error) -> bool {
    let busy = |code: u16| matches!(code, 408 | 429 | 500..=599);
    is_unavailable(err) || crate::transport::status_code(err).is_some_and(busy)
}

/// Whether the caches could not be asked if they have a package. If one said that it does
/// and then failed to send it, this is false.
pub(crate) fn is_no_cache(err: &BuildError) -> bool {
    match err {
        BuildError::Cache(jdix_store::Error::Fetch { key, source }) => {
            key.ends_with(".narinfo") && is_outage(source)
        }
        _ => false,
    }
}

pub(crate) fn is_unsupported(err: &BuildError) -> bool {
    match err {
        BuildError::Unsupported(_) => true,
        BuildError::Io(source) => source.kind() == ErrorKind::Unsupported,
        _ => false,
    }
}

pub(crate) fn is_harmless(err: &io::Error) -> bool {
    let kind = matches!(
        err.kind(),
        ErrorKind::StorageFull | ErrorKind::QuotaExceeded | ErrorKind::ReadOnlyFilesystem
    );
    let status = crate::transport::status_code(err).is_some();
    kind || status || is_unavailable(err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jdix_store::Error as Store;

    fn harmless(err: impl Into<BuildError>) -> bool {
        Failure::from(err.into()).harmless
    }

    #[test]
    fn nothing_is_said_twice() {
        let after = |error, first| Failure::harmless(Error::msg(error)).after(first);
        for (error, first, said) in [
            ("a", "b", "b; then: a"),
            ("x: b", "b", "x: b"),
            ("b", "x: b", "x: b"),
        ] {
            assert_eq!(after(error, first).to_string(), said);
            assert!(!after(error, first).harmless);
        }
    }

    #[test]
    fn only_a_failed_request_means_that_no_cache_answers() {
        let fetch_key = |key: &str, source| {
            let key = key.into();
            is_no_cache(&BuildError::Cache(Store::Fetch { key, source }))
        };
        let fetch = |source| fetch_key("a.narinfo", source);
        assert!(!fetch_key("nar/a.nar", ErrorKind::TimedOut.into()));
        for (status, outage) in [(401, false), (403, false), (429, true), (500, true)] {
            assert_eq!(
                fetch(io::Error::other(crate::transport::HttpStatus(status))),
                outage
            );
            #[cfg(feature = "http")]
            assert_eq!(fetch(io::Error::other(crate::http::Status(status))), outage);
        }
        assert!(!fetch(ErrorKind::UnexpectedEof.into()));
        assert!(!fetch(ErrorKind::StorageFull.into()));
        assert!(fetch(ErrorKind::TimedOut.into()));
        assert!(fetch(io::Error::other(crate::transport::HttpStatus(503))));
        #[cfg(feature = "http")]
        assert!(fetch(io::Error::other(crate::http::Status(503))));
        assert!(!fetch(ErrorKind::InvalidData.into()));
        // Such as a wrong certificate.
        assert!(!fetch(io::Error::other("invalid peer certificate")));
        assert!(!is_no_cache(&BuildError::Cache(Store::Metadata {
            path: "path".into(),
            reason: "no valid trusted signature",
        })));
        // Not about a cache.
        assert!(!is_no_cache(&BuildError::Io(ErrorKind::TimedOut.into())));
    }

    #[test]
    fn only_what_no_check_refused_is_harmless() {
        let fetch = |source| Store::Fetch {
            key: "key".into(),
            source,
        };
        let store = |source| Store::Store {
            path: "path".into(),
            source,
        };
        for source in [
            || ErrorKind::TimedOut.into(),
            || io::Error::other(crate::transport::HttpStatus(503)),
            || jdix_core::unavailable::error(ErrorKind::Other, "offline"),
            || ErrorKind::StorageFull.into(),
        ] {
            let source: fn() -> io::Error = source;
            assert!(harmless(fetch(source())), "{}", source());
            assert!(harmless(store(source())), "{}", source());
            assert!(harmless(source()), "{}", source());
        }
        assert!(harmless(fetch(ErrorKind::NotFound.into())));
        // Relocation refuses a package so, but in what a cache sent it is just as wrong.
        assert!(harmless(io::Error::from(ErrorKind::Unsupported)));
        assert!(!harmless(fetch(ErrorKind::Unsupported.into())));
        assert!(!harmless(store(ErrorKind::Unsupported.into())));
        assert!(harmless(BuildError::Unsupported("a kind".into())));

        for source in [
            || ErrorKind::InvalidData.into(),
            || ErrorKind::UnexpectedEof.into(),
            || ErrorKind::PermissionDenied.into(),
            || io::Error::other("HTTP status 503, offline"),
        ] {
            let source: fn() -> io::Error = source;
            assert!(!harmless(fetch(source())), "{}", source());
            assert!(!harmless(store(source())), "{}", source());
            assert!(!harmless(source()), "{}", source());
        }
        // An altered object can lack a file.
        assert!(!harmless(store(ErrorKind::NotFound.into())));
        assert!(!harmless(Store::Metadata {
            path: "path".into(),
            reason: "no valid trusted signature",
        }));
        assert!(!harmless(BuildError::Fixed {
            drv: "drv".into(),
            reason: "offline".into(),
        }));
        assert!(!harmless(BuildError::Invalid("offline".into())));
        assert!(!Failure::from(Error::msg("offline")).harmless);
    }
}
