//! mise will use these, so they can't change in 1.x.
use jdix_core::{checks, progress};
use std::cell::Cell;
use std::io;
use std::rc::Rc;

/// It takes any closure, and returns any result, also ones that borrow or can't leave
/// the thread.
fn watch<R>(attempt: impl FnOnce() -> R) -> (R, Option<String>) {
    checks::watch(attempt)
}

#[test]
fn takes_and_returns_anything() {
    let text = String::from("text");
    let calls = Rc::new(Cell::new(0));
    let ((borrowed, shared), refused) = watch(|| {
        calls.set(calls.get() + 1);
        (&*text, calls.clone())
    });
    assert_eq!((borrowed, shared.get(), refused), ("text", 1, None));
}

#[test]
fn only_the_first_report_is_kept_whatever_the_result() {
    let (result, refused) = watch(|| {
        checks::refused("first");
        checks::refused("second");
        Ok::<_, ()>(1)
    });
    assert_eq!((result, refused.as_deref()), (Ok(1), Some("first")));
    // Nothing is left over from an earlier one, or from outside of any.
    checks::refused("nobody asks");
    assert_eq!(watch(|| ()).1, None);
}

#[test]
fn an_io_error_is_reported_with_its_text_at_the_end_if_it_is_about_wrong_data() {
    let judged = |error: io::Error| watch(|| checks::judge("a", &error)).1;
    assert_eq!(
        judged(io::Error::other("wrong hash")).as_deref(),
        Some("a: wrong hash")
    );
    assert_eq!(judged(io::ErrorKind::ConnectionReset.into()), None);
    assert_eq!(judged(io::ErrorKind::StorageFull.into()), None);
    let secret = watch(|| checks::refused("https://me:hunter2@example.org/a")).1;
    assert_eq!(secret.as_deref(), Some("https://***@example.org/a"));
}

#[test]
fn other_threads_count_only_in_the_context_of_this_one() {
    let on_a_thread = |context: Option<progress::Context>| {
        std::thread::scope(|scope| {
            let report = || checks::refused("thread");
            let run = move || match &context {
                Some(context) => context.enter(report),
                None => report(),
            };
            scope.spawn(run).join().unwrap();
        });
    };
    assert_eq!(watch(|| on_a_thread(None)).1, None);
    let (_, refused) = watch(|| on_a_thread(progress::context()));
    assert_eq!(refused.as_deref(), Some("thread"));
    // A report after the end goes nowhere, not even to a later attempt.
    let (context, refused) = watch(progress::context);
    let (_, later) = watch(|| on_a_thread(context));
    assert_eq!((refused, later), (None, None));
}

#[test]
fn an_inner_watch_keeps_its_report_and_a_panic_ends_one() {
    let (inner, outer) = watch(|| watch(|| checks::refused("inner")).1);
    assert_eq!((inner.as_deref(), outer), (Some("inner"), None));
    let (_, outer) = watch(|| {
        let panicked = std::panic::catch_unwind(|| {
            watch(|| {
                checks::refused("lost");
                panic!("expected")
            })
        });
        assert!(panicked.is_err());
        checks::refused("outer");
    });
    assert_eq!(outer.as_deref(), Some("outer"));
}

/// `watch` stops at the harmless one here, as it always did.
#[test]
fn a_harmless_report_hides_no_failed_check_from_watch_all() {
    let attempt = || {
        checks::missing("a: not here");
        checks::refused("b: wrong hash");
        checks::refused("https://me:hunter2@example.org/c");
    };
    assert_eq!(watch(attempt).1.as_deref(), Some("a: not here"));
    let ((), reports): ((), checks::Reports) = checks::watch_all(attempt);
    let all: Vec<_> = reports.iter().map(|r| (r.text(), r.is_missing())).collect();
    let expected = [
        ("a: not here", true),
        ("b: wrong hash", false),
        ("https://***@example.org/c", false),
    ];
    assert_eq!(all, expected);
    assert_eq!(reports.first_failed().unwrap().text(), "b: wrong hash");
    assert_eq!(reports.left_out(), 0);
    let ((), harmless) = checks::watch_all(|| checks::missing("a"));
    assert!(harmless.first_failed().is_none() && harmless.iter().count() == 1);
    assert_eq!(checks::watch_all(|| ()).1.iter().count(), 0);
}

#[test]
fn a_failed_check_is_kept_however_many_reports_there_are() {
    let many = |before: usize, after: usize| {
        let attempt = || {
            (0..before).for_each(checks::missing);
            checks::refused("wrong");
            checks::refused("wrong, too");
            (0..after).for_each(checks::missing);
        };
        checks::watch_all(attempt).1
    };
    for (before, after) in [(0, 2000), (63, 1000), (64, 1000), (1000, 1000)] {
        let reports = many(before, after);
        assert_eq!(reports.first_failed().unwrap().text(), "wrong");
        let kept = reports.iter().count();
        assert!((10..1000).contains(&kept));
        assert_eq!(reports.left_out(), before + 2 + after - kept);
    }
    // A long text is cut, between two characters.
    let ((), reports) = checks::watch_all(|| checks::refused("é".repeat(1 << 20)));
    let text = reports.first_failed().unwrap().text();
    assert!(text.len() < 1 << 16 && text.ends_with("é…"));
}

#[test]
fn watch_all_hears_the_threads_and_nests_like_watch() {
    let on_a_thread = |context: Option<progress::Context>| {
        std::thread::scope(|scope| {
            let run = || progress::enter(context.as_ref(), || checks::refused("thread"));
            scope.spawn(run).join().unwrap();
        });
    };
    let (context, reports) = checks::watch_all(|| {
        on_a_thread(progress::context());
        on_a_thread(None);
        assert!(watch(|| checks::refused("inner")).1.is_some());
        progress::context()
    });
    let texts: Vec<_> = reports.iter().map(checks::Report::text).collect();
    assert_eq!(texts, ["thread"]);
    // Too late.
    on_a_thread(context);
    assert_eq!(reports.iter().count(), 1);
}

/// Callers can hand them to another thread.
#[test]
fn reports_are_send_and_sync() {
    fn check<T: Send + Sync + 'static>() {}
    check::<checks::Reports>();
    check::<checks::Report>();
}
