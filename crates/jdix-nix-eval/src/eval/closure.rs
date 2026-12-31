//! Call a locked flake graph and report the selected derivation's
//! complete build closure. Every node is a
//! verified archive. No input is fetched and no builder runs.
mod app;
mod selector;
pub(crate) use selector::components;

use super::context::{Context, Dependencies, contextual};
use super::{Eval, FieldName, Fields, Head, Id, Thunk};
use crate::bundle::{Bundle, TreeId};
use crate::print::Printed;
use crate::verified::{Attribute, Installable, TreePin};
use crate::{Error, Result};
use jdix_store::source::{LargeSource, LimitExceeded, SourceChanged};
use serde_json::Value as Json;
use std::collections::{BTreeMap, BTreeSet, btree_map};
use std::rc::Rc;

pub(super) struct Call<'a> {
    tree: TreeId,
    path: String,
    inputs: Rc<Fields<'a>>,
    overlay: Fields<'a>,
}

/// Source metadata that Nix exposes on a locked input besides `outPath`.
pub(crate) enum Meta {
    Bool(bool),
    Int(i64),
    Text(String),
    /// A field jdix cannot establish. Reading it fails.
    Unknown(&'static str),
}

/// One lock node bound to an archive tree.
pub(crate) struct LockedNode<'s> {
    pub tree: TreeId,
    pub pin: Option<&'s crate::locked_inputs::Source>,
    pub flake: bool,
    /// The flake's subdirectory inside its archive, or empty.
    pub dir: String,
    /// The `outPath` below the store path. It keeps the spelling of the lock,
    /// so this can differ from `dir`.
    pub display: String,
    /// Input name to lock label, with follows resolved.
    pub inputs: &'s BTreeMap<String, String>,
    /// `sourceInfo` fields other than `outPath`, such as `narHash` and `rev`.
    pub info: Vec<(&'static str, Meta)>,
}

/// The selected package and every derivation needed to build it.
pub(crate) struct Evaluated {
    pub attribute: String,
    pub program: Option<String>,
    pub drv_path: String,
    pub output_name: Option<String>,
    pub derivations: BTreeMap<String, (BTreeMap<String, String>, Json)>,
    pub sources: BTreeSet<String>,
    pub generated_sources: BTreeMap<String, Vec<u8>>,
    pub generated_texts: BTreeMap<String, crate::verified::GeneratedText>,
    pub generated_text_references: BTreeMap<String, BTreeSet<String>>,
    pub source_derivations: BTreeMap<String, String>,
}

pub(crate) struct Inputs<'s, 'a> {
    pub nodes: &'s BTreeMap<String, LockedNode<'s>>,
    pub root: &'s str,
    /// Lock labels without an archive, each with the reason.
    pub unavailable: &'s BTreeMap<String, String>,
    /// The hashes the lock gives for `unavailable` sources. A request for
    /// such a source must still match them.
    pub kept: &'s [crate::locked_inputs::KeptHash],
    /// The number of archives mounted for the root and `nodes`. A relative
    /// input shares one.
    pub archives: usize,
    pub extras: &'s [crate::verified::FetchTree<'s>],
    pub fetcher: Option<&'a dyn crate::verified::LockedFetcher>,
    pub realize: Option<crate::verified::Realize<'a>>,
    pub environment: Option<&'a BTreeMap<String, String>>,
    pub suggestions: Option<&'s crate::Suggestions>,
}

pub(crate) enum Selection {
    Ready(Evaluated),
    NeedsOutput { producer: Evaluated, reason: Error },
}

pub(crate) fn evaluate<'a>(
    bundle: &'a Bundle<'a>,
    expr: &crate::parse::Expr,
    inputs: Inputs<'_, 'a>,
    system: &str,
    installable: Installable<'_>,
    limits: &crate::archive::Limits,
    plan_imports: bool,
) -> Result<Selection> {
    let (mut eval, _) =
        Eval::new_archive(expr, bundle, crate::CompatibilityTarget::Nix2_36, limits)?;
    eval.identities.records = Some(BTreeMap::new());
    eval.fetched = super::fetch_tree::Fetched::new(inputs.fetcher, inputs.kept);
    eval.realize = inputs.realize;
    eval.environment = inputs.environment;
    // Extras follow the graph archives in the bundle. Register only their
    // sourceInfo, without adding names, inputs or callable flakes.
    for (offset, extra) in inputs.extras.iter().enumerate() {
        let tree = TreeId::archive(inputs.archives + offset);
        eval.source_overlay(tree, "", Some(extra.pin), &extra.pin.info())?;
    }
    match eval.locked_package(&inputs, system, installable) {
        Ok(found) => Ok(Selection::Ready(found)),
        Err(error) => {
            let reason = eval.located(error);
            eval.suggest(&reason, inputs.suggestions);
            let Error::UnrealizedOutput { drv_path, output } = reason.root() else {
                return Err(reason);
            };
            // A caller that realizes outputs has already refused this one.
            if !plan_imports || eval.realize.is_some() {
                return Err(reason);
            }
            // Keep only the demanded producer and its reachable inputs. A
            // dependency forced earlier need not belong to this closure.
            let producer = eval.producer(drv_path, output, false)?;
            Ok(Selection::NeedsOutput { producer, reason })
        }
    }
}

/// What to print from a locked flake.
pub(crate) struct Printing<'r, 'a> {
    pub attribute: Attribute<'r>,
    pub apply: Option<&'a crate::parse::Expr>,
    pub environment: Option<&'a BTreeMap<String, String>>,
    pub output: crate::Output,
}

