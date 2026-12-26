//! Which uncached fixed outputs can be fetched. A plan asks this of the
//! derivations with one output path, to choose among them, and in the same way
//! of everything that a dependency fetcher's lockfile is made from.

use super::{
    Cache, CacheTransport, Derivations, EarlierBuilds, FixedOutputNars, STORE, base,
    collect_source_texts, local_file,
};
use crate::derivation::{
    Download, MAX_MIRRORS, Recorded, Refusal, read_list, validate_store_build_json,
    write_text_mirrors,
};
use crate::sources::SourceNar;
use crate::{BuildError, Input, PublicGoProxy, ShallowGitSources};
use BuildError::{Invalid, Unsupported};
use jdix_store::derivation::FixedHash;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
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

/// What a derivation reads. All of it is available, provided that
/// [Self::needs] are.
pub(super) struct Reads<'a> {
    pub(super) mirrors: Option<Rc<MirrorList>>,
    /// The derivation outputs that a fetcher reads its lockfile from, as the
    /// full `.drv` path and the output's name.
    pub(super) outputs: Vec<(&'a str, &'a str)>,
    /// Its own builder supplies the output, with all its inputs.
    pub(super) builder: bool,
    /// The uncached derivations it reads, each with its [Siblings::key].
    needs: Vec<(&'a str, &'a str)>,
}

type Checked<'a> = Result<Rc<Reads<'a>>, String>;
type Sources<'s> = Cow<'s, BTreeMap<String, SourceNar<'s>>>;

/// How far the plan is.
pub(super) struct PlanState<'p, 'a> {
    /// The supplied archives that the plan uses, by output path.
    pub(super) supplied: &'p BTreeMap<&'a str, (FixedHash, &'a [u8])>,
    /// The needed fixed outputs, or why a fetcher is unsupported.
    pub(super) needed: &'p BTreeMap<&'a str, Result<Download, Refusal>>,
    /// The chosen derivation of each fixed output path that has one.
    pub(super) chosen: &'p BTreeMap<&'a str, &'a str>,
    /// The needed derivations of the other output paths.
    pub(super) by_out: &'p BTreeMap<&'a str, Vec<&'a str>>,
}

impl<'a> PlanState<'_, 'a> {
    /// The derivations that can supply `key` to a reader of `drv`: the chosen
    /// one, or `drv` itself and then its needed siblings.
    fn producers(&self, drv: &'a str, key: &str) -> impl Iterator<Item = &'a str> {
        let chosen = self.chosen.get(key).copied();
        let siblings = self.by_out.get(key).into_iter().flatten().copied();
        let open = std::iter::once(drv).chain(siblings);
        chosen
            .into_iter()
            .chain(open.filter(move |_| chosen.is_none()))
    }
}

/// The fixed outputs that are here already, and where the plan looks for more.
pub(super) struct Present<'a> {
    pub(super) recorded: Recorded<'a>,
    pub(super) earlier: Option<&'a EarlierBuilds>,
    /// Where to copy an output from, by its base name, or None if it is in no
    /// earlier build. Only outputs that were looked for are here.
    looked: BTreeMap<&'a str, Option<PathBuf>>,
    /// See [super::ClosurePlan::damaged_downloads].
    damaged: Vec<PathBuf>,
}

impl<'a> Present<'a> {
    pub(super) fn new(recorded: Recorded<'a>, earlier: Option<&'a EarlierBuilds>) -> Self {
        Self {
            recorded,
            earlier,
            looked: BTreeMap::new(),
            damaged: Vec::new(),
        }
    }

    /// Look for the output of `drv`, which the binary cache lacks, in earlier
    /// builds. That reads all of it, once for all derivations with this output.
    fn look(&mut self, derivations: &Derivations<'a>, drv: &'a str) -> Result<(), BuildError> {
        let Some(earlier) = self.earlier else {
            return Ok(());
        };
        let declared = derivations.output(drv, "out")?;
        let name = base(declared);
        if !self.looked.contains_key(name) {
            let json = serde_json::to_string(&derivations.closure.derivations[drv].json)?;
            let path = earlier.find(drv, &json, declared, &mut self.damaged);
            self.looked.insert(name, path.map(ToOwned::to_owned));
        }
        if self.looked[name].is_some() {
            self.recorded.drvs.insert(base(drv));
        }
        Ok(())
    }

