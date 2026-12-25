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

    /// Treat a full disk as a limit, so that the flake can do without the input.
    pub(super) fn full_disk_as_limit(mut self) -> Self {
        if let BuildError::Io(err) = &self.error
            && matches!(
                err.kind(),
                io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
            )
        {
            self.cause = Some(Cause::Limit);
        }
        self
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_full_disk_becomes_a_limit() {
        for (kind, limit) in [
            (io::ErrorKind::StorageFull, true),
            (io::ErrorKind::QuotaExceeded, true),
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
