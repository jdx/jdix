//! What a check refused during one attempt, on whichever of its threads.
//!
//! An attempt that fails has one error. Others get lost on the way: several downloads
//! run at once and the first in order counts, or something else is tried instead. Whoever
//! may only go on if nothing was wrong, such as with an earlier result, asks with [watch].
//! An attempt that succeeds got everything right in the end, so nobody has to ask then.
//!
//! ```
//! use jdix_core::checks;
//!
//! let (result, refused) = checks::watch(|| Err::<(), _>("no such file"));
//! // It failed, but nothing that was there or was received was wrong.
//! assert!(result.is_err() && refused.is_none());
//! ```
// Each check of jdix's crates says so where it fails, with [refused] or [judge]. Those two
// are shared by the crates of jdix and no public API.
use std::cell::RefCell;
use std::fmt::Display;
use std::io::{self, ErrorKind};
use std::sync::{Arc, OnceLock};

/// The first one that was refused.
#[derive(Clone, Default)]
pub(crate) struct Watch(Arc<OnceLock<String>>);

thread_local! {
    static WATCHES: RefCell<Vec<Watch>> = const { RefCell::new(Vec::new()) };
}

/// Run `attempt`, and return its result and what the first failed check in it said, if
/// there was one.
///
/// **What counts:** something that was received, or was already there, is not what it has
/// to be. Examples are a wrong hash or size, a signature that no trusted key made, a
/// damaged store object and a malformed answer. It counts whether `attempt` then fails,
/// succeeds or tries something else. That a server or the network failed, that something
/// isn't there or that there is no space is no failed check. An error of a check that
/// jdix can't tell from these counts, to be on the safe side.
///
/// **What is returned:** only the first report is kept, in the order in which the checks
/// failed, on whichever threads. Later ones are dropped. It is a text for people, and its
/// wording can change. What may be a secret in a URL is left out. For an I/O error it ends
/// with `: ` and the text of that error, unless that had something to leave out.
///
/// **Threads:** checks on this thread count, and those on the threads that jdix itself
/// starts for `attempt`. A thread that `attempt` starts on its own only counts while it is
/// in the [context](crate::progress::context) of this one, see
/// [Context::enter](crate::progress::Context::enter). Other threads never do, so two
/// attempts at the same time don't see each other's. What a thread reports after `watch`
/// returned is lost.
///
/// **Nesting:** a `watch` inside of `attempt` keeps what it gets to itself. The outer one
/// does not hear of it. If `attempt` panics, so does this, and nothing is watched anymore.
pub fn watch<R>(attempt: impl FnOnce() -> R) -> (R, Option<String>) {
    let watch = Watch::default();
    let result = watch.enter(attempt);
    let refused = watch.0.get().cloned();
    (result, refused)
}

impl Watch {
    pub(crate) fn current() -> Option<Self> {
        WATCHES.with(|watches| watches.borrow().last().cloned())
    }

    pub(crate) fn enter<R>(&self, f: impl FnOnce() -> R) -> R {
        struct Exit;
        impl Drop for Exit {
            fn drop(&mut self) {
                WATCHES.with(|watches| watches.borrow_mut().pop());
            }
        }
        WATCHES.with(|watches| watches.borrow_mut().push(self.clone()));
        let _exit = Exit;
        f()
    }
}

/// No public API. Something that was received or was here is not what it has to be. What
/// may be a secret in a URL is left out.
#[doc(hidden)]
pub fn refused(what: impl Display) {
    if let Some(Watch(first)) = Watch::current() {
        first.get_or_init(|| crate::redact::text(&what.to_string()).into_owned());
    }
}

/// No public API. [refused] for an error of checking `what`, unless it only says that
/// something could not be had or that there is no space.
#[doc(hidden)]
pub fn judge(what: impl Display, err: &io::Error) {
    let space = matches!(
        err.kind(),
        ErrorKind::StorageFull | ErrorKind::QuotaExceeded | ErrorKind::ReadOnlyFilesystem
    );
    if !space && !crate::unavailable::is_unavailable(err) {
        refused(format_args!("{what}: {err}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::progress;

    #[test]
    fn the_first_failed_check_of_all_threads_stays() {
        refused("nobody asks");
        let ((), none) = watch(|| {});
        assert_eq!(none, None);
        let ((), first) = watch(|| {
            // Also without a progress sink.
            let context = progress::context();
            std::thread::scope(|scope| {
                let run = || progress::enter(context.as_ref(), || refused("on a thread"));
                scope.spawn(run).join().unwrap();
            });
            refused("later");
        });
        assert_eq!(first.as_deref(), Some("on a thread"));
        assert_eq!(watch(|| ()).1, None);
        let said = watch(|| refused("https://me:hunter2@example.org/a: wrong")).1;
        assert_eq!(said.as_deref(), Some("https://***@example.org/a: wrong"));
    }

    #[test]
    fn what_could_not_be_had_is_no_failed_check() {
        let judged = |err: io::Error| watch(|| judge("x", &err)).1;
        for err in [
            ErrorKind::TimedOut.into(),
            ErrorKind::StorageFull.into(),
            crate::unavailable::error(ErrorKind::Other, "offline"),
        ] {
            assert_eq!(judged(err), None);
        }
        let wrong = io::Error::new(ErrorKind::InvalidData, "wrong");
        assert_eq!(judged(wrong).as_deref(), Some("x: wrong"));
        assert!(judged(ErrorKind::UnexpectedEof.into()).is_some());
    }
}