    /// The recorded outputs, those to take from earlier builds by base name,
    /// and the damaged ones.
    pub(super) fn into_parts(self) -> (Recorded<'a>, BTreeMap<String, PathBuf>, Vec<PathBuf>) {
        let found = self.looked.into_iter();
        let found = found.filter_map(|(name, path)| Some((name.to_owned(), path?)));
        (self.recorded, found.collect(), self.damaged)
    }
}

/// Decides which fixed outputs can be fetched as the plan grows.
pub(super) struct Siblings<'a, 's> {
    derivations: &'a Derivations<'a>,
    fixed_nars: &'a FixedOutputNars<'a>,
    git: Option<&'s ShallowGitSources<'s>>,
    public_go_proxy: Option<&'a PublicGoProxy>,
    pub(super) present: Present<'a>,
    /// What [Self::reads] and [Self::source] found, and the mirrors lists.
    checked: BTreeMap<&'a str, Checked<'a>>,
    texts: BTreeMap<String, Result<(), String>>,
    lists: BTreeMap<Input, Rc<MirrorList>>,
    /// Whether the builder of a fixed output without a native fetcher counts.
    builders: bool,
}

impl<'a, 's> Siblings<'a, 's> {
    pub(super) fn new(
        derivations: &'a Derivations<'a>,
        fixed_nars: &'a FixedOutputNars<'a>,
        git: Option<&'s ShallowGitSources<'s>>,
        public_go_proxy: Option<&'a PublicGoProxy>,
        present: Present<'a>,
    ) -> Self {
        Self {
            derivations,
            fixed_nars,
            git,
            public_go_proxy,
            present,
            checked: BTreeMap::new(),
            texts: BTreeMap::new(),
            lists: BTreeMap::new(),
            builders: false,
        }
    }

    /// How to get the output of `drv`, which the plan needs and the binary cache
    /// lacks: from an earlier build if one has it, else as
    /// [Derivations::recipe] says.
    pub(super) fn recipe(&mut self, drv: &'a str) -> Result<Result<Download, Refusal>, BuildError> {
        self.present.look(self.derivations, drv)?;
        self.derivations
            .recipe(drv, self.public_go_proxy, &self.present.recorded)
    }

    /// As [Self::recipe] for what the plan may come to need. An earlier build is
    /// only asked if nothing else has the output.
    fn possible_recipe(&mut self, drv: &'a str) -> Result<Result<Download, Refusal>, BuildError> {
        let recorded = &self.present.recorded;
        match self
            .derivations
            .recipe(drv, self.public_go_proxy, recorded)?
        {
            Err(_) if self.present.earlier.is_some() => self.recipe(drv),
            recipe => Ok(recipe),
        }
    }

    /// From now on, let the builder of a fixed output supply it if no native
    /// fetcher can.
    pub(super) fn run_builders(&mut self) {
        self.builders = true;
    }

    pub(super) fn runs_builders(&self) -> bool {
        self.builders
    }

    /// Look again at what was unavailable, as the plan has grown.
    pub(super) fn retry(&mut self) {
        self.checked.retain(|_, checked| checked.is_ok());
        self.texts.retain(|_, checked| checked.is_ok());
    }

