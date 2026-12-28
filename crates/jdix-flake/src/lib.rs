//! Flake orchestration over mise-pkg's evaluator, builder and store: open a
//! flake, fetch its inputs, resolve an installable, substitute or build it,
//! relocate it into a private prefix, keep GC roots, and capture dev-shell
//! environments.
//!
//! jdix uses it today; mise's own flake pipeline is meant to move onto it.
//! So the crate reads no configuration files or environment variables of its
//! own, prompts for nothing and prints nothing. Callers pass [Settings], a
//! [Reporter] for warnings and progress, and a [TrustPolicy] for a flake's
//! `nixConfig`. Calls are blocking.
#![cfg(any(target_os = "linux", target_os = "macos"))]

pub mod batch;
pub mod cache;
pub mod devenv;
mod failure;
pub mod flakeref;
pub mod fs;
mod imports;
#[cfg(feature = "http")]
pub use jdix_http as http;
mod memory;
pub use jdix_nix_build::MaxJobs;
#[cfg(test)]
mod checkout_tests;
pub mod metadata;
mod narinfos;
pub mod nix_config;
pub mod old_builds;
pub mod outputs;
mod projects;
pub mod realise;
mod remotes;
pub mod share;
mod shared_inputs;
mod shortcut;
pub mod source;
pub mod store;
pub mod transport;
mod waiting;

use jdix_core::redact;
use std::fmt;
use std::io;
use std::path::PathBuf;

pub use realise::Session;

/// A failure. Messages follow upstream Nix's wording where one exists.
#[derive(Debug)]
pub enum Error {
    /// Anything that went wrong.
    Msg(String),
    /// Something this crate refuses on purpose. The text completes
    /// "does not support ...".
    Unsupported(String),
}

impl Error {
    pub fn msg(text: impl Into<String>) -> Self {
        Self::Msg(text.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Msg(m) => f.write_str(m),
            Self::Unsupported(m) => write!(f, "does not support {m}"),
        }
    }
}

impl std::error::Error for Error {}

macro_rules! from_display {
    ($($t:ty),*) => {$(
        impl From<$t> for Error {
            fn from(err: $t) -> Self {
                Self::Msg(err.to_string())
            }
        }
    )*};
}
from_display!(
    io::Error,
    serde_json::Error,
    jdix_nix_build::BuildError,
    jdix_store::Error,
    jdix_nix_eval::Error
);

pub type Result<T> = std::result::Result<T, Error>;

/// Everything the caller decides. The crate reads nothing else.
#[derive(Clone)]
pub struct Settings {
    /// The store root: private prefixes, roots and receipts. It must be a
    /// private directory, and short: relocated paths must fit in the bytes of
    /// `/nix/store/<hash>-<name>`.
    pub root: PathBuf,
    /// Downloaded sources. Deletable at any time.
    pub cache_dir: PathBuf,
    /// Binary caches, in order. `file://` caches are read directly.
    pub substituters: Vec<String>,
    /// `name:base64` Ed25519 keys that may sign narinfos.
    pub trusted_public_keys: Vec<String>,
    /// Never touch the network.
    pub offline: bool,
    /// Seconds.
    pub connect_timeout: u64,
    /// The Nix system to evaluate for; the host's when `None`.
    pub system: Option<String>,
    /// Report a dirty Git tree.
    pub warn_dirty: bool,
    /// Tunnel downloads through this proxy. The crate reads no proxy
    /// variables itself.
    #[cfg(feature = "http")]
    pub proxy: Option<http::Proxy>,
    /// The directory `~/` in a flake reference names. `None` refuses `~/`.
    pub home: Option<PathBuf>,
    /// Parallelism exposed as `NIX_BUILD_CORES` (`0` = every CPU, as in Nix).
    /// `None` shares the CPUs between the builds that run at once, and gives
    /// development shells every CPU.
    pub cores: Option<u32>,
    /// `host[:port]=token` entries from `access-tokens`. A token is sent as
    /// `Authorization: Bearer <token>` only on HTTPS requests whose host (and
    /// port, when given) matches exactly. That includes requests for a URL
    /// that a project's lockfile chose. Never logged, forwarded on a redirect,
    /// or written to a lock or cache.
    pub access_tokens: Vec<String>,
    /// Policy for opportunistic automatic garbage collection of unrooted prefixes.
    pub auto_gc: store::AutoGcPolicy,
}

impl Settings {
    /// Default settings for `root` and `cache_dir` with no configured
    /// substituters, keys, proxy, or access tokens.
    ///
    /// Using this constructor instead of a struct literal keeps callers
    /// compatible whether or not the `http` feature is enabled.
    pub fn new(root: PathBuf, cache_dir: PathBuf) -> Self {
        Self {
            root,
            cache_dir,
            substituters: Vec::new(),
            trusted_public_keys: Vec::new(),
            offline: false,
            connect_timeout: 0,
            system: None,
            warn_dirty: false,
            #[cfg(feature = "http")]
            proxy: None,
            home: None,
            cores: None,
            access_tokens: Vec::new(),
            auto_gc: store::AutoGcPolicy::default(),
        }
    }
}

impl fmt::Debug for Settings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let substituters: Vec<_> = self.substituters.iter().map(|s| redact::url(s)).collect();
        let mut s = f.debug_struct("Settings");
        s.field("root", &self.root)
            .field("cache_dir", &self.cache_dir)
            .field("substituters", &substituters)
            .field("trusted_public_keys", &self.trusted_public_keys)
            .field("offline", &self.offline)
            .field("connect_timeout", &self.connect_timeout)
            .field("system", &self.system)
            .field("warn_dirty", &self.warn_dirty);
        #[cfg(feature = "http")]
        s.field("proxy", &self.proxy);
        s.field("home", &self.home)
            .field("cores", &self.cores)
            .field("access_tokens", &self.access_tokens.len())
            .field("auto_gc", &self.auto_gc)
            .finish()
    }
}

