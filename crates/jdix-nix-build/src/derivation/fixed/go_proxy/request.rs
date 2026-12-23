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

    /// One for these modules, of whose paths `go.mod` requires some.
    #[cfg(test)]
    pub(crate) fn of(modules: &[(&str, &str)], required: Option<&[&str]>) -> Self {
        let modules = modules.iter();
        let modules = modules.map(|(path, version)| GoModule::new(path, version).unwrap());
        let required = required.map(|paths| paths.iter().map(|path| (*path).into()).collect());
        Self::new("x.drv".into(), None, modules.collect(), required)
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
    /// A yes from [crate::RecordedPlan::realize_trusted_asking] is for all of
    /// [Self::modules], so name the others to whoever decides. With
    /// [crate::RecordedPlan::realize_trusted_choosing] the host can leave the
    /// others out, and then the proxy never learns their names.
    pub fn required(&self) -> impl Iterator<Item = (&str, &str)> {
        let modules = self.modules.iter();
        modules
            .filter(|module| self.requires(module))
            .map(GoModule::parts)
    }

    fn requires(&self, module: &GoModule) -> bool {
        let required = self.required.as_ref();
        required.is_none_or(|required| required.contains(&module.path))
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
    /// about all of them, as [crate::RecordedPlan::realize_trusted_choosing]
    /// does, and any other way to run the plan refuses them.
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

    /// Approve every module of these requests.
    pub fn for_requests(requests: &[GoProxyRequest]) -> Self {
        Self {
            approved: requests.iter().flat_map(|r| &r.modules).cloned().collect(),
            ..Self::default()
        }
    }

    /// Whether every module that the request certainly needs is approved.
    pub(crate) fn has_required(&self, request: &GoProxyRequest) -> bool {
        let mut modules = request.modules.iter();
        modules.all(|module| self.approved.contains(module) || !request.requires(module))
    }

    /// Approve what the host `allowed` of the request, and no other module.
    pub(crate) fn approve(&mut self, request: &GoProxyRequest, allowed: &Self) {
        let both = request.modules.intersection(&allowed.approved);
        self.approved.extend(both.cloned());
    }
}
