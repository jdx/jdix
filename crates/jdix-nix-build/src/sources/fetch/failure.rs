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
        let what = message.strip_suffix(&format!(": {err}"));
        jdix_core::checks::judge(what.unwrap_or(&message), err);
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

    /// Treat a full disk as a limit, so that the flake can do without the input. The
    /// same if a file of this size can't be stored at all.
    pub(super) fn full_disk_as_limit(mut self) -> Self {
        if let BuildError::Io(err) = &self.error
            && matches!(
                err.kind(),
                io::ErrorKind::StorageFull
                    | io::ErrorKind::QuotaExceeded
                    | io::ErrorKind::FileTooLarge
            )
        {
            self.cause = Some(Cause::Limit);
        }
        self
    }

    /// Name the limits of such an input, `kind`, and of `all` inputs, if it is over one.
    pub(super) fn naming_limits(mut self, kind: &str, nar_bytes: usize, all: usize) -> Self {
        if !self.is_limit() {
            return self;
        }
        let gib = |bytes: usize| match bytes >> 30 {
            0 => format!("{} MiB", bytes >> 20),
            gib => format!("{gib} GiB"),
        };
        let entries = match kind {
            super::FILE => "",
            _ => " and 1,000,000 entries",
        };
        let limits = format!(
            "(limits: {}{entries} for {kind}, {} and 2,000,000 entries for all inputs)",
            gib(nar_bytes),
            gib(all),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_full_disk_becomes_a_limit() {
        for (kind, limit) in [
            (io::ErrorKind::StorageFull, true),
            (io::ErrorKind::QuotaExceeded, true),
            (io::ErrorKind::FileTooLarge, true),
            (io::ErrorKind::PermissionDenied, false),
        ] {
            let failure = Failure::from(io::Error::new(kind, "no room in /cache"));
            assert!(!failure.is_limit() && failure.reason().is_none());
            let failure = failure.full_disk_as_limit();
            assert_eq!(failure.is_limit(), limit);
            let reason = failure.reason();
            assert_eq!(reason.is_some_and(|text| text.contains("/cache")), limit);
            // Where every input is needed, it is still an I/O error.
            assert!(matches!(BuildError::from(failure), BuildError::Io(_)));
        }
        let failure = Failure::from(BuildError::Invalid("hash mismatch".into()));
        assert!(!failure.full_disk_as_limit().is_limit());
    }
}