/// Where warnings and progress go. The default discards everything.
pub trait Reporter {
    /// Something the user should see: a dirty tree, an ignored setting.
    fn warn(&self, _message: &str) {}
    /// Whether the user gets to see each [Self::replaced_input]. By default they don't, and
    /// a flake whose lock has an input from another source than declared is refused with
    /// an error that names both sources.
    fn shows_replaced_inputs(&self) -> bool {
        false
    }
    /// Whether [Self::replaced_input] also shows an input with a pin of its own that a
    /// flake below the root has follow another one. Only evaluation finds these, so what
    /// the user has seen about another lock doesn't cover them. Without this, such a lock
    /// is refused. Asked only with [Self::shows_replaced_inputs], which is the default.
    fn shows_separate_inputs(&self) -> bool {
        self.shows_replaced_inputs()
    }
    /// An input that a lock has from another source than its flake declares, or their
    /// number. Evaluation uses it, and nothing else tells the user. Called only with
    /// [Self::shows_replaced_inputs]. The default is [Self::warn].
    fn replaced_input(&self, message: &str) {
        self.warn(message);
    }
    /// What is about to happen: derivations to build.
    fn progress(&self, _message: &str) {}
    /// Detail for `-v`.
    fn debug(&self, _message: &str) {}
}

/// Discards every report.
pub struct Quiet;

impl Reporter for Quiet {}

/// Decides which of a flake's `nixConfig` settings apply. It gets the
/// opened flake, for its project root, and every literal setting as text,
/// and returns what to apply. The crate applies nothing on its own.
///
/// [Session::evaluate_packages] opens a flake without settings ahead of its
/// turn, and decides again on its turn. So without settings there is nothing
/// to ask or say, and the answer should not change.
pub trait TrustPolicy {
    fn decide(
        &self,
        flake: &source::Flake,
        settings: &std::collections::BTreeMap<String, String>,
    ) -> Result<nix_config::Applied>;

    /// Whether a build of `flake` may ask the public Go proxy
    /// (`proxy.golang.org`) for the modules of all `requests`. The proxy learns
    /// their names and versions, which can be private, and so does
    /// `storage.googleapis.com`, where it keeps large modules. Nothing has been
    /// sent for them yet. `true` allows exactly these for this run. Anything else stops
    /// the build, with the error if there is one. The default allows nothing.
    fn go_modules(
        &self,
        _flake: &source::Flake,
        _requests: &[jdix_nix_build::GoProxyRequest],
    ) -> Result<bool> {
        Ok(false)
    }

    /// Whether the builders of `derivations` may run for `flake`: fixed outputs
    /// that jdix can't fetch itself, and that no store or cache has. They run in
    /// the sandbox, but with network access, so they can send their inputs
    /// anywhere. None of them has started. An error stops the build, and should
    /// name them. The default allows none.
    fn network_builds(&self, _flake: &source::Flake, derivations: &[String]) -> Result<()> {
        Err(Error::msg(format!(
            "these builders need network access, which the program that uses jdix does not allow:\n  {}",
            derivations.join("\n  ")
        )))
    }

    /// Like [Self::network_builds], for `derivations` that evaluation reads. The
    /// user may not expect a command to build these.
    fn network_builds_in_evaluation(
        &self,
        flake: &source::Flake,
        derivations: &[String],
    ) -> Result<()> {
        self.network_builds(flake, derivations)
    }

    /// Which modules of `requests` a build of `flake` may ask the public Go proxy
    /// for. `None` or an error stops the build, and so does a list without one
    /// that the build requires. Nothing has been sent for them yet, and the name
    /// of a module that the list lacks never is.
    ///
    /// The default is all of them, if [Self::go_settings] keep none private and
    /// [Self::go_modules] returns true. A host that asks nobody can return
    /// [jdix_nix_build::GoSettings::approve] here instead.
    fn go_proxy(
        &self,
        flake: &source::Flake,
        requests: &[jdix_nix_build::GoProxyRequest],
    ) -> Result<Option<jdix_nix_build::PublicGoProxy>> {
        let modules = requests
            .iter()
            .flat_map(jdix_nix_build::GoProxyRequest::modules);
        let checked = self.go_settings()?.check(modules);
        checked.map_err(|refusal| Error::msg(refusal.to_string()))?;
        let allowed = self.go_modules(flake, requests)?;
        Ok(allowed.then(|| jdix_nix_build::PublicGoProxy::for_requests(requests)))
    }

    /// The Go settings that keep modules from the public proxy. A build checks
    /// all modules against them before it asks [Self::go_modules], whose yes
    /// does not overrule them. The default is what the environment and the
    /// `go env -w` file of the user have, see
    /// [jdix_nix_build::GoSettings::from_env]. A policy with approvals that do
    /// overrule them returns [jdix_nix_build::GoSettings::default] here, and
    /// checks the other modules in [Self::go_modules].
    fn go_settings(&self) -> Result<jdix_nix_build::GoSettings> {
        Ok(jdix_nix_build::GoSettings::from_env()?)
    }
}

/// Applies no flake setting.
pub struct TrustNothing;

impl TrustPolicy for TrustNothing {
    fn decide(
        &self,
        _flake: &source::Flake,
        _settings: &std::collections::BTreeMap<String, String>,
    ) -> Result<nix_config::Applied> {
        Ok(nix_config::Applied::default())
    }
}
