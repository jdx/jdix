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
}

/// One lock node bound to an archive tree.
pub(crate) struct LockedNode<'s> {
    pub tree: TreeId,
    pub pin: Option<&'s crate::locked_inputs::Source>,
    pub flake: bool,
    /// The flake's subdirectory inside its archive, or empty.
    pub dir: &'s str,
    /// The `outPath` below the store path. A relative input keeps the
    /// spelling of its declaration, so this can differ from `dir`.
    pub display: &'s str,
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
    /// Archives of the root and the pinned inputs. Relative inputs share one.
    pub archives: usize,
    pub root: &'s str,
    pub extras: &'s [crate::verified::FetchTree<'s>],
    pub fetcher: Option<&'a dyn crate::verified::LockedFetcher>,
    pub realize: Option<crate::verified::Realize<'a>>,
    pub environment: Option<&'a BTreeMap<String, String>>,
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
    eval.fetched = super::fetch_tree::Fetched::new(inputs.fetcher);
    eval.realize = inputs.realize;
    eval.environment = inputs.environment;
    // Extras follow the graph archives in the bundle. Register only their
    // sourceInfo, without adding names, inputs or callable flakes.
    for (offset, extra) in inputs.extras.iter().enumerate() {
        let tree = TreeId::archive(inputs.archives + offset);
        eval.source_overlay(tree, "", Some(extra.pin), &extra.pin.info())?;
    }
    match eval.locked_package(inputs.nodes, inputs.root, system, installable) {
        Ok(found) => Ok(Selection::Ready(found)),
        Err(error) => {
            let reason = eval.located(error);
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
    eval.fetched = super::fetch_tree::Fetched::new(inputs.fetcher);
    eval.environment = request.environment;
    for (offset, extra) in inputs.extras.iter().enumerate() {
        let tree = TreeId::archive(inputs.archives + offset);
        eval.source_overlay(tree, "", Some(extra.pin), &extra.pin.info())?;
    }
    eval.print_locked(
        inputs.nodes,
        inputs.root,
        system,
        request.attribute,
        request.apply,
        request.output,
    )
    .map_err(|error| eval.located(error))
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
        nodes: &BTreeMap<String, LockedNode<'_>>,
        root: &str,
        system: &str,
        installable: Installable<'_>,
    ) -> Result<Evaluated> {
        let flake = self.locked_root(nodes, root)?;
        let (attribute, value) = self.installable(flake, system, installable)?;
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
    fn locked_root(
        &mut self,
        nodes: &BTreeMap<String, LockedNode<'_>>,
        root: &str,
    ) -> Result<Head<'a>> {
        // Reserve one thunk per label before linking any edges, so an
        // input shared through follows is a single value.
        let mut ids = BTreeMap::new();
        for label in nodes.keys() {
            self.charge(128 + label.len())?;
            ids.insert(label.as_str(), self.push(Thunk::Busy));
        }
        for (label, node) in nodes {
            let thunk = self.locked_node(node, &ids)?;
            self.heap[ids[label.as_str()]] = thunk;
        }
        self.force(ids[root], 0)
    }

    // Select as `nix eval` does, then print the value or the result of
    // applying a function to it. Only the demanded fields are forced.
    fn print_locked(
        &mut self,
        nodes: &BTreeMap<String, LockedNode<'_>>,
        root: &str,
        system: &str,
        attribute: Attribute<'_>,
        apply: Option<&'a crate::parse::Expr>,
        output: crate::Output,
    ) -> Result<(Option<String>, Printed)> {
        let flake = self.locked_root(nodes, root)?;
        // Search the actual outputs, excluding the call-flake metadata.
        let outputs = self.select(flake, "outputs", 0)?;
        let (attribute, value) = match attribute {
            Attribute::Outputs => (None, outputs),
            Attribute::Fragment(fragment) => {
                let candidates = selector::candidates(system, Installable::Package(fragment))?;
                let (path, value) = self
                    .search(outputs, &candidates)?
                    .ok_or(Error::MissingAttribute(candidates))?;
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
                Meta::Bool(b) => Head::Bool(*b),
                Meta::Int(n) => Head::Int(*n),
                Meta::Text(text) => {
                    self.charge(text.len())?;
                    Head::String(text.as_str().into())
                }
            };
            info.insert(
                FieldName::from(*key),
                observed(self, value, *key != "narHash"),
            );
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
            node.display,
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
        let mut args = call.inputs.iter().cloned().collect::<Vec<_>>();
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
        let mut merged: BTreeMap<FieldName<'a>, Id> = fields.iter().cloned().collect();
        merged.extend(call.overlay.iter().cloned());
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
        Ok(true)
    }

    // Every input of a lowered derivation was itself lowered first, since
    // its hash enters the dependent's identity. With `keep`, evaluation
    // continues afterwards, so copy what the graph needs. Otherwise move it.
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
            let record = take(&mut records, path.as_str(), keep)
                .ok_or(Error::Unsupported("unknown input derivation"))?;
            // Recursive listings visit recipes referenced as sources, even
            // indirectly via toFile. Follow each recorded text object once.
            // This changes neither the direct edges nor access to the store.
            let text = &mut self.identities.text_references;
            let mut indirect = Vec::new();
            for source in &record.sources {
                if source.ends_with(".drv") && records.contains_key(source) {
                    pending.push(source.clone());
                } else if visited_text.contains_key(source.as_str()) {
                    continue;
                } else if let Some(refs) = take(text, source.as_str(), keep) {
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
                    && let Some(refs) = take(text, slot.key(), keep)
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
            if let Some(nar) = take(&mut self.identities.generated_sources, path, keep) {
                generated_sources.insert(path.clone(), nar);
            }
        }
        // Names of one filtered copy share its archive bytes. Rebuild it
        // once, since each rebuild visits every entry the filter rejected.
        let mut rebuilt = std::collections::HashMap::new();
        for (path, (copy, name)) in &self.identities.filtered_copies {
            if !sources.contains(path) || generated_sources.contains_key(path) {
                continue;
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
                    Ok(copy.kept.contains(child))
                })
                .map_err(|_| Error::InvalidSourcePath)?;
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

    // Serialize a copy of `relative` in `tree`, metered by the budget.
    fn copied_nar(&mut self, tree: TreeId, relative: &str) -> Result<Option<Vec<u8>>> {
        let archive = self.archive_source(tree)?;
        archive
            .copied_nar_metered(relative, |bytes| {
                self.charge(bytes + 32)
                    .map_err(|_| std::io::ErrorKind::QuotaExceeded.into())
            })
            .map_err(|err| match err.kind() {
                std::io::ErrorKind::QuotaExceeded => Error::Limit,
                _ => Error::InvalidSourcePath,
            })
    }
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
        (ClosureProfile::Nixpkgs.limits(), 3072),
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
