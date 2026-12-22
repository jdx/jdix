use super::{Eval, Head, Id, Thunk};
use crate::Result;
use crate::parse::Position;

// Positions are recorded in increasing thunk ID order. Keep one bit per
// thunk and a starting index per block instead of repeating the ID next
// to every position. A present entry with no position is an internal field.
#[derive(Default)]
pub(super) struct Positions<'a> {
    blocks: Vec<(usize, u64)>,
    entries: Vec<Option<&'a Position>>,
}

impl<'a> Positions<'a> {
    fn push(&mut self, id: Id, pos: Option<&'a Position>) {
        let index = id / 64;
        if index >= self.blocks.len() {
            self.blocks.resize(index + 1, (self.entries.len(), 0));
        }
        let bit = 1u64 << (id % 64);
        let mask = &mut self.blocks[index].1;
        debug_assert!(*mask < bit);
        *mask |= bit;
        self.entries.push(pos);
    }

    pub(super) fn get(&self, id: Id) -> Option<Option<&'a Position>> {
        let &(start, mask) = self.blocks.get(id / 64)?;
        let bit = 1u64 << (id % 64);
        if mask & bit == 0 {
            return None;
        }
        let before = (mask & (bit - 1)).count_ones() as usize;
        Some(self.entries[start + before])
    }
}

impl<'a> Eval<'a> {
    // Keep the original field ID, even after forcing its value installs an
    // alias. Set updates and listToAttrs preserve IDs, mapAttrs creates new ones.
    pub(super) fn note_position(&mut self, pos: &'a Option<Position>) -> Result<()> {
        if let Some(pos) = pos {
            debug_assert!(!pos.file.name.is_empty());
            self.charge(32)?;
            self.positions.push(self.heap.len(), Some(pos));
        }
        Ok(())
    }

    // Nix implements derivation with a private source file. We have no
    // verified position for its synthetic fields, including functionArgs.
    pub(super) fn internal_field(&mut self, value: Thunk<'a>) -> Result<Id> {
        #[cfg(feature = "verified-sources")]
        if self.path_mode() {
            self.charge(32)?;
            self.positions.push(self.heap.len(), None);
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
        use crate::Error;

        let name = self
            .force(name, depth)?
            .plain_key("string attribute name")?;
        let fields = match self.force(set, depth)? {
            Head::Set(fields) => fields,
            Head::Builtins => return Ok(Head::Null),
            _ => return Err(Error::Type("attribute set")),
        };
        let Some(id) = self.lookup(&fields, &name)? else {
            return Ok(Head::Null);
        };
        self.charge(2 + (self.positions.entries.len() + 1).ilog2() as usize)?;
        let Some(pos) = self.positions.get(id) else {
            return Ok(Head::Null);
        };
        let pos = pos.ok_or(Error::Unsupported("internal derivation position"))?;
        self.position_value(pos)
    }

    pub(super) fn position_value(&mut self, pos: &Position) -> Result<Head<'a>> {
        use std::rc::Rc;

        // A logical filename is plain text without context. In a flake
        // closure it can still be read, like `toString` of the same file:
        // nixpkgs' gradle.fetchDeps reads "${dirOf meta.position}/deps.json".
        self.charge(3 * 128 + 2 * pos.file.name.len())?;
        let file = pos.file.name.clone();
        #[cfg_attr(not(feature = "verified-sources"), allow(unused_mut))]
        let mut name = super::Plain::from(file.clone());
        #[cfg(feature = "verified-sources")]
        if self.identities.records.is_some() {
            name.origin = pos.file.issued.clone();
        }
        let file_id = self.push(Thunk::Done(Head::String(name)));
        // A file of the root flake is named by the root's store path. Record
        // that only if code forces the name: nixpkgs' mkDerivation takes
        // every package's position but rarely reads it.
        #[cfg(feature = "verified-sources")]
        let file_id = match self.archive_unobserved(crate::bundle::ROOT_TREE) {
            Ok((root, path))
                if root.is_traced()
                    && file
                        .strip_prefix(path)
                        .is_some_and(|rest| rest.starts_with('/')) =>
            {
                self.push(Thunk::Observed {
                    tree: crate::bundle::ROOT_TREE,
                    value: file_id,
                    metadata: false,
                })
            }
            _ => file_id,
        };
        Ok(Head::Set(Rc::new(
            vec![
                (
                    "column".into(),
                    self.push(Thunk::Done(Head::Int(pos.column.into()))),
                ),
                ("file".into(), file_id),
                (
                    "line".into(),
                    self.push(Thunk::Done(Head::Int(pos.line.into()))),
                ),
            ]
            .into(),
        )))
    }
}

#[test]
fn positions_distinguish_missing_internal_and_parsed_fields_across_blocks() {
    let mut positions = Positions::default();
    let sources = [1, 2, 3].map(|line| Position {
        file: std::rc::Rc::new(crate::parse::File {
            name: "file.nix".into(),
            #[cfg(feature = "verified-sources")]
            issued: None,
        }),
        line,
        column: 2,
    });
    for (id, pos) in [
        (0, Some(&sources[0])),
        (1, None),
        (63, None),
        (64, Some(&sources[1])),
        (127, None),
        (500, Some(&sources[2])),
        (501, None),
    ] {
        positions.push(id, pos);
    }
    for id in 0..600 {
        match id {
            0 => assert_eq!(positions.get(id).unwrap().unwrap().line, 1),
            64 => assert_eq!(positions.get(id).unwrap().unwrap().line, 2),
            500 => assert_eq!(positions.get(id).unwrap().unwrap().line, 3),
            1 | 63 | 127 | 501 => assert!(matches!(positions.get(id), Some(None))),
            _ => assert!(positions.get(id).is_none()),
        }
    }
}
