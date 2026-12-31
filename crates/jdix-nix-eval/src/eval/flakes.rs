use super::{Eval, Fields, Head, Id, Thunk};
use crate::bundle::ROOT;
use crate::locked_inputs::Prepared;
use crate::{Error, Result, Value};
use std::collections::BTreeMap;
use std::rc::Rc;

pub(super) struct Call<'a> {
    entry: Id,
    inputs: Rc<Fields<'a>>,
    nar_hash: Option<Id>,
}

pub(super) struct Flake<'a> {
    pub(super) fields: Rc<Fields<'a>>,
    outputs: Id,
    inputs: Id,
    kind: Id,
    nar_hash: Option<Id>,
}

pub(crate) fn graph_package<'a>(
    sources: &'a Prepared<'a>,
    system: &str,
    name: &str,
) -> Result<Value> {
    let (mut eval, _) = Eval::new(
        sources.bundle.root()?,
        sources.bundle.order(),
        true,
        Some(&sources.bundle),
    )?;
    let graph = &sources.graph;
    // Reserve one thunk per label before linking any edges. Following
    // aliases reuses that thunk even if the declaration paths differ.
    let mut ids = BTreeMap::new();
    for label in graph.nodes.keys() {
        eval.charge(128 + label.len())?;
        ids.insert(label, eval.push(Thunk::Busy));
    }
    for (label, node) in &graph.nodes {
        let tree = sources.trees[label];
        let nar_hash = if let Some(hash) = sources.nar_hashes.get(&tree) {
            eval.charge(128 + hash.len())?;
            Some(eval.push(Thunk::Done(Head::String(hash.as_str().into()))))
        } else {
            None
        };
        if !node.flake {
            eval.heap[ids[label]] = Thunk::Done(Head::Raw(tree, nar_hash));
            continue;
        }
        let entry = eval.module(tree, ROOT)?;
        let mut inputs = Vec::new();
        for (key, target) in &node.inputs {
            eval.charge(128 + key.len())?;
            inputs.push((key.as_str().into(), ids[target]));
        }
        eval.heap[ids[label]] = Thunk::Flake(Rc::new(Call {
            entry,
            nar_hash,
            inputs: Rc::new(Fields::Flat(inputs)),
        }));
    }
    let root = eval.force(ids[&graph.root], 0)?;
    let packages = eval.select(root, "packages", 0)?;
    eval.recipe(packages, system, name)
}

impl<'a> Eval<'a> {
    // The node's thunk is Busy while computing the outer set. Its fields
    // are lazy and see the memoized flake once the outputs call returns.
    pub(super) fn apply_flake(
        &mut self,
        this: Id,
        call: &Call<'a>,
        depth: usize,
    ) -> Result<Head<'a>> {
        if depth >= self.depth_limit {
            return Err(Error::Limit);
        }
        self.charge(256 + 128 * call.inputs.len())?;
        let root = self.force(call.entry, depth + 1)?;
        let outputs = self.select(root, "outputs", depth + 1)?;
        // The names come from the lock file.
        let mut args = call.inputs.iter_unobserved().cloned().collect::<Vec<_>>();
        let at = args.partition_point(|(key, _)| key.as_bytes() < b"self".as_slice());
        args.insert(at, ("self".into(), this));
        let arg = self.push(Thunk::Done(Head::Set(Rc::new(args.into()))));
        let Head::Set(fields) = self.apply(outputs, arg, depth + 1)? else {
            return Err(Error::Type("flake outputs attribute set"));
        };
        self.flake(fields, call.inputs.clone(), call.nar_hash)
    }

    pub(super) fn flake(
        &mut self,
        fields: Rc<Fields<'a>>,
        inputs: Rc<Fields<'a>>,
        nar_hash: Option<Id>,
    ) -> Result<Head<'a>> {
        self.charge(384)?;
        let inputs = self.push(Thunk::Done(Head::Set(inputs)));
        let kind = self.push(Thunk::Done(Head::String("flake".into())));
        let outputs = self.push(Thunk::Done(Head::Set(fields.clone())));
        Ok(Head::FlakeSelf(Rc::new(Flake {
            fields,
            outputs,
            inputs,
            kind,
            nar_hash,
        })))
    }

    // Presence tests must not force output values. Expose the real sets
    // under inputs and outputs, even for colliding user-defined fields.
    pub(super) fn flake_field(&mut self, flake: &Flake<'a>, key: &str) -> Result<Option<Id>> {
        match key {
            "outputs" => Ok(Some(flake.outputs)),
            "inputs" => Ok(Some(flake.inputs)),
            "_type" => Ok(Some(flake.kind)),
            "narHash" if flake.nar_hash.is_some() => Ok(flake.nar_hash),
            // Missing metadata must not silently activate an 'or' fallback.
            "sourceInfo" | "outPath" | "narHash" | "rev" | "shortRev" | "revCount"
            | "lastModified" | "lastModifiedDate" | "dirtyRev" | "dirtyShortRev" | "submodules" => {
                Err(Error::Unsupported("flake source metadata"))
            }
            _ => self.lookup(&flake.fields, key),
        }
    }

    pub(super) fn recipe(
        &mut self,
        mut result: Head<'a>,
        system: &str,
        name: &str,
    ) -> Result<Value> {
        for component in [system, name] {
            result = self.select(result, component, 0)?;
        }
        let Head::Recipe(id) = result else {
            return Err(Error::Type("derivation package"));
        };
        let attrs = self.force(id, 0)?;
        self.materialize_as(attrs, &mut Vec::new(), super::values::Target::Recipe)
    }
}
