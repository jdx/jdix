//! What a plan would ask the public Go proxy for, so that a host can decide
//! before anything is sent.

use super::{BuildError, GoModule, PublicGoProxy};
use std::collections::BTreeSet;

/// The modules that one fixed output would get from the public Go proxy
/// (`proxy.golang.org`), which learns the name and version of each. So does
/// `storage.googleapis.com` for large modules.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct GoProxyRequest {
    drv: String,
    go_sum: Option<Vec<u8>>,
    modules: BTreeSet<GoModule>,
    /// The paths that `go.mod` requires, if that says what is needed.
    required: Option<BTreeSet<String>>,
}

impl GoProxyRequest {
    pub(in crate::derivation::fixed) fn new(
        drv: String,
        go_sum: Option<Vec<u8>>,
        modules: BTreeSet<GoModule>,
        required: Option<BTreeSet<String>>,
    ) -> Self {
        Self {
            drv,
            go_sum,
            modules,
            required,
        }
    }

    /// The full `.drv` path of the fixed output.
    pub fn drv(&self) -> &str {
        &self.drv
    }

    /// The exact bytes of the `go.sum` that lists [Self::modules], as in
    /// nixpkgs' `buildGoModule`. `None` for a derivation that names its one
    /// module itself, as those of gomod2nix do.
    pub fn go_sum(&self) -> Option<&[u8]> {
        self.go_sum.as_deref()
    }

    /// The path and version of every module that may be asked for, sorted.
    /// With a `go.sum` these are all that it lists, also those of which it has
    /// only the `go.mod` hash. Never empty.
    pub fn modules(&self) -> impl Iterator<Item = (&str, &str)> {
        self.modules.iter().map(GoModule::parts)
    }

    /// Those of [Self::modules] with a path that the `go.mod` of the project
    /// requires. The others can be old lines of the `go.sum`, or have only a
    /// `go.mod` file that Go reads. All of them, if this cannot be told, as with
    /// `proxyVendor`.
    ///
    /// This is only for telling people what is needed. An approval is always for
    /// all of [Self::modules]: a policy that checks only the required ones and
    /// returns true approves every listed one, and the proxy may learn its name.
    /// So name the others to whoever decides.
    pub fn required(&self) -> impl Iterator<Item = (&str, &str)> {
        self.modules().filter(|(path, _)| {
            let required = self.required.as_ref();
            required.is_none_or(|required| required.contains(*path))
        })
    }
}

/// Every module version that the text of a `go.sum` lists.
pub(in crate::derivation::fixed) fn listed(
    go_sum: &[u8],
) -> Result<BTreeSet<GoModule>, BuildError> {
    let text = std::str::from_utf8(go_sum)
        .map_err(|_| BuildError::Invalid("go.sum is not UTF-8".into()))?;
    Ok(GoModule::pins(text, |_| true)?.into_keys().collect())
}

impl PublicGoProxy {
    /// Approve every module version that this `go.sum` lists, `/go.mod` lines
    /// included. The proxy may learn all of these names, so call this only for
    /// a file that somebody allowed. The file itself cannot give permission.
    pub fn from_go_sum(go_sum: &[u8]) -> Result<Self, BuildError> {
        Ok(Self {
            approved: listed(go_sum)?,
            ..Self::default()
        })
    }

    /// Approve nothing, but plan fetches of Go modules instead of refusing
    /// them. [crate::RecordedPlan::realize_trusted_asking] then asks the host
    /// about all of them, and any other way to run the plan refuses them.
    /// It also lets a receipt with such fetches be restored, which sends
    /// nothing.
    pub fn undecided() -> Self {
        Self {
            undecided: true,
            ..Self::default()
        }
    }

    /// The path and version of every approved module, sorted.
    pub fn modules(&self) -> impl Iterator<Item = (&str, &str)> {
        self.approved.iter().map(GoModule::parts)
    }

    /// Whether every module of the request is approved.
    pub(crate) fn covers(&self, request: &GoProxyRequest) -> bool {
        request.modules.is_subset(&self.approved)
    }

    /// Approve what the host allowed.
    pub(crate) fn approve(&mut self, request: &GoProxyRequest) {
        self.approved.extend(request.modules.iter().cloned());
    }
}
