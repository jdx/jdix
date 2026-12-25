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
    /// The cached copy does not have the pinned contents.
    Damaged,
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

    pub(super) fn damaged(error: BuildError) -> Self {
        Self {
            error,
            cause: Some(Cause::Damaged),
        }
    }

    pub(super) fn is_damaged(&self) -> bool {
        matches!(self.cause, Some(Cause::Damaged))
    }

    /// Add `note` to the message. A failed request becomes an invalid input: the caller
    /// has something wrong, and trying again later is not the answer.
    pub(super) fn with_note(mut self, note: &str) -> Self {
        self.error = match self.error {
            BuildError::Unsupported(text) => BuildError::Unsupported(format!("{text}; {note}")),
            BuildError::Invalid(text) => BuildError::Invalid(format!("{text}; {note}")),
            BuildError::Io(err) => BuildError::Io(Noted::wrap(err, note)),
            err @ BuildError::Fetch { .. } => BuildError::Invalid(format!("{err}; {note}")),
            error => error,
        };
        if let Some(Cause::Refused(reason)) = &mut self.cause {
            *reason = format!("{reason}; {note}");
        }
        self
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
            (Some(Cause::Damaged) | None, _) => None,
        }
    }
}

/// An I/O error with a note after its message.
#[derive(Debug, thiserror::Error)]
#[error("{source}; {note}")]
struct Noted {
    source: io::Error,
    note: String,
}

impl Noted {
    fn wrap(source: io::Error, note: &str) -> io::Error {
        let note = note.to_owned();
        io::Error::new(source.kind(), Self { source, note })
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
