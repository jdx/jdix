//! Whether something failed that was checked, or it just couldn't be done.
use crate::{Error, http, realise::InputError};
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
    /// [Self::harmless] only if what this version has no support for isn't something
    /// that was just downloaded: nobody knows then whether it was the right thing.
    pub(crate) unsupported: bool,
}

impl Failure {
    /// For what the caller refuses before it has looked at any data.
    pub(crate) fn harmless(error: Error) -> Self {
        Self {
            error,
            harmless: true,
            unsupported: false,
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
    pub(crate) fn after(self, first: &dyn fmt::Display) -> Self {
        let error = match first.to_string() {
            first if first == self.error.to_string() => self.error,
            first => Error::msg(format!("{first}; then: {}", self.error)),
        };
        error.into()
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
            unsupported: false,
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
            unsupported: is_unsupported(&err),
            error: err.into(),
        }
    }
}

impl From<InputError> for Failure {
    fn from(err: InputError) -> Self {
        Self {
            error: err.error,
            harmless: err.harmless,
            unsupported: false,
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
        // Whoever asks for a plan also has to look at [PlanOptions::with_refusal_flag].
        //
        // [PlanOptions::with_refusal_flag]: jdix_nix_build::PlanOptions::with_refusal_flag
        BuildError::Unsupported(_)
        | BuildError::Failed(_)
        | BuildError::Reference { .. }
        | BuildError::Sandbox(_) => true,
        // Such as [BuildError::Fixed] and [BuildError::Invalid], which are about wrong
        // hashes too.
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
    let status = err.get_ref().is_some_and(|err| err.is::<http::Status>());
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
            || io::Error::other(http::Status(503)),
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

    #[test]
    fn why_nothing_is_shared_counts_if_it_was_a_failed_check() {
        use crate::share::Refused;
        let full = || Failure::from(io::Error::from(ErrorKind::StorageFull));
        let wrong = Refused::from(io::Error::new(ErrorKind::InvalidData, "a wrong hash"));
        let failure = wrong.before(full());
        assert!(!failure.harmless);
        let text = failure.to_string();
        assert!(text.contains("a wrong hash; then: "), "{text}");
        for refused in [
            Refused::from(full()),
            io::Error::from(ErrorKind::Unsupported).into(),
        ] {
            let failure = refused.before(full());
            assert!(failure.harmless);
            assert_eq!(failure.to_string(), full().to_string());
        }
    }
}
