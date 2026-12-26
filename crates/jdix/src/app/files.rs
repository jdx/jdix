//! What helps when a command needs more open files than it may have.
use super::Error;
use rustix::process::{Resource, getrlimit};

/// Enough for a few thousand packages in one command.
const ENOUGH: u64 = 4096;

/// A line for `err`, if it is from the limit for open files. A usage error only quotes what
/// the user wrote.
pub fn explain(err: &Error) -> Option<String> {
    let limit = getrlimit(Resource::Nofile);
    let message = (!matches!(err, Error::Usage(_))).then(|| err.to_string())?;
    text(&message, limit.current?, limit.maximum)
}

fn text(message: &str, soft: u64, hard: Option<u64>) -> Option<String> {
    let is_reason = message.contains("(os error 24)");
    let can_raise = soft < ENOUGH && hard.is_none_or(|hard| hard >= ENOUGH);
    // Without -S, most shells lower the hard limit to it, too.
    (is_reason && can_raise)
        .then(|| format!("only {soft} are allowed here; to allow more, run: ulimit -Sn {ENOUGH}"))
}

#[cfg(test)]
mod tests {
    use super::text;

    #[test]
    fn only_the_limit_is_explained() {
        let full = std::io::Error::from(rustix::io::Errno::MFILE).to_string();
        let said = text(&full, 256, None).unwrap();
        assert!(said.contains("only 256 are") && said.ends_with("ulimit -Sn 4096"));
        assert_eq!(text("could not verify the build sandbox", 256, None), None);
        // It would not help, or not be allowed.
        assert_eq!(text(&full, 4096, None), None);
        assert_eq!(text(&full, 256, Some(1024)), None);
    }
}
