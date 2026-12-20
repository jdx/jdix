use crate::{Availability, PackageRequest, Provider, Selection, select_group};

/// Source constraints for one group of packages.
#[derive(Clone, Copy, Debug)]
pub struct GroupPolicy<'a> {
    /// Restrict both lock replay and fresh solves to this provider when set.
    pub explicit: Option<Provider>,
    /// Ordered candidates for a fresh automatic solve. There are no implicit
    /// candidates. Include [Provider::Nix] here to opt in to automatic Nix
    /// selection. Changing the order does not invalidate a compatible lock.
    pub preference: &'a [Provider],
}

/// Which rule determined the candidates, even when all were unsupported.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SelectionReason {
    /// Reused a verified lock, possibly for an explicitly requested provider.
    Locked,
    /// Considered only the explicit provider.
    Explicit,
    /// Tried fresh candidates in preference order.
    Preference,
}

impl GroupPolicy<'_> {
    /// Choose a plan for the entire group without installing it.
    ///
    /// A lock for a different explicit provider is ignored. For any other
    /// lock, `compatible` must check the target and the complete request using
    /// provider-specific version and output rules. Only return `Ok(false)` for
    /// a known mismatch, such as a changed request. A missing pinned artifact
    /// or failed integrity check is an error. For a compatible lock, `verify`
    /// must validate the exact pins. Success returns the original plan.
    ///
    /// For fresh solves, `eligible` checks whether the provider can target this
    /// platform before `solve` sees the group. [Availability::Unsupported] from
    /// either callback records the reason in [Selection::skipped]. Errors from
    /// any callback stop selection immediately. A later installation failure
    /// must also be propagated without trying another provider.
    pub fn select<T, E>(
        &self,
        requests: &[PackageRequest],
        locked: Option<(Provider, T)>,
        compatible: impl FnOnce(Provider, &[PackageRequest], &T) -> Result<bool, E>,
        verify: impl FnOnce(Provider, &[PackageRequest], &T) -> Result<(), E>,
        mut eligible: impl FnMut(Provider) -> Result<Availability<()>, E>,
        mut solve: impl FnMut(Provider, &[PackageRequest]) -> Result<Availability<T>, E>,
    ) -> Result<(SelectionReason, Selection<T>), E> {
        if let Some((provider, plan)) = locked
            && self.explicit.is_none_or(|source| source == provider)
            && compatible(provider, requests, &plan)?
        {
            verify(provider, requests, &plan)?;
            return Ok((
                SelectionReason::Locked,
                Selection {
                    selected: Some((provider, plan)),
                    skipped: Vec::new(),
                },
            ));
        }

        let (reason, candidates) = match &self.explicit {
            Some(provider) => (SelectionReason::Explicit, std::slice::from_ref(provider)),
            None => (SelectionReason::Preference, self.preference),
        };
        let selection = select_group(candidates, |provider| match eligible(provider)? {
            Availability::Available(()) => solve(provider, requests),
            Availability::Unsupported(reason) => Ok(Availability::Unsupported(reason)),
        })?;
        Ok((reason, selection))
    }
}