/// Print an attribute of a locked flake, as `nix eval` does.
pub(crate) fn print<'a>(
    bundle: &'a Bundle<'a>,
    expr: &crate::parse::Expr,
    inputs: Inputs<'_, 'a>,
    system: &str,
    request: Printing<'_, 'a>,
    limits: &crate::archive::Limits,
) -> Result<(Option<String>, Printed)> {
    let (mut eval, _) =
        Eval::new_archive(expr, bundle, crate::CompatibilityTarget::Nix2_36, limits)?;
    eval.identities.records = Some(BTreeMap::new());
    eval.fetched = super::fetch_tree::Fetched::new(inputs.fetcher, inputs.kept);
    eval.realize = inputs.realize;
    eval.environment = request.environment;
    for (offset, extra) in inputs.extras.iter().enumerate() {
        let tree = TreeId::archive(inputs.archives + offset);
        eval.source_overlay(tree, "", Some(extra.pin), &extra.pin.info())?;
    }
    eval.print_locked(
        &inputs,
        system,
        request.attribute,
        request.apply,
        request.output,
    )
    .map_err(|error| {
        let error = eval.located(error);
        eval.suggest(&error, inputs.suggestions);
        error
    })
}

// Move a value out of the evaluator's state, or copy it if evaluation goes on.
fn take<K, Q, V>(map: &mut BTreeMap<K, V>, key: &Q, keep: bool) -> Option<V>
where
    K: std::borrow::Borrow<Q> + Ord,
    Q: Ord + ?Sized,
    V: Clone,
{
    match keep {
        true => map.get(key).cloned(),
        false => map.remove(key),
    }
}

impl<'a> Eval<'a> {
    fn locked_package(
        &mut self,
        inputs: &Inputs<'_, 'a>,
        system: &str,
        installable: Installable<'_>,
    ) -> Result<Evaluated> {
        let flake = self.locked_root(inputs)?;
        let (attribute, value) =
            self.installable(flake, system, installable, inputs.suggestions)?;
        if matches!(installable, Installable::App(_)) {
            let (drv_path, program, output) = self.app(&attribute, value)?;
            return self.closure(attribute, drv_path, (Some(output), Some(program)), false);
        }
        let drv_path = self.package_drv(&value)?;
        // `nix develop` uses the derivation itself, never its outputName.
        let output = match installable {
            Installable::DevShell(_) => None,
            _ => self.package_output(&value)?,
        };
        self.closure(attribute, drv_path, (output, None), false)
    }

