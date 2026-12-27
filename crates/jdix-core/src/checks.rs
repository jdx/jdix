//! What a check refused during one attempt, on whichever of its threads.
//!
//! An attempt that fails has one error. Others get lost on the way: several downloads
//! run at once and the first in order counts, or something else is tried instead. Whoever
//! may only go on if nothing was wrong asks here. Each check says so where it fails, with
//! [refused] or [judge]. An attempt that succeeds got everything right in the end, so
//! nobody has to ask then.
//!
//! [crate::progress::Context] takes it to other threads.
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

/// Run `attempt`, and return what the first failed check in it said, if there was one.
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

/// Something that was received or was here is not what it has to be. What may be a secret
/// in a URL is left out.
pub fn refused(what: impl Display) {
    if let Some(Watch(first)) = Watch::current() {
        first.get_or_init(|| crate::redact::text(&what.to_string()).into_owned());
    }
}

/// [refused] for an error of checking `what`, unless it only says that something could
/// not be had or that there is no space.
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
        let secret = watch(|| refused("https://me:hunter2@example.org/a: wrong")).1;
        let secret = secret.unwrap();
        assert!(
            !secret.contains("hunter2") && secret.ends_with(": wrong"),
            "{secret}"
        );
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
