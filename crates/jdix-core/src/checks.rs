//! What a check refused during one attempt, on whichever of its threads.
//!
//! An attempt that fails has one error. Others get lost on the way: several downloads
//! run at once and the first in order counts, or something else is tried instead. Whoever
//! may only go on if nothing was wrong, such as with an earlier result, asks with
//! [watch_all], or with [watch] if the first report is enough.
//! An attempt that succeeds got everything right in the end, so nobody has to ask then.
//!
//! ```
//! use jdix_core::checks;
//!
//! let (result, reports) = checks::watch_all(|| Err::<(), _>("no such file"));
//! // It failed, but nothing that was there or was received was wrong.
//! assert!(result.is_err() && reports.first_failed().is_none());
//! ```
// Each check of jdix's crates says so where it fails, with [refused], [judge] or
// [missing]. Those are shared by the crates of jdix and no public API.
use std::cell::RefCell;
use std::fmt::Display;
use std::io::{self, ErrorKind};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

/// What was reported so far.
#[derive(Clone)]
pub(crate) enum Watch {
    First(Arc<OnceLock<String>>),
    All(Arc<Mutex<Reports>>),
}

/// How many reports [watch_all] keeps, and how many bytes of the text of each.
const MAX_REPORTS: usize = 64;
const MAX_TEXT: usize = 2048;

/// What [watch_all] collected, in the order in which it was reported.
///
/// Only a limited number of reports is kept, and a long text is cut. The rest is only
/// counted, see [Self::left_out]. The first one of a [failed](Self::first_failed) check is
/// always kept, however many there are.
#[derive(Clone, Debug, Default)]
pub struct Reports {
    kept: Vec<Report>,
    left_out: usize,
}

/// One of [Reports].
#[derive(Clone, Debug)]
pub struct Report {
    text: String,
    missing: bool,
}

impl Reports {
    /// The first check that failed. `None` means that none was reported: everything that
    /// was, also what was [left out](Self::left_out), [is only
    /// missing](Report::is_missing). An error that was returned has to be looked at as
    /// well, see [watch].
    pub fn first_failed(&self) -> Option<&Report> {
        self.kept.iter().find(|report| !report.missing)
    }

    /// The reports that were kept, also those of what is only missing.
    pub fn iter(&self) -> impl Iterator<Item = &Report> {
        self.kept.iter()
    }

    /// How many more there were.
    pub fn left_out(&self) -> usize {
        self.left_out
    }

    fn add(&mut self, mut report: Report) {
        if report.text.len() > MAX_TEXT {
            let end = report.text.floor_char_boundary(MAX_TEXT - "…".len());
            report.text.truncate(end);
            report.text.push('…');
            report.text.shrink_to_fit();
        }
        if self.kept.len() == MAX_REPORTS {
            self.left_out += 1;
            if report.missing || self.first_failed().is_some() {
                return;
            }
            self.kept.pop();
        }
        self.kept.push(report);
    }
}

impl Report {
    /// What it said, for people. See [watch] for what is in it.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Whether this only says that something isn't there, such as an earlier local
    /// build. It is only true if jdix is sure of that. Otherwise the report is one
    /// of a failed check, even if its text says that a file was not found: that can also
    /// be a part of something damaged.
    pub fn is_missing(&self) -> bool {
        self.missing
    }
}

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
/// jdix can't tell from these counts, to be on the safe side. So does an earlier local
/// build that is gone. [watch_all] tells that one apart. A check that `attempt` never got
/// to, as something else failed before, can't be reported. If `attempt` returns an error,
/// look at that as well: it can be the only one that says what was wrong.
///
/// **What is returned:** only the first report is kept, in the order in which the checks
/// failed, on whichever threads. Later ones are dropped, so a harmless report can hide a
/// failed check: use [watch_all] if that matters. It is a text for people, and its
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
/// does not hear of it.
///
/// **Panics:** if `attempt` panics, so does this, and what it reported is lost, also to an
/// outer `watch` that catches the panic. The outer one goes on with what comes later.
pub fn watch<R>(attempt: impl FnOnce() -> R) -> (R, Option<String>) {
    let first = Arc::default();
    let result = Watch::First(Arc::clone(&first)).enter(attempt);
    (result, first.get().cloned())
}

/// Like [watch], with every report instead of only the first one.
///
/// What counts, which threads count and what a [watch] or `watch_all` inside of `attempt`
/// does is the same. Use [Reports::first_failed] to learn whether something was wrong.
/// That answer also holds if there were more reports than are kept.
pub fn watch_all<R>(attempt: impl FnOnce() -> R) -> (R, Reports) {
    let all = Arc::<Mutex<Reports>>::default();
    let result = Watch::All(Arc::clone(&all)).enter(attempt);
    // Taken, as another thread can still have the other end.
    let reports = std::mem::take(&mut *all.lock().unwrap_or_else(PoisonError::into_inner));
    (result, reports)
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
    report(what, false);
}

/// No public API. `what` says that something isn't there, and it is certain that nothing
/// else is wrong. For [watch] it is like [refused].
#[doc(hidden)]
pub fn missing(what: impl Display) {
    report(what, true);
}

fn report(what: impl Display, missing: bool) {
    let text = || crate::redact::text(&what.to_string()).into_owned();
    match Watch::current() {
        None => {}
        Some(Watch::First(first)) => {
            first.get_or_init(text);
        }
        Some(Watch::All(all)) => {
            let text = text();
            let mut all = all.lock().unwrap_or_else(PoisonError::into_inner);
            all.add(Report { text, missing });
        }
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