    // The root flake, with every lock node bound to its archive.
    fn locked_root(&mut self, inputs: &Inputs<'_, 'a>) -> Result<Head<'a>> {
        let id = self.locked_graph(inputs.nodes, inputs.unavailable, inputs.root)?;
        self.force(id, 0)
    }

    /// Link a lock graph's nodes and return its root flake, unevaluated. An
    /// unavailable input fails only when forced.
    pub(super) fn locked_graph(
        &mut self,
        nodes: &BTreeMap<String, LockedNode<'_>>,
        unavailable: &BTreeMap<String, String>,
        root: &str,
    ) -> Result<Id> {
        // Reserve one thunk per label before linking any edges, so an
        // input shared through follows is a single value.
        let mut ids = BTreeMap::new();
        for label in nodes.keys() {
            self.charge(128 + label.len())?;
            ids.insert(label.as_str(), self.push(Thunk::Busy));
        }
        for (label, reason) in unavailable {
            self.charge(128 + 2 * label.len() + reason.len())?;
            let missing = Thunk::Unavailable(Rc::new((label.clone(), reason.clone())));
            ids.insert(label.as_str(), self.push(missing));
        }
        for (label, node) in nodes {
            let thunk = self.locked_node(node, &ids)?;
            self.heap[ids[label.as_str()]] = thunk;
        }
        Ok(ids[root])
    }

    // Select as `nix eval` does, then print the value or the result of
    // applying a function to it. Only the demanded fields are forced.
    fn print_locked(
        &mut self,
        inputs: &Inputs<'_, 'a>,
        system: &str,
        attribute: Attribute<'_>,
        apply: Option<&'a crate::parse::Expr>,
        output: crate::Output,
    ) -> Result<(Option<String>, Printed)> {
        let flake = self.locked_root(inputs)?;
        // Search the actual outputs, excluding the call-flake metadata.
        let outputs = self.select(flake, "outputs", 0)?;
        let (attribute, value) = match attribute {
            Attribute::Outputs => (None, outputs),
            Attribute::Fragment(fragment) => {
                let candidates = selector::candidates(system, Installable::Package(fragment))?;
                let Some((path, value)) = self.search(outputs.clone(), &candidates)? else {
                    let error = Error::MissingAttribute(candidates);
                    let named = (system, Some(fragment));
                    self.suggest_attribute(&error, &outputs, named, inputs.suggestions);
                    return Err(error);
                };
                (Some(path), value)
            }
        };
        Ok((attribute, self.print_value(value, apply, output)?))
    }

    /// The package's `outputName`, the output `nix build` selects when
    /// `meta.outputsToInstall` does not list others. `out` when absent.
    /// `None` when it is not a string or fails as `builtins.tryEval` would
    /// catch: like Nix, that fails only once the default output is needed,
    /// not for a caller that names the output.
    fn package_output(&mut self, value: &Head<'a>) -> Result<Option<String>> {
        let name = self.recover(|eval| {
            Ok(
                match eval
                    .try_select(value, "outputName", 0)?
                    .map(Head::without_context)
                {
                    None => Some("out".into()),
                    Some(Head::String(name)) => Some(name.to_string()),
                    Some(_) => None,
                },
            )
        })?;
        Ok(name.flatten())
    }

    fn package_drv(&mut self, value: &Head<'a>) -> Result<String> {
        if !matches!(
            self.try_select(value, "type", 0)?.map(Head::without_context),
            Some(Head::String(kind)) if kind.as_ref() == "derivation"
        ) {
            return Err(Error::Type("derivation package"));
        }
        match self.select(value.clone(), "drvPath", 0)?.without_context() {
            Head::String(path) => Ok(path.to_string()),
            _ => Err(Error::Type("derivation path string")),
        }
    }

    pub(super) fn source_overlay(
        &mut self,
        tree: TreeId,
        dir: &str,
        pin: Option<TreePin<'_>>,
        metadata: &[(&'static str, Meta)],
    ) -> Result<BTreeMap<FieldName<'a>, Id>> {
        // The overlay is built for every node before evaluation. Defer
        // recording a traced tree's identity until code forces a field.
        let (source, store_path) = self.archive_unobserved(tree)?;
        let traced = source.is_traced();
        self.charge(1024 + 2 * store_path.len() + dir.len())?;
        let context = |path: &str| {
            Context::from([(
                Rc::from(path),
                Dependencies {
                    path: true,
                    archive_copy: Some(super::context::ArchiveCopy::Root(tree)),
                    ..Default::default()
                },
            )])
        };
        // The store path and narHash depend on every node. Git metadata
        // depends on the caller's revision, not on the bytes.
        let observed = |eval: &mut Self, value: Head<'a>, metadata: bool| {
            let value = eval.push(Thunk::Done(value));
            if traced {
                eval.push(Thunk::Observed {
                    tree,
                    value,
                    metadata,
                })
            } else {
                value
            }
        };
        let source_path = observed(
            self,
            contextual(store_path.into(), context(store_path)),
            false,
        );
        let out_path = if dir.is_empty() {
            source_path
        } else {
            let path = format!("{store_path}/{}", dir);
            observed(self, contextual(path.into(), context(store_path)), false)
        };
        let mut info = BTreeMap::from([(FieldName::from("outPath"), source_path)]);
        for (key, value) in metadata {
            let value = match value {
                Meta::Unknown(feature) => {
                    self.optional_fields |= *feature == super::MAYBE_ABSENT;
                    let id = self.push(Thunk::Unsupported(feature));
                    info.insert(FieldName::from(*key), id);
                    continue;
                }
                Meta::Bool(b) => Head::Bool(*b),
                Meta::Int(n) => Head::Int(*n),
                Meta::Text(text) => {
                    self.charge(text.len())?;
                    Head::String(text.as_str().into())
                }
            };
            let is_hash = *key == "narHash";
            let id = observed(self, value, !is_hash);
            if traced && is_hash {
                self.traced_hashes.push((id, tree));
            }
            info.insert(FieldName::from(*key), id);
        }
        let source_info: Fields<'a> = info.clone().into_iter().collect();
        let source_info = self.push(Thunk::Done(Head::Set(Rc::new(source_info))));
        if let Some(pin) = pin {
            self.register_tree(pin, tree, source_info)?;
        }
        let mut overlay = info;
        overlay.insert(FieldName::from("outPath"), out_path);
        overlay.insert(FieldName::from("sourceInfo"), source_info);
        Ok(overlay)
    }

    // Nix's call-flake gives each flake `outputs // sourceInfo // { outPath;
    // inputs; outputs; sourceInfo; _type = "flake"; }`. A source-only input
    // is `sourceInfo // { outPath; sourceInfo; }`.
    fn locked_node(
        &mut self,
        node: &LockedNode<'_>,
        ids: &BTreeMap<&str, Id>,
    ) -> Result<Thunk<'a>> {
        let mut overlay = self.source_overlay(
            node.tree,
            &node.display,
            node.pin
                .filter(|p| p.forge == crate::locked_inputs::Forge::Github)
                .map(TreePin::GitHub),
            &node.info,
        )?;
        if !node.flake {
            return Ok(Thunk::Done(Head::Set(Rc::new(
                overlay.into_iter().collect(),
            ))));
        }
        let mut inputs = Vec::new();
        for (name, label) in node.inputs {
            self.charge(128 + name.len())?;
            let id = *ids
                .get(label.as_str())
                .ok_or_else(|| Error::MissingSource(label.clone()))?;
            inputs.push((FieldName::from(name.clone()), id));
        }
        let inputs = Rc::new(Fields::Flat(inputs));
        let kind = self.push(Thunk::Done(Head::String("flake".into())));
        let input_set = self.push(Thunk::Done(Head::Set(inputs.clone())));
        overlay.insert(FieldName::from("inputs"), input_set);
        overlay.insert(FieldName::from("_type"), kind);
        let path = if node.dir.is_empty() {
            "flake.nix".to_owned()
        } else {
            format!("{}/flake.nix", node.dir)
        };
        Ok(Thunk::LockedFlake(Rc::new(Call {
            tree: node.tree,
            path,
            inputs,
            overlay: overlay.into_iter().collect(),
        })))
    }

    // The node's thunk is Busy while the outputs function runs. Its fields
    // see the memoized flake once the call returns, as `self` does in Nix.
    pub(super) fn apply_locked_flake(
        &mut self,
        this: Id,
        call: &Call<'a>,
        depth: usize,
    ) -> Result<Head<'a>> {
        if depth >= self.depth_limit {
            return Err(Error::Limit);
        }
        self.charge(256 + 128 * (call.inputs.len() + call.overlay.len()))?;
        let entry = self.module(call.tree, &call.path)?;
        let module = self.force(entry, depth + 1)?;
        let outputs = self.select(module, "outputs", depth + 1)?;
        // The names come from the lock file.
        let mut args = call.inputs.iter_unobserved().cloned().collect::<Vec<_>>();
        let at = args.partition_point(|(key, _)| key.as_bytes() < b"self".as_slice());
        if args.get(at).is_some_and(|(key, _)| key == "self") {
            return Err(Error::Duplicate("self".into()));
        }
        args.insert(at, (FieldName::from("self"), this));
        let arg = self.push(Thunk::Done(Head::Set(Rc::new(args.into()))));
        let Head::Set(fields) = self.apply(outputs, arg, depth + 1)? else {
            return Err(Error::Type("flake outputs attribute set"));
        };
        self.charge(128 * fields.len())?;
        let outputs = self.push(Thunk::Done(Head::Set(fields.clone())));
        self.observe_update(&fields, &call.overlay)?;
        let mut merged: BTreeMap<_, _> = fields.iter_unobserved().cloned().collect();
        merged.extend(call.overlay.iter_unobserved().cloned());
        merged.insert(FieldName::from("outputs"), outputs);
        Ok(Head::Set(Rc::new(merged.into_iter().collect())))
    }

    fn producer(&mut self, drv: &str, output: &str, keep: bool) -> Result<Evaluated> {
        self.closure(
            format!("{drv}^{output}"),
            drv.to_owned(),
            (Some(output.to_owned()), None),
            keep,
        )
    }

    /// Ask the caller for a derivation output that evaluation reads, and
    /// make it readable. Returns false if no output can be realized or the
    /// caller refused this one. The producer's graph is charged to this
    /// evaluation, whose state stays as it is.
    pub(super) fn realize_output(&mut self, drv: &str, output: &str) -> Result<bool> {
        let Some(realize) = self.realize else {
            return Ok(false);
        };
        let bundle = self
            .imports
            .as_ref()
            .ok_or(Error::InvalidSourcePath)?
            .bundle;
        let producer = self.producer(drv, output, true)?;
        // Each request gets its own copy of the evidence so far.
        self.charge(bundle.read_outputs_size()?)?;
        let producer = crate::verified::producer(producer, bundle.read_outputs()?);
        let Some(found) = realize(producer) else {
            return Ok(false);
        };
        if (found.drv, found.name) != (drv, output) {
            return Err(Error::InvalidPackage(
                "incorrect import from derivation output",
            ));
        }
        bundle.mount_import(found)?;
        // From here on, copies are charged as they are recorded.
        let copies = std::mem::take(&mut self.identities.uncharged_copies);
        self.charge(copies)?;
        Ok(true)
    }

    // The references of a text object, moved or copied like in [take].
    fn text_references(&mut self, path: &str, keep: bool) -> Result<Option<Vec<Rc<str>>>> {
        if keep && let Some(refs) = self.identities.text_references.get(path) {
            self.charge(32 * refs.len())?;
        }
        Ok(take(&mut self.identities.text_references, path, keep))
    }

    // Every input of a lowered derivation was itself lowered first, since
    // its hash enters the dependent's identity. With `keep`, evaluation
    // continues afterwards, so copy what the graph needs, and charge each
    // copy before making it: one evaluation can read many outputs. Otherwise
    // move it, at no charge.
    fn closure(
        &mut self,
        attribute: String,
        drv_path: String,
        (output_name, program): (Option<String>, Option<String>),
        keep: bool,
    ) -> Result<Evaluated> {
        let mut records = if keep {
            self.identities.records.take().unwrap_or_default()
        } else {
            // Selection has forced all required paths. Release the thunks before
            // expanding each reachable input edge into its version 4 JSON object.
            self.heap = Vec::new();
            self.identities.take_records()
        };
        let mut derivations = BTreeMap::new();
        let mut aterms = BTreeMap::new();
        let mut sources = BTreeSet::new();
        let mut indirect_drvs = Vec::new();
        let mut visited_text: BTreeMap<Rc<str>, Vec<Rc<str>>> = BTreeMap::new();
        let mut pending = vec![drv_path.clone()];
        while let Some(path) = pending.pop() {
            if derivations.contains_key(&path) {
                continue;
            }
            if keep {
                let size = records.get(&path).map_or(0, |record| record.size());
                self.charge(size)?;
            }
            let record = take(&mut records, path.as_str(), keep)
                .ok_or(Error::Unsupported("unknown input derivation"))?;
            // Recursive listings visit recipes referenced as sources, even
            // indirectly via toFile. Follow each recorded text object once.
            // This changes neither the direct edges nor access to the store.
            let mut indirect = Vec::new();
            for source in &record.sources {
                if source.ends_with(".drv") && records.contains_key(source) {
                    pending.push(source.clone());
                } else if visited_text.contains_key(source.as_str()) {
                    continue;
                } else if let Some(refs) = self.text_references(source, keep)? {
                    indirect.extend(refs.iter().cloned());
                    visited_text.insert(Rc::from(source.as_str()), refs);
                }
            }
            while let Some(source) = indirect.pop() {
                if records.contains_key(source.as_ref()) {
                    if source.ends_with(".drv") {
                        indirect_drvs.push(source.to_string());
                    }
                    pending.push(source.to_string());
                } else if source.ends_with(".drv") && derivations.contains_key(source.as_ref()) {
                    indirect_drvs.push(source.to_string());
                } else if let btree_map::Entry::Vacant(slot) = visited_text.entry(source)
                    && let Some(refs) = self.text_references(slot.key(), keep)?
                {
                    indirect.extend(refs.iter().cloned());
                    slot.insert(refs);
                }
            }
            let (entry, aterm) = record.finish(&mut pending, &mut sources);
            derivations.insert(path.clone(), entry);
            aterms.insert(path, aterm);
        }
        if keep {
            self.identities.records = Some(records);
        }
        // Retain ATerms only for recipes referenced as plain `.drv` sources
        // (directly or via generated text sources) and their transitive `.drv`
        // reference closure (input derivations plus any `.drv` sources, never outputs).
        let mut source_derivations = BTreeMap::new();
        let mut pending_drvs: Vec<String> = sources
            .iter()
            .filter(|source| aterms.contains_key(*source))
            .cloned()
            .chain(indirect_drvs)
            .collect();
        while let Some(drv) = pending_drvs.pop() {
            if source_derivations.contains_key(&drv) {
                continue;
            }
            let Some(aterm) = aterms.remove(&drv) else {
                continue;
            };
            self.charge(aterm.len() + 64)?;
            let inputs = &derivations[&drv].1["inputs"];
            if let Some(drvs) = inputs["drvs"].as_object() {
                for input in drvs.keys() {
                    let full = format!("/nix/store/{input}");
                    if !source_derivations.contains_key(&full) {
                        pending_drvs.push(full);
                    }
                }
            }
            if let Some(srcs) = inputs["srcs"].as_array() {
                for src in srcs.iter().filter_map(Json::as_str) {
                    if src.ends_with(".drv") {
                        let full = format!("/nix/store/{src}");
                        if aterms.contains_key(&full) {
                            pending_drvs.push(full);
                        }
                    }
                }
            }
            source_derivations.insert(drv, aterm);
        }
        drop(aterms);
        let mut generated_text_references = BTreeMap::new();
        for source in &sources {
            if !visited_text.contains_key(source.as_str()) {
                continue;
            }
            let mut drvs = BTreeSet::new();
            let mut seen = BTreeSet::new();
            let mut stack = vec![source.as_str()];
            while let Some(node) = stack.pop() {
                if !seen.insert(node) {
                    continue;
                }
                if let Some(refs) = visited_text.get(node) {
                    for next in refs {
                        if source_derivations.contains_key(next.as_ref()) {
                            drvs.insert(next.to_string());
                        } else if visited_text.contains_key(next.as_ref()) {
                            stack.push(next.as_ref());
                        }
                    }
                }
            }
            if !drvs.is_empty() {
                generated_text_references.insert(source.clone(), drvs);
            }
        }
        let mut all_texts = std::mem::take(&mut self.identities.generated_texts);
        let mut generated_texts = BTreeMap::new();
        let mut pending_texts: Vec<String> = sources
            .iter()
            .filter(|path| all_texts.contains_key(*path))
            .cloned()
            .collect();
        while let Some(path) = pending_texts.pop() {
            if generated_texts.contains_key(&path) {
                continue;
            }
            if keep && let Some(text) = all_texts.get(&path) {
                let references: usize = text.references.iter().map(|r| r.len() + 32).sum();
                self.charge(text.contents.len() + references)?;
            }
            let Some(text) = take(&mut all_texts, &path, keep) else {
                continue;
            };
            for reference in &text.references {
                if !reference.ends_with(".drv") {
                    sources.insert(reference.clone());
                    if all_texts.contains_key(reference) {
                        pending_texts.push(reference.clone());
                    }
                }
            }
            generated_texts.insert(path, text);
        }
        if keep {
            self.identities.generated_texts = all_texts;
        }
        let mut generated_sources = BTreeMap::new();
        for path in &sources {
            if keep && let Some(nar) = self.identities.generated_sources.get(path) {
                self.charge(nar.len())?;
            }
            if let Some(nar) = take(&mut self.identities.generated_sources, path, keep) {
                generated_sources.insert(path.clone(), nar);
            }
        }
        // Names of one filtered copy share its archive bytes. Rebuild it
        // once, since each rebuild visits every entry the filter rejected.
        let mut rebuilt = std::collections::HashMap::new();
        let filtered = self
            .identities
            .filtered_copies
            .iter()
            .filter(|(path, _)| sources.contains(*path) && !generated_sources.contains_key(*path))
            .map(|(path, copy)| (path.clone(), copy.clone()))
            .collect::<Vec<_>>();
        for (path, (copy, name)) in &filtered {
            // Recording the copy paid for one rebuild, the final closure's.
            if keep {
                self.charge(copy.nar_size)?;
            }
            if let Some(first) = rebuilt.get(&Rc::as_ptr(copy)) {
                // The first rebuild matched its path, so its bytes have
                // this copy's digest. Only the name differs.
                let named = jdix_store::identity::nar(name, copy.digest, &[])
                    .map_err(|_| Error::InvalidSourcePath)?;
                if &named != path {
                    return Err(Error::InvalidSourcePath);
                }
                let nar = generated_sources[*first].clone();
                generated_sources.insert(path.clone(), nar);
                continue;
            }
            // Repeat the filter's decisions. Only a directory's descendants
            // are ever offered, and a regular root needs none.
            let archive = self.archive_source(copy.tree)?;
            let (copied, nar) = archive
                .filtered_path(&copy.path, name, |child, _, _| {
                    if keep {
                        self.charge(child.len() + 32)
                            .map_err(|_| std::io::ErrorKind::QuotaExceeded)?;
                    }
                    Ok(copy.kept.contains(child))
                })
                .map_err(|err| match err.kind() {
                    std::io::ErrorKind::QuotaExceeded => Error::Limit,
                    _ => copy_error(&err),
                })?;
            if &copied != path || nar.len() != copy.nar_size {
                return Err(Error::InvalidSourcePath);
            }
            rebuilt.insert(Rc::as_ptr(copy), path);
            generated_sources.insert(path.clone(), nar);
        }
        // A copy made only from locked inputs can also come from the signed
        // cache, as it did before such copies were exported. Export the
        // copies that need it first, so a locked copy that exhausts the
        // budget is left to the cache instead of failing the closure.
        let mut copies = self
            .identities
            .copied_subpaths
            .iter()
            .filter(|(path, _)| sources.contains(*path) && !generated_sources.contains_key(*path))
            .map(|(path, copy)| {
                let locked = !self.identities.checked_copies.contains(path);
                (locked, path.clone(), copy.clone())
            })
            .collect::<Vec<_>>();
        copies.sort_by_key(|(locked, ..)| *locked);
        let mut exhausted = false;
        for (locked, path, (tree, relative)) in copies {
            if locked && exhausted {
                continue;
            }
            if locked && relative.is_empty() && self.is_large_input(tree, &path)? {
                continue;
            }
            let budget = self.budget;
            let nar = match self.copied_nar(tree, &relative) {
                Err(Error::Limit) if locked => {
                    // Refund this attempt once and skip the other locked
                    // copies, so the extra work stays within one budget.
                    self.budget = budget;
                    exhausted = true;
                    continue;
                }
                nar => nar?,
            };
            if let Some(nar) = nar {
                generated_sources.insert(path, nar);
            } else if !self.identities.persistent_copies.contains(&path)
                && self
                    .imports
                    .as_ref()
                    .is_some_and(|i| i.bundle.is_import_tree(tree))
            {
                // A symlink at the root of a source NAR cannot be installed.
                // Never return a graph whose private input vanished on return.
                return Err(Error::Unsupported(
                    "imported symlink as a standalone source",
                ));
            }
        }
        Ok(Evaluated {
            attribute,
            program,
            drv_path,
            output_name,
            derivations,
            sources,
            generated_sources,
            generated_texts,
            generated_text_references,
            source_derivations,
        })
    }

    // Whether `path` is a complete input that is too large for memory, under any
    // name. Whoever installs the sources finds it by its hash and reads its file.
    fn is_large_input(&self, tree: TreeId, path: &str) -> Result<bool> {
        let archive = self.archive_source(tree)?;
        if archive.nar_size() <= largest_export() {
            return Ok(false);
        }
        let name = path.split_once('-').ok_or(Error::InvalidSourcePath)?.1;
        let whole = archive.named_source_path(name);
        Ok(whole.map_err(|_| Error::InvalidSourcePath)? == path)
    }

    // Serialize a copy of `relative` in `tree`, metered by the budget.
    fn copied_nar(&mut self, tree: TreeId, relative: &str) -> Result<Option<Vec<u8>>> {
        let archive = self.archive_source(tree)?;
        archive
            .copied_nar_metered(relative, |bytes| {
                // The size of the copy comes here before it is made.
                if bytes > largest_export() {
                    return Err(std::io::Error::other(Error::Unsupported(LARGE_COPY)));
                }
                self.charge(bytes + 32)
                    .map_err(|_| std::io::ErrorKind::QuotaExceeded.into())
            })
            .map_err(|err| match err.kind() {
                std::io::ErrorKind::QuotaExceeded => Error::Limit,
                _ => copy_error(&err),
            })
    }
}

