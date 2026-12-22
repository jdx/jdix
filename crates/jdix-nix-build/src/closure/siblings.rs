//! Which uncached fixed outputs can be fetched. A plan asks this of the
//! derivations with one output path, to choose among them, and in the same way
//! of a fixed output that a dependency fetcher reads its lockfile from.

use super::{Cache, CacheTransport, Derivations, FixedOutputNars, STORE, base, local_file};
use crate::derivation::{
    Download, MAX_MIRRORS, read_list, validate_store_build_json, write_text_mirrors,
};
use crate::{BuildError, Input, PublicGoProxy, ShallowGitSources};
use BuildError::{Invalid, Unsupported};
use jdix_store::derivation::FixedHash;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

/// The mirrors list a fetcher expands its `mirror://` URLs with.
pub(super) struct MirrorList {
    pub(super) input: Input,
    /// Base name of its store path.
    pub(super) name: String,
    pub(super) text: Vec<u8>,
    pub(super) origin: MirrorOrigin,
}

pub(super) enum MirrorOrigin {
    LocalSource,
    Cached,
    Inline,
}

/// What a supported fetcher reads. All of it is available, provided that
/// [Self::fixed] can be fetched.
pub(super) struct Reads<'a> {
    pub(super) mirrors: Option<Rc<MirrorList>>,
    /// Derivation outputs, as the full `.drv` path and the output's name.
    pub(super) outputs: Vec<(&'a str, &'a str)>,
    /// The derivations among them that must be fetched too, with the output
    /// path.
    fixed: Vec<(&'a str, &'a str)>,
}

type Checked<'a> = Result<Rc<Reads<'a>>, String>;
type Sources<'s> = Cow<'s, BTreeMap<String, &'s [u8]>>;

/// How far the plan is.
pub(super) struct PlanState<'p, 'a> {
    /// The supplied archives that the plan uses, by output path.
    pub(super) supplied: &'p BTreeMap<&'a str, (FixedHash, &'a [u8])>,
    /// The needed fixed outputs, or why a fetcher is unsupported.
    pub(super) needed: &'p BTreeMap<&'a str, Result<Download, String>>,
    /// The output paths that have a chosen derivation.
    pub(super) chosen: &'p BTreeSet<&'a str>,
    /// The needed derivations of every other output path.
    pub(super) by_out: &'p BTreeMap<&'a str, Vec<&'a str>>,
}

/// Decides which fixed outputs can be fetched in one state of the plan.
pub(super) struct Siblings<'p, 'a, 's> {
    derivations: &'a Derivations<'a>,
    fixed_nars: &'a FixedOutputNars<'a>,
    git: Option<&'s ShallowGitSources<'s>>,
    public_go_proxy: Option<&'a PublicGoProxy>,
    state: PlanState<'p, 'a>,
    /// What [Self::reads] found, and the mirrors lists it read.
    checked: BTreeMap<&'a str, Checked<'a>>,
    lists: BTreeMap<Input, Rc<MirrorList>>,
}

impl<'p, 'a, 's> Siblings<'p, 'a, 's> {
    pub(super) fn new(
        derivations: &'a Derivations<'a>,
        fixed_nars: &'a FixedOutputNars<'a>,
        git: Option<&'s ShallowGitSources<'s>>,
        public_go_proxy: Option<&'a PublicGoProxy>,
        state: PlanState<'p, 'a>,
    ) -> Self {
        Self {
            derivations,
            fixed_nars,
            git,
            public_go_proxy,
            state,
            checked: BTreeMap::new(),
            lists: BTreeMap::new(),
        }
    }

