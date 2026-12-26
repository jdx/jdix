//! What a pass does with an object it cannot judge.
use super::{Graph, Object, Root, RootKind};
use std::collections::BTreeMap;
use std::io;

/// The objects a pass could not check, with the reason. Their references are
/// known all the same: those of a signed object from its proof, and those of
/// a local output from its record. So each is kept with everything it needs,
/// and the pass goes on. A proof or record that cannot be read ends every
/// pass before it gets here, as nobody can tell then what the object needs.
pub(super) struct Faults(Option<BTreeMap<String, String>>);

impl Faults {
    /// End the pass at the first one instead.
    pub(super) fn end() -> Self {
        Self(None)
    }

    pub(super) fn keep() -> Self {
        Self(Some(BTreeMap::new()))
    }

    pub(super) fn found(&mut self, object: &Object, error: io::Error) -> io::Result<()> {
        let Some(kept) = &mut self.0 else {
            return Err(error);
        };
        kept.entry(object.store_path.clone())
            .or_insert_with(|| error.to_string());
        Ok(())
    }

    pub(super) fn contains(&self, object: &Object) -> bool {
        (self.0.as_ref()).is_some_and(|kept| kept.contains_key(&object.store_path))
    }

    pub(super) fn len(&self) -> usize {
        self.0.as_ref().map_or(0, BTreeMap::len)
    }

    /// Roots that keep these objects and all they refer to. The kind is never
    /// shown: a plan that callers see comes from a pass that ends instead.
    pub(super) fn roots<'a>(&self, graph: &Graph<'a>) -> Vec<Root<'a>> {
        (self.0.iter().flat_map(BTreeMap::keys))
            .map(|path| {
                let object = graph[path.as_str()].object;
                Root {
                    kind: RootKind::Unverifiable,
                    store_path: &object.store_path,
                    nar_hash: &object.nar_hash,
                }
            })
            .collect()
    }

    pub(super) fn into_reasons(self) -> BTreeMap<String, String> {
        self.0.unwrap_or_default()
    }
}