#[cfg(target_pointer_width = "64")]
const LARGE_COPY: &str = "a copy of more than 1 GiB that is not a complete flake input";
#[cfg(not(target_pointer_width = "64"))]
const LARGE_COPY: &str = "a copy of more than 512 MiB that is not a complete flake input";

/// Why a copy of a source could not be made or hashed.
pub(super) fn copy_error(err: &std::io::Error) -> Error {
    let inner = err.get_ref().and_then(|err| err.downcast_ref::<Error>());
    match inner {
        Some(err) => err.clone(),
        None if LimitExceeded::is_in(err) => Error::Unsupported(LARGE_COPY),
        None if SourceChanged::is_in(err) => Error::SourceRead(err.to_string()),
        None => Error::InvalidSourcePath,
    }
}

/// The largest archive to export in memory.
fn largest_export() -> usize {
    #[cfg(test)]
    if let Some(limit) = TEST_EXPORT.get() {
        return limit;
    }
    LargeSource::MAX_NAR
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_EXPORT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

#[test]
fn only_closure_planning_gets_the_larger_work_budget() {
    use crate::archive::{ArchiveProfile, ClosureProfile};

    // Spend the full allowance without constructing an enormous fixture.
    let files = BTreeMap::from([(crate::bundle::ROOT.into(), "{}".into())]);
    let bundle = Bundle::new(&files).unwrap();
    for (limits, multiplier) in [
        (ArchiveProfile::Standard.limits(), 1),
        (ArchiveProfile::Nixpkgs.limits(), 144),
        (ClosureProfile::Standard.limits(), 512),
        (ClosureProfile::Nixpkgs.limits(), 3584),
    ] {
        let (mut eval, _) = Eval::new_archive(
            bundle.root().unwrap(),
            &bundle,
            crate::CompatibilityTarget::Nix2_36,
            &limits,
        )
        .unwrap();
        eval.charge(super::WORK_BUDGET.saturating_mul(multiplier))
            .unwrap();
        assert!(matches!(eval.charge(1), Err(Error::Limit)));
    }
}

#[test]
fn only_nixpkgs_selection_limits_copies_and_thunks() {
    use crate::archive::ArchiveProfile;

    let files = BTreeMap::from([(crate::bundle::ROOT.into(), "{}".into())]);
    let bundle = Bundle::new(&files).unwrap();
    let new = |profile: ArchiveProfile| {
        let target = crate::CompatibilityTarget::Nix2_36;
        let root = bundle.root().unwrap();
        Eval::new_archive(root, &bundle, target, &profile.limits())
            .unwrap()
            .0
    };
    const COPIES: usize = 768 << 20;
    // One long copy counts without the fixed part of a step's cost. The bytes
    // of an append all count, so many short pieces are no way around it.
    let mut eval = new(ArchiveProfile::NixpkgsSelection);
    eval.charge(COPIES + 256).unwrap();
    eval.charge(256).unwrap();
    assert!(matches!(eval.charge(257), Err(Error::Limit)));
    assert!(matches!(eval.charge_append(0, 1), Err(Error::Limit)));
    let mut eval = new(ArchiveProfile::NixpkgsSelection);
    eval.charge_append(0, 1 << 20).unwrap();
    eval.charge_append(0, 1 << 20).unwrap();
    // A longer output counts for two copies.
    eval.charge_append(1 << 20, COPIES / 2 - (1 << 20) - 1)
        .unwrap();
    eval.charge_append(0, 1).unwrap();
    eval.charge_append(0, 1).unwrap();
    assert!(matches!(eval.charge_append(0, 1), Err(Error::Limit)));
    // The whole work budget is available in small steps.
    let mut eval = new(ArchiveProfile::NixpkgsSelection);
    for _ in 0..480 * super::WORK_BUDGET / 256 {
        eval.charge(256).unwrap();
    }
    assert!(matches!(eval.charge(1), Err(Error::Limit)));

    let mut eval = new(ArchiveProfile::NixpkgsSelection);
    eval.thunks = eval.heap.len();
    eval.charge(1).unwrap();
    eval.push(Thunk::Busy);
    assert!(matches!(eval.charge(1), Err(Error::Limit)));
    assert_eq!(new(ArchiveProfile::NixpkgsSelection).thunks, 5 << 20);
    for profile in [ArchiveProfile::Standard, ArchiveProfile::Nixpkgs] {
        let eval = new(profile);
        assert_eq!((eval.bulk, eval.thunks), (usize::MAX, usize::MAX));
    }
}

// The bytes that count as copies in an evaluation of this expression.
#[cfg(test)]
fn copied_bytes(text: &str) -> usize {
    try_copied_bytes(text).unwrap()
}

// The same for an expression that can reach a limit of a package selection.
#[cfg(test)]
fn try_copied_bytes(text: &str) -> Result<usize> {
    use jdix_store::source::{LargeSource, nar_from_files, nar_hash};

    let archive = nar_from_files([("default.nix", b"1".as_slice(), false)]).unwrap();
    let source = LargeSource::verify(&archive, &nar_hash(&archive)).unwrap();
    let target = crate::CompatibilityTarget::Nix2_36;
    let limits = crate::archive::ArchiveProfile::NixpkgsSelection.limits();
    let (bundle, root) = Bundle::from_archive(text, &source, &limits).unwrap();
    let (mut eval, globals) = Eval::new_archive(&root, &bundle, target, &limits).unwrap();
    eval.evaluate(&root, &globals, 0)?;
    Ok(limits.bulk - eval.bulk)
}

// aider-chat copies 749 MiB for aarch64-darwin.
#[test]
fn a_selection_can_copy_749_mib_and_stops_at_768() {
    // Each step copies a string of 1 MiB, which counts as 3 MiB, and drops it.
    let copy = |steps: usize| {
        try_copied_bytes(&format!(
            r#"let
              double = text: n: if n == 0 then text else double (text + text) (n - 1);
              text = double "0123456789abcdef" 16;
              length = i: builtins.stringLength (builtins.substring i (-1) text);
            in builtins.foldl' (sum: i: sum + length i) 0 (builtins.genList (i: i) {steps})"#
        ))
    };
    assert!(copy(249).unwrap() > 749 << 20);
    assert!(copy(255).unwrap() > 767 << 20);
    assert!(matches!(copy(256), Err(Error::Limit)));
}

// Finishing one of these holds its buffer and the result at the same time.
#[test]
fn long_outputs_count_for_two_copies() {
    let used = |body: &str, k: usize| {
        copied_bytes(&format!(
            r#"let
              double = k: l: if k == 0 then l else double (k - 1) (l ++ l);
              many = item: double {k} [ item ];
              text = builtins.concatStringsSep "" (many "abcdefgh");
            in builtins.seq ({body}) 0"#
        ))
    };
    for (list, body, bytes) in [
        (
            "many \"abcdefgh\"",
            "builtins.concatStringsSep \"\" (many \"abcdefgh\")",
            8,
        ),
        (
            "many \"\"",
            "builtins.concatStringsSep \"abcdefgh\" (many \"\")",
            8,
        ),
        ("many 1234567", "toString (many 1234567)", 8),
        ("many 1.5", "toString (many 1.5)", 9),
        ("many true", "toString (many true)", 2),
        ("many /abcdefg", "toString (many /abcdefg)", 9),
        ("many ./default.nix", "toString (many ./default.nix)", 12),
        ("many [ 1 ]", "builtins.concatLists (many [ 1 ])", 8),
        ("text", r#"builtins.replaceStrings [ "z" ] [ "" ] text"#, 8),
        ("text", r#"builtins.replaceStrings [ "a" ] [ "b" ] text"#, 8),
        (
            "text",
            r#"builtins.replaceStrings [ "abcdefgh" ] [ "bcdefghi" ] text"#,
            8,
        ),
    ] {
        // About 1 MiB of a long output can count for a single copy.
        let count: usize = 1 << 20;
        let counted = used(body, 20) - used(list, 20);
        let expected = (2 * bytes * count).saturating_sub((1 << 20) + 16);
        assert!(counted >= expected, "{body}: {counted} of {expected}");
    }
    // A short output counts for one.
    let short = used("toString (many 1234567)", 10) - used("many 1234567", 10);
    assert!(short < 12 << 10, "{short}");
}

// Each of these is below the fixed part of a step's cost, so many of them
// would otherwise take memory that no limit sees.
#[test]
fn short_texts_count_as_copies() {
    let used = |body: &str, rounds: usize| {
        let long = "x".repeat(200);
        copied_bytes(&format!(
            r#"let
              long = "{long}";
              path = /{long};
              named = {{ {long} = 0; }};
              drv = i: derivation {{
                name = "a${{toString i}}";
                system = "x";
                builder = "b";
              }};
              dep = i: builtins.substring 0 0 (drv i).outPath;
              one = dep 0;
              two = dep 1;
              json = builtins.toJSON long;
              split = "${{long}}-1";
            in builtins.foldl' (n: i: builtins.seq ({body}) n) 0
              (builtins.genList (i: i) {rounds})"#
        ))
    };
    // Leave out the list of rounds and what is shared between them.
    let each = |body: &str| (used(body, 60) - used(body, 10)) / 50;
    let base = each("0");
    for (body, bytes) in [
        (r#""{long}""#, 200),
        ("builtins.substring 0 200 long", 200),
        ("builtins.head (builtins.attrNames named)", 200),
        ("builtins.fromJSON json", 200),
        (r#"builtins.fromJSON "{\"{long}\":0}""#, 200),
        (r#"builtins.fromTOML "a='{long}'""#, 200),
        (r#"builtins.match "(.*)" long"#, 200),
        (r#"builtins.split "-" split"#, 200),
        (r#"builtins.splitVersion split"#, 200),
        (r#"builtins.parseDrvName split"#, 200),
        ("builtins.baseNameOf long", 200),
        (r#"builtins.hashString "sha512" "a""#, 128),
        ("toString path", 201),
        (r#"path + "b""#, 202),
        ("toString 1234567890123456789", 19),
        ("toString (0 - 1.0e200)", 209),
        ("toString [ 1000000000 1000000000 ]", 21),
        ("toString [ true true ]", 3),
        (r#"builtins.replaceStrings [ "a" ] [ "b" ] long"#, 200),
        // Two entries, one of them in a map.
        ("one + two", 1000),
    ] {
        let body = body.replace("{long}", &"x".repeat(200));
        let counted = each(&body) - base;
        assert!(counted >= bytes, "{body}: {counted} of {bytes}");
    }
}

#[cfg(all(test, target_pointer_width = "64"))]
mod large;

#[cfg(test)]
mod charges {
    use super::{Error, Evaluated, Result};
    use crate::archive::ClosureProfile;
    use crate::bundle::Bundle;
    use crate::eval::{Eval, Thunk};
    use crate::verified::{FlakeClosure, ImportedOutput};
    use jdix_store::source::{LargeSource, nar_from_files, nar_hash};
    use std::cell::{Cell, OnceCell};
    use std::collections::BTreeMap;

    // Every import of `item n` needs a graph with a large recipe, a text, a
    // copied directory and a filtered copy.
    const GRAPH: &str = r#"
        make = name: src: derivation {
          inherit name src;
          system = "x86_64-linux";
          builder = "/never-run";
        };
        contents = builtins.readFile ./lib/large;
        large = make "large" [
          contents
          (builtins.toFile "text" contents)
          ./lib
          (builtins.path {
            path = ./.;
            name = "filtered";
            filter = path: _: builtins.baseNameOf path != "ignored";
          })
        ];
        item = n: make "item-${toString n}" large;
        sum = builtins.foldl' (sum: n: sum + import (item n)) 0;"#;

    struct Run {
        units: usize,
        result: Result<Evaluated>,
        asked: usize,
    }

    // Evaluate a derivation that can ask for up to `slots` outputs.
    fn run(expression: &str, size: usize, slots: usize, work: usize) -> Run {
        let large = "x".repeat(size);
        let archive = nar_from_files([
            ("ignored", b"".as_slice(), false),
            ("lib/large", large.as_bytes(), false),
        ])
        .unwrap();
        let root = LargeSource::verify(&archive, &nar_hash(&archive)).unwrap();
        let archive = nar_from_files([("default.nix", b"1".as_slice(), false)]).unwrap();
        let output = LargeSource::verify(&archive, &nar_hash(&archive)).unwrap();
        let producers = [const { OnceCell::new() }; 64];
        let asked = Cell::new(0);
        let realize = |graph: FlakeClosure| {
            let slot = &producers[asked.replace(asked.get() + 1)];
            let path = graph.outputs()["out"].clone();
            let (graph, path) = slot.get_or_init(|| (graph, path));
            Some(ImportedOutput::from_trusted_output(graph, path, &output).unwrap())
        };
        let limits = ClosureProfile::Standard.limits();
        let sources = [&root];
        let (bundle, expr) = Bundle::from_archives_with_extras(
            &format!("let {GRAPH} in {expression}"),
            &sources,
            std::iter::empty(),
            &[],
            &limits,
            (false, slots),
        )
        .unwrap();
        let target = crate::CompatibilityTarget::Nix2_36;
        let (mut eval, env) = Eval::new_archive(&expr, &bundle, target, &limits).unwrap();
        eval.identities.records = Some(BTreeMap::new());
        if slots > 0 {
            eval.realize = Some(&realize);
        }
        eval.budget = work;
        let id = eval.push(Thunk::Pending(&expr, env));
        let result = eval
            .force(id, 0)
            .and_then(|value| eval.package_drv(&value))
            .and_then(|drv| eval.closure("result".into(), drv, (None, None), false));
        Run {
            units: work - eval.budget,
            result,
            asked: asked.get(),
        }
    }

    const AMPLE: usize = 1 << 32;

    #[test]
    fn each_producer_of_one_evaluation_pays_for_its_copies() {
        let size = 1 << 16;
        let sum = |count: usize| {
            format!(r#"make "sum-${{toString (sum (builtins.genList (n: n) {count}))}}" null"#)
        };
        let (one, all) = (
            run(&sum(1), size, 64, AMPLE),
            run(&sum(64), size, 64, AMPLE),
        );
        assert_eq!((one.asked, all.asked), (1, 64));
        all.result.unwrap();
        // The recipe, the text, the copied directory and the filtered copy.
        let each = (all.units - one.units) / 63;
        assert!(each > 4 * size, "{each}");
        assert!(each < 5 * size, "{each}");
        // The budget is shared, and nothing is asked for once it is spent.
        let few = run(&sum(64), size, 64, one.units + 10 * each);
        assert_eq!(few.result.err().unwrap().root(), &Error::Limit);
        assert!((10..=11).contains(&few.asked), "{}", few.asked);
    }

    #[test]
    fn each_request_pays_for_its_copy_of_the_evidence() {
        // Two-digit counts and items, so that every import costs the same
        // except for the outputs read before it.
        let units = |count: usize| {
            let items = format!("builtins.genList (n: n + 10) {count}");
            let sum = format!(r#"make "sum-${{toString (sum ({items}))}}" null"#);
            let run = run(&sum, 64, 64, AMPLE);
            run.result.unwrap();
            assert_eq!(run.asked, count);
            run.units
        };
        let entry = |name: &str| {
            let path = format!("/nix/store/{}-{name}", "0".repeat(32));
            64 + path.len() + "sha256:".len() + 52
        };
        let (a, b, c) = (units(20), units(21), units(22));
        assert_eq!((c - b) - (b - a), entry("item-10"));
    }

    #[test]
    fn a_result_without_imports_costs_the_same_if_outputs_can_be_realized() {
        // The units before outputs could be realized during evaluation.
        for (expression, units) in [
            ("large", 108_962),
            ("item 1", 121_603),
            (r#"make "unrelated" null"#, 11_009),
        ] {
            let fixed = run(expression, 4096, 0, AMPLE);
            let able = run(expression, 4096, 64, AMPLE);
            assert_eq!(able.asked, 0);
            assert_eq!((fixed.units, able.units), (units, units), "{expression}");
            // The budget covers exactly this much work.
            assert!(run(expression, 4096, 64, able.units).result.is_ok());
            let short = run(expression, 4096, 64, able.units - 1);
            assert_eq!(short.result.err().unwrap().root(), &Error::Limit);
        }
    }
}