    /// What `drv` reads if it can be fetched, or why it cannot. The fixed
    /// outputs it reads are held to the same rule, each through its own
    /// derivation or a needed one with the same output path.
    pub(super) fn check<T: CacheTransport>(
        &mut self,
        drv: &'a str,
        sources: &mut Sources<'s>,
        cache: &mut Cache<'_, T>,
    ) -> Result<Checked<'a>, BuildError> {
        // Collect what it could depend on. Siblings can make this cyclic, so
        // the usable ones are then found from the leaves up.
        let mut reached = vec![drv];
        let mut seen = BTreeSet::from([drv]);
        let mut next = 0;
        while let Some(&drv) = reached.get(next) {
            next += 1;
            let Ok(reads) = self.reads(drv, sources, cache)? else {
                continue;
            };
            for &(src_drv, out_path) in &reads.fixed {
                if self.state.chosen.contains(out_path) {
                    continue;
                }
                let siblings = self.state.by_out.get(out_path).into_iter().flatten();
                reached.extend(
                    std::iter::once(src_drv)
                        .chain(siblings.copied())
                        .filter(|drv| seen.insert(*drv)),
                );
            }
        }
        let mut usable = BTreeSet::new();
        loop {
            let before = usable.len();
            for drv in reached.iter().rev() {
                if let Ok(reads) = &self.checked[drv]
                    && reads.fixed.iter().all(|read| self.met(read, &usable))
                {
                    usable.insert(*drv);
                }
            }
            if usable.contains(drv) {
                return Ok(self.checked[drv].clone());
            }
            if usable.len() == before {
                break;
            }
        }
        // Follow the first unusable source to the one with its own reason. A
        // derivation's inputs are acyclic, so this ends.
        let mut cause = drv;
        loop {
            match &self.checked[cause] {
                Err(reason) if cause == drv => return Ok(Err(reason.clone())),
                Err(reason) => return Ok(Err(format!("{drv}: src {reason}"))),
                Ok(reads) => {
                    let unmet = reads.fixed.iter().find(|read| !self.met(read, &usable));
                    cause = unmet.expect("an unusable fetcher lacks a source").0;
                }
            }
        }
    }

    fn met(&self, &(drv, out_path): &(&'a str, &'a str), usable: &BTreeSet<&str>) -> bool {
        let siblings = self.state.by_out.get(out_path).into_iter().flatten();
        self.state.chosen.contains(out_path)
            || usable.contains(drv)
            || siblings.into_iter().any(|drv| usable.contains(drv))
    }

    /// What `drv` reads, or why it cannot be fetched whatever the state of the
    /// fixed outputs it reads.
    fn reads<T: CacheTransport>(
        &mut self,
        drv: &'a str,
        sources: &mut Sources<'s>,
        cache: &mut Cache<'_, T>,
    ) -> Result<Checked<'a>, BuildError> {
        if let Some(checked) = self.checked.get(drv) {
            return Ok(checked.clone());
        }
        let parsed;
        let recipe = match self.state.needed.get(drv) {
            Some(recipe) => recipe,
            // Only a derivation that is needed has to be valid.
            None => {
                parsed = self
                    .derivations
                    .recipe(drv, self.public_go_proxy)
                    .unwrap_or_else(|e| {
                        Err(match e {
                            Unsupported(reason) => reason,
                            e => e.to_string(),
                        })
                    });
                &parsed
            }
        };
        let checked = match recipe {
            Ok(download) => self.available(drv, download, sources, cache)?.map(Rc::new),
            Err(reason) => Err(reason.clone()),
        };
        self.checked.insert(drv, checked.clone());
        Ok(checked)
    }

    fn available<T: CacheTransport>(
        &mut self,
        drv: &'a str,
        download: &Download,
        sources: &mut Sources<'s>,
        cache: &mut Cache<'_, T>,
    ) -> Result<Result<Reads<'a>, String>, BuildError> {
        let mirrors = match download.mirrors() {
            None => None,
            Some((input, name)) => match self.mirrors(drv, input, name, sources, cache)? {
                Ok(list) => Some(list),
                Err(reason) => return Ok(Err(reason)),
            },
        };
        // An unusable mirrors list leaves the choice to a sibling, as the
        // download is hash-checked whichever one is used.
        match download.has_url(mirrors.as_ref().map(|list| list.text.as_slice())) {
            Ok(true) => {}
            Ok(false) => {
                return Ok(Err(format!(
                    "{drv} has no HTTPS URL to download after expanding mirrors"
                )));
            }
            Err(Invalid(e)) => return Ok(Err(format!("{drv}: {e}"))),
            Err(e) => return Err(e),
        }
        let mut reads = Reads {
            mirrors,
            outputs: Vec::new(),
            fixed: Vec::new(),
        };
        // Each source, such as the one with the lockfile, must be supplied,
        // generated or cached, or an input derivation's output that is cached,
        // supplied, fetchable or buildable.
        for input in download.sources() {
            match input {
                Input::Source(src) => {
                    let path = format!("{STORE}{src}");
                    if !self.has_source(&path, sources, cache)? {
                        return Ok(Err(format!(
                            "source {path} of {drv} is not in the binary cache"
                        )));
                    }
                }
                Input::Output {
                    drv: src_drv,
                    output,
                } => {
                    let edge = self.derivations.edges[drv]
                        .drvs
                        .iter()
                        .find_map(|(drv, names)| {
                            let name = names.iter().find(|name| *name == output)?;
                            (base(drv) == src_drv).then_some((drv.as_str(), name.as_str()))
                        });
                    let Some((src_drv, output)) = edge else {
                        return Ok(Err(format!("{drv}: missing src derivation {src_drv}")));
                    };
                    let out_path = self.derivations.output(src_drv, output)?;
                    reads.outputs.push((src_drv, output));
                    if self.fixed_nars.0.contains_key(out_path) || cache.probe(out_path)? {
                        continue;
                    }
                    if self.derivations.is_fixed(src_drv) {
                        reads.fixed.push((src_drv, out_path));
                    } else if !self.buildable(src_drv) {
                        return Ok(Err(format!(
                            "{drv}: src {src_drv} is neither cached nor buildable"
                        )));
                    }
                }
            }
        }
        Ok(Ok(reads))
    }

    fn has_source<T: CacheTransport>(
        &self,
        path: &str,
        sources: &mut Sources<'s>,
        cache: &mut Cache<'_, T>,
    ) -> Result<bool, BuildError> {
        let closure = self.derivations.closure;
        if closure.source_derivations.contains_key(path)
            || closure.generated_texts.contains_key(path)
            || self.state.supplied.contains_key(path)
        {
            return Ok(true);
        }
        if !sources.contains_key(path)
            && let Some(trees) = self.git
        {
            trees.add_copies(sources.to_mut(), &[path.to_owned()].into())?;
        }
        Ok(sources.contains_key(path) || cache.probe(path)?)
    }

    fn buildable(&self, drv: &str) -> bool {
        self.derivations.check_buildable(drv).is_ok()
            && serde_json::to_string(&self.derivations.closure.derivations[drv].json)
                .is_ok_and(|json| validate_store_build_json(base(drv), &json).is_ok())
    }

    /// A list among the local sources is read from its NAR here and installed
    /// with them, after its store identity is checked. An input derivation's
    /// output comes from the signed binary cache, or is extracted statically
    /// when it is a pure nixpkgs `writeText` derivation.
    fn mirrors<T: CacheTransport>(
        &mut self,
        drv: &str,
        input: &Input,
        name: &str,
        sources: &Sources<'s>,
        cache: &mut Cache<'_, T>,
    ) -> Result<Result<Rc<MirrorList>, String>, BuildError> {
        if let Some(list) = self.lists.get(input) {
            return Ok(Ok(list.clone()));
        }
        let path = format!("{STORE}{name}");
        let unsupported = || format!("{drv}: unsupported mirrors list {path}");
        let local = match input {
            Input::Source(_) => sources.get(&path),
            Input::Output { .. } => None,
        };
        let (text, origin) = if let Some(nar) = local {
            // Bound it as a cached list's read is, before copying.
            match local_file(nar) {
                Some(text) if text.len() as u64 <= MAX_MIRRORS => {
                    (text.to_vec(), MirrorOrigin::LocalSource)
                }
                _ => return Ok(Err(unsupported())),
            }
        } else if cache.probe(&path)? {
            cache.install(&path)?;
            match read_list(&cache.objects[&path].path) {
                Ok(text) => (text, MirrorOrigin::Cached),
                Err(_) => return Ok(Err(unsupported())),
            }
        } else if let Input::Output { drv, output } = input
            && let Some(text) = self
                .derivations
                .closure
                .derivations
                .get(&format!("{STORE}{drv}"))
                .and_then(|d| write_text_mirrors(&d.json, output))
        {
            (text, MirrorOrigin::Inline)
        } else {
            return Ok(Err(format!(
                "mirrors list {path} of {drv} is not in the binary cache"
            )));
        };
        let list = Rc::new(MirrorList {
            input: input.clone(),
            name: name.to_owned(),
            text,
            origin,
        });
        self.lists.insert(input.clone(), list.clone());
        Ok(Ok(list))
    }
}
