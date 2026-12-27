//! Asking the caches for a fixed output that was asked for itself.
//!
//! Its source has it too, and the pinned hash protects the result either way. So a cache
//! is only a shortcut here, and one that fails must not hold up the command: each gets a
//! single request with a short limit, and one that failed is not asked for another such
//! output in the same session. Only if the source fails as well do the caches get their
//! usual attempts, and once at most.
use crate::http::Http;
use crate::realise::{is_missing, local_cache_file};
use jdix_core::redact;
use std::collections::BTreeMap;
use std::io::{self, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// How long finding a cache and connecting to it may take each, and it to send anything.
const LIMIT: Duration = Duration::from_secs(5);

/// The caches that failed in a session.
#[derive(Clone, Default)]
pub(crate) struct Failing(Arc<FailingCaches>);

#[derive(Default)]
struct FailingCaches {
    /// Why, by address.
    reasons: Mutex<BTreeMap<String, String>>,
    /// Whether the usual attempts failed too.
    gave_up: AtomicBool,
}

impl Failing {
    pub(crate) fn give_up(&self) {
        self.0.gave_up.store(true, Ordering::Relaxed);
    }

    pub(crate) fn gave_up(&self) -> bool {
        self.0.gave_up.load(Ordering::Relaxed)
    }
}

/// Why caches could not be asked for an output.
#[derive(Clone, Default)]
pub(crate) struct Failure {
    pub(crate) reason: Option<String>,
    /// Whether that is news in this session.
    pub(crate) new: bool,
}

/// One such output.
#[derive(Clone)]
pub(crate) struct Shortcut {
    narinfo: String,
    failing: Failing,
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    /// Where the narinfo says that the contents are.
    archive: Option<String>,
    failure: Failure,
}

impl Shortcut {
    pub(crate) fn new(narinfo: String, failing: Failing) -> Self {
        Self {
            narinfo,
            failing,
            state: Arc::default(),
        }
    }

    pub(crate) fn is_for(&self, key: &str) -> bool {
        key == self.narinfo || self.state().archive.as_deref() == Some(key)
    }

    /// Whether a cache has sent the narinfo. What it says can still be wrong.
    pub(crate) fn found(&self) -> bool {
        self.state().archive.is_some()
    }

    pub(crate) fn failure(&self) -> Failure {
        self.state().failure.clone()
    }

    /// Ask each cache once. If one that could have the narinfo fails, this is a miss, and
    /// [Self::failure] says why.
    pub(crate) fn ask(
        &self,
        substituters: &[String],
        http: &Http,
        key: &str,
        mut on_error: impl FnMut(&io::Error, String),
    ) -> io::Result<Box<dyn Read>> {
        let narinfo = key == self.narinfo;
        let mut failed = None;
        let mut asked: Vec<&str> = Vec::new();
        for base in substituters {
            let base = base.trim_end_matches('/');
            if asked.contains(&base) {
                continue;
            }
            asked.push(base);
            let known = lock(&self.failing.0.reasons).get(base).cloned();
            if let Some(reason) = known {
                failed.get_or_insert(reason);
                continue;
            }
            match self.ask_one(base, http, key, narinfo) {
                Ok(body) => return Ok(body),
                Err(err) if is_missing(&err) => {}
                Err(err) => {
                    let reason = self.failed(base, &err);
                    on_error(&err, reason.clone());
                    failed.get_or_insert(reason);
                }
            }
        }
        let Some(reason) = failed else {
            return Err(match narinfo {
                true => io::ErrorKind::NotFound.into(),
                false => io::Error::other(format!("{key}: no cache has it")),
            });
        };
        self.state().failure.reason = Some(reason.clone());
        Err(match narinfo {
            true => io::ErrorKind::NotFound.into(),
            false => io::Error::other(reason),
        })
    }

    fn ask_one(
        &self,
        base: &str,
        http: &Http,
        key: &str,
        narinfo: bool,
    ) -> io::Result<Box<dyn Read>> {
        let body: Box<dyn Read> = match base.strip_prefix("file://") {
            Some(dir) => Box::new(local_cache_file(Path::new(dir), key)?),
            None if http.offline => return Err(io::ErrorKind::NotFound.into()),
            None => Box::new(http.get_within(&format!("{base}/{key}"), LIMIT)?),
        };
        if !narinfo {
            return Ok(Box::new(Archive {
                body,
                base: base.to_owned(),
                shortcut: self.clone(),
            }));
        }
        let mut bytes = Vec::new();
        // The caller refuses one that is longer.
        body.take(jdix_store::MAX_NARINFO_SIZE + 1)
            .read_to_end(&mut bytes)
            .map_err(|err| {
                let message = format!("{key}: {err}");
                jdix_core::unavailable::reworded(&err, io::ErrorKind::Other, message)
            })?;
        let text = String::from_utf8_lossy(&bytes);
        let archive = text.lines().find_map(|line| line.strip_prefix("URL: "));
        self.state().archive = archive.map(str::to_owned);
        Ok(Box::new(io::Cursor::new(bytes)))
    }

    /// Don't ask `base` again.
    fn failed(&self, base: &str, err: &io::Error) -> String {
        // Other errors name the address.
        let status = err
            .get_ref()
            .is_some_and(|err| err.is::<jdix_http::Status>());
        let reason = match status {
            true => format!("{}: {err}", redact::url(base)),
            false => err.to_string(),
        };
        lock(&self.failing.0.reasons).insert(base.to_owned(), reason.clone());
        self.state().failure = Failure {
            reason: Some(reason.clone()),
            new: true,
        };
        reason
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }
}

/// The contents as they arrive.
struct Archive {
    body: Box<dyn Read>,
    base: String,
    shortcut: Shortcut,
}

impl Read for Archive {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.body.read(buf).inspect_err(|err| {
            if err.kind() != io::ErrorKind::Interrupted {
                self.shortcut.failed(&self.base, err);
            }
        })
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
