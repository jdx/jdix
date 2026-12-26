//! What helps when a command needs more open files than it may have.
use super::store;
use rustix::process::{Resource, getrlimit};

/// Enough for a few thousand packages in one command.
const ENOUGH: u64 = 4096;

/// A line for an error with the text `message`, if the limit for open files is its reason.
pub fn explain(message: &str) -> Option<String> {
    let limit = getrlimit(Resource::Nofile);
    text(
        message,
        store::held_prefixes().len(),
        limit.current?,
        limit.maximum,
    )
}

/// `held` is how many packages this process keeps from `store gc`, with an open file each.
fn text(message: &str, held: usize, soft: u64, hard: Option<u64>) -> Option<String> {
    // Not every message has the system's error. What starts a builder says only that it
    // failed, and needs less than this.
    let few_left = held as u64 + 32 > soft;
    let is_reason = few_left || message.contains("(os error 24)");
    let can_raise = soft < ENOUGH && hard.is_none_or(|hard| hard >= ENOUGH);
    (is_reason && can_raise).then(|| {
        format!("this can need more than the {soft} open files allowed here; to allow more, run: ulimit -n {ENOUGH}")
    })
}

#[cfg(test)]
mod tests {
    use super::text;

    #[test]
    fn only_the_limit_is_explained() {
        let full = std::io::Error::from(rustix::io::Errno::MFILE).to_string();
        let said = text(&full, 0, 256, None).unwrap();
        assert!(said.contains("the 256 open files") && said.ends_with("ulimit -n 4096"));
        assert!(text("no sandbox", 240, 256, None).is_some());
        assert_eq!(text("no sandbox", 200, 256, None), None);
        // It would not help, or not be allowed.
        assert_eq!(text(&full, 0, 4096, None), None);
        assert_eq!(text(&full, 0, 256, Some(1024)), None);
    }
}
