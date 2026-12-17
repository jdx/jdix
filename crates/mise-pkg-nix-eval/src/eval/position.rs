use super::{Eval, Id, Thunk};
use crate::Result;
use crate::parse::Position;

impl<'a> Eval<'a> {
    // Keep the original field ID, even after forcing its value installs an
    // alias. Set updates and listToAttrs preserve IDs, mapAttrs creates new ones.
    pub(super) fn note_position(&mut self, pos: &'a Option<Position>) -> Result<()> {
        if let Some(pos) = pos {
            debug_assert!(!pos.file.is_empty());
            self.charge(32)?;
            self.positions.push((self.heap.len(), Some(pos)));
        }
        Ok(())
    }

    // Nix implements derivation with a private source file. We have no
    // verified position for its synthetic fields, including functionArgs.
    pub(super) fn internal_field(&mut self, value: Thunk<'a>) -> Result<Id> {
        #[cfg(feature = "verified-sources")]
        if self.archive_source().is_some() {
            self.charge(32)?;
            self.positions.push((self.heap.len(), None));
        }
        Ok(self.push(value))
    }

    #[cfg(feature = "verified-sources")]
    pub(super) fn attr_position(
        &mut self,
        name: Id,
        set: Id,
        depth: usize,
    ) -> Result<super::Head<'a>> {
        use super::Head;
        use crate::Error;
        use std::rc::Rc;

        let Head::String(name) = self.force(name, depth)? else {
            return Err(Error::Type("string attribute name"));
        };
        let fields = match self.force(set, depth)? {
            Head::Set(fields) => fields,
            Head::Builtins => return Ok(Head::Null),
            _ => return Err(Error::Type("attribute set")),
        };
        let Some(id) = self.lookup(&fields, &name)? else {
            return Ok(Head::Null);
        };
        self.charge(2 + (self.positions.len() + 1).ilog2() as usize)?;
        let Ok(index) = self.positions.binary_search_by_key(&id, |(id, _)| *id) else {
            return Ok(Head::Null);
        };
        let pos = self.positions[index]
            .1
            .ok_or(Error::Unsupported("internal derivation position"))?;
        let root = self
            .imports
            .as_ref()
            .and_then(super::Imports::archive_root)
            .ok_or(Error::InvalidSourcePath)?;
        self.charge(3 * 128 + 2 * (root.len() + 1 + pos.file.len()))?;
        let file = format!("{root}/{}", pos.file);
        Ok(Head::Set(Rc::new(vec![
            (
                "column".into(),
                self.push(Thunk::Done(Head::Int(pos.column.into()))),
            ),
            (
                "file".into(),
                self.push(Thunk::Done(Head::String(file.into()))),
            ),
            (
                "line".into(),
                self.push(Thunk::Done(Head::Int(pos.line.into()))),
            ),
        ])))
    }
}
