//! Recorded builds with demand-verified shallow Git trees.
use super::{Extra, LocalBuildReceipt, LocalPackage, RecordedPlan, Target};
use crate::{BuildError, ClosureReport, FlakeClosure, LocalFlake, ShallowGitSources};
use mise_pkg_store::{Client, source::SourceSnapshot};
use std::io::{self, Read};
use std::path::Path;

impl ShallowGitSources<'_> {
    /// Like [LocalFlake::plan_recorded], using the exact trees authenticated
    /// by [LocalFlake::resolve_with_sources_trusted]. Pass its unchanged
    /// selection and the same local snapshot. Every grant must have been
    /// demanded. A manually assembled set of NARs cannot authorize a build.
    /// Review the plan before execution. Only signed-cache keys reach fetch.
    pub fn plan_recorded<R: Read>(
        &self,
        root: &LocalFlake,
        (closure, output): (&FlakeClosure, &str),
        client: &Client,
        directories: (&Path, &Path),
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<RecordedPlan, BuildError> {
        RecordedPlan::prepare(
            root,
            closure,
            Target::Package(output.to_owned()),
            client,
            directories,
            Some(Extra::Git(self)),
            fetch,
        )
    }

    /// Like [Self::plan_recorded], also supplying the trees `fetches`
    /// fetched while evaluating `closure`, as
    /// [LocalFlake::resolve_with_sources_trusted_with_fetches] fetches them.
    /// Restore with [Self::restore_package_with_fetches] and the same trees.
    pub fn plan_recorded_with_fetches<R: Read, F, T: Read>(
        &self,
        root: &LocalFlake,
        (closure, output): (&FlakeClosure, &str),
        client: &Client,
        directories: (&Path, &Path),
        fetches: &crate::LockedFetches<'_, F>,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<RecordedPlan, BuildError>
    where
        F: FnMut(&crate::Request<'_>) -> io::Result<T> + Send,
    {
        let fetched = fetches.plan_sources(closure)?;
        RecordedPlan::prepare_with(
            root,
            closure,
            Target::Package(output.to_owned()),
            client,
            directories,
            (Some(Extra::Git(self)), &fetched),
            fetch,
        )
    }

    /// As [LocalBuildReceipt::replay], after resolving again with current
    /// root and Git approvals. For offline use refuse all transport during
    /// resolution and use only cached packs. No receipt grants access.
    pub fn replay(
        &self,
        receipt: &LocalBuildReceipt,
        root: &LocalFlake,
        package: (&FlakeClosure, &str),
        client: &Client,
        directories: (&Path, &Path),
        destination: (&Path, &Path),
    ) -> Result<ClosureReport, BuildError> {
        self.restore_package(receipt, root, package, client, directories)?
            .relocate(destination.0, destination.1)
    }

    /// As [Self::replay], retaining the verified package for a sandboxed app.
    pub fn restore_package(
        &self,
        receipt: &LocalBuildReceipt,
        root: &LocalFlake,
        package: (&FlakeClosure, &str),
        client: &Client,
        directories: (&Path, &Path),
    ) -> Result<LocalPackage, BuildError> {
        receipt.restore_package_with_policy(
            root,
            package,
            client,
            directories,
            Some(Extra::Git(self)),
        )
    }

    /// As [Self::restore_package], for a package recorded by
    /// [Self::plan_recorded_with_fetches]. Supply the same fetched trees.
    pub fn restore_package_with_fetches<F, T: Read>(
        &self,
        receipt: &LocalBuildReceipt,
        root: &LocalFlake,
        package: (&FlakeClosure, &str),
        client: &Client,
        (directories, fetches): ((&Path, &Path), &crate::LockedFetches<'_, F>),
    ) -> Result<LocalPackage, BuildError>
    where
        F: FnMut(&crate::Request<'_>) -> io::Result<T> + Send,
    {
        let fetched = fetches.plan_sources(package.0)?;
        receipt.restore_package_with(
            root,
            package,
            client,
            directories,
            (Some(Extra::Git(self)), &fetched),
        )
    }

    /// As [RecordedPlan::for_source], for a separately approved producer
    /// inside [LocalFlake::resolve_with_sources_trusted]. Only grants
    /// demanded so far are bound. Before the first Git demand, use
    /// [RecordedPlan::for_source] directly.
    pub fn plan_source<R: Read>(
        &self,
        root: &LocalFlake,
        producer: &FlakeClosure,
        client: &Client,
        directories: (&Path, &Path),
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<RecordedPlan, BuildError> {
        RecordedPlan::prepare(
            root,
            producer,
            Target::source(producer)?,
            client,
            directories,
            Some(Extra::Git(self)),
            fetch,
        )
    }

    /// Like [Self::plan_source], also supplying the trees `fetches` fetched
    /// while evaluating, inside
    /// [LocalFlake::resolve_with_sources_trusted_with_fetches]. Replay with
    /// [Self::replay_source_with_fetches] and the same trees.
    pub fn plan_source_with_fetches<R: Read, F, T: Read>(
        &self,
        root: &LocalFlake,
        producer: &FlakeClosure,
        client: &Client,
        (directories, fetches): ((&Path, &Path), &crate::LockedFetches<'_, F>),
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<RecordedPlan, BuildError>
    where
        F: FnMut(&crate::Request<'_>) -> io::Result<T> + Send,
    {
        let fetched = fetches.plan_sources(producer)?;
        RecordedPlan::prepare_with(
            root,
            producer,
            Target::source(producer)?,
            client,
            directories,
            (Some(Extra::Git(self)), &fetched),
            fetch,
        )
    }

    /// As [LocalBuildReceipt::replay_source], in a fresh producer callback
    /// with the same demanded pins and a separate producer approval.
    pub fn replay_source(
        &self,
        receipt: &LocalBuildReceipt,
        root: &LocalFlake,
        producer: &FlakeClosure,
        client: &Client,
        directories: (&Path, &Path),
    ) -> Result<SourceSnapshot, BuildError> {
        let (plan, result) = receipt.restore(
            root,
            producer,
            Target::source(producer)?,
            client,
            directories,
            Some(Extra::Git(self)),
        )?;
        plan.capture_source(&result.closure)
    }

    /// As [Self::replay_source], for a producer recorded by
    /// [Self::plan_source_with_fetches]. Supply the same fetched trees.
    pub fn replay_source_with_fetches<F, T: Read>(
        &self,
        receipt: &LocalBuildReceipt,
        root: &LocalFlake,
        producer: &FlakeClosure,
        client: &Client,
        (directories, fetches): ((&Path, &Path), &crate::LockedFetches<'_, F>),
    ) -> Result<SourceSnapshot, BuildError>
    where
        F: FnMut(&crate::Request<'_>) -> io::Result<T> + Send,
    {
        let fetched = fetches.plan_sources(producer)?;
        let (plan, result) = receipt.restore_with(
            root,
            producer,
            Target::source(producer)?,
            client,
            directories,
            (Some(Extra::Git(self)), &fetched),
        )?;
        plan.capture_source(&result.closure)
    }
}
