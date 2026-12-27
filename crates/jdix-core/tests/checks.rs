//! mise uses `watch`, so it can't change in 1.x.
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
        let panicked = std::panic::catch_unwind(|| watch(|| panic!("expected")));
        assert!(panicked.is_err());
        checks::refused("outer");
    });
    assert_eq!(outer.as_deref(), Some("outer"));
}
