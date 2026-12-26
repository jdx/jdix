//! What a pass does with an object it cannot judge.
//!
//! Such an object is kept with all it may need, and the pass goes on. What it
//! refers to is known from its signed proof or its local record. The failed
//! check may also mean that these describe something else: a proof stays when
//! its object is removed, and other contents built here can take its place. So
//! what its files and links name is kept too, as for a local output without a
//! record. If they cannot be read, or something is mounted among them, nobody
//! can tell what it needs, and the pass
//! ends. So does one with a proof or record that cannot be read, before it
//! gets here.
use super::{Graph, Object, Root, RootKind, local, metadata};
use std::collections::BTreeMap;
use std::io;
use std::path::Path;

/// The objects a pass could not check, with the reason. Their references are
/// known all the same: those of a signed object from its proof, and those of
/// a local output from its record. So each is kept with everything it needs,
/// and the pass goes on. A proof or record that cannot be read ends every
/// pass before it gets here, as nobody can tell then what the object needs.
pub(super) struct Faults(Option<BTreeMap<String, Fault>>);

struct Fault {
    reason: String,
    /// The store paths of the objects that its files name.
    named: Vec<String>,
}

impl Faults {
    /// End the pass at the first one instead.
    pub(super) fn end() -> Self {
        Self(None)
    }

    pub(super) fn keep() -> Self {
        Self(Some(BTreeMap::new()))
    }

    pub(super) fn found(
        &mut self,
        store: &Path,
        graph: &Graph<'_>,
        object: &Object,
        error: io::Error,
    ) -> io::Result<()> {
        let Some(kept) = &mut self.0 else {
            return Err(error);
        };
        let path = &object.store_path;
        let known: Vec<_> = graph.values().map(|decision| decision.object).collect();
        let named = local::unmounted_references(store, &path[metadata::PREFIX.len()..], &known)
            .map_err(|unread| {
                let text = format!("{path} fails its check ({error}), and {unread}");
                io::Error::new(unread.kind(), text)
            })?;
        let fault = Fault {
            reason: error.to_string(),
            named: named.iter().map(|o| o.store_path.clone()).collect(),
        };
        kept.insert(path.clone(), fault);
        Ok(())
    }

    pub(super) fn contains(&self, object: &Object) -> bool {
        (self.0.as_ref()).is_some_and(|kept| kept.contains_key(&object.store_path))
    }

    pub(super) fn len(&self) -> usize {
        self.0.as_ref().map_or(0, BTreeMap::len)
    }

    /// Roots that keep these objects and all they refer to or name. The kind
    /// is that of the objects a local output needs. No caller sees it, as a
    /// pass that shows its plan ends instead.
    pub(super) fn roots<'a>(&self, graph: &Graph<'a>) -> Vec<Root<'a>> {
        (self.0.iter().flatten())
            .flat_map(|(path, fault)| std::iter::once(path).chain(&fault.named))
            .map(|path| {
                let object = graph[path.as_str()].object;
                Root {
                    kind: RootKind::Local,
                    store_path: &object.store_path,
                    nar_hash: &object.nar_hash,
                }
            })
            .collect()
    }

    pub(super) fn into_reasons(self) -> BTreeMap<String, String> {
        let kept = self.0.unwrap_or_default().into_iter();
        kept.map(|(path, fault)| (path, fault.reason)).collect()
    }
}