    /// What identifies an uncached dependency: the output path that a fixed
    /// output shares with its siblings, or else the derivation.
    fn key(&self, drv: &'a str) -> Result<&'a str, BuildError> {
        match self.derivations.is_fixed(drv) {
            true => self.derivations.output(drv, "out"),
            false => Ok(drv),
        }
    }

    /// What the fixed output `drv` reads if it can be fetched, or why it
    /// cannot. Everything it reads is held to the same rule, however deep: a
    /// fixed output needs one derivation of its path that can be fetched, and
    /// a build needs its sources and inputs. None may need the output that
    /// `drv` would supply. With choices made one at a time, this keeps the
    /// plan acyclic.
    pub(super) fn check<T: CacheTransport>(
        &mut self,
        drv: &'a str,
        state: &PlanState<'_, 'a>,
        sources: &mut Sources<'s>,
        cache: &mut Cache<'_, T>,
    ) -> Result<Checked<'a>, BuildError> {
        let target = self.derivations.output(drv, "out")?;
        // Collect what it could depend on, with the number of dependencies
        // each derivation lacks. Siblings can make this cyclic, so then find
        // what is available from the leaves up.
        let mut reached = vec![drv];
        let mut seen = BTreeSet::from([drv]);
        let mut lacking = BTreeMap::new();
        let mut readers: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        let mut complete = Vec::new();
        let mut next = 0;
        while let Some(&node) = reached.get(next) {
            next += 1;
            let Ok(reads) = self.reads(node, state, sources, cache)? else {
                continue;
            };
            if reads.needs.is_empty() {
                complete.push(node);
            }
            lacking.insert(node, reads.needs.len());
            for &(own, key) in &reads.needs {
                readers.entry(key).or_default().push(node);
                if key != target {
                    reached.extend(state.producers(own, key).filter(|drv| seen.insert(drv)));
                }
            }
        }
        let mut met = BTreeSet::new();
        while let Some(node) = complete.pop() {
            if node == drv {
                return Ok(self.checked[drv].clone());
            }
            let key = self.key(node)?;
            if !met.insert(key) {
                continue;
            }
            for reader in readers.get(key).into_iter().flatten() {
                let lacks = lacking.get_mut(reader).expect("a reader was reached");
                *lacks -= 1;
                if *lacks == 0 {
                    complete.push(reader);
                }
            }
        }
        // Follow the first unmet need to the derivation with its own reason.
        let mut path = vec![drv];
        let mut followed = BTreeSet::new();
        loop {
            let cause = path[path.len() - 1];
            let reads = match &self.checked[cause] {
                Ok(reads) => reads,
                Err(reason) => {
                    return Ok(Err(match path[..] {
                        [_] => reason.clone(),
                        [_, _] => format!("{drv}: src {reason}"),
                        [_, src, ..] => format!("{drv}: src {src}: {reason}"),
                        [] => unreachable!("the path starts with the fetcher"),
                    }));
                }
            };
            let &(own, key) = reads
                .needs
                .iter()
                .find(|(_, key)| !met.contains(key))
                .expect("an unusable derivation lacks a need");
            if key == target {
                return Ok(Err(format!("{drv} needs its own output {target}")));
            }
            if !followed.insert(key) {
                return Ok(Err(format!("{drv}: src needs {key}, which needs itself")));
            }
            path.extend(state.producers(own, key).next());
        }
    }

