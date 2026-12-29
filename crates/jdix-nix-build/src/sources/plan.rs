use crate::closure::{Goal, LocalInputs};
use crate::sources::SourceNar;
use crate::{
    BuildDirs, BuildError, ClosureOptions, ClosurePlan, FixedOutputNars, LocalFlake, PlanOptions,
};
use jdix_nix_eval::verified::FlakeClosure;
use jdix_store::{Client, identity};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::{self, Read};

impl LocalFlake {
    /// Plan a Linux or macOS build from the unchanged [FlakeClosure] evaluated from
    /// this snapshot. The caller must authenticate the snapshot and closure.
    ///
    /// Reuse the evaluator's filtered and copied subpath NARs and the whole
    /// snapshot for `src = self` or a copy of the whole root (`src = ./.`).
    /// No source files are reopened. Pass [PlanOptions] for evaluation-fetched
    /// trees, explicit public Go module approvals, or demand-verified shallow
    /// Git trees. [ClosurePlan::new] verifies each needed archive against its
    /// declared store identity and handles cache lookups for the other inputs.
    /// Its directory and transport requirements apply. No builder runs here.
    pub fn plan<R: Read>(
        &self,
        closure: &FlakeClosure,
        output: Option<&str>,
        client: &Client,
        dirs: BuildDirs<'_>,
        options: PlanOptions<'_>,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<ClosurePlan, BuildError> {
        if let Some(trees) = options.shallow_git {
            trees.verify_selection(self, closure, false)?;
        }
        let fetched = options.plan_sources(self, closure)?;
        let mut sources = self.source_nars(closure)?;
        for (path, nar) in fetched {
            sources.entry(path).or_insert(nar);
        }
        ClosurePlan::for_goal(
            closure,
            Goal::Package(output),
            client,
            dirs.as_tuple(),
            LocalInputs {
                sources: Cow::Owned(sources),
                git: options.shallow_git,
                fixed_nars: &FixedOutputNars::default(),
                public_go_proxy: options.public_go_proxy,
                sandboxed: true,
                cores: options.cores,
                max_jobs: options.max_jobs,
                fixed_builders: options.fixed_builders,
                recorded: &[],
                narinfos: None,
                signed_store: options.signed_store,
                shared_inputs: options.shared_inputs,
                present: options.present,
                earlier: options.earlier,
                restoring: None,
            },
            fetch,
        )
    }

    /// Like [Self::plan], including explicitly supplied NARs for recursive
    /// fixed outputs after cache misses. See [ClosureOptions::with_fixed_nars].
    pub fn plan_with_fixed_nars<R: Read>(
        &self,
        closure: &FlakeClosure,
        output: Option<&str>,
        client: &Client,
        dirs: BuildDirs<'_>,
        fixed_nars: &FixedOutputNars<'_>,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<ClosurePlan, BuildError> {
        let sources = self.plan_sources(closure)?;
        ClosurePlan::new(
            closure,
            output,
            client,
            dirs,
            ClosureOptions::new()
                .with_sources(&sources)
                .with_fixed_nars(fixed_nars),
            fetch,
        )
    }

    // As [Self::source_nars], for functions that take bytes. This loads the snapshot if
    // the closure uses a copy of all of it.
    pub(crate) fn plan_sources<'a>(
        &'a self,
        closure: &'a FlakeClosure,
    ) -> Result<BTreeMap<String, &'a [u8]>, BuildError> {
        self.source_nars(closure)?
            .into_iter()
            .map(|(path, nar)| match nar.bytes() {
                Some(nar) => Ok((path, nar)),
                // Only the snapshot can be in a file.
                None => Ok((path, self.try_nar()?)),
            })
            .collect()
    }

    /// The generated sources of `closure`, and the snapshot for each copy of all of it.
    pub(crate) fn source_nars<'a>(
        &'a self,
        closure: &'a FlakeClosure,
    ) -> Result<BTreeMap<String, SourceNar<'a>>, BuildError> {
        let mut sources: BTreeMap<_, _> = closure
            .generated_sources
            .iter()
            .map(|(path, nar)| (path.clone(), SourceNar::from(nar.as_slice())))
            .collect();
        let missing: Vec<_> = closure
            .sources
            .iter()
            .filter(|path| {
                !sources.contains_key(*path)
                    && !closure.derivations.contains_key(*path)
                    && !closure.source_derivations.contains_key(*path)
                    && !closure.generated_texts.contains_key(*path)
            })
            .collect();
        if missing.is_empty() {
            return Ok(sources);
        }
        // Any other source may be a whole copy of the snapshot: `src = ./.`
        // names it "source", builtins.path may name it anything, and a copy
        // of a copy takes the previous store base name. A store path fixes
        // both the name and the NAR digest, so check each by its own name.
        let digest = self.nar_digest()?;
        for path in missing {
            let name = &crate::derivation::store::store_name(path)?[33..];
            if identity::nar(name, digest, &[])? == *path {
                sources.insert(path.clone(), self.source_nar());
            }
        }
        Ok(sources)
    }
}
