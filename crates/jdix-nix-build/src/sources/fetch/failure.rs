//! Why an input has no source, in more detail than the public [BuildError].
use crate::BuildError;
use jdix_core::printable::printable_text;
use jdix_store::source::LimitExceeded;
use std::io;

/// A public error, and what jdix has to know about it to decide whether to
/// carry on without the input.
#[derive(Debug)]
pub(super) struct Failure {
    error: BuildError,
    cause: Option<Cause>,
}

#[derive(Debug)]
enum Cause {
    /// The source is over a size or entry limit.
    Limit,
    /// The server refused the request, so there is nothing to verify.
    Refused(String),
}

impl Failure {
    pub(super) fn limit(error: BuildError) -> Self {
        Self {
            error,
            cause: Some(Cause::Limit),
        }
    }

    pub(super) fn refused(error: BuildError, reason: String) -> Self {
        Self {
            error,
            cause: Some(Cause::Refused(reason)),
        }
    }

    /// Classify a failure to decode a fetched archive.
    pub(super) fn archive(err: &io::Error, message: String) -> Self {
        // A full disk is not a fault of the input.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if jdix_store::source::SpoolError::is_in(err) {
            return io::Error::new(err.kind(), message).into();
        }
        let error = match err.kind() {
            io::ErrorKind::Unsupported => BuildError::Unsupported(message),
            _ => BuildError::Invalid(message),
        };
        if LimitExceeded::is_in(err) {
            Self::limit(error)
        } else {
            error.into()
        }
    }

    /// Name the limits of such an input, `kind`, if it is over one.
    pub(super) fn naming_limits(mut self, kind: &str, nar_bytes: usize) -> Self {
        if !self.is_limit() {
            return self;
        }
        let gib = |bytes: usize| match bytes >> 30 {
            0 => format!("{} MiB", bytes >> 20),
            gib => format!("{gib} GiB"),
        };
        let limits = format!(
            "(limits: {} and 400,000 entries for {kind}, {} and 2,000,000 for all inputs)",
            gib(nar_bytes),
            gib(super::MAX_NAR_BYTES),
        );
        self.error = match self.error {
            BuildError::Invalid(text) => BuildError::Invalid(format!("{text} {limits}")),
            BuildError::Fetch { url, source } => BuildError::Fetch {
                url,
                source: io::Error::new(source.kind(), format!("{source} {limits}")),
            },
            other => other,
        };
        self
    }

    pub(super) fn error(&self) -> &BuildError {
        &self.error
    }

    pub(super) fn is_limit(&self) -> bool {
        matches!(self.cause, Some(Cause::Limit))
    }

    /// Whether the input is of a kind that jdix does not support.
    pub(super) fn is_unsupported(&self) -> bool {
        self.cause.is_none() && matches!(self.error, BuildError::Unsupported(_))
    }

    /// Why the input cannot be had, safe to print. `None` if something is wrong instead,
    /// which must stop the whole flake.
    pub(super) fn reason(&self) -> Option<String> {
        match (&self.cause, &self.error) {
            (Some(Cause::Refused(reason)), _) => Some(reason.clone()),
            (Some(Cause::Limit), BuildError::Invalid(_)) | (_, BuildError::Unsupported(_)) => {
                self.error.reason()
            }
            (Some(Cause::Limit), err) => Some(printable_text(&err.to_string())),
            (None, BuildError::Fetch { .. }) => Some(self.error.to_string()),
            (None, _) => None,
        }
    }
}

impl From<BuildError> for Failure {
    fn from(error: BuildError) -> Self {
        Self { error, cause: None }
    }
}

impl From<io::Error> for Failure {
    fn from(err: io::Error) -> Self {
        BuildError::from(err).into()
    }
}

impl From<Failure> for BuildError {
    fn from(failure: Failure) -> Self {
        failure.error
    }
}
