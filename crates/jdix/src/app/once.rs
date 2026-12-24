//! For a command that opens one flake for each of its outputs: say each
//! warning once, and decide on each flake's settings once. Forward every other
//! method, as a default could differ from what the policy inside does.
use jdix_flake::nix_config::Applied;
use jdix_flake::source::Flake;
use jdix_flake::{Reporter, TrustPolicy};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

/// Drops a warning that it passed on before.
pub struct Report<R> {
    inner: R,
    said: RefCell<BTreeSet<String>>,
}

impl<R> Report<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            said: RefCell::default(),
        }
    }
}

impl<R: Reporter> Reporter for Report<R> {
    fn warn(&self, message: &str) {
        if self.said.borrow_mut().insert(message.to_owned()) {
            self.inner.warn(message);
        }
    }

    fn progress(&self, message: &str) {
        self.inner.progress(message);
    }

    fn debug(&self, message: &str) {
        self.inner.debug(message);
    }
}

/// What a decision was about: the flake, and exactly the settings it asked for.
type Subject = (String, PathBuf, String, BTreeMap<String, String>);

/// Reuses a decision while the same flake asks for the same settings.
pub struct Trust<T> {
    inner: T,
    decided: RefCell<BTreeMap<Subject, Applied>>,
}

impl<T> Trust<T> {
    pub fn new(inner: T) -> Self {
        Self {
            inner,
            decided: RefCell::default(),
        }
    }
}

impl<T: TrustPolicy> TrustPolicy for Trust<T> {
    fn decide(
        &self,
        flake: &Flake,
        settings: &BTreeMap<String, String>,
    ) -> jdix_flake::Result<Applied> {
        let subject = (
            flake.url(),
            flake.root.clone(),
            flake.flake_dir.clone(),
            settings.clone(),
        );
        if let Some(applied) = self.decided.borrow().get(&subject) {
            return Ok(applied.clone());
        }
        let applied = self.inner.decide(flake, settings)?;
        self.decided.borrow_mut().insert(subject, applied.clone());
        Ok(applied)
    }

    fn network_builds(&self, flake: &Flake, derivations: &[String]) -> jdix_flake::Result<()> {
        self.inner.network_builds(flake, derivations)
    }

    fn go_modules(
        &self,
        flake: &Flake,
        requests: &[jdix_nix_build::GoProxyRequest],
    ) -> jdix_flake::Result<bool> {
        self.inner.go_modules(flake, requests)
    }

    fn go_proxy(
        &self,
        flake: &Flake,
        requests: &[jdix_nix_build::GoProxyRequest],
    ) -> jdix_flake::Result<Option<jdix_nix_build::PublicGoProxy>> {
        self.inner.go_proxy(flake, requests)
    }

    fn go_settings(&self) -> jdix_flake::Result<jdix_nix_build::GoSettings> {
        self.inner.go_settings()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    struct Lines(Rc<RefCell<Vec<String>>>);

    impl Reporter for Lines {
        fn warn(&self, message: &str) {
            self.0.borrow_mut().push(format!("warn {message}"));
        }
        fn progress(&self, message: &str) {
            self.0.borrow_mut().push(format!("progress {message}"));
        }
    }

    #[test]
    fn only_warnings_are_said_once() {
        let lines = Rc::new(RefCell::default());
        let report = Report::new(Lines(Rc::clone(&lines)));
        for _ in 0..2 {
            report.warn("a");
            report.progress("p");
        }
        report.warn("b");
        assert_eq!(
            *lines.borrow(),
            ["warn a", "progress p", "progress p", "warn b"]
        );
    }
}