    /// What `drv` reads, or why it cannot be fetched or built whatever the
    /// state of its [Reads::needs].
    fn reads<T: CacheTransport>(
        &mut self,
        drv: &'a str,
        state: &PlanState<'_, 'a>,
        sources: &mut Sources<'s>,
        cache: &mut Cache<'_, T>,
    ) -> Result<Checked<'a>, BuildError> {
        if let Some(checked) = self.checked.get(drv) {
            return Ok(checked.clone());
        }
        if !self.derivations.is_fixed(drv) {
            let checked = self.build(drv, state, sources, cache)?.map(Rc::new);
            self.checked.insert(drv, checked.clone());
            return Ok(checked);
        }
        let parsed;
        let recipe = match state.needed.get(drv) {
            Some(recipe) => recipe,
            // Only a derivation that is needed has to be valid.
            None => {
                parsed = self.possible_recipe(drv).unwrap_or_else(|e| {
                    Err(Refusal {
                        reason: match e {
                            Unsupported(reason) => reason,
                            e => e.to_string(),
                        },
                        runnable: false,
                    })
                });
                &parsed
            }
        };
        let checked = match recipe {
            Ok(download) => self
                .fetch(drv, download, state, sources, cache)?
                .map(Rc::new),
            Err(refusal) if self.builders && refusal.runnable => {
                match self.derivations.check_fixed_builder(drv) {
                    Ok(()) => self.inputs(drv, state, sources, cache)?.map(|reads| {
                        Rc::new(Reads {
                            builder: true,
                            ..reads
                        })
                    }),
                    Err(reason) => Err(reason),
                }
            }
            Err(refusal) => Err(refusal.reason.clone()),
        };
        self.checked.insert(drv, checked.clone());
        Ok(checked)
    }

    /// What building `drv` reads.
    fn build<T: CacheTransport>(
        &mut self,
        drv: &'a str,
        state: &PlanState<'_, 'a>,
        sources: &mut Sources<'s>,
        cache: &mut Cache<'_, T>,
    ) -> Result<Result<Reads<'a>, String>, BuildError> {
        let derivations = self.derivations;
        if derivations.check_buildable(drv).is_err()
            || !serde_json::to_string(&derivations.closure.derivations[drv].json)
                .is_ok_and(|json| validate_store_build_json(base(drv), &json).is_ok())
        {
            return Ok(Err(format!("{drv} is neither cached nor buildable")));
        }
        self.inputs(drv, state, sources, cache)
    }

    /// What a builder of `drv` reads: all of its inputs.
    fn inputs<T: CacheTransport>(
        &mut self,
        drv: &'a str,
        state: &PlanState<'_, 'a>,
        sources: &mut Sources<'s>,
        cache: &mut Cache<'_, T>,
    ) -> Result<Result<Reads<'a>, String>, BuildError> {
        let derivations = self.derivations;
        let edges = &derivations.edges[drv];
        for src in &edges.srcs {
            if let Err(reason) = self.source(src, drv, state, sources, cache)? {
                return Ok(Err(reason));
            }
        }
        let mut needs = Vec::new();
        for (input, names) in &edges.drvs {
            for name in names {
                let path = derivations.output(input, name)?;
                if !self.fixed_nars.0.contains_key(path) && !cache.probe(path)? {
                    needs.push((input.as_str(), self.key(input)?));
                    break;
                }
            }
        }
        Ok(Ok(Reads {
            mirrors: None,
            outputs: Vec::new(),
            builder: false,
            needs,
        }))
    }

    fn fetch<T: CacheTransport>(
        &mut self,
        drv: &'a str,
        download: &Download,
        state: &PlanState<'_, 'a>,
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
            Err(Invalid(e) | Unsupported(e)) => return Ok(Err(format!("{drv}: {e}"))),
            Err(e) => return Err(e),
        }
        let mut reads = Reads {
            mirrors,
            outputs: Vec::new(),
            builder: false,
            needs: Vec::new(),
        };
        for input in download.sources() {
            match input {
                Input::Source(src) => {
                    if let Err(reason) = self.source(src, drv, state, sources, cache)? {
                        return Ok(Err(reason));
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
                    if !self.fixed_nars.0.contains_key(out_path) && !cache.probe(out_path)? {
                        reads.needs.push((src_drv, self.key(src_drv)?));
                    }
                }
            }
        }
        Ok(Ok(reads))
    }

    /// Whether the source `src` of `owner` is available, or why not. A text
    /// object also needs the sources of what it refers to.
    fn source<T: CacheTransport>(
        &mut self,
        src: &str,
        owner: &str,
        state: &PlanState<'_, 'a>,
        sources: &mut Sources<'s>,
        cache: &mut Cache<'_, T>,
    ) -> Result<Result<(), String>, BuildError> {
        let missing = |path: &str, owner: &str| {
            Err(format!(
                "source {path} of {owner} is not in the binary cache"
            ))
        };
        let path = format!("{STORE}{src}");
        if !self.has_source(&path, state, sources, cache)? {
            return Ok(missing(&path, owner));
        }
        let closure = self.derivations.closure;
        if !closure.source_derivations.contains_key(&path)
            && !closure.generated_texts.contains_key(&path)
            && !closure.generated_text_references.contains_key(&path)
        {
            return Ok(Ok(()));
        }
        if let Some(checked) = self.texts.get(&path) {
            return Ok(checked.clone());
        }
        let mut checked = Ok(());
        match collect_source_texts(closure, &self.derivations.edges, [src]) {
            Ok(texts) => {
                for (owner, path) in &texts.extra_sources {
                    if !self.has_source(path, state, sources, cache)? {
                        checked = missing(path, owner);
                        break;
                    }
                }
            }
            Err(e) => checked = Err(e.to_string()),
        }
        self.texts.insert(path, checked.clone());
        Ok(checked)
    }

    fn has_source<T: CacheTransport>(
        &self,
        path: &str,
        state: &PlanState<'_, 'a>,
        sources: &mut Sources<'s>,
        cache: &mut Cache<'_, T>,
    ) -> Result<bool, BuildError> {
        let closure = self.derivations.closure;
        if closure.source_derivations.contains_key(path)
            || closure.generated_texts.contains_key(path)
            || state.supplied.contains_key(path)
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
            match nar.bytes().and_then(local_file) {
                Some(text) if text.len() as u64 <= MAX_MIRRORS => {
                    (text.to_vec(), MirrorOrigin::LocalSource)
                }
                _ => return Ok(Err(unsupported())),
            }
        } else if cache.probe(&path)? && cache.install_unless_refused(&path)? {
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
